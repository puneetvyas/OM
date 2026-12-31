use crate::adapter::{
    BrokerAdapter, BrokerAdapterKind, BrokerError, BrokerTradeSnapshot, CancelOrderRequest,
    FetchBatch, HoldingSnapshot, MarginsSnapshot, ModifyOrderRequest, OrderMutationAck,
    PlaceOrderAck, PlaceOrderRequest, PositionsFetchResult, SessionInfo, SessionState,
};
use crate::kite_connect::{
    explain_kite_rejection, is_definite_kite_rejection, order_type_to_kite,
    parse_kite_holdings_array, parse_kite_margins_data, parse_kite_orders_array,
    parse_kite_positions_data, parse_kite_trades_array, product_to_kite, side_to_kite,
    validate_market_protection_param,
};
use chrono::{DateTime, Utc};
use om_domain::{BrokerOrderSnapshot, OrderSource, TradingMode, Validity};
use om_storage::{Ledger, RiskDecisionRecord};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use uuid::Uuid;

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

/// Production runner executing the installed `kite` binary directly with a hard wall-clock
/// timeout so a hung `kite` process can never block `om-core` forever (SF-O4).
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
        let mut child = Command::new(program)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("failed to spawn '{program}': {e}"))?;

        let mut stdout_pipe = child
            .stdout
            .take()
            .ok_or_else(|| "failed to capture child stdout".to_string())?;
        let mut stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| "failed to capture child stderr".to_string())?;

        let out_thread = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout_pipe.read_to_end(&mut buf);
            buf
        });
        let err_thread = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr_pipe.read_to_end(&mut buf);
            buf
        });

        let deadline = Instant::now() + self.timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = out_thread.join();
                        let _ = err_thread.join();
                        return Err(format!(
                            "command '{program}' timed out after {}ms",
                            self.timeout.as_millis()
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("failed waiting on '{program}': {e}"));
                }
            }
        };

        let stdout_bytes = out_thread.join().unwrap_or_default();
        let stderr_bytes = err_thread.join().unwrap_or_default();

        Ok(CommandOutput {
            exit_code: status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
            stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
        })
    }
}

/// Audit sink notified whenever `KiteCliAdapter` blocks an automated order under `ACT-12` (SF-O3).
pub trait PolicyBlockRecorder: Send + Sync {
    fn record_act12_block(
        &self,
        internal_id: Option<Uuid>,
        order_source: &OrderSource,
        action: &str,
        now_utc: DateTime<Utc>,
    );
}

/// Persists `ACT-12` blocks as `BLOCK` `risk_decisions` + HMAC-chained `audit_log` rows in SQLite.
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
    ) {
        if let (Some(order_id), Ok(mut guard)) = (internal_id, self.ledger.lock()) {
            let rec = RiskDecisionRecord {
                decision_id: Uuid::now_v7(),
                internal_id: order_id,
                result: "BLOCK".into(),
                rules_json: serde_json::json!(["ACT-12"]).to_string(),
                snapshot_json: serde_json::json!({
                    "adapter": "KiteCli",
                    "action": action,
                    "order_source": order_source,
                    "reason": "automated order source forbidden on Kite CLI adapter",
                })
                .to_string(),
                override_note: None,
                decided_utc: now_utc,
            };
            let _ = guard.record_risk_decision(&rec);
        }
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
/// - Intended for reads, diagnostics (`doctor`), and **Live manual fallback orders only**.
/// - Refuses `place_order`/`modify_order`/`cancel_order` whenever `mode != TradingMode::Live` (MF-1).
/// - **Hard-blocks** any order whose `OrderSource` is `Strategy`, `Schedule`, or `AlertRule` (`ACT-12`),
///   recording the block via `PolicyBlockRecorder` when configured (SF-O3).
/// - Never invokes `kite auth login`, `kite auth logout`, or interactive `kite tui`.
pub struct KiteCliAdapter<'a> {
    account_id: String,
    mode: TradingMode,
    binary: String,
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
            runner,
            policy_recorder: None,
            clock: Utc::now,
        }
    }

    pub fn with_binary(mut self, binary: impl Into<String>) -> Self {
        self.binary = binary.into();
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

    /// Hard policy guard (`ACT-12`): automated sources may NEVER route through `kite` CLI!
    pub fn enforce_source_policy(
        &self,
        internal_id: Option<Uuid>,
        source: &OrderSource,
        action: &str,
    ) -> Result<(), BrokerError> {
        if source.is_automated() {
            if let Some(rec) = self.policy_recorder {
                rec.record_act12_block(internal_id, source, action, (self.clock)());
            }
            return Err(BrokerError::AutomatedOrderBlockedOnKiteCli {
                order_source: source.clone(),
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
        let mut args = Vec::with_capacity(sub_args.len() + 1);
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
                // MF-2: TimeoutError, GeneralException, NetworkException, CloudflareBlocked, or unknown
                // on an order mutation MUST become AmbiguousNetwork (never final Rejected)!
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

    /// Runs `kite --json doctor` to verify CLI installation, configuration, and session readiness.
    pub fn doctor(&self) -> Result<KiteCliDoctorReport, BrokerError> {
        let raw = self.exec_json(&["doctor".into()], false)?;
        let ok = raw.get("ok").and_then(|v| v.as_bool()).unwrap_or(true);
        Ok(KiteCliDoctorReport { ok, raw })
    }

    /// Runs `kite --json market quote <EXCHANGE:SYMBOL>` for diagnostic/read-only quote checks.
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

impl BrokerAdapter for KiteCliAdapter<'_> {
    fn kind(&self) -> BrokerAdapterKind {
        BrokerAdapterKind::KiteCli
    }

    fn session_info(&self, _now_utc: DateTime<Utc>) -> SessionInfo {
        match self.doctor() {
            Ok(doc) if doc.ok => SessionInfo {
                account_id: self.account_id.clone(),
                mode: self.mode,
                adapter: BrokerAdapterKind::KiteCli,
                state: SessionState::SignedIn,
                user_id: None,
                login_utc: None,
                expires_utc: None,
                message: "Kite CLI doctor passed (read/manual-fallback ready)".into(),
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
        let data = self.exec_json(&["user".into(), "margins".into()], false)?;
        parse_kite_margins_data(&data, now_utc)
    }

    fn fetch_orders(&self) -> Result<FetchBatch<BrokerOrderSnapshot>, BrokerError> {
        let now = (self.clock)();
        let data = self.exec_json(&["orders".into(), "list".into()], false)?;
        parse_kite_orders_array(&data, now)
    }

    fn fetch_trades(&self) -> Result<FetchBatch<BrokerTradeSnapshot>, BrokerError> {
        let now = (self.clock)();
        let data = self.exec_json(&["orders".into(), "trades".into()], false)?;
        parse_kite_trades_array(&data, now)
    }

    fn fetch_positions(&self, now_utc: DateTime<Utc>) -> Result<PositionsFetchResult, BrokerError> {
        let data = self.exec_json(&["portfolio".into(), "positions".into()], false)?;
        parse_kite_positions_data(&data, now_utc)
    }

    fn fetch_holdings(&self) -> Result<FetchBatch<HoldingSnapshot>, BrokerError> {
        let data = self.exec_json(&["portfolio".into(), "holdings".into()], false)?;
        parse_kite_holdings_array(&data)
    }

    fn place_order(&self, req: &PlaceOrderRequest) -> Result<PlaceOrderAck, BrokerError> {
        // ACT-12 first (records audit block even if paper/live) + Live mode guard (MF-1).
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

        match req.validity {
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
            args.push("--confirm".into());
        }

        let data = self.exec_json(&args, req.confirm)?;
        if data.get("dry_run").and_then(|v| v.as_bool()) == Some(true) || !req.confirm {
            return Ok(PlaceOrderAck {
                broker_order_id: String::new(),
                dry_run: true,
            });
        }
        let order_id = data
            .get("order_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                BrokerError::AmbiguousNetwork("kite orders place missing order_id".into())
            })?;
        Ok(PlaceOrderAck {
            broker_order_id: order_id.to_string(),
            dry_run: false,
        })
    }

    fn modify_order(&self, req: &ModifyOrderRequest) -> Result<OrderMutationAck, BrokerError> {
        self.enforce_source_policy(req.internal_id, &req.source, "modify_order")?;
        self.ensure_live_mode()?;
        if req.broker_order_id.trim().is_empty() || req.quantity == 0 {
            return Err(BrokerError::InvalidInput(
                "modify_order requires non-empty broker_order_id and quantity > 0".into(),
            ));
        }
        let mp_param = validate_market_protection_param(req.order_type, req.market_protection)?;

        let mut args = vec![
            "orders".into(),
            "modify".into(),
            req.broker_order_id.clone(),
            "--order-type".into(),
            order_type_to_kite(req.order_type).into(),
            "--quantity".into(),
            req.quantity.to_string(),
        ];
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
            args.push("--confirm".into());
        }
        let data = self.exec_json(&args, req.confirm)?;
        if data.get("dry_run").and_then(|v| v.as_bool()) == Some(true) || !req.confirm {
            return Ok(OrderMutationAck {
                broker_order_id: req.broker_order_id.clone(),
                dry_run: true,
            });
        }
        let order_id = data
            .get("order_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                BrokerError::AmbiguousNetwork("kite orders modify missing order_id".into())
            })?;
        Ok(OrderMutationAck {
            broker_order_id: order_id.to_string(),
            dry_run: false,
        })
    }

    fn cancel_order(&self, req: &CancelOrderRequest) -> Result<OrderMutationAck, BrokerError> {
        self.enforce_source_policy(req.internal_id, &req.source, "cancel_order")?;
        self.ensure_live_mode()?;
        if req.broker_order_id.trim().is_empty() {
            return Err(BrokerError::InvalidInput(
                "cancel_order requires non-empty broker_order_id".into(),
            ));
        }
        let mut args = vec![
            "orders".into(),
            "cancel".into(),
            req.broker_order_id.clone(),
        ];
        if req.confirm {
            args.push("--confirm".into());
        }
        let data = self.exec_json(&args, req.confirm)?;
        if data.get("dry_run").and_then(|v| v.as_bool()) == Some(true) || !req.confirm {
            return Ok(OrderMutationAck {
                broker_order_id: req.broker_order_id.clone(),
                dry_run: true,
            });
        }
        let order_id = data
            .get("order_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                BrokerError::AmbiguousNetwork("kite orders cancel missing order_id".into())
            })?;
        Ok(OrderMutationAck {
            broker_order_id: order_id.to_string(),
            dry_run: false,
        })
    }
}
