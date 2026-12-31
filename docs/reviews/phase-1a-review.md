# Phase 1A — Code Review & Resolution Log

- **Phase:** 1A — Workspace, Domain FSM, SQLite Ledger & OS Keychain (`INT-1..2`, `SEC-1`, `SEC-7`)
- **Baseline Commit:** `e3832a4` (`phase-1a: baseline om-domain and om-storage before review fixes`)
- **Round 1 + 2 Commit:** `e61b949` (`phase-1a: apply round 1 and round 2 review fixes`)
- **Round 3 Commit:** `1a60ade` (`phase-1a: apply round 3 review fixes`)
- **Round 4 Commit:** `a630b31` (`phase-1a: apply round 4 review fixes`)
- **Round 5 Commit:** `b31b9c1` (`phase-1a: apply round 5 review fixes`)
- **Round 6 Commit:** `a9aafe9` (`phase-1a: apply round 6 review fixes`)
- **Round 7 Commit:** `b8c279d` (`phase-1a: apply round 7 review fixes`)
- **Release Tag:** `v0.02` (Phase 1A signed off — Round 8 fixes + complete review log)
- **Date:** 2026-12-27
- **Status:** Signed off (`v0.02`); Rounds 1–8 all resolved & verified (`34/34` active tests + 1 ignored Keychain test, `cargo fmt --check`, and `cargo clippy --all-targets -- -D warnings` clean)

---

## 1. Blockers (10/10 Resolved)

| # | Area | Review Finding | Resolution | File(s) & Proof Test |
| --- | --- | --- | --- | --- |
| **1** | `om-domain` Order FSM | Late broker ACK on a dead terminal order (`NotFilled` / `Blocked`) was swallowed as `IgnoredStale`, leaving a live broker order untracked instead of triggering mismatch + auto-Halt. | Added `TransitionOutcome::AnomalyRequireHalt { reason }`. Any `BrokerAcknowledged`, `TradeFill`, or `ClosedPartialCancelled` on `Blocked`/`NotFilled` (or conflicting `broker_order_id` / over-fill on terminal orders) returns `AnomalyRequireHalt`. | `crates/om-domain/src/order.rs` · `blocker_1_late_ack_on_dead_order_returns_anomaly_not_stale` |
| **2** | `om-domain` Order FSM | `ClosedZeroFill` (e.g., WS reject or IOC expiry before HTTP 200 ACK) was rejected with `Forbidden` in `Submitting`/`Unknown`, allowing a late ACK to revive a dead order into `Acknowledged`. | Accepted `OrderEvent::ClosedZeroFill` from `Submitting`, `Unknown { .. }`, and `Acknowledged` → `NotFilled` (and consistent duplicate on `NotFilled` → `IgnoredStale`). Refined in `R2-1`: late ACK with the same bound `broker_order_id` returns `IgnoredStale`, while an unbound or mismatched ID triggers `AnomalyRequireHalt`. | `crates/om-domain/src/order.rs` · `blocker_2_zero_fill_close_accepted_from_submitting_and_unknown` |
| **3** | `om-domain` Order FSM | Fills racing with a quantity-increase modify (`100 → 120`): a fill of `100` prematurely closed the order as terminal `Filled` while `20` could still be live, and a fill of `110` failed with `InvalidFillQuantity`. | `TradeFill` validates against `effective_max_quantity()` (`max(qty, pending_new_qty)`), promotes `quantity` when `cumulative_filled > quantity`, stays in `PartiallyFilled` while `pending_new_qty > cumulative_filled`, and promotes `filled == old_qty` to `Filled` if `ReplaceRejected` arrives. | `crates/om-domain/src/order.rs` · `blocker_3_fills_racing_with_qty_increase_replace` |
| **4** | `om-domain` Order FSM | Rejected cancel had no event; orders got permanently stuck in `PendingCancel`, blocking retry cancels, modifies, and `Flatten`. | Added `OrderEvent::CancelRejected { reason }`, clearing only `in_flight.pending_cancel` and `cancel_requested` so live orders can retry cancel or modify cleanly. | `crates/om-domain/src/order.rs` · `blocker_4_and_5_cancel_rejected_and_orthogonal_pending_ops` |
| **5** | `om-domain` Order FSM | Sequence `modify → cancel → ReplaceAccepted` reset `pending_op` to `None`, erasing the in-flight cancel and allowing a new modify while cancel was still in flight. | Replaced mutually exclusive `PendingOp` enum with orthogonal `InFlightOps { pending_replace: Option<PendingReplace>, pending_cancel: bool }`. `ReplaceAccepted`/`ReplaceRejected` only clears `pending_replace`, leaving `pending_cancel` active. | `crates/om-domain/src/order.rs` · `blocker_4_and_5_cancel_rejected_and_orthogonal_pending_ops` |
| **6** | `om-domain` Order FSM | Duplicate final fill on terminal `Filled` returned `Forbidden`, risking false auto-Halts on normal repeated postbacks (`INT-5`). | Consistent duplicate `TradeFill` (and `ClosedPartialCancelled`) on `Filled`/`PartiallyCancelled` with matching `broker_order_id` and `cumulative_filled <= filled_quantity` now returns `TransitionOutcome::IgnoredStale`; over-fills return `AnomalyRequireHalt`. | `crates/om-domain/src/order.rs` · `blocker_6_duplicate_final_fill_returns_ignored_stale` |
| **7** | `om-domain` Reconciliation | Tier-3 heuristic window anchored to `updated_utc`, which advanced on every event—losing the broker candidate right at the `t=30s` escalation when the operator needs it. | Added immutable `submitted_utc: Option<DateTime<Utc>>` set once on `RiskCheck → Submitting` (and persisted in SQLite `orders.submitted_utc`). Tier-3 search now anchors to `submitted_utc - 5s`. | `crates/om-domain/src/order.rs`, `crates/om-domain/src/reconcile.rs`, `crates/om-storage/src/migrations.rs` · `blocker_7_tier3_search_still_matches_after_30s_escalation` |
| **8** | `om-storage` Ledger | `set_account_halted` on an unknown account updated 0 rows, wrote a bogus `RISK_HALT` audit entry, and returned `Ok(())`. | Checks `rows_changed == 0`, rolls back the transaction (writing zero audit rows), and returns `Err(StorageError::AccountNotFound)`. | `crates/om-storage/src/ledger.rs` · `blocker_8_and_9_halt_unknown_account_fails_and_upsert_preserves_halt` |
| **9** | `om-storage` Ledger | `upsert_account` overwrote `is_halted` / `halt_reason`, allowing a capital refresh with `is_halted: false` to resume trading without a `RISK_RESUME` audit entry (violating `STP-5`). | Removed `is_halted` and `halt_reason` from `ON CONFLICT(account_id) DO UPDATE SET`. Halt state can only be mutated via `set_account_halted`. | `crates/om-storage/src/ledger.rs` · `blocker_8_and_9_halt_unknown_account_fails_and_upsert_preserves_halt` |
| **10** | `om-storage` Ledger | Inserting a fill and updating the order ran in separate transactions; a crash between them left the fill deduplicated on replay while the order still showed `filled_quantity = 0`. | Replaced split persistence with atomic `Ledger::record_fill_and_order_transition`, inserting the deduplicated `fills` row, updating `orders` (with optimistic `version` guard), appending `order_events`, and sealing `audit_log` in one SQLite transaction. | `crates/om-storage/src/ledger.rs` · `round3_multi_trade_fills_for_full_and_ioc_partial_cancel_and_overfill_guard` |

---

## 2. Should-Fix Items (9/9 Resolved)

| # | Area | Review Finding | Resolution | File(s) & Proof Test |
| --- | --- | --- | --- | --- |
| **S1** | `om-storage` Ledger | Stale `Order` copies could overwrite newer terminal state (e.g., `Acknowledged` overwriting `Filled`). | Added optimistic concurrency `version: u64` column (`WHERE internal_id = ? AND version = ?`); stale updates fail with `StorageError::StaleOrderVersion`. | `crates/om-storage/src/ledger.rs`, `migrations.rs` · `round3_multi_trade_fills_for_full_and_ioc_partial_cancel_and_overfill_guard` |
| **S2** | `om-storage` Audit Log | Tail truncation (deleting the last rows) went undetected, unkeyed SHA-256 allowed DB writers to rebuild the chain, and order audit payloads omitted price/qty/fills. | Added RFC 2104 **HMAC-SHA256** (Keychain-backed key), signed external `AuditAnchorStore` (`FileAuditAnchor` / `InMemoryAuditAnchor`) detecting `AuditError::Truncated`, `MissingAnchor`, and `AnchorSignatureInvalid`, and enriched `ORDER_TRANSITION` audit JSON with `price`, `trigger_price`, `quantity`, `filled_quantity`, `in_flight`, `version`, and `submitted_utc`. | `crates/om-storage/src/audit.rs`, `ledger.rs` · `round3_audit_truncation_reopen_wrong_key_sync_guard_and_crash_behind_anchor`, `round2_4_edited_anchor_file_signature_invalid` |
| **S3** | `om-domain` Reconciliation | `is_protective_stop` used `OR` instead of `AND`, keeping an `OMX` sell even when flat or already short (adding risk during `Halt`). | Strictly requires `reduces_position` AND (`tagged_exit` OR `is_sl_type`). Updated unit tests to assert `OMX` sell on flat/short returns `false`. | `crates/om-domain/src/reconcile.rs` · `protective_stop_strictly_requires_reducing_position` |
| **S4** | `om-domain` Config | Loosening `restricted_symbols`/`restricted_products`, raising `consecutive_reject_halt_threshold` or `queue_ttl_secs`, or lowering `duplicate_order_window_secs` to `0` was misclassified as `ImmediateTightening`. | Audited all `RiskConfig` fields in `classify_risk_change`; removing any restricted symbol/product, lowering `duplicate_order_window_secs`, or raising any cap/threshold/TTL now classifies as `QueuedNextTradingDay`. | `crates/om-domain/src/config.rs` · `loads_defaults_and_detects_all_loosenings` |
| **S5** | `om-domain` Config | `validate()` accepted market protection `0.0`, `-1`, `abc`, and negative daily loss limits like `-3.0`. | Enforced `(0, 100]` range checks on all percentage limits, `> 0` checks on timers/caps, and strict `'auto'` or positive `(0, 100]` decimal parsing on `default_market_protection_pct`. | `crates/om-domain/src/config.rs` · `rejects_invalid_market_protection_and_negative_limits` |
| **S6** | `om-domain` Order Draft | Draft creation accepted `quantity == 0` and stop-loss limit orders missing `price` and `trigger_price`. | Added `validate_order_prices` and `quantity > 0` enforcement in `Order::new_draft`. | `crates/om-domain/src/order.rs` · `draft_validation_rejects_zero_qty_and_missing_prices` |
| **S7** | `om-domain` Replace | `ReplaceAccepted` trusted input (could erase limit price or leave `PartiallyFilled` with 0 remaining) and lacked `trigger_price` modification for stop orders. | Added `new_trigger_price`/`trigger_price` to replace events, validated `qty >= filled_quantity` and order-type price/trigger requirements, and auto-promoted `filled_quantity == qty` to terminal `Filled`. | `crates/om-domain/src/order.rs` · `replace_accepted_validates_price_qty_and_trigger` |
| **S8** | `om-domain` Reconciliation | `KiteBrokerStatus::Rejected` with `filled_quantity > 0` mapped to `NotFilled`, discarding executed fills. | `Cancelled` and `Rejected` both preserve fills: `filled >= qty` → `Filled`, `0 < filled < qty` → `PartiallyCancelled`, `filled == 0` → `NotFilled`. | `crates/om-domain/src/reconcile.rs` · `maps_cancelled_and_rejected_with_partial_fills_without_losing_fills` |
| **S9** | `om-storage` Keychain | Shelling out to `/usr/bin/security` bound Keychain ACLs to `/usr/bin/security` (allowing other local processes to read tokens) and left backslashes/newlines unescaped. | Replaced `/usr/bin/security` completely with native macOS `Security.framework` + `CoreFoundation.framework` FFI (`SecItemAdd`, `SecItemUpdate`, `SecItemCopyMatching`, `SecItemDelete`) passing raw UTF-8 `CFData` bytes directly. | `crates/om-storage/src/keychain.rs` · `macos_native_keychain_round_trip_with_special_chars` |

---

## 3. Test Coverage Added

- **Exhaustive `State × Event` matrix test (`11 states × 17 events = 187 cells`):** `order::tests::exhaustive_state_by_event_matrix` asserts every legal transition, stale ignore, anomaly halt, and forbidden edge across the entire FSM.
- **On-disk SQLite reopen & crash-boot recovery test:** `ledger::tests::on_disk_reopen_preserves_halt_version_submitted_utc_and_anchor` verifies WAL persistence, `is_halted`, `version`, `submitted_utc`, `Submitting → Unknown` boot promotion, and file-backed audit anchor across close/reopen.
- **Native macOS Keychain live test:** `keychain::tests::macos_native_keychain_round_trip_with_special_chars` verifies add, read, overwrite (`SecItemUpdate`), delete, and lossless round-trip of quotes, backslashes, and newlines against Login Keychain.

### Verification Results (Post–Round 8)

```text
cargo fmt --all -- --check                              -> OK
cargo clippy --offline --all-targets -- -D warnings     -> OK (0 warnings)
cargo test --offline
  om-domain:  17 passed; 0 failed
  om-storage: 17 passed; 0 failed (1 ignored: requires unlocked Login Keychain)
```

---

## 4. Round 2 Review Findings & Resolutions

### Must Fix (2/2 Resolved)

| # | Area | Review Finding | Resolution | File(s) & Proof Test |
| --- | --- | --- | --- | --- |
| **R2-1** | `om-domain` Order FSM | Late HTTP 200 `BrokerAcknowledged` with the **same** `broker_order_id` on an order already closed `NotFilled` by WS reject/IOC expiry triggered `AnomalyRequireHalt` on a normal race. | Refined `NotFilled × BrokerAcknowledged`: returns `IgnoredStale` when `broker_order_id` matches the already-bound ID, and keeps `AnomalyRequireHalt` when `broker_order_id` is `None` (operator resolved `Unknown` dead) or mismatches. Updated both unit tests and matrix cell. | `crates/om-domain/src/order.rs` · `blocker_1_...`, `blocker_2_...`, `exhaustive_state_by_event_matrix` |
| **R2-2** | `om-domain` Order FSM | `ClosedZeroFill` and `ClosedPartialCancelled` carrying a mismatched `broker_order_id` (`OTHER`) closed live order `B-1` and overwrote its `broker_order_id`. | Added `broker_order_id` mismatch guards to both `ClosedZeroFill` (across live + `NotFilled`) and `ClosedPartialCancelled`, returning `AnomalyRequireHalt` without mutating state or ID. | `crates/om-domain/src/order.rs` · `round2_must_fix_2_mismatched_close_cannot_kill_live_order` |

### Should Fix (5/5 Resolved)

| # | Area | Review Finding | Resolution | File(s) & Proof Test |
| --- | --- | --- | --- | --- |
| **R2-3** | `om-domain` Order FSM | Ordinary late replies (`CancelRejected`, `ReplaceAccepted`, `ReplaceRejected` after terminal close; `SubmissionAmbiguous` after WS ACK) returned `Forbidden` instead of `IgnoredStale`. | Mapped late cancel/replace replies on `Filled`/`PartiallyCancelled`/`NotFilled` and late `SubmissionAmbiguous` past `Submitting` to `IgnoredStale`. Updated the 187-cell matrix test. | `crates/om-domain/src/order.rs` · `exhaustive_state_by_event_matrix` |
| **R2-4** | `om-storage` Audit Log | Deleting the external anchor file bypassed truncation detection, and the anchor file was unsigned (editable to an older row). | Signed `AuditAnchor` with HMAC-SHA256 (`AnchorSignatureInvalid` on edits) and enforced `AuditError::MissingAnchor` whenever an anchor store is configured, `audit_log` has rows, and the anchor file is absent. | `crates/om-storage/src/audit.rs`, `ledger.rs` · `round2_4_edited_anchor_file_signature_invalid`, `round3_audit_truncation_reopen_wrong_key_sync_guard_and_crash_behind_anchor` |
| **R2-5** | `om-storage` Ledger | Plain `Ledger::open` could open a keyed DB unkeyed and write an unkeyed audit row, permanently breaking keyed verification. | `Ledger::open(path, hmac_key, anchor)` now requires both HMAC key and external anchor store; `Ledger::open_in_memory` also requires an HMAC key. | `crates/om-storage/src/ledger.rs` |
| **R2-6** | `om-storage` Ledger | External anchor failure returned `Err` *after* SQLite commit succeeded, making committed writes look failed and risking duplicate draft retries. | Introduced `WriteOutcome::{Committed, CommittedAnchorPending { anchor_error }}`, `FillWriteOutcome`, and `Ledger::sync_anchor()` for clean recovery without re-running DB mutations. | `crates/om-storage/src/ledger.rs` · `round2_6_anchor_write_failure_reports_committed_anchor_pending_and_recovers` |
| **R2-7** | `om-storage` Ledger | `record_fill_and_order_transition` did not cross-check `fill` against `order` or check `SUM(fills.qty)` against `order.filled_quantity`. | Validated `fill.internal_id == order.internal_id`, `fill.broker_order_id == order.broker_order_id`, `fill.qty > 0`, and enforced `SUM(fills.qty) <= order.filled_quantity` (refined in `R3-1` to return `FillCompleteness::Incomplete { missing }` on temporary multi-trade shortfalls and roll back on over-fills). | `crates/om-storage/src/ledger.rs` · `round3_multi_trade_fills_for_full_and_ioc_partial_cancel_and_overfill_guard` |

### Minors & Operational Notes
- **Clippy & Formatting:** Resolved `clippy::explicit_counter_loop` in `audit.rs` and ran `cargo fmt --all`; `cargo fmt --check` and `cargo clippy --all-targets -- -D warnings` both pass cleanly.
- **Migration Policy:** Editing `MIGRATION_001_INIT` in place was acceptable pre-deployment because no `~/.om/ledger.db` exists yet; from this point forward, every schema change will be added as an additive migration (`002+`).
- **README Sync:** Updated `README.md` to reflect that `OD-1`–`OD-6` are signed off.
- **macOS Keychain Note:** The native `Security.framework` test (`macos_native_keychain_round_trip_with_special_chars`) remains `#[ignore]` by default to avoid touching the Login Keychain during regular test runs; unsigned debug rebuilds on macOS may re-prompt for Keychain ACL access until releases are code-signed (`SEC-6`).

---

## 5. Round 3 Review Findings & Resolutions

| # | Severity | Area | Review Finding | Resolution | File(s) & Proof Test |
| --- | --- | --- | --- | --- | --- |
| **R3-1** | **Must Fix** | `om-storage` Ledger | Requiring `SUM(fills.qty) == order.filled_quantity` after every single fill rejected valid multi-trade orders (e.g. cumulative `100` from trades `40 + 60`, or IOC `PartiallyCancelled` `40` from trades `15 + 25`). | Rejects and rolls back only when `SUM(fills.qty) > order.filled_quantity` (`FillQuantityExceedsOrder`). When `SUM(fills.qty) < order.filled_quantity`, commits the fill and returns `FillWriteOutcome::Applied { write, fills: FillCompleteness::Incomplete { missing } }` (and `FillCompleteness::Complete` once equal). Added tests for both multi-trade cases + over-fill rollback. | `crates/om-storage/src/ledger.rs` · `round3_multi_trade_fills_for_full_and_ioc_partial_cancel_and_overfill_guard` |
| **R3-2** | **Should Fix** | `om-storage` Ledger | Writing or calling `sync_anchor()` after tail truncation (or opening with a wrong HMAC key) re-signed the anchor and erased truncation/tampering evidence. | `Ledger::open` now verifies the full HMAC chain + signed anchor **before** returning `Ok(Ledger)` (rejecting truncation, tampering, wrong HMAC key, or missing anchor on non-empty DBs while still allowing a legitimately crash-behind anchor whose row matches). `sync_anchor()` also verifies before advancing, and missing-anchor recovery requires explicit `Ledger::operator_recover_missing_anchor`. | `crates/om-storage/src/ledger.rs` · `round3_audit_truncation_reopen_wrong_key_sync_guard_and_crash_behind_anchor` |
| **R3-3** | **Minor** | Docs & Tests | Tail-truncation test had been dropped in Round 2, and `phase-1a-review.md` cited renamed tests and pre-`R2-1` row-2 behavior. | Restored explicit `DELETE FROM audit_log` truncation + reopen + wrong-key + `sync_anchor` refusal + crash-behind anchor test; synchronized every test name and row-2 description in `phase-1a-review.md`. | `crates/om-storage/src/ledger.rs`, `docs/reviews/phase-1a-review.md` |

---

## 6. Round 4 Review Findings & Resolutions

| # | Severity | Area | Review Finding | Resolution | File(s) & Proof Test |
| --- | --- | --- | --- | --- | --- |
| **R4-1** | **Blocker** | `om-storage` Ledger | `INSERT OR IGNORE` treated every uniqueness conflict on `(broker_order_id, broker_trade_id)` as a harmless duplicate, silently dropping conflicting qty, price, or order association. | On conflict (`changed == 0`), queries the persisted `(internal_id, qty, price_dec)` inside the transaction; returns `FillWriteOutcome::DuplicateIgnored` only on exact match and `Err(StorageError::ConflictingDuplicateFill)` on any mismatch. | `crates/om-storage/src/ledger.rs` · `round3_multi_trade_fills_for_full_and_ioc_partial_cancel_and_overfill_guard` |
| **R4-2** | **Blocker** | `om-domain` Order FSM | `100 → PendingReplace(120) → ClosedPartialCancelled(110)` cleared `in_flight` while leaving `quantity = 100`, violating `filled_quantity <= quantity`. | Reconciles `self.quantity = max_qty` whenever `cumulative_filled > self.quantity` before clearing `in_flight` in `ClosedPartialCancelled`. Added regression test. | `crates/om-domain/src/order.rs` · `blocker_3_fills_racing_with_qty_increase_replace` |
| **R4-3** | **Should Fix** | `om-storage` Audit Log | During an active session, ordinary writes could still append and advance the external anchor without verifying that the DB head matched the expected head. | Tracked `expected_head: Option<(i64, String)>` on `Ledger` and replaced `append_entry` with `audit::append_entry_checked`, verifying `(seq, entry_hash)` continuity inside every write transaction and failing closed (rolling back without touching the anchor) on divergence. | `crates/om-storage/src/audit.rs`, `ledger.rs` · `round3_audit_truncation_reopen_wrong_key_sync_guard_and_crash_behind_anchor` |
| **R4-4** | **Should Fix** | `om-domain` Order FSM | `remaining_quantity()` returned `0` for `100` filled while a `100 → 120` replacement was pending, understating open exposure by `20`. | Added explicit `Order::max_remaining_quantity()` returning `effective_max_quantity().saturating_sub(filled_quantity)` for risk consumers (0 once terminal). Added regression test. | `crates/om-domain/src/order.rs` · `blocker_3_fills_racing_with_qty_increase_replace` |

---

## 7. Round 5 Review Findings & Resolutions

| # | Severity | Area | Review Finding | Resolution | File(s) & Proof Test |
| --- | --- | --- | --- | --- | --- |
| **R5-1** | **Must Fix** | `om-storage` Ledger | `R4-1` compared persisted and incoming fill prices as raw text (`"1499.50"` vs `"1499.5"`), causing false-alarm `ConflictingDuplicateFill` errors when Kite JSON trailing zeros differed. | Parsed `price_dec` via `Price::from_str_exact` and compared numerically (`Price`/`Decimal` equality) on duplicate fill conflict. Added `"1499.50"` vs `"1499.5"` replay regression test. | `crates/om-storage/src/ledger.rs` · `round3_multi_trade_fills_for_full_and_ioc_partial_cancel_and_overfill_guard` |
| **R5-2** | **Should Fix** | `om-domain` Order FSM | `R4-2` boundary check used `>` instead of `>=`: `100 → PendingReplace(120) → ClosedPartialCancelled(100)` left `PartiallyCancelled` with `100/100` filled instead of `100/120`, violating `filled < quantity`. | Changed boundary condition to `cumulative_filled >= self.quantity` (only reachable at `100` when a quantity increase is pending). Added regression test asserting `quantity == 120`, `filled_quantity == 100`. | `crates/om-domain/src/order.rs` · `blocker_3_fills_racing_with_qty_increase_replace` |
| **R5-3** | **Should Fix** | `om-storage` Ledger | Once mid-session audit divergence blocked `set_account_halted`, `is_account_halted()` still returned `false`, leaving the account looking tradable. | Added fail-closed `integrity_failed: bool` (`is_integrity_failed()`) on `Ledger`, latched on any `AuditIntegrity` write or `sync_anchor` error; subsequent writes/syncs fail closed and `is_account_halted()` returns `Ok(true)`. | `crates/om-storage/src/ledger.rs` · `round3_audit_truncation_reopen_wrong_key_sync_guard_and_crash_behind_anchor` |
| **R5-4** | **Should Fix** | `om-storage` Audit Log | `sync_anchor()` verified DB chain against the older anchor file without comparing the DB head to active-session `expected_head`, missing tail deletion (e.g. row 3 of 3) when the anchor was behind at row 1. | `sync_anchor()` now compares `audit::latest_entry` against `self.expected_head`; any mismatch sets `integrity_failed = true` and fails closed without advancing the anchor. | `crates/om-storage/src/ledger.rs` · `round5_sync_anchor_rejects_tail_deletion_when_anchor_is_behind_expected_head` |
| **R5-5** | **Open Item** | `om-storage` Audit Log | Wiping the entire `audit_log` table AND deleting the external anchor file still opened cleanly on a DB containing ledger rows. | Added `has_any_ledger_rows` check across `accounts`, `orders`, `order_events`, `fills`, and `risk_decisions`; `Ledger::open`, `operator_recover_missing_anchor`, `sync_anchor`, and `verify_audit_chain` now reject `entries_checked == 0` whenever any ledger table has rows. | `crates/om-storage/src/ledger.rs` · `round3_audit_truncation_reopen_wrong_key_sync_guard_and_crash_behind_anchor` |
| **R5-6** | **Open Item** | `om-storage` Audit Log | `operator_recover_missing_anchor` re-anchored without writing an audit trail row. | Updated `operator_recover_missing_anchor` to require a non-empty `operator_note` + `now_utc`, append an `AUDIT_ANCHOR_RECOVERED` entry to `audit_log`, and sign the new anchor at that entry. | `crates/om-storage/src/ledger.rs` · `round3_audit_truncation_reopen_wrong_key_sync_guard_and_crash_behind_anchor` |
| **R5-7** | **Open Item** | `om-storage` Ledger | No query existed for orders with missing trades (`filled_quantity > SUM(fills.qty)`) needed by the Phase 1B reconciliation loop. | Added `OrderFillShortfall` and `Ledger::find_orders_with_fill_shortfall()` returning orders ordered oldest-first with `recorded_fills_qty` and `missing_qty`. Verified against multi-trade full and IOC partial-cancel cases. | `crates/om-storage/src/ledger.rs`, `lib.rs` · `round3_multi_trade_fills_for_full_and_ioc_partial_cancel_and_overfill_guard` |

---

## 8. Round 6 Review Findings & Resolutions

| # | Severity | Area | Review Finding | Resolution | File(s) & Proof Test |
| --- | --- | --- | --- | --- | --- |
| **R6-1** | **Must Fix** | `om-domain` Order FSM | `100 → PendingReplace(120) → TradeFill(100) → stale ClosedPartialCancelled(90)` compared `90 >= 100` before merging fills, producing invalid terminal `PartiallyCancelled` with `100/100`. | Rejects any `ClosedPartialCancelled` where `cumulative_filled < self.filled_quantity` with `TransitionOutcome::AnomalyRequireHalt` before terminalizing or mutating the order (routing contradictory/stale closes to reconciliation). Added regression tests for both pending-replace (`100→120, fill 100, cancel 90`) and plain (`fill 60, cancel 40`) cases. | `crates/om-domain/src/order.rs` · `blocker_3_fills_racing_with_qty_increase_replace` |
| **R6-2** | **Must Fix** | `om-storage` Audit Log | `verify_audit_chain()` lacked the active-session `expected_head` check added to `sync_anchor()` in Round 5, accepting a deleted tail row when the external anchor was behind. | Centralized audit validation into `validate_audit_integrity` shared by `Ledger::open`, `operator_recover_missing_anchor`, `verify_audit_chain`, and `sync_anchor`. Both `verify_audit_chain()` and `sync_anchor()` now consistently enforce HMAC chain, external anchor, non-wiped ledger invariant, `integrity_failed`, and `expected_head`. | `crates/om-storage/src/ledger.rs` · `round5_sync_anchor_rejects_tail_deletion_when_anchor_is_behind_expected_head` |
| **R6-3** | **Must Fix** | `om-storage` Audit Log | Malformed anchor JSON returned `StorageError::Anchor` before latching `integrity_failed`, allowing subsequent ordinary writes to overwrite corruption evidence. | Split `AuditAnchorStore` errors into typed `AnchorStoreError::{Io, Malformed}`. `Malformed` maps to `StorageError::AuditIntegrity` and latches `integrity_failed` in `sync_anchor()` and pre-write `ensure_writable_integrity()` (blocking later writes and preserving the corrupted anchor untouched), while transient `Io` errors still return `StorageError::Anchor` without false-latching. | `crates/om-storage/src/audit.rs`, `ledger.rs`, `lib.rs` · `round6_corrupted_anchor_latches_integrity_failure_and_blocks_overwrite` |

---

## 9. Round 7 Review Findings & Resolutions

| # | Severity | Area | Review Finding | Resolution | File(s) & Proof Test |
| --- | --- | --- | --- | --- | --- |
| **R7-1** | **Should Fix** | `om-storage` Audit Log | Temporary SQLite failures (e.g., full disk) during `append_entry_checked` or `verify_chain` were mapped to `StorageError::AuditIntegrity`, falsely latching `integrity_failed` and blocking fills until restart. | Replaced boxed errors with typed `AuditOpError::{Sqlite, Integrity}` (exported from `om_storage`). `From<AuditOpError>` maps SQLite errors to `StorageError::Sqlite` (never latching `integrity_failed`) and genuine `AuditError`s to `StorageError::AuditIntegrity`. Added simulated full-disk trigger + fill recovery test. | `crates/om-storage/src/audit.rs`, `ledger.rs`, `lib.rs` · `round7_1_transient_sqlite_error_does_not_latch_integrity_failure` |
| **R7-2** | **Should Fix** | `om-storage` Ledger | Mid-session tampering caught by `verify_audit_chain()` (e.g., editing audit row 1) returned `Err` without latching `integrity_failed`, leaving `is_account_halted` `false` and letting subsequent writes succeed. | Changed `verify_audit_chain(&mut self)` to take `&mut self` and latch `integrity_failed = true` on `StorageError::AuditIntegrity`, matching `sync_anchor()`. Added mid-session row-1 tampering test. | `crates/om-storage/src/ledger.rs` · `round7_2_verify_audit_chain_tampering_latches_halt_and_blocks_writes` |
| **R7-3** | **Should Fix** | `om-storage` Audit Anchor | `FileAuditAnchor::load_anchor` checked `path.exists()`, which returns `false` on directory permission errors (`EACCES`), misclassifying a transient access issue as a deleted anchor (`MissingAnchor`) and latching failure. | Dropped `path.exists()`; directly reads the file, returning `Ok(None)` ONLY on `ErrorKind::NotFound` and `Err(AnchorStoreError::Io(_))` for all other OS/permission errors. Added Unix `chmod 000` directory permission test. | `crates/om-storage/src/audit.rs`, `ledger.rs` · `round7_3_unreadable_anchor_dir_is_transient_io_not_deleted_anchor` |
| **R7-4** | **Should Fix** | `om-storage` Audit Anchor | `FileAuditAnchor::save_anchor` did not `fsync` the temp file or parent directory (risking 0-byte anchors on power cut), and both `open` and `operator_recover_missing_anchor` refused a 0-byte/malformed anchor with no programmatic recovery path. | Added `file.sync_all()` before atomic rename + `sync_parent_dir()` after rename/quarantine. Added `AuditAnchorStore::quarantine_malformed_anchor` so `operator_recover_missing_anchor` verifies the intact HMAC chain first, renames a malformed/0-byte anchor aside as preserved forensic evidence, logs `quarantined_anchor_path` + `recovery_kind` in `AUDIT_ANCHOR_RECOVERED`, and writes a fresh signed anchor (still refusing tampered DBs without moving the file). | `crates/om-storage/src/audit.rs`, `ledger.rs` · `round7_4_zero_byte_anchor_recovery_quarantines_evidence_and_audits` |

---

## 10. Round 8 Review Findings & Failure-Handling Matrix

| # | Severity | Area | Review Finding | Resolution | File(s) & Proof Test |
| --- | --- | --- | --- | --- | --- |
| **R8-1** | **Must Fix** | `om-storage` Audit Anchor | `FileAuditAnchor::load_anchor` used `read_to_string()`, misclassifying non-UTF-8 binary corruption (`0xFF`) as transient `AnchorStoreError::Io` and letting ordinary writes overwrite the corrupted anchor. | Replaced `read_to_string()` with `std::fs::read()` + `serde_json::from_slice()`, classifying any invalid UTF-8 or JSON bytes as `AnchorStoreError::Malformed` (latches `integrity_failed`, blocks writes, preserves binary evidence, and enables quarantine recovery). | `crates/om-storage/src/audit.rs`, `ledger.rs` · `round8_1_binary_non_utf8_anchor_latches_blocks_and_recovers_with_evidence` |
| **R8-2** | **Must Fix** | `om-storage` Audit Log | Invalid SQLite column types in `audit_log` (e.g., a `BLOB` written into `TEXT payload_json`) returned `StorageError::Sqlite`, bypassing the integrity latch and leaving trading unhalted. | Added `classify_audit_sqlite_error` in `audit.rs` mapping `InvalidColumnType`, `IntegralValueOutOfRange`, `Utf8Error`, `NulError`, `FromSqlConversionFailure`, and `DatabaseCorrupt`/`NotADatabase` to `AuditError::CorruptedRowData` (`StorageError::AuditIntegrity`), while keeping busy/locked/disk-full/trigger faults operational (`StorageError::Sqlite`). Applied across `verify_chain`, `append_entry_checked`, and `latest_entry`. | `crates/om-storage/src/audit.rs`, `ledger.rs` · `round8_2_invalid_sqlite_column_type_in_audit_log_latches_halt_and_blocks_writes` |
| **R8-3** | **Should Fix** | `om-storage` Ledger | When anchor reads failed transiently (`AnchorStoreError::Io`) while anchor writes remained operational, ordinary writes replaced an anchor whose contents could not be verified and returned `Committed`. | Added `AnchorWritePolicy::{AllowReplace, DeferReplace { read_error }}` returned by `ensure_writable_integrity()`. On transient anchor read failure, SQLite still commits for durability without latching, but `persist_anchor_nonfatal` defers anchor replacement (leaving the unverified anchor untouched) and returns `WriteOutcome::CommittedAnchorPending` until `sync_anchor()` can verify and advance it. | `crates/om-storage/src/ledger.rs` · `round8_3_anchor_read_io_failure_defers_replacement_without_overwriting_anchor` |
| **R8-4** | **Minor (folded into 1B)** | `om-storage` Audit Log | Dropping or altering `audit_log` returned `SQLITE_ERROR` (`Sqlite`) without halting trading, and three integrity rows were omitted from the documented failure matrix. | Added `SQLITE_ERROR` (`extended_code & 0xff == 1`) classification to `classify_audit_sqlite_error`, added `round8_4_dropped_audit_table_latches_halt`, and completed the 12-row failure matrix in both `Ledger` doc comments and this log. | `crates/om-storage/src/audit.rs`, `ledger.rs` · `round8_4_dropped_audit_table_latches_halt` |

### Failure-Handling Matrix Contract (Implemented & Verified)

| Failure | Latch `integrity_failed` | Allow SQLite commit | Replace external anchor |
| --- | --- | --- | --- |
| Valid anchor and chain | No | Yes | Yes |
| Malformed JSON anchor | Yes | No | No |
| Invalid binary / non-UTF-8 anchor | Yes | No | No |
| Invalid anchor HMAC signature | Yes | No | No |
| Audit row data corruption (`BLOB` in `TEXT`, etc.) | Yes | No | No |
| Unexpected audit head / deleted tail | Yes | No | No |
| Anchor missing mid-session | Yes | No | No |
| Audit log empty while other tables have data | Yes | No | No |
| Audit table missing or altered | Yes | No | No |
| Temporary anchor read I/O failure | No | Yes (`CommittedAnchorPending`) | No (deferred until verified) |
| Temporary anchor write I/O failure | No | Yes (`CommittedAnchorPending`) | Retry via `sync_anchor()` |
| Temporary SQLite failure (busy / disk full) | No | Transaction fails (`Sqlite`) | No |
