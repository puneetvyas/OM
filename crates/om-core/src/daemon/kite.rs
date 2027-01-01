//! Starting the live Kite price feed.

use super::secrets;
use om_core::{KiteWsDriver, MarketHub, KITE_WS_URL};

use std::sync::Arc;
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// Starts the feed if an API key and an access token are available.
pub fn start(
    api_key: Option<&str>,
    account_id: &str,
    hub: &Arc<MarketHub>,
    shutdown: watch::Receiver<bool>,
) -> Option<JoinHandle<()>> {
    let api_key = api_key?;
    let Some(token) = secrets::kite_access_token(account_id) else {
        eprintln!("om-core: OM_KITE_API_KEY is set but no access token is stored; no live prices");
        return None;
    };
    let url = format!(
        "{KITE_WS_URL}?api_key={api_key}&access_token={}",
        token.expose_secret()
    );
    Some(tokio::spawn(
        KiteWsDriver::new(url, Arc::clone(hub)).run(shutdown),
    ))
}
