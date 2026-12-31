use crate::adapter::{
    BrokerAdapter, BrokerAdapterKind, BrokerError, BrokerTradeSnapshot, CancelOrderRequest,
    FetchBatch, HoldingSnapshot, MarginsSnapshot, ModifyOrderRequest, OrderMutationAck,
    PlaceOrderAck, PlaceOrderRequest, PositionsFetchResult, SessionInfo, SessionState,
};
use crate::kite_connect::{
    explain_kite_rejection, is_definite_kite_rejection, order_type_to_kite,
    parse_kite_holdings_array, parse_kite_margins_data, parse_kite_orders_array,
    parse_kite_positions_data, parse_kite_trades_array, product_to_kite, side_to_kite,
    validate_ack_order_id, validate_broker_order_id, validate_market_protection_param,
};
use crate::net::kill_process_group;
use chrono::{DateTime, Utc};
use om_domain::{BrokerOrderSnapshot, OrderSource, TradingMode, Validity};
use om_storage::{Ledger, RiskDecisionRecord};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};
use uuid::Uuid;

#[cfg(unix)]
use std::os::unix::process::CommandExt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Pluggable subprocess runner for `kite` CLI (zero shell interpolation; mockable in tests).
pub trait CommandRunner: Send + Sync {
    fn run(&self, program: &str, args: &[String]) -> Result<CommandOutput, String>;
}

/// Production runner executing the installed `kite` binary in its own Unix process group with
/// a hard wall-clock timeout: kills the entire process group (including grandchildren) and
/// bounds stdout/stderr reader waits so a hung child can never block `om-core` (R2-INC4).
#[derive(Debug, Clone)]
pub struct SystemCommandRunner {
    pub timeout: Duration,
}

impl Default for SystemCommandRunner {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(15),
        }
    }
}

impl SystemCommandRunner {
    pub fn with_timeout(timeout: Duration) -> Self {
        Self { timeout }
    }
}

impl CommandRunner for SystemCommandRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<CommandOutput, String> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        cmd.process_group(0);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn '{program}': {e}"))?;
        let pid = child.id();

        let mut stdout_pipe = child
            .stdout
            .take()
            .ok_or_else(|| "failed to capture child stdout".to_string())?;
        let mut stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| "failed to capture child stderr".to_string())?;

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

        let deadline = Instant::now() + self.timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        kill_process_group(pid);
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = out_rx.recv_timeout(Duration::from_millis(50));
                        let _ = err_rx.recv_timeout(Duration::from_millis(50));
                        return Err(format!(
                            "command '{program}' timed out after {}ms",
                            self.timeout.as_millis()
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => {
                    kill_process_group(pid);
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("failed waiting on '{program}': {e}"));
                }
            }
        };

        let stdout_bytes = match out_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(b) => b,
            Err(_) => {
                kill_process_group(pid);
                return Err(format!(
                    "command '{program}' stdout pipe remained open after exit (possible leaked grandchild)"
                ));
            }
        };
        let stderr_bytes = match err_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(b) => b,
            Err(_) => {
                kill_process_group(pid);
                return Err(format!(
                    "command '{program}' stderr pipe remained open after exit (possible leaked grandchild)"
                ));
            }
        };

        Ok(CommandOutput {
            exit_code: status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
            stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
        })
    }
}

/// Audit sink notified whenever `KiteCliAdapter` blocks an automated order under `ACT-12` (R2-INC3).
/// Returns `Result<(), String>` so audit persistence failures are explicitly surfaced.
pub trait PolicyBlockRecorder: Send + Sync {
    fn record_act12_block(
        &self,
        internal_id: Option<Uuid>,
        order_source: &OrderSource,
        action: &str,
        now_utc: DateTime<Utc>,
    ) -> Result<(), String>;
}

/// Persists `ACT-12` blocks as standalone HMAC-chained `POLICY_BLOCK` audit entries (working even
/// when `internal_id` is `None` or not yet present in `orders`), plus a `BLOCK` `risk_decisions`
/// row whenever the referenced order already exists in SQLite (R2-INC3).
pub struct LedgerPolicyBlockRecorder<'a> {
    ledger: &'a Mutex<Ledger>,
}

impl<'a> LedgerPolicyBlockRecorder<'a> {
    pub fn new(ledger: &'a Mutex<Ledger>) -> Self {
        Self { ledger }
    }
}

impl PolicyBlockRecorder for LedgerPolicyBlockRecorder<'_> {
    fn record_act12_block(
        &self,
        internal_id: Option<Uuid>,
        order_source: &OrderSource,
        action: &str,
        now_utc: DateTime<Utc>,
    ) -> Result<(), String> {
        let mut guard = self
            .ledger
            .lock()
            .map_err(|_| "ledger lock poisoned while recording ACT-12 block".to_string())?;

        let detail_json = serde_json::json!({
            "adapter": "KiteCli",
            "action": action,
            "internal_id": internal_id.map(|u| u.to_string()),
            "order_source": order_source,
            "reason": "automated order source forbidden on Kite CLI adapter",
        })
        .to_string();

        // Always write a standalone POLICY_BLOCK audit row (requires no orders FK!).
        guard
            .record_policy_block("ACT-12", &detail_json, now_utc)
            .map_err(|e| e.to_string())?;

        // Additionally write a BLOCK row into risk_decisions if the order row already exists.
        if let Some(order_id) = internal_id {
            let exists: bool = guard
                .connection()
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM orders WHERE internal_id = ?1)",
                    [order_id.to_string()],
                    |r| r.get::<_, i32>(0),
                )
                .map_err(|e| e.to_string())?
                != 0;
            if exists {
                let rec = RiskDecisionRecord {
                    decision_id: Uuid::now_v7(),
                    internal_id: order_id,
                    result: "BLOCK".into(),
                    rules_json: serde_json::json!(["ACT-12"]).to_string(),
                    snapshot_json: detail_json,
                    override_note: None,
                    decided_utc: now_utc,
                };
                guard
                    .record_risk_decision(&rec)
                    .map_err(|e| e.to_string())?;
            }
        }

        Ok(())
    }
}

/// Parsed diagnostic summary from `kite --json doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KiteCliDoctorReport {
    pub ok: bool,
    pub raw: serde_json::Value,
}

/// Optional secondary broker adapter wrapping Zerodha's `kite` CLI (`ADR-02`, `ACT-12`).
///
/// All account-scoped reads (`fetch_margins`, `fetch_orders`, `fetch_trades`, `fetch_positions`,
/// `fetch_holdings` — in both Paper and Live modes) and live order mutations (`confirm: true`)
/// require `with_expected_user_id(...)` and verify the authenticated Kite CLI profile via
/// `kite --json user profile` before executing (`R5-2`, `R7-2`). Market-data reads (`fetch_quote_raw`)
/// remain lightweight without extra profile checks.
pub struct KiteCliAdapter<'a> {
    account_id: String,
    mode: TradingMode,
    binary: String,
    config_path: Option<String>,
    expected_user_id: Option<String>,
    runner: &'a dyn CommandRunner,
    policy_recorder: Option<&'a dyn PolicyBlockRecorder>,
    clock: fn() -> DateTime<Utc>,
}

impl<'a> KiteCliAdapter<'a> {
    pub fn new(
        account_id: impl Into<String>,
        mode: TradingMode,
        runner: &'a dyn CommandRunner,
    ) -> Self {
        Self {
            account_id: account_id.into(),
            mode,
            binary: "kite".to_string(),
            config_path: None,
            expected_user_id: None,
            runner,
            policy_recorder: None,
            clock: Utc::now,
        }
    }

    pub fn with_binary(mut self, binary: impl Into<String>) -> Self {
        self.binary = binary.into();
        self
    }

    /// Passes `--config <path>` to every `kite` CLI invocation (useful for isolated configs / contract tests).
    pub fn with_config_path(mut self, config_path: impl Into<String>) -> Self {
        let p = config_path.into().trim().to_string();
        self.config_path = (!p.is_empty()).then_some(p);
        self
    }

    /// Pins this CLI adapter to an expected Zerodha `user_id` — required for all account-scoped
    /// reads (`fetch_margins`/`fetch_orders`/`fetch_trades`/`fetch_positions`/`fetch_holdings` in
    /// both Paper and Live modes) as well as live order mutations (`R5-2`, `R7-2`).
    pub fn with_expected_user_id(mut self, user_id: impl Into<String>) -> Self {
        let uid = user_id.into().trim().to_string();
        self.expected_user_id = (!uid.is_empty()).then_some(uid);
        self
    }

    pub fn with_policy_recorder(mut self, recorder: &'a dyn PolicyBlockRecorder) -> Self {
        self.policy_recorder = Some(recorder);
        self
    }

    pub fn with_clock(mut self, clock: fn() -> DateTime<Utc>) -> Self {
        self.clock = clock;
        self
    }

    /// Queries `kite --json user profile` and returns the authenticated Zerodha `user_id` (R5-2).
    pub fn fetch_authenticated_user_id(&self) -> Result<String, BrokerError> {
        let data = self.exec_json(&["user".into(), "profile".into()], false)?;
        let uid = data
            .get("user_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                BrokerError::SessionExpired(
                    "kite user profile response missing non-empty user_id".into(),
                )
            })?;
        Ok(uid.to_string())
    }

    /// Verifies before any account-scoped CLI read or live mutation (`confirm: true`) that:
    /// 1. `expected_user_id` is explicitly pinned on this adapter, AND
    /// 2. `kite --json user profile` reports the exact same authenticated `user_id` (R5-2, R7-2).
    fn ensure_verified_account_identity(&self) -> Result<String, BrokerError> {
        let expected = self.expected_user_id.as_deref().ok_or_else(|| {
            BrokerError::SessionExpired(format!(
                "KiteCliAdapter for account '{}' requires expected_user_id before account-scoped operations",
                self.account_id
            ))
        })?;
        let actual = self.fetch_authenticated_user_id()?;
        if actual != expected {
            return Err(BrokerError::SessionExpired(format!(
                "Kite CLI account identity mismatch for '{}': authenticated as '{actual}', expected '{expected}'",
                self.account_id
            )));
        }
        Ok(actual)
    }

    /// Hard policy guard (`ACT-12`): automated sources may NEVER route through `kite` CLI!
    pub fn enforce_source_policy(
        &self,
        internal_id: Option<Uuid>,
        source: &OrderSource,
        action: &str,
    ) -> Result<(), BrokerError> {
        if source.is_automated() {
            let audit_error = match self.policy_recorder {
                Some(rec) => rec
                    .record_act12_block(internal_id, source, action, (self.clock)())
                    .err(),
                None => Some("no PolicyBlockRecorder configured for ACT-12 audit".to_string()),
            };
            return Err(BrokerError::AutomatedOrderBlockedOnKiteCli {
                order_source: source.clone(),
                audit_error,
            });
        }
        Ok(())
    }

    /// Hard safety guard (MF-1): never invoke live broker order commands unless in `TradingMode::Live`.
    fn ensure_live_mode(&self) -> Result<(), BrokerError> {
        if self.mode != TradingMode::Live {
            return Err(BrokerError::PaperModeBlocksLiveOrder);
        }
        Ok(())
    }

    fn exec_json(
        &self,
        sub_args: &[String],
        is_order_mutation: bool,
    ) -> Result<serde_json::Value, BrokerError> {
        let mut args = Vec::with_capacity(sub_args.len() + 3);
        if let Some(ref cfg) = self.config_path {
            args.push("--config".to_string());
            args.push(cfg.clone());
        }
        args.push("--json".to_string());
        args.extend(sub_args.iter().cloned());

        let out = self.runner.run(&self.binary, &args).map_err(|e| {
            if is_order_mutation {
                BrokerError::AmbiguousNetwork(e)
            } else {
                BrokerError::Connectivity(e)
            }
        })?;

        if out.exit_code == 2 {
            return Err(BrokerError::InvalidInput(out.stderr.trim().to_string()));
        }

        // MF-2: Non-JSON stdout on ANY order mutation (even exit code 0!) MUST be AmbiguousNetwork!
        let parsed: serde_json::Value = serde_json::from_str(out.stdout.trim()).map_err(|e| {
            if is_order_mutation {
                BrokerError::AmbiguousNetwork(format!(
                    "kite CLI exited {} with non-JSON stdout on order mutation: {e}",
                    out.exit_code
                ))
            } else {
                BrokerError::Parse(format!("invalid kite CLI JSON: {e}"))
            }
        })?;

        if out.exit_code != 0 || parsed.get("ok").and_then(|v| v.as_bool()) == Some(false) {
            let err_type = parsed.pointer("/error/type").and_then(|v| v.as_str());
            let msg = parsed
                .pointer("/error/message")
                .and_then(|v| v.as_str())
                .unwrap_or_else(|| out.stderr.trim())
                .to_string();

            return match err_type {
                Some("MissingSession") | Some("TokenException") => {
                    Err(BrokerError::SessionExpired(format!(
                        "{}: {msg}",
                        err_type.unwrap_or("TokenException")
                    )))
                }
                Some("TooManyRequests") | Some("RateLimitException") => {
                    Err(BrokerError::RateLimited(msg))
                }
                Some(et) if is_definite_kite_rejection(et) => Err(BrokerError::Rejected {
                    plain_reason: explain_kite_rejection(et, &msg),
                    raw_reason: format!("{et}: {msg}"),
                }),
                // MF-2 & R2-MF1: DataException, TimeoutError, GeneralException, NetworkException,
                // CloudflareBlocked, or unknown on an order mutation MUST become AmbiguousNetwork!
                _ => {
                    if is_order_mutation {
                        Err(BrokerError::AmbiguousNetwork(format!(
                            "kite CLI unclear mutation error ({err_type:?}): {msg}"
                        )))
                    } else {
                        Err(BrokerError::Connectivity(format!(
                            "kite CLI error ({err_type:?}): {msg}"
                        )))
                    }
                }
            };
        }

        Ok(parsed)
    }

    pub fn doctor(&self) -> Result<KiteCliDoctorReport, BrokerError> {
        let raw = self.exec_json(&["doctor".into()], false)?;
        let ok = raw.get("ok").and_then(|v| v.as_bool()).unwrap_or(true);
        Ok(KiteCliDoctorReport { ok, raw })
    }

    pub fn fetch_quote_raw(&self, exchange_symbol: &str) -> Result<serde_json::Value, BrokerError> {
        if !exchange_symbol.contains(':') {
            return Err(BrokerError::InvalidInput(
                "instrument must use EXCHANGE:SYMBOL format (e.g. NSE:INFY)".into(),
            ));
        }
        self.exec_json(
            &["market".into(), "quote".into(), exchange_symbol.to_string()],
            false,
        )
    }
}

fn push_validity_args(args: &mut Vec<String>, validity: Validity) -> Result<(), BrokerError> {
    match validity {
        Validity::Day => {
            args.push("--validity".into());
            args.push("DAY".into());
        }
        Validity::Ioc => {
            args.push("--validity".into());
            args.push("IOC".into());
        }
        Validity::TtlMinutes(mins) => {
            if mins == 0 {
                return Err(BrokerError::InvalidInput(
                    "TTL validity minutes must be > 0".into(),
                ));
            }
            args.push("--validity".into());
            args.push("TTL".into());
            args.push("--validity-ttl".into());
            args.push(mins.to_string());
        }
    }
    Ok(())
}

impl BrokerAdapter for KiteCliAdapter<'_> {
    fn kind(&self) -> BrokerAdapterKind {
        BrokerAdapterKind::KiteCli
    }

    fn session_info(&self, _now_utc: DateTime<Utc>) -> SessionInfo {
        match self.doctor() {
            Ok(doc) if doc.ok => match self.fetch_authenticated_user_id() {
                Ok(uid) => match self.expected_user_id.as_deref() {
                    Some(expected) if expected != uid => SessionInfo {
                        account_id: self.account_id.clone(),
                        mode: self.mode,
                        adapter: BrokerAdapterKind::KiteCli,
                        state: SessionState::Unauthenticated,
                        user_id: Some(uid.clone()),
                        login_utc: None,
                        expires_utc: None,
                        message: format!(
                            "Kite CLI account identity mismatch: signed in as '{uid}', expected '{expected}'"
                        ),
                    },
                    None if self.mode == TradingMode::Live => SessionInfo {
                        account_id: self.account_id.clone(),
                        mode: self.mode,
                        adapter: BrokerAdapterKind::KiteCli,
                        state: SessionState::Unauthenticated,
                        user_id: Some(uid),
                        login_utc: None,
                        expires_utc: None,
                        message: "Kite CLI Live mode requires expected_user_id to be pinned"
                            .into(),
                    },
                    _ => SessionInfo {
                        account_id: self.account_id.clone(),
                        mode: self.mode,
                        adapter: BrokerAdapterKind::KiteCli,
                        state: SessionState::SignedIn,
                        user_id: Some(uid.clone()),
                        login_utc: None,
                        expires_utc: None,
                        message: format!(
                            "Kite CLI authenticated as {uid} (read/manual-fallback ready)"
                        ),
                    },
                },
                Err(e) => SessionInfo {
                    account_id: self.account_id.clone(),
                    mode: self.mode,
                    adapter: BrokerAdapterKind::KiteCli,
                    state: SessionState::Unauthenticated,
                    user_id: None,
                    login_utc: None,
                    expires_utc: None,
                    message: format!("Kite CLI user identity unverified: {e}"),
                },
            },
            Ok(_) => SessionInfo {
                account_id: self.account_id.clone(),
                mode: self.mode,
                adapter: BrokerAdapterKind::KiteCli,
                state: SessionState::Expired,
                user_id: None,
                login_utc: None,
                expires_utc: None,
                message: "Kite CLI doctor reported not ready; run `kite auth login` manually"
                    .into(),
            },
            Err(BrokerError::SessionExpired(msg)) => SessionInfo {
                account_id: self.account_id.clone(),
                mode: self.mode,
                adapter: BrokerAdapterKind::KiteCli,
                state: SessionState::Expired,
                user_id: None,
                login_utc: None,
                expires_utc: None,
                message: msg,
            },
            Err(e) => SessionInfo {
                account_id: self.account_id.clone(),
                mode: self.mode,
                adapter: BrokerAdapterKind::KiteCli,
                state: SessionState::Unauthenticated,
                user_id: None,
                login_utc: None,
                expires_utc: None,
                message: e.to_string(),
            },
        }
    }

    fn fetch_margins(&self, now_utc: DateTime<Utc>) -> Result<MarginsSnapshot, BrokerError> {
        // R7-2: Verify authenticated account identity before returning account-scoped data!
        self.ensure_verified_account_identity()?;
        let data = self.exec_json(&["user".into(), "margins".into()], false)?;
        parse_kite_margins_data(&data, now_utc)
    }

    fn fetch_orders(&self) -> Result<FetchBatch<BrokerOrderSnapshot>, BrokerError> {
        self.ensure_verified_account_identity()?;
        let now = (self.clock)();
        let data = self.exec_json(&["orders".into(), "list".into()], false)?;
        parse_kite_orders_array(&data, now)
    }

    fn fetch_trades(&self) -> Result<FetchBatch<BrokerTradeSnapshot>, BrokerError> {
        self.ensure_verified_account_identity()?;
        let now = (self.clock)();
        let data = self.exec_json(&["orders".into(), "trades".into()], false)?;
        parse_kite_trades_array(&data, now)
    }

    fn fetch_positions(&self, now_utc: DateTime<Utc>) -> Result<PositionsFetchResult, BrokerError> {
        self.ensure_verified_account_identity()?;
        let data = self.exec_json(&["portfolio".into(), "positions".into()], false)?;
        parse_kite_positions_data(&data, now_utc)
    }

    fn fetch_holdings(&self) -> Result<FetchBatch<HoldingSnapshot>, BrokerError> {
        self.ensure_verified_account_identity()?;
        let data = self.exec_json(&["portfolio".into(), "holdings".into()], false)?;
        parse_kite_holdings_array(&data)
    }

    fn place_order(&self, req: &PlaceOrderRequest) -> Result<PlaceOrderAck, BrokerError> {
        self.enforce_source_policy(Some(req.internal_id), &req.source, "place_order")?;
        self.ensure_live_mode()?;
        if req.quantity == 0 {
            return Err(BrokerError::InvalidInput(
                "order quantity must be > 0".into(),
            ));
        }
        let mp_param = validate_market_protection_param(req.order_type, req.market_protection)?;

        let mut args = vec![
            "orders".into(),
            "place".into(),
            "--exchange".into(),
            req.exchange.to_string(),
            "--tradingsymbol".into(),
            req.tradingsymbol.clone(),
            "--transaction-type".into(),
            side_to_kite(req.side).into(),
            "--order-type".into(),
            order_type_to_kite(req.order_type).into(),
            "--quantity".into(),
            req.quantity.to_string(),
            "--product".into(),
            product_to_kite(req.product).into(),
            "--tag".into(),
            req.client_tag.as_str().to_string(),
        ];

        push_validity_args(&mut args, req.validity)?;
        if let Some(p) = req.price {
            args.push("--price".into());
            args.push(p.to_string());
        }
        if let Some(tp) = req.trigger_price {
            args.push("--trigger-price".into());
            args.push(tp.to_string());
        }
        if let Some(mp) = mp_param {
            args.push("--market-protection".into());
            args.push(mp);
        }
        if req.confirm {
            // R5-2: Verify authenticated CLI account identity before sending any live order!
            self.ensure_verified_account_identity()?;
            args.push("--confirm".into());
        }

        let data = self.exec_json(&args, req.confirm)?;
        if !req.confirm {
            return Ok(PlaceOrderAck {
                broker_order_id: String::new(),
                dry_run: true,
            });
        }
        if data.get("dry_run").and_then(|v| v.as_bool()) == Some(true) {
            return Err(BrokerError::AmbiguousNetwork(
                "kite orders place returned dry_run=true despite --confirm".into(),
            ));
        }
        let order_id = validate_ack_order_id(
            data.get("order_id").and_then(|v| v.as_str()),
            None,
            "kite orders place",
        )?;
        Ok(PlaceOrderAck {
            broker_order_id: order_id,
            dry_run: false,
        })
    }

    fn modify_order(&self, req: &ModifyOrderRequest) -> Result<OrderMutationAck, BrokerError> {
        self.enforce_source_policy(req.internal_id, &req.source, "modify_order")?;
        self.ensure_live_mode()?;
        let broker_order_id = validate_broker_order_id(&req.broker_order_id)?;
        if req.quantity == 0 {
            return Err(BrokerError::InvalidInput(
                "modify_order requires quantity > 0".into(),
            ));
        }
        let mp_param = validate_market_protection_param(req.order_type, req.market_protection)?;

        // R5-1: Installed `kite` CLI requires `--order-id <ORDER_ID>` (not a positional arg)!
        let mut args = vec![
            "orders".into(),
            "modify".into(),
            "--order-id".into(),
            broker_order_id.to_string(),
            "--order-type".into(),
            order_type_to_kite(req.order_type).into(),
            "--quantity".into(),
            req.quantity.to_string(),
        ];
        // R2-SF6: Always forward --validity (and --validity-ttl) on CLI modify!
        push_validity_args(&mut args, req.validity)?;
        if let Some(p) = req.price {
            args.push("--price".into());
            args.push(p.to_string());
        }
        if let Some(tp) = req.trigger_price {
            args.push("--trigger-price".into());
            args.push(tp.to_string());
        }
        if let Some(mp) = mp_param {
            args.push("--market-protection".into());
            args.push(mp);
        }
        if req.confirm {
            // R5-2: Verify authenticated CLI account identity before sending any live modify!
            self.ensure_verified_account_identity()?;
            args.push("--confirm".into());
        }
        let data = self.exec_json(&args, req.confirm)?;
        if !req.confirm {
            return Ok(OrderMutationAck {
                broker_order_id: req.broker_order_id.clone(),
                dry_run: true,
            });
        }
        if data.get("dry_run").and_then(|v| v.as_bool()) == Some(true) {
            return Err(BrokerError::AmbiguousNetwork(
                "kite orders modify returned dry_run=true despite --confirm".into(),
            ));
        }
        let order_id = validate_ack_order_id(
            data.get("order_id").and_then(|v| v.as_str()),
            Some(broker_order_id),
            "kite orders modify",
        )?;
        Ok(OrderMutationAck {
            broker_order_id: order_id,
            dry_run: false,
        })
    }

    fn cancel_order(&self, req: &CancelOrderRequest) -> Result<OrderMutationAck, BrokerError> {
        self.enforce_source_policy(req.internal_id, &req.source, "cancel_order")?;
        self.ensure_live_mode()?;
        let broker_order_id = validate_broker_order_id(&req.broker_order_id)?;
        // R5-1: Installed `kite` CLI requires `--order-id <ORDER_ID>` (not a positional arg)!
        let mut args = vec![
            "orders".into(),
            "cancel".into(),
            "--order-id".into(),
            broker_order_id.to_string(),
        ];
        if req.confirm {
            // R5-2: Verify authenticated CLI account identity before sending any live cancel!
            self.ensure_verified_account_identity()?;
            args.push("--confirm".into());
        }
        let data = self.exec_json(&args, req.confirm)?;
        if !req.confirm {
            return Ok(OrderMutationAck {
                broker_order_id: req.broker_order_id.clone(),
                dry_run: true,
            });
        }
        if data.get("dry_run").and_then(|v| v.as_bool()) == Some(true) {
            return Err(BrokerError::AmbiguousNetwork(
                "kite orders cancel returned dry_run=true despite --confirm".into(),
            ));
        }
        let order_id = validate_ack_order_id(
            data.get("order_id").and_then(|v| v.as_str()),
            Some(broker_order_id),
            "kite orders cancel",
        )?;
        Ok(OrderMutationAck {
            broker_order_id: order_id,
            dry_run: false,
        })
    }
}
