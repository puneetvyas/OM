# Changelog

Milestones are Git tags. Crate versions stay at `0.1.0` until Release 1. Each phase has a [review record](docs/history/README.md).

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
