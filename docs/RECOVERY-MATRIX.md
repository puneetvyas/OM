# Recovery Matrix

[Home](../README.md) · [Interactive visual blueprint](https://puneetvyas.github.io/OM/design-visual.html) · [Execution invariants](EXECUTION-INVARIANTS.md) · [Design](DESIGN.md)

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

The desktop's native app reserves an order before it sends a modify (`ADR-30`). The reservation is in
`desktop-modify-reservations.json` beside the service's socket, not in the ledger.

| Event | The reservation |
| --- | --- |
| The form, panel or window is closed, or the desktop restarts | Kept. The order shows "Modify outcome unknown" and cannot be modified from any window |
| The desktop stops while the modify is being sent | Kept as unknown, because its dispatch lock is free |
| `om-core` restarts | Kept. The ledger recovers the pending modify separately, as above |
| A definite reply to this modify, whether accepted or refused | Released |
| Another window's modify is refused or settled | Kept. Only the owner's token releases it |
| The service answers `order_settle_modify` with `settled` | Released, and the order's current terms are shown |
| That command fails or answers that the outcome is still unknown | Kept |
| The order ends | No longer shown, because an ended order cannot be modified |
| The file cannot be read or written | No modify is sent |

`order_settle_modify` reconciles, then decides:

| After the reconciliation | Answer |
| --- | --- |
| The order has ended | `settled` |
| Anything failed in any of its reads: a broker read, an order or trade row that OM cannot read, or a ledger write. It need not be about this order | Still unknown, until a clean reconciliation |
| The last order list does not show the order, or OM did not use that read because a position row was unreadable | Still unknown |
| A modify is pending | Still unknown |
| The order has the version the modify was sent against | The modify never arrived. A new version is saved so that a late copy is refused, then `settled` |
| The order has a newer version | `settled`. The modify was resolved, or will be refused |

## Known limit: terms changed at the broker

**OM does not take in a price, trigger, quantity or order type changed at the broker, for example in
Kite.** It keeps the terms it saved itself, also after a reconciliation or a restart. Nothing tells
the operator that the terms differ. `main` behaves the same way today. It must be solved before live trading
([`L-6`](DECISIONS.md#4-pre-live-integration-verification-gate-phase-1b--r2-live)).

OM takes only the state and the filled quantity from a broker row. After such a change:

| What uses the saved terms | What can go wrong |
| --- | --- |
| A later modify that leaves a term out | It sends OM's old value and so undoes the change at the broker |
| `expected_version` | It does not notice the change, because the saved version is the same |
| The Risk Gate | It reserves too little if the order was made larger or dearer. Another exit could then reverse a position |
| Halt and Flatten | They may keep a stop that is now larger than the position, or no longer a stop |
| A fill of the saved quantity | The order is saved as `Filled`, although a larger order is still open at the broker |
| A fill beyond the saved quantity | Halt, as for any fill that cannot be right |

Until this is solved, change orders only through OM. If one was changed elsewhere, cancel it and
place it again. The findings of the first attempt are kept as
[input for the next one](history/2027-01-02-desktop-ui-review.md#input-for-the-phase-on-terms-changed-at-the-broker).

## Known limit: a value too large to calculate

**A price near 10^28 rupees overflows a calculation and stops the account thread.** Until the service
is restarted, that account takes no commands, and that includes Halt. `main` behaves the same way
today. It must be solved before live trading
([`L-7`](DECISIONS.md#4-pre-live-integration-verification-gate-phase-1b--r2-live)). No real order has
such a price, but a typing mistake, a script or a damaged broker row could carry one.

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
| Same schema, account and mode | Loaded; append-only delta journal (`paper-<account>.json.journal.ndjson`) is replayed if bound to the base `generation_id`; orders that expired meanwhile are closed |
| Stale pre-compaction journal (`journal.generation_id == base.previous_generation_id`) | Discarded cleanly and unlinked (safe crash recovery between compaction rename and journal unlink) |
| Partial trailing journal line (no trailing `\n`) | Dropped as an uncommitted crash tail; newline-terminated corrupt or bad-checksum lines fail closed |
| Orphan journal without base snapshot, or unrelated generation | Refused fail-closed; the save is left unchanged |
| Different charge schedule version | Loaded; the new schedule applies to new fills |
| Different schema, account or mode, or no header | Refused with the reason; the save is left unchanged |

Paper saves written before this format existed have no header and are refused. Move the old file
away to start a new paper account. No released version wrote them.

The daemon appends O(1) checksummed deltas to `paper-<account>.json.journal.ndjson` (fsynced via
`sync_data()`) and automatically compacts to a fresh base `paper-<account>.json` generation every
256 deltas so save latency stays flat across multi-day sessions.

## Disaster-recovery restore (`SEC-3`)

`om-core --restore <backup.ombackup> [--restore-dir <dir>] [--force]` acquires the OM home lock
(refusing to run while `om-core` is live on that directory), decrypts and verifies the AES-256-GCM
backup (SQLite `PRAGMA integrity_check` + full HMAC-SHA256 audit chain + external anchor),
persists a `.restore-in-progress.json` cutover manifest before moving prior files into
`.restore-prev-<uuid>/`, restores any bundled Paper snapshot, and marks the restored ledger for
disaster recovery:

- Every account is set to **halted** (`DisasterRecoveryRestore`) until the operator reconciles and explicitly runs `tt risk resume --confirm --note "..."`.
- Any order saved in `RiskCheck` or `Submitting` is promoted to `Unknown` (never auto-redispatched on restart).
- Any unfinished `Flatten` session captured mid-flight is marked **`Abandoned`** (`DISASTER_RECOVERY_FLATTEN_ABANDONED`) so startup never auto-resumes an old Flatten against newer positions.

### If a restore cutover is interrupted

Both `om-core` startup and `om-core --restore` refuse to proceed whenever `.restore-in-progress.json`
or any `.restore-prev-*` directory exists in `$OM_HOME`, preventing startup from creating an empty
ledger over an interrupted cutover:

1. Inspect `$OM_HOME/.restore-prev-*` and `$OM_HOME/ledger.db` (check which complete generation `{ledger.db, ledger.db-wal, ledger.db-shm, audit.anchor, paper-*.json}` you want to keep).
2. Either move the preserved original set from `.restore-prev-*` back into `$OM_HOME` (and remove the empty `.restore-prev-*` and `.restore-in-progress.json`), **or** archive `.restore-prev-*` outside `$OM_HOME`, delete `.restore-in-progress.json`, and re-run `om-core --restore <backup.ombackup> --force`.

## After recovery: reconciliation in `om-core`

`recover_account` sends nothing. The service then reads the broker and brings the ledger up to date.
The same steps run every 60 s, after each feed connection and on `tt reconcile`. Active submissions stay in scope regardless of age. The 2,000-row recent history limit cannot exclude an older unresolved order.

| Found | Result |
| --- | --- |
| Live or buffered postback with only a matching tag | Defer binding until the order book is checked. A waiting cancel stays latched |
| One broker order with the tag of an `Unknown` order | Matched; a waiting cancel is sent |
| Several with the same tag, or only orders that look similar | Stays `Unknown`; its instrument is held at once until the operator decides |
| None | Stays `Unknown`; after 30 s its instrument is held and the operator is told |
| A broker order OM does not know | Imported as external |
| A ledger order is open on today's IST date but missing from the broker's list | Warning; the order stays open |
| A prior-day `Day` order is open in the ledger but absent from today's broker list | Kept open (never guessed `NotFilled`), flagged in `unverified_prior_day_orders`, symbol held against new risk, and operator instructed to verify in Zerodha and run `tt order resolve-eod` |
| Ledger and broker quantities differ twice in a row | Halt, unless this exact difference was accepted by a resume on today's IST date |
| Accepted position difference resolves (returns to 0) | Pruned immediately and persisted in SQLite (`accepted_position_diffs`) so a later recurrence halts even across restarts |
| The broker cannot be read | Nothing changes; updates are kept and the next try waits longer each time |
| A Halt is waiting | Reconciliation stops, the Halt runs, then it starts again |
| New ledger, but the broker has orders or positions | Halt until the operator resumes (`ADR-13`) |

| Persisted across restarts (Migrations 005 and 006) | Effect |
| --- | --- |
| Accepted position differences (`ist_date`-scoped, `clean_exit`) | Survive a **clean shutdown** and a restart on the same IST trading day when `clean_exit` is 1. Startup loads them only in that case, then writes them back with `clean_exit` = 0 before trusting them. If that write fails, the account does not start. After the flag is cleared, a crash or a prune that never lands leaves the next start empty, so the same mismatch halts again. They expire on the next IST day and are removed as soon as the difference returns to zero |
| Trading lock (`SEC-2`, `trading_lock_state`) | Manual or idle lock survives daemon restarts and withdraws queued Entry orders until unlocked with OS device authentication (`tt risk unlock --confirm --note "..."`) |

| Lost at restart | Effect |
| --- | --- |
| Waiting times after failures | The first attempt is made at once |
| Commands still in the queue | Never started; the client sees a lost connection (exit 7 if the command could have changed an order) |

Flatten sessions keep their pricing, so a confirmed limit price is still a limit price after a restart.

## Market history failures

A flush reports the first backend failure since the previous flush. A later successful flush does not restore lost observations. Inspect `tt doctor` for cumulative errors and queue drops. Execution recovery uses the SQLite ledger independently of market history.

## Not covered yet

- A modify that changes only validity or market protection, whose reply is lost, needs an operator
  until the broker snapshot carries those fields.
