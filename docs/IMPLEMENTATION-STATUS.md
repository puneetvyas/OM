# OM — Implementation Status Inventory

- **Current Baseline:** `v0.3` / `phase1B` (Phase 1A complete; Phase 1B signed off for Phase 1C; Live enablement gated on `L-1`–`L-5` in [DECISIONS.md](DECISIONS.md))
- **Workspace Crates (`Cargo.toml` version `0.1.0`):** `crates/om-domain`, `crates/om-storage`, `crates/om-broker`
- **Last Updated:** 2026-12-31

---

## Capability Matrix

| Capability | Status | Crate / Path | Notes & Boundaries |
| --- | --- | --- | --- |
| Exact decimal money & tick alignment | ✅ Implemented (1A) | `crates/om-domain/src/money.rs` | `Money`, `Price` backed by `rust_decimal::Decimal`; zero floats |
| 10-state Order FSM & in-flight overlays | ✅ Implemented (1A) | `crates/om-domain/src/order.rs` | Monotonic ranking, `PendingCancel`/`PendingReplace`, `max(old, new)` exposure, `AnomalyRequireHalt` vs `IgnoredStale` |
| 20-char Kite `client_tag` generator | ✅ Implemented (1A) | `crates/om-domain/src/tag.rs` | `OM` + role (`E\|X\|F\|B`) + 17-char custom 85-bit Crockford Base32 (`42b ms + 16b seq + 27b UUIDv4 rand`) |
| Risk configuration & loosening guard | ✅ Implemented (1A; `restricted_hours` pending 1C) | `crates/om-domain/src/config.rs`, `config/defaults.toml` | Validates thresholds and distinguishes immediate tightening vs next-day loosening (`restricted_symbols` & `restricted_products` implemented; `RSK-11` `restricted_hours` to be added in Phase 1C) |
| Reconciliation pure matcher (Tiers 1–3) | ✅ Implemented (1A) | `crates/om-domain/src/reconcile.rs` | Exact Tier-1 match, returns `Tier2MultiMatch` (no leg auto-resolve yet), Tier-3 lower-bound `[anchor - 5s, ∞)` |
| SQLite ledger & atomic Migrations 001–002 | ✅ Implemented (1A/1B) | `crates/om-storage/src/migrations.rs`, `ledger.rs` | WAL + `FULL` sync, atomic fills, optimistic version lock, halt persistence, shortfall query |
| HMAC-SHA256 audit chain & signed external anchor | ✅ Implemented (1A) | `crates/om-storage/src/audit.rs`, `ledger.rs` | Fail-closed integrity latch, transient SQLite/IO separation, forensic quarantine recovery, standalone `POLICY_BLOCK` |
| Native macOS Keychain secret store | ✅ Implemented (1A) | `crates/om-storage/src/keychain.rs` | Native Security.framework FFI + `SecretString` redaction; live Keychain test is `#[ignore]` |
| Unified `BrokerAdapter` trait & error exit codes | ✅ Implemented (1B) | `crates/om-broker/src/adapter.rs` | `FetchBatch<T>` preserves good rows + surfaces unsupported rows (`MTF`/`CO`); redacted HTTP Debug |
| Kite Connect v3 REST adapter & OAuth session | ✅ Implemented (1B) | `crates/om-broker/src/kite_connect.rs`, `session.rs` | Hard Live-only gate, `DataException` → `AmbiguousNetwork`, `market_protection`, `state`-bound OAuth, dedicated pinned `user_id`, request/ack `broker_order_id` validation |
| Hardened HTTPS (`curl`), SNTP & loopback OAuth | ✅ Implemented (1B) | `crates/om-broker/src/net.rs` | `/usr/bin/curl -q --config -` (`globoff`, `compressed`, `retry = 0`), RFC 4330 SNTP offset/RTT/freshness, loopback OAuth listener |
| `kite` CLI fallback adapter & binary contract test | ✅ Implemented (1B) | `crates/om-broker/src/kite_cli.rs` | Account-verified reads & live mutations (`user profile`), `--order-id`, `ACT-12` block + audit, `Stdio::null()`, process-group timeout |
| Daily instrument refresh, guards, diffs & search | ✅ Implemented (1B) | `crates/om-broker/src/instruments.rs` | `10,000` min total + per-exchange floors, per-exchange drop guard, `INDICES` preservation, trading-conflict quarantine |
| Binary/text WebSocket codecs & staleness tracker | ✅ Implemented (1B) | `crates/om-broker/src/kite_ws.rs`, `config/holidays.toml` | 1B/8B/28B/32B/44B/184B tick codecs, `WsPostbackBuffer`, `SubscriptionAllocator`, dual-clock `(UTC + Instant)` staleness, 2026–2027 holiday/provisional calendar |
| 7-point pre-market readiness evaluator | ✅ Implemented (1B) | `crates/om-broker/src/premarket.rs` | Deterministic `Ready` / `ReadyWithWarnings` / `Blocked` / `HaltAutomation` verdicts ([PREMARKET-CHECKS.md](PREMARKET-CHECKS.md)) |
| Synchronous Risk Gate (`RSK-1..11`) & rate limiter | ⏳ Planned (Phase 1C) | `crates/om-risk/` *(to create)* | Pre-trade evaluator, 8/s exit-first queue with dequeue re-check, Halt/Flatten state machine |
| Realistic Paper Trading Engine | ⏳ Planned (Phase 1C) | `crates/om-risk/` *(to create)* | Implements `BrokerAdapter`; slippage, partial fills, charges, simulated rejects |
| Core daemon, IPC server & live WS driver | ⏳ Planned (Phase 1D) | `crates/om-core/` *(to create)* | Async daemon, live Kite WS socket driver, WS-buffer-first reconciliation orchestration |
| `tt` companion CLI binary | ⏳ Planned (Phase 1D) | `crates/tt/` *(to create)* | `session`, `quote`, `order`, `positions`, `risk`, `doctor`, `--json`, exit codes `0..7` |
| Parquet + DuckDB market history store | ⏳ Planned (Phase 1D) | `crates/om-storage/` | Partitioned tick/candle persistence (30-day rolling ticks) |
| Desktop Terminal UI (Tauri v2 + React/TS) | ⏳ Planned (Phase 1E) | `desktop/` *(to create)* | Dockable multi-monitor workspace, watchlists, charts, depth ladder, order tickets, health view |
| Failure drills & 10-day paper soak | ⏳ Planned (Phase 1F) | `tests/` *(to create)* | `ACT-1..12` drills + 10 trading days paper soak |
| Isolated Python strategy runtime & backtester | ⏳ Planned (R3) | `strategies/` *(to create)* | Subprocess-isolated strategies over scoped local tokens |
