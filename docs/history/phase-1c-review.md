# Phase 1C — Implementation, Code Review & Regulatory Traceability Log

- **Phase:** Phase 1C — Risk Gate, Mandatory Account-Owned Execution Pipeline, Rate Limiter, Batched Halt & Durable Per-Leg Flatten Controls, and Modular Offline Paper Engine (`crates/om-risk`, `om-domain`, `om-storage` Migration 003 + batching, `om-broker` `NFR-7`, `config/charges.toml`)
- **Status:** Phase 1C complete & signed off for Phase 1D (`v0.4` / `phase1C`). Review G approved the Round 5 code. Review C asked for one more fix, made in Round 6; C had not re-run its own probes on that fix when this was tagged. Live trading still needs a real Zerodha test
- **Reviewers:** Review G was made by a Google model and Review C by a ChatGPT model. Their exact versions were not recorded
- **Last Updated:** 2027-01-01
- **Verification Baseline:** `133 passed, 0 failed, 2 ignored` (`OM_REQUIRE_KITE_CLI=1 cargo test --workspace --locked --offline`), `cargo fmt --all -- --check` clean, `cargo clippy --workspace --all-targets --locked --offline -- -D warnings` clean, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked --offline` clean.
- **Release NFR Measurements (this Mac, file-backed SQLite WAL + `synchronous=FULL` + signed anchor, 4 runs of the Round 4 code, each 20 warm-up + 200 measured orders; ranges are across runs):**

  | Stage | Median | p99 |
  | --- | --- | --- |
  | Admission write | 5.8–7.9 ms | 9.1–10.0 ms |
  | Second Risk Gate pass | 0.12 ms | 0.16–0.18 ms |
  | `Submitting` write | 5.9–7.1 ms | 7.9–8.9 ms |
  | **Confirmation to broker entry (wall time)** | **12.0–15.1 ms** | **17.0–18.0 ms** |
  | End to end with the paper broker | 18.0–23.0 ms | 23.2–25.9 ms |
  | Halt, 50 orders (one sample per run) | 11.4–21.0 ms | not measured |
  | Paper order with save, empty history | 5.8–7.1 ms | 8.0–11.0 ms |
  | Paper order with save, 2,000 earlier fills | 12.2–13.8 ms | 14.1–29.6 ms |
  | 3,000 ticks, 1,000 positions, 5,000 old orders | 0.33–0.35 ms total | not measured |

  Wall time is read inside the broker adapter, so nothing before the call is left out. IPC, live HTTPS and deliberate rate-limit waits are not included. Earlier rounds added stage times together and had no limit on the whole path; the benchmark now fails above 50 ms p99.

---

## 1. Round 1 & Round 2 Review History (Including Reopened Items)

- **Round 1 -> Round 2 (`SR-1` reopened):** Initial `FlattenSession::check_barrier()` regressed `CloseOrdersSubmitted` back to `WaitingForExitCancels` / `BarrierCleared`, permitting a second close (`P0-3` / R1 #4).
- **Round 2 -> Round 3 (reopened / refined items):** Independent Round 2 dual-reviewer verification confirmed most Round 1 fixes held, while exposing critical execution, Flatten, and Paper Engine defects that reopened parts of Round 2 items **#7** (uncorrelated queue dispatch & unbudgeted cancels), **#9** (queued closes marked `Completed` prematurely and post-broker DB errors dropping accepted closes), **#10** (`replacing_order_ids` allowed double-sell without cancelling the stop), **#17** (Paper state only saved on manual `save_to_ledger`), and **`P1-4`** (shared depth reset between resting fills and immediate orders). All reopened items and every new Round 2 finding are resolved in Section 2 below.

---

## 2. Round 3 — Independent Dual-Reviewer Audit & Remediation Log

Every finding from both independent Round 2 reviews (Reviewer A #1–#14 + 5 Paper Engine bugs + Architecture/Latency/Docs; Reviewer B `P0-A..F`, `P1-A..C`, Architecture Rules 1–5, NFR-2/3, Docs) has been resolved and covered by automated regression tests:

### Critical / P0 Execution, Halt & Flatten Blockers

| Ref | Finding | Resolution Implemented | Proof Test |
| --- | --- | --- | --- |
| **P0-A / #14** | `RiskAction::ModifyOrder` routed through `place_order`, creating a duplicate new order instead of modifying in place. | Replaced raw request submission with typed [`ExecutionCommand`](../../crates/om-risk/src/execution/mod.rs) (`Place`, `ConfirmWarningDraft`, `Replace`, `Cancel`). `Place` explicitly rejects `RiskAction::ModifyOrder`; `Replace` validates via `RiskGate` and calls `adapter.modify_order(...)` in place (updating `order_type`, `validity`, `quantity`, `price`, `trigger_price`, `mod_count`). | `r3_p0a_14_typed_commands_reject_modify_on_place_and_replace_modifies_in_place` |
| **P0-B / #3** | `OrderExecutor::submit_order` returned the outcome of whichever order sat at the front of the queue, crediting AAA's HTTP 429 to BBB and causing double closes. | Strictly separated [`AccountExecutor::submit`](../../crates/om-risk/src/execution/mod.rs) -> `SubmissionReceipt` (for THIS command only) from [`AccountExecutor::dispatch_ready`](../../crates/om-risk/src/execution/mod.rs) -> `Vec<ExecutionEvent>` where every event carries its exact `internal_id`. `FlattenSession::apply_execution_events` correlates strictly by `internal_id`. | `r3_p0b_3_submit_and_dispatch_strictly_correlated_by_internal_id` |
| **P0-C** | Empty or partial order/position snapshots could clear Flatten barriers or mark symbols flat without affirmative evidence. | `FlattenSession::refresh_barriers` requires **affirmative terminal evidence** for every tracked order ID in `WaitingForCancels` (missing IDs stay waiting). `FlattenSession::reconcile_positions` marks a leg `PositionVerifiedFlat` ONLY on explicit `net_qty == 0` (or `snapshot_is_complete == true` for an already-`Submitted` leg) and NEVER clears `WaitingForCancels`. | `r3_p0c_p0d_1_2_4_6_11_durable_per_leg_flatten_all_edge_cases` |
| **P0-D / #2** | `CloseQueued` counted as finished so `FlattenSession` became `Completed` while closes sat queued; 5s queue TTL then dropped the close and left positions open. | Refactored per-leg lifecycle to `WaitingForCancels -> Ready -> IntentPersisted -> Queued -> Submitted -> PositionVerifiedFlat` (`FlattenStatus` stays `Active` across `IntentPersisted`, `Queued`, and `Submitted`, recoverable via `FlattenSession::load_active`). TTL / 429 / rejection events return ONLY that leg cleanly to `Ready`; `FlattenStatus::Completed` seals ONLY once **every** leg is affirmatively `PositionVerifiedFlat`. | `r3_p0c_p0d_1_2_4_6_11_durable_per_leg_flatten_all_edge_cases` |
| **#1** | SQLite error after broker accepted a Flatten close dropped the accepted order, leaving the symbol retryable and causing a double close (long 10 -> short 10). | `FlattenSession::submit_ready_legs` persists `IntentPersisted` durably BEFORE calling `executor.submit`. In `dispatch_ready`, once `adapter.place_order` succeeds, any post-broker SQLite error is captured in `ExecutionEvent::Acknowledged { ledger_error: Some(...), .. }` without dropping the accepted order, and `apply_execution_events` still advances the leg to `Submitted { post_broker_ledger_error: Some(...) }` (surfacing any session persist error via `FlattenApplyResult`). | `r3_p0c_p0d_1_2_4_6_11_durable_per_leg_flatten_all_edge_cases` |
| **#4** | One symbol held in two products (`MIS` + `CNC`) tracked under one key caused one product's success to hide the other product's 429. | Keyed `FlattenSession::legs` by `leg_key(exchange, symbol, product)` (`"EXCHANGE:SYMBOL:PRODUCT"`), tracking `MIS` and `CNC` barriers, intents, events, and flat verification independently. | `r3_4_two_products_on_same_symbol_mis_429_leaves_session_active_while_cnc_submits` |
| **P0-E / #5** | Caller-supplied `replacing_order_ids` allowed bypassing resting-stop coverage checks without cancelling the stop, enabling a double sell. | Removed `replacing_order_ids` completely from `RiskEvaluationRequest` and `compute_strictly_risk_reducing`. Callers must cancel and confirm resting stops terminal before placing overlapping full exits (safe atomic cancel-then-exit orchestration). | `rsk1_to_rsk11_including_stale_margins_mcx_multiplier_untrapped_exits_and_p0e_double_sell_block` |
| **#6** | Flatten only sent Market orders, so `RSK-10` blocked closing positions whenever the price feed was stale. | Added [`FlattenPricing`](../../crates/om-risk/src/controls/flatten.rs) supporting both `Market { market_protection }` and operator-confirmed `BoundedLimit { prices, operator_note }`, which sets `confirm_stale_manual_limit = true` with audit note so stale feeds can still be flattened safely through `RiskGate`. | `r3_p0c_p0d_1_2_4_6_11_durable_per_leg_flatten_all_edge_cases` |
| **P0-F / #7** | Queued orders bypassed live SQLite Halt checks when caller snapshots claimed `is_halted = false`; manual Limit orders approved on fresh ticks were not dropped if ticks turned stale before dequeue; dequeue did not re-check margin snapshot freshness. | `AccountExecutor::dispatch_ready` reads authoritative `ledger.is_integrity_failed() \|\| ledger.is_account_halted(...)` directly from SQLite, queries [`ExecutionStateProvider`](../../crates/om-risk/src/execution/mod.rs), enforces timestamped `MarginFresh` (`DequeueDropReason::MarginSnapshotStale`) alongside `RSK-5`, and drops unconfirmed manual Limit orders whose tick turned stale (`DequeueDropReason::StalePrice`). | `r3_p0f_7_8_9_dequeue_revalidates_ledger_halt_stale_manual_limit_persists_queued_and_isolates_accounts`, `rate_limiter/tests.rs` |

### High / P1 & Pre-1D Wiring Fixes

| Ref | Finding | Resolution Implemented | Proof Test |
| --- | --- | --- | --- |
| **#8** | Queued orders left 0 `orders` / `risk_decisions` rows if purged on Halt. | `AccountExecutor::submit` persists `Draft -> RiskCheck` + `PASS` `RiskDecisionRecord` in SQLite BEFORE enqueueing; Halt purge transitions persisted rows `RiskCheck -> Blocked` in one batch (`save_order_transitions_batch`). | `r3_p0f_7_8_9_dequeue_revalidates_ledger_halt_stale_manual_limit_persists_queued_and_isolates_accounts` |
| **#9** | Shared `RateLimitQueue` lost `ACC1`'s order when dispatching for `ACC2`. | `AccountExecutor` owns BOTH its validated `AccountExecutionContext` (with crate-private `adapter()`) AND a dedicated per-account `RateLimitQueue` — zero cross-account queue sharing is possible. | `r3_p0f_7_8_9_dequeue_revalidates_ledger_halt_stale_manual_limit_persists_queued_and_isolates_accounts` |
| **P1-A / #10** | Confirming a `WarnRequiresConfirm` draft with `request_id` hit a SQLite `UNIQUE (account_id, request_id)` conflict. | Added `Ledger::find_by_internal_id` and `ExecutionCommand::ConfirmWarningDraft`, resuming the existing `Draft` row in place while preserving `internal_id`, `client_tag`, `request_id`, and optimistic `version`. | `r3_p1a_p1b_10_confirm_warning_draft_no_unique_conflict_and_chronological_order_events` |
| **P1-B** | `persist_order_admission` inserted the final event before intermediate trail events, inverting `order_events` order. | Rewrote `Ledger::persist_order_admission` to upsert `orders` and iterate `event_trail` strictly in chronological order (`None -> Draft`, `Draft -> RiskCheck`, `RiskCheck -> Submitting`, `Submitting -> Acknowledged`). | `r3_p1a_p1b_10_confirm_warning_draft_no_unique_conflict_and_chronological_order_events` |
| **#11** | Flatten cancelled all entries twice (Halt cancelled them, then Flatten cancelled them again). | `FlattenSession::initiate` runs `HaltController::trigger_halt` ONCE and then cancels ONLY `halt_report.preserved_protective_stop_ids` on target symbols (zero double-cancels). | `r3_p0c_p0d_1_2_4_6_11_durable_per_leg_flatten_all_edge_cases` |
| **#12** | Broker cancels did not consume rate-limit budget. | `AccountExecutor::cancel_order_emergency` calls `self.rate_queue.record_external_dispatch(now_mono)` on every cancel (and `submit_replace` does the same for modifications). | `r3_p0a_14_typed_commands_reject_modify_on_place_and_replace_modifies_in_place` |
| **#13** | Tightening `defaults.toml` after limits were saved to SQLite was silently ignored on reload. | Persisted `baseline_default` alongside active `RiskConfig` in `risk_config_state` and added `OmConfig::apply_tightened_defaults` so any field tightened in `defaults.toml` applies immediately on `RiskConfigManager::load_from_ledger` without clobbering approved next-day loosenings. | `mixed_risk_limit_updates_apply_tightening_persist_and_merge_tighter_defaults_on_reload` |
| **Arch Cleanup** | `AccountExecutionContext::adapter()` was `pub`, `RiskGate::evaluate_and_record` remained as a second path, and `paper.rs` was a 1,700-line monolith. | Made `adapter()` `pub(crate)`, removed `RiskGate::evaluate_and_record`, split `paper/` into `charges.rs`, `matching.rs`, and `mod.rs` (keeping the 4-crate workspace clean for Phase 1D; extractable to `om-paper` in R3 if needed). | Workspace clippy & all tests |

### Paper Engine Hardening & Performance Benchmarks

| Ref | Finding | Resolution Implemented | Proof Test |
| --- | --- | --- | --- |
| **P1-C** | Resting fills and immediate orders placed before the next tick did not share one depleted book, allowing double fills of displayed depth. | Replaced tick snapshots with one authoritative mutable `QuoteBook` per symbol mutated in place by `on_market_tick`, `place_order`, and `modify_order`. | `r3_paper_engine_fixes_...` |
| **Paper #1** | ₹1.00 option Market order with `Auto` protection never filled because `1.00 * 1% < tick_size` (`0.05`) rounded cap to LTP while adverse slippage added 1 tick. | `compute_market_protection_cap` floors `MarketProtection::Auto` band at `max(ltp * auto_pct / 100, tick_size * 2)`. | `r3_paper_engine_fixes_...` |
| **Paper #2 & #3** | Saturday Market orders filled immediately; Friday-evening `Day` orders expired on Saturday instead of Monday 15:30 IST. | `try_match_order_against_book` refuses fills when `MarketHoursStatus::Closed`; `session_close_utc` advances past weekends/holidays in `MarketCalendar` so Friday-evening `Day` orders expire Monday 15:30 IST. | `r3_paper_engine_fixes_...` |
| **Paper #4** | Split CNC sale across today's position + demat holdings deducted `charges.total` twice. | Accumulated `cash_delta` across holdings and position first, then deducted `charges.total` **exact once** per fill. | `r3_paper_engine_fixes_...` |
| **Paper #5** | Option buys reserved 25% MIS margin instead of 100% option premium. | `required_margin_for_qty` reserves full 100% premium whenever `is_option && side == Side::Buy`. | `r3_paper_engine_fixes_...` |
| **Paper #17 Auto-Save** | Restart lost Paper state unless caller manually invoked `save_to_ledger`. | Added `PaperBrokerAdapter::with_auto_save_path(path)` performing atomic `temp + sync_all + rename` persistence on every mutation (alongside SQLite `save_to_ledger`). | `r3_paper_engine_fixes_...` |
| **NFR-2 / NFR-3** | 50-order Halt took ~370 ms (50 separate fsyncs); NFR-2 needed 200 runs with p99; NFR-3 needed 1,000 open positions. | Added single-tx `Ledger::save_order_transitions_batch` (**26.05 ms** for 50-order Halt), `positions_by_symbol` O(1) MTM index (**0.34 ms** for 3,000 ticks + 1,000 positions + 5,000 historical orders), and 20-warmup + 200-run NFR-2 benchmark (**7.07 ms med / 15.01 ms p99** admission write). | `perf_nfr.rs` (3 benchmarks) |

---

## 3. Round 4 — Senior Architecture Review of Round 3

The review found that several Round 3 guarantees did not hold. These items were **reopened** and are fixed below. Section 2 describes the code as it was in Round 3; where the two differ, this section and [EXECUTION-INVARIANTS.md](../EXECUTION-INVARIANTS.md) apply.

| Reopened Round 3 item | What was wrong |
| --- | --- |
| `ApprovedOrder` cannot be bypassed | The public mutable queue accepted an approval paired with a different order |
| P0-D / #2 durable Flatten | Saved sessions could not resume after a restart, and could complete with closes still queued |
| #1 post-broker failures | A later error discarded earlier events from the same drain |
| P0-F / #7 dequeue checks | Only some rules were repeated, using the time the drain started |
| P0-A / #14, #12 modifies | Lost replies were treated as rejections; modifies were counted but not limited |
| Paper #17 auto-save | Save errors were ignored and saves had no identity |

| Ref | Reproduction | Fix | Proof test |
| --- | --- | --- | --- |
| **P0-1** | Approve 1, queue an order for 100 through `queue_mut()`: broker received 100 | `AdmittedOrder` binds approval to saved order; queue and approval are private; the ledger row is compared before sending | `approval_cannot_be_bound_to_an_order_with_other_terms`, `p0_1_*`, 2 `compile_fail` doctests |
| **P0-2** | Queue three closes, restart: legs stay `Queued` while the new queue is empty | `recover_account`; legs take their phase from the ledger ([RECOVERY-MATRIX.md](../RECOVERY-MATRIX.md)) | `p0_2_*` (6 tests, each with a new executor) |
| **P0-3** | Position goes flat while a close is queued: session completes and the close can still be sent | Completion also requires no close or other order that could execute | `p0_3_*` (6 tests) |
| **P0-4** | First order accepted, second fails to save: caller sees only the error | `DispatchBatch { events, interruption, remaining }`; the unsent order stays queued | `p0_4_*` |
| **P0-5** | Modify times out after the broker applied it: reservation released | `ReplaceOutcome::Ambiguous` keeps it; `reconcile_replace` settles it | `p0_5_*` (5 tests) |
| **P0-6** | Tighten a limit, or stall the broker, while orders are queued: they are still sent | Full gate pass per order with real elapsed time | `p0_6_*` (3 tests) |
| **P1-1** | Modify sent with no capacity left | Modify needs a free slot; cancel policy documented; `Z-2` stays open | `p1_1_*` |
| **P1-2** | Save directory disappears: trading continues silently | `durability_error`, `PersistenceFailed`, new orders pause | `p1_2_*` (2 tests) |
| **P1-3** | A save from another account loads | Envelope checked on load | `p1_3_*` |

### Design choices to check in re-review

- **No policy version number.** The review suggested one. The full second gate pass covers changed limits and also changed positions, margin and prices. See ADR-20.
- **`ReplaceOrderCommand`, `CancelOrderCommand` and `ConfirmWarningDraft` take an order ID.** Callers can no longer supply their own copy of an order.
- **Own effects are excluded from the second pass.** An order does not count itself towards `RSK-9`, and a later confirmed duplicate does not block the original (`RSK-7`). This was found while making the change (`p0_6_confirmed_duplicate_does_not_block_the_order_it_duplicates`).
- **Test strength.** Twelve of the new guards were removed one at a time in a scratch copy; each removal failed at least one test.

### Left open

- Paper saves rewrite the whole state. Add a journal before long paper sessions (1F).
- The reconciliation loop that matches `Unknown` orders and saves fills is Phase 1D. Tests use a helper in its place.
- No test used a live Zerodha session.

---

## 4. Round 5 — Response to the Two Round 4 Reviews

Two independent reviews of the Round 4 code. Review C reported three execution defects, all reproduced before the fix. Review G reported one domain defect and several structural points. Rows marked *reopened* correct a guarantee that section 3 claimed.

| Ref | Reproduction | Fix | Proof test |
| --- | --- | --- | --- |
| **C-P0** (*reopens P0-2*) | Approve an MIS exit, close the position elsewhere, restart: the sell is sent and can open a short | `AdmissionConstraints` (approval time, expiry, must reduce risk) saved with the first approval and restored, never recomputed | `r4_exit_recovered_after_the_position_closed_never_becomes_an_entry` |
| **C-P1a** (*reopens P0-2*) | Queue with a short TTL, raise the TTL, restart: an expired order is queued again | The earlier of the saved expiry and the current policy applies | `r4_longer_ttl_never_revives_an_order_even_after_several_restarts` |
| **C-P1b** (*reopens P0-6*) | Slow portfolio read: a second order is sent after its deadline | Clock read per order; deadline checked before and after the gate | `r4_time_spent_checking_counts_towards_every_deadline` |
| **G-1** | A modify that changes the order type is validated against the old type. In `om-domain` only: the Risk Gate refused these before they reached it | `RequestReplace` carries `new_terms` and is validated against them; no outside code edits `pending_replace` | `replace_prices_are_checked_against_the_requested_order_type` |
| **G-2** | Halt trusted the caller's order list; a blocked exit stayed in the queue | Halt, Flatten and `refresh_barriers` read the ledger; blocked orders leave the queue | `r4_halt_*` (2 tests) |
| **G-4** | Bare `bool` flags on stop controls | `PositionSnapshotScope`, `CancelSave` | Compiler |
| **C-A, C-C** | Dispatch and recovery judged eligibility separately; the queue ran part of the checks | One `check_eligible` for both; the queue only knows capacity and priority | Above tests and queue unit tests |
| **C-B** | Modify terms mapped in three places | `ModificationTerms` in `execution/modification.rs` | `p0_5_*` |
| **C-D** | Recovery before trading was only a written rule | `RecoveryRequired` until it succeeds | `r4_unrecovered_executor_*` |

Twelve changes were undone one at a time in a scratch copy. Eleven made a test fail. The twelfth, an extra self-exclusion for `RSK-7`, was redundant and was removed.

### Where the change differs from the review

- **Halt keeps an optional `last_known` list even when the ledger is readable.** G suggested it only for a failed read. An order the broker accepted but whose acknowledgement was not saved has no broker ID in the ledger, so only the in-memory copy can cancel it.
- **Recovery is enforced at run time, not by a separate ready type.** If recovery failed, a type that exists only after success would leave no executor to Halt with.
- **G-5.2 needed no code.** `RecentOrderSignature` already has `internal_id` and `RSK-7` already skips the order's own ID. A test now covers it.

### Deferred

| Item | When |
| --- | --- |
| Split `ledger.rs` and `gate/rules.rs`; move `order.rs` tests out; share the place and modify steps in `paper/mod.rs` (G-3) | As 1D adds to them |
| One time argument instead of separate wall and monotonic values (G-4) | Start of 1D |
| `InstrumentMeta` lookup to replace symbol-suffix option detection and the fixed multiplier of 1 in Flatten (G-5.3) | **Before any MCX, CDS or F&O use** |
| Smaller crate-root export list (G-5.4) | 1D |
| Benchmarks with concurrent ledger activity and much larger paper history (C-4) | With the paper journal |

A queue of 50 orders refused at dispatch took 175–387 ms to drain, because each refusal is saved on its own. Exits are checked first, so this delays entries only.

---

## 5. Round 6 — Response to the Two Round 5 Reviews

Review G approved Phase 1C. Review C confirmed its three earlier findings as fixed and reported one more, which reopened the recovery gate from Round 5 (**C-D**).

| Ref | Reproduction | Fix | Proof test |
| --- | --- | --- | --- |
| **C-P1** | Order recovery succeeds, loading Flatten sessions fails: `recover_account` returns an error, but the executor still dispatches | `recover_account` alone marks the executor ready, as its last step; a failed repeat makes it unready again. Order-only recovery is private to the crate | `r5_failed_account_recovery_leaves_the_executor_unready_until_a_retry_succeeds` |

Two items on G's open list were already done in Round 5: `snapshot_is_complete` is `PositionSnapshotScope`, and the one-thread-per-account rule is in the caller duties. `confirmed: bool` remains.

**Tracked, not blocking:** an injectable clock for timing tests; replacing review numbers in code comments with the rule they stand for; the deferred list in section 4.

**Latency:** review C measured confirmation to broker entry at 37.9 ms p99 in Round 4 and 46.2 ms in Round 5, against the 50 ms limit. Three runs after this fix gave 17.1–17.9 ms. The cause of the difference is not known. Almost all of it is two durable commits. Repeat the benchmark on the machine that will trade before relying on the margin.

---

## 6. Honest Traceability Boundaries (Verified vs. Pending Later Phases)

| Spec ID | Phase 1C Verified Scope | Pending Phase 1D / 1E / 1F / R3 |
| --- | --- | --- |
| **RSK-1..11** | All 11 rules + `MarginFresh` + `contract_multiplier` + baseline-aware `defaults.toml` tightening merge + persistent `RiskConfigManager` + private approvals + full re-evaluation before sending verified in `om-risk`. | Wiring live ticks/margins from `om-core` daemon (Phase 1D). |
| **STP-1, STP-2, STP-4, STP-5, STP-6** | Single-tx batched Halt (11–21 ms / 50 orders; survives stale versions, audit failure, 429 retry), rate-budgeted cancels, aggregate protective-stop & CNC holding preservation, Flatten preservation, durable per-`(Exchange, Symbol, Product)` `FlattenSession` with `BoundedLimit` stale-feed exit, affirmative barrier/position evidence, post-broker DB error preservation, and `AccountExecutor` correlation verified. | `strategy_pause_requested` runtime acknowledgement (R3); parallel cancel fan-out over async HTTP (Phase 1D); `STP-3` global hotkey / UI button / `tt risk halt` (Phase 1D/1E). |
| **STR-1, ORD-1..3** | Modular `crates/om-risk/src/paper/` (`BrokerAdapter` parity), shared mutable `QuoteBook`, weekend/closed-market guard, Friday->Monday `Day` expiry, ₹1 option Auto protection floor, single-charge split CNC sale, 100% option buyer premium margin, April 2026 `config/charges.toml`, checked file and SQLite saves, O(1) indexed MTM/orders, and `PaperExecutionEvent` stream verified. | 10-trading-day paper soak (Phase 1F); live broker contract-note charge reconciliation before R2; optional extraction into standalone `om-paper` crate in R3 if backtester benefits. |
| **NFR-2, NFR-3, NFR-7** | Confirmation to broker entry 16–19 ms p99 in release, with a 50 ms limit enforced by the benchmark; 50-order Halt 11–21 ms; `NFR-3` 3k ticks / 1k positions / 5k history 0.33–0.35 ms; 5s `DegradedWarning` (`NFR-7`). | Latency across IPC and warm HTTPS (Phase 1D); full 3,000-instrument live WS soak (Phase 1F). |
| **Phase 1B Carry-Forward (`R8-1`)** | Non-blocking open item in `phase-1b-review.md` (`KiteCliAdapter::session_info()` unpinned Paper consistency). | Resolve before Phase 1D daemon integration. |
