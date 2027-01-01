# Phase 1D — Engineering & Traceability Log

- **Branch:** `phase-1d` (branched cleanly off `main` @ `2e5581e`)
- **Date:** 2027-01-01
- **Status:** Implemented (1D-0, 1D-1, 1D-2, 1D-3). Rounds 1–3 fixes applied. Merged into `main` by pull request 1; not signed off or tagged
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

Section 3 describes the code as it stood after Round 1. Round 2 replaced several of these mechanisms; file names such as `market_hub.rs`, `reconciler.rs` and `actor/commands.rs` no longer exist. Use the [code map](../CODE-MAP.md) for the current layout.

---

## 4. Round 2: Senior Review With Fixes

Reviewed commit: `8b0e1ff`. Here the reviewer also changed the code. Items marked **reproduced** were shown on that commit with a probe before anything was changed. The others were found by reading the code.

Unless another file is named, tests are in `crates/om-core/tests/phase_1d_review_r2.rs`.

### 4.1 Behaviour that was wrong

| ID | What was wrong | Why it matters | Fix | Test |
| --- | --- | --- | --- | --- |
| **R2-1** (reproduced) | The position check summed every fill in the ledger and compared the total with the broker's intraday quantity. | A position held overnight, or shares sold from holdings, halted the account although nothing was wrong. A Halt that cries wolf gets ignored. | Only fills in the period covered by the broker's figures are counted. On a difference the broker is read once more, and only the same difference seen twice halts. Resuming accepts that exact difference and no other. | `r2_1_*` (4) |
| **R2-2** (reproduced) | A Flatten close that was refused was tried again every 50 ms, each time as a new order: 40 orders and 237 broker reads in 3 s. A confirmed limit price was forgotten on restart. | The flood uses up rate capacity and fills the audit log during an emergency. After a restart, a limit close could go out as a market order. | One path moves every Flatten on, with waits of 1 s up to 30 s. The same refusal is recorded once. Pricing is saved with the session. | `r2_2_*`; `phase_1d_r2_2_*` in `om-risk/tests/execution_invariants.rs` |
| **R2-3** (reproduced) | A failed position read erased the known positions. The next Halt then saw no position to protect and cancelled the protective stop. | A network fault followed by a Halt left the position without its stop. | The last known positions are kept for Halt and the loss limit. New orders still need a read that has just succeeded. | `r2_3_halt_keeps_a_protective_stop_after_a_failed_position_read` |
| **R2-4** (reproduced) | After a reconnect, a failing reconciliation was retried on every tick: 58 attempts in 3 s. | It would exceed the broker's rate limit at the worst time. | Retries wait 1 s and then double. A new connection still triggers one at once. | `r2_4_a_failed_reconciliation_after_a_reconnect_backs_off` |
| **R2-5** (reproduced) | A Halt requested while an order was being prepared waited for all broker reads (4.06 s in the probe), and that order was then sent. Orders could also wait in the queue without limit. | Halt must win over work already in progress. An order should not go out long after it was asked for. | Halts have their own lane. Long work checks for a waiting Halt between broker reads and gives way, so the longest wait is the one read in progress. An order not started within 5 s is refused. | `r2_5_*` (2) |
| **R2-6** (reproduced) | Repeating a request ID with other terms, or for an order that was only a draft, returned success. Confirming a draft also accepted warnings that had appeared since. | The caller believes an order was placed when it was not, or accepts a risk nobody saw. | A repeat reports what became of the first order. Different terms are refused with `REQUEST_ID_REUSED`. New warnings stop the confirmation and are listed in its preview. | `r2_6_*` (2) |
| **R2-7** | The live feed connected but never subscribed to any instrument, and the first connection was not reported. | There would have been no live prices at all. | Instruments of orders, positions and quotes are subscribed while the feed runs. Every connection is counted and triggers a reconciliation. | `r2_7_*` (2), against a local WebSocket server |
| **R2-8** | Unknown contract sizes counted as 1, unknown instruments got token 0, and margin was a guess of 20–25 %. | P&L and risk would be wrong without any sign of it. | Orders in such instruments are refused. The adapter estimates margin; without an estimate the Risk Gate refuses new risk. | `r2_8_*`; `phase_1d_r2_8_*` in `om-risk` |
| **R2-9** | Candle volume added up last-trade sizes, partial bars were marked complete, the last bar was never stored, and seeded prices were saved as real history. | Backtests in R3 would be built on false data. | Volume comes from the exchange's running total. Bars with a gap are marked incomplete. Bars close on time without a next tick. Simulated prices never reach history. | `r2_9_*` (2) |
| **R2-10** | `tt` returned exit 6 when the answer to a Halt, cancel or Flatten was lost. Logout reported success and did nothing. | A script reads 6 as "nothing happened" and may act twice. | Exit 7 for any command that may have changed an order once the request was delivered. Logout fails and says why. | `r2_10_*` (2); `a_lost_answer_is_exit_7_for_anything_that_may_have_changed_an_order` in `tt` |
| **R2-11** | The daemon did not save the Paper book, so a restart emptied it while the ledger kept its fills. | Paper positions vanished and the position check would disagree from then on. | The book is saved after every change, as the engine already supported. Also checked by restarting the real daemon with an open position. | `the_paper_book_survives_a_restart` in `daemon/paper.rs` |
| **R2-12** | A new audit key was created whenever the Keychain had none, even with an existing ledger. | Every older entry would then look forged, hiding the real cause. | A key is created only together with a new ledger. Otherwise startup stops and says what to restore. | `a_key_is_created_only_for_a_new_ledger` in `daemon/secrets.rs` |

Smaller corrections: the daily-loss Halt records the real loss and limit instead of zeros, and uses the same P&L as the Risk Gate; the exchange day is the IST day when instruments are loaded; a position list with unreadable rows no longer counts as complete; Flatten no longer buys back delivery stock sold from holdings; a limit-price Flatten needs the operator's note instead of inventing one.

### 4.2 Design choices that were changed

| Poor choice | Why it hurts later changes | Now |
| --- | --- | --- |
| The account actor held a concrete `PaperBrokerAdapter` beside the `BrokerAdapter` trait. | Each new broker would add another special case to the actor (open/closed, dependency inversion). | The trait gained `drain_execution_updates`, `estimate_margin` and `degraded_reason`, with defaults. The actor knows only the trait. |
| Two copies of the Flatten steps, and two ways to write broker news to the ledger. | The copies had already drifted apart; one ignored dispatch results. | One `advance_flattens` and one `Merge`, used live and in reconciliation. |
| `commands.rs` had 1,480 lines, and the reconciliation cycle was one function of 550 lines with 11 arguments. | Nobody can change one step and be sure of the others (single responsibility). | `actor/commands/{account,orders,risk}`, and `reconciler/{cycle,merge,positions,report}` with one method per step. |
| `market_hub.rs` held instruments, prices, candles and the feed. | Unrelated reasons to change shared one file and its locks. | `market_data/{instruments,contracts,hub,candles,kite_feed}`. |
| `main.rs` read the environment, secrets and files and ran the jobs. | None of it could be tested. | `main.rs` only starts and stops parts; `daemon/` has one module for each concern. |
| Callers could take a mutable database connection from the ledger. | Any code could bypass the audit chain. | Removed. |
| Commands returned success or failure in several shapes. | Each new command had to rediscover the rules for exit codes. | One `CommandResult` and `CommandError`. |
| The actor woke every 5 ms to look for work. | Constant wake-ups, and shutdown could hang. | A mailbox that sleeps until a message or a deadline. |

### 4.3 A mistake made during this round

The first version of the new scheduler shared one timer between position reads and Flatten steps. A client polling positions kept resetting it, and Flatten never moved on. The Round 1 test `p0_1_flatten_continues_after_cancel_barrier_clears_via_actor_tick` caught it. The two now keep separate time.

### 4.4 Changes to existing tests

- `p2_same_second_ticks_…` expected a complete candle from a feed that started ten seconds into the minute. It now expects an incomplete one (R2-9).
- Round 1 tests use the renamed `notify_ws_connected`, an optional contract multiplier, and no longer pass the Paper adapter separately. What they check is unchanged.

### 4.5 Renamed fields and new error codes

| Where | Change |
| --- | --- |
| `doctor`, `risk status` | `paper_durability_error` is now `broker_degraded_reason`; `recent_warnings` and `flatten_error` are new |
| `reconcile` | `position_mismatches` are objects with the instrument and both quantities, not text |
| Error codes | `REQUEST_ID_REUSED`, `UNKNOWN_INSTRUMENT`, `LOGOUT_NOT_AVAILABLE` (exit 2); `CONTRACT_SIZE_UNKNOWN`, `HALT_REQUESTED` (exit 3); `COMMAND_EXPIRED` (exit 6, nothing was sent) |

---

## 5. Open Items

None of these blocks Paper trading. Items 1–5 must be closed before live trading.

1. **Live latency is not measured.** Each order first reads positions, holdings and margins one after another. Over HTTPS this may exceed the 50 ms limit (`NFR-2`).
2. **Live margin.** The Kite adapter has no margin estimate yet, so live orders that need one are refused.
3. **Live login and logout** are not part of the daemon.
4. **End of day.** A day order that expires while OM is off stays open in the ledger, with a warning. An end-of-day settlement step is needed.
5. **Kite details to confirm:** how delivery sales appear in positions, and overnight P&L, which OM measures from the average price rather than the previous close.
6. **One feed connection,** so at most 3,000 instruments. `tt doctor` shows how many were left out.
7. **One account per daemon.** Order updates from the feed are not yet routed between accounts.
8. **Accepted position differences** are kept in memory. After a restart the account halts again and needs another resume.
9. **The debug latency test can fail under heavy disk load.** One run measured 163.8 ms against its 160 ms limit, right after a large C++ build; it passed when repeated. The release limit of 50 ms was met each time (15.8–20.1 ms).
10. Live Zerodha certification remains gated on `L-1`–`L-5` in [`DECISIONS.md`](../DECISIONS.md).

## Round 3

Reviewed the Phase 1D working tree over `8b0e1ff`, including the pending Round 2 refactor. Each of the five tests below reproduced a defect before the fix. All five now pass.

| Finding | Failure and consequence | Decision and evidence |
| --- | --- | --- |
| R3-1 · High | After a modify, the request-ID comparison accepted any quantity and price for the same side and instrument. A script could believe a different request succeeded. | [Replay](../../crates/om-core/src/actor/commands/replay.rs) compares the first saved risk request, including role, planned stop and effective protection. It returns the current outcome only when intent matches. The order ledger owns retrieval and the risk crate decodes its own snapshots. Test `replay_compares_original_placement_even_after_modify`. |
| R3-2 · High | One postback with a matching tag changed an unknown order to acknowledged. Another order might carry the same tag, so the wrong ID could receive a latched cancel. | [Merge](../../crates/om-core/src/reconciler/merge.rs) accepts streaming updates by scoped broker ID. Only the full order-book matcher may resolve an unknown by tag. This can delay attribution until the next reconciliation. Test `lone_postback_cannot_prove_a_unique_tag_match`. |
| R3-3 · High | A two-minute-old unknown order failed to escalate after 2,000 newer drafts. A display limit had become a limit on safety checks. | [Storage](../../crates/om-storage/src/ledger/orders.rs) selects recent and active row IDs together, deduplicating them before decoding. The actor no longer relies on a paginated list for completeness. Test `older_unknown_is_checked_even_after_two_thousand_newer_orders`. |
| R3-4 · Medium | A failed append followed by a successful backend flush reported success at shutdown. The old writer also bounded the batch by ticks alone. | [Writer](../../crates/om-core/src/history_sink/writer.rs) uses a single loop, bounds the combined batch and carries the first error through the next flush. Counters retain past failures. It does not retry dropped data. Test `history_flush_reports_prior_append_failure_once_and_writer_recovers`. |
| R3-5 · Medium | A closed watch channel repeatedly woke an idle feed without ending it. The IPC loop had the same pattern. | The shared [shutdown wait](../../crates/om-core/src/lib.rs) treats owner loss as shutdown. The WebSocket close handshake has a one-second limit. Test `losing_shutdown_owner_stops_an_idle_session` uses a duplex stream without a listener. |

### Verification and limits

The [identity regressions](../../crates/om-core/tests/account_behaviour/identity.rs) run in the existing account test target. The history regression runs independently of the socket test. Formatting, strict Clippy, strict Rustdoc, the installed Kite CLI contract, the optional DuckDB feature build and both DuckDB adapter tests passed.

The default suite ran with `OM_REQUIRE_KITE_CLI=1 cargo test --locked --offline --no-fail-fast`. **182 passed, 3 failed, 3 ignored.** The following checks failed at bind with OS error 1 in this environment. Keep them enabled and rerun on a host that permits listeners before sign-off.

- `ipc_socket_is_0600_schema_validated_zero_secrets_and_history_fault_isolated` — Unix socket
- `p0_3_home_lock_and_socket_bind_prevent_dual_daemons_and_protect_ordinary_files` — Unix socket
- `r2_7_the_feed_subscribes_to_what_is_traded_and_reports_every_connection` — loopback TCP

All four release performance tests passed. Across 200 local orders, p99 was 40.02 ms from confirmation to adapter entry, 0.28 ms for risk revalidation and 57.95 ms end to end. A 50-order Halt took 25.92 ms. Draining 50 refused orders took 392.1 ms. These are `om-risk` measurements. They exclude client IPC, service broker reads and live HTTPS. No live orders or live broker tests were run.
