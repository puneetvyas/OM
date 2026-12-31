# OM — Zerodha Order Management & Trading Terminal

A keyboard-first desktop trading terminal and companion CLI (`tt`) for Zerodha accounts across equity, derivatives, currency, and commodities.

Built around a single **Core Service** with a fail-closed **Risk Gate**, tamper-evident **SQLite ledger**, and **paper-first** execution parity.

## Documentation

- **[Visual Architecture Blueprint](docs/design-visual.html)** — Self-contained interactive HTML blueprint (open directly in any browser) with clickable system architecture, hardened 10-state order FSM simulator, 3-tier Kite `tag` reconciliation, WS-buffer-first rebuild pipeline, filterable risk gate cards, and SQLite ER diagram.
- **[Technical Architecture & Design](docs/DESIGN.md)** — Full system architecture, proposed repository layout, hardened 10-state order lifecycle + in-flight overlays (`PendingCancel`/`PendingReplace`), 24-row transition matrix, 3-tier Kite reconciliation, risk gate pipeline, SQLite schema, `tt` CLI contract, and R1 build roadmap.
- **[Decisions & Pre-Build Checklist](docs/DECISIONS.md)** — Settled ADRs (`ADR-01`–`ADR-13`), signed-off owner decisions (`OD-1`–`OD-6`), and Zerodha API verification items (`Z-1`–`Z-8`).
- **[Business & Functional Specification](docs/spec/functional-specification.md)** — Original business & functional spec (`ACC`, `WSP`, `MKT`, `CHT`, `ORD`, `POS`, `OPT`, `ALT`, `STR`, `REP`, `CLI`, `RSK`, `STP`, `INT`, `NFR`, `SEC`, `ACT-1`–`ACT-12`) plus diagrams under `docs/spec/images/`.
- **Phase Code Reviews**
  - **[Phase 1A Review & Resolution Log](docs/reviews/phase-1a-review.md)** — Complete 8-round audit log (`v0.02`, Phase 1A signed off): all blockers, should-fix items, failure-handling matrix, and 35 automated proof tests.
  - **[Phase 1B Review & Resolution Log](docs/reviews/phase-1b-review.md)** — Complete 7-round audit log (`v0.3` / `phase1B`, signed off for Phase 1C): broker adapters (`KiteConnectAdapter` & `KiteCliAdapter`), `curl`/`globoff`/SNTP/OAuth networking, instrument guards, dual-clock staleness & 2026–2027 holiday calendar, pre-market checks, and 67 passing workspace tests + 2 integration tests.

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
