use crate::adapter::{
    BrokerError, HttpMethod, HttpRequest, HttpResponse, HttpTransport, HttpTransportError,
};
use chrono::{DateTime, Utc};
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, UdpSocket};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// NTP epoch (1900-01-01) to Unix epoch (1970-01-01) offset in seconds (RFC 4330).
const NTP_TO_UNIX_EPOCH_SECS: u64 = 2_208_988_800;

/// Loopback OAuth callback server receiving Zerodha's `GET /callback?request_token=...&status=success`
/// browser redirect (`ACC-1`). Binds strictly to `127.0.0.1` so it is never exposed on the LAN.
pub struct OAuthCallbackListener {
    listener: TcpListener,
    addr: SocketAddr,
}

impl OAuthCallbackListener {
    /// Binds on `127.0.0.1:<port>` (pass `0` to let the OS assign an ephemeral port).
    pub fn bind(port: u16) -> Result<Self, BrokerError> {
        let listener = TcpListener::bind(("127.0.0.1", port)).map_err(|e| {
            BrokerError::Connectivity(format!("failed to bind OAuth callback: {e}"))
        })?;
        listener
            .set_nonblocking(true)
            .map_err(|e| BrokerError::Connectivity(format!("failed to set nonblocking: {e}")))?;
        let addr = listener
            .local_addr()
            .map_err(|e| BrokerError::Connectivity(e.to_string()))?;
        Ok(Self { listener, addr })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn callback_url(&self) -> String {
        format!("http://127.0.0.1:{}/callback", self.addr.port())
    }

    /// Waits up to `timeout` for Zerodha's browser redirect and returns the one-time `request_token`.
    pub fn wait_for_request_token(&self, timeout: Duration) -> Result<String, BrokerError> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req_text = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req_text.lines().next().unwrap_or("");
                    let target = first_line.split_whitespace().nth(1).unwrap_or("");

                    // Ignore browser favicon probes and keep waiting.
                    if target == "/favicon.ico" {
                        let _ = stream.write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                        continue;
                    }

                    match parse_oauth_callback_target(target) {
                        Ok(token) => {
                            let html = "<!doctype html><html><body><h2>OM sign-in received</h2><p>You may close this tab and return to OM.</p></body></html>";
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                                html.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            return Ok(token);
                        }
                        Err(err) => {
                            let body = format!("OM OAuth callback error: {err}");
                            let resp = format!(
                                "HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            return Err(err);
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err(BrokerError::Connectivity(format!(
                            "OAuth callback timed out after {}ms",
                            timeout.as_millis()
                        )));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => {
                    return Err(BrokerError::Connectivity(format!(
                        "OAuth callback accept error: {e}"
                    )));
                }
            }
        }
    }
}

pub fn parse_oauth_callback_target(target: &str) -> Result<String, BrokerError> {
    let (_, query) = target
        .split_once('?')
        .ok_or_else(|| BrokerError::InvalidInput("OAuth callback missing query string".into()))?;
    let mut request_token: Option<String> = None;
    let mut status: Option<String> = None;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            let decoded = percent_decode(v);
            match k {
                "request_token" if !decoded.is_empty() => request_token = Some(decoded),
                "status" => status = Some(decoded),
                _ => {}
            }
        }
    }
    if let Some(st) = status.as_deref() {
        if !st.eq_ignore_ascii_case("success") {
            return Err(BrokerError::SessionExpired(format!(
                "Zerodha login callback returned status='{st}'"
            )));
        }
    }
    request_token.ok_or_else(|| {
        BrokerError::InvalidInput("OAuth callback missing non-empty request_token".into())
    })
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Pure-Rust RFC 4330 SNTP UDP client for `NFR-8` pre-market clock drift checks (zero external deps).
pub struct SntpClockClient {
    server: String,
    timeout: Duration,
}

impl SntpClockClient {
    pub fn new(server: impl Into<String>, timeout: Duration) -> Self {
        Self {
            server: server.into(),
            timeout,
        }
    }

    pub fn default_google() -> Self {
        Self::new("time.google.com:123", Duration::from_secs(3))
    }

    /// Queries the configured SNTP server and returns the server's authoritative UTC timestamp.
    pub fn query_utc(&self) -> Result<DateTime<Utc>, BrokerError> {
        let sock = UdpSocket::bind("0.0.0.0:0")
            .map_err(|e| BrokerError::Connectivity(format!("SNTP bind failed: {e}")))?;
        sock.set_read_timeout(Some(self.timeout))
            .map_err(|e| BrokerError::Connectivity(e.to_string()))?;
        sock.set_write_timeout(Some(self.timeout))
            .map_err(|e| BrokerError::Connectivity(e.to_string()))?;

        let mut req = [0u8; 48];
        req[0] = 0x23; // LI=0, VN=4, Mode=3 (Client)
        sock.send_to(&req, &self.server)
            .map_err(|e| BrokerError::Connectivity(format!("SNTP send failed: {e}")))?;

        let mut resp = [0u8; 48];
        let (n, _) = sock
            .recv_from(&mut resp)
            .map_err(|e| BrokerError::Connectivity(format!("SNTP recv failed: {e}")))?;
        if n < 48 {
            return Err(BrokerError::Parse(format!(
                "truncated SNTP packet: {n} bytes"
            )));
        }
        decode_sntp_transmit_utc(&resp)
    }
}

/// Decodes the 64-bit Transmit Timestamp from an RFC 4330 48-byte SNTP server reply.
pub fn decode_sntp_transmit_utc(pkt: &[u8; 48]) -> Result<DateTime<Utc>, BrokerError> {
    let mode = pkt[0] & 0x07;
    let stratum = pkt[1];
    if mode != 4 || stratum == 0 {
        return Err(BrokerError::Parse(format!(
            "invalid SNTP server packet (mode={mode}, stratum={stratum})"
        )));
    }
    let ntp_secs = u64::from(u32::from_be_bytes([pkt[40], pkt[41], pkt[42], pkt[43]]));
    let ntp_frac = u64::from(u32::from_be_bytes([pkt[44], pkt[45], pkt[46], pkt[47]]));
    if ntp_secs < NTP_TO_UNIX_EPOCH_SECS {
        return Err(BrokerError::Parse(format!(
            "SNTP timestamp precedes Unix epoch ({ntp_secs})"
        )));
    }
    let unix_secs = (ntp_secs - NTP_TO_UNIX_EPOCH_SECS) as i64;
    let nanos = ((ntp_frac * 1_000_000_000) >> 32) as u32;
    DateTime::<Utc>::from_timestamp(unix_secs, nanos)
        .ok_or_else(|| BrokerError::Parse("SNTP timestamp out of range".into()))
}

/// Encodes a valid RFC 4330 48-byte SNTP server reply packet for testing/diagnostics.
pub fn encode_sntp_server_reply(now_utc: DateTime<Utc>) -> [u8; 48] {
    let mut pkt = [0u8; 48];
    pkt[0] = 0x24; // LI=0, VN=4, Mode=4 (Server)
    pkt[1] = 2; // Stratum 2
    let ntp_secs = (now_utc.timestamp() as u64 + NTP_TO_UNIX_EPOCH_SECS) as u32;
    let ntp_frac = ((u64::from(now_utc.timestamp_subsec_nanos()) << 32) / 1_000_000_000) as u32;
    pkt[40..44].copy_from_slice(&ntp_secs.to_be_bytes());
    pkt[44..48].copy_from_slice(&ntp_frac.to_be_bytes());
    pkt
}

/// Fetches and validates the machine's public egress IP via `HttpTransport` (for `ACC-3` Live static IP check).
pub fn fetch_egress_ip(
    transport: &dyn HttpTransport,
    endpoint_url: &str,
) -> Result<String, BrokerError> {
    let req = HttpRequest {
        method: HttpMethod::Get,
        url: endpoint_url.to_string(),
        headers: Vec::new(),
        form_body: Vec::new(),
    };
    let resp = transport
        .execute(&req)
        .map_err(|e| BrokerError::Connectivity(format!("egress IP lookup failed: {e}")))?;
    if resp.status != 200 {
        return Err(BrokerError::Connectivity(format!(
            "egress IP endpoint returned HTTP {}",
            resp.status
        )));
    }
    let raw = String::from_utf8(resp.body)
        .map_err(|e| BrokerError::Parse(format!("non-UTF8 egress IP body: {e}")))?;
    let trimmed = raw.trim();
    let parsed: IpAddr = trimmed
        .parse()
        .map_err(|e| BrokerError::Parse(format!("invalid egress IP '{trimmed}': {e}")))?;
    Ok(parsed.to_string())
}

/// Production HTTPS `HttpTransport` backed by system `curl`, passing URL, headers, and form body
/// strictly over stdin (`--config -`) so secrets/tokens NEVER appear in process argv (`SEC-1`, `CLI-7`).
#[derive(Debug, Clone)]
pub struct CurlHttpTransport {
    pub binary: String,
    pub timeout: Duration,
}

impl Default for CurlHttpTransport {
    fn default() -> Self {
        Self {
            binary: "curl".to_string(),
            timeout: Duration::from_secs(15),
        }
    }
}

fn escape_curl_config_value(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn form_urlencode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                use std::fmt::Write;
                let _ = write!(&mut out, "%{b:02X}");
            }
        }
    }
    out
}

impl CurlHttpTransport {
    pub fn build_curl_stdin_config(&self, req: &HttpRequest) -> String {
        let mut cfg = String::new();
        let method = match req.method {
            HttpMethod::Get => "GET",
            HttpMethod::Post => "POST",
            HttpMethod::Put => "PUT",
            HttpMethod::Delete => "DELETE",
        };
        cfg.push_str("silent\nshow-error\n");
        cfg.push_str(&format!("max-time = {}\n", self.timeout.as_secs().max(1)));
        cfg.push_str(&format!("request = {method}\n"));
        cfg.push_str(&format!("url = {}\n", escape_curl_config_value(&req.url)));
        for (k, v) in &req.headers {
            let hdr = format!("{k}: {v}");
            cfg.push_str(&format!("header = {}\n", escape_curl_config_value(&hdr)));
        }
        if !req.form_body.is_empty() {
            let encoded: Vec<String> = req
                .form_body
                .iter()
                .map(|(k, v)| {
                    format!(
                        "{}={}",
                        form_urlencode_component(k),
                        form_urlencode_component(v)
                    )
                })
                .collect();
            let body = encoded.join("&");
            cfg.push_str(&format!("data-raw = {}\n", escape_curl_config_value(&body)));
        }
        cfg.push_str("write-out = \"\\n%{http_code}\"\n");
        cfg
    }
}

impl HttpTransport for CurlHttpTransport {
    fn execute(&self, req: &HttpRequest) -> Result<HttpResponse, HttpTransportError> {
        let cfg = self.build_curl_stdin_config(req);
        let mut child = Command::new(&self.binary)
            .args(["--config", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| HttpTransportError::Connection(format!("failed to spawn curl: {e}")))?;

        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(cfg.as_bytes())
                .map_err(|e| HttpTransportError::Connection(format!("curl stdin write: {e}")))?;
        }

        let mut stdout_pipe = child
            .stdout
            .take()
            .ok_or_else(|| HttpTransportError::Connection("missing curl stdout".into()))?;
        let mut stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| HttpTransportError::Connection("missing curl stderr".into()))?;

        let out_t = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout_pipe.read_to_end(&mut buf);
            buf
        });
        let err_t = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr_pipe.read_to_end(&mut buf);
            buf
        });

        let deadline = Instant::now() + self.timeout + Duration::from_secs(2);
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = out_t.join();
                        let _ = err_t.join();
                        return Err(HttpTransportError::Timeout(
                            "curl process exceeded hard timeout".into(),
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(HttpTransportError::Connection(e.to_string()));
                }
            }
        };

        let stdout = out_t.join().unwrap_or_default();
        let stderr = String::from_utf8_lossy(&err_t.join().unwrap_or_default()).into_owned();
        let code = status.code().unwrap_or(-1);
        if code != 0 {
            return match code {
                28 => Err(HttpTransportError::Timeout(stderr.trim().to_string())),
                35 | 51 | 58 | 60 => Err(HttpTransportError::Tls(stderr.trim().to_string())),
                _ => Err(HttpTransportError::Connection(format!(
                    "curl exit {code}: {}",
                    stderr.trim()
                ))),
            };
        }

        let split_pos = stdout
            .iter()
            .rposition(|&b| b == b'\n')
            .ok_or_else(|| HttpTransportError::Connection("missing HTTP status trailer".into()))?;
        let status_str = std::str::from_utf8(&stdout[split_pos + 1..])
            .map_err(|e| HttpTransportError::Connection(e.to_string()))?
            .trim();
        let http_status: u16 = status_str.parse().map_err(|e| {
            HttpTransportError::Connection(format!("bad HTTP status '{status_str}': {e}"))
        })?;

        Ok(HttpResponse {
            status: http_status,
            body: stdout[..split_pos].to_vec(),
        })
    }
}
