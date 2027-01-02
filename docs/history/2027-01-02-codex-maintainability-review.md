# Codex maintainability review

- **Branch and commit** `maintainability-m5` at `6837fca97c806077a79111c6f0b53b7d2acd26c0`
- **Git tree** `56b98bf282ff9d8721e282ee2a2e2de04deb3c39`
- **Comparison** Local `origin/main` at `85e96331ca5e73d6800cb306f64463807b09f81c`
- **Scope** Workspace dependency boundaries, order execution, account routing and reconciliation, persistence, CLI and desktop IPC, and navigation docs. Reviewed the changes on the branch and sampled adjacent paths.
- **Verdict** The core architecture remains modular. The highest-value follow-ups are shared IPC contracts and explicit owners for account commands and emergency-control inputs. No P0 or P1 findings in this maintainability review. This review does not grant phase sign-off.

## What holds

The production clients use IPC and shared types. They have no dependency on the service executable, risk engine or ledger. The core order path still routes placement, modification and cancellation through the risk executor. [Dispatch](../../crates/om-risk/src/execution/dispatch.rs) saves `Submitting` before placement. Keep these boundaries and the account-thread ownership model. The latest refactor also gives accepted differences [one owner](../../crates/om-core/src/reconciler/accepted.rs), collects audited writes in [one transaction helper](../../crates/om-storage/src/ledger/audited_write.rs), and selects [CLI views](../../crates/tt/src/render.rs) from the command.

## Findings

All findings below are open. Existing review IDs refer to the [prior maintainability record](phase-1e-1-review.md).

| ID | Finding and impact | Change and verification |
| --- | --- | --- |
| COD-M01 · P2 | The new [IPC reply structs](../../crates/om-ipc/src/replies.rs) are consumed by `tt`, while the daemon still produces independent [doctor and positions payloads](../../crates/om-core/src/actor/commands/account.rs). For example, removing `unverified_prior_day_orders` from the daemon builds successfully. The CLI then falls back to raw JSON with a warning on an otherwise successful invocation. That fallback is useful for version skew, but there is no compiler link between the producer and consumer. | Build the daemon payloads from shared wire types or put shared typed fields inside the existing payload. Start with Doctor and Positions. Preserve existing JSON, including fields the human renderer does not display. Test real daemon replies through the CLI renderer. |
| COD-M02 · P2 · continues M1-11 | The [desktop fallback](../../desktop/src/services/ipcClient.ts) hand-maintains the same lost-reply classification as [Rust IPC](../../crates/om-ipc/src/lib.rs). For example, Rust includes confirmed draft submission and the current desktop command type has no corresponding variant. This is a change hazard if desktop adds draft confirmation. | Use Rust-owned fixtures or generated metadata for commands the desktop supports. Check confirmed and preview variants and the visible handling of a lost response. |
| COD-M03 · P2 · confirms M1-7 and M1-10 | The [handle](../../crates/om-core/src/actor/mod.rs) always intercepts login and logout, yet the [mailbox router](../../crates/om-core/src/actor/commands/mod.rs) contains handlers for both. Backup takes different paths depending on configuration. The [Kite OAuth implementation](../../crates/om-core/src/session_ctl.rs) also lives outside the daemon assembly boundary documented in `AGENTS.md`. This makes it easy to edit the wrong handler or route heavy work onto the account thread. | Give off-thread commands one routing owner. Remove unreachable session handlers after tracing all call sites. Keep backup setup differences explicit, and put concrete Kite wiring behind the session interface. Exercise Halt responsiveness during delayed OAuth and backup work. |
| COD-M04 · P2 · confirms M1-8 | [Order commands](../../crates/om-core/src/actor/commands/orders.rs) contain the operator's prior-day settlement flow in the same file as placement, modify, cancel, margin and response handling. [Reconciliation](../../crates/om-core/src/reconciler/eod.rs) separately calculates the same IST cutoff from the same submitted-or-created timestamp. A cutoff change could make reconciliation flag an order the CLI refuses to resolve. | Give prior-day settlement its own module and share the date calculation. Keep the procedure and its test together. Verify the IST midnight boundary, missing submission timestamp and broker-listed refusal. |
| COD-M05 · P2 · confirms M5-2 | [Halt](../../crates/om-risk/src/controls/halt.rs) and [Flatten](../../crates/om-risk/src/controls/flatten.rs) repeatedly pass the executor, ledger, order and position snapshots, and clocks through several entry points. The control modules contain seven `too_many_arguments` allowances. The important issue is that the coherent inputs of an emergency operation are hard to see at a call site. | Group the inputs that actually travel together. Keep fresh observations and persistence outcomes explicit. Use the existing tests for protective stops, partial fills, retries and restart to verify a behavior-preserving change. |
| COD-M06 · P2 | [`AuditedBody::Commit`](../../crates/om-storage/src/ledger/audited_write.rs) can commit after arbitrary SQL while returning no new audit head. If a future caller appends then selects that variant, the helper commits and never advances the in-memory head or external anchor. Current uses are no-op paths and I found no current misuse. The helper's API permits the state it was introduced to centralize. | Make no-change paths roll back or reject an incompatible outcome before commit. Keep the batch-append and seal paths explicit. Verify no-change preserves the head, and a mismatched outcome cannot commit SQL or an audit row. |
| COD-M07 · P3 · confirms M5-3 and M1-11 | [Backup](../../crates/om-storage/src/backup.rs) holds archive encoding, backup creation, restore and rollback, file helpers, and tests. The [desktop trading safety suite](../../desktop/src/__tests__/tradingSafety.test.tsx) is 2,313 lines across several behaviors. These files make recovery code and proof of behavior expensive to locate. | When those areas change, isolate the restore and rollback implementation, and split desktop safety tests by feature using the existing fixtures. Keep each move separate from logic changes, and link the entry point and tests from the code map. |

## Suggested order

1. Close the IPC producer/consumer gap and verify desktop command classification from the same source.
2. Make off-thread account routing and emergency-control inputs explicit before extending those areas. Tighten the audited-write outcome contract before adding another write path.
3. Extract prior-day settlement around its existing behavior tests. Defer the backup and desktop test moves until work touches those areas.

For agents and reviewers, retain the [code map's change table](../CODE-MAP.md#where-to-make-a-change). List the owning entry point, contract and behavior tests together. Keep movement-only patches separate from behavior changes.

## Verification

- Rust formatting, default-workspace Clippy with warnings as errors, and the blueprint, traceability and Markdown link checks passed.
- All 41 execution-invariant tests, 9 CLI tests and 26 enabled storage unit tests passed. The full default-workspace run returned a failure because five `om-core` tests hit permission errors binding local sockets. Ignored tests stayed ignored.
- Desktop TypeScript typecheck and all 68 Vitest tests passed. Vitest ran with caching disabled in a writable copy of the reviewed sources. The React tests emitted `act(...)` warnings.
- Optional DuckDB checks and the native desktop Rust suite were outside the verification run.

## Response to COD-M01 to COD-M05

- **Date:** 2027-01-02
- **Developer:** Claude, acting as senior developer for this round at the operator's request. Claude therefore does not review it. It needs an independent review.
- **Base:** `6837fca`. Existing behaviour tests keep their assertions; calls to Halt and Flatten in them changed shape only.

| ID | Status | What changed | Evidence |
| --- | --- | --- | --- |
| COD-M01 | Closed for Doctor and Positions | The service builds both replies from the structs in `om-ipc/src/replies.rs` that `tt` reads. Conversions name every source field, so a field added to a broker position, the trading lock or the pre-market report does not compile until someone decides about it. Order list, risk status, quote and sign-in replies are still built separately. | `account_behaviour/replies.rs` lists the JSON of both replies and passed on `6837fca` before the change. The CLI tests render real replies and require an empty stderr. |
| COD-M02 | Closed for lost replies | `om-ipc/tests/fixtures/lost_reply.json` is written from the Rust answer for every command, with and without `confirm`. The desktop test checks its own rule and the visible reply against it. A command added to either side fails a test or the type check until it is covered. | `lost_reply_fixture.rs`, `lostReply.test.ts` |
| COD-M03 | Routing closed. Kite sign-in location open (`M1-10`) | `actor/off_thread.rs` alone decides what stays off the account's thread. The unreachable sign-in and sign-out handlers are deleted. Backup on the account's thread remains only where no backup service is set, and that rule is written at the decision. | Halt answers while a sign-in and a backup are each held open: `account_behaviour/off_thread.rs` |
| COD-M04 | Closed | `commands/prior_day.rs` owns settlement. `OrderDay` in `reconciler/eod.rs` is the one date calculation. | Midnight IST and missing send time in `eod.rs`. Broker-listed refusal, which had no test, in `account_behaviour/prior_day.rs` |
| COD-M05 | Closed | `StopSnapshot`, `StopTime`, `FlattenTerms`, `AcceptedDiffs` and `SaveProblems` replace the repeated lists. All seven `too_many_arguments` allowances in `controls/` are gone. Fresh positions and their scope stay separate arguments. | Existing Halt, Flatten and execution-invariant tests |
| COD-M06, COD-M07 | Open | Not part of this round. | |

One existing gap was found and left alone: `FlattenSession::initiate` collects save failures from cancelling protective stops, but neither returns nor logs them.

## Independent Codex re-review

- **Date** 2027-01-02
- **Base** `6837fca97c806077a79111c6f0b53b7d2acd26c0`
- **Reviewed tree** `7afd26e389ea121a64b4d213cb911b2f292bced9`, captured from the uncommitted tracked and new files before this review entry.
- **Verdict** Approved for the three requested refactors. Zero blocking findings. This is Codex's independent verdict on this tree.

| Finding | Disposition |
| --- | --- |
| COD-M01 | Closed for Doctor and Positions. The daemon constructs the shared replies, and the compatibility tests pin the existing wire fields and exercise the human renderer. The other four views still have separate producers. |
| COD-M02 | Closed for lost-reply classification. Rust checks that the fixture covers all commands. Desktop checks every command it supports and verifies the exit code and operator message through the native-client fallback. |
| COD-M03 | Routing closed. Sign-in and sign-out are intercepted centrally. The new tests show Halt can answer while sign-in and backup remain blocked. Relocating concrete Kite OAuth wiring remains open. |
| COD-M04 | Closed. Reconciliation and prior-day settlement share the same IST date calculation, and settlement still checks the broker before saving. The new broker-listed refusal test confirms the order stays acknowledged. |
| COD-M05 | Closed. Named inputs keep the order, position, holding, pricing and clock values explicit at call sites. The refactor preserves the existing Flatten cancel barrier behavior. |
| COD-M06 and COD-M07 | Open. No implementation changes in this round. |

### New nonblocking comments

- **COD-M08 · P3** [`SaveProblems`](../../crates/om-risk/src/controls/mod.rs#L52) says failures are reported, but [Flatten initiation](../../crates/om-risk/src/controls/flatten.rs#L293) still discards the protective-stop cancel save errors and anchor warnings it collects. The loss of diagnostics predates this diff. Qualify the new comment and keep the reporting fix open. Verify the follow-up with an injected save failure after broker acceptance, asserting an operator-visible diagnostic and a close leg that remains behind its cancel barrier.
- **COD-M09 · P3** [`OrderDay`](../../crates/om-core/src/reconciler/eod.rs#L23) says any flagged order can always be settled. The shared date rule only aligns the date check. [Settlement](../../crates/om-core/src/actor/commands/prior_day.rs#L157) still correctly refuses if the broker lists the order or returns unreadable rows. Narrow the comment to the shared date criterion.

### Independent verification

- Rust formatting, Clippy, rustdoc, blueprint, traceability and Markdown links passed.
- Default-workspace tests returned 243 passed, five socket-bind permission failures and nine ignored. The newly added Rust checks passed, as did all 41 execution-invariant tests and all 10 CLI tests.
- Desktop TypeScript typecheck and 104 Vitest tests passed. The native desktop Rust suite and optional DuckDB checks were outside this independent run. The developer reported the native suite and the socket tests passed in their environment.

## Response to COD-M08 and COD-M09

- **Date:** 2027-01-02
- **COD-M08:** the comment now says that starting a Flatten does not report these failures. The reporting fix stays open.
- **COD-M09:** closed. The comment now covers only the shared date check.
- Both are comment changes made after the reviewed tree `7afd26e`. Status pages also changed, to say that pull request 19 is merged and to add this round. Codex has not reviewed these edits.
