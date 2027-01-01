//! Kite Connect v3 WebSocket connection (`MKT-4`, `ADR-09`).

use super::hub::MarketHub;
use chrono::Utc;
use futures_util::{Sink, SinkExt, StreamExt};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message;

pub const KITE_WS_URL: &str = "wss://ws.kite.trade";

/// Kite sends a heartbeat every second, so this much silence means the connection is dead.
pub const WS_READ_TIMEOUT_SECS: u64 = 30;

/// A connection that lasts this long resets the reconnect delay.
pub const WS_STABLE_SESSION_SECS: u64 = 10;

const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Delay before the next connection attempt: doubles until a session proves stable.
pub fn next_ws_backoff(
    previous_backoff: Duration,
    session_duration: Duration,
    stable_threshold: Duration,
    max_backoff: Duration,
) -> Duration {
    if session_duration >= stable_threshold {
        Duration::from_secs(1)
    } else {
        (previous_backoff * 2).min(max_backoff)
    }
}

/// Keeps one Kite WebSocket connected and subscribed to what the hub asks for.
pub struct KiteWsDriver {
    /// Contains the API key and access token. Never log it.
    ws_url: String,
    hub: Arc<MarketHub>,
}

enum SessionEnd {
    Shutdown,
    Disconnected,
}

impl KiteWsDriver {
    pub fn new(ws_url: String, hub: Arc<MarketHub>) -> Self {
        Self { ws_url, hub }
    }

    /// Connects and reconnects until `shutdown` becomes `true`.
    pub async fn run(self, mut shutdown: watch::Receiver<bool>) {
        let mut backoff = Duration::from_secs(1);
        while !*shutdown.borrow() {
            let attempt = tokio::select! {
                _ = crate::wait_for_shutdown(&mut shutdown) => return,
                result = tokio_tungstenite::connect_async(&self.ws_url) => result,
            };
            let started = Instant::now();
            // The error is not reported because its text may contain the URL.
            if let Ok((stream, _)) = attempt {
                self.hub.notify_ws_connected(Utc::now(), started);
                match self.run_session(stream, &mut shutdown).await {
                    SessionEnd::Shutdown => return,
                    SessionEnd::Disconnected => self.hub.start_postback_buffering(),
                }
            }
            let session = started.elapsed();
            tokio::select! {
                _ = crate::wait_for_shutdown(&mut shutdown) => return,
                _ = tokio::time::sleep(backoff) => {}
            }
            backoff = next_ws_backoff(
                backoff,
                session,
                Duration::from_secs(WS_STABLE_SESSION_SECS),
                MAX_BACKOFF,
            );
        }
    }

    async fn run_session<S>(
        &self,
        mut stream: tokio_tungstenite::WebSocketStream<S>,
        shutdown: &mut watch::Receiver<bool>,
    ) -> SessionEnd
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let mut wanted = self.hub.watch_subscriptions();
        let mut subscribed = BTreeSet::new();
        // Makes the first pass of the loop send the full set.
        wanted.mark_changed();
        let silence = Duration::from_secs(WS_READ_TIMEOUT_SECS);
        let mut dead_at = tokio::time::Instant::now() + silence;

        loop {
            let message = tokio::select! {
                // Both an explicit stop and loss of the daemon owner end the session.
                _ = crate::wait_for_shutdown(shutdown) => {
                    let _ = tokio::time::timeout(Duration::from_secs(1), stream.close(None)).await;
                    return SessionEnd::Shutdown;
                }
                Ok(()) = wanted.changed() => {
                    let target = Arc::clone(&wanted.borrow_and_update());
                    if sync_subscriptions(&mut stream, &mut subscribed, &target).await.is_err() {
                        return SessionEnd::Disconnected;
                    }
                    continue;
                }
                _ = tokio::time::sleep_until(dead_at) => return SessionEnd::Disconnected,
                message = stream.next() => message,
            };
            dead_at = tokio::time::Instant::now() + silence;
            let (now_utc, now_mono) = (Utc::now(), Instant::now());
            match message {
                // A frame that cannot be parsed is dropped; prices then age into staleness.
                Some(Ok(Message::Binary(bytes))) => {
                    let _ = self.hub.ingest_binary_frame(&bytes, now_utc, now_mono);
                }
                Some(Ok(Message::Text(text))) => {
                    let _ = self.hub.ingest_text_frame(&text, now_utc, now_mono);
                }
                // tungstenite answers pings itself.
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {
                    self.hub.record_heartbeat(now_utc, now_mono);
                }
                Some(Ok(Message::Close(_)) | Err(_)) | None => return SessionEnd::Disconnected,
                Some(Ok(Message::Frame(_))) => {}
            }
        }
    }
}

/// Sends only the difference between what is subscribed and what should be.
async fn sync_subscriptions<W>(
    sink: &mut W,
    subscribed: &mut BTreeSet<u64>,
    target: &BTreeSet<u64>,
) -> Result<(), W::Error>
where
    W: Sink<Message> + Unpin,
{
    let added: Vec<u64> = target.difference(subscribed).copied().collect();
    let removed: Vec<u64> = subscribed.difference(target).copied().collect();
    let mut commands = Vec::new();
    if !removed.is_empty() {
        commands.push(serde_json::json!({ "a": "unsubscribe", "v": removed }));
    }
    if !added.is_empty() {
        commands.push(serde_json::json!({ "a": "subscribe", "v": added }));
        commands.push(serde_json::json!({ "a": "mode", "v": ["full", added] }));
    }
    for command in commands {
        sink.send(Message::Text(command.to_string().into())).await?;
    }
    subscribed.clone_from(target);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use om_broker::MarketCalendar;
    use tokio_tungstenite::{tungstenite::protocol::Role, WebSocketStream};

    #[tokio::test]
    async fn losing_shutdown_owner_stops_an_idle_session() {
        let hub = Arc::new(MarketHub::new(5, MarketCalendar::default(), None));
        let driver = KiteWsDriver::new(String::new(), hub);
        let (socket, _peer) = tokio::io::duplex(4096);
        let stream = WebSocketStream::from_raw_socket(socket, Role::Client, None).await;
        let (stop, mut shutdown) = watch::channel(false);
        let session = tokio::spawn(async move { driver.run_session(stream, &mut shutdown).await });
        tokio::task::yield_now().await;
        drop(stop);
        let end = tokio::time::timeout(Duration::from_secs(1), session)
            .await
            .expect("closed shutdown channel must end the session")
            .unwrap();
        assert!(matches!(end, SessionEnd::Shutdown));
    }
}
