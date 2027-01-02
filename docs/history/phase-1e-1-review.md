# Phase 1E-1 — Desktop terminal core

- **Branch:** `phase-1e-1` (from `main` @ `dfc7e67`)
- **Date:** 2027-01-02
- **Status:** Implemented, locally verified, and **APPROVED by both Claude CLI and Codex CLI (0 blocking)** on tree `8d464aa88399`. Signed off on 2027-01-02 and merged in pull request 17.
- **Trading:** paper only. The desktop holds no broker credentials.

## 1. Deliverables

| Area | What landed | Where |
| --- | --- | --- |
| IPC, backwards compatible | Optional instrument-search `expiry` and `strike`. `QuotesBatch` does not fail the batch when one symbol has no tick. Candle `include_incomplete` defaults to `false`, so `tt` is unchanged | `crates/om-ipc/src/lib.rs`, `crates/om-core/src/server.rs` |
| Tauri shell | Standalone crate, excluded from the root workspace. Socket IPC only, multi-window, global Halt, exit `7` when a mutating reply is lost | `desktop/src-tauri/` |
| React terminal | Layouts, themes, link groups, command palette, shortcuts, watchlists, 5-level depth, preview-first Paper ticket, blotter, health | `desktop/src/` |
| Order latch | Local reservation plus a native file reservation. Confirm waits until this window's owner lock is acknowledged. It does not send if the ticket unmounts, the draft changes, or the linked symbol changes after the click. A typed or palette symbol that already differs from the link group still sends | `desktop/src-tauri/src/lib.rs`, `desktop/src/components/panels/OrderTicketPanel.tsx`, `desktop/src/state/desktopWindows.ts` |

Not in this slice: chart indicators (`CHT-1..3`) and alerts (`ALT-1..2`, `ALT-4`). The chart slot is a preview shell.

## 2. Review

Root verification on every round: `cargo fmt --all -- --check`, `cargo clippy --all-targets --locked --offline -- -D warnings`, `cargo test --locked --offline`, `cargo doc --no-deps --locked --offline`, `blueprint_index.py --check`, `traceability.py --check`, `check_links.py`.

The desktop crate is outside that workspace gate. On the approved tree, desktop `cargo clippy --all-targets --offline -- -D warnings` passed, and `npx vitest run` passed **62** tests. Filtered desktop Rust tests covered the owner lock, a probe error that is not owner death, and a second registration of the same label.

`desktop` `cargo test --lib` still fails one pre-existing test, `socket_returning_malformed_json_maps_mutating_order_to_exit_7`. Under `$TMPDIR` the socket path is longer than the macOS `SUN_LEN` limit (104). That test was not part of this latch work and was left unchanged.

| Round | Tree | Claude | Codex |
| --- | --- | --- | --- |
| 1 | `6adee28cc9fa` | Changes (12) | Changes (15) |
| 2 | `04aa4b538087` | Changes (5) | Changes (9) |
| 3 | `e8a78cd84887` | Changes (4) | Changes (5) |
| 4 | `f977f0942b2e` | Approved (0) | Changes (4) |
| 5 | `2c32e08c2a57` | Changes (2) | Changes (3) |
| 6 | `97293b23904e` | Changes (1) | Changes (3) |
| 7 | `0117c0a3c9d1` | Approved (0) | Changes (1) |
| 8 | `e15fd58d3045` | Changes (1) | Changes (2) |
| 9 | `e3fa79615ee9` | Approved (0) | Changes (2) |
| 10 | `7041b514ad20` | Approved (0) | Changes (1) |
| 11 | `be1087a2f877` | Approved (0) | Changes (2) |
| 12 | `a423074b77d6` | Approved (0) | Changes (1) |
| 13 | `ba95831968e0` | Changes (1) | Changes (3) |
| 14 | `ad2632666b47` | Approved (0) | Changes (1) |
| 15 | `9395b1878005` | Changes (1) | Changes (1) |
| 16 | `8d464aa88399` | **Approved (0)** | **Approved (0)** |

Rounds 9–16 kept a pending reservation until native code could see the owner, then stopped a confirm from sending after the ticket changed. The last fix records the linked symbol at the click and refuses only if that link changes afterwards.

## 3. Still required before the next phase

Completed. The operator signed off on 2027-01-02 and pull request 17 is merged. See section 7.

## 4. Maintainability review (Claude, senior reviewer)

- **Date:** 2027-01-02
- **Reviewed:** the whole workspace at `e76f714`, with most attention on `8aae967..e76f714` (Phases 1F and 1E-1)
- **Question:** is the code still modular, is the architecture still clean, and can people maintain it?
- **Verdict: changes requested. 4 blocking, 7 not blocking.** The Rust crates keep their boundaries. The desktop does not yet have internal boundaries, and `om-core` has started to collect unrelated work in its central files.

This was not a full line-by-line correctness audit. `om-domain`, `om-risk` and `om-broker` were checked for structure, not re-read in full.

### What holds

- Crate dependencies match the arrows in [CODE-MAP.md](../CODE-MAP.md). `tt` and the desktop shell use `om-ipc` and do not link `om-core` outside tests.
- Orders still go through `AccountExecutor`. New slow work (sign-in, backup, device authentication) runs away from the account's thread, so Halt stays responsive.
- `reconciler/eod.rs`, `actor/lock_state.rs`, `device_auth.rs` and `supervise_feed` are small and have one job each. Use them as the pattern for the fixes below.

### Checks run on `e76f714`

| Check | Result |
| --- | --- |
| Root format, clippy, tests, rustdoc and the three document scripts | Passed. Tests marked `ignored` were not run |
| Desktop `tsc --noEmit`, `vitest run`, clippy | Passed, 62 tests |
| Desktop `cargo test` | **Failed: 10 passed, 1 failed** (`M1-4`) |

### Blocking

| ID | Where | Finding and consequence | Required fix | Status |
| --- | --- | --- | --- | --- |
| **M1-1** | `desktop/src/state/workspaceStore.tsx` (1,237 lines), `desktop/src/components/panels/OrderTicketPanel.tsx:272` (`runConfirm`), `desktop/src-tauri/src/lib.rs:601` (`ipc_call`) | One provider owns preferences, layouts, windows, watchlists, shortcuts, Halt, status polling and the order reservation. Every panel depends on all of it. The reservation protocol, which prevents duplicate orders, is spread over that provider, a React component and a Tauri command, so no single file shows its rules. A layout change can break order safety. The 16 review rounds on this area are evidence of the cost. | Move the reservation protocol to one module with explicit states and no React, for example `services/orderDispatch.ts`. The ticket calls one function and renders the result. Split the provider into preferences and layout, daemon status, and order reservation. In Rust, move `OrderReservationStore`, `DesktopWindows` and the popout code out of `lib.rs` into their own modules. Keep behaviour and existing tests unchanged. | Closed. The confirm rules live in `services/orderDispatch.ts`; the ticket calls that function and renders the result. Preferences and layout, daemon status, and the order latch are separate modules, and the provider still runs the same effects. Rust moves: windows `2d5ac99`, reservation store `0c3dd49`, popout `47eaedf`. Dispatch move `21f9c6b`. Provider split `1c274db`. |
| **M1-2** | `desktop/src/state/workspaceStore.tsx:581-662` | **Two defects, both reproduced with a temporary test.** (a) `listen()` is asynchronous. If the effect is cleaned up before it resolves, the listener is never removed. With a late `listen()`, two `om://unknown-latch` listeners were live while mounted, and five listeners remained after unmount. The stale one has an empty account ID and sets the visible latch to `null`; the correct result then depends on listener order. The native reservation still refuses a second order. (b) One debounce timer serves all windows. When two windows reported bounds within 200 ms, the first one's position was lost. | Put subscriptions in one helper that unsubscribes even when cleanup runs first. Keep one timer for each layout and slot. Add a failing test for each defect first. | Closed. `subscribeUntilCleanup` drops a listener that resolves after cleanup, and each layout and slot has its own bounds timer. Tests: "removes a listener that resolves after its effect has cleaned up" and "keeps every window position when two panels report bounds inside one debounce." Commit `6b18527`. |
| **M1-3** | This file, sections 1 to 3, `phase-1f-review.md`, and comments in `crates/` and `desktop/` | Review findings were not recorded. This file gives counts for 16 rounds but not what was found. Code and tests cite finding numbers such as `X1-14` and `C1-3` 268 times. Of the 69 different numbers, 61 appear nowhere in `docs/`. Numbers also repeat between phases: `C1-8` is feed supervision in `session_ctl.rs` and the Halt alert in `workspaceStore.tsx`. A reader cannot look up why a rule exists. Before `8aae967` there were none. | Replace each number in code with the rule it stands for, or delete it if the comment already says so. Keep requirement and ADR IDs, which resolve. Record the findings of earlier rounds here if they can be recovered; otherwise state that they were lost. From now on, record every comment. | Closed. Comments keep the rule and no longer cite review numbers. Requirement and ADR IDs stay. Filed findings are in section 5 of this file and in section 4 of `phase-1f-review.md`. Commit `3c4c69e`. |
| **M1-4** | `desktop/src-tauri/src/ipc_bridge.rs:220`, `docs/DEVELOPMENT.md` section 2 | The test that proves a garbled reply to an order becomes exit `7` cannot run under a long `$TMPDIR`: `path must be shorter than SUN_LEN`. Section 2 above knew of this and left it. A safety test that is expected to fail hides a real failure. | Use a short socket path in the test. List the desktop checks with the standard verification commands. | Closed. The garbled-reply test binds a socket under `/tmp` and asserts the path is shorter than `SUN_LEN`. Desktop checks are listed in `DEVELOPMENT.md` section 2. Commit `3ece0e1`. |

### Not blocking

| ID | Where | Finding | Suggested fix | Status |
| --- | --- | --- | --- | --- |
| **M1-5** | `actor/runtime.rs:57-64`, `reconciler/cycle.rs:36-38`, `actor/commands/risk.rs:182-184` | Accepted position differences are three loose fields changed from three files. A false instrument named `__SESSION_CLEAN__` is stored in the same map to mark a clean exit. The instrument key is also formatted separately in `cycle.rs` and `positions.rs`; if one changes, accepted positions stop matching. | One `AcceptedDifferences` type that owns the map, date, unsaved flag, expiry and saving. Store the clean-exit mark in its own column. One function builds the key. | Closed. Commit `c2f72e2`. |
| **M1-6** | `actor/runtime.rs:128,335`, `actor/commands/risk.rs:66,104` | The trading lock has the same problem. `TradingLockState` holds the state, but locking, withdrawing queued entries, saving and retrying are repeated by its callers. | One `lock_trading_now(reason)` path and one save method. Move restoring the lock out of `build_runtime` (139 lines). | Closed. Commit `d763fd3`. |
| **M1-7** | `actor/mod.rs:175-430`, `actor/commands/account.rs:61-140` | `AccountActorHandle::execute` now contains sign-in, backup and device authentication. The actor keeps second versions of them: its sign-in and sign-out handlers cannot be reached, because `execute` always answers first, and its backup handlers run only when no backup service is configured. | Move the work to an `off_actor` module. Delete the unreachable handlers. Keep one backup path. | Open |
| **M1-8** | `actor/commands/orders.rs:405-622` | `resolve_prior_day_order` is 218 lines in a 963-line file: validation, broker check, event choice, saving and releasing held symbols. | Move it to `commands/prior_day.rs` in those steps. Share the "is from a prior IST day" rule with `reconciler/eod.rs`. | Open |
| **M1-9** | `om-storage/src/ledger/` | The audited-write sequence (check integrity, copy key and head, transaction, append, commit, update head, save anchor) is written out 14 times, up from 9. A missed step would weaken the audit chain. | One `audited_write(event, payload, work)` helper. | Closed. Commit `42cca55`. |
| **M1-10** | `session_ctl.rs`, `main.rs:38` and `main.rs:267` | Kite sign-in sits outside `src/daemon/`, where `AGENTS.md` puts concrete broker code, and the account's status reply names `kite_session`. `main.rs::run` is 187 lines, and argument parsing and restore are also in `main.rs`. | Keep the `SessionController` trait where it is and move the Kite implementation to `daemon/`. Move the one-shot utilities to `daemon/cli.rs`. | Open |
| **M1-11** | `desktop/src/services/ipcClient.ts`, `desktop/src/types/ipc.ts`, `desktop/src/__tests__/tradingSafety.test.tsx` (2,118 lines), `crates/om-core/tests/phase_1f_features.rs` (1,631 lines) | The sample broker for browser preview shares a file with the real client. IPC types and `commandMayChangeOrders` are copied by hand from Rust, and a change in Rust does not fail a TypeScript check. Two test files are too large to navigate, and one is named after a phase. | Move the preview client to its own file. Check the TypeScript types against JSON examples produced by Rust. Split the tests by behaviour. | Open |

Large functions that are acceptable: `Order::apply` (581 lines) is one exhaustive transition table with a matrix test. Splitting it would hide the table.

### Order of work

1. `M1-4` and `M1-2`, which are small.
2. `M1-1`, as moves without behaviour changes, in commits separate from any new feature.
3. `M1-3`, while those files are open.
4. `M1-5` to `M1-11` before the next feature that touches each file.

The next review covers only the fix commits and the open items in this section.

## 5. Recovered review findings

Sections 1 to 3 record round counts. This section records what each round filed, so a comment can be read without a private review number.

### Phase 1E-1

Recovered from `.om/dev-loop/rounds`. Each row is the finding as it was filed. A later round may mark it resolved. The same ID in another phase is a different finding.

| Round | ID | Severity | Issue |
| --- | --- | --- | --- |
| 1E-1 r1 Claude | `C1-1` | P0 | `MalformedResponse` always maps to exit 6, even for a confirmed order, Halt, Cancel or Flatten. A malformed reply arrives only after om-core received the request, so the outcome is unknown. `tt` maps every delivered failure to exit 7 (crates/tt/src/lib.rs:97-103, with a garbled-reply test). The desktop therefore sho... |
| 1E-1 r1 Claude | `C1-2` | P0 | The ticket is not preview-first. Confirm is enabled with no preview and sends `confirm: true` directly; the exit-7 test does exactly this. Editing any field leaves the old preview on screen. A linked symbol change swaps exchange and symbol but keeps the old price, trigger, quantity and preview, so one click can send... |
| 1E-1 r1 Claude | `C1-3` | P0 | Each click generates a new `request_id`, which is neither kept nor shown. After exit 7 the Confirm button is enabled again with the same draft, so a second click sends a new order that the daemon's request-ID replay check cannot recognise. The banner says DO NOT resend, but nothing prevents it. This defeats CLI-6 an... |
| 1E-1 r1 Claude | `C1-4` | P1 | The UI sends validity `"IOC"` or `"TTL"`, but `om_domain::Validity` serialises as `"Day"`, `"Ioc"` or `{"TtlMinutes": n}`. Tauri will reject the command while deserialising it, so IOC and TTL orders cannot be previewed or placed from the desktop. TTL also has no minutes input, so ORD-3 is not met. |
| 1E-1 r1 Claude | `C1-5` | P1 | Several views read fields the daemon does not send. Orders use `filled_quantity`, not `filled_qty`, so fills always show 0. Unknown state is `{"Unknown":{"escalated":..}}`, so it renders as `[object Object]` with no error badge or Cancel button. Position P&L is `total_pnl`, not `pnl`. Funds are under `margins.equity... |
| 1E-1 r1 Claude | `C1-6` | P1 | `invoke` can reject, for example when command arguments fail to deserialise, and no caller catches it. In the ticket and the Flatten, Resume and Unlock modals, `busy` then stays true and no error is shown. A Flatten with a mistyped exchange such as `NES:INFY`, or a non-numeric bounded price, leaves the emergency but... |
| 1E-1 r1 Claude | `C1-7` | P1 | Failed polls are ignored and the last good data stays on screen. If om-core stops, the watchlist keeps old prices with a `Fresh` badge, and the header keeps the last session, halt and lock state. The blotter also keeps old orders and positions with no warning, and on first load it shows `Flat — no open positions` ev... |
| 1E-1 r1 Claude | `C1-8` | P1 | Halt results are not reliably reported (STP-6). Nothing in the frontend listens for `om://global-halt`, so a failed or partial OS-shortcut Halt is silent. For in-app Halt, `ok: true` is titled `HALT Triggered` even if `halt_persisted` is false or `order_outcomes` contains `CancelFailed`; those appear only in raw JSO... |
| 1E-1 r1 Claude | `C1-9` | P1 | Global Halt can be disarmed silently. Registration removes the existing shortcut before adding the new one, and the frontend discards any error, so an OS conflict leaves no global Halt and no warning. The shortcut editor also saves on every keystroke: deleting the last character of `CmdOrCtrl+Shift+H` stores a modif... |
| 1E-1 r1 Claude | `C1-10` | P1 | `buy`, `sell` and `cancel_all` are shown as configurable shortcuts with default keys, but the key handler implements only halt, palette, flatten and lock. An operator who presses Cmd+Shift+C in an emergency gets no action and no message, and may believe all orders were cancelled. |
| 1E-1 r1 Claude | `C1-11` | P1 | Windows do not share state. A popout receives only its panel type and link group, then starts from hard-coded symbols, so popping out a ticket showing TCS in Group A opens a live ticket for INFY. Later link changes do not cross windows, which breaks WSP-3 on several monitors. Each window also writes its whole prefer... |
| 1E-1 r1 Claude | `C1-12` | P1 | `close()` clears the note but not `symbolsInput` or `limitsInput`, and the component stays mounted. After one selective Flatten, or a cancelled one, the next Flatten opens with the old symbol filter and limit prices. In an emergency, Confirm would then close only that subset or use outdated bounded prices. |
| 1E-1 r1 Claude | `C1-13` | P2 | The panel sends the whole watchlist in one `quotes_batch`, but the daemon rejects more than 200 instruments. Adding item 201 makes every poll fail, and the panel gives no reason. |
| 1E-1 r1 Claude | `C1-14` | P2 | On a symbol change the previous quote stays until the new reply arrives. Clicking a level in that gap prefills the new symbol with the old symbol's price. |
| 1E-1 r1 Claude | `C1-15` | P2 | Failed cancels appear in a green `ok` alert. `config_error` from the runtime environment is never shown, so an invalid OM_DEMO/OM_HOME setup looks like missing data. |
| 1E-1 r1 Claude | `C1-16` | P2 | The status page still lists the desktop as planned and `desktop/` as `to create`. The development guide and code map do not mention it. Because the crate is excluded from the root workspace, the standard cargo checks do not cover the Tauri bridge or the frontend tests. |
| 1E-1 r1 Codex | `X1-1` | P0 | A malformed or truncated reply arrives after the daemon received the command, but the bridge reports exit 6 even when the command may have changed orders. The outcome is unknown and requires exit 7 under invariant S9. |
| 1E-1 r1 Codex | `X1-2` | P0 | Exit 7 displays a warning and re-enables Confirm. Clicking again generates a fresh request ID, so the daemon can place a second order for the same intent. |
| 1E-1 r1 Codex | `X1-3` | P1 | Every window starts with an actionable PAPER-DEFAULT account before runtime configuration resolves. With a different configured account, an early Halt or order can target PAPER-DEFAULT if both actors are running. |
| 1E-1 r1 Codex | `X1-4` | P1 | Confirm is enabled without a preview and stays enabled after order terms change. A delayed preview can also show results for a different draft from the one Confirm sends. |
| 1E-1 r1 Codex | `X1-5` | P1 | A delimiter-only symbol list becomes an empty array, which the daemon interprets as all positions. Delimiter-only bounded limits similarly fall back to default pricing, and a canned note satisfies the daemon's bounded-limit audit requirement. |
| 1E-1 r1 Codex | `X1-6` | P1 | Rebinding removes the working OS shortcut before the replacement is known to work. If the OS refuses it, the UI silently keeps the new setting. No renderer consumes the native Halt result, so a failed background Halt or partial cancellation can go unseen. |
| 1E-1 r1 Codex | `X1-7` | P1 | On symbol change, the old ladder stays clickable under the new symbol until its quote returns. Clicking a level prefills the new instrument with the previous instrument's price. |
| 1E-1 r1 Codex | `X1-8` | P1 | The ticket sends "IOC" and "TTL", but Rust expects "Ioc" and a tagged TtlMinutes value. Both choices fail native deserialization, and the ticket stays busy when invoke rejects. |
| 1E-1 r1 Codex | `X1-9` | P1 | Positions start empty and failed reads are ignored. The blotter displays “Flat — no open positions” before the first successful read and can keep showing flat after losing the daemon. |
| 1E-1 r1 Codex | `X1-10` | P1 | Preview fixtures mask production wire mismatches. The daemon returns filled_quantity, total_pnl, margins.equity, dropped_ticks, and a string-valued feed_health. The desktop consequently shows zero filled quantity, missing P&L and funds, zero dropped ticks, and a healthy feed as down. |
| 1E-1 r1 Codex | `X1-11` | P1 | Popouts start a separate workspace store and receive only the panel type and link-group letter. They open with default symbols, ignore linked selections, and remain duplicated in the main grid. Named layouts cannot restore detached panels or their sizes. |
| 1E-1 r1 Codex | `X1-12` | P1 | Adding the 201st symbol makes every quote poll fail the daemon's 200-item cap. Failures are discarded, so quotes from earlier polls can stay marked Fresh indefinitely. |
| 1E-1 r1 Codex | `X1-13` | P1 | The new low-priority batch caller can race an account subscription. The check and insert use separate locks, so a Watchlist request can overwrite OpenPositionOrOrder priority and evict that symbol's feed at capacity. |
| 1E-1 r1 Codex | `X1-14` | P1 | Buy, sell, and cancel-all shortcuts are editable but have no handlers. Palette orders only set a prefill, so running Buy from a layout or popout without a ticket closes the palette without opening one. |
| 1E-1 r1 Codex | `X1-15` | P1 | An explicit invalid exchange silently becomes NSE. A typo such as NSEE:INFY can therefore produce a valid order draft for an unintended venue. |
| 1E-1 r2 Claude | `C2-1` | P1 | `requestId` changes only on success, prefill, linked symbol change or latch reset. Edits and definite refusals keep the old ID. om-core stores risk-blocked, warning-draft and broker-rejected orders under that ID. If the operator corrects the price or quantity and confirms again, the daemon returns REQUEST_ID_REUSED.... |
| 1E-1 r2 Claude | `C2-2` | P1 | Successful polls now merge into the previous quotes with `{ ...prev, ...nextQuotes }`. When the daemon succeeds but lists a symbol in `missing`, for example after an om-core restart before its first tick, the old quote stays with its old `Fresh` badge and no error. The previous code replaced the map, so this is a re... |
| 1E-1 r2 Claude | `C2-3` | P1 | The symbol filter allows `&`, but the value is put into the query string without encoding. Popping out `M&M` gives `sym=M&M`, which URLSearchParams reads as `M`; `J&KBANK` becomes `J`. The new ticket or depth window then opens on the wrong symbol. Characters outside the filter, such as spaces in index names, are sil... |
| 1E-1 r2 Claude | `X1-14` | P1 | Palette and shortcut orders still do not reliably open a filled ticket. In Tauri, a layout without a ticket opens a popout with only the symbol; the prefill stays in the original window. `SELL TCS 5 LIMIT 3900` therefore opens a BUY ticket for quantity 1 with no price. In a popout, `hasTicket` checks the saved main-... |
| 1E-1 r2 Claude | `X1-11` | P1 | Symbol passing and link sync are fixed, but the layout part of this finding is not. Popped-out panels remain in the main grid, and named layouts do not record detached panels, window positions or sizes. A multi-monitor workspace cannot be saved or restored, which WSP-1 requires. The resolution notes do not mention o... |
| 1E-1 r2 Claude | `C2-4` | P2 | The exit-7 text says `DO NOT resend this order` for Halt and Cancel too, which may discourage an operator from repeating an unconfirmed Halt. Separately, a Flatten reply with `ok: true` shows no warning when it contains `flatten_error` or blocked legs; these appear only in raw JSON. |
| 1E-1 r2 Codex | `C1-3` | P0 | The exit-7 latch lives in one window's provider. Another ticket window or an app restart can submit the same unresolved order under a fresh ID. Even in the original ticket, clearing the latch preserves the exact draft and gives it a new ID. |
| 1E-1 r2 Codex | `C1-2` | P0 | Edits never advance the preview sequence or discard the saved preview. Changing a field and reverting it re-enables Confirm on the old preview, and a reply received during an edit can be revived the same way. |
| 1E-1 r2 Codex | `C1-8` | P1 | The native Halt result shares one modal slot with other operations. For example, Unlock waiting on device auth can finish after a partial Halt result arrives and close that warning before the operator sees it. |
| 1E-1 r2 Codex | `C1-9` | P1 | The editor persists the new Halt binding and reports Saved before native registration succeeds. If the OS rejects it, the old binding remains armed only for the current process, the conflict checker treats the old key as free, and a restart loads the rejected binding. |
| 1E-1 r2 Codex | `X1-9` | P1 | All tabs share one load state and outstanding replies survive tab changes. A delayed Orders success can clear a Positions failure and make cached empty positions render as Flat again. |
| 1E-1 r2 Codex | `X1-12` | P1 | A successful batch can omit previously quoted symbols in its missing list. The merge retains their old prices and clears their failure markers, so they can remain Fresh indefinitely after a daemon restart or instrument removal. |
| 1E-1 r2 Codex | `X1-11` | P1 | Popouts interpolate symbols into query parameters without encoding. An instrument such as M&M opens as M. Popouts also still clone panels, and saved layouts cannot restore their placement or size. |
| 1E-1 r2 Codex | `X1-14` | P1 | The native fallback sends only exchange and symbol to the new window, losing the palette draft's side, quantity, price, and validity. From a non-ticket popout, a ticket in the selected layout also makes the helper skip opening a window even though no ticket is mounted there. |
| 1E-1 r2 Codex | `X2-1` | P1 | Cancel All reduces every successful envelope to ok: true. A deferred cancellation can return broker_accepted: false with no error, so the result hides that an in-flight order may still execute. |
| 1E-1 r3 Claude | `C3-1` | P1 | Editing any field, or a linked symbol change, while Confirm is in flight runs the draft-change effect, which sets busy=false and rotates request_id. Inputs are not disabled while busy. The operator can preview and confirm again under a new ID before the first order's outcome is known (up to the 15 s timeout), which ... |
| 1E-1 r3 Claude | `C3-2` | P1 | Every interval poll bumps the sequence and supersedes the outstanding request. If replies take longer than the interval (2 s watchlist, 3 s blotter), every reply is discarded, including timeouts and failures. With a slow or hung daemon, old prices stay marked Fresh and the blotter keeps showing its last ok/Flat stat... |
| 1E-1 r3 Claude | `X1-11` | P1 | Detached layout restore is still incomplete. (a) In a custom layout saved with a detached panel, re-attaching or closing the window deletes only the map key, so activeLayout falls back to the saved p.detached and the panel stays hidden and cannot be docked. (b) No startup path reopens detached windows, so after a re... |
| 1E-1 r3 Claude | `X1-14` | P1 | Prefill is still lost when the layout's ticket is detached. hasTicketHere is then false, so a second panel-order_ticket window opens while the existing detached ticket receives om://ticket-prefill and removes PREFILL_KEY before the new window mounts. The newly focused ticket can open with defaults (BUY, qty 1, no pr... |
| 1E-1 r3 Claude | `C3-3` | P2 | All windows read-modify-write one shared prefs blob, and every window handles each om://panel-bounds event. Concurrent writes can overwrite one another, including the exit-7 latch stored in latchedUnknownByAccount. |
| 1E-1 r3 Codex | `C1-3` | P0 | The ticket records an unresolved intent only after receiving exit 7. If the desktop exits after dispatch but before that reply, it can restart and place the same intent with a fresh ID. Editing during confirmation also clears the shared busy flag, allowing another submission while the first is unresolved. |
| 1E-1 r3 Codex | `X1-11` | P1 | Re-attach only deletes a bounds entry and leaves the native window open. For a saved layout, the grid then falls back to the saved detached value and still hides the panel. On app startup, saved detached panels are hidden but their windows are only recreated when a layout is explicitly selected. |
| 1E-1 r3 Codex | `X1-14` | P1 | Every order-ticket popout consumes the same unaddressed prefill broadcast. With a detached ticket already open, a palette order from another window can overwrite that ticket's draft while also opening the standalone ticket. |
| 1E-1 r3 Codex | `X2-1` | P1 | The daemon returns withdrawals as `status: "withdrawn"`, but the classifier checks `withdrawn` and `outcome`. A local withdrawal is therefore reported as broker-accepted, and any unrecognized successful payload also takes that branch. |
| 1E-1 r3 Codex | `X3-1` | P1 | Each timer tick invalidates the previous poll before it finishes. With sustained latency above two seconds, watchlist replies and timeouts are all discarded, leaving old quotes marked Fresh. The blotter uses the same pattern at three seconds and can leave an old Flat result visible. |
| 1E-1 r4 Claude | `C4-1` | P2 | clearUnknownLatch removes the account's latch without checking which request owns it. confirmInFlight is local to one ticket, so a second window or a remounted ticket offers Clear Latch while the first Confirm is still pending. If the operator clears it and confirms another order, the first reply can erase the secon... |
| 1E-1 r4 Claude | `C4-2` | P2 | Deleting the active custom layout switches to intraday without reconciling windows: the deleted layout's popouts stay open, and panels detached in intraday can be hidden with no window until the operator clicks Re-attach. Also, when two layouts both detach the same slot ID, the existing window is only focused, so it... |
| 1E-1 r4 Claude | `C4-3` | P2 | The poll effect depends on the identity of wl.items, but every prefs write or storage event re-parses localStorage and creates a new array. Dragging a detached window emits many bounds events, and each one restarts the watchlist poll, sending a burst of quotes_batch calls and discarding the replies. The 10 s age che... |
| 1E-1 r4 Codex | `C1-3` | P0 | The reservation is an unconditional write after a check of window-local state. Two ticket windows can confirm before either sees the other's update, overwrite the reservation, and send distinct IDs. Either reply can then clear the other request's reservation. Storage write failures also leave dispatch enabled. |
| 1E-1 r4 Codex | `X1-11` | P1 | Custom layouts copied from the same preset share slot IDs. Switching between two layouts with the same detached slot reuses the existing native window and only focuses it, leaving the previous layout's bounds, panel type, and link group in effect. |
| 1E-1 r4 Codex | `X1-14` | P1 | A command from a non-ticket popout skips detached-ticket lookup and opens a second ticket even when the active layout already has one. Draft delivery also relies on a one-shot event and a one-time storage read. A draft sent between that read and listener registration can be missed while the window is focused with ol... |
| 1E-1 r4 Codex | `X4-1` | P1 | Sequential batches share one freshness timestamp set when the entire poll finishes. If a later chunk takes 12 seconds, quotes already received from the first chunk are published with a new timestamp and can show Fresh even though they already exceed the UI's 10-second limit. |
| 1E-1 r5 Claude | `X1-11` | P1 | Layout-scoped labels fix the shared-window problem but introduce a regression. Switching layouts closes the old layout's windows, and each close fires Destroyed, which emits om://panel-reattach with the old layoutId. The listener now uses that layoutId and deletes the old layout's detachedByLayout entry. Switching a... |
| 1E-1 r5 Claude | `C1-3` | P1 | The Rust gate stops two different request IDs being in flight together, but the durable latch can still be lost. tryAcquireUnknownLatch is a localStorage read, write and re-read, which is not atomic across windows. If windows A and B confirm nearly together, B can overwrite A's reservation, be refused by the gate, a... |
| 1E-1 r5 Codex | `C1-3` | P0 | The read, write, and verification are separate operations. Two windows can read an empty latch. A can write, verify, and enter the native gate before B overwrites the latch and verifies its own write. The native gate then rejects B, and B clears its matching latch, leaving A's dispatched order with no durable reserv... |
| 1E-1 r5 Codex | `X1-11` | P1 | Switching layouts closes the old layout's windows. Their native Destroyed events are handled as user reattachments and delete the old layout's saved detached entries. Switching back after those events restores the panels docked and loses their bounds. |
| 1E-1 r5 Codex | `X1-14` | P1 | Detached-ticket lookup uses the saved layout's panel types and ignores runtime overrides. If an operator changes a Depth slot to Order Ticket and detaches it, a palette order misses that existing ticket and opens a second one. |
| 1E-1 r6 Claude | `X1-14` | P1 | The fix finds a converted ticket slot through the panelType saved in detachedByLayout, but the om://panel-bounds listener replaces the whole entry with { x, y, width, height }. This contradicts the developer note that panelType and linkGroup are preserved. After the first move or resize of a Depth slot converted to ... |
| 1E-1 r6 Claude | `C6-1` | P2 | Native latch failures are hidden from the operator. clearOrderLatch is not awaited and its errors are ignored, so a failed clear removes the local latch while the native one keeps refusing every order. A corrupt or unreadable latch file is also reported as ORDER_DISPATCH_IN_FLIGHT, and that message is hidden because... |
| 1E-1 r6 Claude | `C6-2` | P2 | OrderReservationStore loads the file once and then trusts its in-memory map. I found no single-instance guard in src-tauri, so a second desktop process that has already loaded the file would not see the first one's reservation, and its next write would overwrite that record. |
| 1E-1 r6 Codex | `C1-3` | P0 | The reservation mutex and cached map are process-local, and the shell does not enforce a single instance. Two desktop processes can cache the same empty map, persist different request IDs, and both dispatch to the same account. Atomic rename prevents partial writes but does not prevent one process from overwriting t... |
| 1E-1 r6 Codex | `X1-14` | P1 | The bounds handler replaces the entire detached entry with geometry, dropping `panelType` and `linkGroup`. Moving or resizing a converted-and-detached ticket makes palette routing fall back to the original Depth type and open a second ticket. |
| 1E-1 r6 Codex | `X6-1` | P1 | On `ORDER_DISPATCH_IN_FLIGHT`, the ticket retains its own optimistic local reservation even though native refused that request. It never fetches the actual holder, so the rejected draft is displayed as an unresolved dispatch and blocks further previews. |
| 1E-1 r7 Codex | `X7-1` | P0 | The clear command checks the request ID but does not check whether dispatch is still active. A second window exposes Clear Latch after 20 seconds of wall-clock time. A clock jump or delayed dispatch can expose it while the first order is still pending. Clearing the reservation then permits a fresh request ID to reac... |
| 1E-1 r8 Claude | `C8-1` | P0 | In the native app, finish_dispatch removes the reservation before ipc_call returns a success or definite refusal. The ticket then calls clearUnknownLatch, which calls clear_order_latch. manual_clear finds no record and returns false. The new `if (!cleared)` check treats that as a failure and returns before removing ... |
| 1E-1 r8 Codex | `X8-1` | P1 | Native `finish_dispatch` removes the reservation before returning a successful or definite refusal response. The ticket then calls `clearOrderLatch`, which returns false because the record is already gone. The frontend treats that as a clear failure and retains its `in_flight` latch, leaving Preview, Confirm, and Cl... |
| 1E-1 r8 Codex | `X8-2` | P1 | An already-open window that cached another process's `in_flight` reservation never rechecks native liveness when that process crashes. The OS releases the lease and native can report `abandoned`, but the surviving ticket keeps showing a live dispatch and hides Clear Latch until the view is remounted. |
| 1E-1 r9 Claude | `C9-1` | P2 | If clearing the latch fails after the daemon has answered, the ticket shows only the clear error and returns early, so the operator never sees that the order was accepted or why it was refused. This can happen on a storage error, or when another desktop process reserves the account right after this order finishes, b... |
| 1E-1 r9 Codex | `X9-1` | P1 | A refresh applies its native snapshot to whichever local latch exists when the reply arrives. A focus refresh can read an empty store, then return after a ticket has written a new optimistic reservation. The stale null reply deletes that new reservation and can re-enable submission in another window. |
| 1E-1 r9 Codex | `X9-2` | P1 | After a successful order reply, a latch cleanup error returns before the ticket reports the submission or invalidates its preview. If another process acquires the account between native completion and cleanup, the operator sees only a latch error even though the order was submitted. |
| 1E-1 r10 Codex | `X9-1` | P1 | The snapshot check protects reservations written after the read starts. If another window starts refreshing after the optimistic latch is written but before native acquisition, native returns null and the local snapshot still matches. The refresh deletes a reservation for a confirmation that is still pending, allowi... |
| 1E-1 r11 Claude | `C11-1` | P2 | If an order finishes before any window has read its native record, and the sending ticket window is closed before it handles the reply, the local latch stays in_flight with nativeAck=false. The other open windows poll every second but now ignore the empty native read, and Clear Latch is hidden for in_flight. Their t... |
| 1E-1 r11 Codex | `X9-1` | P1 | Every new window calls `refreshNativeOrderLatch(true)`. If a popout opens after another window writes its optimistic latch but before native acquisition, its first read returns null and deletes the pending reservation. The regression test mounts both windows before confirmation, so it misses this path. |
| 1E-1 r11 Codex | `X11-1` | P1 | If a fast dispatch finishes before any native read sees it and latch cleanup fails, its local latch stays `in_flight` with `nativeAck: false`. Later successful empty reads cannot clear it, and the ticket hides Clear Latch. The mounted ticket stays blocked even after native storage recovers. |
| 1E-1 r12 Claude | `C12-1` | P2 | The comment in registerLiveWindow says a failed registration fails closed, but it fails open. If registration fails, the window's ID is never in the registry, so desktop_window_alive returns false and another window may drop that window's unacknowledged latch on an empty native read. The native reservation still blo... |
| 1E-1 r12 Codex | `X9-1` | P1 | Native registration is asynchronous, and confirmation can proceed before it succeeds. If registration is delayed or fails, another webview can get a successful `false` liveness response and delete the sender's pending latch. The registry is also process-local, so a missing ID cannot establish that a sender in anothe... |
| 1E-1 r13 Claude | `C13-1` | P1 | DesktopWindows::register is not idempotent. It opens a new file handle and calls the blocking file.lock() without checking whether this process already holds that window ID. In development, React StrictMode runs the layout effect as register, unregister, register with the same ID. Each register waits for a dynamic i... |
| 1E-1 r13 Claude | `C13-2` | P2 | Confirm now awaits window registration before it sets confirmInFlight. If registration is slow, the ticket stays editable and Confirm stays enabled with no progress shown. A later edit does not cancel the waiting confirm, so the earlier previewed order is sent once registration finishes. Repeated clicks reuse the sa... |
| 1E-1 r13 Codex | `X9-1` | P1 | `Path::exists()` returns false on metadata errors, including permission failures. The owner probe then reports a successful `false`, allowing another window to delete a pending reservation even though it could not determine whether the owner still holds the lock. |
| 1E-1 r13 Codex | `X13-1` | P1 | Confirm checks preview freshness before awaiting registration and leaves the draft editable during the wait. If the operator edits the ticket or changes the linked symbol, the continuation still dispatches the old preview captured by the click. |
| 1E-1 r13 Codex | `X13-2` | P1 | Registering the same window ID twice can block indefinitely on `file.lock()` because the registry still holds the first handle. React Strict Mode can trigger this during setup, cleanup, and setup again. Both asynchronous registrations can reach native code after the cleanup has already run. |
| 1E-1 r14 Claude | `C14-1` | P2 | On a page reload, the old document's unregister call is now queued asynchronously during pagehide, so it may not reach native code. The new document then registers under the same window label, and remember_label replaces the old window ID without releasing its lock. The old ID then looks alive until the process exit... |
| 1E-1 r14 Codex | `X13-1` | P1 | The post-registration check compares draft and preview refs from the original ticket. Switching layouts can unmount that ticket while leaving its window owner registered, so the refs still match and the order sends after the ticket disappears. A linked-symbol change can also escape the check because the ticket suppr... |
| 1E-1 r15 Claude | `C15-1` | P1 | The new check compares the link group's current symbol with the order's symbol, not with the link symbol at the time of the click. The two can legitimately differ. Typing a symbol or changing the exchange in the ticket does not update the link group, so Confirm always fails with 'Linked symbol changed while register... |
| 1E-1 r15 Codex | `X15-1` | P1 | Confirm compares the current linked symbol with the previewed order symbol. An operator can type TCS into a ticket linked to INFY and successfully preview it, but Confirm always refuses it as a link change even though the link never changed. |

96 findings recovered. Rounds with an empty finding list are the rounds that approved, or that filed nothing new.

### Phase 1D sign-off

These six rows are from the Phase 1D sign-off rounds. They are not Phase 1E-1 findings. `C1-1` here is a documentation sign-off gap, not the desktop exit-code finding.

Recovered from `.om/dev-loop/rounds`. Each row is the finding as it was filed. A later round may mark it resolved. The same ID in another phase is a different finding.

| Round | ID | Severity | Issue |
| --- | --- | --- | --- |
| 1D sign-off r1 Claude | `C1-1` | P1 | The sign-off update is incomplete. The DESIGN.md status header still says 'Phase 1D built and merged, awaiting sign-off', contradicting its own roadmap row ('Done, v0.5 / phase1D'). The blueprint still shows Phase 1D as '`main`, untagged' and 'BUILT (CURRENT)', and presents 1E before 1F. Tagging v0.5 now would freez... |
| 1D sign-off r1 Claude | `C1-2` | P2 | The Phase 1D review log's status line still says 'not signed off or tagged', with no pointer to the new sign-off record. README links to both documents side by side. |
| 1D sign-off r1 Claude | `C1-3` | P2 | The DuckDB evidence row uses the shorthand `cargo clippy/test -p om-market-history-duckdb`, which is not a runnable command, unlike the other cargo test rows. This weakens reproducibility of the release record. |
| 1D sign-off r1 Codex | `X1-1` | P1 | The table labels O(1) as the NFR-3 budget. NFR-3 requires 3,000 instruments for a full session without lost updates or growing memory. A 0.40 ms measurement over 3,000 ticks does not verify those conditions or establish asymptotic complexity. |
| 1D sign-off r1 Codex | `X1-2` | P1 | Assigning SEC-2 and SEC-3 to R2 conflicts with their `All` release scope in docs/TRACEABILITY.md:206-207. The CLI-first reorder now also postpones idle locking and encrypted backups past R1. |
| 1D sign-off r1 Codex | `X1-3` | P1 | The README-linked blueprint still calls Phase 1D untagged and presents 1E ahead of 1F. Its roadmap navigation and phase cards repeat the old sequence, so readers see conflicting release plans. |

6 findings recovered. Rounds with an empty finding list are the rounds that approved, or that filed nothing new.

## 6. Maintainability re-review (Claude, senior reviewer)

- **Date:** 2027-01-02
- **Scope:** the fixes for `M1-1` to `M1-4`, commits `efec7ab..20192a5` on the local branch `maintainability-m1`. The branch was not on GitHub and had no pull request when it was reviewed.
- **Verdict:** not approved. `M1-2` and `M1-4` are closed. `M1-1` and `M1-3` are mostly done, but two blocking findings remain, both from moving the confirm sequence. Both are small.

### Checks run on `20192a5`

- Root workspace: `cargo fmt`, `cargo clippy -D warnings`, `cargo doc -D warnings`, the blueprint, traceability and link checks pass. `cargo test`: 234 passed, 9 ignored tests not run.
- Desktop: `tsc --noEmit`, `cargo fmt` and `cargo clippy -D warnings` pass. `vitest`: 64 passed. `cargo test`: 11 passed.

### Earlier findings

| ID | Result | Evidence |
| --- | --- | --- |
| **M1-1** | Partly closed, see `M2-1` | The provider file went from 1,237 to 450 lines and `lib.rs` is now 237 lines. Comparing the Rust lines before and after the moves shows only module headers, imports and reformatted signatures. The confirm sequence is in `services/orderDispatch.ts` without React. Its behaviour changed in two places. |
| **M1-2** | Closed | Both new tests fail on `e76f714` and pass on `20192a5`. |
| **M1-3** | Partly closed, see `M2-2` | No finding numbers remain in `crates/` or `desktop/` source. Apart from comments, commit `3c4c69e` changed only test names and labels. Earlier findings are recorded in section 5 and in `phase-1f-review.md`. |
| **M1-4** | Closed | The test passes under the default macOS `$TMPDIR`. The desktop checks are in `DEVELOPMENT.md` section 2. |

### Blocking

| ID | Where | Finding | Required fix | Status |
| --- | --- | --- | --- | --- |
| **M2-1** | `desktop/src/components/panels/OrderTicketPanel.tsx` (`runConfirm`), `desktop/src/services/orderDispatch.ts` (`confirmPreviewedOrder`) | **The move changed behaviour in the order path. Both changes were reproduced by running one temporary test on `e76f714` and on `20192a5`.** (a) The old code released the ticket in a `finally` block. The new code has none, so if any step throws, the ticket stays on "CONFIRM IN FLIGHT" until it is reopened. The current native client turns call errors into replies, so this is a lost safeguard and not a fault seen in use. (b) When the daemon accepts an order but clearing the reservation fails, the old ticket showed "Order submitted" and dropped the used preview before it read the native reservation again. The new code waits for that read first. While the read is slow or blocked, the operator is not told that the order was accepted. The refused-order path has the same delay. | Put `finally` back around the call. Return the outcome before the native read, or start the read without waiting for it, so the result is shown first. Add a test for each case that fails on `20192a5`. | Closed. A thrown confirm releases the ticket in `finally`. Accepted and refused outcomes are shown, and the used preview is dropped, before the native read. Tests: `releases the ticket when confirm throws`; `shows a submitted order before the native read when latch cleanup fails`; `shows a refusal before the native read when latch cleanup fails`. Commit `df0f1b5`. |
| **M2-2** | `desktop/src/services/orderDispatch.ts` | About 20 comment lines that explained the reservation rules were deleted in the move, not only their finding numbers. Examples: why an exit `7` is always latched even if another window cleared storage; why `not_found` counts as success; why a read that started against an older latch must not overwrite a newer one; when an empty native read may release the latch; why the request ID changes only after a definite refusal. `M1-3` asked for the rule to stay. This is the file where a wrong edit can send an order twice. | Restore each rule beside the code it explains, without finding numbers. `git show 6b18527:desktop/src/state/workspaceStore.tsx` and the ticket at the same commit have the text. | Closed. Each reservation rule sits beside the code it explains, without review-finding numbers. Commit `df0f1b5`. |

### Not blocking

| ID | Where | Finding | Suggested fix | Status |
| --- | --- | --- | --- | --- |
| **M2-3** | `desktop/src/__tests__/` | `orderDispatch.ts` can now be tested without rendering the application, but no test calls it directly. | Test `confirmPreviewedOrder` and `refreshLatchFromNative` directly, one case per outcome. The `M2-1` tests can start this file. | Open |
| **M2-4** | `desktop/src/services/orderDispatch.ts:2` | A service imports from `state/` (`ownerWindowIsAlive`), while `state/` imports from `services/`. The two folders now depend on each other. | Move `desktopWindows.ts` to `services/`. It has no React state. | Open |
| **M2-5** | `desktop/src/state/workspaceStore.tsx`, `orderReservation.ts` | The split hooks return raw setters and timer references, and the provider still holds every effect. `updateUnknownLatch` has no caller outside the provider. | Delete `updateUnknownLatch` and `updateLatchStatus`. Move each effect to its hook when that hook is next changed, with a test. | Open |
| **M2-6** | `docs/CODE-MAP.md:47`, `docs/IMPLEMENTATION-STATUS.md` | The code map still sends readers to `lib.rs` for owner locks and does not list `reservation.rs`, `windows.rs`, `popout.rs` or `orderDispatch.ts`. The status page says Phase 1E-1 is approved and awaiting sign-off, but pull request 17 is merged and this review is open. | Update both in the fix commit. | Closed. `CODE-MAP.md` lists `windows.rs`, `reservation.rs`, `popout.rs`, and `orderDispatch.ts`. `IMPLEMENTATION-STATUS.md` records pull request 17 as merged and this review as open. Commit `df0f1b5`. |

The next review covers only the fixes for `M2-1` and `M2-2`, and any of the other items that are changed with them.

## 7. Maintainability re-review, round 3 (Claude, senior reviewer)

- **Date:** 2027-01-02
- **Scope:** commits `20192a5..30a4a0c`, the head of [pull request 18](https://github.com/puneetvyas/OM/pull/18).
- **Verdict:** approved by Claude. There are no blocking findings. The merge still needs Codex's approval and the operator's explicit sign-off.

### Checks run on `30a4a0c`

- Root workspace: `cargo fmt`, `cargo clippy -D warnings`, `cargo doc -D warnings`, the blueprint, traceability and link checks pass. `cargo test`: 234 passed, 9 ignored tests not run.
- Desktop: `tsc --noEmit`, `cargo fmt` and `cargo clippy -D warnings` pass. `vitest`: 67 passed. `cargo test`: 11 passed.

### Earlier findings

| ID | Result | Evidence |
| --- | --- | --- |
| **M2-1** | Closed | `runConfirm` releases the ticket in `finally`, and shows the outcome before the native read. The three new tests fail on `20192a5` and pass on `30a4a0c`. |
| **M2-2** | Closed | The deleted rules are beside the code they explain, without finding numbers. |
| **M2-6** | Closed for the code map. See `M3-2` for the status page | `CODE-MAP.md` lists the new modules. |
| **M1-1**, **M1-3** | Closed | `M2-1` and `M2-2` were what remained of them. |

`M2-3` to `M2-5` and `M1-5` to `M1-11` stay open and do not block.

### Not blocking

| ID | Where | Finding | Suggested fix | Status |
| --- | --- | --- | --- | --- |
| **M3-1** | `desktop/src/components/panels/OrderTicketPanel.tsx` (`runConfirm`) | The new `catch` block discards the error. If a step throws, the ticket is released but shows no message and logs nothing. The local reservation still blocks a second order, and the current native client does not throw here, so this is not a duplicate-order risk. | Show an error that says the order state is unknown, must not be resent, and should be checked in Orders. Assert that text in the existing "releases the ticket when confirm throws" test. | Closed. A thrown confirm shows `UNKNOWN ORDER STATE: … — DO NOT resend. Check Orders.` That test asserts the text. Commit `a1ed150`. |
| **M3-2** | `docs/IMPLEMENTATION-STATUS.md` | The page says the operator signed off Phase 1E-1 on 2027-01-02. This review found no record of that sign-off; a merged pull request is not one. | The operator confirms it, and the confirmation is recorded in this file. Otherwise restore "awaiting sign-off". | Closed. The operator confirmed in this session that they signed off Phase 1E-1 on 2027-01-02. The status page stays as signed off. |

## 8. Codex review of pull request 18

- **Date:** 2027-01-02
- **Scope:** pull request 18, branch `maintainability-m1` at `e1416ed`, against `origin/main` (`efec7ab`).
- **Verdict:** changes requested. `blocking_count` is 1. Codex did not approve this tree.
- **Summary:** At `e1416ed`, the thrown-confirm path displays an unknown-outcome warning but can lose the reservation when the sending window closes. A read-only probe reproduced the latch loss.

### Blocking

| ID | Severity | Where | Finding | Required fix | Status |
| --- | --- | --- | --- | --- | --- |
| **X1-1** | P1, correctness | `desktop/src/services/orderDispatch.ts:373-391` | If placement rejects after native code accepts the order and removes its reservation, the ticket shows an unknown-outcome warning while the persisted latch remains `in_flight`. Once the sending window closes, an empty native read deletes that latch and allows the operator to submit the same trade under a fresh request ID. | Handle placement rejection in `confirmPreviewedOrder` through the same durable unknown-outcome path as exit 7. Extend the throw test to reopen the ticket with an empty native store and verify that confirmation stays blocked until the operator clears the latch. | Closed. A thrown placement forces the latch to `unknown` on the same path as exit 7. The throw test reopens the ticket against an empty native store and keeps confirm blocked until the operator clears the latch. Commit `578a558`. |

Codex reported no resolved or unresolved prior finding IDs. The pull request is not merged.

## 9. Re-review of pull request 18 at `538e77f`

- **Date:** 2027-01-02
- **Scope:** pull request 18, branch `maintainability-m1` at `538e77f`, against `origin/main` (`efec7ab`). Claude reviewed the delta since `30a4a0c`. Codex reviewed the delta since `e1416ed`.
- **Claude verdict:** approved. `blocking_count` is 0. Claude resolved `M3-1` and `M3-2`, and reported no unresolved prior finding IDs.
- **Codex verdict:** changes requested. `blocking_count` is 1. Codex did not approve this tree. Codex resolved no prior finding IDs and left `X1-1` unresolved.
- **Claude summary:** M3-1 and M3-2 are resolved. A thrown placement now takes the same durable unknown-latch path as exit 7, keeps its request ID, and stays blocked across a ticket remount with an empty native store; one non-blocking docs inconsistency remains.
- **Codex summary:** X1-1 remains unresolved on `538e77f`. An empty native store preserves the new unknown latch, but a native read while the order is still in flight can make the next empty read erase it.

Desktop `tsc --noEmit` passed and `vitest` passed 67 tests on this tree before the review. Rust was not re-run. The last root `cargo test` on `30a4a0c` was 234 passed and 9 ignored, and desktop `cargo test` was 11 passed.

### Blocking

| ID | Severity | Where | Finding | Required fix | Status |
| --- | --- | --- | --- | --- | --- |
| **X1-1** | P1, correctness | `desktop/src/services/orderDispatch.ts:277-290` | After placement throws, a surviving window can read the same request's live native reservation and overwrite the durable unknown latch with in_flight and nativeAck=true. If native then accepts the order and removes its reservation, the next read clears the local latch without operator confirmation. A read-only probe reproduced this sequence. | Preserve the locally recorded unknown outcome when refreshing the same request's native reservation, and keep the native live-lease check for operator clears. Extend the throw test to return a matching in_flight reservation followed by null after the sender closes, and assert that the latch remains until the operator clears it. | Closed. Native refresh keeps a same-request unknown latch, and a later empty read does not drop it. Commit `828d978`. |

### Not blocking

| ID | Severity | Where | Finding | Suggested fix | Status |
| --- | --- | --- | --- | --- | --- |
| **M4-1** | P2, docs | `docs/DESIGN.md:513`; `docs/history/README.md:18`; `docs/history/phase-1e-1-review.md:5,48-50` | Section 7 now records the operator's Phase 1E-1 sign-off and IMPLEMENTATION-STATUS.md agrees, but the DESIGN.md roadmap row, the history index and the review file's own status header still say the phase is awaiting sign-off. Section 3 of the review also still lists sign-off and merge as required. Readers get conflicting release status. | Update the DESIGN.md row, the history README row and the review status header to say signed off on 2027-01-02 and merged in pull request 17. Mark section 3 as completed, pointing to section 7. | Closed. Commit `75514e8`. |

The pull request is not merged.

## 10. Loop review of the remaining X1-1 hole

- **Date:** 2027-01-02
- **Scope:** the fix on `maintainability-m1` after `3026ee3`, reviewed by the loop as phase `pr18-x1`. The approved tree is commit `828d978`.
- **Round 1 verdict:** changes requested. Claude approved with no blocking findings. Codex `blocking_count` is 1.
- **Round 1 Claude summary:** The X1-1 hole is closed: a native in_flight read no longer overwrites a local unknown latch for the same request, so a later empty read cannot drop it. Operator clear still goes through native manual_clear, which refuses while the dispatch lease is live. The updated test covers the live read, the refused clear and the later empty read.
- **Round 1 Codex summary:** The refresh path preserves the unknown latch and still delegates operator clear to native. Rejected-dispatch reconciliation can still downgrade the latch and let a later empty read drop it.
- **Round 2 verdict:** approved by Claude and Codex on the same tree. `blocking_count` is 0 for both. Claude resolved `X1-1` and `C1-1`. Codex resolved `X1-1`. Neither reported an unresolved prior finding.
- **Round 2 Claude summary:** X1-1 is resolved: refresh and rejected-confirm reconciliation now share one guard, so a live native in_flight read cannot downgrade a same-request unknown latch in either path. The new test covers the reconcile race and the later empty read, and I found no new defects.
- **Round 2 Codex summary:** Refresh and rejected-dispatch reconciliation now preserve a same-request unknown latch through live and empty native reads. Regression coverage also verifies that operator clear is refused while the dispatch lease is live.

Desktop `tsc --noEmit` passed and `vitest` passed 68 tests. The loop verify passed: fmt, clippy, root `cargo test`, rustdoc, blueprint, traceability, and links.

### Round 1, not blocking

| ID | Severity | Where | Finding | Suggested fix | Status |
| --- | --- | --- | --- | --- | --- |
| **C1-1** | P2, tests | `desktop/src/__tests__/tradingSafety.test.tsx:1826` | The test name "releases the ticket when confirm throws" no longer matches what it checks. It now verifies that the unknown latch survives a live native read, a refused clear and an empty read, and is released only by the operator. The stale name hides the safety rule it protects. | Rename it, e.g. "keeps a thrown confirm latched through live and empty native reads until the operator clears it". | Closed. The test has that name. Commit `828d978`. |

### Round 1, blocking

| ID | Severity | Where | Finding | Required fix | Status |
| --- | --- | --- | --- | --- | --- |
| **X1-1** | P0, safety | `desktop/src/services/orderDispatch.ts:175-181` | If a competing confirm is rejected by the native gate, its reconciliation read can return the live reservation after the winning window has recorded an unknown outcome. Reconciliation overwrites that same request's unknown latch with native-acknowledged in_flight. The next empty read then unlocks the ticket without operator clear, allowing a duplicate order. | Share the same-request unknown-preservation rule between refresh and rejected-dispatch reconciliation. Add a regression test that records unknown while the reconciliation read is pending, then returns in_flight followed by an empty read. | Closed. `preservedUnknownLatch` is used by refresh and `reconcileRejectedLatch`. The test is `keeps an unknown latch when a rejected confirm reconciles a live reservation`. Commit `828d978`. |

`M4-1` stays open and does not block. The pull request is not merged. Merge waits for the operator's sign-off.

## 11. Whole-codebase maintainability review (Claude, senior reviewer)

- **Date:** 2027-01-02
- **Scope:** the whole tree at `origin/main` `85e9633` (pull request 18 merged), with a full read of the changes made after `30a4a0c`.
- **Verdict:** the code is modular and the architecture is clean. Maintainability is good but is under pressure in a few large files. There are no blocking findings. `M5-1`, `M1-5`, `M1-6` and `M1-9` should be fixed before the next feature phase.

### What holds

- Crate dependencies follow `om-core → om-risk → om-broker → om-storage → om-domain`. `tt` and the desktop shell depend only on `om-ipc`, `om-domain` and `om-market-history`. DuckDB is optional.
- Real broker orders are placed, modified and cancelled only in `om-risk/src/execution/`.
- The desktop order rules are in one module without React. The changes after `30a4a0c` stay in it, and both paths that read the native reservation share one guard.
- There are no `TODO`, `FIXME` or `HACK` markers.

### Checks run

`cargo fmt`, root and desktop `cargo clippy -D warnings`, `tsc --noEmit`, and the blueprint, traceability and link checks pass. Root `cargo test`: 234 passed, 9 ignored tests not run. Desktop: `vitest` 68 passed, `cargo test` 11 passed.

### New findings, not blocking

| ID | Where | Finding | Suggested fix | Status |
| --- | --- | --- | --- | --- |
| **M5-1** | `crates/tt/src/render.rs:84` (`render_human_summary`, 287 lines) | The CLI guesses which view to print from the fields in the reply, in six ordered checks, although the caller knows which command it sent. Adding a field to one reply can select another command's view. Values are read from untyped JSON with defaults, so a renamed `quantity` field would print a position of `0` instead of failing. In a trading client, a wrong number is worse than an error. | Choose the view from the command. Give each view its own function and a typed reply struct in `om-ipc`. If a reply does not match its type, print the JSON with a warning. | Closed. Commit `652c30c`. |
| **M5-2** | `crates/om-risk/src/controls/halt.rs`, `controls/flatten.rs` | Seven functions silence `too_many_arguments`. Most pass the same group: executor, ledger, last known orders, positions, holdings and two clocks. A new input to Halt or Flatten must be threaded through each of them. | One `StopContext` struct for the shared inputs, and one struct for the two error lists in `cancel_or_block_in_memory_and_broker`. | Open |
| **M5-3** | `crates/om-storage/src/backup.rs` (1,035 lines before its tests) | One file holds the archive format, encryption, backup creation, restore with rollback, and file permission helpers. Restore is the riskiest part and is the hardest to find. | Split into `backup/{format,crypto,create,restore,fs}.rs`, as moves only. | Open |
| **M5-4** | `docs/IMPLEMENTATION-STATUS.md:7` | The page says the maintainability review is open, but pull request 18 is merged. `M4-1` lists three more pages with old sign-off text. | Update all four together. | Closed. Commit `7b3be75`. |

### Still open from earlier rounds

`M1-5` to `M1-11`, `M2-3` to `M2-5` and `M4-1`. No Rust file under `crates/` changed after `30a4a0c`, so the `M1` findings there stand as written. `tradingSafety.test.tsx` (`M1-11`) grew from 2,118 to 2,313 lines.

### Order of work

1. `M1-9`, `M1-5` and `M1-6`: audit writes, accepted differences and the trading lock. A mistake there affects safety.
2. `M5-1`, because the CLI is the main product.
3. `M5-2`, `M5-3`, `M1-7`, `M1-8`, `M1-10`, `M2-4` and `M2-5`, as moves without behaviour changes, before the next feature that touches each file.
4. `M1-11` and `M2-3` with the next desktop change. `M4-1` and `M5-4` in the first commit.
