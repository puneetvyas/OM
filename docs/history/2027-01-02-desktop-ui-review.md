# Desktop UI review

- **Date:** 2027-01-02
- **Reviewed:** the desktop built from `main` at `7a0adb4`, in demo mode, plus the browser preview
- **Source:** comments supplied by the operator. The reviewer looked at the desktop without clicking in it, and did the interactive checks in the browser preview.

## Findings

| ID | Finding |
| --- | --- |
| UI-1 | A cancelled order is shown as "NotFilled" with no reason. Both finished orders still have the broker status `OPEN` in the command-line output. |
| UI-2 | Panels cut off content at the default size: watchlist filters and notes, and the ask side of depth. On smaller screens the order buttons are pushed out of view. The preview shows developer text ("Full charting arrives in Phase 1E-2"). |
| UI-3 | An order cannot be modified in the interface. |
| UI-4 | In the browser preview, a cancel reports success but the order stays open. |
| UI-5 | A limit price of 1480.03 passes without a tick-size warning in the preview. To be checked in the desktop. |

The reviewer also confirmed that selecting a watchlist row updates linked panels, that the ticket rejects invalid quantities, prices and blank symbols, and that the funds difference is explained by 0.30 of slippage and 1.79 in charges.

## Response

- **Developer:** Claude. Claude does not review this round. It needs an independent review.

| ID | Status | What changed | Evidence |
| --- | --- | --- | --- |
| UI-1 | Fixed | The service saves the broker's final status with the order. The desktop says "Cancelled", "Rejected" or "Not filled", and shows the reason. Orders that ended earlier keep `OPEN` in the ledger, so they read "Not filled" with their reason. | `order_terms.rs`, `orderBlotter.test.tsx` |
| UI-2 | Fixed | Tables drop or move secondary columns by panel width. Order buttons stay at the bottom of the ticket. Disabled buttons now look disabled. In the Intraday layout, depth is one column wider and price history one narrower. | Every panel of the four built-in layouts measured in headless Chrome at 1440x868, 1280x720 and 1024x640: no sideways clipping, order buttons in view |
| UI-3 | Fixed | The Orders tab has a Modify form for quantity, limit price and trigger price. It sends only previewed terms, and does not allow a resend when the outcome is unknown. The modify preview does not run the risk checks. They run on confirm, and the form says so. | `orderBlotter.test.tsx` |
| UI-4 | Fixed | The preview backend cancels and modifies its orders. Any command it does not support is refused instead of reported as done. It now has its own file, `previewClient.ts`. | `orderBlotter.test.tsx` |
| UI-5 | Fixed. It was a service defect, not a limit of the preview | The service's own preview passed 1480.03, and only the broker rejected it. Placing and modifying now refuse it first, and name the nearest valid prices. | `order_terms.rs` |

## Independent Codex review

- **Date** 2027-01-02
- **Base** `7a0adb4f2de49a4e59f41ffa5041145cc4ef2c0b`
- **Reviewed tree** `fd18105d3c12385144cb164d9951cf0a32d79144`, captured from the uncommitted tracked and new files.
- **Verdict** Changes requested. Two blocking findings, `UI-X1` and `UI-X7`.

| ID | Severity | Finding and verification | Requested change |
| --- | --- | --- | --- |
| UI-X1 | P1 | [ModifyOrderForm](../../desktop/src/components/panels/ModifyOrderForm.tsx#L30) owns the unknown-outcome flag in local React state. [BlotterPanel](../../desktop/src/components/panels/BlotterPanel.tsx#L205) unmounts the form on Close or when another order is selected. With a lost confirm reply and an unchanged order-list snapshot, I closed and reopened the form and observed two confirmed modify requests for the same terms, with no reconciliation between them. The reproduction uses a mock client and demonstrates a second desktop request. | Track in-flight and unknown modifications by account, mode and order outside the form. Preserve the warning and guard across close, reopen and panel changes. Tie release to authoritative resolution. Test closing and reopening on a stale row and assert only one confirmed request. |
| UI-X2 | P2 | [Modify preview](../../desktop/src/components/panels/ModifyOrderForm.tsx#L79) keeps only the local edits after a successful reply. It ignores the daemon's `current` and `proposed` values. With a cached price of 1480.00 and a current daemon price of 1490.00, I observed the preview show 1480.00 → 1470.00. The confirm path fills in omitted terms from the latest order. | Render the daemon's preview and invalidate confirmation when the order changes. If exact reviewed terms must hold across concurrent clients, carry a version precondition to the service. Test a stale blotter row and a changed order between preview and confirm. |
| UI-X3 | P2 | [Modify success](../../desktop/src/components/panels/ModifyOrderForm.tsx#L96) says “Modified” and closes even when the daemon returns [`replace_accepted` with a non-null `ledger_error`](../../crates/om-core/src/actor/commands/orders.rs#L330). I reproduced the success banner without the ledger warning. The broker can accept terms the ledger still needs to recover. | Distinguish broker acceptance from successful save. Surface reconciliation guidance when the save fails. Test an accepted reply with a ledger error. |
| UI-X4 | P2 | [Preview tick check](../../desktop/src/services/format.ts#L107) truncates after six decimal places. I reproduced `1480.0500001` passing the 0.05 tick check. The service uses exact decimal remainder and would refuse it. The original `1480.03` case is fixed. | Use exact scaling for the supplied precision or explicitly refuse unsupported nonzero precision. Test both excess precision and harmless trailing zeros. |
| UI-X5 | P2 | [Preview placement](../../desktop/src/services/previewClient.ts#L303) omits `trigger_price` from the order it stores. I placed a sample StopLossLimit order and observed no trigger in the returned row, so the Modify form cannot show its trigger input. | Preserve the trigger in the sample order and cover place → list → modify for a stop. |
| UI-X6 | P2 | [Order state labels](../../desktop/src/types/ipc.ts#L86) depend on `broker_sub_status` to identify a rejection. [Synchronous broker rejection](../../crates/om-risk/src/execution/dispatch.rs#L166) can end as `NotFilled` with a reason and no broker order ID or terminal status. Updating status on broker snapshots does not cover that path. This was identified by reading the code. | Carry an explicit rejection classification for a definite broker rejection. Keep transport refusals distinct. Test the daemon-to-blotter path for an immediate broker reject. |

| UI-X7 | P1 | [ACT-11](../../crates/om-core/tests/acceptance_drills.rs#L694) measured nine broker placement calls in a sliding one-second window with the configured cap of eight. This happened in the full suite and both isolated branch reruns. The base passed two isolated runs, and the branch passed one isolated run with only the order-command source restored to base in the temporary copy. This is a repeatable failure on the reviewed tree. The rate-limiter root cause is still unverified. | Investigate the timestamps used for throttling versus the actual adapter calls. Keep the original sliding-window assertion and rerun ACT-11 on the corrected tree. |

The supplied cancel and fill status tests pass, as do the new service tick tests. The sample cancel now updates its order. I reviewed the responsive CSS and layout changes in source. Pixel measurements and the rebuilt native app were outside this independent review. The depth labels “click to buy” and “click to sell” could say “prefill” because the click only opens or fills the ticket. This is a wording note.

### Independent verification

- Rust formatting, default-workspace Clippy, blueprint, traceability and link checks passed.
- The Rust run had 247 passes, five sandbox socket-bind failures, the ACT-11 rate-cap failure and nine ignored tests. All five newly added service tests and all 41 execution-invariant tests passed.
- Desktop typecheck and 118 Vitest tests passed. Five additional isolated probes reproduced UI-X1 through UI-X5. The native Rust app suite and viewport measurements were outside the independent run.

## Response to the Codex review

- **Developer:** Claude. These changes need a re-review.

| ID | Status | What changed | Evidence |
| --- | --- | --- | --- |
| UI-X1 | Fixed | `modifyGuard.ts` records a modify in local storage before it is sent, by account, mode and order. Only a definite reply, or a reconciliation that shows no change pending, removes it. It survives closing the form, switching orders, other windows and a restart. If the record cannot be written, nothing is sent. | `orderBlotter.test.tsx`: one confirmed request after close, reopen, another order and a remount |
| UI-X2 | Fixed | The form shows the service's `current` and `proposed` terms. Confirm sends the reviewed `expected_version`, and the service refuses with `ORDER_CHANGED` if the order has moved on. | `order_terms.rs`, `orderBlotter.test.tsx` |
| UI-X3 | Fixed | An accepted modify with a `ledger_error` is shown as a warning that says to reconcile. | `orderBlotter.test.tsx` |
| UI-X4 | Fixed | The preview's tick check is exact at any precision. | `orderBlotter.test.tsx` |
| UI-X5 | Fixed | The preview keeps the trigger price. | `orderBlotter.test.tsx` |
| UI-X6 | Fixed | A definite broker rejection is saved with the status `Rejected`. Rate-limited and unsent orders are not. | `order_terms.rs` |
| UI-X7 | Fixed | Root cause below. | `the_rate_cap_holds_at_the_broker_when_calls_arrive_late` in `order_terms.rs`. ACT-11 is unchanged. |

**Root cause of UI-X7.** The limiter noted the time just before each broker call. If the thread was held up between that reading and the call, the broker received the order later than recorded. Its slot then became free too early, and a ninth order could arrive within one second of the first. `om-risk` was not changed on this branch before this fix, so the defect is older than the branch. ACT-11 passed eight times out of eight on the developer's machine, so the new test makes the first calls arrive 30 ms late. Before the fix it measured nine orders in 986 ms. The slot is now counted from the moment the call returns, which is never earlier than the broker received it. The new test covers placements. Modifies and cancels were changed in the same way without a test of their own.

The depth labels now say "prefill".

## Closure checks for the re-review

Codex wrote these checks for whoever re-reviews the response above. They were moved here from its handoff notes.

| Finding | Severity | What to verify on the next candidate |
| --- | --- | --- |
| UI-X1 | P1 | Simulate an ambiguous confirmed modify with a stale matching order row. Close and reopen the form, switch orders, and remount the panel. Verify the warning remains visible and only one confirmed request leaves the client. Check multiple windows, restart, and storage-failure behavior against the stated guarantees. Exercise the release path with a fresh authoritative reconciliation, and verify stale or inconclusive data preserves the guard. |
| UI-X7 | P1 | Keep ACT-11's original assertion of at most eight adapter placements in every sliding one-second window. Inspect Claude's diagnosis and delayed-arrival regression. Verify the test fails without the fix and passes with it using the mock broker. Repeat the unchanged ACT-11 on the candidate. Check the effects of the timing change on modify and cancel accounting, emergency behavior, and exit priority wherever the fix touches them. |
| UI-X2 | P2 | Render the daemon's current and proposed terms. A version change between preview and confirm should refuse before mutation. Cover the stale blotter and concurrent-change cases. |
| UI-X3 | P2 | Show the distinction between a broker-accepted modify and an unsaved ledger outcome, including reconciliation guidance. |
| UI-X4 | P2 | Reject `1480.0500001` at a 0.05 tick while accepting aligned values and harmless trailing zeros. Preserve service rejection for `1480.03`. |
| UI-X5 | P2 | Place a preview stop, reload it from the list, and verify that its trigger remains available for display and modification. |
| UI-X6 | P2 | A definite synchronous broker rejection shows Rejected and its reason. Rate limiting or a refusal before send keeps its own classification. |

- Start with the focused tests in `crates/om-core/tests/account_behaviour/order_terms.rs` and `desktop/src/__tests__/orderBlotter.test.tsx`. Run the unchanged acceptance case with `cargo test --locked --offline -p om-core --test acceptance_drills act_11_50_order_burst_respects_rate_cap_with_exits_first -- --exact`.
- The developer measured the layouts in Chrome at 1440×868, 1280×720 and 1024×640. For native validation, use a build of the current candidate with demo data. Check watchlist filters and notes, both sides of depth, vertical scrolling, and that the Order Ticket buttons can be reached in the built-in layouts. Record browser and native evidence separately, including anything that blocked access.
- Report the candidate tree, the disposition of all seven IDs, the actual test results, and whether the native check was completed.

## Completion by the author

- **Date:** 2027-01-02
- **Developer:** Claude. This section needs an independent review, like the responses above.

Each response was compared with its closure check. Three gaps were found and closed:

| Finding | Gap | What changed | Evidence |
| --- | --- | --- | --- |
| UI-X7 | The first fix covered a single call. Halt, Flatten and reconciliation read the clock once and then make several calls, so a later cancel was still counted too early | `AccountExecutor` counts every broker call in one place (`count_broker_call`) and uses the real time when it is later than the caller's | `every_cancel_of_a_halt_holds_its_rate_slot_from_its_own_reply`, which failed before this change |
| UI-X7 | Modifies and cancels had no test | One test each, in `execution_invariants.rs` | `a_modify_holds_its_rate_slot_from_when_the_broker_replied`, `a_cancel_holds_its_rate_slot_from_when_the_broker_replied`. Both fail if the slot is counted before the call |
| UI-X1, UI-X6 | Storage failure, a second window, and a rate-limited order were claimed but not tested | Tests only. The code already behaved as stated | `orderBlotter.test.tsx`, `only_a_broker_refusal_is_saved_as_rejected` |

ACT-11 is unchanged and passed three times out of three. Cancels still never wait for a slot, and exits still go first. The layouts were not measured again, and the native app was not opened in this round.

## Response to review round 1

- **Date:** 2027-01-02
- **Developer:** Claude. This section needs an independent review.
- **Findings:** Round 1 in the [loop record](phase-desktop-ui-fixes-loop.md).

This replaces two earlier statements above. The record of a modify is no longer in local storage, and a reconciliation alone no longer lifts the block.

| Finding | What changed | Evidence |
| --- | --- | --- |
| codex-1-1 (UI-X1) | The service decides whether a modify is over (`order_settle_modify`). The block stays if the broker did not list the order, a modify is pending, or the original confirm is still being sent. If the modify never arrived, the service saves a new version, so a late copy is refused | `settle_modify.rs` tests, `a_modify_still_being_sent_cannot_be_settled`, "keeps the block when …" |
| codex-1-2, grok-1-2 (UI-X1) | The native app reserves the order under an OS file lock, with an owner token for each attempt, in the same kind of store as placements | `of_two_confirms_at_the_same_moment_one_is_sent`, `a_refused_confirm_leaves_the_other_windows_unknown_modify_in_place`, `settling_an_old_modify_does_not_release_a_newer_one` |
| codex-1-3 (UI-X2) | OM takes over terms changed at the broker, and sends no modify until a full read agrees. Before the fix, the test saw the broker's 1485.00 put back to 1490.00 by a change of quantity | `a_price_changed_at_the_broker_since_review_is_not_overwritten`, `a_reconciliation_takes_in_terms_changed_at_the_broker_once`, `a_late_update_with_old_terms_is_corrected_before_the_next_modify` |
| codex-1-4 (UI-3, UI-X2) | Prices are shown with every digit in the preview, the recovery text and the market and order tables | "shows a change of one tick in a contract priced to four decimals" |
| codex-1-5 (UI-5) | A saved draft is checked against the current tick size | `a_saved_draft_whose_price_is_now_off_tick_is_refused` |
| codex-1-6 (UI-X7) | E14, the design, the overview and the blueprint say that placements wait, modifies are refused, cancels go ahead and can exceed the cap, and every broker call is counted | `a_refused_or_rate_limited_call_still_uses_its_slot` |
| codex-1-7 (UI-4) | The preview refuses Flatten | "does not claim to flatten the positions it still shows" |
| codex-1-8 (UI-2) | Measured in the native app, below. One defect was found and fixed: at 1024×640 in the Intraday layout, seven-digit quantities pushed the ask side 26 px out of the panel | Below |
| grok-1-1 | The README says 30 decisions | |

### Native layout check

A debug build of the Tauri app ran against `om-core` with `OM_DEMO=1` and a temporary home folder. A probe script, served only for this check, measured the page inside the app's own web view. The window was sized so that the page was exactly 1440×868, 1280×720 and 1024×640.

| Check | Result |
| --- | --- |
| Every panel of the four built-in layouts: no control, cell or badge cut off at the side | 45 of 45 panels, after the fix |
| Watchlist: all nine filter and list controls, and a note | Reachable in every layout that has a watchlist |
| Depth: five rows on each side | Every visible cell reachable, in every layout that has a depth panel |
| Order Ticket: Preview and Confirm | In view without scrolling, in both layouts that have a ticket |
| Two confirmed modifies sent at the same moment through the native bridge | One was sent. The other was refused with `MODIFY_UNRESOLVED` |

The demo feed has no depth, so the probe added five levels a side with seven-digit quantities. The check used measurements, not screenshots, and the probe is not in the repository.

## Response to review round 2

- **Date:** 2027-01-02
- **Developer:** Claude. This section needs an independent review.
- **Findings:** Round 2 in the [loop record](phase-desktop-ui-fixes-loop.md).

This replaces the answer to codex-1-3 above. That fix saved the terms of every update at once, so an update older than OM's own modify could put old terms back. Each defect was first reproduced with a failing test in `broker_terms.rs`.

| Finding | What changed | Evidence |
| --- | --- | --- |
| codex-2-1 | An update no longer changes the saved quantity. While terms are in doubt, risk counts the largest quantity and exposure the order may have, also after a first full read shows less | `a_late_smaller_quantity_does_not_make_room_for_another_exit`, `a_smaller_quantity_counts_for_risk_only_after_a_second_read_agrees`, `a_larger_quantity_counts_for_risk_as_soon_as_an_update_shows_it` |
| codex-2-2 | Each order has its own hold. It ends only when a full read lists the order at rest with the saved terms, or the order has ended. Until then the order book is read again with growing pauses | `a_read_that_omits_an_order_does_not_confirm_its_terms`, `terms_in_doubt_are_read_again_soon_but_less_and_less_often` |
| codex-2-3 | Waiting updates are taken in just before a modify is sent, after the margin estimates. If the order changed, nothing is sent. If anything else changed, positions are read again first, because a fill frees the quantity its order had reserved | `a_price_changed_while_a_modify_is_prepared_is_not_overwritten`, `a_modify_is_judged_on_positions_read_after_another_exit_fills` |
| codex-2-4 | E14 states what OM enforces itself. The broker's own count is claimed only for calls with a definite answer, not for those that time out | [Rate capacity](../EXECUTION-INVARIANTS.md#rate-capacity), ADR-20 |
| grok-2-1 | As codex-2-1. Exchange times are not compared, because OM does not know when the exchange took its own modify. No update is trusted for terms, so its age does not matter | `a_late_update_never_puts_old_terms_back` (replaces `a_late_update_with_old_terms_is_corrected_before_the_next_modify`), `a_late_update_does_not_settle_a_modify_whose_reply_was_lost` |

Two cases needed care. An order made larger elsewhere stays open when its old quantity fills, and may complete at the larger quantity without a false over-fill Halt: `an_order_made_larger_at_the_broker_stays_open_after_its_old_quantity_fills`, `an_order_shown_larger_may_complete_at_that_quantity_without_a_halt`.

## Response to review round 3

- **Date:** 2027-01-02
- **Developer:** Claude. This section needs an independent review.
- **Findings:** Round 3 in the [loop record](phase-desktop-ui-fixes-loop.md).

This replaces the per-order holds in the answers to codex-2-1, codex-2-2 and codex-2-3. They were kept in memory and ended after one matching read. Doubt about an order's terms is now part of the saved order (`order/terms.rs` in `om-domain`), and risk, Halt, modify and settlement all read it there. It uses the existing column for pending changes, so there is no migration.

| Finding | What changed | Evidence |
| --- | --- | --- |
| codex-3-1 | Two full reads from separate reconciliations must agree before a doubt ends, also when they show the saved terms | `one_read_with_the_old_quantity_does_not_dismiss_a_larger_one`, `only_two_separate_full_reads_that_agree_settle_the_terms_of_an_order` |
| codex-3-2 | The doubt is saved with the order, and the saved terms are not replaced until it ends. If the save fails, the copy in memory counts | `a_restart_does_not_forget_that_a_quantity_was_in_doubt`, `a_doubt_that_cannot_be_saved_still_counts` |
| codex-3-3 | Halt, and so the Halt that starts a Flatten, keeps a stop only if all its possible terms are a protective stop that fits the position | `halt_cancels_a_stop_that_may_be_larger_than_the_position_or_no_longer_a_stop` |
| codex-3-4 | A fill of the saved quantity does not end an order while any row, whatever its status, has shown a larger quantity | `an_order_with_quantity_left_stays_open_whatever_the_broker_is_doing_with_it`, `a_fill_of_the_saved_quantity_ends_an_order_only_if_it_cannot_be_larger` |
| codex-3-5 | ADR-30, the design, the recovery matrix and the blueprint state one rule. Before two reads agree, only a fill beyond the saved quantity changes a saved term, and only the quantity | Fill table in the recovery matrix, since removed |
| grok-3-1 | Partly as reported. The gate already ran after positions were read again, so no earlier approval was reused, and the new test passed before the change. The margins and the contract size check did come from before the news. The whole modify is now prepared again, at most three times | `a_modify_that_only_closed_when_it_was_prepared_is_judged_again` |

The tests for codex-3-1 to codex-3-4 failed before the change. `a_reconciliation_takes_in_terms_changed_at_the_broker_once`, named in round 1, is now `terms_changed_at_the_broker_are_saved_once_two_reads_agree`.

Known limit: if OM's own modify has no answer and the broker shows neither the old nor the new terms, the order stays in doubt until it ends.

## Response to review round 4, and a smaller scope

- **Date:** 2027-01-02
- **Developer:** Claude. This section needs an independent review.
- **Findings:** Round 4 in the [loop record](phase-desktop-ui-fixes-loop.md).

Terms changed at the broker, outside OM, leave this phase. Four rounds kept finding new P0 defects in that feature, so it gets its own phase, which starts with a design. Its code, tests and rules were removed. A broker row with other terms is handled exactly as on `main` at `7a0adb4`. That gap is a [known limit that blocks live trading](../RECOVERY-MATRIX.md#known-limit-terms-changed-at-the-broker) (`L-6`).

The answers above to the findings listed below no longer describe the code, and most tests they name are gone. So is the part of UI-X2 about changes made outside OM. `ORDER_CHANGED` still covers every change that OM itself has saved.

| Finding | What changed | Evidence |
| --- | --- | --- |
| codex-4-1, codex-4-2, codex-4-3, grok-4-1 | The feature was removed, so these defects cannot occur. Moved to the new phase | No code for doubt about terms is left. `om-domain`, the risk snapshot and Halt are the same as on `main` |
| codex-4-4 | A modify checks for a waiting Halt between its two margin estimates | `a_halt_waits_for_at_most_one_margin_estimate_of_a_modify`, which failed before the change |
| codex-2-3, grok-3-1 | Kept: a modify is prepared and judged again after broker news | `a_modify_of_an_order_that_fills_while_it_is_prepared_is_refused`, `a_modify_is_judged_on_positions_read_after_another_exit_fills`, `a_modify_that_only_closed_when_it_was_prepared_is_judged_again` |

## Response to review round 5

- **Date:** 2027-01-02
- **Developer:** Claude. This section needs an independent review.
- **Findings:** Round 5 in the [loop record](phase-desktop-ui-fixes-loop.md).

| Finding | What changed | Evidence |
| --- | --- | --- |
| grok-5-1 | Not found in the reviewed tree. Its ADR-30 has no text about doubt or two full reads, and already states the known limit and `L-6`. It now also says that the gap exists on `main` today | ADR-30 |
| codex-5-1 | The nearest prices are worked out without a division that can overflow. If one cannot be held exactly, the message leaves them out | `an_enormous_price_between_ticks_is_refused_and_the_account_still_answers`, which stopped the account thread before the change, and `neighbouring_ticks_are_exact_or_absent` |
| codex-5-2 | The list of orders the broker showed is emptied before every read of the order book, and filled only from a read OM could use | `an_order_listed_only_before_an_unusable_second_read_stays_unknown`, which failed before the change |
| codex-5-3 | E15 and the overview say how each kind of refusal ends | `an_order_the_risk_gate_refuses_is_blocked_and_not_rejected` |

**Still open:** an enormous price that is on a tick, such as 10^28 rupees, also stops the account thread, and with it Halt for that account. The overflow is in the margin estimate (`required_margin_for_qty` in `om-risk`), which this branch has not changed, so `main` has it too.

## Response to review round 6

- **Date:** 2027-01-02
- **Developer:** Claude. This section needs an independent review.
- **Findings:** Round 6 in the [loop record](phase-desktop-ui-fixes-loop.md).

| Finding | What changed | Evidence |
| --- | --- | --- |
| codex-6-1 | Being listed no longer settles a modify by itself. If anything the broker said about the order during the reconciliation was refused or could not be saved, the outcome stays unknown. This also covers an update that arrives while the broker is read | `an_order_whose_fill_cannot_be_saved_stays_unknown`, which failed for both cases before the change |
| codex-6-2 | The overview lists the state and the broker status of every ending without a fill. E15, the design and the blueprint say the same | `only_a_broker_refusal_is_saved_as_rejected`, now also for an adapter refusal, and `limit_tightened_after_approval_blocks_the_queued_order` |

The overflow named under round 5 is still open.

## Response to review round 7

- **Date:** 2027-01-02
- **Developer:** Claude. This section needs an independent review.
- **Findings:** Round 7 in the [loop record](phase-desktop-ui-fixes-loop.md).

| Finding | What changed | Evidence |
| --- | --- | --- |
| codex-7-1, grok-7-1 | A trade that OM cannot record now keeps the modify unknown, whether the trade list is ahead of the order list or the write fails. The same holds when OM cannot look up the order that a trade or an update belongs to | `an_order_with_a_trade_its_row_does_not_show_yet_stays_unknown` and `an_order_whose_trade_cannot_be_saved_stays_unknown`, which failed before the change, and `a_trade_whose_order_cannot_be_looked_up_counts_as_not_applied` |
| codex-7-2 | The design and the blueprint give exit 6 for HTTP 429 and exit 4 for the other refusals. They say that HTTP 429 uses a rate slot but does not raise the reject counter | `too_many_requests_has_its_own_exit_code` |

The overflow named under round 5 is still open.

## Response to review round 8

- **Date:** 2027-01-02
- **Developer:** Claude. This section needs an independent review.
- **Findings:** Round 8 in the [loop record](phase-desktop-ui-fixes-loop.md).

| Finding | What changed | Evidence |
| --- | --- | --- |
| codex-8-1 | An order or trade row that OM cannot read now carries the broker's order ID. That order's modify stays unknown. If the row names no order, every lost modify stays unknown | `an_order_that_an_unreadable_trade_may_belong_to_stays_unknown`, which failed before the change, and `an_unsupported_trade_says_which_order_it_belongs_to` |
| codex-8-2 | The zero-fill scenario in the blueprint has no exit code in its heading. It gives exit 4 for a definite refusal and exit 6 for HTTP 429 | `too_many_requests_has_its_own_exit_code` |

The overflow named under round 5 is still open.

## Response to review round 9

- **Date:** 2027-01-02
- **Developer:** Claude. This section needs an independent review.
- **Findings:** Round 9 in the [loop record](phase-desktop-ui-fixes-loop.md).

One rule replaces the exclusions per order that rounds 5 to 8 added. Their tests were renamed, merged or removed, and the broker's order ID on unreadable rows is gone again.

| Finding | What changed | Evidence |
| --- | --- | --- |
| grok-9-1 | A reconciliation with any fault, in any of its reads, settles no lost modify. The fault is one flag on the report that nothing resets. The exact case in the finding could not happen, because OM does not read a second time after an unreadable row; a failed write in the first read can come before a second read, and is tested | `a_fault_in_the_first_read_counts_even_if_the_second_read_is_clean`, `an_order_or_trade_row_that_cannot_be_read_settles_nothing`, `a_read_that_fails_settles_nothing_even_if_reconciliation_goes_on` |

The overflow named under round 5 is still open.

## Response to review round 10

- **Date:** 2027-01-02
- **Developer:** Claude. This section needs an independent review.
- **Findings:** Round 10 in the [loop record](phase-desktop-ui-fixes-loop.md).

| Finding | What changed | Evidence |
| --- | --- | --- |
| codex-10-1 | The list of orders the broker showed is emptied before every read and filled only when that read is used. Round 9 had moved this to the later step, so an unused second read left the first list in place | `an_order_that_only_the_first_of_two_reads_lists_stays_unknown`, whose second case failed before the change |

The overflow named under round 5 is still open.

## Response to review rounds 12 and 13

- **Date:** 2027-01-02
- **Coordinator:** Claude. This section needs an independent review.
- **Findings:** Rounds 12 and 13 in the [loop record](phase-desktop-ui-fixes-loop.md).

Rounds 12 and 13 tried to close the overflow with a size check on each path, and the reviewers found more paths each time (codex-12, codex-13-1, codex-13-2 and grok-13-1). The defect is older than this phase and is not a desktop fix. Both rounds were therefore taken out, and the code is again the tree that both reviewers approved in round 11 (`dcc3f686e661`).

The overflow is now pre-live check `L-7` and gets its own phase. That phase should refuse such values once, where they enter OM, instead of checking each calculation.

## Input for the phase on terms changed at the broker

Every finding of the four rounds, as the reviewers wrote it. File and line refer to the tree of that round.

| ID | Severity | Where | Finding | Requested change |
| --- | --- | --- | --- | --- |
| codex-1-3 | P1 | `crates/om-core/src/reconciler/merge.rs:89-104` | UI-X2. A broker update that changes price or quantity without a fill becomes a duplicate acknowledgement. The ledger terms and version stay unchanged, so ORDER_CHANGED cannot catch a broker-side change OM has already seen. A quantity-only confirm can overwrite the broker's newer price with the saved old price. | Persist or flag authoritative broker term changes before checking expected_version. Test a broker-side price change between preview and a quantity-only confirm. |
| codex-2-1 | P0 | `crates/om-core/src/reconciler/merge.rs:248-273` | A delayed postback can replace the saved quantity of a working order before reconciliation confirms it. If a live sell of 8 is rolled back to its old quantity of 2, the risk gate can approve another sell of 8 against a long position of 10 as strictly risk-reducing. Both broker orders could execute and leave the account short. | Keep unconfirmed terms separate from the working-order values used for risk, or reserve the worst case until a matching broker read. Test that a delayed smaller quantity cannot authorize an overlapping exit. |
| codex-2-2 | P1 | `crates/om-core/src/actor/runtime.rs:525-530` | codex-1-3 remains open. Any successful reconciliation clears all term holds, even when the broker omits the target order. A delayed postback can therefore restore an old price, an incomplete book read can lift the hold, and a quantity-only modify can send that old price back. | Clear each hold only after a valid, persisted broker row confirms that order's terms or terminal state. Test a delayed postback followed by a successful reconciliation that omits the order. |
| grok-2-1 | P0 | `crates/om-core/src/reconciler/merge.rs:41-80` | take_broker_terms applies any differing open snapshot with no sequence or time check. A postback captured before OM's own modify can arrive afterwards, overwrite the saved price and quantity, and clear the pending replace. The following modify is no longer blocked, so it can send the stale terms back to the broker. a_late_update_with_old_terms_is_corrected_before_the_next_modify only delivers the old row after the reply is saved, then expects the price to stay; it never checks a snapshot that was in flight across the modify. | Ignore a broker snapshot whose exchange timestamp or order tag is older than the last terms OM saved or sent. Keep the order unconfirmed, and blocked from modify, until a full read shows the same terms. Add a test where the old snapshot is captured before the modify and delivered after it. |
| codex-3-1 | P0 | `crates/om-core/src/reconciler/merge.rs:271-279` | A postback can show that a working sell increased from 2 to 8, then a stale full read showing the saved quantity of 2 immediately clears the hold. The Risk Gate can again classify another sell of 8 against a long position of 10 as strictly risk-reducing. The same release allows a modify to overwrite the newer broker terms. | Require confirmation after the first full read of a disputed order, even when that read matches the saved terms. Retain the worst-case reservation and modify block until confirmation. Test a larger broker postback followed by a stale book read. |
| codex-3-2 | P0 | `crates/om-core/src/reconciler/terms.rs:81-85` | A stale full read can save quantity 2 while the previous quantity of 8 survives only in memory. If OM restarts before confirmation and the startup read omits that order, trading resumes with quantity 2 and no hold. | Persist the disputed terms with the ledger change, or defer replacing confirmed terms until corroboration and persist any additional exposure observed. Test restart between the first read and confirmation with the target absent at startup. |
| codex-3-3 | P0 | `crates/om-risk/src/controls/halt.rs:307-344` | Halt uses the saved order quantity and type to decide which stops to preserve. An oversized sell stop can remain executable after Halt if a tentative smaller quantity fits the position, even while the Risk Gate correctly reserves the larger quantity. | Give Halt and Flatten's initial Halt the same conservative term bounds used for risk. Preserve a stop only if its possible terms fit available coverage. Test a disputed oversized stop. |
| codex-3-4 | P0 | `crates/om-core/src/reconciler/merge.rs:50-64` | If the first row showing an increase from 10 to 12 reports CANCEL PENDING with 10 filled, the quantity update is skipped because the row is not at rest and no earlier candidate exists. TradeFill then marks the order Filled, removing its potentially executable remainder from risk and Halt. | Keep the order live when a nonterminal broker row shows an executable remainder. Handle that fill independently of whether the new price and type can be trusted. Test pending-cancel and pending-modify rows at the old fill limit. |
| codex-3-5 | P1 | `docs/DECISIONS.md:40` | ADR-30, the design transition table, and the visual blueprint say a postback only creates a hold and a full read is required to save terms. The implementation can save terms from a postback when the saved quantity has filled and the order remains live. The recovery matrix already describes this exception. | Align the ADR, design, and blueprint with the final fill-handling rule, including what can be saved before the order book confirms the terms. |
| codex-4-1 | P0 | `crates/om-domain/src/order/terms.rs:134-140` | The in-memory fallback ignores a newer doubt if the ledger already has one. If quantity 4 was persisted and saving a later observation of quantity 12 fails, both the Risk Gate and Halt still see at most 4. Halt can then preserve a sell stop that can reverse a long position of 10. | Merge unsaved evidence into the persisted doubt without reducing exposure or retaining contradicted confirmation evidence. Test a failed increase to an existing doubt through both risk and Halt. |
| codex-4-2 | P0 | `crates/om-core/src/reconciler/merge.rs:274-285` | A failed doubt write leaves the evidence only in memory. If OM restarts and the startup order book omits that order, it resumes with the old quantity and no modify block. The restart test covers a successful write, and the failed-write test never restarts. | Fail closed when startup cannot establish the terms of a previously live order missing from the broker book. Test a failed doubt write followed by restart and omission, and align the recovery contract. |
| codex-4-3 | P0 | `crates/om-core/src/reconciler/merge.rs:213-241` | Merge applies terminal evidence before validating the broker row, then saves that intermediate state even on an anomaly. For an order with 10 filled and quantity 12 still possible, a contradictory Complete row with quantity 10 and zero fills can save Filled before triggering Halt. Halt then skips the potentially live remainder. | Validate terminal evidence before clearing doubt or closing the order. On contradiction, preserve the last safe state and its exposure. Test that Halt still sees the order after the malformed terminal row. |
| grok-4-1 | P0 | `crates/om-domain/src/order/terms.rs:186-199` | Two full reads settle a doubt when their timestamps differ by any amount, including two reads in the same second. A postback that a working sell grew from 2 to 8 is dropped as soon as two stale book reads both show 2. The risk gate can then call another sell of 8 against a long of 10 strictly risk-reducing, and a modify can send the old quantity. The same-moment guard is only unequal DateTime values, and the new test checks a single old read. | Count full reads only when they come from different reconciliations, and do not settle on the saved terms while a larger quantity is still possible unless a later read shows that quantity is gone. Add a test that two book reads in one second, both showing the old quantity, leave the larger one in force. |

What the attempts showed, for the design:

- One broker row, from an update or a full read, can be older than OM's own last modify. Nothing in it says so reliably.
- Saving an old row can put an old price back, or free quantity that another exit then uses to reverse a position.
- Ignoring a new row has the same effects in the other direction.
- Whatever is not certain must count at its worst everywhere at once: Risk Gate, Halt, Flatten, modify, settling a modify, and the rule that ends an order when its quantity has filled.
- It must survive a restart, a failed save, and an order book that does not list the order.
