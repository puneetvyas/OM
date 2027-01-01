//! Jobs that run for the daemon's whole life.

use chrono::Utc;
use om_core::{MarketHub, OffPathHistorySink, RetentionPolicy};

use std::sync::Arc;
use std::time::Duration;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::watch;

const RETENTION_INTERVAL: Duration = Duration::from_secs(6 * 3600);

/// Deletes ticks older than the retention period, now and every six hours.
pub async fn prune_history(
    sink: Arc<OffPathHistorySink>,
    policy: RetentionPolicy,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut interval = tokio::time::interval(RETENTION_INTERVAL);
    loop {
        tokio::select! {
            _ = shutdown.changed() => return,
            _ = interval.tick() => {}
        }
        let sink = Arc::clone(&sink);
        let result =
            tokio::task::spawn_blocking(move || sink.apply_retention(policy, Utc::now())).await;
        if let Ok(Err(e)) = result {
            eprintln!("om-core: cannot delete old ticks: {e}");
        }
    }
}

/// Stores one-minute candles once their minute is over.
pub async fn store_candles(hub: Arc<MarketHub>, mut shutdown: watch::Receiver<bool>) {
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            _ = shutdown.changed() => return,
            _ = interval.tick() => hub.store_finished_candles(Utc::now()),
        }
    }
}

/// Requests shutdown on Ctrl-C or `kill`.
pub async fn shut_down_on_signal(shutdown: watch::Sender<bool>) -> Result<(), String> {
    let mut terminate =
        signal(SignalKind::terminate()).map_err(|e| format!("cannot handle SIGTERM: {e}"))?;
    let mut interrupt =
        signal(SignalKind::interrupt()).map_err(|e| format!("cannot handle SIGINT: {e}"))?;
    tokio::spawn(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
        let _ = shutdown.send(true);
    });
    Ok(())
}
