# Phase 1E-1 — Desktop terminal core

- **Branch:** `phase-1e-1` (from `main` @ `dfc7e67`)
- **Date:** 2027-01-02
- **Status:** Implemented, locally verified, and **APPROVED by both Claude CLI and Codex CLI (0 blocking)** on tree `8d464aa88399`. Awaiting explicit operator sign-off and PR merge.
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

Operator sign-off and merge of the `phase-1e-1` pull request. Do not start the rest of Phase 1E until that sign-off.
