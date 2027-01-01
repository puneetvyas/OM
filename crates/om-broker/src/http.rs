//! HTTPS through `/usr/bin/curl`, and the public IP check.

use crate::adapter::{
    BrokerError, HttpMethod, HttpRequest, HttpResponse, HttpTransport, HttpTransportError,
};
use crate::process::kill_process_group;
use std::io::{Read, Write};
use std::net::IpAddr;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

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
        json_body: None,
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
/// - Passes `-q` as the **very first argument** to ignore `~/.curlrc` (preventing silent `retry = N` duplicate orders).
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
        if let Some(ref json) = req.json_body {
            cfg.push_str(&format!("data-raw = {}\n", escape_curl_config_value(json)));
        } else if !req.form_body.is_empty() {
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
