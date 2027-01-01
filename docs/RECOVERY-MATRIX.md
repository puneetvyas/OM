# Recovery Matrix

What happens to unfinished work when the process restarts. The entry point is
`om_risk::recover_account`. It reads the ledger, sends nothing to the broker, and is safe to repeat.

## Orders

| Saved state | What it proves | Action | Reported in |
| --- | --- | --- | --- |
| `Draft` | Never approved | Left for the operator to confirm or discard | `drafts` |
| `RiskCheck`, constraints met, gate passes | Never sent | Queued again with the same ID, tag and original constraints | `requeued` |
| `RiskCheck`, otherwise | Never sent | Closed as `Blocked` with the reason | `closed_unsent` |
| `Submitting` | May have been sent | Moved to `Unknown`; matched by tag, never resent | `needs_reconciliation` |
| `Unknown` | May have been sent | Reconciliation continues | `needs_reconciliation` |
| `Acknowledged`, `PartiallyFilled` | Live | Monitoring resumes | `live` |
| Live with a pending modify | The modify may have applied | Worst-case exposure stays reserved until `reconcile_replace` | `live` and `pending_replaces` |
| `Filled`, `PartiallyCancelled`, `NotFilled`, `Blocked` | Finished | Nothing | Not listed |

The approved request and its constraints are read from the first decision that passed. Decisions
saved by later restarts do not replace it. An order whose approval cannot be read is closed,
because it was never sent.

### What may have changed for an unsent order

| Change since approval | Result |
| --- | --- |
| Approved as an exit and the position is now flat or reversed | Closed: `NoLongerRiskReducing` |
| `queue_ttl_secs` raised | The original expiry still applies |
| `queue_ttl_secs` lowered | The shorter deadline applies |
| Clock earlier than the approval | Closed: age cannot be proved |
| Limits, margin, price or Halt | The gate decides on current values |
| Saved before admission constraints existed | Closed |

### If recovery itself fails

| Failure | Executor | Next step |
| --- | --- | --- |
| Orders cannot be read or saved | Not ready | Fix the cause and call `recover_account` again |
| Orders recovered, but a Flatten session cannot be loaded, read or saved | Not ready; recovered orders stay queued and are not sent | The same; the original deadlines still apply |
| Recovery repeated on a ready executor and fails | Not ready again | The same |

An executor that is not ready refuses placements, modifies and dispatch. Cancels and Halt still
work. A retry does not list again what the failed attempt already queued or closed.

## Lost modify replies

`reconcile_replace` compares the broker's order with the old and the requested terms.

| Broker shows | Result |
| --- | --- |
| Requested terms | `Applied` |
| Old terms, less than 30 s after the last update | `StillPending` |
| Old terms, 30 s or more after the last update | `NotApplied`; reservation released |
| `MODIFY PENDING`, terms matching neither side, or a change visible only in validity or market protection | `StillPending` |

## Flatten legs

Orders are recovered first. Each leg then takes its phase from the row of its close order.

| Close order | Leg becomes |
| --- | --- |
| No row (crashed before admission) | `Ready` |
| Queued again | `Queued`, same order |
| Unsent but not queued | Closed, then `Ready` |
| `Blocked` or `NotFilled` | `Ready` |
| `Submitting` or `Unknown` | `Submitted`, marked ambiguous; no second close |
| Live or `Filled` | `Submitted`, until the position is verified |
| `PartiallyCancelled` | `Submitted`, then `Ready` once the broker position equals the unfilled remainder |

A `WaitingForCancels` leg keeps waiting until its tracked orders are confirmed closed.

## Paper Engine saves

| Saved file or row | Action |
| --- | --- |
| Same schema, account and mode | Loaded; orders that expired meanwhile are closed |
| Different charge schedule version | Loaded; the new schedule applies to new fills |
| Different schema, account or mode, or no header | Refused with the reason; the save is left unchanged |

Paper saves written before this format existed have no header and are refused. Move the old file
away to start a new paper account. No released version wrote them.

## Not covered yet

- Matching `Unknown` orders against the broker and saving fills: reconciliation loop, Phase 1D.
- A modify that changes only validity or market protection, whose reply is lost, needs an operator
  until the broker snapshot carries those fields.
