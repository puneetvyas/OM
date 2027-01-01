//! Local page that receives the login redirect.

use crate::adapter::BrokerError;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::time::{Duration, Instant};

/// Loopback OAuth callback server receiving Zerodha's `GET /callback?request_token=...&status=success`
/// browser redirect (`ACC-1`). Binds strictly to `127.0.0.1` so it is never exposed on the LAN.
///
/// Resilient against browser speculative preconnects (open+close with 0 bytes) and stray requests
/// to non-`/callback` paths (returns 404, keeps waiting).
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
    /// optionally enforcing a per-login `state` token passed via Kite's `redirect_params`.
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
                        // Ignore speculative/empty/incomplete browser preconnects and keep waiting.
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

                    // Only `/callback` is handled; stray paths (e.g. `/favicon.ico`) get 404 and keep waiting.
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
/// and a non-empty `request_token`.
pub fn parse_oauth_callback_target(target: &str) -> Result<String, BrokerError> {
    parse_oauth_callback_target_with_state(target, None)
}

/// Strictly validates an OAuth redirect target with optional CSRF/session-binding `state` check
/// echoed back via Zerodha's `redirect_params`.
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
