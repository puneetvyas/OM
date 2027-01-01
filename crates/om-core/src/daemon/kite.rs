//! Supervising the live Kite price feed across login and logout (`C1-8`, `X1-17`).

use om_core::{supervise_feed, KiteWsDriver, LiveFeedAuth, MarketHub, KITE_WS_URL};
use std::sync::Arc;
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// Spawns a supervisor that starts `KiteWsDriver` whenever a valid Keychain session is active
/// (at startup or after `tt session login`) and disconnects it immediately on `tt session logout`.
pub fn spawn_supervisor(
    auth_rx: watch::Receiver<Option<LiveFeedAuth>>,
    hub: Arc<MarketHub>,
    shutdown: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(supervise_feed(auth_rx, shutdown, move |auth, stop_rx| {
        let url = format!(
            "{KITE_WS_URL}?api_key={}&access_token={}",
            auth.api_key.expose_secret(),
            auth.access_token.expose_secret()
        );
        let hub = Arc::clone(&hub);
        tokio::spawn(KiteWsDriver::new(url, hub).run(stop_rx))
    }))
}
