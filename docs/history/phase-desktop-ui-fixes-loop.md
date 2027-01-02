# Review record: desktop-ui-fixes

Finish the desktop UI fixes. Most of the code is already written and uncommitted in this working tree, so read 'git diff' and the untracked files first. docs/history/2027-01-02-desktop-ui-review.md holds the original findings (UI-1 to UI-5, UI-X1 to UI-X7), the responses and the closure checks. Confirm each response against its closure check and complete anything missing. Add tests that modifies and cancels count against the order rate cap from when the broker call returns, as placements already do; only placements are tested today. Keep ACT-11 unchanged. Bring every document into line with the new behaviour: expected_version and ORDER_CHANGED, PRICE_NOT_ON_TICK, when a rate slot is counted, the Rejected status, and the guard for a modify whose outcome is unknown.

The review loop writes this file. AI models made these changes and reviews.

## Round 1

- **Tree:** `84d7fdfe4686f4130dd7bdfe5faf83c6d358eb1a`
- **Written by:** claude
- **codex:** CHANGES_REQUESTED. Modify recovery, reviewed terms, draft tick validation, and rate-cap documentation still need changes. ACT-11 is unchanged and the new modify and cancel timing tests are present. This read-only review relied on the supplied test and Chrome results, and native layout verification remains open.
- **grok:** APPROVED. The closure checks hold: tick refusal, reviewed modifies, the unknown-outcome guard, final broker status, and rate slots counted from the broker reply for placements, modifies, cancels, and Halt. Two non-blocking defects remain.
- **Author's note:** UI-1: done. The broker's final status is saved and shown in words with the reason. Tests: a_cancelled_order_keeps_the_brokers_final_status, a_filled_order_keeps_the_brokers_final_status, 'shows a cancelled order as cancelled, with the reason'.
- **Author's note:** UI-2: done in the existing code; there is no automated test. The developer's earlier Chrome measurements stand. I did not measure the layouts again or open the native app.
- **Author's note:** UI-3: done. Modify form with preview first. Test: 'previews a modify, then sends only the previewed change'.
- **Author's note:** UI-4: done. The browser preview cancels and modifies its sample orders and refuses what it cannot do. Tests: 'cancels and modifies the orders it lists', 'refuses what it cannot do instead of reporting success'.
- **Author's note:** UI-5: done. The service refuses prices between ticks with PRICE_NOT_ON_TICK. Tests: a_price_between_ticks_is_refused_in_preview_and_on_confirm, a_trigger_price_between_ticks_is_refused, a_modify_to_a_price_between_ticks_leaves_the_order_as_it_was.
- **Author's note:** UI-X1: done. I added the two missing tests, 'sends nothing when the change cannot be recorded first' and 'blocks a modify that another window has sent without a known outcome'. Existing tests: 'sends a modify once when its reply is lost, however the form is reopened', 'lifts the block only when a reconciliation shows no change pending'.
- **Author's note:** UI-X2: done. Tests: a_modify_of_an_order_that_changed_since_review_is_refused, 'previews the terms the service holds, not the ones last listed', 'withdraws a preview when the order changes after it'.
- **Author's note:** UI-X3: done. Test: 'warns when the broker accepted a modify that OM could not save'.
- **Author's note:** UI-X4: done. Test: 'checks tick sizes exactly'.
- **Author's note:** UI-X5: done. Test: 'keeps the trigger price of a stop order'.
- **Author's note:** UI-X6: done. I added the check that a rate-limited order is not marked Rejected. Tests: only_a_broker_refusal_is_saved_as_rejected, an_order_the_broker_refuses_at_once_is_marked_rejected.
- **Author's note:** UI-X7: done, with a further fix for runs of calls made after one clock reading. New tests: a_modify_holds_its_rate_slot_from_when_the_broker_replied, a_cancel_holds_its_rate_slot_from_when_the_broker_replied, every_cancel_of_a_halt_holds_its_rate_slot_from_its_own_reply. The Halt test failed before this fix, and all three fail if the slot is counted before the call. ACT-11 is unchanged and passed three isolated runs and the full om-core run.

| ID | Severity | Where | Finding | Requested change |
| --- | --- | --- | --- | --- |
| codex codex-1-1 | P1 | `desktop/src/components/panels/ModifyOrderForm.tsx:148-169` | UI-X1. A successful account reconciliation can omit the target broker order and leave its ledger row unchanged. The form treats that stale row with no pending replace as proof of resolution and clears the guard. A second window can also do this while the original confirm is still in flight. | Require an authoritative outcome for the specific modify before clearing its guard. Keep the guard when the target was absent, the row is unchanged, or the original confirm is in flight. Test these cases. |
| codex codex-1-2 | P1 | `desktop/src/services/modifyGuard.ts:42-56` | UI-X1. The local-storage check and write are separate operations. Two windows can both acquire the same order, and either reply can clear the other's unresolved record. The test injects an existing record and misses concurrent acquisition. | Use an atomic, durable reservation scoped to account, mode and order, with a unique owner token for release. Reuse the native placement reservation pattern and test competing confirms. |
| codex codex-1-3 | P1 | `crates/om-core/src/reconciler/merge.rs:89-104` | UI-X2. A broker update that changes price or quantity without a fill becomes a duplicate acknowledgement. The ledger terms and version stay unchanged, so ORDER_CHANGED cannot catch a broker-side change OM has already seen. A quantity-only confirm can overwrite the broker's newer price with the saved old price. | Persist or flag authoritative broker term changes before checking expected_version. Test a broker-side price change between preview and a quantity-only confirm. |
| codex codex-1-4 | P1 | `desktop/src/components/panels/ModifyOrderForm.tsx:250-257` | UI-3 and UI-X2. The modify preview truncates limit and trigger prices to two decimals. A valid CDS change from 83.1225 to 83.1250 appears as an unchanged ₹83.12, although Confirm sends the new price. | Preserve the full decimal precision of reviewed prices in the preview and recovery summary. Add a test using adjacent CDS ticks. |
| codex codex-1-5 | P1 | `crates/om-core/src/actor/commands/orders.rs:178-226` | UI-5. Confirming a saved warning draft bypasses the tick check. A draft saved before this change or before an instrument's tick size changed can still pass preview and reach the broker with an off-tick price. | Apply the current tick check to saved draft terms before preview or confirmation. Test both paths with a draft whose price is now off tick. |
| codex codex-1-6 | P1 | `docs/EXECUTION-INVARIANTS.md:41-41` | E14 claims the caps hold for all broker mutations, but cancels bypass admission and can exceed them, as the same page explains below. DESIGN.md also says refused orders use no slot, although a broker refusal or HTTP 429 still consumes capacity. | Align the invariant, design, architecture summary and visual blueprint. State when placement and modify admission waits, when cancels bypass it, and that every attempted adapter mutation is counted on return. |
| codex codex-1-7 | P2 | `desktop/src/services/previewClient.ts:452-454` | UI-4. The preview reports a successful Flatten with zero legs while its sample Positions still show a nonzero INFY position. The unsupported-command test covers logout and misses this false success. | Return PREVIEW_UNSUPPORTED for Flatten until the preview can model its effects, and cover the nonzero sample position in the test. |
| codex codex-1-8 | P2 | `docs/history/2027-01-02-desktop-ui-review.md:89-91` | UI-2. The reported Chrome measurements cover the browser preview. The native demo viewport check in the closure record is still outstanding. | Verify watchlist filters and notes, both sides of depth, and ticket button reachability in the native demo at the recorded viewport sizes. |
| grok grok-1-1 | P2 | `README.md:81` | The same sentence lists ADR-01..30 and then says the blueprint has 29 architecture decisions. docs/design-visual.html counts 30, which matches ADR-30. | Say 30 architecture decisions in that sentence. |
| grok grok-1-2 | P2 | `desktop/src/components/panels/ModifyOrderForm.tsx:127-131` | holdModify in modifyGuard.ts checks local storage and then writes it, with no cross-window atomicity. Two confirms of the same order can both pass. The actor still serializes them, so the second is refused while a replace is pending. That refusal is not exit 7, and releaseModify deletes the key the first window kept after an unknown reply. The warning and the block disappear, and the form no longer steers the operator to reconcile. | Store a per-attempt token and release only when that token is still the stored value. Keep the other window's unknown-outcome record in place. |

## Round 2

- **Tree:** `4af87846ead009b30d0585609ba954a69e161868`
- **Written by:** claude
- **codex:** CHANGES_REQUESTED. A delayed broker update can understate live exposure, and two modify paths can still send stale terms. ACT-11 is unchanged and the modify and cancel timing tests are present. Test and native layout results are from the supplied verification.
- **grok:** CHANGES_REQUESTED. The desktop reservation and the tick, price, and rate-cap fixes hold. A broker snapshot can still replace a newer OM modify with older terms, and the next modify is then allowed.
- **Author's note:** codex-1-1: Fixed. order_settle_modify decides whether an unknown modify is over, and withdraws one that never arrived. Tests: account_behaviour/settle_modify.rs (6 tests), a_modify_still_being_sent_cannot_be_settled, and the orderBlotter tests named 'keeps the block when ...'.
- **Author's note:** codex-1-2: Fixed. The native app reserves each modify under a file lock with an owner token. Tests: of_two_confirms_at_the_same_moment_one_is_sent, a_refused_confirm_leaves_the_other_windows_unknown_modify_in_place. In the native demo, two simultaneous confirms gave one send and one MODIFY_UNRESOLVED.
- **Author's note:** codex-1-3: Fixed. Reconciliation takes in changed broker terms, and a modify waits until they are confirmed. Tests: a_price_changed_at_the_broker_since_review_is_not_overwritten, a_reconciliation_takes_in_terms_changed_at_the_broker_once, a_late_update_with_old_terms_is_corrected_before_the_next_modify.
- **Author's note:** codex-1-4: Fixed. Prices keep every decimal place in the review. Test: 'shows a change of one tick in a contract priced to four decimals'.
- **Author's note:** codex-1-5: Fixed. Confirming a saved draft checks the tick again. Test: a_saved_draft_whose_price_is_now_off_tick_is_refused.
- **Author's note:** codex-1-6: Fixed in the documents, which now say when a rate slot is counted, including for refused calls. Test: a_refused_or_rate_limited_call_still_uses_its_slot.
- **Author's note:** codex-1-7: Fixed. The preview refuses Flatten. Test: 'does not claim to flatten the positions it still shows'.
- **Author's note:** codex-1-8: Fixed. Checked in the native demo app at 1440x868, 1280x720 and 1024x640: all 45 panel checks were clean after the depth fix. The result is in the review record. This was a manual check, so no automated test covers it.
- **Author's note:** grok-1-1: Fixed. README now gives the right number of decisions and describes reviewed modifies. Documentation only, so no test.
- **Author's note:** grok-1-2: Fixed with codex-1-2. Settling an old modify cannot release a newer one. Test: settling_an_old_modify_does_not_release_a_newer_one.

| ID | Severity | Where | Finding | Requested change |
| --- | --- | --- | --- | --- |
| codex codex-2-1 | P0 | `crates/om-core/src/reconciler/merge.rs:248-273` | A delayed postback can replace the saved quantity of a working order before reconciliation confirms it. If a live sell of 8 is rolled back to its old quantity of 2, the risk gate can approve another sell of 8 against a long position of 10 as strictly risk-reducing. Both broker orders could execute and leave the account short. | Keep unconfirmed terms separate from the working-order values used for risk, or reserve the worst case until a matching broker read. Test that a delayed smaller quantity cannot authorize an overlapping exit. |
| codex codex-2-2 | P1 | `crates/om-core/src/actor/runtime.rs:525-530` | codex-1-3 remains open. Any successful reconciliation clears all term holds, even when the broker omits the target order. A delayed postback can therefore restore an old price, an incomplete book read can lift the hold, and a quantity-only modify can send that old price back. | Clear each hold only after a valid, persisted broker row confirms that order's terms or terminal state. Test a delayed postback followed by a successful reconciliation that omits the order. |
| codex codex-2-3 | P1 | `crates/om-core/src/actor/commands/orders.rs:237-329` | Modify checks the version before refreshing positions and estimating margins. A broker update that arrives during those reads stays queued while the executor sends the previously captured terms, so the confirm can overwrite a price change already received by OM. | Drain pending broker updates and recheck the version and term hold immediately before submitting the modify. If the row changed during preparation, refuse and require a fresh preview. Test an update arriving during a broker read. |
| codex codex-2-4 | P1 | `docs/EXECUTION-INVARIANTS.md:41` | E14 says an adapter call never returns before the broker receives the request. An ambiguous transport timeout provides no broker receipt time, so counting the slot on return does not prove the stated broker-side cap for that case. | Describe the enforced local admission and accounting rule, including timeouts, and qualify the broker-side guarantee in the invariant and linked design explanations. |
| grok grok-2-1 | P0 | `crates/om-core/src/reconciler/merge.rs:41-80` | take_broker_terms applies any differing open snapshot with no sequence or time check. A postback captured before OM's own modify can arrive afterwards, overwrite the saved price and quantity, and clear the pending replace. The following modify is no longer blocked, so it can send the stale terms back to the broker. a_late_update_with_old_terms_is_corrected_before_the_next_modify only delivers the old row after the reply is saved, then expects the price to stay; it never checks a snapshot that was in flight across the modify. | Ignore a broker snapshot whose exchange timestamp or order tag is older than the last terms OM saved or sent. Keep the order unconfirmed, and blocked from modify, until a full read shows the same terms. Add a test where the old snapshot is captured before the modify and delivered after it. |

## Round 3

- **Tree:** `de6d2a158b380d010722288f2f71f567f43150f8`
- **Written by:** claude
- **codex:** CHANGES_REQUESTED. The late-update check before modify and the rate-timeout documentation are fixed. Term uncertainty can still be lost during reconciliation or restart, bypassed by Halt, or mistaken for a completed order. ACT-11 is unchanged and the modify and cancel timing tests remain present.
- **grok:** CHANGES_REQUESTED. The term-hold and late-update fixes hold, but a modify can still be approved on positions from before a fill that arrives while those positions are being read. The new test does not catch it, because that modify is already not risk-reducing on the old book.
- **Author's note:** codex-2-1: Fixed. A late smaller quantity no longer frees room for another exit. Tests: a_late_smaller_quantity_does_not_make_room_for_another_exit, a_smaller_quantity_counts_for_risk_only_after_a_second_read_agrees, a_larger_quantity_counts_for_risk_as_soon_as_an_update_shows_it.
- **Author's note:** codex-2-2: Fixed. Each order has its own hold, which ends only when a full read lists it with the saved terms and any change was saved, or when the order has ended. Tests: a_read_that_omits_an_order_does_not_confirm_its_terms, terms_in_doubt_are_read_again_soon_but_less_and_less_often.
- **Author's note:** codex-2-3: Fixed. Waiting updates are taken in and the order is checked again just before the modify is sent, after the margin estimates. Tests: a_price_changed_while_a_modify_is_prepared_is_not_overwritten, a_modify_is_judged_on_positions_read_after_another_exit_fills.
- **Author's note:** codex-2-4: Fixed in E14, the rate capacity section, ADR-20, the design, the overview, the blueprint and the code comment. They now say that a call that timed out may reach the broker later. Documentation only, so no new test.
- **Author's note:** grok-2-1: Fixed with codex-2-1, by not trusting updates for terms rather than comparing times. Tests: a_late_update_never_puts_old_terms_back, which captures the row before the modify and delivers it after, and a_late_update_does_not_settle_a_modify_whose_reply_was_lost. The second already passed before the fix, so it only guards against a regression.

| ID | Severity | Where | Finding | Requested change |
| --- | --- | --- | --- | --- |
| codex codex-3-1 | P0 | `crates/om-core/src/reconciler/merge.rs:271-279` | A postback can show that a working sell increased from 2 to 8, then a stale full read showing the saved quantity of 2 immediately clears the hold. The Risk Gate can again classify another sell of 8 against a long position of 10 as strictly risk-reducing. The same release allows a modify to overwrite the newer broker terms. | Require confirmation after the first full read of a disputed order, even when that read matches the saved terms. Retain the worst-case reservation and modify block until confirmation. Test a larger broker postback followed by a stale book read. |
| codex codex-3-2 | P0 | `crates/om-core/src/reconciler/terms.rs:81-85` | A stale full read can save quantity 2 while the previous quantity of 8 survives only in memory. If OM restarts before confirmation and the startup read omits that order, trading resumes with quantity 2 and no hold. | Persist the disputed terms with the ledger change, or defer replacing confirmed terms until corroboration and persist any additional exposure observed. Test restart between the first read and confirmation with the target absent at startup. |
| codex codex-3-3 | P0 | `crates/om-risk/src/controls/halt.rs:307-344` | Halt uses the saved order quantity and type to decide which stops to preserve. An oversized sell stop can remain executable after Halt if a tentative smaller quantity fits the position, even while the Risk Gate correctly reserves the larger quantity. | Give Halt and Flatten's initial Halt the same conservative term bounds used for risk. Preserve a stop only if its possible terms fit available coverage. Test a disputed oversized stop. |
| codex codex-3-4 | P0 | `crates/om-core/src/reconciler/merge.rs:50-64` | If the first row showing an increase from 10 to 12 reports CANCEL PENDING with 10 filled, the quantity update is skipped because the row is not at rest and no earlier candidate exists. TradeFill then marks the order Filled, removing its potentially executable remainder from risk and Halt. | Keep the order live when a nonterminal broker row shows an executable remainder. Handle that fill independently of whether the new price and type can be trusted. Test pending-cancel and pending-modify rows at the old fill limit. |
| codex codex-3-5 | P1 | `docs/DECISIONS.md:40` | ADR-30, the design transition table, and the visual blueprint say a postback only creates a hold and a full read is required to save terms. The implementation can save terms from a postback when the saved quantity has filled and the order remains live. The recovery matrix already describes this exception. | Align the ADR, design, and blueprint with the final fill-handling rule, including what can be saved before the order book confirms the terms. |
| grok grok-3-1 | P0 | `crates/om-core/src/actor/commands/orders.rs:384-401` | take_in_news_before_modify re-reads positions after a fill, then submits the approval already built from the earlier read. A long of 10 with a resting sell of 2 can be raised to 8 while another sell of 8 fills during that read. The saved approval is strictly risk-reducing against the old long; the account is left short if both orders execute. a_modify_is_judged_on_positions_read_after_another_exit_fills uses a book that is already not risk-reducing before the fill, so it passes either way. | After absorbing news, build the replace and run the risk gate again on the positions just read. Send only that approval. Cover a modify that is risk-reducing before the other exit fills and is not risk-reducing after. |

## Round 4

- **Tree:** `9e3179d64b87e270a79b8c6cdedddef6c3f50be3`
- **Written by:** claude
- **codex:** CHANGES_REQUESTED. The two-read confirmation rule and modify recheck address the reported cases. Failed writes and contradictory broker rows can still remove executable quantity from risk checks or Halt. ACT-11 is unchanged, and the modify and cancel timing tests remain present.
- **grok:** CHANGES_REQUESTED. The earlier term, halt, fill and modify-rebuild fixes hold. Two full reads can still agree in one second and dismiss a larger quantity that a postback just showed, so the risk gate can treat another sell as only closing.
- **Author's note:** codex-3-1: Fixed. One read that matches the saved terms no longer ends a doubt; two separate full reads must agree, and the worst case and the modify block stay until then. Tests: one_read_with_the_old_quantity_does_not_dismiss_a_larger_one, only_two_separate_full_reads_that_agree_settle_the_terms_of_an_order.
- **Author's note:** codex-3-2: Fixed. The doubt is saved with the order, and confirmed terms are not replaced until it ends. Tests: a_restart_does_not_forget_that_a_quantity_was_in_doubt, a_doubt_that_cannot_be_saved_still_counts.
- **Author's note:** codex-3-3: Fixed. Halt, including the one that starts a Flatten, keeps a stop only if it is protective and fits the position under all of its possible terms. Test: halt_cancels_a_stop_that_may_be_larger_than_the_position_or_no_longer_a_stop.
- **Author's note:** codex-3-4: Fixed. An order stays open while any row, including CANCEL PENDING and MODIFY PENDING, has shown a larger quantity. Tests: an_order_with_quantity_left_stays_open_whatever_the_broker_is_doing_with_it, a_fill_of_the_saved_quantity_ends_an_order_only_if_it_cannot_be_larger.
- **Author's note:** codex-3-5: Fixed. ADR-30, the design transition table and diagram, the recovery matrix and the blueprint now state one fill rule, including what may be saved before the order book confirms. Documents only; the fill tests above cover the behaviour.
- **Author's note:** grok-3-1: Partly as reported. The risk gate already ran on the positions read again, so no earlier approval was reused, and the new test passed on the old code. The margins and contract size check did come from before the news, so the whole modify is now rebuilt and judged again. The test fails if the second read is removed. Test: a_modify_that_only_closed_when_it_was_prepared_is_judged_again.

| ID | Severity | Where | Finding | Requested change |
| --- | --- | --- | --- | --- |
| codex codex-4-1 | P0 | `crates/om-domain/src/order/terms.rs:134-140` | The in-memory fallback ignores a newer doubt if the ledger already has one. If quantity 4 was persisted and saving a later observation of quantity 12 fails, both the Risk Gate and Halt still see at most 4. Halt can then preserve a sell stop that can reverse a long position of 10. | Merge unsaved evidence into the persisted doubt without reducing exposure or retaining contradicted confirmation evidence. Test a failed increase to an existing doubt through both risk and Halt. |
| codex codex-4-2 | P0 | `crates/om-core/src/reconciler/merge.rs:274-285` | A failed doubt write leaves the evidence only in memory. If OM restarts and the startup order book omits that order, it resumes with the old quantity and no modify block. The restart test covers a successful write, and the failed-write test never restarts. | Fail closed when startup cannot establish the terms of a previously live order missing from the broker book. Test a failed doubt write followed by restart and omission, and align the recovery contract. |
| codex codex-4-3 | P0 | `crates/om-core/src/reconciler/merge.rs:213-241` | Merge applies terminal evidence before validating the broker row, then saves that intermediate state even on an anomaly. For an order with 10 filled and quantity 12 still possible, a contradictory Complete row with quantity 10 and zero fills can save Filled before triggering Halt. Halt then skips the potentially live remainder. | Validate terminal evidence before clearing doubt or closing the order. On contradiction, preserve the last safe state and its exposure. Test that Halt still sees the order after the malformed terminal row. |
| codex codex-4-4 | P1 | `crates/om-core/src/actor/commands/orders.rs:397-411` | Modify can perform two consecutive broker margin reads without checking for a waiting Halt between them. A Halt queued during the first estimate must also wait for the second, contrary to ADR-24 and the account-thread rule. | Check for a waiting Halt between the new and existing margin estimates. Test that a Halt queued during the first estimate prevents the second call. |
| grok grok-4-1 | P0 | `crates/om-domain/src/order/terms.rs:186-199` | Two full reads settle a doubt when their timestamps differ by any amount, including two reads in the same second. A postback that a working sell grew from 2 to 8 is dropped as soon as two stale book reads both show 2. The risk gate can then call another sell of 8 against a long of 10 strictly risk-reducing, and a modify can send the old quantity. The same-moment guard is only unequal DateTime values, and the new test checks a single old read. | Count full reads only when they come from different reconciliations, and do not settle on the saved terms while a larger quantity is still possible unless a later read shows that quantity is gone. Add a test that two book reads in one second, both showing the old quantity, leave the larger one in force. |

## Round 5

- **Tree:** `17870562ac27b892e53b0638086c1f89cea55c0a`
- **Written by:** claude
- **grok:** CHANGES_REQUESTED. The broker-terms feature is gone and the kept modify path checks for Halt between its two margin reads. ADR-30 still describes the removed doubt, two-read settlement, and worst-case risk behaviour, so the record of the live-trading gap is not the behaviour the decision says is implemented.
- **codex:** CHANGES_REQUESTED. All five prior blockers are resolved under the narrowed scope. Broker-side term handling matches 7a0adb4, and L-6 records the existing live-trading blocker. ACT-11 is unchanged and the modify and cancel timing tests remain present. This review relied on the supplied test results.
- **Author's note:** codex-4-1: Removed with the feature and moved to the new phase. There is no in-memory or saved doubt left to merge. No test, because the code is gone.
- **Author's note:** codex-4-2: Removed with the feature and moved to the new phase. A restart behaves as on origin/main, and the recovery matrix states the gap. No test, because the code is gone.
- **Author's note:** codex-4-3: Removed with the feature and moved to the new phase. An anomalous row again saves nothing and requests a Halt, as on origin/main. No test, because the code is gone.
- **Author's note:** codex-4-4: Fixed. A modify checks for a waiting Halt between the new and the existing margin estimate. The test failed before the fix. Test: a_halt_waits_for_at_most_one_margin_estimate_of_a_modify.
- **Author's note:** grok-4-1: Removed with the feature and moved to the new phase. Full reads no longer settle anything about an order's terms. No test, because the code is gone.

| ID | Severity | Where | Finding | Requested change |
| --- | --- | --- | --- | --- |
| grok grok-5-1 | P1 | `docs/DECISIONS.md:40` | ADR-30 still says a broker row only puts terms in doubt, that the doubt is saved on the order, that two full reads must agree before the saved terms change, and that the Risk Gate and Halt use every possible quantity. None of that code remains. The known limit is stated elsewhere, but this decision tells a reader the unsafe gap has already been closed. | Rewrite ADR-30 so it describes only the kept behaviour: expected_version, the desktop reservation, settling a lost modify, and rebuilding a modify after news. State in the same decision that OM does not take in price, trigger, quantity or type changes made at the broker, and that this blocks live trading. |
| codex codex-5-1 | P0 | `crates/om-core/src/actor/commands/orders.rs:551-562` | The off-tick error message can panic the account thread. With a valid positive tick of 0.03 and a representable price of 10^28, the price is off tick but dividing it by the tick overflows Decimal. A preview can therefore disable the same account thread that processes Halt. | Compute neighboring ticks with remainder and checked arithmetic. Return PRICE_NOT_ON_TICK even when a neighbor cannot be represented. Add an extreme-value preview test that verifies the account still responds. |
| codex codex-5-2 | P1 | `crates/om-core/src/reconciler/cycle.rs:457-467` | If the first broker read lists the target but the position recheck returns unsupported rows, reconciliation returns successfully before replacing open_orders_listed. The latest read can omit the target while order_settle_modify still uses the first read to release the desktop reservation. | Invalidate settlement evidence before a second broker read and repopulate it from the accepted final read. Test that the reservation stays held when the second read omits the target and contains unsupported rows. |
| codex codex-5-3 | P1 | `docs/EXECUTION-INVARIANTS.md:42` | E15 says an unsent order ends as NotFilled, but a placement refused by the Risk Gate is persisted as Blocked before any broker call. | State that HTTP 429 ends as NotFilled without Rejected and that locally refused orders never acquire the Rejected broker status. |

## Round 6

- **Tree:** `9971b34d45c9e04dcf60041ddb73d32f5a50294f`
- **Written by:** claude
- **codex:** CHANGES_REQUESTED. All four prior findings are resolved. The broker-side terms rollback and L-6 are in place, ACT-11 is unchanged, and the modify and cancel rate-slot tests remain present. settlement after a failed ledger write and the order-state documentation still need correction. This review relied on the supplied test results.
- **grok:** APPROVED. The off-tick overflow no longer stops the account thread, a settle uses only the last usable order-book read, and the refusal wording matches the code. No blocking defect remains in this round.
- **Author's note:** grok-5-1: Not found in the reviewed tree (1787056). Its ADR-30 and blueprint have no text about doubt or two full reads, and ADR-30 already states the known limit and that it blocks live trading (L-6). It now also says that the gap exists on main today. Documentation only, so no test.
- **Author's note:** codex-5-1: Fixed. Neighbouring ticks are worked out with a checked remainder, and PRICE_NOT_ON_TICK is returned even if a neighbour cannot be represented. The account test stopped the thread before the fix. Tests: an_enormous_price_between_ticks_is_refused_and_the_account_still_answers, neighbouring_ticks_are_exact_or_absent.
- **Author's note:** codex-5-2: Fixed. The evidence is cleared before each order book read and filled only from a read that OM could use. The test failed before the fix. It checks the service's answer, which is what releases the desktop reservation. Test: an_order_listed_only_before_an_unusable_second_read_stays_unknown.
- **Author's note:** codex-5-3: Fixed in E15 and the overview. HTTP 429 ends as NotFilled without Rejected, and a saved order that OM itself refuses ends as Blocked. The code was already right. Tests: an_order_the_risk_gate_refuses_is_blocked_and_not_rejected, only_a_broker_refusal_is_saved_as_rejected.

| ID | Severity | Where | Finding | Requested change |
| --- | --- | --- | --- | --- |
| codex codex-6-1 | P1 | `crates/om-core/src/reconciler/cycle.rs:352-358` | The latest broker read can qualify an order for modify settlement even when saving its update fails. Merge logs the write error and still returns true. Settlement then reloads the stale ledger row and can clear the desktop reservation while presenting stale order details as current. | Separate a row being listed from its state being successfully applied. Require the latter for settlement and test a listed order whose fill update cannot be saved. |
| codex codex-6-2 | P1 | `docs/ARCHITECTURE.md:69-89` | The overview says NotFilled covers every unfilled ending after approval. Its own diagram shows a discarded draft ending as NotFilled and an approved queued order expiring as Blocked. E15 also says every saved local refusal ends as Blocked, although a definite adapter refusal before broker delivery can end as NotFilled. | Describe the lifecycle state and broker status separately. Distinguish a Risk Gate block, an unsent dequeue drop, a definite adapter refusal, and a broker rejection. |

## Round 7

- **Tree:** `afe0b6fe97ac7f8043a4de4673b5752ce7e938db`
- **Written by:** claude
- **codex:** CHANGES_REQUESTED. Failed order-row writes now keep the modify reservation, but failed trade writes can still release it. The lifecycle states are documented correctly, but two references give the wrong exit code for HTTP 429. ACT-11 is unchanged, and the modify and cancel rate-slot tests remain present.
- **grok:** CHANGES_REQUESTED. A failed save during reconciliation no longer settles a modify, and the unfilled endings in the overview match the code. A fill that arrives as a trade, and whose order row does not change, can still fail to save while settlement treats the order as current.
- **Author's note:** codex-6-1: fixed. The merge now records orders whose broker news was refused or not saved, and settlement excludes them. The test failed before the fix for both a fill in the listed row and a fill arriving during the reads. Test: `an_order_whose_fill_cannot_be_saved_stays_unknown`.
- **Author's note:** codex-6-2: fixed in ARCHITECTURE, E15, DESIGN and the visual blueprint, which now separate a Risk Gate block, an unsent dequeue drop, a definite adapter refusal and a broker rejection. Tests: `only_a_broker_refusal_is_saved_as_rejected` (now also covers an adapter refusal), `limit_tightened_after_approval_blocks_the_queued_order`, `an_order_the_risk_gate_refuses_is_blocked_and_not_rejected`.

| ID | Severity | Where | Finding | Requested change |
| --- | --- | --- | --- | --- |
| codex codex-7-1 | P1 | `crates/om-core/src/reconciler/merge.rs:295-324` | codex-6-1 remains open for trade writes. If the trade list is ahead of the order book, the order row can look unchanged while recording the trade fails with FillQuantityExceedsOrder. That path only logs a warning, so settlement can release the desktop reservation and return a stale filled quantity. | Mark failed trade writes as unapplied evidence for the affected order. Test settlement with a listed order whose trade is visible before its cumulative fill appears in the order book. |
| codex codex-7-2 | P1 | `docs/DESIGN.md:209` | The design and visual blueprint now group HTTP 429 with other Submitting-to-NotFilled outcomes under exit 4. The command returns BROKER_RATE_LIMITED with exit 6 for HTTP 429. | List exit 6 for HTTP 429 and exit 4 for the other definite refusals in both references. Keep the rejection counter distinct from the rate-slot count. |
| grok grok-7-1 | P1 | `crates/om-core/src/reconciler/merge.rs:197-233` | not_applied is recorded only when the order snapshot is refused or its own row fails to save. record_trade can fail after that row was saved unchanged, or when the snapshot was IgnoredStale, and that failure is only a warning. Settlement then sees the order in open_orders_up_to_date, reloads the ledger row without the fill, and can release the desktop reservation. The new test aborts updates that increase filled_quantity, so this path does not fail it. | If recording the trade fails, add the order to not_applied before settlement. Extend the test with a fill whose order row is unchanged and whose trade write fails. |

## Round 8

- **Tree:** `65439e9d5f6a6df32abe201dd2a7c30e372d5dc9`
- **Written by:** claude
- **grok:** APPROVED. A trade that cannot be recorded now keeps the modify unknown, and HTTP 429 is exit 6 while other definite refusals stay exit 4. No blocking defect remains in this round.
- **codex:** CHANGES_REQUESTED. The trade-write fixes cover both earlier persistence findings, and ACT-11 is unchanged. An unsupported trade row can still let a modify settle, and the visual blueprint still labels the HTTP 429 scenario with exit 4.
- **Author's note:** codex-7-1: fixed. A failed trade write now marks its order as not up to date, so settlement keeps it unknown. Test: `an_order_with_a_trade_its_row_does_not_show_yet_stays_unknown`, which failed before the fix.
- **Author's note:** codex-7-2: fixed in DESIGN and the visual blueprint. HTTP 429 is exit 6 and the other definite refusals are exit 4. HTTP 429 uses a rate slot but does not raise the reject counter. Test for the exit codes: `too_many_requests_has_its_own_exit_code`.
- **Author's note:** grok-7-1: fixed by the same change as codex-7-1. Tests: `an_order_whose_trade_cannot_be_saved_stays_unknown`, which failed before the fix and also covers an unchanged order row, and `a_trade_whose_order_cannot_be_looked_up_counts_as_not_applied`, which was added with the fix.

| ID | Severity | Where | Finding | Requested change |
| --- | --- | --- | --- | --- |
| codex codex-8-1 | P1 | `crates/om-core/src/reconciler/cycle.rs:225-239` | The first reconciliation read reduces unsupported trade rows to a count and still marks listed orders up to date. If the broker lists an unchanged order but returns an unsupported trade for it, settlement can release the desktop reservation with a stale filled quantity. | Carry the affected broker order IDs through the adapter and exclude them from settlement evidence. If an unsupported trade cannot be attributed, withhold settlement evidence for that read. Test this with an unchanged order row. |
| codex codex-8-2 | P1 | `docs/design-visual.html:2590-2594` | The transition table now gives HTTP 429 exit 6, but the interactive zero-fill scenario still displays a blanket Exit Code 4 heading over outcomes that include rate limiting. | Remove the blanket exit code from the scenario heading and state exit 4 for definite placement refusals and exit 6 for HTTP 429. |

## Round 9

- **Tree:** `e948d8e01075c6543fc8273739ed6a04691b20b3`
- **Written by:** claude
- **grok:** CHANGES_REQUESTED. An unreadable trade now keeps the named order, or every order, from being settled. A second broker read still drops that exclusion, so a clean later list can release the desktop reservation.
- **codex:** APPROVED. Unreadable broker rows now block settlement for affected open orders, and the blueprint correctly assigns exit 6 to HTTP 429. ACT-11 is unchanged and modify and cancel rate-slot tests are present. This read-only review relied on the reported verification results.
- **Author's note:** codex-8-1: fixed. The adapter passes on the affected broker order ID, and settlement excludes that order, or every order if the row names none. Tests: `an_order_that_an_unreadable_trade_may_belong_to_stays_unknown`, which uses an unchanged order row and failed before the fix, and `an_unsupported_trade_says_which_order_it_belongs_to`.
- **Author's note:** codex-8-2: fixed. The scenario heading has no exit code, and the text gives exit 4 for a definite placement refusal and exit 6 for HTTP 429. Existing test for the codes: `too_many_requests_has_its_own_exit_code`.

| ID | Severity | Where | Finding | Requested change |
| --- | --- | --- | --- | --- |
| grok grok-9-1 | P1 | `crates/om-core/src/reconciler/cycle.rs:240-326` | unsupported order and trade rows are stored only on the current BrokerReading. A position recheck reads the book again and merges that later reading alone. not_applied is filled from the new reading, so an unreadable trade that was only in the first read no longer excludes the order. Settlement can release the reservation while the filled quantity is still stale. The new test injects the bad trade on the only read. | Keep every unreadable order id and the unnamed-row flag for the whole reconciliation, including after a second read. Add a test that puts the unreadable trade on the first read and a clean list on the second. |

## Round 10

- **Tree:** `1ceec1932eaad929281bb494020422ab5d3001e0`
- **Written by:** claude
- **codex:** CHANGES_REQUESTED. The sticky fault flag preserves first-read failures across rechecks, but a recheck with an unsupported position row can still settle a modify using the first order list. ACT-11 is unchanged, and the modify and cancel rate-slot tests are present.
- **grok:** APPROVED. A lost modify now settles only after a clean reconciliation, and a fault in any read stays set when a later read succeeds. The earlier per-order exclusion is gone and the documents match that rule.
- **Author's note:** grok-9-1: fixed by the coordinator's rule. The exact case could not happen: after an unreadable row in the first read, OM does not read a second time, and a trial run confirmed that the modify stayed unknown. A failed write in the first read can be followed by a clean second read, so that is what the new test uses: `a_fault_in_the_first_read_counts_even_if_the_second_read_is_clean`. Other new tests: `an_order_or_trade_row_that_cannot_be_read_settles_nothing`, `a_row_that_cannot_be_read_in_the_second_read_settles_nothing`, `a_read_that_fails_settles_nothing_even_if_reconciliation_goes_on`.

| ID | Severity | Where | Finding | Requested change |
| --- | --- | --- | --- | --- |
| codex codex-10-1 | P1 | `crates/om-core/src/reconciler/cycle.rs:460-466` | If a position recheck omits the target order and contains an unsupported position row, reconciliation returns before merging the second reading. Only unsupported order and trade rows set had_fault, and open_orders_listed is cleared only during merge. Settlement can therefore release the reservation using the first list even though the last list omitted the order. | Clear settlement listing evidence before every order-book read and rebuild it only when that reading is merged. Add a regression test where the first list contains the target and the second omits it and contains an unsupported position row. |

## Round 11

- **Tree:** `dcc3f686e6619e92430e584147f59cbfb37bedb1`
- **Written by:** claude
- **codex:** APPROVED. Settlement now clears the earlier order list before a recheck, and the regression test covers an unusable second read. ACT-11 is unchanged, modify and cancel rate-slot tests are present, and verification relied on the reported test results.
- **grok:** APPROVED. The order list is cleared before each book read and filled only if that read is merged, so an unused recheck cannot settle a modify from the previous list.
- **Author's note:** codex-10-1: fixed. The listing evidence is cleared before every order-book read and rebuilt only when that reading is merged. Test: `an_order_that_only_the_first_of_two_reads_lists_stays_unknown`, whose new case has a second read that omits the order and contains an unsupported position row.

## Round 12

- **Tree:** `97821972d97f6a7229b2259049969ce1a7311e0a`
- **Written by:** claude
- **codex:** CHANGES_REQUESTED. The new guard covers oversized explicit prices, but market-price fallback and existing modify terms can still overflow before the Risk Gate. ACT-11 is unchanged, and the modify and cancel rate-slot tests are present.
- **grok:** CHANGES_REQUESTED. A price of 10^28 is refused before arithmetic on the place, modify and saved-draft paths, and the Risk Gate blocks the same class of request before its rules. One live status line still says the overflow is open.
- **Author's note:** No review findings this round.
- **Author's note:** Left-over overflow: fixed. `an_order_too_large_to_calculate_is_refused_and_halt_still_answers` stopped the account's thread before the change. `a_modify_too_large_to_calculate_is_refused_and_halt_still_answers` and `a_saved_draft_too_large_to_calculate_is_refused_and_halt_still_answers` also failed before it. Added with the fix: `amounts_too_large_to_calculate_are_blocked_without_overflow` (Risk Gate) and `the_limit_is_on_price_times_quantity_times_contract_size` (the limit itself).

| ID | Severity | Where | Finding | Requested change |
| --- | --- | --- | --- | --- |
| codex codex-12-1 | P0 | `crates/om-core/src/actor/commands/orders.rs:650-666` | The early size check sees only the proposed limit and trigger. A price-less order can pass it and then use the last price in Paper margin estimation, which multiplies price, quantity and contract size before the Risk Gate runs. Modify also estimates margin and computes exposure from existing terms without checking those terms first. An overflow still stops the account thread that serves Halt, contrary to ADR-31 and S16. | Validate the resolved valuation price and quantity before each margin estimate, including existing modify terms, and use checked arithmetic for reserved exposure. Return ORDER_TOO_LARGE and add service regressions for market-price fallback and oversized existing terms that verify Halt still answers. |
| grok grok-12-1 | P1 | `docs/history/phase-desktop-ui-fixes-loop.md:1-40` | The loop status still says the overflow named under round 5 is open, while the review record, ADR-31 and the new tests say it is closed. A reader of the loop page is told the account thread can still be stopped by an enormous order. | Mark that overflow closed in the loop status and point it at ADR-31 and the order-size tests, the same way the review record does. |

## Round 13

- **Tree:** `215d63414f82f5b676345490cc3d2239ff0cefd7`
- **Written by:** claude
- **codex:** CHANGES_REQUESTED. The reported overflow paths are guarded, and the review record no longer presents the old status as current. Price-less modify previews still skip the valuation check, and the oversized-order exposure cap does not guarantee the block promised by ADR-31.
- **grok:** CHANGES_REQUESTED. Margin estimates and existing-order exposure no longer multiply an unchecked price, and the review record now says the overflow is closed. One other account-thread path still multiplies an existing order's raw price by its quantity.
- **Author's note:** codex-12-1: fixed. The price used is checked before each margin estimate, existing modify terms are checked too, and reserved exposure uses checked arithmetic. Tests: `an_order_too_large_at_the_last_price_is_refused_and_halt_still_answers` and `an_existing_order_too_large_to_calculate_stops_neither_the_account_nor_halt`, which both stopped the account's thread before the fix, and `an_existing_order_too_large_to_calculate_counts_as_the_whole_limit`.
- **Author's note:** grok-12-1: fixed in the review record. I found no line in the loop record that says the overflow is open, at lines 1-40 or elsewhere. The lines that said so were in `2027-01-02-desktop-ui-review.md`, under rounds 5 to 10. They now say it is closed and link to the section that names ADR-31 and the order-size tests. No test, because this is text only.

| ID | Severity | Where | Finding | Requested change |
| --- | --- | --- | --- | --- |
| codex codex-13-1 | P1 | `crates/om-core/src/actor/commands/orders.rs:277-299` | A price-less working order can pass modify preview because the size checks see no price. With the same quote and terms, confirm uses the last price and returns ORDER_TOO_LARGE. This contradicts S16's preview guarantee. | Use the same valuation fallback for the preview size check and confirm, and recheck with fresh data before estimating margin. Add a preview and confirm regression for a price-less working order. |
| codex codex-13-2 | P1 | `crates/om-domain/src/order_size.rs:40-44` | Capping an uncalculable working order at ₹10^15 loses the fact that its exposure exceeded that amount. RSK-6 compares the capped value with a configurable percentage of account capital. If that threshold is higher than ₹10^15, the gate can approve new exposure for the same underlying despite ADR-31's promised block. | Carry an explicit oversized-exposure indicator into RSK-6 and block added exposure for that underlying while preserving the existing exit exemption. Test with an RSK-6 threshold above ₹10^15. |
| grok grok-13-1 | P0 | `crates/om-core/src/actor/pnl.rs:118-126` | Marking to market still does price times quantity with panicking decimal arithmetic. After this round an order placed outside OM can be saved with a price of 10^28. The next mark, including the one Halt runs, stops the account thread. The new cap is applied only when building a working-order exposure and a modify's reserved exposure. | Value that mark with the same checked product used for an existing order, so an incalculable price contributes the size limit or is skipped, and the account thread keeps serving Halt. |

## Round 14

- **Tree:** `d65a949450698cf3c1609361346c09457b9224b2`
- **Written by:** claude
- **grok:** CHANGES_REQUESTED. The size-limit code is gone and L-7 is recorded as a live-trading block in the decisions and the status page. Two documents still describe the live gate as if L-7 were not part of it.
- **codex:** CHANGES_REQUESTED. The code matches the approved Round 11 snapshot, closing the three findings for this phase by withdrawal. L-7 records the deferred overflow, but the implementation status gives conflicting live-trading criteria.

| ID | Severity | Where | Finding | Requested change |
| --- | --- | --- | --- | --- |
| grok grok-14-1 | P1 | `docs/IMPLEMENTATION-STATUS.md:42` | The core-service row still says paper trading continues until live checks L-1 through L-6 pass. L-7 is the same kind of block, and this row is the inventory line for that service. A reader of the row can treat the account thread as fit for live once L-6 is done. | Name L-7 in that sentence, with the same wording as the known-limit bullet above it. |
| grok grok-14-2 | P1 | `docs/RECOVERY-MATRIX.md:1-40` | The recovery matrix is where a live-trading limit is supposed to be visible next to L-6. It still records only the broker-terms gap. L-7, the overflow that stops the account thread and Halt, is absent, so the matrix hides a limit that blocks live trading. | Add L-7 beside the L-6 known limit: a price near 10^28 rupees overflows a calculation and stops the account thread, this exists on main today, and it gets its own phase. |
| codex codex-14-1 | P1 | `docs/IMPLEMENTATION-STATUS.md:42` | The core-service row says the daemon stays paper-only until L-1 through L-6 pass. That omits L-7 and implies live trading can proceed while the known overflow can still disable Halt. | Point the row to the full pre-live checklist, including L-7. Update the functional-specification review note to cite L-7 in place of the withdrawn ADR-31. |

## Round 15

- **Tree:** `86017a85a4df688055f8917a34a7c79450c8cf17`
- **Written by:** claude
- **grok:** CHANGES_REQUESTED. L-7 is now named on the core-service row and in the recovery matrix, next to the other known limit. The reason for leaving the functional specification unchanged still cites ADR-31, which this phase removed.
- **codex:** CHANGES_REQUESTED. The implementation status and recovery matrix now identify L-7 as a live-trading blocker. Code and tests match Round 11, but the review notes still cite the withdrawn ADR-31.
- **Author's note:** codex-14-1, grok-14-1: the core-service row now says L-1 to L-7
- **Author's note:** grok-14-2: the recovery matrix has its own section on L-7. The design, the architecture overview and the changelog name it too
- **Author's note:** No code changed. Code and tests still equal round 11 (dcc3f686e661)

| ID | Severity | Where | Finding | Requested change |
| --- | --- | --- | --- | --- |
| grok grok-15-1 | P1 | `docs/spec/functional-specification.md:1-20` | The stated reason for leaving the functional specification unchanged is that ADR-31 records where OM falls short. ADR-31 was removed. The shortfall is L-7. A reader who follows that reason looks for a decision that is not there and can treat the specification as already covering the overflow. | Replace ADR-31 with L-7 in that reason. Leave the specification unchanged only because its requirements did not change and L-6 and L-7 record the two live-trading gaps. |
| codex codex-15-1 | P1 | `docs/spec/functional-specification.md:335` | The rationale for leaving the specification unchanged still cites ADR-31 as an active decision. ADR-31 was withdrawn, and the overflow it addressed remains open under L-7. | Update the review rationale to cite ADR-30 and L-6 for the INT-3 gap and L-7 for the deferred overflow. Leave the specification text unchanged. |

## Round 16

- **Tree:** `0c51a365f4d6d863b37891751839478be6ece4ea`
- **Written by:** claude
- **grok:** CHANGES_REQUESTED. The review prompt's reason for leaving the specification unchanged no longer names ADR-31. The specification itself still does, at the rationale Codex cited, and that file was not edited.
- **codex:** APPROVED. The current review rationale cites L-6 and L-7 as live-trading blockers and leaves the functional requirements unchanged. Only the review record changed. ACT-11 is unchanged, and the modify and cancel rate-slot tests remain in place.
- **Author's note:** codex-15-1, grok-15-1: the stated reason no longer cites ADR-31, which was withdrawn with rounds 12 and 13. The specification itself never mentioned it. No file changed except the loop record

| ID | Severity | Where | Finding | Requested change |
| --- | --- | --- | --- | --- |
| grok grok-16-1 | P1 | `docs/spec/functional-specification.md:335` | The rationale still cites ADR-31 as where OM records the overflow. ADR-31 was withdrawn. The open limit is L-7. A reader of the specification is told a removed decision covers it. | Replace the ADR-31 citation with L-7, and state that the overflow still stops the account thread and blocks live trading. |
| grok grok-16-2 | P1 | `docs/spec/functional-specification.md:335` | codex-15-1 is the same unchanged line. The loop note says the specification never mentioned ADR-31, which is not what the file says. | Edit that rationale. Do not record the finding closed from the review prompt alone. |

## Round 17

- **Tree:** `bc8e977c8611adb4578ccbc9c2f8a9c819237660`
- **Written by:** claude
- **grok:** APPROVED. The specification does not cite ADR-31. Line 335 is INT-3, and the loop note now says the earlier citation was only in the review notes.
- **codex:** APPROVED. The working tree and Round 16 snapshot both show INT-3 at line 335 with no ADR-31 reference. The current rationale correctly cites L-7, and only the review record changed.
- **Author's note:** grok-16-1, grok-16-2: not a defect in the file. Please search it yourself: docs/spec/functional-specification.md has 0 matches for ADR-31, in the working tree and in the reviewed tree 0c51a365f4d6, and it does not differ from origin/main (7a0adb4). Its line 335 is requirement INT-3. codex-15-1 gave that line as the place of a reason that was only in the loop's notes, which is now corrected. The only file that names ADR-31 is the loop record in docs/history, which keeps what earlier rounds said
