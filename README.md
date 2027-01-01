# OM · Order management for Zerodha

[Start here](#start-here) · [Status](#status-at-a-glance) · [Architecture](#architecture) · [Safety](#safety-rules-and-the-tests-behind-them) · [Run the tests](#run-the-tests) · [Roadmap](#phasing-and-roadmap) · [For coding agents](AGENTS.md) · [NSE & Kite resources](#nse-and-kite-resources)

OM is a Rust order management engine for a keyboard-driven Zerodha trading terminal across equity, derivatives, currency and commodities. It is built around one question: **if the process stops after sending an order, how can it restart without placing that order twice?**

Its answer is to save every order to SQLite before the broker is called, tag it with a unique client identifier, and treat a lost reply as *unknown* rather than failed. An uncertain order is never resent; it waits to be matched against the broker's own order book.

> **Current release: `v0.4` · Phases 1A–1C complete, Phase 1D next.**
> Four Rust libraries are built, tested and reviewed, including a paper trading engine that runs without a broker connection. There is no runnable application yet: Phase 1D adds the `om-core` service and the `tt` command line. Live trading stays off until the [pre-live checks (`L-1`–`L-5`)](docs/DECISIONS.md#4-pre-live-integration-verification-gate-phase-1b--r2-live) pass; no part of OM has yet traded through a real Zerodha session.

## Start here

| I want to… | Where to go |
| --- | --- |
| Understand the product | [Functional specification](docs/spec/functional-specification.md) · [What is built and what is not](docs/IMPLEMENTATION-STATUS.md) |
| Understand the design | [Technical design & schema](docs/DESIGN.md) · [22 architecture decisions](docs/DECISIONS.md) · [Interactive HTML blueprint](docs/design-visual.html) (download and open in a browser) |
| Review the safety of execution | [Execution invariants](docs/EXECUTION-INVARIANTS.md) · [Recovery matrix](docs/RECOVERY-MATRIX.md) · [Invariant tests](crates/om-risk/tests/execution_invariants.rs) · [Phase 1C review log](docs/reviews/phase-1c-review.md) |
| Change the code | [Code map & change guide](docs/CODE-MAP.md) · [Developer guide](docs/DEVELOPMENT.md) |
| Work on it with a coding agent | [AGENTS.md](AGENTS.md) |
| Check trading policy | [Risk defaults](config/defaults.toml) · [Pre-market checks](docs/PREMARKET-CHECKS.md) · [Trading calendar](config/holidays.toml) · [Charges](config/charges.toml) |

## Status at a glance

| Library | Responsibility | Status |
| --- | --- | --- |
| [om-domain](crates/om-domain/) | Exact decimal money, 10-state order lifecycle, client tags, order matching, risk configuration | ✅ Phase 1A |
| [om-storage](crates/om-storage/) | SQLite ledger, tamper-evident audit log, macOS Keychain | ✅ Phase 1A |
| [om-broker](crates/om-broker/) | Broker contract, Kite Connect and `kite` CLI adapters, market-feed decoding, instruments, pre-market checks | ✅ Phase 1B |
| [om-risk](crates/om-risk/) | Risk Gate, order execution, restart recovery, Halt and Flatten, paper trading | ✅ Phase 1C |
| `om-core`, `tt` | Running service, live feed connection, reconciliation loop, command line | ⏳ Phase 1D, next |
| Desktop terminal | Multi-monitor trading workspace | Planned, Phase 1E |

**Evidence at `v0.4`** (1 January 2027; later results go in the [review logs](docs/reviews/)):

| Measure | Result |
| --- | --- |
| Tests | 133 passed, 0 failed; 2 need macOS Keychain or loopback sockets and [run separately](docs/DEVELOPMENT.md#ignored-integration-tests-run-explicitly-outside-restricted-sandboxes) |
| Review | 22 rounds across three phases, each finding logged with its fix: [1A](docs/reviews/phase-1a-review.md) (8), [1B](docs/reviews/phase-1b-review.md) (8), [1C](docs/reviews/phase-1c-review.md) (6) |
| Confirmation to broker entry, p99 | 17–18 ms on the development Mac; one review run measured 46 ms. The limit is 50 ms |
| Halt with 50 open orders | 18–21 ms with a simulated broker |

Timings include durable disk writes. They exclude live HTTPS and communication with a desktop client.

## Architecture

### System layers

Solid boxes are built. Dashed boxes are planned.

```mermaid
flowchart TB
    UI["Desktop terminal<br/>Tauri + React<br/>Phase 1E"]
    CLI["tt command line<br/>Phase 1D"]
    STRAT["Strategies<br/>Python, R3"]
    CORE["om-core service<br/>IPC, live feed<br/>reconciliation<br/>Phase 1D"]
    RISK["om-risk<br/>Risk Gate<br/>AccountExecutor<br/>Halt and Flatten<br/>Paper Engine"]
    BROKER["om-broker<br/>BrokerAdapter<br/>Kite Connect<br/>Kite CLI<br/>Feed decoding"]
    STORE["om-storage<br/>SQLite ledger<br/>Audit chain<br/>Keychain"]
    DOM["om-domain<br/>Money, client tags<br/>Order lifecycle<br/>Risk settings"]

    UI --> CORE
    CLI --> CORE
    STRAT --> CORE
    CORE --> RISK
    CORE --> BROKER
    RISK --> BROKER
    RISK --> STORE
    RISK --> DOM
    BROKER --> STORE
    BROKER --> DOM
    STORE --> DOM

    classDef planned stroke-dasharray: 5 5
    class UI,CLI,STRAT,CORE planned
```

Clients will hold no broker credentials. Zerodha-specific behaviour stays inside `om-broker`, and the Paper Engine implements the same `BrokerAdapter` trait as the live adapters, so the order path is the same in both modes.

### How an order is placed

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

### Order lifecycle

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

## Safety rules and the tests behind them

Five of the thirteen [execution invariants](docs/EXECUTION-INVARIANTS.md). Each has a permanent test.

| Rule | Test |
| --- | --- |
| The terms approved are the terms sent | `approval_cannot_be_bound_to_an_order_with_other_terms` |
| A request the broker may have accepted is never sent again | `p0_2_crash_around_the_broker_call_is_reconciled_and_never_resent` |
| An order approved as an exit can never become a new position, even after a restart | `r4_exit_recovered_after_the_position_closed_never_becomes_an_entry` |
| A restart or a longer timeout never revives an expired order | `r4_longer_ttl_never_revives_an_order_even_after_several_restarts` |
| No order is sent until recovery fully succeeds; cancel and Halt always work | `r5_failed_account_recovery_leaves_the_executor_unready_until_a_retry_succeeds` |

Other foundations:

- **Exact money.** Prices and amounts use fixed-precision decimals ([money.rs](crates/om-domain/src/money.rs)).
- **Tamper-evident history.** Audit entries form an HMAC-SHA256 chain with a signed anchor outside the database ([audit.rs](crates/om-storage/src/audit.rs)).
- **One owner per account.** `AccountExecutor` keeps the approval and the rate queue private, which compile-time tests check. Exits go first within caps of 8 a second and 400 a minute ([execution/](crates/om-risk/src/execution/)).
- **Controls that survive a crash.** Halt finds open orders from the ledger, and Flatten resumes each position where it stopped ([controls/](crates/om-risk/src/controls/)).

### Known limits

- `Unknown` orders are held safely and the matching rules exist, but the loop that fetches broker data and applies them arrives in Phase 1D.
- Broker adapters are public Rust types. Sending orders only through `AccountExecutor` is a rule for the Phase 1D service, not something the compiler enforces.
- Flatten does not yet carry contract multipliers, so it must not be used for commodity, currency or derivative positions.
- Several Zerodha API questions ([`Z-1`–`Z-8`](docs/DECISIONS.md#3-zerodha-api-facts-to-verify-manually-before-r2-live)) are still open.
- macOS is the only platform in use. There is no CI yet; the checks below run locally.

## Run the tests

You need a recent stable Rust toolchain. Fetch the locked dependencies once, then work offline:

```sh
cargo fetch --locked
cargo test --workspace --locked --offline
```

Execution invariants and latency on their own:

```sh
cargo test -p om-risk --test execution_invariants --locked --offline
cargo test -p om-risk --test perf_nfr --release --locked --offline -- --nocapture
```

Before a commit or release, run the [four required checks](docs/DEVELOPMENT.md#2-standard-verification-commands): format, lint, tests and documentation.

## Phasing and roadmap

| Phase / Release | Status | Scope & Key Deliverables | Reference / Review |
| --- | --- | --- | --- |
| **1A · `v0.02`** | ✅ Done | [om-domain](crates/om-domain/) (Decimal money, 10-state FSM, `ClientTag`, 3-tier matcher, risk config) & [om-storage](crates/om-storage/) (atomic SQLite ledger, HMAC-SHA256 audit + signed anchor, macOS Keychain) | [Phase 1A review](docs/reviews/phase-1a-review.md) |
| **1B · `v0.3`–`v0.3.1`** | ✅ Done | [om-broker](crates/om-broker/) (Kite Connect REST & state-bound OAuth, hardened `/usr/bin/curl`, SNTP, instrument guards, binary WS codecs, dual-clock staleness, 2026–2027 calendar, account-verified `kite` CLI, 7-point pre-market checks) | [Phase 1B review](docs/reviews/phase-1b-review.md) |
| **1C · `v0.4`** | ✅ Done | [om-risk](crates/om-risk/) (fail-closed Risk Gate `RSK-1..11`, account-owned `AccountExecutor`, exit-first `8/s` + `400/min` queue, `recover_account`, batched Halt & durable per-leg Flatten, offline Paper Engine with checked saves & April 2026 `charges.toml`) | [Phase 1C review](docs/reviews/phase-1c-review.md) |
| **1D** | ⏳ Next | `om-core` headless daemon (per-account blocking actors, IPC, live Kite WS driver, WS-buffer-first reconciliation loop, Parquet/DuckDB history) & `tt` companion CLI (`--json`, exit codes `0..7`) | [DESIGN.md](docs/DESIGN.md) · [DEVELOPMENT.md](docs/DEVELOPMENT.md#4-phase-1d-consumer-contracts) |
| **1E** | Planned | Keyboard-first multi-monitor desktop terminal (Tauri v2 + React/TypeScript): watchlists, charts, depth ladder, order tickets, system health | [DESIGN.md](docs/DESIGN.md#8-release-1-paper--monitoring-implementation-roadmap) |
| **1F (R1 Exit)** | Planned | Failure drills (`ACT-1`–`5`, `ACT-8`–`12`) + **10 trading days of live monitoring and paper trading** with zero unexplained account differences | [Functional spec](docs/spec/functional-specification.md) |
| **R2** | Planned | Manual live execution via Kite Connect after completing [pre-live checks (`L-1`–`L-5`)](docs/DECISIONS.md#4-pre-live-integration-verification-gate-phase-1b--r2-live) & [Zerodha API checks (`Z-1`–`Z-8`)](docs/DECISIONS.md#3-zerodha-api-facts-to-verify-manually-before-r2-live) | [DECISIONS.md](docs/DECISIONS.md) |
| **R3–R4** | Planned | Isolated Python strategy runtime & backtesting (`R3`); market replay, scanner, option stress testing & Console imports (`R4`) | [IMPLEMENTATION-STATUS.md](docs/IMPLEMENTATION-STATUS.md) |

Git tags track project milestones (`v0.01`, `v0.02`, `v0.3`, `v0.3.1`, `v0.4`, `v0.4.1`, ...); internal Rust crate versions in [Cargo.toml](Cargo.toml) remain `0.1.0` until R1 (`v1.0.0`).

## NSE and Kite resources

| Source | Use it for | Related OM artefact |
| --- | --- | --- |
| NSE [market timings and holidays](https://www.nseindia.com/resources/exchange-communication-holidays) · [exchange circulars](https://www.nseindia.com/resources/exchange-communication-circulars) | Verify trading sessions, holidays, and exceptional dates | [Calendar](config/holidays.toml) · [Pre-market checks](docs/PREMARKET-CHECKS.md) |
| Kite Connect [instruments and quotes](https://kite.trade/docs/connect/v3/market-quotes/) · [WebSocket streaming](https://kite.trade/docs/connect/v3/websocket/) | Check instrument fields and binary tick formats | [Instrument loader](crates/om-broker/src/instruments.rs) · [Feed decoder](crates/om-broker/src/kite_ws.rs) |
| Kite Connect [orders](https://kite.trade/docs/connect/v3/orders/) · [official Kite CLI](https://github.com/zerodha/kite-cli) | Compare order parameters, responses, and CLI behaviour | [REST adapter](crates/om-broker/src/kite_connect.rs) · [CLI adapter](crates/om-broker/src/kite_cli.rs) |
| Zerodha [charges](https://zerodha.com/charges/) | Review statutory & brokerage assumptions for simulated fills | [Charge schedule](config/charges.toml) · [Paper calculations](crates/om-risk/src/paper/charges.rs) |

**Community forums:** Use the [Kite Connect developer forum](https://kite.trade/forum/) for API integration discussions and [TradingQ&A](https://tradingqna.com/) for trading and platform questions; always verify against official exchange circulars and broker documentation before changing behaviour.

## Scope and use

OM is a private project for personal and immediate family use ([`ADR-05`](docs/DECISIONS.md)). It is not affiliated with Zerodha, it is not investment advice, and no licence is granted for other use.
