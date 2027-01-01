# OM — Zerodha Order Management & Trading Terminal

A keyboard-first desktop trading terminal and companion CLI (`tt`) for Zerodha accounts across equity, derivatives, currency, and commodities.

Built around a single **Core Service** with a fail-closed **Risk Gate**, tamper-evident **SQLite ledger**, and **paper-first** execution parity.

## Current Status (`v0.4`: Phases 1A–1C Complete)

- **Phase 1A (`v0.02` / `phase1A`) — ✅ Complete:** `crates/om-domain` (decimal money, 10-state order FSM, 3-tier reconciliation matcher, risk config + `RSK-11` IST `restricted_hours` + mixed tightening split & baseline tightening merge) and `crates/om-storage` (atomic SQLite Migrations 001–003, chronological 1-tx admission & batched Halt transitions, HMAC-SHA256 hash-chained audit log + signed external anchor, native macOS Keychain).
- **Phase 1B (`v0.3` / `v0.3.1` / `phase1B`) — ✅ Signed off for Phase 1C:** `crates/om-broker` (Kite Connect REST & state-bound OAuth, hardened `/usr/bin/curl` transport, RFC 4330 SNTP, daily instrument guards & diffs, binary WS codecs, dual-clock staleness & 5s/15s `FeedHealth`, 2026–2027 holiday calendar, account-verified `kite` CLI fallback + binary contract test, 7-point pre-market checks).
- **Phase 1C (`v0.4` / `phase1C`) — ✅ Signed off for Phase 1D:** `crates/om-risk` holds the fail-closed Risk Gate (`RSK-1..11`), the account-owned `AccountExecutor` with a full re-check before every send, restart recovery, batched Halt, durable per-leg Flatten, and the offline Paper Engine. Release latency: confirmation to broker entry 8–15 ms median, 16–19 ms p99 (excludes IPC and live HTTPS).
- **Phase 1D — ⏳ Next:** `om-core` daemon, live WS driver, reconciliation loop, and `tt` CLI.
- **Versioning & Verification:** Git release tags (`v0.01`, `v0.02`, `v0.3`, `v0.3.1`, `v0.4`) track project milestones while internal workspace crates remain `0.1.0` until R1 (`v1.0.0`). Suite: `133 passed, 0 failed, 2 ignored` (`cargo fmt`, `cargo clippy -- -D warnings`, `cargo doc`, `OM_REQUIRE_KITE_CLI=1`, and release `perf_nfr` benchmarks passing).

## Documentation

- **[Implementation Status](docs/IMPLEMENTATION-STATUS.md)** — Live capability-by-capability matrix distinguishing implemented Phase 1A–1C modules from planned Phase 1D–1F / R3 work.
- **[Developer & Verification Guide](docs/DEVELOPMENT.md)** — Verified `cargo` commands, offline/locked checks, ignored integration tests, and release verification checklist (`OM_REQUIRE_KITE_CLI=1`).
- **[Execution Invariants](docs/EXECUTION-INVARIANTS.md)** — Rules the execution pipeline must always keep, each with its test, and the duties of its callers.
- **[Recovery Matrix](docs/RECOVERY-MATRIX.md)** — What a restart does to every order state, Flatten leg and paper save.
- **[Pre-Market Checks Reference](docs/PREMARKET-CHECKS.md)** — Complete 7-check contract (`ACC-3`, `NFR-8`): inputs, thresholds, Paper vs. Live verdicts, and holiday/provisional calendar matrix.
- **[Visual Architecture Blueprint](docs/design-visual.html)** — Self-contained interactive HTML blueprint (open directly in any browser) with clickable system architecture, hardened 10-state order FSM simulator, 3-tier Kite `tag` reconciliation, WS-buffer-first rebuild pipeline, filterable risk gate cards, and SQLite ER diagram.
- **[Technical Architecture & Design](docs/DESIGN.md)** — Full system architecture, current & planned repository layout, hardened 10-state order lifecycle + in-flight overlays (`PendingCancel`/`PendingReplace`) and transition matrix, 3-tier Kite reconciliation, risk gate & account-owned `AccountExecutor` + modular paper engine design, physical SQLite schema (Migrations 001–003), `tt` CLI contract, and R1 build roadmap.
- **[Decisions & Pre-Build Checklist](docs/DECISIONS.md)** — Settled ADRs (`ADR-01`–`ADR-22`), signed-off owner decisions (`OD-1`–`OD-6`), Zerodha API verification items (`Z-1`–`Z-8`), and pre-Live verification gate (`L-1`–`L-5`).
- **[Business & Functional Specification](docs/spec/functional-specification.md)** — Original business & functional spec (`ACC`, `WSP`, `MKT`, `CHT`, `ORD`, `POS`, `OPT`, `ALT`, `STR`, `REP`, `CLI`, `RSK`, `STP`, `INT`, `NFR`, `SEC`, `ACT-1`–`ACT-12`) plus diagrams under `docs/spec/images/`.
- **Phase Code Reviews**
  - **[Phase 1A Review & Resolution Log](docs/reviews/phase-1a-review.md)** — Complete 8-round audit log (`v0.02`, Phase 1A signed off): all blockers, should-fix items, failure-handling matrix, and 35 automated proof tests.
  - **[Phase 1B Review & Resolution Log](docs/reviews/phase-1b-review.md)** — Complete 8-round audit log (`v0.3` / `v0.3.1` / `phase1B`, signed off for Phase 1C): broker adapters (`KiteConnectAdapter` & `KiteCliAdapter`), `curl`/`globoff`/SNTP/OAuth networking, instrument guards, dual-clock staleness & 2026–2027 holiday calendar, pre-market checks, and 67 passing workspace tests + 2 integration tests.
  - **[Phase 1C Review & Resolution Log](docs/reviews/phase-1c-review.md)** — Round 1–4 audit log with findings, fixes, proof tests, latency measurements and what is not yet verified.

## Planned Architecture

- **Core Service & CLI (`tt`)**: Rust
- **Desktop Terminal**: Tauri + TypeScript (React)
- **Strategies & Backtesting**: Python
- **Ledger & Audit Log**: SQLite (WAL + hash-chained audit trail)
- **Market History**: Parquet + DuckDB

## Release Roadmap

1. **R1 — Paper & Monitoring**: Live market data, watchlists, charts, paper trading engine, risk gate, pre-market checks, `tt` CLI.
2. **R2 — Live Manual Trading**: Real orders via Kite Connect, depth ladder, option chain & Greeks, baskets, GTTs, journal, EOD reconciliation.
3. **R3 — Automation**: Isolated Python strategy runtime, backtests, local script API, private server mode.
4. **R4 — Advanced Analysis**: Scanner, market replay, option stress testing, no-code rule builder, Console imports & exports.
