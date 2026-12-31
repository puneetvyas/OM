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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PersistedSessionMeta {
    pub user_id: Option<String>,
    pub login_utc: DateTime<Utc>,
    pub expires_utc: DateTime<Utc>,
}

/// Manages Kite Connect OAuth login URLs, token exchange, OS Keychain secret isolation (`SEC-1`),
/// and continuous `ACC-2` session state tracking. Never stores Zerodha passwords or 2FA (`ACC-1`).
pub struct KiteSessionManager<'a> {
    account_id: String,
    mode: TradingMode,
    api_base_url: String,
    expiry_ist_time: NaiveTime,
    expiring_soon_window: Duration,
    secret_store: &'a dyn SecretStore,
    signed_out_elsewhere: bool,
}

impl fmt::Debug for KiteSessionManager<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KiteSessionManager")
            .field("account_id", &self.account_id)
            .field("mode", &self.mode)
            .field("api_base_url", &self.api_base_url)
            .field("expiry_ist_time", &self.expiry_ist_time)
            .field("signed_out_elsewhere", &self.signed_out_elsewhere)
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
            secret_store,
            signed_out_elsewhere: false,
        })
    }

    pub fn with_api_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.api_base_url = base_url.into().trim_end_matches('/').to_string();
        self
    }

    fn key_api_key(&self) -> String {
        format!("om:{}:kite_api_key", self.account_id)
    }

    fn key_api_secret(&self) -> String {
        format!("om:{}:kite_api_secret", self.account_id)
    }

    fn key_access_token(&self) -> String {
        format!("om:{}:kite_access_token", self.account_id)
    }

    fn key_session_meta(&self) -> String {
        format!("om:{}:kite_session_meta", self.account_id)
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

    fn get_optional_secret(&self, key: &str) -> Result<Option<SecretString>, BrokerError> {
        match self.secret_store.get_secret(key) {
            Ok(s) => Ok(Some(s)),
            Err(KeychainError::NotFound(_)) => Ok(None),
            Err(e) => Err(BrokerError::Storage(e.to_string())),
        }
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

    /// Exchanges a one-time OAuth `request_token` from Zerodha's redirect callback for a daily
    /// `access_token` (`POST /session/token`), persists it to OS Keychain, and returns `SessionInfo`.
    pub fn exchange_request_token(
        &mut self,
        transport: &dyn HttpTransport,
        request_token: &str,
        now_utc: DateTime<Utc>,
    ) -> Result<SessionInfo, BrokerError> {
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
        };

        let resp = transport
            .execute(&req)
            .map_err(|e| BrokerError::Connectivity(e.to_string()))?;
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
            })?;
        let user_id = body
            .pointer("/data/user_id")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);

        let expires_utc = compute_next_ist_expiry(now_utc, self.expiry_ist_time);
        let meta = PersistedSessionMeta {
            user_id,
            login_utc: now_utc,
            expires_utc,
        };
        let meta_json =
            serde_json::to_string(&meta).map_err(|e| BrokerError::Storage(e.to_string()))?;

        self.secret_store
            .set_secret(&self.key_access_token(), &SecretString::new(access_token))
            .map_err(|e| BrokerError::Storage(e.to_string()))?;
        self.secret_store
            .set_secret(&self.key_session_meta(), &SecretString::new(meta_json))
            .map_err(|e| BrokerError::Storage(e.to_string()))?;
        self.signed_out_elsewhere = false;

        Ok(self.session_info(now_utc))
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
        let access_token = self
            .get_optional_secret(&self.key_access_token())?
            .ok_or_else(|| BrokerError::SessionExpired("Kite access token missing".into()))?;
        Ok((api_key, access_token))
    }

    /// Called when Kite returns HTTP 403 `TokenException` (e.g., user signed into another session).
    pub fn mark_signed_out_elsewhere(&mut self) {
        self.signed_out_elsewhere = true;
    }

    /// Clears the daily access token from Keychain (keeps API key/secret configured).
    pub fn clear_session(&mut self) -> Result<(), BrokerError> {
        self.secret_store
            .delete_secret(&self.key_access_token())
            .map_err(|e| BrokerError::Storage(e.to_string()))?;
        self.secret_store
            .delete_secret(&self.key_session_meta())
            .map_err(|e| BrokerError::Storage(e.to_string()))?;
        self.signed_out_elsewhere = false;
        Ok(())
    }

    /// Evaluates real-time `ACC-2` session status (`SignedIn`, `ExpiringSoon`, `Expired`,
    /// `SignedOutElsewhere`, or `Unauthenticated`).
    pub fn session_info(&self, now_utc: DateTime<Utc>) -> SessionInfo {
        if self.signed_out_elsewhere {
            return SessionInfo {
                account_id: self.account_id.clone(),
                mode: self.mode,
                adapter: BrokerAdapterKind::KiteConnect,
                state: SessionState::SignedOutElsewhere,
                login_utc: None,
                expires_utc: None,
                message: "Kite session invalidated (signed out elsewhere); re-authenticate via Zerodha login".into(),
            };
        }

        let has_token = self
            .get_optional_secret(&self.key_access_token())
            .ok()
            .flatten()
            .is_some();
        let meta: Option<PersistedSessionMeta> = self
            .get_optional_secret(&self.key_session_meta())
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(s.expose_secret()).ok());

        match (has_token, meta) {
            (true, Some(m)) => {
                if now_utc >= m.expires_utc {
                    SessionInfo {
                        account_id: self.account_id.clone(),
                        mode: self.mode,
                        adapter: BrokerAdapterKind::KiteConnect,
                        state: SessionState::Expired,
                        login_utc: Some(m.login_utc),
                        expires_utc: Some(m.expires_utc),
                        message: "Daily Kite session expired at 06:00 IST; sign in again".into(),
                    }
                } else if m.expires_utc - now_utc <= self.expiring_soon_window {
                    SessionInfo {
                        account_id: self.account_id.clone(),
                        mode: self.mode,
                        adapter: BrokerAdapterKind::KiteConnect,
                        state: SessionState::ExpiringSoon,
                        login_utc: Some(m.login_utc),
                        expires_utc: Some(m.expires_utc),
                        message: "Kite session expiring within 30 minutes".into(),
                    }
                } else {
                    SessionInfo {
                        account_id: self.account_id.clone(),
                        mode: self.mode,
                        adapter: BrokerAdapterKind::KiteConnect,
                        state: SessionState::SignedIn,
                        login_utc: Some(m.login_utc),
                        expires_utc: Some(m.expires_utc),
                        message: match m.user_id {
                            Some(uid) => format!("Signed in as {uid}"),
                            None => "Signed in".into(),
                        },
                    }
                }
            }
            _ => SessionInfo {
                account_id: self.account_id.clone(),
                mode: self.mode,
                adapter: BrokerAdapterKind::KiteConnect,
                state: SessionState::Unauthenticated,
                login_utc: None,
                expires_utc: None,
                message: "Not signed in; open Zerodha login URL to authenticate".into(),
            },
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

        // 05:45 IST (00:15 UTC) on Dec 27 -> expires 06:00 IST (00:30 UTC) SAME day!
        let before_6am = DateTime::parse_from_rfc3339("2026-12-27T05:45:00+05:30")
            .unwrap()
            .with_timezone(&Utc);
        let exp1 = compute_next_ist_expiry(before_6am, expiry_time);
        assert_eq!(exp1.to_rfc3339(), "2026-12-27T00:30:00+00:00");

        // 08:45 IST (03:15 UTC) on Dec 27 -> expires 06:00 IST (00:30 UTC) NEXT day (Dec 28)!
        let after_6am = DateTime::parse_from_rfc3339("2026-12-27T08:45:00+05:30")
            .unwrap()
            .with_timezone(&Utc);
        let exp2 = compute_next_ist_expiry(after_6am, expiry_time);
        assert_eq!(exp2.to_rfc3339(), "2026-12-28T00:30:00+00:00");
    }

    #[test]
    fn oauth_token_exchange_stores_secret_and_tracks_lifecycle_states() {
        let store = InMemorySecretStore::default();
        let mut mgr =
            KiteSessionManager::new("puneet-main", TradingMode::Paper, "06:00", &store).unwrap();
        mgr.store_app_credentials(
            &SecretString::new("my_api_key"),
            &SecretString::new("my_api_secret"),
        )
        .unwrap();

        // Debug must never leak credentials.
        let dbg = format!("{mgr:?}");
        assert!(!dbg.contains("my_api_key"));
        assert!(!dbg.contains("my_api_secret"));

        assert_eq!(
            mgr.build_login_url().unwrap(),
            "https://kite.zerodha.com/connect/login?v=3&api_key=my_api_key"
        );
        let login_time = DateTime::parse_from_rfc3339("2026-12-27T08:50:00+05:30")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            mgr.session_info(login_time).state,
            SessionState::Unauthenticated
        );

        let transport = MockTransport {
            response: HttpResponse {
                status: 200,
                body: serde_json::json!({
                    "status": "success",
                    "data": {
                        "user_id": "AB1234",
                        "access_token": "tok_secret_value"
                    }
                })
                .to_string()
                .into_bytes(),
            },
            last_req: Mutex::new(None),
        };

        let info = mgr
            .exchange_request_token(&transport, "req_tok_123", login_time)
            .unwrap();
        assert_eq!(info.state, SessionState::SignedIn);
        assert!(info.message.contains("AB1234"));

        // Verify SHA-256 checksum sent matches Kite v3 spec.
        let sent = transport.last_req.lock().unwrap().clone().unwrap();
        let expected_cs = compute_kite_checksum("my_api_key", "req_tok_123", "my_api_secret");
        assert!(sent.form_body.contains(&("checksum".into(), expected_cs)));

        // Active auth loads cleanly while valid.
        let (k, t) = mgr.load_active_auth(login_time).unwrap();
        assert_eq!(k.expose_secret(), "my_api_key");
        assert_eq!(t.expose_secret(), "tok_secret_value");

        // 05:45 IST next morning -> ExpiringSoon (still usable, warns trader).
        let near_exp = DateTime::parse_from_rfc3339("2026-12-28T05:45:00+05:30")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(mgr.session_info(near_exp).state, SessionState::ExpiringSoon);
        assert!(mgr.load_active_auth(near_exp).is_ok());

        // 06:00 IST next morning -> Expired (load_active_auth fails closed!).
        let expired = DateTime::parse_from_rfc3339("2026-12-28T06:00:00+05:30")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(mgr.session_info(expired).state, SessionState::Expired);
        assert!(matches!(
            mgr.load_active_auth(expired),
            Err(BrokerError::SessionExpired(_))
        ));

        // Signed out elsewhere overrides immediately.
        mgr.mark_signed_out_elsewhere();
        assert_eq!(
            mgr.session_info(login_time).state,
            SessionState::SignedOutElsewhere
        );
        assert!(matches!(
            mgr.load_active_auth(login_time),
            Err(BrokerError::SessionExpired(_))
        ));
    }
}
