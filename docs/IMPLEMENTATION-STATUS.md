# OM — Implementation Status Inventory

- **Current Baseline:** `v0.4` (`phase1C` signed off for 1D); Live enablement gated on `L-1`–`L-5` in [DECISIONS.md](DECISIONS.md)
- **Workspace Crates (`Cargo.toml` version `0.1.0`):** `crates/om-domain`, `crates/om-storage`, `crates/om-broker`, `crates/om-risk`
- **Last Updated:** 2027-01-01

---

## Capability Matrix

| Capability | Status | Crate / Path | Notes & Boundaries |
| --- | --- | --- | --- |
| Exact decimal money & tick alignment | ✅ Implemented (1A) | `crates/om-domain/src/money.rs` | `Money`, `Price` backed by `rust_decimal::Decimal`; zero floats |
| 10-state Order FSM & in-flight overlays | ✅ Implemented (1A) | `crates/om-domain/src/order.rs` | Monotonic ranking, `PendingCancel`/`PendingReplace`, `max(old, new)` exposure, `AnomalyRequireHalt` vs `IgnoredStale` |
| 20-char Kite `client_tag` generator | ✅ Implemented (1A) | `crates/om-domain/src/tag.rs` | `OM` + role (`E\|X\|F\|B`) + 17-char custom 85-bit Crockford Base32 (`42b ms + 16b seq + 27b UUIDv4 rand`) |
| Risk configuration & loosening guard | ✅ Implemented (1A + 1C) | `crates/om-domain/src/config.rs`, `config/defaults.toml` | Validates thresholds and distinguishes immediate tightening vs next-day loosening across all fields including `RSK-11` `restricted_symbols`, `restricted_products`, and minute-resolution IST `restricted_hours` |
| Reconciliation pure matcher (Tiers 1–3) | ✅ Implemented (1A) | `crates/om-domain/src/reconcile.rs` | Exact Tier-1 match, returns `Tier2MultiMatch` (no leg auto-resolve yet), Tier-3 lower-bound `[anchor - 5s, ∞)` |
| SQLite ledger & atomic Migrations 001–003 | ✅ Implemented (1A/1B/1C) | `crates/om-storage/src/migrations.rs`, `ledger.rs` | WAL + `FULL` sync, atomic fills, optimistic version lock, chronological 1-tx `persist_order_admission`, `find_by_internal_id`, batched `save_order_transitions_batch` (`NFR-2`), halt persistence, plus Migration 003 (`risk_config_state`, `flatten_sessions`, `paper_snapshots`) |
| HMAC-SHA256 audit chain & signed external anchor | ✅ Implemented (1A) | `crates/om-storage/src/audit.rs`, `ledger.rs` | Fail-closed integrity latch, transient SQLite/IO separation, forensic quarantine recovery, standalone `POLICY_BLOCK` |
| Native macOS Keychain secret store | ✅ Implemented (1A) | `crates/om-storage/src/keychain.rs` | Native Security.framework FFI + `SecretString` redaction; live Keychain test is `#[ignore]` |
| Unified `BrokerAdapter` trait & error exit codes | ✅ Implemented (1B) | `crates/om-broker/src/adapter.rs` | `FetchBatch<T>` preserves good rows + surfaces unsupported rows (`MTF`/`CO`); redacted HTTP Debug |
| Kite Connect v3 REST adapter & OAuth session | ✅ Implemented (1B) | `crates/om-broker/src/kite_connect.rs`, `session.rs` | Hard Live-only gate, `DataException` → `AmbiguousNetwork`, `market_protection`, `state`-bound OAuth, dedicated pinned `user_id`, request/ack `broker_order_id` validation |
| Hardened HTTPS (`curl`), SNTP & loopback OAuth | ✅ Implemented (1B) | `crates/om-broker/src/net.rs` | `/usr/bin/curl -q --config -` (`globoff`, `compressed`, `retry = 0`), RFC 4330 SNTP offset/RTT/freshness, loopback OAuth listener |
| `kite` CLI fallback adapter & binary contract test | ✅ Implemented (1B) | `crates/om-broker/src/kite_cli.rs` | Account-verified reads & live mutations (`user profile`), `--order-id`, `ACT-12` block + audit, `Stdio::null()`, process-group timeout |
| Daily instrument refresh, guards, diffs & search | ✅ Implemented (1B) | `crates/om-broker/src/instruments.rs` | `10,000` min total + per-exchange floors, per-exchange drop guard, `INDICES` preservation, trading-conflict quarantine |
| Binary/text WebSocket codecs, staleness & 5s/15s feed health | ✅ Implemented (1B + 1C) | `crates/om-broker/src/kite_ws.rs`, `config/holidays.toml` | 1B/8B/28B/32B/44B/184B tick codecs, `WsPostbackBuffer`, `SubscriptionAllocator`, dual-clock staleness, `FeedHealth` 5s warning (`NFR-7`), 2026–2027 holiday/provisional calendar |
| 7-point pre-market readiness evaluator | ✅ Implemented (1B) | `crates/om-broker/src/premarket.rs` | Deterministic `Ready` / `ReadyWithWarnings` / `Blocked` / `HaltAutomation` verdicts ([PREMARKET-CHECKS.md](PREMARKET-CHECKS.md)) |
| Risk Gate (`RSK-1..11`) | ✅ Implemented (1C) | `crates/om-risk/src/gate/` | Typed `RuleId` rules, `MarginFresh` (`300s`), `contract_multiplier`, persistent `RiskConfigManager` with immediate tightening |
| Execution pipeline & rate queue | ✅ Implemented (1C) | `crates/om-risk/src/execution/`, `rate_limiter.rs` | Immutable `AdmittedOrder`, full gate re-check before sending, `DispatchBatch`, ambiguous-modify reconciliation, `8/s` + `400/min` with a separate exit lane. Rules in [EXECUTION-INVARIANTS.md](EXECUTION-INVARIANTS.md) |
| Restart recovery of orders and Flatten | ✅ Implemented (1C) | `crates/om-risk/src/execution/recovery.rs`, `controls/recovery.rs` | `recover_account`; see [RECOVERY-MATRIX.md](RECOVERY-MATRIX.md) *(broker matching of `Unknown` orders is the 1D reconciliation loop)* |
| Batched Halt & durable per-leg Flatten (`STP-1..6`) | ✅ Implemented (1C) | `crates/om-risk/src/controls/` | Batched single-tx Halt (11–21 ms / 50 orders; rate-budgeted cancels, survives stale versions/audit failure, retries 429 cancels, aggregate stop & CNC holding preservation, Flatten preservation), durable per-`(Exchange, Symbol, Product)` `FlattenSession` (zero double-cancel, completion requires a zero position and no order that could still execute, `BoundedLimit` stale-feed close, routed through `AccountExecutor`) *(UI/CLI `STP-3` & strategy-runtime pause ack follow in 1D/1E/R3)* |
| Modular Offline Paper Engine (`STR-1`, `ORD-1..3`) | ✅ Implemented (1C) | `crates/om-risk/src/paper/`, `config/charges.toml` | Split by responsibility; single mutable `QuoteBook`, weekend/closed-market guard, Friday->Monday `Day` expiry, ₹1 option Auto protection floor, single-charge split CNC sale, 100% option buyer premium margin, `SL`/`SL-M` modify reset, 1-tick slippage, 4-decimal CDS, April 2026 `config/charges.toml`, saves with schema/account/mode checks and visible failures (file or SQLite `paper_snapshots`), O(1) indexed MTM/orders (`0.33–0.35 ms` / 3k ticks / 1k positions / 5k history), `PaperExecutionEvent` stream *(whole-state saves slow down with history: a journal is needed before long sessions; 10-day soak in 1F)* |
| Core daemon, IPC server & live WS driver | ⏳ Planned (Phase 1D) | `crates/om-core/` *(to create)* | Async daemon, live Kite WS socket driver, WS-buffer-first reconciliation orchestration |
| `tt` companion CLI binary | ⏳ Planned (Phase 1D) | `crates/tt/` *(to create)* | `session`, `quote`, `order`, `positions`, `risk`, `doctor`, `--json`, exit codes `0..7` |
| Parquet + DuckDB market history store | ⏳ Planned (Phase 1D) | `crates/om-storage/` | Partitioned tick/candle persistence (30-day rolling ticks) |
| Desktop Terminal UI (Tauri v2 + React/TS) | ⏳ Planned (Phase 1E) | `desktop/` *(to create)* | Dockable multi-monitor workspace, watchlists, charts, depth ladder, order tickets, health view |
| Failure drills & 10-day paper soak | ⏳ Planned (Phase 1F) | `tests/` *(to create)* | `ACT-1..5` and `ACT-8..12` drills + 10 trading days paper soak |
| Isolated Python strategy runtime & backtester | ⏳ Planned (R3) | `strategies/` *(to create)* | Subprocess-isolated strategies over scoped local tokens |
