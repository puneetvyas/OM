use crate::adapter::{
    BrokerAdapterKind, BrokerError, HttpMethod, HttpRequest, HttpTransport, SessionInfo,
    SessionState,
};
use chrono::{DateTime, Days, Duration, FixedOffset, NaiveTime, TimeZone, Utc};
use om_domain::TradingMode;
use om_storage::{KeychainError, SecretStore, SecretString};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;

pub const KITE_API_BASE_URL: &str = "https://api.kite.trade";
pub const KITE_LOGIN_BASE_URL: &str = "https://kite.zerodha.com/connect/login";

/// Returns the fixed `Asia/Kolkata` offset (`UTC+05:30`; India does not observe DST).
pub fn ist_offset() -> FixedOffset {
    FixedOffset::east_opt(5 * 3600 + 30 * 60).expect("valid IST offset")
}

/// Parses `"HH:MM"` (e.g. `"06:00"`) into a `NaiveTime`.
pub fn parse_ist_hhmm(hhmm: &str) -> Result<NaiveTime, BrokerError> {
    NaiveTime::parse_from_str(hhmm.trim(), "%H:%M")
        .map_err(|e| BrokerError::InvalidInput(format!("invalid IST time '{hhmm}': {e}")))
}

/// Computes the next daily Kite Connect access-token expiry boundary in UTC (default `06:00 IST`).
///
/// - A token created at `05:45 IST` expires at `06:00 IST` the **same** calendar day (15 min later).
/// - A token created at `06:00 IST` or later expires at `06:00 IST` the **next** calendar day.
pub fn compute_next_ist_expiry(
    login_utc: DateTime<Utc>,
    expiry_ist_time: NaiveTime,
) -> DateTime<Utc> {
    let ist = ist_offset();
    let login_ist = login_utc.with_timezone(&ist);
    let today_boundary_naive = login_ist.date_naive().and_time(expiry_ist_time);
    let today_boundary_ist = ist
        .from_local_datetime(&today_boundary_naive)
        .single()
        .expect("fixed offset is unambiguous");

    let expiry_ist = if login_ist < today_boundary_ist {
        today_boundary_ist
    } else {
        let tomorrow = login_ist
            .date_naive()
            .checked_add_days(Days::new(1))
            .expect("valid next calendar day");
        ist.from_local_datetime(&tomorrow.and_time(expiry_ist_time))
            .single()
            .expect("fixed offset is unambiguous")
    };
    expiry_ist.with_timezone(&Utc)
}

/// Generates a random per-login OAuth `state` nonce for binding Zerodha's redirect callback
/// via `redirect_params`.
pub fn generate_oauth_state() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Computes Kite Connect v3 token-exchange SHA-256 checksum: `hex(sha256(api_key + request_token + api_secret))`.
pub fn compute_kite_checksum(api_key: &str, request_token: &str, api_secret: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(api_key.as_bytes());
    hasher.update(request_token.as_bytes());
    hasher.update(api_secret.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// Atomic Keychain session bundle: stores token, `user_id`, expiry, and `signed_out_elsewhere`
/// in ONE Keychain entry so partial write mismatches and restart state loss cannot occur.
#[derive(Clone, Serialize, Deserialize)]
struct PersistedSessionBundle {
    pub access_token: String,
    pub user_id: String,
    pub login_utc: DateTime<Utc>,
    pub expires_utc: DateTime<Utc>,
    #[serde(default)]
    pub signed_out_elsewhere: bool,
}

/// Manages Kite Connect OAuth login URLs, token exchange, OS Keychain secret isolation (`SEC-1`),
/// dedicated pinned `user_id` persistence (survives `clear_session`, fails closed on read errors),
/// in-memory + persisted `signed_out_elsewhere` latch, late-403 token comparison,
/// and continuous `ACC-2` session state tracking.
pub struct KiteSessionManager<'a> {
    account_id: String,
    mode: TradingMode,
    api_base_url: String,
    expiry_ist_time: NaiveTime,
    expiring_soon_window: Duration,
    expected_user_id: Option<String>,
    /// In-memory latch ensuring a failed Keychain write on `TokenException` still halts the session.
    signed_out_in_memory: bool,
    secret_store: &'a dyn SecretStore,
}

/// In-memory result of `POST /session/token` before committing to the OS secure store (`X2-2`, `X4-8`).
///
/// Bound strictly to the originating `(account_id, mode)` so a token fetched for one account can
/// never be committed under another.
pub struct ExchangedKiteSession {
    account_id: String,
    mode: TradingMode,
    access_token: SecretString,
    user_id: String,
    login_utc: DateTime<Utc>,
    expires_utc: DateTime<Utc>,
}

impl fmt::Debug for ExchangedKiteSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExchangedKiteSession")
            .field("account_id", &self.account_id)
            .field("mode", &self.mode)
            .field("access_token", &"[REDACTED]")
            .field("user_id", &self.user_id)
            .field("login_utc", &self.login_utc)
            .field("expires_utc", &self.expires_utc)
            .finish()
    }
}

impl fmt::Debug for KiteSessionManager<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KiteSessionManager")
            .field("account_id", &self.account_id)
            .field("mode", &self.mode)
            .field("api_base_url", &self.api_base_url)
            .field("expiry_ist_time", &self.expiry_ist_time)
            .field("expected_user_id", &self.expected_user_id)
            .field("signed_out_in_memory", &self.signed_out_in_memory)
            .field("secret_store", &"[REDACTED]")
            .finish()
    }
}

impl<'a> KiteSessionManager<'a> {
    pub fn new(
        account_id: impl Into<String>,
        mode: TradingMode,
        token_expiry_ist: &str,
        secret_store: &'a dyn SecretStore,
    ) -> Result<Self, BrokerError> {
        let expiry_ist_time = parse_ist_hhmm(token_expiry_ist)?;
        Ok(Self {
            account_id: account_id.into(),
            mode,
            api_base_url: KITE_API_BASE_URL.to_string(),
            expiry_ist_time,
            expiring_soon_window: Duration::minutes(30),
            expected_user_id: None,
            signed_out_in_memory: false,
            secret_store,
        })
    }

    pub fn with_api_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.api_base_url = base_url.into().trim_end_matches('/').to_string();
        self
    }

    /// Pins this OM account to a specific Zerodha `user_id` so a different family/broker user
    /// can never silently sign into the wrong account.
    pub fn with_expected_user_id(mut self, user_id: impl Into<String>) -> Self {
        let uid = user_id.into().trim().to_string();
        self.expected_user_id = (!uid.is_empty()).then_some(uid);
        self
    }

    pub fn mode(&self) -> TradingMode {
        self.mode
    }

    pub fn account_id(&self) -> &str {
        &self.account_id
    }

    fn key_api_key(&self) -> String {
        format!("om:{}:kite_api_key", self.account_id)
    }

    fn key_api_secret(&self) -> String {
        format!("om:{}:kite_api_secret", self.account_id)
    }

    fn key_session_bundle(&self) -> String {
        format!("om:{}:kite_session", self.account_id)
    }

    /// Dedicated Keychain key for the pinned Zerodha `user_id` — survives `clear_session()`.
    fn key_pinned_user_id(&self) -> String {
        format!("om:{}:kite_pinned_user_id", self.account_id)
    }

    fn get_optional_secret(&self, key: &str) -> Result<Option<SecretString>, BrokerError> {
        match self.secret_store.get_secret(key) {
            Ok(s) => Ok(Some(s)),
            Err(KeychainError::NotFound(_)) => Ok(None),
            Err(e) => Err(BrokerError::Storage(e.to_string())),
        }
    }

    fn load_bundle(&self) -> Result<Option<PersistedSessionBundle>, BrokerError> {
        let Some(raw) = self.get_optional_secret(&self.key_session_bundle())? else {
            return Ok(None);
        };
        let bundle: PersistedSessionBundle =
            serde_json::from_str(raw.expose_secret()).map_err(|e| {
                BrokerError::Storage(format!("corrupt session bundle in Keychain: {e}"))
            })?;
        Ok(Some(bundle))
    }

    fn save_bundle(&self, bundle: &PersistedSessionBundle) -> Result<(), BrokerError> {
        let json =
            serde_json::to_string(bundle).map_err(|e| BrokerError::Storage(e.to_string()))?;
        self.secret_store
            .set_secret(&self.key_session_bundle(), &SecretString::new(json))
            .map_err(|e| BrokerError::Storage(e.to_string()))
    }

    /// Saves Kite Connect app credentials (`api_key` + `api_secret`) exclusively in the OS Keychain (`SEC-1`).
    pub fn store_app_credentials(
        &self,
        api_key: &SecretString,
        api_secret: &SecretString,
    ) -> Result<(), BrokerError> {
        if api_key.expose_secret().trim().is_empty() || api_secret.expose_secret().trim().is_empty()
        {
            return Err(BrokerError::InvalidInput(
                "api_key and api_secret must not be empty".into(),
            ));
        }
        self.secret_store
            .set_secret(&self.key_api_key(), api_key)
            .map_err(|e| BrokerError::Storage(e.to_string()))?;
        self.secret_store
            .set_secret(&self.key_api_secret(), api_secret)
            .map_err(|e| BrokerError::Storage(e.to_string()))?;
        Ok(())
    }

    /// Builds the official Zerodha browser login URL (`ACC-1`); OM never handles password or 2FA.
    pub fn build_login_url(&self) -> Result<String, BrokerError> {
        let api_key = self
            .get_optional_secret(&self.key_api_key())?
            .ok_or_else(|| {
                BrokerError::SessionExpired(format!(
                    "no Kite API key configured in Keychain for account '{}'",
                    self.account_id
                ))
            })?;
        Ok(format!(
            "{KITE_LOGIN_BASE_URL}?v=3&api_key={}",
            api_key.expose_secret()
        ))
    }

    /// Builds the official Zerodha browser login URL with an OAuth `state` nonce carried via
    /// Kite Connect v3's `redirect_params` so the loopback callback can verify it belongs to
    /// this login attempt.
    pub fn build_login_url_with_state(&self, state: &str) -> Result<String, BrokerError> {
        let trimmed = state.trim();
        if trimmed.is_empty()
            || !trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(BrokerError::InvalidInput(
                "OAuth login state must be non-empty ASCII alphanumeric/'-'/'_'".into(),
            ));
        }
        let base = self.build_login_url()?;
        Ok(format!("{base}&redirect_params=state%3D{trimmed}"))
    }

    /// Exchanges a one-time OAuth `request_token` from Zerodha's redirect callback for a daily
    /// `access_token` (`POST /session/token`) and enforces `user_id` pinning WITHOUT writing to
    /// Keychain yet (`X2-2`, `C3-2`). Call [`Self::commit_exchanged_session`] once authorized.
    pub fn fetch_exchanged_session(
        &self,
        transport: &dyn HttpTransport,
        request_token: &str,
        now_utc: DateTime<Utc>,
    ) -> Result<ExchangedKiteSession, BrokerError> {
        let request_token = request_token.trim();
        if request_token.is_empty() {
            return Err(BrokerError::InvalidInput(
                "request_token must not be empty".into(),
            ));
        }
        let api_key = self
            .get_optional_secret(&self.key_api_key())?
            .ok_or_else(|| {
                BrokerError::SessionExpired("Kite API key missing in Keychain".into())
            })?;
        let api_secret = self
            .get_optional_secret(&self.key_api_secret())?
            .ok_or_else(|| {
                BrokerError::SessionExpired("Kite API secret missing in Keychain".into())
            })?;

        // Read pinned user_id BEFORE network call; fail closed if Keychain read errors!
        let stored_pinned_uid = self
            .get_optional_secret(&self.key_pinned_user_id())?
            .map(|s| s.expose_secret().trim().to_string())
            .filter(|s| !s.is_empty());

        let checksum = compute_kite_checksum(
            api_key.expose_secret(),
            request_token,
            api_secret.expose_secret(),
        );
        let req = HttpRequest {
            method: HttpMethod::Post,
            url: format!("{}/session/token", self.api_base_url),
            headers: vec![("X-Kite-Version".into(), "3".into())],
            form_body: vec![
                ("api_key".into(), api_key.expose_secret().to_string()),
                ("request_token".into(), request_token.to_string()),
                ("checksum".into(), checksum),
            ],
            json_body: None,
        };

        let resp = transport
            .execute(&req)
            .map_err(|e| BrokerError::Connectivity(e.to_string()))?;

        // 5xx / 408 / 429 during login is a network/service error, NOT SessionExpired!
        if resp.status >= 500 || resp.status == 408 {
            return Err(BrokerError::Connectivity(format!(
                "Kite /session/token returned HTTP {}",
                resp.status
            )));
        }
        if resp.status == 429 {
            return Err(BrokerError::RateLimited(
                "Kite /session/token rate limited (HTTP 429)".into(),
            ));
        }

        let body: serde_json::Value = serde_json::from_slice(&resp.body)
            .map_err(|e| BrokerError::Parse(format!("invalid session/token JSON: {e}")))?;

        if resp.status != 200 || body.get("status").and_then(|v| v.as_str()) != Some("success") {
            let err_type = body
                .get("error_type")
                .and_then(|v| v.as_str())
                .unwrap_or("TokenException");
            let msg = body
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("session token exchange failed");
            return Err(BrokerError::SessionExpired(format!("{err_type}: {msg}")));
        }

        let access_token = body
            .pointer("/data/access_token")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                BrokerError::Parse("session/token response missing data.access_token".into())
            })?
            .to_string();
        let user_id = body
            .pointer("/data/user_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                BrokerError::Parse("session/token response missing data.user_id".into())
            })?
            .to_string();

        // Enforce both configured expected_user_id AND stored dedicated pinned user_id!
        if let Some(ref exp) = self.expected_user_id {
            if exp != &user_id {
                return Err(BrokerError::SessionExpired(format!(
                    "Zerodha user_id mismatch for account '{}': expected '{exp}', got '{user_id}'",
                    self.account_id
                )));
            }
        }
        if let Some(ref pinned) = stored_pinned_uid {
            if pinned != &user_id {
                return Err(BrokerError::SessionExpired(format!(
                    "Zerodha user_id mismatch for account '{}': pinned '{pinned}', got '{user_id}'",
                    self.account_id
                )));
            }
        }

        let expires_utc = compute_next_ist_expiry(now_utc, self.expiry_ist_time);
        Ok(ExchangedKiteSession {
            account_id: self.account_id.clone(),
            mode: self.mode,
            access_token: SecretString::new(access_token),
            user_id,
            login_utc: now_utc,
            expires_utc,
        })
    }

    /// Commits a previously exchanged session to the OS secure store (`X2-2`, `C3-2`, `X4-8`).
    ///
    /// Revalidates originating `(account_id, mode)`, `expected_user_id`, and the current Keychain
    /// `pinned_user_id` right before writing so cross-account commits or concurrent pin changes
    /// are rejected fail-closed.
    pub fn commit_exchanged_session(
        &mut self,
        exchanged: ExchangedKiteSession,
        now_utc: DateTime<Utc>,
    ) -> Result<SessionInfo, BrokerError> {
        if exchanged.account_id != self.account_id || exchanged.mode != self.mode {
            return Err(BrokerError::SessionExpired(format!(
                "refusing cross-account session commit: token belongs to ('{}', {:?}), target is ('{}', {:?})",
                exchanged.account_id, exchanged.mode, self.account_id, self.mode
            )));
        }
        if let Some(ref exp) = self.expected_user_id {
            if exp != &exchanged.user_id {
                return Err(BrokerError::SessionExpired(format!(
                    "Zerodha user_id mismatch for account '{}': expected '{exp}', got '{}'",
                    self.account_id, exchanged.user_id
                )));
            }
        }
        let current_pinned = self
            .get_optional_secret(&self.key_pinned_user_id())?
            .map(|s| s.expose_secret().trim().to_string())
            .filter(|s| !s.is_empty());
        if let Some(ref pinned) = current_pinned {
            if pinned != &exchanged.user_id {
                return Err(BrokerError::SessionExpired(format!(
                    "Zerodha user_id mismatch for account '{}': pinned '{pinned}', got '{}'",
                    self.account_id, exchanged.user_id
                )));
            }
        } else {
            self.secret_store
                .set_secret(
                    &self.key_pinned_user_id(),
                    &SecretString::new(&exchanged.user_id),
                )
                .map_err(|e| BrokerError::Storage(e.to_string()))?;
        }
        self.expected_user_id = Some(exchanged.user_id.clone());
        let bundle = PersistedSessionBundle {
            access_token: exchanged.access_token.expose_secret().to_string(),
            user_id: exchanged.user_id,
            login_utc: exchanged.login_utc,
            expires_utc: exchanged.expires_utc,
            signed_out_elsewhere: false,
        };
        self.save_bundle(&bundle)?;
        self.signed_out_in_memory = false;
        Ok(self.session_info(now_utc))
    }

    /// Exchanges `request_token` and persists the resulting session immediately.
    pub fn exchange_request_token(
        &mut self,
        transport: &dyn HttpTransport,
        request_token: &str,
        now_utc: DateTime<Utc>,
    ) -> Result<SessionInfo, BrokerError> {
        let exchanged = self.fetch_exchanged_session(transport, request_token, now_utc)?;
        self.commit_exchanged_session(exchanged, now_utc)
    }

    /// Loads `(api_key, access_token)` strictly inside `om-core` for authenticated requests.
    /// Fails closed if the session is expired, missing, or signed out elsewhere.
    pub fn load_active_auth(
        &self,
        now_utc: DateTime<Utc>,
    ) -> Result<(SecretString, SecretString), BrokerError> {
        let info = self.session_info(now_utc);
        if !matches!(
            info.state,
            SessionState::SignedIn | SessionState::ExpiringSoon
        ) {
            return Err(BrokerError::SessionExpired(info.message));
        }
        let api_key = self
            .get_optional_secret(&self.key_api_key())?
            .ok_or_else(|| BrokerError::SessionExpired("Kite API key missing".into()))?;
        let bundle = self
            .load_bundle()?
            .ok_or_else(|| BrokerError::SessionExpired("Kite session bundle missing".into()))?;
        Ok((api_key, SecretString::new(bundle.access_token)))
    }

    /// Marks the session `SignedOutElsewhere` ONLY if `failed_token` matches the currently active
    /// token (so a late 403 for an older token never kills a fresh re-login).
    /// Always sets the in-memory flag FIRST so even a failed Keychain write halts the session.
    pub fn mark_signed_out_elsewhere_for_token(
        &mut self,
        failed_token: &str,
    ) -> Result<(), BrokerError> {
        match self.load_bundle() {
            Ok(Some(mut bundle)) => {
                if bundle.access_token != failed_token {
                    // Late 403 from an older token after a newer login already succeeded — ignore!
                    return Ok(());
                }
                self.signed_out_in_memory = true;
                bundle.signed_out_elsewhere = true;
                self.save_bundle(&bundle)
            }
            Ok(None) => {
                self.signed_out_in_memory = true;
                Ok(())
            }
            Err(e) => {
                // Keychain unreadable: still latch in-memory fail-closed!
                self.signed_out_in_memory = true;
                Err(e)
            }
        }
    }

    /// Unconditionally marks the session `SignedOutElsewhere` in memory AND persists to Keychain.
    pub fn mark_signed_out_elsewhere(&mut self) -> Result<(), BrokerError> {
        self.signed_out_in_memory = true;
        if let Some(mut bundle) = self.load_bundle()? {
            bundle.signed_out_elsewhere = true;
            self.save_bundle(&bundle)?;
        }
        Ok(())
    }

    /// Clears the daily session bundle from Keychain while PRESERVING `api_key`, `api_secret`,
    /// and the dedicated pinned `user_id` (`kite_pinned_user_id`).
    /// Only clears `signed_out_in_memory` AFTER Keychain deletion succeeds so a failed delete
    /// can never unmask a stale session bundle as `SignedIn`.
    pub fn clear_session(&mut self) -> Result<(), BrokerError> {
        match self.secret_store.delete_secret(&self.key_session_bundle()) {
            Ok(()) | Err(KeychainError::NotFound(_)) => {
                self.signed_out_in_memory = false;
                Ok(())
            }
            Err(e) => Err(BrokerError::Storage(e.to_string())),
        }
    }

    /// Evaluates real-time `ACC-2` session status (`SignedIn`, `ExpiringSoon`, `Expired`,
    /// `SignedOutElsewhere`, or `Unauthenticated`).
    pub fn session_info(&self, now_utc: DateTime<Utc>) -> SessionInfo {
        if self.signed_out_in_memory {
            let bundle = self.load_bundle().ok().flatten();
            return SessionInfo {
                account_id: self.account_id.clone(),
                mode: self.mode,
                adapter: BrokerAdapterKind::KiteConnect,
                state: SessionState::SignedOutElsewhere,
                user_id: bundle
                    .as_ref()
                    .map(|b| b.user_id.clone())
                    .or_else(|| self.expected_user_id.clone()),
                login_utc: bundle.as_ref().map(|b| b.login_utc),
                expires_utc: bundle.as_ref().map(|b| b.expires_utc),
                message:
                    "Kite session invalidated (signed out elsewhere); re-authenticate via Zerodha login"
                        .into(),
            };
        }

        let bundle = match self.load_bundle() {
            Ok(Some(b)) => b,
            Ok(None) => {
                return SessionInfo {
                    account_id: self.account_id.clone(),
                    mode: self.mode,
                    adapter: BrokerAdapterKind::KiteConnect,
                    state: SessionState::Unauthenticated,
                    user_id: self.expected_user_id.clone(),
                    login_utc: None,
                    expires_utc: None,
                    message: "Not signed in; open Zerodha login URL to authenticate".into(),
                };
            }
            Err(e) => {
                return SessionInfo {
                    account_id: self.account_id.clone(),
                    mode: self.mode,
                    adapter: BrokerAdapterKind::KiteConnect,
                    state: SessionState::Unauthenticated,
                    user_id: self.expected_user_id.clone(),
                    login_utc: None,
                    expires_utc: None,
                    message: format!("Unable to read session from Keychain: {e}"),
                };
            }
        };

        if bundle.signed_out_elsewhere {
            return SessionInfo {
                account_id: self.account_id.clone(),
                mode: self.mode,
                adapter: BrokerAdapterKind::KiteConnect,
                state: SessionState::SignedOutElsewhere,
                user_id: Some(bundle.user_id),
                login_utc: Some(bundle.login_utc),
                expires_utc: Some(bundle.expires_utc),
                message:
                    "Kite session invalidated (signed out elsewhere); re-authenticate via Zerodha login"
                        .into(),
            };
        }

        if now_utc >= bundle.expires_utc {
            SessionInfo {
                account_id: self.account_id.clone(),
                mode: self.mode,
                adapter: BrokerAdapterKind::KiteConnect,
                state: SessionState::Expired,
                user_id: Some(bundle.user_id),
                login_utc: Some(bundle.login_utc),
                expires_utc: Some(bundle.expires_utc),
                message: "Daily Kite session expired at 06:00 IST; sign in again".into(),
            }
        } else if bundle.expires_utc - now_utc <= self.expiring_soon_window {
            SessionInfo {
                account_id: self.account_id.clone(),
                mode: self.mode,
                adapter: BrokerAdapterKind::KiteConnect,
                state: SessionState::ExpiringSoon,
                user_id: Some(bundle.user_id),
                login_utc: Some(bundle.login_utc),
                expires_utc: Some(bundle.expires_utc),
                message: "Kite session expiring within 30 minutes".into(),
            }
        } else {
            SessionInfo {
                account_id: self.account_id.clone(),
                mode: self.mode,
                adapter: BrokerAdapterKind::KiteConnect,
                state: SessionState::SignedIn,
                user_id: Some(bundle.user_id.clone()),
                login_utc: Some(bundle.login_utc),
                expires_utc: Some(bundle.expires_utc),
                message: format!("Signed in as {}", bundle.user_id),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::{HttpResponse, HttpTransportError};
    use om_storage::InMemorySecretStore;
    use std::sync::Mutex;

    struct MockTransport {
        response: HttpResponse,
        last_req: Mutex<Option<HttpRequest>>,
    }

    impl HttpTransport for MockTransport {
        fn execute(&self, req: &HttpRequest) -> Result<HttpResponse, HttpTransportError> {
            *self.last_req.lock().unwrap() = Some(req.clone());
            Ok(self.response.clone())
        }
    }

    #[test]
    fn ist_0600_expiry_handles_before_and_after_0600_boundary() {
        let expiry_time = parse_ist_hhmm("06:00").unwrap();

        let before_6am = DateTime::parse_from_rfc3339("2026-12-27T05:45:00+05:30")
            .unwrap()
            .with_timezone(&Utc);
        let exp1 = compute_next_ist_expiry(before_6am, expiry_time);
        assert_eq!(exp1.to_rfc3339(), "2026-12-27T00:30:00+00:00");

        let after_6am = DateTime::parse_from_rfc3339("2026-12-27T08:45:00+05:30")
            .unwrap()
            .with_timezone(&Utc);
        let exp2 = compute_next_ist_expiry(after_6am, expiry_time);
        assert_eq!(exp2.to_rfc3339(), "2026-12-28T00:30:00+00:00");
    }

    #[test]
    fn oauth_session_persists_signed_out_pins_user_id_and_maps_503_to_connectivity() {
        let store = InMemorySecretStore::default();
        let mut mgr = KiteSessionManager::new("test-account", TradingMode::Paper, "06:00", &store)
            .unwrap()
            .with_expected_user_id("AB1234");
        mgr.store_app_credentials(
            &SecretString::new("my_api_key"),
            &SecretString::new("my_api_secret"),
        )
        .unwrap();

        let dbg = format!("{mgr:?}");
        assert!(!dbg.contains("my_api_key"));
        assert!(!dbg.contains("my_api_secret"));

        let login_time = DateTime::parse_from_rfc3339("2026-12-27T08:50:00+05:30")
            .unwrap()
            .with_timezone(&Utc);

        let t503 = MockTransport {
            response: HttpResponse {
                status: 503,
                body: b"Service Unavailable".to_vec(),
            },
            last_req: Mutex::new(None),
        };
        assert!(matches!(
            mgr.exchange_request_token(&t503, "req_503", login_time),
            Err(BrokerError::Connectivity(_))
        ));

        let t_wrong_user = MockTransport {
            response: HttpResponse {
                status: 200,
                body: serde_json::json!({
                    "status": "success",
                    "data": {"user_id": "OTHER99", "access_token": "tok_other"}
                })
                .to_string()
                .into_bytes(),
            },
            last_req: Mutex::new(None),
        };
        assert!(matches!(
            mgr.exchange_request_token(&t_wrong_user, "req_other", login_time),
            Err(BrokerError::SessionExpired(msg)) if msg.contains("user_id mismatch")
        ));

        let t_ok = MockTransport {
            response: HttpResponse {
                status: 200,
                body: serde_json::json!({
                    "status": "success",
                    "data": {"user_id": "AB1234", "access_token": "tok_secret_value"}
                })
                .to_string()
                .into_bytes(),
            },
            last_req: Mutex::new(None),
        };
        let info = mgr
            .exchange_request_token(&t_ok, "req_tok_123", login_time)
            .unwrap();
        assert_eq!(info.state, SessionState::SignedIn);

        mgr.mark_signed_out_elsewhere().unwrap();
        let restarted =
            KiteSessionManager::new("test-account", TradingMode::Paper, "06:00", &store).unwrap();
        assert_eq!(
            restarted.session_info(login_time).state,
            SessionState::SignedOutElsewhere
        );
    }

    #[test]
    fn commit_exchanged_session_rejects_cross_account_and_pin_changed_during_exchange() {
        let store = InMemorySecretStore::default();
        let login_time = DateTime::parse_from_rfc3339("2026-12-27T08:50:00+05:30")
            .unwrap()
            .with_timezone(&Utc);
        let mgr_a = KiteSessionManager::new("acct-a", TradingMode::Paper, "06:00", &store).unwrap();
        mgr_a
            .store_app_credentials(&SecretString::new("api_a"), &SecretString::new("sec_a"))
            .unwrap();
        let mut mgr_b =
            KiteSessionManager::new("acct-b", TradingMode::Paper, "06:00", &store).unwrap();
        mgr_b
            .store_app_credentials(&SecretString::new("api_b"), &SecretString::new("sec_b"))
            .unwrap();

        let t_ok = MockTransport {
            response: HttpResponse {
                status: 200,
                body: serde_json::json!({
                    "status": "success",
                    "data": {"user_id": "USER_A", "access_token": "tok_a"}
                })
                .to_string()
                .into_bytes(),
            },
            last_req: Mutex::new(None),
        };

        // 1) Cross-account commit must fail closed and leave acct-b unauthenticated.
        let exchanged_for_a = mgr_a
            .fetch_exchanged_session(&t_ok, "req_a", login_time)
            .unwrap();
        assert!(matches!(
            mgr_b.commit_exchanged_session(exchanged_for_a, login_time),
            Err(BrokerError::SessionExpired(msg)) if msg.contains("cross-account session commit")
        ));
        assert_eq!(
            mgr_b.session_info(login_time).state,
            SessionState::Unauthenticated
        );

        // 2) Pin changed in Keychain while exchange was in flight must fail closed on commit.
        let exchanged_before_pin = mgr_a
            .fetch_exchanged_session(&t_ok, "req_a2", login_time)
            .unwrap();
        store
            .set_secret(
                &mgr_a.key_pinned_user_id(),
                &SecretString::new("USER_OTHER"),
            )
            .unwrap();
        let mut mgr_a_commit =
            KiteSessionManager::new("acct-a", TradingMode::Paper, "06:00", &store).unwrap();
        assert!(matches!(
            mgr_a_commit.commit_exchanged_session(exchanged_before_pin, login_time),
            Err(BrokerError::SessionExpired(msg)) if msg.contains("user_id mismatch")
        ));
        assert_eq!(
            mgr_a_commit.session_info(login_time).state,
            SessionState::Unauthenticated
        );
    }
}
