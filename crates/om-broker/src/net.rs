use crate::adapter::{
    BrokerError, HttpMethod, HttpRequest, HttpResponse, HttpTransport, HttpTransportError,
};
use chrono::{DateTime, Utc};
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, ToSocketAddrs, UdpSocket};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::process::CommandExt;

#[cfg(unix)]
extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

/// Kills an entire Unix process group (`SIGKILL`) so grandchild processes cannot hold stdout/stderr pipes open.
#[cfg(unix)]
pub(crate) fn kill_process_group(child_pid: u32) {
    if child_pid > 0 && child_pid <= i32::MAX as u32 {
        // Negative PID targets the entire process group created via `process_group(0)`.
        unsafe {
            let _ = kill(-(child_pid as i32), 9);
        }
    }
}

#[cfg(not(unix))]
pub(crate) fn kill_process_group(_child_pid: u32) {}

/// NTP epoch (1900-01-01) to Unix epoch (1970-01-01) offset in seconds (RFC 4330).
const NTP_TO_UNIX_EPOCH_SECS: u64 = 2_208_988_800;

/// Loopback OAuth callback server receiving Zerodha's `GET /callback?request_token=...&status=success`
/// browser redirect (`ACC-1`). Binds strictly to `127.0.0.1` so it is never exposed on the LAN.
///
/// Resilient against browser speculative preconnects (open+close with 0 bytes) and stray requests
/// to non-`/callback` paths (returns 404 and keeps waiting, R2-SF3).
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

    /// Waits up to `timeout` for Zerodha's `/callback?status=success&request_token=...` redirect.
    pub fn wait_for_request_token(&self, timeout: Duration) -> Result<String, BrokerError> {
        self.wait_for_request_token_with_state(timeout, None)
    }

    /// Waits up to `timeout` for Zerodha's `/callback?status=success&request_token=...` redirect,
    /// optionally enforcing a per-login `state` token passed via Kite's `redirect_params` (R3-M2).
    pub fn wait_for_request_token_with_state(
        &self,
        timeout: Duration,
        expected_state: Option<&str>,
    ) -> Result<String, BrokerError> {
        let deadline = Instant::now() + timeout;
        loop {
            if Instant::now() >= deadline {
                return Err(BrokerError::Connectivity(format!(
                    "OAuth callback timed out after {}ms",
                    timeout.as_millis()
                )));
            }
            match self.listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let mut buf = Vec::with_capacity(1024);
                    let mut chunk = [0u8; 512];
                    let mut saw_newline = false;
                    while buf.len() < 4096 {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            break;
                        }
                        let read_timeout = remaining
                            .min(Duration::from_secs(2))
                            .max(Duration::from_millis(20));
                        let _ = stream.set_read_timeout(Some(read_timeout));
                        match stream.read(&mut chunk) {
                            Ok(0) => break,
                            Ok(n) => {
                                buf.extend_from_slice(&chunk[..n]);
                                if buf.contains(&b'\n') {
                                    saw_newline = true;
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    if buf.is_empty() || !saw_newline {
                        // R2-SF3: Ignore speculative/empty/incomplete browser preconnects and keep waiting.
                        continue;
                    }
                    let req_text = String::from_utf8_lossy(&buf);
                    let first_line = req_text.lines().next().unwrap_or("");
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let target = parts.next().unwrap_or("");
                    if !method.eq_ignore_ascii_case("GET") {
                        let _ = stream.write_all(
                            b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                        continue;
                    }
                    let path = target.split_once('?').map_or(target, |(p, _)| p);

                    // R2-SF3: Only `/callback` is handled; stray paths (e.g. `/favicon.ico`) get 404 and keep waiting.
                    if path != "/callback" {
                        let _ = stream.write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                        continue;
                    }

                    match parse_oauth_callback_target_with_state(target, expected_state) {
                        Ok(token) => {
                            let html = "<!doctype html><html><body><h2>OM sign-in received</h2><p>You may close this tab and return to OM.</p></body></html>";
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                                html.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            return Ok(token);
                        }
                        Err(err @ BrokerError::SessionExpired(_)) => {
                            // Explicit broker login failure (e.g. status=cancelled/error): abort cleanly.
                            let body = format!("OM OAuth callback error: {err}");
                            let resp = format!(
                                "HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            return Err(err);
                        }
                        Err(err) => {
                            // Stray/malformed `/callback` probe without status=success: return 400 and keep waiting!
                            let body = format!("Invalid callback request: {err}");
                            let resp = format!(
                                "HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            continue;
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

/// Strictly validates an OAuth redirect target: requires path `"/callback"`, explicit `status=success`,
/// and a non-empty `request_token` (R2-SF3).
pub fn parse_oauth_callback_target(target: &str) -> Result<String, BrokerError> {
    parse_oauth_callback_target_with_state(target, None)
}

/// Strictly validates an OAuth redirect target with optional CSRF/session-binding `state` check
/// echoed back via Zerodha's `redirect_params` (R2-SF3, R3-M2).
pub fn parse_oauth_callback_target_with_state(
    target: &str,
    expected_state: Option<&str>,
) -> Result<String, BrokerError> {
    let (path, query) = target
        .split_once('?')
        .ok_or_else(|| BrokerError::InvalidInput("OAuth callback missing query string".into()))?;
    if path != "/callback" {
        return Err(BrokerError::InvalidInput(format!(
            "OAuth callback path must be '/callback', got '{path}'"
        )));
    }
    let mut request_token: Option<String> = None;
    let mut status: Option<String> = None;
    let mut state: Option<String> = None;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            let decoded = percent_decode(v);
            match k {
                "request_token" if !decoded.is_empty() => request_token = Some(decoded),
                "status" => status = Some(decoded),
                "state" if !decoded.is_empty() => state = Some(decoded),
                _ => {}
            }
        }
    }
    if let Some(exp_state) = expected_state {
        match state.as_deref() {
            Some(actual) if actual == exp_state => {}
            Some(_) => {
                return Err(BrokerError::InvalidInput(
                    "OAuth callback state mismatch (possible cross-session/CSRF redirect)".into(),
                ));
            }
            None => {
                return Err(BrokerError::InvalidInput(
                    "OAuth callback missing required state parameter".into(),
                ));
            }
        }
    }
    match status.as_deref() {
        Some(st) if st.eq_ignore_ascii_case("success") => {}
        Some(other) => {
            return Err(BrokerError::SessionExpired(format!(
                "Zerodha login callback returned status='{other}'"
            )));
        }
        None => {
            return Err(BrokerError::InvalidInput(
                "OAuth callback missing required status=success".into(),
            ));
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

/// Maximum SNTP round-trip delay accepted as a trustworthy clock measurement (R3-2).
/// An asymmetric RTT above 1000ms introduces >±500ms offset uncertainty.
pub const MAX_SNTP_ROUND_TRIP_DELAY_MS: u64 = 1_000;

/// Measured RFC 4330 SNTP clock result compensating for network round-trip delay (R2-SF7, R3-2, R4-2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SntpMeasurement {
    /// Local UTC timestamp `T4` when this SNTP measurement was taken (used to reject stale measurements).
    pub measured_utc: DateTime<Utc>,
    /// Estimated authoritative UTC clock at T4 (`measured_utc + offset_ms`).
    pub reference_utc: DateTime<Utc>,
    /// RFC 4330 clock offset `theta = ((T2 - T1) + (T3 - T4)) / 2` in milliseconds.
    pub offset_ms: i64,
    /// RFC 4330 round-trip delay `delta = (T4 - T1) - (T3 - T2)` in milliseconds.
    pub round_trip_delay_ms: u64,
    pub stratum: u8,
}

impl SntpMeasurement {
    /// Convenience constructor for callers/tests building a measurement from a measured offset.
    pub fn from_offset_ms(
        offset_ms: i64,
        round_trip_delay_ms: u64,
        measured_at_utc: DateTime<Utc>,
    ) -> Self {
        Self {
            measured_utc: measured_at_utc,
            reference_utc: measured_at_utc + chrono::Duration::milliseconds(offset_ms),
            offset_ms,
            round_trip_delay_ms,
            stratum: 2,
        }
    }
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

    /// Queries the SNTP server, verifies peer address, LI != 3, stratum 1..=15, and echoed T1
    /// originate timestamp, and returns the round-trip-compensated `SntpMeasurement` (R2-SF7).
    pub fn query_measurement(&self) -> Result<SntpMeasurement, BrokerError> {
        let target_addr: SocketAddr = self
            .server
            .to_socket_addrs()
            .map_err(|e| BrokerError::Connectivity(format!("SNTP resolve failed: {e}")))?
            .next()
            .ok_or_else(|| {
                BrokerError::Connectivity("SNTP server resolved to no addresses".into())
            })?;

        let bind_addr = if target_addr.is_ipv6() {
            "[::]:0"
        } else {
            "0.0.0.0:0"
        };
        let sock = UdpSocket::bind(bind_addr)
            .map_err(|e| BrokerError::Connectivity(format!("SNTP bind failed: {e}")))?;
        sock.set_read_timeout(Some(self.timeout))
            .map_err(|e| BrokerError::Connectivity(e.to_string()))?;
        sock.set_write_timeout(Some(self.timeout))
            .map_err(|e| BrokerError::Connectivity(e.to_string()))?;

        let t1 = Utc::now();
        let t1_wire = utc_to_ntp_bytes(t1);
        let mut req = [0u8; 48];
        req[0] = 0x23; // LI=0, VN=4, Mode=3 (Client)
        req[40..48].copy_from_slice(&t1_wire);

        sock.send_to(&req, target_addr)
            .map_err(|e| BrokerError::Connectivity(format!("SNTP send failed: {e}")))?;

        let deadline = Instant::now() + self.timeout;
        let mut resp = [0u8; 48];
        let t4 = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(BrokerError::Connectivity(
                    "SNTP timed out waiting for target server reply".into(),
                ));
            }
            sock.set_read_timeout(Some(remaining))
                .map_err(|e| BrokerError::Connectivity(e.to_string()))?;
            let (n, peer) = sock
                .recv_from(&mut resp)
                .map_err(|e| BrokerError::Connectivity(format!("SNTP recv failed: {e}")))?;
            // R2-SF7: Verify who replied; ignore unsolicited datagrams from other hosts.
            if peer != target_addr {
                continue;
            }
            if n < 48 {
                return Err(BrokerError::Parse(format!(
                    "truncated SNTP packet: {n} bytes"
                )));
            }
            break Utc::now();
        };

        decode_sntp_measurement(&resp, &t1_wire, t1, t4)
    }

    /// Convenience helper returning the delay-compensated authoritative UTC time.
    pub fn query_utc(&self) -> Result<DateTime<Utc>, BrokerError> {
        Ok(self.query_measurement()?.reference_utc)
    }
}

fn utc_to_ntp_bytes(dt: DateTime<Utc>) -> [u8; 8] {
    let ntp_secs = (dt.timestamp() as u64 + NTP_TO_UNIX_EPOCH_SECS) as u32;
    let ntp_frac =
        (((u64::from(dt.timestamp_subsec_nanos()) << 32) + 500_000_000) / 1_000_000_000) as u32;
    let mut out = [0u8; 8];
    out[0..4].copy_from_slice(&ntp_secs.to_be_bytes());
    out[4..8].copy_from_slice(&ntp_frac.to_be_bytes());
    out
}

fn ntp_bytes_to_utc(bytes: &[u8]) -> Result<DateTime<Utc>, BrokerError> {
    let ntp_secs = u64::from(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
    let ntp_frac = u64::from(u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]));
    if ntp_secs < NTP_TO_UNIX_EPOCH_SECS {
        return Err(BrokerError::Parse(format!(
            "SNTP timestamp precedes Unix epoch ({ntp_secs})"
        )));
    }
    let mut unix_secs = (ntp_secs - NTP_TO_UNIX_EPOCH_SECS) as i64;
    let mut nanos = ((ntp_frac * 1_000_000_000 + (1u64 << 31)) >> 32) as u32;
    if nanos >= 1_000_000_000 {
        unix_secs += 1;
        nanos -= 1_000_000_000;
    }
    DateTime::<Utc>::from_timestamp(unix_secs, nanos)
        .ok_or_else(|| BrokerError::Parse("SNTP timestamp out of range".into()))
}

/// Validates and decodes an RFC 4330 SNTP server reply packet with full LI/stratum/originate
/// checks and round-trip offset computation (R2-SF7).
pub fn decode_sntp_measurement(
    pkt: &[u8; 48],
    expected_originate_t1: &[u8; 8],
    t1: DateTime<Utc>,
    t4: DateTime<Utc>,
) -> Result<SntpMeasurement, BrokerError> {
    let li = (pkt[0] >> 6) & 0x03;
    let mode = pkt[0] & 0x07;
    let stratum = pkt[1];

    if li == 3 {
        return Err(BrokerError::Parse(
            "SNTP server reports unsynchronized clock alarm (LI=3)".into(),
        ));
    }
    if mode != 4 {
        return Err(BrokerError::Parse(format!(
            "SNTP packet has unexpected mode={mode} (expected 4)"
        )));
    }
    if stratum == 0 || stratum >= 16 {
        return Err(BrokerError::Parse(format!(
            "SNTP server has invalid/unsynchronized stratum={stratum} (expected 1..=15)"
        )));
    }
    if &pkt[24..32] != expected_originate_t1 {
        return Err(BrokerError::Parse(
            "SNTP originate timestamp mismatch (possible spoofed/stale reply)".into(),
        ));
    }

    let t2 = ntp_bytes_to_utc(&pkt[32..40])?;
    let t3 = ntp_bytes_to_utc(&pkt[40..48])?;
    if t3 < t2 {
        return Err(BrokerError::Parse(
            "SNTP server transmit timestamp precedes receive timestamp (t3 < t2)".into(),
        ));
    }

    // RFC 4330:
    // offset theta = ((T2 - T1) + (T3 - T4)) / 2
    // delay  delta = (T4 - T1) - (T3 - T2)
    let d1 = (t2 - t1).num_milliseconds();
    let d2 = (t3 - t4).num_milliseconds();
    let offset_ms = (d1 + d2) / 2;
    let delay_ms = ((t4 - t1).num_milliseconds() - (t3 - t2).num_milliseconds()).max(0) as u64;
    let reference_utc = t4 + chrono::Duration::milliseconds(offset_ms);

    Ok(SntpMeasurement {
        measured_utc: t4,
        reference_utc,
        offset_ms,
        round_trip_delay_ms: delay_ms,
        stratum,
    })
}

/// Decodes just the validated Transmit Timestamp from a standalone SNTP server packet (rejects LI=3 & stratum 0/16+).
pub fn decode_sntp_transmit_utc(pkt: &[u8; 48]) -> Result<DateTime<Utc>, BrokerError> {
    let li = (pkt[0] >> 6) & 0x03;
    let mode = pkt[0] & 0x07;
    let stratum = pkt[1];
    if li == 3 || mode != 4 || stratum == 0 || stratum >= 16 {
        return Err(BrokerError::Parse(format!(
            "invalid/unsynchronized SNTP packet (li={li}, mode={mode}, stratum={stratum})"
        )));
    }
    ntp_bytes_to_utc(&pkt[40..48])
}

/// Encodes a valid RFC 4330 48-byte SNTP server reply echoing `originate_t1_wire` with `recv_t2` & `xmit_t3`.
pub fn encode_sntp_server_reply_for_request(
    req: &[u8; 48],
    recv_t2: DateTime<Utc>,
    xmit_t3: DateTime<Utc>,
) -> [u8; 48] {
    let mut pkt = [0u8; 48];
    pkt[0] = 0x24; // LI=0, VN=4, Mode=4 (Server)
    pkt[1] = 2; // Stratum 2
    pkt[24..32].copy_from_slice(&req[40..48]); // Echo client T1 as Originate Timestamp
    pkt[32..40].copy_from_slice(&utc_to_ntp_bytes(recv_t2));
    pkt[40..48].copy_from_slice(&utc_to_ntp_bytes(xmit_t3));
    pkt
}

/// Convenience encoder for standalone tests where T2 == T3 == `now_utc`.
pub fn encode_sntp_server_reply(now_utc: DateTime<Utc>) -> [u8; 48] {
    let req = [0u8; 48];
    encode_sntp_server_reply_for_request(&req, now_utc, now_utc)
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

/// Production HTTPS `HttpTransport` backed by `/usr/bin/curl`:
/// - Passes `-q` as the **very first argument** to ignore `~/.curlrc` (preventing silent `retry = N` duplicate orders, R2-MF2).
/// - Uses absolute `/usr/bin/curl` on Unix (no PATH hijacking).
/// - Sets `retry = 0` and `compressed` (for gzipped `/instruments` downloads) in stdin `--config -` (secrets never in argv).
/// - Kills the entire process group on timeout and bounds pipe-reader waits.
#[derive(Debug, Clone)]
pub struct CurlHttpTransport {
    pub binary: String,
    pub timeout: Duration,
}

impl Default for CurlHttpTransport {
    fn default() -> Self {
        #[cfg(unix)]
        let binary = "/usr/bin/curl".to_string();
        #[cfg(not(unix))]
        let binary = "curl".to_string();
        Self {
            binary,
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
    /// Fixed command-line arguments passed to curl (`-q` MUST be first to disable `~/.curlrc`).
    pub fn cli_args() -> [&'static str; 3] {
        ["-q", "--config", "-"]
    }

    pub fn build_curl_stdin_config(&self, req: &HttpRequest) -> String {
        let mut cfg = String::new();
        let method = match req.method {
            HttpMethod::Get => "GET",
            HttpMethod::Post => "POST",
            HttpMethod::Put => "PUT",
            HttpMethod::Delete => "DELETE",
        };
        cfg.push_str("silent\nshow-error\ncompressed\ngloboff\nretry = 0\n");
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
        let mut cmd = Command::new(&self.binary);
        cmd.args(Self::cli_args())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        cmd.process_group(0);

        let mut child = cmd
            .spawn()
            .map_err(|e| HttpTransportError::Connection(format!("failed to spawn curl: {e}")))?;
        let pid = child.id();

        if let Some(mut stdin) = child.stdin.take() {
            if let Err(e) = stdin.write_all(cfg.as_bytes()) {
                drop(stdin);
                kill_process_group(pid);
                let _ = child.kill();
                let _ = child.wait();
                return Err(HttpTransportError::Connection(format!(
                    "curl stdin write: {e}"
                )));
            }
        }

        let mut stdout_pipe = child
            .stdout
            .take()
            .ok_or_else(|| HttpTransportError::Connection("missing curl stdout".into()))?;
        let mut stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| HttpTransportError::Connection("missing curl stderr".into()))?;

        let (out_tx, out_rx) = mpsc::channel();
        let (err_tx, err_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout_pipe.read_to_end(&mut buf);
            let _ = out_tx.send(buf);
        });
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr_pipe.read_to_end(&mut buf);
            let _ = err_tx.send(buf);
        });

        let deadline = Instant::now() + self.timeout + Duration::from_secs(2);
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        kill_process_group(pid);
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = out_rx.recv_timeout(Duration::from_millis(100));
                        let _ = err_rx.recv_timeout(Duration::from_millis(100));
                        return Err(HttpTransportError::Timeout(
                            "curl process exceeded hard timeout".into(),
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => {
                    kill_process_group(pid);
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(HttpTransportError::Connection(e.to_string()));
                }
            }
        };

        let stdout = match out_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(b) => b,
            Err(_) => {
                kill_process_group(pid);
                return Err(HttpTransportError::Timeout(
                    "curl stdout pipe did not close after process exit".into(),
                ));
            }
        };
        let stderr_bytes = match err_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(b) => b,
            Err(_) => {
                kill_process_group(pid);
                return Err(HttpTransportError::Timeout(
                    "curl stderr pipe did not close after process exit".into(),
                ));
            }
        };
        let stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();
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
        if http_status == 0 {
            return Err(HttpTransportError::Connection(
                "curl reported HTTP status 000 (no response received)".into(),
            ));
        }

        Ok(HttpResponse {
            status: http_status,
            body: stdout[..split_pos].to_vec(),
        })
    }
}
