# OM · Order management for Zerodha

[Architecture](#architecture) · [Code map](docs/CODE-MAP.md) · [Run the tests](#run-the-tests) · [Project status](docs/IMPLEMENTATION-STATUS.md) · [NSE and Kite resources](#nse-and-kite-resources)

OM is a Rust order management engine for a keyboard-driven trading terminal. Its central design question is simple. **If the process stops after sending an order, how can it restart without placing that order twice?**

OM records order transitions in SQLite, gives each order a client tag and uses broker evidence to resolve uncertain outcomes. The planned desktop terminal and `tt` command line will share one core service.

> **v0.4 · Phase 1C** — This branch contains four Rust libraries, including an offline Paper engine. Phase 1D adds the running service, live feed driver, reconciliation loop and `tt`. Live trading remains gated by the [pre-live checks](docs/DECISIONS.md).

## Start here

| I want to… | Where to go |
| --- | --- |
| Understand the product | [Functional specification](docs/spec/functional-specification.md) · [Implemented capabilities](docs/IMPLEMENTATION-STATUS.md) |
| Explore the design | [Architecture and data model](docs/DESIGN.md) · [Decision records](docs/DECISIONS.md) · [Interactive blueprint](docs/design-visual.html) |
| Follow an order through the code | [Source walkthrough](docs/CODE-MAP.md) · [Order states](crates/om-domain/src/order.rs) · [Ledger](crates/om-storage/src/ledger.rs) |
| Review execution safety | [Execution invariants](docs/EXECUTION-INVARIANTS.md) · [Recovery matrix](docs/RECOVERY-MATRIX.md) · [Regression tests](crates/om-risk/tests/execution_invariants.rs) |
| Check market readiness | [Seven pre-market checks](docs/PREMARKET-CHECKS.md) · [Trading calendar](config/holidays.toml) · [Risk settings](config/defaults.toml) |
| Build or review a change | [Developer guide](docs/DEVELOPMENT.md) · [Workspace manifest](Cargo.toml) · [Review history](#delivery-history) |

## Architecture

The diagram follows a placement in the current libraries. The caller supplies portfolio and market snapshots. An executor owns the queue for one account and trading mode.

```mermaid
flowchart TD
    C[Order command] --> E[AccountExecutor]
    E --> G{Risk Gate}
    G -->|Block or warn| R[Return decision to caller]
    G -->|Pass| Q[Persist approval and queue]
    Q --> V{Recheck terms, deadline and risk}
    V -->|Ineligible| D[Close unsent order]
    V -->|Eligible| S[Record Submitting in SQLite]
    S --> A[BrokerAdapter]
    A --> P[Paper engine]
    A --> K[Kite Connect or Kite CLI adapter]
    P --> L[Record outcome in ledger]
    K --> L
```

**Why the write before the broker call matters.** A saved `RiskCheck` means the order was never sent. A saved `Submitting` means the broker may have received it. On restart, OM rechecks the first and flags the second for reconciliation. See the [recovery matrix](docs/RECOVERY-MATRIX.md) for the other states.

For the interactive order simulator, risk rules and schema diagrams, open [the HTML blueprint](docs/design-visual.html) locally. On macOS, run `open docs/design-visual.html` from the repository root. The blueprint also shows planned components.

## Run the tests

Use a recent stable Rust toolchain. The development target is macOS. From a checkout, run the following commands to fetch locked dependencies, then exercise the workspace offline.

```sh
cargo fetch --locked
cargo test --workspace --locked --offline
```

To focus on execution and latency, run these two tests.

```sh
cargo test -p om-risk --test execution_invariants --locked --offline
cargo test -p om-risk --test perf_nfr --release --locked --offline -- --nocapture
```

The [performance tests](crates/om-risk/tests/perf_nfr.rs) measure local execution. Confirmation-to-adapter latency excludes live HTTPS and desktop IPC.

The [developer guide](docs/DEVELOPMENT.md) covers macOS dependencies, ignored integration tests and release checks. The installed Zerodha `kite` CLI is optional for routine development and required for the release contract test. OM’s planned `tt` is a separate program.

## NSE and Kite resources

| Source | Use it for | Related OM artefact |
| --- | --- | --- |
| NSE [market timings and holidays](https://www.nseindia.com/resources/exchange-communication-holidays) · [exchange circulars](https://www.nseindia.com/resources/exchange-communication-circulars) | Verify trading sessions, holidays and exceptional dates | [Calendar](config/holidays.toml) · [Pre-market checks](docs/PREMARKET-CHECKS.md) |
| Kite Connect [instruments and quotes](https://kite.trade/docs/connect/v3/market-quotes/) · [WebSocket streaming](https://kite.trade/docs/connect/v3/websocket/) | Check instrument fields and tick formats | [Instrument loader](crates/om-broker/src/instruments.rs) · [Feed decoder](crates/om-broker/src/kite_ws.rs) |
| Kite Connect [orders](https://kite.trade/docs/connect/v3/orders/) · [official Kite CLI](https://github.com/zerodha/kite-cli) | Compare order parameters, responses and CLI behaviour | [REST adapter](crates/om-broker/src/kite_connect.rs) · [CLI adapter](crates/om-broker/src/kite_cli.rs) |
| Zerodha [charges](https://zerodha.com/charges/) | Review assumptions used for simulated fills | [Charge configuration](config/charges.toml) · [Paper calculations](crates/om-risk/src/paper/charges.rs) |

**Community forums** · Use the [Kite Connect developer forum](https://kite.trade/forum/) for API integration discussions and [TradingQ&A](https://tradingqna.com/) for trading and platform questions. Check forum advice against the exchange circulars and broker documentation before changing behaviour.

## Delivery history

| Milestone | Delivered | Review record |
| --- | --- | --- |
| 1A · v0.02 | [Order model](crates/om-domain/) and [audited storage](crates/om-storage/) | [Domain and storage review](docs/reviews/phase-1a-review.md) |
| 1B · v0.3–v0.3.1 | [Broker adapters, market data and pre-market checks](crates/om-broker/) | [Broker review](docs/reviews/phase-1b-review.md) |
| 1C · v0.4 | [Risk Gate, execution, Halt, Flatten and Paper](crates/om-risk/) | [Execution review](docs/reviews/phase-1c-review.md) |

Git tags identify milestones. The versions in [Cargo.toml](Cargo.toml) track the Rust packages separately.

**Roadmap** · R1 targets Paper trading and monitoring. R2 adds manual live execution after verification. R3 introduces strategy automation and backtesting. R4 covers replay, scanning and advanced analysis. See the [design roadmap](docs/DESIGN.md) and [capability matrix](docs/IMPLEMENTATION-STATUS.md) for scope and dependencies.
