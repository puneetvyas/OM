# OM · Order management for Zerodha

[Start here](#start-here) · [Architecture](#architecture) · [Code map](docs/CODE-MAP.md) · [Run the tests](#run-the-tests) · [Phasing & roadmap](#phasing-and-roadmap) · [NSE & Kite resources](#nse-and-kite-resources)

OM is a Rust order management engine for a keyboard-driven Zerodha trading terminal across equity, derivatives, currency, and commodities. Its central design question is simple: **if the process stops after sending an order, how can it restart without placing that order twice?**

OM records every state transition in SQLite before touching the network, tags every order with a unique client identifier, and uses broker evidence to resolve uncertain outcomes. The planned desktop terminal and `tt` CLI share one headless Rust core service.

> **Current baseline: `v0.4` · Phase 1C complete & signed off for Phase 1D.**
> Four Rust libraries (`om-domain`, `om-storage`, `om-broker`, `om-risk`) are built and audited, including an offline Paper Engine behind the same `BrokerAdapter` trait as Kite Connect. Phase 1D adds the running `om-core` daemon, live WebSocket driver, reconciliation loop, and `tt` CLI. Live trading remains gated on the [pre-live verification checklist (`L-1`–`L-5`)](docs/DECISIONS.md#4-pre-live-integration-verification-gate-phase-1b--r2-live).

## Start here

| I want to… | Where to go |
| --- | --- |
| Understand the product & scope | [Functional specification](docs/spec/functional-specification.md) · [Capability matrix](docs/IMPLEMENTATION-STATUS.md) |
| Explore the design & ADRs | [Technical design & schema](docs/DESIGN.md) · [Architecture decisions (`ADR-01`–`22`)](docs/DECISIONS.md) · [Interactive HTML blueprint](docs/design-visual.html) |
| Navigate the codebase (devs & agents) | [Code map & change guide](docs/CODE-MAP.md) · [Order FSM](crates/om-domain/src/order.rs) · [Ledger](crates/om-storage/src/ledger.rs) |
| Review execution & recovery safety | [Execution invariants](docs/EXECUTION-INVARIANTS.md) · [Recovery matrix](docs/RECOVERY-MATRIX.md) · [Invariant test suite](crates/om-risk/tests/execution_invariants.rs) |
| Inspect pre-market & risk policy | [Seven pre-market checks](docs/PREMARKET-CHECKS.md) · [Trading calendar](config/holidays.toml) · [Risk defaults](config/defaults.toml) · [Statutory charges](config/charges.toml) |
| Build, verify, or audit history | [Developer & verification guide](docs/DEVELOPMENT.md) · [Workspace manifest](Cargo.toml) · [Phase review logs](#phasing-and-roadmap) |

## Core engineering guarantees

- **Exact money & 10-state order lifecycle:** Fixed-precision `Decimal` arithmetic throughout (`Money`, `Price`); 10-state monotonic Order FSM with orthogonal `PendingCancel`/`PendingReplace` overlays and 3-tier Kite `client_tag` reconciliation ([order.rs](crates/om-domain/src/order.rs), [reconcile.rs](crates/om-domain/src/reconcile.rs)).
- **Tamper-evident ledger & OS secret store:** Write-ahead SQLite ledger (`WAL`, `synchronous=FULL`, atomic migrations) paired with an HMAC-SHA256 hash-chained `audit_log`, a signed `sync_all()`-flushed external anchor (`SEC-7`), and native macOS Keychain storage ([audit.rs](crates/om-storage/src/audit.rs), [keychain.rs](crates/om-storage/src/keychain.rs)).
- **Compile-time non-bypassable execution:** One `AccountExecutor` per `(account, mode)` privately owns the broker handle and exit-prioritized `8/s` + `400/min` rate queue (enforced by `compile_fail` doctests). `AdmittedOrder` binds approved terms to the saved order; full Risk Gate re-validation runs before dispatch; `Halt` and per-leg `Flatten` are ledger-driven and crash-recoverable ([execution/](crates/om-risk/src/execution/), [controls/](crates/om-risk/src/controls/)).
- **Documented safety boundaries & audit trail:** Every phase (`1A`, `1B`, `1C`) carries a multi-round independent review log tracing every reopened defect and proof test, with explicit Zerodha API (`Z-1`–`Z-8`) and pre-live (`L-1`–`L-5`) verification gates in [DECISIONS.md](docs/DECISIONS.md).

## Architecture

### System layers (built libraries vs. planned clients)

```mermaid
flowchart LR
    subgraph Planned["Planned Clients & Daemon (1D–R3)"]
        UI["Desktop Terminal\n(Tauri + React/TS · 1E)"]
        CLI["tt CLI\n(Rust · 1D)"]
        STRAT["Strategies\n(Python · R3)"]
        CORE["om-core Daemon\n(IPC, live WS, reconciler · 1D)"]
        UI --> CORE
        CLI --> CORE
        STRAT --> CORE
    end

    subgraph Built["Built & Verified Rust Libraries (1A–1C)"]
        RISK["om-risk\nRisk Gate · AccountExecutor\nHalt/Flatten · Paper Engine"]
        BROKER["om-broker\nBrokerAdapter · Kite Connect\nKite CLI · WS Codecs · Pre-market"]
        STORE["om-storage\nSQLite Ledger · HMAC Audit\nExternal Anchor · Keychain"]
        DOM["om-domain\nDecimal · 10-State FSM\nClientTag · Risk Config"]
        RISK --> BROKER
        RISK --> STORE
        RISK --> DOM
        BROKER --> STORE
        BROKER --> DOM
        STORE --> DOM
    end

    CORE --> RISK
    CORE --> BROKER
```

See [docs/CODE-MAP.md](docs/CODE-MAP.md) for the exact crate walkthrough and *"Where to make a change"* guide, and [docs/DESIGN.md](docs/DESIGN.md) for the physical SQLite ER diagram and IPC/CLI contracts.

### Order placement & crash-recovery path

```mermaid
flowchart TD
    C[ExecutionCommand] --> E[AccountExecutor]
    E --> G{Risk Gate}
    G -->|Block or warn| R[Persist decision & return receipt]
    G -->|Pass| Q[Persist RiskCheck + approval & queue]
    Q --> V{Recheck terms, deadline & full Risk Gate}
    V -->|Ineligible| D[Close unsent order as Blocked]
    V -->|Eligible| S[Persist Submitting write-ahead in SQLite]
    S --> A[BrokerAdapter]
    A --> P[Paper Engine]
    A --> K[Kite Connect or Kite CLI adapter]
    P --> L[Record outcome in ledger]
    K --> L
```

**Why write-before-send matters:** A row still in `RiskCheck` proves the order was never sent. A row in `Submitting` proves the broker may have received it. On restart, `recover_account` rechecks the first against its original approval constraints and promotes the second to `Unknown` for tag reconciliation—never resending blindly. See [docs/RECOVERY-MATRIX.md](docs/RECOVERY-MATRIX.md) for every order, modify, Flatten, and Paper state.

For an interactive order-lifecycle simulator, risk-rule explorer, and schema diagrams, open [docs/design-visual.html](docs/design-visual.html) locally (`open docs/design-visual.html` on macOS).

## Run the tests

Requires a recent stable Rust toolchain (primary development target: macOS). Fetch locked dependencies once, then run everything offline:

```sh
cargo fetch --locked
cargo test --workspace --locked --offline
```

To focus on execution invariants and local latency/scalability benchmarks:

```sh
cargo test -p om-risk --test execution_invariants --locked --offline
cargo test -p om-risk --test perf_nfr --release --locked --offline -- --nocapture
```

The [performance suite](crates/om-risk/tests/perf_nfr.rs) measures local execution (SQLite `WAL` + `FULL` + signed anchor) and excludes live HTTPS and desktop IPC.

**For reviewers & coding agents:** Run all four mandatory release gates (`cargo fmt --check`, `cargo clippy -- -D warnings`, `OM_REQUIRE_KITE_CLI=1 cargo test`, and `RUSTDOCFLAGS="-D warnings" cargo doc`) documented in [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md#2-standard-verification-commands). Dated test counts and release latency measurements live in the [phase review logs](docs/reviews/phase-1c-review.md) so this page stays accurate between commits.

## Phasing and roadmap

| Phase / Release | Status | Scope & Key Deliverables | Reference / Review |
| --- | --- | --- | --- |
| **1A · `v0.02`** | ✅ Done | [om-domain](crates/om-domain/) (Decimal money, 10-state FSM, `ClientTag`, 3-tier matcher, risk config) & [om-storage](crates/om-storage/) (atomic SQLite ledger, HMAC-SHA256 audit + signed anchor, macOS Keychain) | [Phase 1A review](docs/reviews/phase-1a-review.md) |
| **1B · `v0.3`–`v0.3.1`** | ✅ Done | [om-broker](crates/om-broker/) (Kite Connect REST & state-bound OAuth, hardened `/usr/bin/curl`, SNTP, instrument guards, binary WS codecs, dual-clock staleness, 2026–2027 calendar, account-verified `kite` CLI, 7-point pre-market checks) | [Phase 1B review](docs/reviews/phase-1b-review.md) |
| **1C · `v0.4`** | ✅ Done | [om-risk](crates/om-risk/) (fail-closed Risk Gate `RSK-1..11`, account-owned `AccountExecutor`, exit-first `8/s` + `400/min` queue, `recover_account`, batched Halt & durable per-leg Flatten, offline Paper Engine with checked saves & April 2026 `charges.toml`) | [Phase 1C review](docs/reviews/phase-1c-review.md) |
| **1D** | ⏳ Next | `om-core` headless daemon (per-account blocking actors, IPC, live Kite WS driver, WS-buffer-first reconciliation loop, Parquet/DuckDB history) & `tt` companion CLI (`--json`, exit codes `0..7`) | [DESIGN.md](docs/DESIGN.md) · [DEVELOPMENT.md](docs/DEVELOPMENT.md#4-phase-1d-consumer-contracts) |
| **1E** | Planned | Keyboard-first multi-monitor desktop terminal (Tauri v2 + React/TypeScript): watchlists, charts, depth ladder, order tickets, system health | [DESIGN.md](docs/DESIGN.md#8-release-1-paper--monitoring-implementation-roadmap) |
| **1F (R1 Exit)** | Planned | Failure drills (`ACT-1`–`12`) + **10 trading days of live monitoring and paper trading** with zero unexplained account differences | [Functional spec](docs/spec/functional-specification.md) |
| **R2** | Planned | Manual live execution via Kite Connect after completing [pre-live checks (`L-1`–`L-5`)](docs/DECISIONS.md#4-pre-live-integration-verification-gate-phase-1b--r2-live) & [Zerodha API checks (`Z-1`–`Z-8`)](docs/DECISIONS.md#3-zerodha-api-facts-to-verify-manually-before-r2-live) | [DECISIONS.md](docs/DECISIONS.md) |
| **R3–R4** | Planned | Isolated Python strategy runtime & backtesting (`R3`); market replay, scanner, option stress testing & Console imports (`R4`) | [IMPLEMENTATION-STATUS.md](docs/IMPLEMENTATION-STATUS.md) |

Git tags track project milestones (`v0.01`, `v0.02`, `v0.3`, `v0.3.1`, `v0.4`, ...); internal Rust crate versions in [Cargo.toml](Cargo.toml) remain `0.1.0` until R1 (`v1.0.0`).

## NSE and Kite resources

| Source | Use it for | Related OM artefact |
| --- | --- | --- |
| NSE [market timings and holidays](https://www.nseindia.com/resources/exchange-communication-holidays) · [exchange circulars](https://www.nseindia.com/resources/exchange-communication-circulars) | Verify trading sessions, holidays, and exceptional dates | [Calendar](config/holidays.toml) · [Pre-market checks](docs/PREMARKET-CHECKS.md) |
| Kite Connect [instruments and quotes](https://kite.trade/docs/connect/v3/market-quotes/) · [WebSocket streaming](https://kite.trade/docs/connect/v3/websocket/) | Check instrument fields and binary tick formats | [Instrument loader](crates/om-broker/src/instruments.rs) · [Feed decoder](crates/om-broker/src/kite_ws.rs) |
| Kite Connect [orders](https://kite.trade/docs/connect/v3/orders/) · [official Kite CLI](https://github.com/zerodha/kite-cli) | Compare order parameters, responses, and CLI behaviour | [REST adapter](crates/om-broker/src/kite_connect.rs) · [CLI adapter](crates/om-broker/src/kite_cli.rs) |
| Zerodha [charges](https://zerodha.com/charges/) | Review statutory & brokerage assumptions for simulated fills | [Charge schedule](config/charges.toml) · [Paper calculations](crates/om-risk/src/paper/charges.rs) |

**Community forums:** Use the [Kite Connect developer forum](https://kite.trade/forum/) for API integration discussions and [TradingQ&A](https://tradingqna.com/) for trading and platform questions; always verify against official exchange circulars and broker documentation before changing behaviour.
