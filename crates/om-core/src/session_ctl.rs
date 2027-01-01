//! Broker session login, logout, and unified live-feed credential management (`ACC-1`, `ADR-15`, `SEC-1`).
//!
//! Architectural invariants:
//! - OAuth loopback waits and HTTPS token exchanges NEVER execute on the account actor thread, so
//!   Halt, Cancel, Flatten, and reconciliation stay responsive while a browser login is pending.
//! - Login binds the configured registered loopback port (default `8787`, redirect URL
//!   `http://127.0.0.1:8787/callback`), starts the callback waiter in the background, and returns
//!   the CSRF-bound `login_url` immediately so the operator can open it in their browser.
//! - One unified `KiteSessionManager` Keychain bundle (`om:<account>:kite_session`) feeds login,
//!   `session status`, logout, and the live Kite WebSocket driver (started on login, stopped on
//!   logout without restarting the daemon).

use chrono::{DateTime, Utc};
use om_broker::{
    generate_oauth_state, BrokerError, HttpTransport, KiteSessionManager, OAuthCallbackListener,
    SessionInfo,
};
use om_domain::TradingMode;
use om_storage::{SecretStore, SecretString};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use tokio::sync::watch;

/// Default registered loopback callback port for Zerodha Kite Connect OAuth redirects
/// (`http://127.0.0.1:8787/callback`). Override via `OM_KITE_CALLBACK_PORT`.
pub const DEFAULT_KITE_CALLBACK_PORT: u16 = 8787;

/// Secret-free credentials wrapper used internally by `FeedSupervisor` to start/stop `KiteWsDriver`.
#[derive(Clone)]
pub struct LiveFeedAuth {
    pub api_key: SecretString,
    pub access_token: SecretString,
}

/// Immediate, secret-free response returned when a login flow starts (`ACC-1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionLoginStart {
    pub account_id: String,
    pub mode: TradingMode,
    pub status: String,
    pub login_url: String,
    pub callback_url: String,
    pub timeout_secs: u64,
}

/// Secret-free summary returned to `tt session logout`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionLogoutResult {
    pub account_id: String,
    pub mode: TradingMode,
    pub logged_out: bool,
    pub session: SessionInfo,
}

/// Callback invoked off-actor once an asynchronous login exchange finishes (success or failure).
pub type LoginAuditHook = Arc<dyn Fn(&str, TradingMode, Result<&SessionInfo, &str>) + Send + Sync>;

/// Abstraction over broker session login/logout/status.
pub trait SessionController: Send + Sync {
    /// Starts an asynchronous OAuth login on a background thread and returns the `login_url`
    /// immediately so neither the account actor nor the CLI blocks waiting for the browser.
    fn start_login(
        &self,
        account_id: &str,
        mode: TradingMode,
        timeout: Duration,
        now_utc: DateTime<Utc>,
    ) -> Result<SessionLoginStart, BrokerError>;

    /// Deletes the active broker session from the OS secure store and disconnects the live feed.
    fn logout(
        &self,
        account_id: &str,
        mode: TradingMode,
        now_utc: DateTime<Utc>,
    ) -> Result<SessionLogoutResult, BrokerError>;

    /// Returns the authoritative broker session status from the unified Keychain bundle.
    fn session_info(
        &self,
        account_id: &str,
        mode: TradingMode,
        now_utc: DateTime<Utc>,
    ) -> Result<SessionInfo, BrokerError>;

    /// Returns the most recent background login error, if any, for diagnostics.
    fn last_login_error(&self) -> Option<String> {
        None
    }
}

/// Production Kite Connect OAuth session controller (`ACC-1`, `ADR-15`).
///
/// Enforces CSRF `state` binding, fixed/configured loopback callback port, pinned `user_id`
/// validation, Keychain-only secret storage, and live-feed auth watch notifications.
pub struct KiteOAuthSessionController {
    secret_store: Arc<dyn SecretStore>,
    transport: Arc<dyn HttpTransport>,
    callback_port: u16,
    expiry_ist_hhmm: String,
    expected_user_id: Option<String>,
    api_base_url: Option<String>,
    feed_auth_tx: Option<watch::Sender<Option<LiveFeedAuth>>>,
    audit_hook: Option<LoginAuditHook>,
    last_login_error: Arc<Mutex<Option<String>>>,
    /// Monotonic epoch incremented on every `start_login` and `logout`, serializing credential
    /// commit + live-feed notification against logout so an in-flight callback can NEVER commit a
    /// token or restart the feed after logout (`X2-2`).
    auth_epoch: Arc<Mutex<u64>>,
}

impl KiteOAuthSessionController {
    pub fn new(secret_store: Arc<dyn SecretStore>, transport: Arc<dyn HttpTransport>) -> Self {
        Self {
            secret_store,
            transport,
            callback_port: DEFAULT_KITE_CALLBACK_PORT,
            expiry_ist_hhmm: "06:00".into(),
            expected_user_id: None,
            api_base_url: None,
            feed_auth_tx: None,
            audit_hook: None,
            last_login_error: Arc::new(Mutex::new(None)),
            auth_epoch: Arc::new(Mutex::new(0)),
        }
    }

    pub fn with_callback_port(mut self, port: u16) -> Self {
        self.callback_port = port;
        self
    }

    pub fn with_expected_user_id(mut self, user_id: impl Into<String>) -> Self {
        self.expected_user_id = Some(user_id.into());
        self
    }

    pub fn with_api_base_url(mut self, url: impl Into<String>) -> Self {
        self.api_base_url = Some(url.into());
        self
    }

    pub fn with_feed_auth_channel(mut self, tx: watch::Sender<Option<LiveFeedAuth>>) -> Self {
        self.feed_auth_tx = Some(tx);
        self
    }

    pub fn with_audit_hook(mut self, hook: LoginAuditHook) -> Self {
        self.audit_hook = Some(hook);
        self
    }

    /// Loads active `(api_key, access_token)` from the unified `KiteSessionManager` Keychain bundle.
    pub fn load_active_feed_auth(
        &self,
        account_id: &str,
        mode: TradingMode,
        now_utc: DateTime<Utc>,
    ) -> Option<LiveFeedAuth> {
        let mgr = self.build_manager(account_id, mode).ok()?;
        let (api_key, access_token) = mgr.load_active_auth(now_utc).ok()?;
        Some(LiveFeedAuth {
            api_key,
            access_token,
        })
    }

    fn build_manager(
        &self,
        account_id: &str,
        mode: TradingMode,
    ) -> Result<KiteSessionManager<'_>, BrokerError> {
        let mut mgr = KiteSessionManager::new(
            account_id,
            mode,
            &self.expiry_ist_hhmm,
            self.secret_store.as_ref(),
        )?;
        if let Some(ref uid) = self.expected_user_id {
            mgr = mgr.with_expected_user_id(uid);
        }
        if let Some(ref base) = self.api_base_url {
            mgr = mgr.with_api_base_url(base);
        }
        Ok(mgr)
    }
}

impl SessionController for KiteOAuthSessionController {
    fn start_login(
        &self,
        account_id: &str,
        mode: TradingMode,
        timeout: Duration,
        _now_utc: DateTime<Utc>,
    ) -> Result<SessionLoginStart, BrokerError> {
        let mgr = self.build_manager(account_id, mode)?;
        let state = generate_oauth_state();
        let login_url = mgr.build_login_url_with_state(&state)?;
        let listener = OAuthCallbackListener::bind(self.callback_port)?;
        let actual_port = listener.local_addr().port();
        let callback_url = format!("http://127.0.0.1:{actual_port}/callback");

        if let Ok(mut guard) = self.last_login_error.lock() {
            *guard = None;
        }
        let my_epoch = {
            let mut ep = self.auth_epoch.lock().expect("auth_epoch lock");
            *ep = ep.wrapping_add(1);
            *ep
        };

        // Move callback wait + token exchange onto a dedicated background thread so neither the
        // IPC response nor the account actor (Halt/Cancel/Flatten) ever blocks!
        let account_owned = account_id.to_string();
        let store = Arc::clone(&self.secret_store);
        let transport = Arc::clone(&self.transport);
        let expiry = self.expiry_ist_hhmm.clone();
        let expected_uid = self.expected_user_id.clone();
        let api_base = self.api_base_url.clone();
        let feed_tx = self.feed_auth_tx.clone();
        let audit_hook = self.audit_hook.clone();
        let err_slot = Arc::clone(&self.last_login_error);
        let auth_epoch = Arc::clone(&self.auth_epoch);

        thread::Builder::new()
            .name(format!("om-oauth-{account_owned}"))
            .spawn(move || {
                let outcome: Result<SessionInfo, BrokerError> = (|| {
                    let request_token =
                        listener.wait_for_request_token_with_state(timeout, Some(&state))?;
                    if *auth_epoch.lock().expect("auth_epoch lock") != my_epoch {
                        return Err(BrokerError::SessionExpired(
                            "pending OAuth login was invalidated by logout or a newer login".into(),
                        ));
                    }
                    let mut mgr =
                        KiteSessionManager::new(&account_owned, mode, &expiry, store.as_ref())?;
                    if let Some(ref uid) = expected_uid {
                        mgr = mgr.with_expected_user_id(uid);
                    }
                    if let Some(ref base) = api_base {
                        mgr = mgr.with_api_base_url(base);
                    }
                    let now = Utc::now();
                    // Network exchange runs off-lock with ZERO Keychain writes (`X2-2`, `C3-2`).
                    let exchanged =
                        mgr.fetch_exchanged_session(transport.as_ref(), &request_token, now)?;
                    // Validate epoch under lock BEFORE committing credentials to Keychain or
                    // activating the live feed so a stale attempt never overwrites or clears a
                    // newer login or resurrects a logged-out session.
                    let epoch_guard = auth_epoch.lock().expect("auth_epoch lock");
                    if *epoch_guard != my_epoch {
                        return Err(BrokerError::SessionExpired(
                            "OAuth login invalidated by logout or newer login during token exchange"
                                .into(),
                        ));
                    }
                    let info = mgr.commit_exchanged_session(exchanged, now)?;
                    if let Some(ref tx) = feed_tx {
                        if let Ok((api_key, access_token)) = mgr.load_active_auth(now) {
                            let _ = tx.send(Some(LiveFeedAuth {
                                api_key,
                                access_token,
                            }));
                        }
                    }
                    drop(epoch_guard);
                    Ok(info)
                })();

                match outcome {
                    Ok(info) => {
                        if let Ok(mut guard) = err_slot.lock() {
                            *guard = None;
                        }
                        if let Some(hook) = audit_hook {
                            hook(&account_owned, mode, Ok(&info));
                        }
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        if let Ok(mut guard) = err_slot.lock() {
                            *guard = Some(msg.clone());
                        }
                        if let Some(hook) = audit_hook {
                            hook(&account_owned, mode, Err(&msg));
                        }
                    }
                }
            })
            .map_err(|e| BrokerError::Connectivity(format!("failed to spawn OAuth waiter: {e}")))?;

        Ok(SessionLoginStart {
            account_id: account_id.to_string(),
            mode,
            status: "pending".into(),
            login_url,
            callback_url,
            timeout_secs: timeout.as_secs(),
        })
    }

    fn logout(
        &self,
        account_id: &str,
        mode: TradingMode,
        now_utc: DateTime<Utc>,
    ) -> Result<SessionLogoutResult, BrokerError> {
        let mut epoch_guard = self.auth_epoch.lock().expect("auth_epoch lock");
        *epoch_guard = epoch_guard.wrapping_add(1);
        let mut mgr = self.build_manager(account_id, mode)?;
        mgr.clear_session()?;
        if let Some(ref tx) = self.feed_auth_tx {
            let _ = tx.send(None);
        }
        let session = mgr.session_info(now_utc);
        drop(epoch_guard);
        Ok(SessionLogoutResult {
            account_id: account_id.to_string(),
            mode,
            logged_out: true,
            session,
        })
    }

    fn session_info(
        &self,
        account_id: &str,
        mode: TradingMode,
        now_utc: DateTime<Utc>,
    ) -> Result<SessionInfo, BrokerError> {
        let mgr = self.build_manager(account_id, mode)?;
        Ok(mgr.session_info(now_utc))
    }

    fn last_login_error(&self) -> Option<String> {
        self.last_login_error.lock().ok().and_then(|g| g.clone())
    }
}

/// Supervises a live market-data feed task across login/logout credential transitions (`C1-8`, `X1-17`).
///
/// Whenever `auth_rx` holds `Some(auth)`, spawns the feed driver via `spawn_driver`. When a new
/// credential arrives (re-login) or `None` is published (logout), cancels the prior driver via its
/// shutdown watch channel and waits for it to stop before starting a replacement (if any).
pub async fn supervise_feed<F>(
    mut auth_rx: watch::Receiver<Option<LiveFeedAuth>>,
    mut shutdown: watch::Receiver<bool>,
    mut spawn_driver: F,
) where
    F: FnMut(LiveFeedAuth, watch::Receiver<bool>) -> tokio::task::JoinHandle<()>,
{
    let mut active: Option<(watch::Sender<bool>, tokio::task::JoinHandle<()>)> = None;

    // Start immediately if a valid session already exists at daemon boot.
    let initial = auth_rx.borrow().clone();
    restart_driver(initial, &mut active, &mut spawn_driver).await;

    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            changed = auth_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let next = auth_rx.borrow().clone();
                restart_driver(next, &mut active, &mut spawn_driver).await;
            }
        }
    }

    stop_driver(&mut active).await;
}

async fn restart_driver<F>(
    auth: Option<LiveFeedAuth>,
    active: &mut Option<(watch::Sender<bool>, tokio::task::JoinHandle<()>)>,
    spawn_driver: &mut F,
) where
    F: FnMut(LiveFeedAuth, watch::Receiver<bool>) -> tokio::task::JoinHandle<()>,
{
    stop_driver(active).await;
    if let Some(auth) = auth {
        let (stop_tx, stop_rx) = watch::channel(false);
        let handle = spawn_driver(auth, stop_rx);
        *active = Some((stop_tx, handle));
    }
}

async fn stop_driver(active: &mut Option<(watch::Sender<bool>, tokio::task::JoinHandle<()>)>) {
    if let Some((stop_tx, handle)) = active.take() {
        let _ = stop_tx.send(true);
        let _ = handle.await;
    }
}
