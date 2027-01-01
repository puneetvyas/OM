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

## 3. Open Items & Review Readiness

- Real-socket IPC test (`real_unix_domain_socket_round_trip_0600`) is marked `#[ignore]` inside restricted sandboxes (alongside the loopback OAuth/SNTP test and live macOS Keychain test) and should be run explicitly outside the sandbox during final verification.
- Live Zerodha WebSocket / OAuth / Keychain certification remains gated on `L-1`–`L-5` in [`DECISIONS.md`](../DECISIONS.md).
