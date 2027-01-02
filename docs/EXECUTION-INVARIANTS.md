# Execution Invariants

[Home](../README.md) · [Interactive visual blueprint](https://puneetvyas.github.io/OM/design-visual.html) · [Recovery matrix](RECOVERY-MATRIX.md) · [Decisions](DECISIONS.md)

Rules that `crates/om-risk` must keep, whatever is added later. Each has a permanent test in
`crates/om-risk/tests/execution_invariants.rs` or `crates/om-risk/src/rate_limiter/tests.rs`; the
service rules below are tested in `crates/om-core/tests/account_behaviour.rs`.
Change a rule here and in its ADR before changing the code.

## Ownership

| Question | Only answer |
| --- | --- |
| Who may approve an order? | `RiskGate` |
| Who may queue, send, modify or cancel? | `AccountExecutor`, one per `(account, mode)` |
| Who may build a live placement request? | `AdmittedOrder::place_request` |
| Where does order state live? | The SQLite ledger; memory is only a working copy |
| Who decides whether an approved order may still be sent? | `check_eligible`, for dispatch and restart alike |
| Who decides what a Flatten close did? | The ledger row of that close order |

The queue, the approval and the broker handle are private to `om-risk`. Other crates get
`QueueStats`, receipts and events.

## Invariants

| # | Invariant | How it is kept | Test |
| --- | --- | --- | --- |
| E1 | The terms approved are the terms sent. | `AdmittedOrder` has private fields and refuses to bind an approval to an order with other terms. | `approval_cannot_be_bound_to_an_order_with_other_terms` |
| E2 | The order sent is still the saved order. | State, version and terms are compared with the ledger row before sending. | `order_changed_in_the_ledger_after_approval_is_never_sent` |
| E3 | An order that would not be approved now is not sent. | The full Risk Gate runs again for each order, with current limits, positions, prices and Halt state. An order approved as an exit must still reduce the position, before and after a restart. | `limit_tightened_after_approval_blocks_the_queued_order`, `exit_recovered_after_the_position_closed_never_becomes_an_entry` |
| E4 | Waiting behind a slow call counts as waiting. | The clock is read for each order, and the deadline is checked before and after the gate runs. | `slow_broker_call_ages_the_orders_queued_behind_it`, `time_spent_checking_counts_towards_every_deadline` |
| E5 | `Submitting` is saved before the broker is called. | A row still in `RiskCheck` therefore proves that nothing was sent. | `storage_failure_keeps_earlier_events_and_the_unsent_order` |
| E6 | No result is lost. | `dispatch_ready` returns a `DispatchBatch` holding every event, plus the reason it stopped early. | `storage_failure_keeps_earlier_events_and_the_unsent_order` |
| E7 | A request the broker may have accepted is never sent again. | Ambiguous placements become `Unknown`; ambiguous modifies stay pending. | `crash_around_the_broker_call_is_reconciled_and_never_resent` |
| E8 | A pending modify reserves the larger exposure. | Only a clear rejection or reconciliation releases it. | `lost_modify_reply_keeps_reservation_until_the_broker_shows_the_new_terms` |
| E9 | Nothing extends a deadline: not a restart, nor a longer configured TTL. | The expiry is saved at approval. The earlier of that and the current policy applies; an age that cannot be proved counts as expired. | `restart_after_the_deadline_closes_old_orders_and_reopens_the_legs`, `longer_ttl_never_revives_an_order_even_after_several_restarts` |
| E10 | A completed Flatten has nothing left that can execute. | See below. | `queued_close_is_withdrawn_before_a_flat_session_completes`, `live_close_is_cancelled_and_confirmed_before_completion`, `unknown_close_keeps_a_flat_session_active`, `another_open_order_on_the_leg_blocks_completion` |
| E11 | Paper state that cannot be saved is reported. | New orders pause until a save succeeds. | `failed_save_is_visible_and_pauses_new_orders_until_fixed` |
| E12 | No order is accepted or sent before recovery. | Only `recover_account` marks an executor ready, after orders **and** Flatten sessions are recovered. Until then, and after any later recovery that fails, it returns `RecoveryRequired`. Cancels and Halt always work, so a broken ledger cannot disable them. | `unrecovered_executor_takes_no_orders_but_can_still_cancel_and_halt`, `failed_account_recovery_leaves_the_executor_unready_until_a_retry_succeeds` |
| E13 | Halt does not depend on the caller's list of orders. | Open orders come from the ledger. In-memory copies are used only where the ledger cannot answer. | `halt_finds_orders_the_caller_did_not_list_and_empties_the_queue`, `halt_uses_last_known_orders_only_where_the_ledger_cannot_answer` |
| E14 | OM starts no placement or modify while the calls that returned in the last second or minute fill a rate cap. Cancels are counted but not held back, so they can exceed it. | A placement waits for a free slot and a modify is refused without one. Every call to the broker, whatever its answer, is counted when it returns. A caller's clock reading that is behind the real time is not used. The broker's own count stays within the cap too, except for cancels and for calls that timed out. [See below](#rate-capacity). | `a_modify_holds_its_rate_slot_from_when_the_broker_replied`, `a_cancel_holds_its_rate_slot_from_when_the_broker_replied`, `every_cancel_of_a_halt_holds_its_rate_slot_from_its_own_reply`, `a_refused_or_rate_limited_call_still_uses_its_slot`, `the_rate_cap_holds_at_the_broker_when_calls_arrive_late` (`om-core`) |
| E15 | `Rejected` means the broker refused the order. | Only a definite broker refusal saves that status. Without it, an order ends as `Blocked` if the Risk Gate refused it or it left the queue unsent, and as `NotFilled` if the adapter refused it before sending or the broker answered HTTP 429. [All endings](ARCHITECTURE.md#the-order-lifecycle). | `only_a_broker_refusal_is_saved_as_rejected`, `limit_tightened_after_approval_blocks_the_queued_order`, `an_order_the_risk_gate_refuses_is_blocked_and_not_rejected` (`om-core`) |

### Service rules (`om-core`)

| # | Invariant | How it is kept | Test |
| --- | --- | --- | --- |
| S1 | A Halt waits for at most one broker read. | It has its own lane, and long work asks between reads whether one is waiting. | `halt_overtakes_an_order_that_is_still_reading_the_broker` |
| S2 | An order is not sent long after it was asked for. | Order commands that waited more than 5 s are refused. | `an_order_that_waited_too_long_is_not_sent` |
| S3 | A failed read never removes protection. | The last known positions are kept for Halt and the loss limit; new orders need a fresh read. | `halt_keeps_a_protective_stop_after_a_failed_position_read` |
| S4 | A mismatch Halt means a real difference. | Ledger and broker are compared over the same period, and the difference must appear twice. | `a_position_held_overnight_is_not_a_mismatch`, `a_trade_that_lands_between_two_broker_reads_does_not_halt` |
| S5 | Failing work backs off. | Each kind of repeated work has its own timer with growing waits. | `a_failed_reconciliation_after_a_reconnect_backs_off`, `a_blocked_flatten_close_is_not_retried_as_new_orders` |
| S6 | A repeated request ID never reports a success that did not happen. | Compare the first risk request, then report the current order. Changed terms are refused even after modification. | `a_repeated_request_reports_what_became_of_the_first` |
| S7 | The operator confirms only warnings they have seen. | Warnings that are new since the draft was judged stop the confirmation. | `confirming_a_draft_does_not_accept_warnings_nobody_has_seen` |
| S8 | An unknown value is a refusal. | Instruments, contract sizes and margins are optional values without defaults. | `contracts_om_cannot_value_are_refused` |
| S9 | A lost answer is never reported as "nothing happened". | `may_change_orders` decides exit 7. | `a_lost_answer_is_exit_7_for_anything_that_may_have_changed_an_order` (`tt`) |
| S10 | A postback cannot resolve an ambiguous tag. | Only a unique book match establishes identity for an unknown submission. | `lone_postback_cannot_prove_a_unique_tag_match` |
| S11 | Active orders cannot age out of reconciliation. | Include all active rows alongside recent history. | `older_unknown_is_checked_even_after_two_thousand_newer_orders` |
| S12 | A modify that names a version applies only to that version. | Waiting broker updates are applied first, then `expected_version` is compared with the saved order. A difference returns `ORDER_CHANGED` and nothing is sent. A modify without a version applies to the order as it is now. | `a_modify_of_an_order_that_changed_since_review_is_refused` |
| S13 | A preview never passes a price between ticks. | Placing, modifying and confirming a saved draft check the limit and trigger price against the current tick size before anything is saved, and return `PRICE_NOT_ON_TICK`. If the instrument list gives no tick size, the broker decides. | `a_price_between_ticks_is_refused_in_preview_and_on_confirm`, `a_trigger_price_between_ticks_is_refused`, `a_modify_to_a_price_between_ticks_leaves_the_order_as_it_was`, `a_saved_draft_whose_price_is_now_off_tick_is_refused`, `an_enormous_price_between_ticks_is_refused_and_the_account_still_answers` |
| S14 | A modify is judged on everything the broker reported before it is sent. | Waiting updates are taken in once more after the last broker read. If there were any, the modify is refused with `ORDER_CHANGED` when the order itself changed in the ledger. Otherwise positions, holdings and margins are read again and the modify is built and judged again, at most three times. A waiting Halt goes first before each of these reads. Prices, triggers, quantities and types changed at the broker are not covered ([known limit](RECOVERY-MATRIX.md#known-limit-terms-changed-at-the-broker)). | `a_modify_of_an_order_that_fills_while_it_is_prepared_is_refused`, `a_modify_is_judged_on_positions_read_after_another_exit_fills`, `a_modify_that_only_closed_when_it_was_prepared_is_judged_again`, `a_halt_waits_for_at_most_one_margin_estimate_of_a_modify` |
| S15 | A modify with a lost reply is called settled only when it can no longer have an unseen effect. | `order_settle_modify` reconciles first. It needs the order to have ended, or the reconciliation to be clean, its last order list to show the order, and no modify to be pending. Clean means no fault in any of its reads: every read succeeded, every order and trade row could be read, and every ledger write succeeded. A fault about another order counts too, and a later read does not cancel it. An earlier order list never counts, even if OM could not use the last read. A modify that never arrived is withdrawn by saving a new version. | `a_read_that_fails_settles_nothing_even_if_reconciliation_goes_on`, `an_order_or_trade_row_that_cannot_be_read_settles_nothing`, `a_fill_that_cannot_be_saved_settles_nothing`, `a_trade_that_cannot_be_saved_settles_nothing`, `a_fault_in_the_first_read_counts_even_if_the_second_read_is_clean`, `a_row_that_cannot_be_read_in_the_second_read_settles_nothing`, `a_modify_of_an_order_the_broker_does_not_list_stays_unknown`, `an_order_that_only_the_first_of_two_reads_lists_stays_unknown`, `a_modify_the_broker_does_not_show_yet_stays_unknown`, `a_modify_that_never_arrived_is_withdrawn_and_refused_if_it_arrives_late` |

### E10: when a Flatten leg is finished

All three must hold:

1. The broker reports a zero position.
2. The leg's close order is withdrawn or in a terminal state.
3. The ledger has no other order on that instrument and product that could still execute.

If the position is flat but a close is still queued, it is withdrawn. If it is live, it is
cancelled and the leg waits for confirmation. If it is `Unknown`, the leg waits for reconciliation.

## Two kinds of limit on an approved order

| | Admission constraints | Risk Gate |
| --- | --- | --- |
| Fixed when | First approval, saved with that decision | Evaluated again at every check |
| Contents | Exact terms, approval time, expiry, must reduce risk | Limits, positions, margin, prices, Halt |
| May change | Never | Yes |

An order must satisfy both. Later decisions about the same order are recorded for audit and never
replace its constraints. Add a new limit that must survive a restart to `AdmissionConstraints`; add
one that depends on current state to the gate.

## Adding an order attribute

A new executable attribute needs a test for each of: risk evaluation, saving, broker request,
restart recovery and reconciliation. For placements the field lists are in `OrderTerms` and
`AdmittedOrder::place_request`. For modifies they are all in `execution/modification.rs`, where
each conversion names every field and stops compiling if one is missed.

## Rate capacity

| Action | Without a free slot | Counts against the budget |
| --- | --- | --- |
| Place | Waits in the queue, exits first | Yes |
| Modify | Refused. It must leave the slots that queued exits need | Yes |
| Cancel (user, Halt, Flatten) | Sent anyway | Yes |

Every call to the broker uses a slot, also when the broker refuses it, answers HTTP 429 or gives no
clear answer. An order that OM refuses before calling the broker uses none.

A slot is counted from the moment the broker call returns, and is free again one second (or one
minute) later. A time read before the call would free it too early when the request is slow to
arrive. Halt, Flatten and reconciliation read the clock once and then make several calls, so the
executor uses the real time whenever it is later than the caller's (E14).

What this proves depends on the answer:

| The call ended with | When the broker received it | Broker's count for placements and modifies |
| --- | --- | --- |
| A definite answer, including a refusal or HTTP 429 | No later than the return | Within the cap |
| A timeout or a lost connection | Unknown. It may still arrive, or never | Can exceed the cap by one for each such call that arrives late |

OM cannot close the second case, because it gets no receipt time. It counts the call once and never
sends it again.

Cancels never wait because they remove risk. The cost is that a large Halt can use the budget and
delay later placements, including Flatten closes, by up to one second per 8 cancels and by more if
the per-minute cap is reached. A cancel burst can also exceed the broker's own limit; a refused
cancel is reported and retried by the next Halt. Zerodha shares the `10 req/s` and `400/min` rate
limits across placements, modifies, and cancels (`Z-2`), while keeping OM's cancel-priority policy.

## Account service identity checks

- A placement retry with a request ID must describe the original intent, even after a modify. Compare against the first saved risk request. Return the current order on an exact replay, refuse changed terms and fail closed if the original cannot be read.
- A streamed update may advance an order with a known broker ID. Only reconciliation can establish a unique tag match for an unknown submission. Always include unresolved orders, even outside recent order history.

See the [account identity tests](../crates/om-core/tests/account_behaviour/identity.rs) and [recovery matrix](RECOVERY-MATRIX.md).

## Duties of a client that modifies orders

The service settles a lost broker reply, but only the client knows that its own request had no
answer. A client that lets someone modify an order must ([ADR-30](DECISIONS.md)):

- Show the service's `current` and `proposed` terms, and confirm with the `version` of `current` as
  `expected_version`.
- Reserve the order before sending, in one atomic step that every window and copy of the client
  shares and a restart cannot lose. Give each attempt its own owner token. If the order is already
  reserved or the reservation cannot be saved, send nothing.
- Release the reservation only on a definite reply to the attempt that owns it. After exit 7, keep
  it until `order_settle_modify` answers `settled` for the version the modify was sent against. A
  reconciliation or an unchanged order list is not proof.
- Report a reply with a `ledger_error` as accepted but not saved.

The desktop's native app does this in
[modify_reservation.rs](../desktop/src-tauri/src/modify_reservation.rs), which also holds its tests.
[ModifyOrderForm.tsx](../desktop/src/components/panels/ModifyOrderForm.tsx) only shows the result,
tested in [orderBlotter.test.tsx](../desktop/src/__tests__/orderBlotter.test.tsx). The service's
part is [settle_modify.rs](../crates/om-core/src/actor/commands/settle_modify.rs). `tt order modify` is a single
command: it sends no version and keeps no record, so after exit 7 the operator must run
`tt reconcile` before trying again.

## Duties of the caller

`om-core` carries these out. They apply to any other caller too.

- Call `recover_account` for each new executor. Until it succeeds, orders are refused (E12).
- Run each account's executor, ledger and broker calls on one dedicated blocking thread or actor.
  They are synchronous by design; never call them on a Tokio async worker. A parallel cancel fan-out
  must not hold `&mut Ledger` across a network call.
- Process `DispatchBatch::events` before looking at `interruption`.
- Include every order from `RiskCheck` onwards in `RiskPortfolioSnapshot::working_orders`.
- Pass Halt and Flatten the orders held in memory as `StopSnapshot::last_known`, above all any order from an event
  that had a `ledger_error`. One unreadable row makes the whole ledger list unavailable.
- Save broker fills and closures to the ledger before calling `refresh_barriers` or
  `reconcile_positions`.
- Pass pending modifies to `reconcile_replace` with a fresh snapshot of the same broker order.
- Show `BrokerAdapter::degraded_reason` to the operator.
