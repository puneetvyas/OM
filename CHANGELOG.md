# Changelog

Milestones are Git tags. Crate versions stay at `0.1.0` until Release 1. Each phase has a [review record](docs/history/README.md).

## Desktop order handling and layout · 2 January 2027

Awaiting operator sign-off. Not tagged. Paper trading only. [Review record](docs/history/2027-01-02-desktop-ui-review.md).

### Added
- Orders can be modified in the desktop: quantity, limit price and trigger price, preview first. If the outcome is unknown, the order cannot be modified again until the service says the change is settled. That holds across windows, copies of the app and restarts
- A modify can name the order version that was reviewed (`expected_version`). The service refuses it with `ORDER_CHANGED` if the order has changed since
- A new service command, `order_settle_modify`, tells a client whether a modify with a lost reply is over. A modify that never arrived is withdrawn, so a late copy is refused

### Fixed
- A modify is refused if its order fills while it is being checked. If anything else in the account is reported meanwhile, positions and margins are read again before it is judged
- A Halt waits for at most one margin estimate of a modify, not two
- A saved draft is checked against the current tick size when it is previewed and confirmed
- The per-second order cap could be exceeded by one order, as the broker counts it, when a request was slow to leave. A request that times out can still arrive late, which OM cannot see. A slot is now counted from the time the broker call returns, for placements, modifies and cancels, including each cancel of a Halt or Flatten. A sustained burst is slower by about one call's duration each second
- An order the broker refuses at once is marked `Rejected`. An order that was rate limited or never sent is not

### Changed
- A limit or trigger price between ticks is refused before the order is saved or sent, in the preview too, for new orders and modifies (`PRICE_NOT_ON_TICK`, exit 2). Before, the preview passed it and the broker rejected it
- An order that has ended keeps the broker's final status, such as `Cancelled`, instead of the last open one. Orders that ended before this change keep what was saved
- The desktop names order states in words and shows the reason an order ended
- The desktop shows every digit of a price. Before, a currency future at 83.1225 was shown as 83.12
- Desktop tables adapt to the width of their panel, and the order buttons stay in view. The narrowest depth panel has room for seven-digit quantities
- The browser preview cancels and modifies its sample orders, and refuses what it cannot do, including Flatten

### Known limits
- OM does not take in a price, trigger, quantity or order type changed at the broker, for example in Kite. This is not new, but it must be solved before live trading ([what can go wrong](docs/RECOVERY-MATRIX.md#known-limit-terms-changed-at-the-broker))
- A price near 10^28 rupees overflows a calculation and stops the account thread, and Halt with it. This is not new either, and must also be solved before live trading ([what can go wrong](docs/RECOVERY-MATRIX.md#known-limit-a-value-too-large-to-calculate))

## Maintainability, second round · 2 January 2027

Operator signed off on 2027-01-02. Merged in [pull request 20](https://github.com/puneetvyas/OM/pull/20). Not tagged. Behaviour is unchanged. [Review record](docs/history/2027-01-02-codex-maintainability-review.md).

### Changed
- The service builds the Doctor and Positions replies from the same types `tt` reads
- Rust and the desktop are tested against one shared list of which commands may have changed an order when a reply is lost
- One module decides which commands stay off an account's thread
- Prior-day settlement has its own module and shares its date check with reconciliation
- Halt and Flatten take named groups of inputs

## Maintainability · 2 January 2027

Not tagged. Merged in [pull request 19](https://github.com/puneetvyas/OM/pull/19). `v0.6` remains the latest tag. Paper trading only.

### Changed
- Migration 006 stores the clean-exit mark in `accepted_position_diffs.clean_exit` and removes the `__SESSION_CLEAN__` instrument. Startup trusts today's differences only when that flag is set, then writes them back with the flag cleared. If that write fails, the account does not start. After the clear, a crash or a prune that never lands leaves the next start empty
- Ledger writes that seal the audit chain go through one `audited_write` helper. A batch and a boot promotion append each audit entry before the next row
- Idle and manual trading locks share one restore and one lock path. What the lock does is unchanged
- `tt` chooses the human view from the command. Positions, orders, doctor, risk status, quote, and session login each have a typed reply. A reply that does not match, including a missing body, prints the JSON and `warning: reply did not match the {view} view`

## Phase 1E-1 · 2 January 2027

Operator signed off on 2027-01-02. Merged in [pull request 17](https://github.com/puneetvyas/OM/pull/17). Not tagged. Paper trading only.

### Added
- Desktop terminal (`desktop/`): Tauri v2 shell with no broker credentials, layouts, themes, link groups, command palette, shortcuts, watchlists, 5-level depth, preview-first Paper order ticket, blotter, health, and a global Halt shortcut
- Backwards-compatible IPC: optional instrument-search expiry and strike, `QuotesBatch`, and candle `include_incomplete` (default `false`, so `tt` is unchanged)
- Per-account order latch: optimistic local reservation, native file reservation, and an OS lock per window so a crash or a second window cannot drop or double-send an in-flight order

### Changed
- The desktop crate is excluded from the root Cargo workspace (`ADR-23`, `ADR-28`)
- Confirm refuses the send if the ticket unmounts, the draft changes, or the linked symbol changes after the click. A typed or palette symbol that already differs from the link group still sends

## v0.6 (Phase 1F) · 1 January 2027

Phase 1F: CLI-first operational hardening, `SEC-2` OS device-authenticated trading lock, `SEC-3` encrypted backup & disaster-recovery restore, live non-blocking OAuth login/logout with feed supervision, Paper Engine O(1) delta journal, exact-decimal Kite margin estimation, `tt` CLI polish, `ACT-1..5` & `ACT-7..12` failure drills (`ACT-6` deferred to R2 with `ORD-9`/`ORD-10`), 10-day clock-advancing soak, and full-session `NFR-3` 3,000-instrument RSS endurance verification.

### Added
- `SEC-2` idle and manual trading lock (`tt risk lock` / `tt risk unlock`, durable `trading_lock_state` table via Migration 005, macOS `Security.framework` device auth via `MacOsDeviceAuthenticator`, queued-entry withdrawal while keeping Halt/Cancel/Flatten active)
- `SEC-3` off-actor AES-256-GCM encrypted backups (`tt backup create` / `tt backup verify`) and offline verified disaster-recovery restore (`om-core --restore` with home lock, recoverable `.restore-in-progress.json` cutover, Paper bundle at shared quiescent checkpoint, disaster-recovery halt, `RiskCheck`/`Submitting` -> `Unknown` promotion, and Flatten abandonment)
- Non-blocking OAuth login & logout (`tt session login` / `tt session logout`, configurable `OM_KITE_CALLBACK_PORT`, `om-core --store-kite-credentials`, unified `KiteSessionManager` Keychain bundle, and live feed supervision)
- Exact-decimal `KiteConnectAdapter::estimate_margin` (`POST /margins/orders`, lossless `RawValue` parsing, zero floats)
- Safe prior-day order handling: flags unverified absent prior-day `Day` orders and adds explicit audited `tt order resolve-eod`
- Paper Engine O(1) checksummed delta journal (`paper-<account>.json.journal.ndjson`) with generation binding, torn-tail recovery, automatic compaction, and off-lock backup export
- R1 acceptance failure drills (`ACT-1..5`, `ACT-7..12`), 10-day clock-advancing paper soak harness, and full-session `NFR-3` 3,000-instrument endurance/RSS test (`+0.5 MiB` across 6.75M ticks / 375 simulated minutes)

### Changed
- Durable `ist_date`-scoped accepted position differences (Migration 005) with atomic `resume`, immediate pruning on resolution, continuous-run date rollover, and a fail-closed clean-shutdown sentinel. Migration 006 later stores that mark in `clean_exit`; see the maintainability section above
- `tt` CLI ergonomics: human tables and warning banners, explicit incomplete coverage warning on `unsupported_count > 0`, `tt quote --depth` 5-level BID/ASK ladder, client-side relative backup path resolution, and daily instrument diffs / quarantined duplicate tokens in `tt doctor` & `tt session premarket`
- Deferred `ACT-6` (multi-leg basket rejection) to Release 2 alongside `ORD-9`/`ORD-10`

## v0.5 · 1 January 2027

Phase 1D: core service (`om-core`), companion CLI (`tt`), shared IPC (`om-ipc`), market history & optional DuckDB/Parquet store, demo mode (`OM_DEMO=1`), and January 2027 readiness & release verification (213/213 checks including Keychain, sockets, `kite` CLI contract, DuckDB, and release latency).

### Added
- `om-core`, the running service, and `tt`, its command line
- Market history, with an optional DuckDB and Parquet store
- Demo mode (`OM_DEMO=1`), which needs no account, download or Keychain
- `om-ipc`, the messages shared by the service and its clients
- CI, dependency policy, contribution guide, security policy and [traceability table](docs/TRACEABILITY.md)
- Random-input tests for the order lifecycle and the feed decoder

### Changed
- **Unknown keys in the settings file are an error.** Ten settings that nothing read were removed, and the rest now take effect. Times are limited to one day
- Order statuses above `om-broker` no longer use Kite's wording
- Tests are named after the behaviour they check. [Old and new names](docs/history/test-names.md)
- Review records moved from `docs/reviews` to `docs/history`

### Fixed
- Duplicate protection (`RSK-7`) counts from when an order was sent. It used to miss an old draft confirmed a moment ago, and a submission followed by many unsent orders
- Demo commands cannot reach the real service through an inherited `OM_SOCKET`
- The reads made for every order no longer slow down as the ledger grows (migration 004)

### Security
- SQLite updated for RUSTSEC-2026-0459

## v0.4 and v0.4.1 · 1 January 2027

Phase 1C: Risk Gate, order execution and recovery, Halt and Flatten, paper trading.

## v0.3 and v0.3.1 · 31 December 2026

Phase 1B: broker contract, Kite Connect and Kite CLI adapters, feed decoding, instruments, pre-market checks.

## v0.02 · 27 December 2026

Phase 1A: money, order lifecycle, ledger, audit log, Keychain.

## v0.01 · 27 December 2026

Specification, design and decisions.
