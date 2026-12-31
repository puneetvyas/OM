use crate::adapter::{
    BrokerAdapter, BrokerAdapterKind, BrokerError, BrokerTradeSnapshot, CancelOrderRequest,
    HoldingSnapshot, MarginsSnapshot, ModifyOrderRequest, PlaceOrderAck, PlaceOrderRequest,
    PositionsSnapshot, SessionInfo, SessionState,
};
use crate::kite_connect::{
    order_type_to_kite, parse_kite_holdings_array, parse_kite_margins_data,
    parse_kite_orders_array, parse_kite_positions_data, parse_kite_trades_array, product_to_kite,
    side_to_kite,
};
use chrono::{DateTime, Utc};
use om_domain::{
    BrokerOrderSnapshot, MarketProtection, OrderSource, OrderType, TradingMode, Validity,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::process::Command;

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

/// Production runner executing the installed `kite` binary directly via `std::process::Command`.
#[derive(Debug, Default)]
pub struct SystemCommandRunner;

impl CommandRunner for SystemCommandRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<CommandOutput, String> {
        let out = Command::new(program)
            .args(args)
            .output()
            .map_err(|e| format!("failed to execute '{program}': {e}"))?;
        Ok(CommandOutput {
            exit_code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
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
/// - Intended for reads, diagnostics (`doctor`), and **manual fallback orders only**.
/// - **Hard-blocks** any order whose `OrderSource` is `Strategy`, `Schedule`, or `AlertRule` (`ACT-12`).
/// - Never invokes `kite auth login`, `kite auth logout`, or interactive `kite tui`.
pub struct KiteCliAdapter<'a> {
    account_id: String,
    mode: TradingMode,
    binary: String,
    runner: &'a dyn CommandRunner,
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
            clock: Utc::now,
        }
    }

    pub fn with_binary(mut self, binary: impl Into<String>) -> Self {
        self.binary = binary.into();
        self
    }

    pub fn with_clock(mut self, clock: fn() -> DateTime<Utc>) -> Self {
        self.clock = clock;
        self
    }

    /// Hard policy guard (`ACT-12`): automated sources may NEVER route through `kite` CLI!
    pub fn enforce_source_policy(source: &OrderSource) -> Result<(), BrokerError> {
        if source.is_automated() {
            return Err(BrokerError::AutomatedOrderBlockedOnKiteCli {
                order_source: source.clone(),
            });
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

        let parsed: serde_json::Value = serde_json::from_str(out.stdout.trim()).map_err(|e| {
            if is_order_mutation && out.exit_code != 0 {
                BrokerError::AmbiguousNetwork(format!(
                    "kite CLI exited {} with non-JSON stdout: {e}",
                    out.exit_code
                ))
            } else {
                BrokerError::Parse(format!("invalid kite CLI JSON: {e}"))
            }
        })?;

        if out.exit_code != 0 || parsed.get("ok").and_then(|v| v.as_bool()) == Some(false) {
            let err_type = parsed
                .pointer("/error/type")
                .and_then(|v| v.as_str())
                .unwrap_or("KiteCliError");
            let msg = parsed
                .pointer("/error/message")
                .and_then(|v| v.as_str())
                .unwrap_or_else(|| out.stderr.trim())
                .to_string();

            return match err_type {
                "MissingSession" | "TokenException" => {
                    Err(BrokerError::SessionExpired(format!("{err_type}: {msg}")))
                }
                "CloudflareBlocked" | "NetworkException" => {
                    if is_order_mutation {
                        Err(BrokerError::AmbiguousNetwork(format!("{err_type}: {msg}")))
                    } else {
                        Err(BrokerError::Connectivity(format!("{err_type}: {msg}")))
                    }
                }
                "InputException" => Err(BrokerError::InvalidInput(msg)),
                _ => Err(BrokerError::Rejected {
                    plain_reason: format!("Kite CLI rejected request ({err_type})."),
                    raw_reason: format!("{err_type}: {msg}"),
                }),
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
                login_utc: None,
                expires_utc: None,
                message: "Kite CLI doctor passed (read/manual-fallback ready)".into(),
            },
            Ok(_) => SessionInfo {
                account_id: self.account_id.clone(),
                mode: self.mode,
                adapter: BrokerAdapterKind::KiteCli,
                state: SessionState::Expired,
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
                login_utc: None,
                expires_utc: None,
                message: msg,
            },
            Err(e) => SessionInfo {
                account_id: self.account_id.clone(),
                mode: self.mode,
                adapter: BrokerAdapterKind::KiteCli,
                state: SessionState::Unauthenticated,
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

    fn fetch_orders(&self) -> Result<Vec<BrokerOrderSnapshot>, BrokerError> {
        let now = (self.clock)();
        let data = self.exec_json(&["orders".into(), "list".into()], false)?;
        parse_kite_orders_array(&data, now)
    }

    fn fetch_trades(&self) -> Result<Vec<BrokerTradeSnapshot>, BrokerError> {
        let now = (self.clock)();
        let data = self.exec_json(&["orders".into(), "trades".into()], false)?;
        parse_kite_trades_array(&data, now)
    }

    fn fetch_positions(&self, now_utc: DateTime<Utc>) -> Result<PositionsSnapshot, BrokerError> {
        let data = self.exec_json(&["portfolio".into(), "positions".into()], false)?;
        parse_kite_positions_data(&data, now_utc)
    }

    fn fetch_holdings(&self) -> Result<Vec<HoldingSnapshot>, BrokerError> {
        let data = self.exec_json(&["portfolio".into(), "holdings".into()], false)?;
        parse_kite_holdings_array(&data)
    }

    fn place_order(&self, req: &PlaceOrderRequest) -> Result<PlaceOrderAck, BrokerError> {
        // ACT-12: Unconditionally block strategies, schedules, and alert rules!
        Self::enforce_source_policy(&req.source)?;
        if req.quantity == 0 {
            return Err(BrokerError::InvalidInput(
                "order quantity must be > 0".into(),
            ));
        }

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
        if req.order_type == OrderType::Market {
            let mp = req.market_protection.ok_or_else(|| {
                BrokerError::InvalidInput(
                    "market order requires non-zero market_protection (never send 0)".into(),
                )
            })?;
            match mp {
                MarketProtection::Auto => {
                    args.push("--market-protection".into());
                    args.push("-1".into());
                }
                MarketProtection::Percent(pct) => {
                    if pct <= Decimal::ZERO || pct > Decimal::from(100) {
                        return Err(BrokerError::InvalidInput(format!(
                            "market_protection percent must be in (0, 100], got {pct}"
                        )));
                    }
                    args.push("--market-protection".into());
                    args.push(pct.to_string());
                }
            }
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

    fn modify_order(&self, req: &ModifyOrderRequest) -> Result<String, BrokerError> {
        Self::enforce_source_policy(&req.source)?;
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
        if req.confirm {
            args.push("--confirm".into());
        }
        let data = self.exec_json(&args, req.confirm)?;
        Ok(data
            .get("order_id")
            .and_then(|v| v.as_str())
            .unwrap_or(&req.broker_order_id)
            .to_string())
    }

    fn cancel_order(&self, req: &CancelOrderRequest) -> Result<String, BrokerError> {
        Self::enforce_source_policy(&req.source)?;
        let mut args = vec![
            "orders".into(),
            "cancel".into(),
            req.broker_order_id.clone(),
        ];
        if req.confirm {
            args.push("--confirm".into());
        }
        let data = self.exec_json(&args, req.confirm)?;
        Ok(data
            .get("order_id")
            .and_then(|v| v.as_str())
            .unwrap_or(&req.broker_order_id)
            .to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use om_domain::{ClientTag, Exchange, OrderRole, Price, Product, Side};
    use std::sync::Mutex;
    use uuid::Uuid;

    struct MockRunner {
        output: CommandOutput,
        calls: Mutex<Vec<Vec<String>>>,
    }

    impl CommandRunner for MockRunner {
        fn run(&self, _program: &str, args: &[String]) -> Result<CommandOutput, String> {
            self.calls.lock().unwrap().push(args.to_vec());
            Ok(self.output.clone())
        }
    }

    #[test]
    fn act_12_hard_blocks_all_automated_sources_without_spawning_cli() {
        let runner = MockRunner {
            output: CommandOutput {
                exit_code: 0,
                stdout: r#"{"order_id":"SHOULD_NEVER_RUN"}"#.into(),
                stderr: String::new(),
            },
            calls: Mutex::new(Vec::new()),
        };
        let adapter = KiteCliAdapter::new("puneet-main", TradingMode::Paper, &runner);

        let automated_sources = [
            OrderSource::Strategy {
                strategy_id: "orb".into(),
                version: "1.0".into(),
                signal: "sig-1".into(),
            },
            OrderSource::Schedule {
                schedule_id: "sched-1".into(),
            },
            OrderSource::AlertRule {
                alert_id: "alt-1".into(),
            },
        ];

        for src in automated_sources {
            let req = PlaceOrderRequest {
                internal_id: Uuid::now_v7(),
                client_tag: ClientTag::generate(OrderRole::Entry),
                source: src,
                exchange: Exchange::NSE,
                tradingsymbol: "INFY".into(),
                side: Side::Buy,
                product: Product::CNC,
                order_type: OrderType::Limit,
                validity: Validity::Day,
                quantity: 10,
                price: Some(Price::from_str_exact("1500.00").unwrap()),
                trigger_price: None,
                market_protection: None,
                confirm: true,
            };
            let err = adapter.place_order(&req).unwrap_err();
            assert_eq!(err.cli_exit_code(), 3);
            assert!(matches!(
                err,
                BrokerError::AutomatedOrderBlockedOnKiteCli { .. }
            ));
        }

        // Zero subprocesses were ever executed!
        assert!(runner.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn parses_doctor_margins_and_dry_run_manual_fallback() {
        let runner = MockRunner {
            output: CommandOutput {
                exit_code: 0,
                stdout: serde_json::json!({
                    "equity": {
                        "enabled": true,
                        "net": 450000.00,
                        "available": {"cash": 400000.00, "collateral": 50000.00},
                        "utilised": {"debits": 50000.00}
                    },
                    "commodity": {
                        "enabled": false,
                        "net": 0,
                        "available": {"cash": 0, "collateral": 0},
                        "utilised": {"debits": 0}
                    }
                })
                .to_string(),
                stderr: String::new(),
            },
            calls: Mutex::new(Vec::new()),
        };
        let adapter = KiteCliAdapter::new("puneet-main", TradingMode::Paper, &runner);
        let margins = adapter.fetch_margins(Utc::now()).unwrap();
        assert!(margins.equity.enabled);
        assert_eq!(
            margins.equity.available_cash,
            om_domain::Money::from_str_exact("400000.00").unwrap()
        );
        assert_eq!(
            margins.equity.used_margin,
            om_domain::Money::from_str_exact("50000.00").unwrap()
        );
        assert_eq!(margins.equity.utilisation_pct(), Decimal::from(10));

        let dry_runner = MockRunner {
            output: CommandOutput {
                exit_code: 0,
                stdout: r#"{"dry_run": true, "method": "POST", "path": "/orders/regular"}"#.into(),
                stderr: String::new(),
            },
            calls: Mutex::new(Vec::new()),
        };
        let dry_adapter = KiteCliAdapter::new("puneet-main", TradingMode::Paper, &dry_runner);
        let ack = dry_adapter
            .place_order(&PlaceOrderRequest {
                internal_id: Uuid::now_v7(),
                client_tag: ClientTag::generate(OrderRole::Entry),
                source: OrderSource::Cli,
                exchange: Exchange::NSE,
                tradingsymbol: "INFY".into(),
                side: Side::Buy,
                product: Product::CNC,
                order_type: OrderType::Limit,
                validity: Validity::Day,
                quantity: 1,
                price: Some(Price::from_str_exact("1500").unwrap()),
                trigger_price: None,
                market_protection: None,
                confirm: false,
            })
            .unwrap();
        assert!(ack.dry_run);
        assert!(!dry_runner.calls.lock().unwrap()[0].contains(&"--confirm".to_string()));
    }
}
