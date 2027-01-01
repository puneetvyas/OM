# Phase 1D — Engineering & Traceability Log

- **Branch:** `phase-1d` (branched cleanly off `main` @ `2e5581e`)
- **Date:** 2027-01-01
- **Status:** Implemented (1D-0, 1D-1, 1D-2, 1D-3) — ready for independent architecture & code review before merge/tag
- **Related Decisions:** [`ADR-08`](../DECISIONS.md), [`ADR-09`](../DECISIONS.md), [`ADR-10`](../DECISIONS.md), [`ADR-13`](../DECISIONS.md), [`ADR-20`](../DECISIONS.md), [`ADR-23`](../DECISIONS.md)
- **Feasibility Spike:** [`phase-1d-duckdb-spike.md`](phase-1d-duckdb-spike.md)

---

## 1. Sequenced Delivery Summary

| Stage | Scope | Key Deliverables |
| --- | --- | --- |
| **1D-0** | Contract, carry-forwards, ledger split & spike | `crates/om-market-history` (`MarketHistoryStore` trait, `InMemoryMarketHistoryStore`, shared contract tests), `ADR-23`, carry-forwards `R8-1` (`KiteCliAdapter::session_info()` pinned-user parity), `G-5.3` (`InstrumentMeta` in `FlattenSession`), `G-3` (`om-storage/src/ledger/{mod,orders,fills,state_blobs,tests}.rs`), isolated DuckDB feasibility spike (`76.7s` cold / `1.03s` warm, exact `DECIMAL(18, 4)` + UTC micros + atomic ZSTD Parquet) |
| **1D-1** | Headless core daemon (`crates/om-core`) | `0600` Unix domain socket IPC (`schema_version = 1`, zero secrets), dedicated blocking OS thread per `(account_id, TradingMode)` owning `AccountExecutor` + `Ledger`, WS-buffer-first startup & 60s reconciliation (`ADR-09`, `ADR-10`, `ADR-13`), live `tokio-tungstenite` Kite WS driver + dual-clock `StalenessTracker` (`R7-1`), bounded off-path `OffPathHistorySink` (`ADR-23`) |
| **1D-2** | Companion CLI (`crates/tt`) | `ping`, `doctor`, `session`, `quote`, `instruments search`, `order {buy,sell,confirm-draft,modify,cancel,list,show}`, `positions`, `holdings`, `funds`, `risk {status,halt,resume,flatten}`, `reconcile`, `history`, `completions`; preview-first, Paper-by-default, `--request-id`, `--json` stdout / stderr diagnostics, exact `CLI-5` exit codes (`0, 2, 3, 4, 5, 6, 7`) |
| **1D-3** | Optional Parquet/DuckDB adapter (`crates/om-market-history-duckdb`) | `DuckDbMarketHistoryStore` implementing `MarketHistoryStore` (`DECIMAL(18, 4)` zero-float round-trip via `CAST(... AS VARCHAR)`, lossless UTC microsecond `BIGINT` timestamps, atomic `.tmp` -> rename ZSTD Parquet partitions under `exchange=<EX>/date=<IST_DATE>/ticks.parquet`, `CHECKPOINT` flush); excluded from `[workspace] default-members` and gated in `om-core` behind `--features duckdb-history` |

---

## 2. Architectural Guardrails Verified

| Guardrail | Implementation | Proof Test |
| --- | --- | --- |
| Zero DuckDB/Parquet types in `MarketHistoryStore` | `om-market-history` depends only on `om-domain`, `chrono`, `rust_decimal`, `serde`, `thiserror` | `Cargo.toml` + `om-market-history::contract_tests` |
| Off-path analytical storage (`ADR-23`) | `OffPathHistorySink` bounded `sync_channel` on background OS thread; injected `Unavailable` fault leaves live tick ingestion and order execution unaffected while surfacing `write_errors` in `tt doctor` | `om-core::phase_1d_core::ipc_socket_is_0600_schema_validated_zero_secrets_and_history_fault_isolated` |
| No silent in-memory fallback in production (`ADR-23`) | `MarketHistoryBackendConfig::validate_for_production()` refuses `InMemory` | `om-core::phase_1d_core::adr23_production_backend_refuses_silent_in_memory_fallback` |
| Fast default dev build preserved (~1–2s) | `om-market-history-duckdb` excluded from `[workspace] default-members` | Default `cargo test --offline` never builds `libduckdb-sys` |
| Dedicated blocking per-account execution actor (`AGENTS.md`) | `spawn_account_actor` spawns `std::thread` owning `Ledger`, `AccountExecutor`, `RiskConfigManager`, `FlattenSession` — never called on Tokio workers | `om-core/src/actor.rs` |
| `0600` IPC permissions & zero secrets (`SEC-1`, `CLI-7`) | `IpcServer::bind` enforces `0o600`; responses strip all keys/tokens | `om-core::phase_1d_core::ipc_socket_is_0600_schema_validated_zero_secrets_and_history_fault_isolated` |
| Dual-clock staleness (`R7-1`) | `MarketHub` exclusively calls `StalenessTracker::freshness` / `is_feed_healthy` / `stale_tokens` (never `*_utc_replay`), catching simulated macOS sleep jumps | `om-core::phase_1d_core::ipc_socket_is_0600_schema_validated_zero_secrets_and_history_fault_isolated` |
| WS-Buffer-First reconciliation, Tier-1 `cancel_requested` latch & Empty-DB Cold Boot (`ADR-08`, `ADR-09`, `ADR-10`, `ADR-13`) | `run_reconciliation_cycle` buffers WS postbacks before REST fetch, promotes `Submitting -> Unknown`, matches Tier-1 tag & auto-fires latched cancel, imports external orders, and halts empty-DB cold boots | `om-core::phase_1d_core::startup_reconciliation_handles_empty_db_cold_boot_and_tier1_latched_cancel` |
| Preview-first CLI, `--request-id` idempotency, `RSK-7` draft confirm, exit codes `0/2/3/4/6/7`, immediate Halt, confirmed Resume & Flatten (`CLI-1..8`, `STP-1..6`) | Full `tt` CLI command suite exercised against `om-core` | `tt::phase_1d_cli::tt_cli_end_to_end_preview_idempotency_exit_codes_halt_resume_flatten_doctor` |
| Shared contract parity between `InMemory` and `DuckDbParquet` | Exact same `run_market_history_contract_suite` runs against both backends, plus reopen durability & ZSTD Parquet `read_parquet` verification | `om-market-history-duckdb::contract::*` |

---

## 3. Round 1 Code Review Findings & Fixes

All four P0 blockers, all P1 findings, all P2 hardening items, and the architectural `AccountRuntime` refactor from Round 1 review have been resolved and locked behind permanent regression tests (`crates/om-core/tests/phase_1d_review_r1.rs`, `crates/tt/tests/phase_1d_cli.rs`):

| ID | Severity | Finding | Fix & Location | Permanent Proof Test |
| --- | --- | --- | --- | --- |
| **R1-P0-1** | 🔴 P0 | Flatten left positions open when a leg waited on cancel barriers, expired in queue, or resumed after restart (`submit_ready_legs` called only once) | `AccountRuntime::drive_active_flattens()` runs on every `tick()` (after every command + 50ms timer), storing `FlattenPricing` per session; also set `confirm_duplicate: true` on `FlattenPricing::Market` so `RSK-7` never stalls a Flatten close behind a just-cancelled stop (`actor/runtime.rs`, `om-risk/src/controls/flatten.rs`) | `p0_1_flatten_continues_after_cancel_barrier_clears_via_actor_tick` |
| **R1-P0-2** | 🔴 P0 | Failed `fetch_positions` silently kept stale positions, allowing an exit order while halted to open a short | `refresh_broker_snapshots()` returns `SnapshotRefresh`, clears cached positions/holdings on error, and order place/confirm-draft/modify fail closed when snapshots fail (`actor/runtime.rs`, `actor/commands.rs`) | `p0_2_failed_position_fetch_while_halted_refuses_order_fail_closed` |
| **R1-P0-3** | 🔴 P0 | Two daemons could run on one ledger and `IpcServer::bind` deleted arbitrary files at `OM_SOCKET` | Added exclusive POSIX `flock(LOCK_EX \| LOCK_NB)` via `ExclusiveFileLock::acquire_om_home` before opening SQLite, plus socket-type guard, live-owner probe, and sibling lock in `IpcServer::bind` (`lock.rs`, `server.rs`, `main.rs`) | `p0_3_home_lock_and_socket_bind_prevent_dual_daemons_and_protect_ordinary_files` |
| **R1-P0-4** | 🔴 P0 | `reconciler.rs` inflated `Complete` fill quantity via `.max(order.quantity)` | `apply_broker_snapshot_to_order` always uses exact `snap.filled_quantity` (closing reduced-quantity completions via `ClosedPartialCancelled`, and flagging `Complete` with `0` filled as `AnomalyRequireHalt`) (`reconciler.rs`) | `p0_4_broker_reduced_complete_order_never_inflates_filled_quantity` |
| **R1-P1-1** | 🟠 P1 | `main.rs` never loaded instruments/WS, hardcoded fallback audit key, and defaulted to in-memory history | `main.rs` loads cached SQLite / CSV instruments into `MarketHub` + `PaperBrokerAdapter`, optionally seeds Paper quotes (`OM_PAPER_SEED_QUOTES`), spawns `KiteWsDriver` when Kite credentials exist in Keychain, sources audit HMAC key from macOS Keychain (`ADR-14`, no hardcoded default), and defaults `OM_DEV_IN_MEMORY_HISTORY` to `false` (`ADR-23`) | Verified by code + `om-core --features duckdb-history` build |
| **R1-P1-2** | 🟠 P1 | Background work starved under continuous polling; Paper fills waited up to 60s for reconcile | Refactored `actor.rs` into modular `actor/{mod,runtime,commands,snapshot}.rs` with `AccountRuntime::tick()` executing after EVERY command and on a 50ms timer; `drain_paper_events()` immediately persists `PaperExecutionEvent` fills/cancels/expiries into SQLite | `p1_paper_fills_reach_ledger_immediately_under_continuous_polling_and_daily_loss_halts` |
| **R1-P1-3** | 🟠 P1 | Failed reconcile left `WsPostbackBuffer` stuck open stranding fills; reconnect didn't trigger reconcile; reconciliation stopped when flat | Added RAII `PostbackBufferGuard` calling `MarketHub::abort_postback_buffering_requeue()` on error; surfaced `last_reconcile_error` in `Doctor`/`RiskStatus`; added `hub.reconnect_epoch()` triggering immediate reconcile on reconnect; periodic reconcile runs continuously even when flat (`market_hub.rs`, `reconciler.rs`, `actor/runtime.rs`) | `p1_halt_is_immediate_despite_slow_broker_reads_and_failed_reconcile_never_strands_postbacks` |
| **R1-P1-4** | 🟠 P1 | Halt waited on 3 broker reads (4.5s) and shared the regular command queue | Added dedicated high-priority `halt_tx` channel in `AccountActorHandle` checked first on every loop iteration, and removed pre-halt broker reads so `RiskHalt` persists and fires cancels immediately (`actor/mod.rs`, `actor/commands.rs`) | `p1_halt_is_immediate_despite_slow_broker_reads_and_failed_reconcile_never_strands_postbacks` |
| **R1-P1-5** | 🟠 P1 | Daily loss didn't halt autonomously (`RSK-4`); position mismatch wasn't checked (`STP-4`) | Added `AccountRuntime::check_daily_loss_auto_halt()` in `tick()` (using live MTM) and `detect_position_mismatches()` (`Ledger::net_filled_quantities` vs broker intraday net) triggering `HaltReason::PositionMismatch` (`actor/runtime.rs`, `reconciler.rs`, `om-storage/src/ledger/fills.rs`) | `p1_paper_fills_reach_ledger_immediately_under_continuous_polling_and_daily_loss_halts`, `p1_halt_is_immediate_despite_slow_broker_reads_and_failed_reconcile_never_strands_postbacks` |
| **R1-P1-6** | 🟠 P1 | Ledger read errors defaulted to 0 orders; option buy margin & modify margin missing; MCX/CDS multiplier guessed from `lot_size` | `build_snapshot_cache()` fails closed (`Result<_, StorageError>`); `estimate_order_margin()` enforces 100% option buyer premium and supplies both `estimated_new_margin` & `existing_reserved_margin` on modifies; replaced `lot_size` guess with explicit `default_contract_multiplier()` + overrides (`actor/snapshot.rs`, `actor/runtime.rs`, `market_hub.rs`) | `p2_same_second_ticks_candles_0600_ledger_bounded_line_ws_backoff_and_mcx_multiplier` |
| **R1-P1-7** | 🟠 P1 | CLI order timeout returned exit `6` without `request_id`; `confirm-draft` sent without `--confirm` | `tt` auto-generates and prints `request_id=tt-...` on confirmed orders, maps post-send IPC timeouts (`IpcTransportError::AmbiguousAfterSend`) to exit `7` (`UNKNOWN_ORDER`), and requires `--confirm` on `order confirm-draft` (`ipc.rs`, `tt/src/lib.rs`, `actor/commands.rs`) | `tt::phase_1d_cli::tt_cli_end_to_end_preview_idempotency_exit_codes_halt_resume_flatten_doctor` |
| **R1-P2-1..8** | 🟡 P2 | Same-second tick dedup loss, WS read timeout/short-drop backoff, `SIGTERM`, `0600` ledger/anchor, bounded 1 MiB IPC line read, blocking history queries, retention & 1m candles, O(1) steady-state audit check | Per-token monotonic `sequence` + live 1m OHLCV candle aggregator in `MarketHub`; 30s WS read timeout & `next_ws_backoff` (`WS_STABLE_SESSION_SECS = 10`); `SIGINT + SIGTERM` graceful shutdown & periodic 30d retention task in `main.rs`; `0600` permissions on `ledger.db`/`-wal`/`-shm`/`audit.anchor`; `read_bounded_line` with `AsyncReadExt::take` & `spawn_blocking` history queries in `server.rs`; O(1) `Ledger::verify_audit_head_fast()` for periodic reconciles | `p2_same_second_ticks_candles_0600_ledger_bounded_line_ws_backoff_and_mcx_multiplier` |

---

## 4. Open Items & Review Readiness

- Real-socket IPC test (`real_unix_domain_socket_round_trip_0600`) is marked `#[ignore]` inside restricted sandboxes (alongside the loopback OAuth/SNTP test and live macOS Keychain test) and should be run explicitly outside the sandbox during final verification.
- Live Zerodha WebSocket / OAuth / Keychain certification remains gated on `L-1`–`L-5` in [`DECISIONS.md`](../DECISIONS.md).
