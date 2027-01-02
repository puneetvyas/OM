# OM · Order management for Zerodha

[Try it](#try-it-in-five-minutes) · [How it fits together](#how-it-fits-together) · [Where to go next](#where-to-go-next) · [Visual blueprint](#visual-blueprint) · [Status](#status-at-a-glance) · [Architecture & state machine](#architecture-and-order-lifecycle) · [Safety & limits](#safety-foundations-and-known-limits) · [Run the tests](#run-the-tests) · [Roadmap](#phasing-and-roadmap) · [NSE & Kite resources](#nse-and-kite-resources)

OM is a Rust service and command line for placing and tracking orders at Zerodha. It checks every order against your risk limits, records it before sending it, and never sends an order twice when a reply is lost.

**It trades on paper only.** No part of OM has traded through a real Zerodha session. Live trading stays off until the [pre-live checks](docs/DECISIONS.md#4-pre-live-integration-verification-gate-phase-1b--r2-live) pass. [What is built and what is not](docs/IMPLEMENTATION-STATUS.md).


If you are a human and would rather go through old school documentation including design, architecture and other artefacts : https://puneetvyas.github.io/OM/design-visual.html

If you are an agent go here : https://github.com/puneetvyas/OM/blob/main/AGENTS.md

## Try it in five minutes

You need macOS and a [Rust toolchain](https://rustup.rs). You do not need a Zerodha account or a download. The prices are invented, and NSE counts as open all day.

```sh
cargo build --release --locked -p om-core -p tt

# Terminal 1: the service
OM_DEMO=1 target/release/om-core

# Terminal 2: preview, place, inspect, close everything
export OM_DEMO=1
target/release/tt order buy NSE:INFY --qty 10 --type LIMIT --price 1500 --product MIS
target/release/tt order buy NSE:INFY --qty 10 --type LIMIT --price 1500 --product MIS --confirm
target/release/tt positions
target/release/tt risk flatten --confirm
target/release/tt doctor
```

The first `order buy` only previews. Flatten also halts the account; `tt risk resume --confirm --note "..."` lifts the halt. The demo keeps its data in `~/.om-demo`, apart from real data, and you can delete that folder afterwards. To use the real instrument list, see [running the service](docs/DEVELOPMENT.md#5-running-the-service).

## How it fits together

```mermaid
flowchart LR
    TT["tt<br/>command line"] -->|local socket| CORE["om-core<br/>the service"]
    UI["Desktop terminal"] --> CORE
    CORE --> RISK["Risk Gate and<br/>order execution"]
    RISK --> LEDGER[("Ledger and<br/>audit log")]
    RISK --> PAPER["Paper engine"]
    RISK -.->|off until verified| KITE["Zerodha"]
```

| Rule | Permanent test |
| --- | --- |
| The terms approved are the terms sent | `approval_cannot_be_bound_to_an_order_with_other_terms` |
| A request the broker may have accepted is never sent again | `crash_around_the_broker_call_is_reconciled_and_never_resent` |
| An exit can never become a new position, even after a restart | `exit_recovered_after_the_position_closed_never_becomes_an_entry` |
| No order is sent until recovery succeeds. Cancel and Halt always work | `failed_account_recovery_leaves_the_executor_unready_until_a_retry_succeeds` |

All of them are in [execution invariants](docs/EXECUTION-INVARIANTS.md).

**If a command exits with code `7`, the result is unconfirmed.** Do not place the order again. Check `tt order list` and run `tt reconcile`.

## Where to go next

| I want to… | Read |
| --- | --- |
| Understand the design | [Architecture in ten minutes, with a glossary](docs/ARCHITECTURE.md), then the [detailed design](docs/DESIGN.md) and [decisions](docs/DECISIONS.md) |
| Explore it visually | [Interactive blueprint](https://puneetvyas.github.io/OM/design-visual.html) |
| Change the code | [CONTRIBUTING.md](CONTRIBUTING.md), then the [code map](docs/CODE-MAP.md) |
| Review its safety | [Execution invariants](docs/EXECUTION-INVARIANTS.md), [recovery matrix](docs/RECOVERY-MATRIX.md), [security policy](SECURITY.md) |
| Audit it | [Requirements and where the code names them](docs/TRACEABILITY.md), [review history](docs/history/README.md), [changelog](CHANGELOG.md) |
| See what is planned | [Phases and releases](docs/DESIGN.md#8-release-1-paper--monitoring-implementation-roadmap), [functional specification](docs/spec/functional-specification.md) |
| Check exchange or broker facts | [NSE circulars](https://www.nseindia.com/resources/exchange-communication-circulars), [Kite Connect forum](https://kite.trade/forum/), [all references](docs/THIRD-PARTY.md#reference) |
| Work on it with a coding agent | [AGENTS.md](AGENTS.md) |

---

## Detailed Design, State Machine & Reference

Below is the full architecture, 10-state order lifecycle, crate status, safety guarantees, test commands, phasing roadmap, and exchange/broker reference links. If you prefer an interactive visual map, open [**OM (Order Manager) — Visual Blueprint ↗**](https://puneetvyas.github.io/OM/design-visual.html).

### Visual blueprint

[**Open the interactive visual blueprint ↗**](https://puneetvyas.github.io/OM/design-visual.html) · [Current Phase](https://puneetvyas.github.io/OM/design-visual.html#current-phase) · [Phases & decisions](https://puneetvyas.github.io/OM/design-visual.html#phases) · [Requirements & decisions table](https://puneetvyas.github.io/OM/design-visual.html#references) · [Offline HTML source](docs/design-visual.html)

Open the live blueprint directly in your browser (or download [docs/design-visual.html](docs/design-visual.html) for offline use). It covers the **OM (Order Manager)** architecture, a cumulative **Current Phase** view, per-phase breakdowns with every settled decision (`OD-1..6` and `ADR-01..30`), an interactive 10-state order lifecycle simulator, and a searchable, filterable table of all 138 requirements/acceptance scenarios plus 30 architecture decisions.

| Explore | Requirement | Design and implementation |
| --- | --- | --- |
| Service boundaries | [Where the core runs](docs/spec/functional-specification.md#where-the-core-service-runs) | [Component responsibilities](docs/DESIGN.md#component-responsibilities) · [Crate dependencies](docs/CODE-MAP.md#crate-boundaries) |
| Placement and fills | [Order entry](docs/spec/functional-specification.md#order-entry-and-management) · [Original lifecycle](docs/spec/functional-specification.md#order-lifecycle) | [Ten-state model](docs/DESIGN.md#4-order-lifecycle--integrity) · [Transitions](docs/DESIGN.md#complete-state-transition-matrix) · [State machine](crates/om-domain/src/order.rs) |
| Lost replies and late fills | [Order integrity](docs/spec/functional-specification.md#order-integrity-rules) | [Restart actions](docs/RECOVERY-MATRIX.md#orders) · [Matching rules](crates/om-domain/src/reconcile.rs) |
| Risk, Halt and Flatten | [Pre-trade checks](docs/spec/functional-specification.md#checks-before-every-order) · [Stop controls](docs/spec/functional-specification.md#stop-controls) | [Risk pipeline](docs/DESIGN.md#5-risk-gate--stop-controls) · [Execution invariants](docs/EXECUTION-INVARIANTS.md#invariants) · [Flatten legs](docs/RECOVERY-MATRIX.md#flatten-legs) |
| Persistence and audit | [Core records](docs/spec/functional-specification.md#core-records) | [Storage design](docs/DESIGN.md#6-data-model--storage-design) · [Schema](crates/om-storage/src/migrations.rs) |
| CLI and release readiness | [Command rules](docs/spec/functional-specification.md#command-rules) · [Acceptance scenarios](docs/spec/functional-specification.md#acceptance-scenarios) | [IPC boundaries](docs/DESIGN.md#7-local-ipc-cli--security-boundaries) · [Pre-live checks](docs/DECISIONS.md#4-pre-live-integration-verification-gate-phase-1b--r2-live) |

**Try the lost-reply scenario.** Open **Lost reply**, then select **Unknown**. Follow `INT-2` to see how tags relate to the order, and `ADR-10` to see why the 30-second escalation leaves the order unresolved. The [original specification](docs/spec/functional-specification.md#order-lifecycle) sketches eight states. The [technical design](docs/DESIGN.md#complete-state-transition-matrix) defines the ten used today.

### Status at a glance

| Part | Responsibility | Status |
| --- | --- | --- |
| [om-domain](crates/om-domain/) | Exact decimal money, 10-state order lifecycle, client tags, order matching, strict risk configuration | ✅ Phase 1A |
| [om-storage](crates/om-storage/) | SQLite ledger (Migrations 001–006), tamper-evident HMAC-SHA256 audit log, macOS Keychain | ✅ Phase 1A; schema through Migration 006 |
| [om-broker](crates/om-broker/) | Broker contract, Kite Connect and `kite` CLI adapters, market-feed decoding, instruments, pre-market checks | ✅ Phase 1B |
| [om-risk](crates/om-risk/) | Risk Gate (`RSK-1..11`), order execution, restart recovery, Halt and Flatten, paper trading | ✅ Phase 1C |
| [om-ipc](crates/om-ipc/) | Versioned local IPC messages, typed human replies, and socket/folder resolution shared by clients and service (`ADR-28`, `ADR-29`) | ✅ Phase 1D |
| [om-core](crates/om-core/) | Running service: one thread per account, reconciliation with the broker, live prices, demo mode, local socket | ✅ Phase 1D |
| [tt](crates/tt/) | Thin command line with previews, typed human views, JSON output and fixed exit codes (`0`, `2`–`7`) | ✅ Phase 1D |
| [om-market-history](crates/om-market-history/) · [DuckDB adapter](crates/om-market-history-duckdb/) | Ticks and candles, kept apart from the order ledger (`ADR-23`) | ✅ Phase 1D |
| [Desktop terminal](desktop/) | Multi-monitor trading workspace (Tauri v2 + React/TypeScript). Chart indicators and alerts are still planned | ✅ Phase 1E-1, signed off on 2027-01-02 |

See [docs/IMPLEMENTATION-STATUS.md](docs/IMPLEMENTATION-STATUS.md) for the capability matrix and [docs/history/phase-1d-signoff.md](docs/history/phase-1d-signoff.md) for the latest measured timings, test counts, and release verification results.

### Architecture and order lifecycle

#### System layers

Solid boxes are built. Dashed boxes are planned.

```mermaid
flowchart TB
    UI["Desktop terminal<br/>Tauri + React<br/>Phase 1E-1"]
    CLI["tt command line"]
    STRAT["Strategies<br/>Python, R3"]
    IPC["om-ipc<br/>IPC messages &amp;<br/>socket location"]
    CORE["om-core service<br/>Account actors, live feed,<br/>reconciliation"]
    HIST["om-market-history<br/>Ticks and candles"]
    RISK["om-risk<br/>Risk Gate<br/>AccountExecutor<br/>Halt and Flatten<br/>Paper Engine"]
    BROKER["om-broker<br/>BrokerAdapter<br/>Kite Connect<br/>Kite CLI<br/>Feed decoding"]
    STORE["om-storage<br/>SQLite ledger<br/>Audit chain<br/>Keychain"]
    DOM["om-domain<br/>Money, client tags<br/>Order lifecycle<br/>Risk settings"]

    UI --> IPC
    CLI --> IPC
    STRAT --> IPC
    CORE --> IPC
    CORE --> RISK
    CORE --> BROKER
    CORE --> HIST
    RISK --> BROKER
    RISK --> STORE
    RISK --> DOM
    BROKER --> STORE
    BROKER --> DOM
    STORE --> DOM

    classDef planned stroke-dasharray: 5 5
    class STRAT planned
```

Clients hold no broker credentials and depend only on `om-ipc`, never on `om-core` (`ADR-28`). Zerodha-specific behaviour stays inside `om-broker`, and the Paper Engine implements the same `BrokerAdapter` trait as the live adapters, so the order path is identical in both modes.

#### How an order is placed

```mermaid
flowchart TD
    C["Order command"] --> G{"Risk Gate"}
    G -->|Block| R["Save the decision and explain why"]
    G -->|Warn| W["Save as draft and wait for confirmation"]
    W -->|Confirmed| G
    G -->|Pass| Q["Save approved terms and deadline, then queue"]
    Q --> V{"Check again: terms, deadline, full Risk Gate"}
    V -->|No longer allowed| D["Close as Blocked. Nothing was sent"]
    V -->|Still allowed| S["Save as Submitting"]
    S --> A["Call the broker adapter"]
    A -->|Clear reply| L["Save the outcome"]
    A -->|Reply lost| U["Save as Unknown. Never resend"]
```

**Why saving first matters:** a row still in `RiskCheck` proves the order was never sent. A row in `Submitting` means the broker may have it. After a restart, `recover_account` checks the first kind again under its original approval and moves the second kind to `Unknown`. The [recovery matrix](docs/RECOVERY-MATRIX.md) covers every order, modify, Flatten and paper state.

#### Order lifecycle (10-state machine)

Main paths only. The [full state machine](docs/DESIGN.md#4-order-lifecycle--integrity) adds early fills, external orders and in-flight modifies and cancels.

```mermaid
stateDiagram-v2
    [*] --> Draft
    Draft --> RiskCheck: confirmed and saved
    Draft --> NotFilled: discarded
    RiskCheck --> Blocked: refused or expired
    RiskCheck --> Submitting: passed both checks
    Submitting --> Acknowledged: broker accepts
    Submitting --> NotFilled: broker rejects
    Submitting --> Unknown: reply lost or restart
    Unknown --> Acknowledged: matched by tag
    Unknown --> Filled: matched by tag
    Unknown --> NotFilled: matched or resolved by operator
    Acknowledged --> PartiallyFilled: part traded
    Acknowledged --> Filled: fully traded
    Acknowledged --> NotFilled: cancelled or expired
    PartiallyFilled --> Filled: rest traded
    PartiallyFilled --> PartiallyCancelled: rest cancelled
```

### Safety foundations and known limits

- **Idempotent scripts and lost replies.** Keep the original `--request-id` and placement terms. Repeating the same command returns the order's current result without placing it again. Changing the terms under that ID returns `REQUEST_ID_REUSED`, even after a successful modify. See the [identity tests](crates/om-core/tests/account_behaviour/identity.rs) and [recovery matrix](docs/RECOVERY-MATRIX.md).
- **Reviewed modifies.** The desktop sends a modify only for the order version you reviewed, and will not send another from any window until the service says the last one is settled ([`ADR-30`](docs/DECISIONS.md)). `tt order modify` does neither, so after exit 7 run `tt reconcile` first. Change orders only through OM: it does not take in a price, trigger, quantity or type changed elsewhere, for example in Kite. That [known limit](docs/RECOVERY-MATRIX.md#known-limit-terms-changed-at-the-broker) blocks live trading.
- **Exact money.** Prices and amounts use fixed-precision decimals ([money.rs](crates/om-domain/src/money.rs)).
- **Tamper-evident history.** Audit entries form an HMAC-SHA256 chain with a signed anchor outside the database ([audit.rs](crates/om-storage/src/audit.rs)).
- **One owner per account.** `AccountExecutor` keeps the approval and the rate queue private, verified by compile-fail doctests. Exits go first within caps of 8 a second and 400 a minute, counted from when each broker call returns ([execution/](crates/om-risk/src/execution/)).
- **Controls that survive a crash.** Halt finds open orders from the ledger, and Flatten resumes each position where it stopped ([controls/](crates/om-risk/src/controls/)).
- **Property-tested boundaries.** Random event sequences never violate order lifecycle invariants ([order_properties.rs](crates/om-domain/tests/order_properties.rs)), and arbitrary byte frames never panic or invent negative prices in the binary feed decoder ([feed_properties.rs](crates/om-broker/tests/feed_properties.rs)).

**Known limits:**

- The service trades on paper only. Live login, live margin estimates and live latency are [open items](docs/history/phase-1d-review.md#5-open-items).
- Prior-day `Day` orders absent from today's broker book are flagged unverified until explicit audited `tt order resolve-eod` resolution.
- Commodity and currency contracts whose size OM does not know are refused.
- Broker adapters are public Rust types. Sending orders only through `AccountExecutor` is a rule, not something the compiler enforces.
- Zerodha API facts `Z-1`–`Z-6` ([`Z-1`–`Z-8`](docs/DECISIONS.md#3-zerodha-api-facts-to-verify-manually-before-r2-live)) are verified. **R1 exit** still needs 10 real trading days of live monitoring and paper trading; **R2 live enablement** separately needs `L-1`–`L-4` (`L-3` round-trip passed, rebuild check open), `L-6`, `L-7`, `Z-7`–`Z-8`, and Oct 2027 Diwali Muhurat circulars.
- macOS is the only supported platform (Keychain).

### Run the tests

You need Rust `1.100` or newer (`rust-toolchain.toml` pins the toolchain version). Fetch locked dependencies once, then run offline:

```sh
cargo fetch --locked
cargo test --locked --offline
```

Execution invariants and latency benchmarks (run on an idle machine):

```sh
cargo test -p om-risk --test execution_invariants --locked --offline
cargo test --release --locked --offline -p om-risk --test perf_nfr -- --ignored --test-threads=1 --nocapture
```

Before a commit or pull request, run all [standard verification commands](docs/DEVELOPMENT.md#2-standard-verification-commands): format, lint, tests, rustdoc, and the document checks (`blueprint_index.py`, `traceability.py`, `check_links.py`).

### Phasing and roadmap

| Phase / Release | Status | Scope & Key Deliverables | Reference / Review |
| --- | --- | --- | --- |
| **1A · `v0.02`** | ✅ Done | [om-domain](crates/om-domain/) (Decimal money, 10-state FSM, `ClientTag`, 3-tier matcher, strict risk config) & [om-storage](crates/om-storage/) (atomic SQLite ledger Migrations 001–004, HMAC-SHA256 audit + signed anchor, macOS Keychain) | [Phase 1A review](docs/history/phase-1a-review.md) |
| **1B · `v0.3`–`v0.3.1`** | ✅ Done | [om-broker](crates/om-broker/) (Kite Connect REST & state-bound OAuth, hardened `/usr/bin/curl`, SNTP, instrument guards, binary WS codecs, dual-clock staleness, 2026–2027 calendar, account-verified `kite` CLI, 7-point pre-market checks) | [Phase 1B review](docs/history/phase-1b-review.md) |
| **1C · `v0.4`–`v0.4.1`** | ✅ Done | [om-risk](crates/om-risk/) (fail-closed Risk Gate `RSK-1..11`, account-owned `AccountExecutor`, exit-first `8/s` + `400/min` queue, `recover_account`, batched Halt & durable per-leg Flatten, offline Paper Engine with checked saves & April 2026 `charges.toml`) | [Phase 1C review](docs/history/phase-1c-review.md) |
| **1D · `v0.5`** | ✅ Done | [om-ipc](crates/om-ipc/), [om-core](crates/om-core/) service (one thread per account, Halt first, reconciliation, live Kite feed, `OM_DEMO=1`, local socket), [tt](crates/tt/) CLI (`--json`, exit codes `0`, `2`–`7`), and market history with optional DuckDB/Parquet store | [Phase 1D review](docs/history/phase-1d-review.md) · [Phase 1D sign-off](docs/history/phase-1d-signoff.md) |
| **1F · `v0.6`** | ✅ Done | Operational hardening (`SEC-2` device-authenticated trading lock, `SEC-3` encrypted backup & recoverable `--restore`, non-blocking OAuth & feed supervision, Paper delta journal, safe EOD order resolution, durable `ist_date` accepted diffs, exact-decimal margin estimate, `tt` CLI polish), `ACT-1..5` & `ACT-7..12` drills (`ACT-6` deferred to R2), 10-day clock-advancing soak, full-session `NFR-3` RSS check, and confirmed 2027 MCX/CDS calendars | [Phase 1F review](docs/history/phase-1f-review.md) · [Phase 1F sign-off](docs/history/phase-1f-signoff.md) |
| **1E-1** | ✅ Signed off on 2027-01-02 | Desktop terminal core: backwards-compatible IPC, Tauri v2 shell with no credentials, layouts, link groups, command palette, watchlists, 5-level depth, preview-first Paper ticket, blotter, health, and a fail-closed order latch. Chart indicators and alerts remain planned | [Phase 1E-1 review](docs/history/phase-1e-1-review.md) |
| **Maintainability** | Merged | Ledger writes, accepted position differences (`clean_exit`, Migration 006), one trading-lock path, and typed `tt` human views. [Pull request 19](https://github.com/puneetvyas/OM/pull/19). `v0.6` stays the latest tag | [Section 11](docs/history/phase-1e-1-review.md#11-whole-codebase-maintainability-review-claude-senior-reviewer) |
| **Desktop order handling** | Awaiting sign-off | Modify in the desktop, order states in words, tick-size refusal in previews, layout fixes, and a stricter rate cap | [Desktop UI review](docs/history/2027-01-02-desktop-ui-review.md) |
| **R2** | Planned | Manual live execution via Kite Connect after R1 exit (10 real trading days) and [R2 pre-live checks (`L-1`–`L-4`, `L-6`, `L-7`)](docs/DECISIONS.md#4-pre-live-integration-verification-gate-phase-1b--r2-live) & [`Z-7`–`Z-8`](docs/DECISIONS.md#3-zerodha-api-facts-to-verify-manually-before-r2-live) *(verified: `L-5`, `Z-1`–`Z-6`; `L-3` round-trip passed, rebuild check open)* | [DECISIONS.md](docs/DECISIONS.md) |
| **R3–R4** | Planned | Isolated Python strategy runtime & backtesting (`R3`); market replay, scanner, option stress testing & Console imports (`R4`) | [IMPLEMENTATION-STATUS.md](docs/IMPLEMENTATION-STATUS.md) |

Git tags track project milestones (`v0.01`, `v0.02`, `v0.3`, `v0.3.1`, `v0.4`, `v0.4.1`, `v0.5`, ...); internal Rust crate versions in [Cargo.toml](Cargo.toml) remain `0.1.0` until R1 (`v1.0.0`).

### NSE and Kite resources

| Source | Use it for | Related OM artefact |
| --- | --- | --- |
| NSE [market timings and holidays](https://www.nseindia.com/resources/exchange-communication-holidays) · [exchange circulars](https://www.nseindia.com/resources/exchange-communication-circulars) | Verify trading sessions, holidays, and exceptional dates | [Calendar](config/holidays.toml) · [Pre-market checks](docs/PREMARKET-CHECKS.md) |
| Kite Connect [instruments and quotes](https://kite.trade/docs/connect/v3/market-quotes/) · [WebSocket streaming](https://kite.trade/docs/connect/v3/websocket/) | Check instrument fields and binary tick formats | [Instrument loader](crates/om-broker/src/instruments.rs) · [Feed decoder](crates/om-broker/src/kite_ws.rs) |
| Kite Connect [orders](https://kite.trade/docs/connect/v3/orders/) · [official Kite CLI](https://github.com/zerodha/kite-cli) | Compare order parameters, responses, and CLI behaviour | [REST adapter](crates/om-broker/src/kite_connect.rs) · [CLI adapter](crates/om-broker/src/kite_cli.rs) |
| Zerodha [charges](https://zerodha.com/charges/) | Review statutory & brokerage assumptions for simulated fills | [Charge schedule](config/charges.toml) · [Paper calculations](crates/om-risk/src/paper/charges.rs) |

**Community forums:** Use the [Kite Connect developer forum](https://kite.trade/forum/) for API integration discussions and [TradingQ&A](https://tradingqna.com/) for trading and platform questions; always verify against official exchange circulars and broker documentation before changing behaviour.

## Scope and use

OM is a private project for personal and immediate family use ([`ADR-05`](docs/DECISIONS.md)). **All rights reserved**—this code is not open-source software, and no licence is granted for copying, modifying, distributing, or other use.

OM is provided **"AS IS"**, without warranty of any kind, and the author accepts no responsibility or liability for any trading losses, system failures, or regulatory outcomes. It is not affiliated with, endorsed by, or supported by Zerodha or any exchange, and nothing in this repository constitutes investment, trading, legal, or tax advice.


