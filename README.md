# OM · Order management for Zerodha

[![CI](https://github.com/puneetvyas/OM/actions/workflows/ci.yml/badge.svg)](https://github.com/puneetvyas/OM/actions/workflows/ci.yml)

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
    UI["Desktop terminal<br/>(planned)"] -.-> CORE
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

## Scope and use

OM is a private project for personal and immediate family use ([`ADR-05`](docs/DECISIONS.md)). It is not affiliated with Zerodha, it is not investment advice, and no licence is granted for other use.
