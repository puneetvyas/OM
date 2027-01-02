# Architecture in ten minutes

[Home](../README.md) · [Code map](CODE-MAP.md) · [Detailed design](DESIGN.md) · [Decisions](DECISIONS.md)

OM is one local service, `om-core`, and its clients. The service holds the credentials, the order ledger and every trading rule. Clients send it requests over a local socket and show the replies.

## The parts

Solid boxes are built. Dashed boxes are planned.

```mermaid
flowchart TB
    CLI["tt<br/>command line"]
    UI["Desktop terminal"]
    STRAT["Strategies"]
    IPC["om-ipc<br/>messages and socket location"]
    CORE["om-core<br/>one thread per account<br/>reconciliation, live prices"]
    HIST["om-market-history<br/>ticks and candles"]
    RISK["om-risk<br/>Risk Gate, execution<br/>Halt, Flatten, Paper"]
    BROKER["om-broker<br/>broker contract<br/>Kite adapters"]
    STORE["om-storage<br/>ledger, audit, Keychain"]
    DOM["om-domain<br/>money, order lifecycle"]

    CLI --> IPC
    UI --> IPC
    STRAT --> IPC
    CORE --> IPC
    CORE --> RISK
    CORE --> HIST
    RISK --> BROKER
    BROKER --> STORE
    STORE --> DOM

    classDef planned stroke-dasharray: 5 5
    class STRAT planned
```

An arrow means "depends on". Some direct arrows are left out; the [code map](CODE-MAP.md#crate-boundaries) has them all. Three boundaries matter most when you change something:

- **Clients know only the messages.** `tt` depends on `om-ipc`, never on `om-core`, so a client cannot reach the ledger or a broker ([ADR-28](DECISIONS.md)).
- **Zerodha's wording stays in `om-broker`.** Everything above it uses the `BrokerAdapter` trait. Paper trading implements the same trait, so both modes take the same path.
- **Only `om-risk` sends orders.** Its `AccountExecutor` owns the broker handle and the queue.

## How an order travels

```mermaid
flowchart TD
    C["Order command"] --> T{"Price on a tick?"}
    T -->|No| P["Refuse. Nothing is saved"]
    T -->|Yes| G{"Risk Gate"}
    G -->|Block| R["Save the decision and explain why"]
    G -->|Warn| W["Save as a draft and wait for confirmation"]
    W -->|Confirmed| G
    G -->|Pass| Q["Save the approved terms and deadline, then queue"]
    Q --> V{"Check again: terms, deadline, full Risk Gate"}
    V -->|No longer allowed| D["Close as Blocked. Nothing was sent"]
    V -->|Still allowed| S["Save as Submitting"]
    S --> A["Call the broker, then count the rate slot"]
    A -->|Clear reply| L["Save the outcome"]
    A -->|Reply lost| U["Save as Unknown. Never resend"]
```

OM saves before it acts. A row still in `RiskCheck` proves the order was never sent. A row in `Submitting` means the broker may have it. After a restart, OM checks the first kind again under its original approval, and looks for the second kind in the broker's order book. It never sends an order twice to find out.

## The order lifecycle

These are the main paths. The [full table](DESIGN.md#complete-state-transition-matrix) adds early fills, orders placed outside OM, and modifies and cancels in progress.

```mermaid
stateDiagram-v2
    [*] --> Draft
    Draft --> RiskCheck: confirmed and saved
    Draft --> NotFilled: discarded
    RiskCheck --> Blocked: refused, expired or withdrawn
    RiskCheck --> Submitting: passed both checks
    Submitting --> Acknowledged: broker accepts
    Submitting --> NotFilled: certainly not accepted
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

The state says how far an order got. The saved broker status is separate: it is what the broker last said about the order. An order that ends without a fill has one of these pairs:

| What happened | State | Broker status |
| --- | --- | --- |
| The Risk Gate refused the order | `Blocked` | None |
| The order was approved and queued, but then expired, was withdrawn or no longer passed the checks | `Blocked` | None |
| A draft was discarded | `NotFilled` | None |
| The broker adapter refused it before anything was sent, for example because the session had expired | `NotFilled` | None |
| The broker answered that OM sends too many requests (HTTP 429) | `NotFilled` | None |
| The broker refused the order | `NotFilled` | `Rejected` |
| The order was open and then cancelled | `NotFilled` | `Cancelled` |

`Blocked` therefore proves that the broker was never called. `NotFilled` alone does not say whether it was.

## Threads

Each account has one thread. It owns that account's ledger, executor and broker calls, so none of them needs a lock. Requests wait in a mailbox, and Halt has its own lane. Between broker reads the thread asks whether a Halt is waiting. Market history is written by another thread, so a slow disk there cannot delay an order.

## When something goes wrong

| Event | What OM does | Where it is defined |
| --- | --- | --- |
| The reply to an order is lost | Marks it `Unknown` and looks it up by its tag | [Recovery matrix](RECOVERY-MATRIX.md) |
| The reply to a modify is lost | Reserves the larger exposure until reconciliation settles it. The desktop blocks another modify of that order until the service says it is settled | [Recovery matrix](RECOVERY-MATRIX.md#lost-modify-replies), [ADR-30](DECISIONS.md) |
| An order is changed outside OM, for example in Kite | Takes in fills and the final state, but **not** a changed price, trigger, quantity or type. It keeps its own saved terms. This blocks live trading | [Known limit](RECOVERY-MATRIX.md#known-limit-terms-changed-at-the-broker) |
| A price is too large to calculate with, near 10^28 rupees | Nothing safe: the account thread stops, and Halt with it. This blocks live trading | [Known limit](RECOVERY-MATRIX.md#known-limit-a-value-too-large-to-calculate) |
| An order changes between preview and confirm of a modify | Refuses with `ORDER_CHANGED`, if the client named the version it reviewed | [ADR-30](DECISIONS.md) |
| A limit or trigger price falls between ticks | Refuses with `PRICE_NOT_ON_TICK`, in the preview and for a saved draft too | [Invariant S13](EXECUTION-INVARIANTS.md#service-rules-om-core) |
| The service crashes | Recovers every order before accepting new ones | [Invariant E12](EXECUTION-INVARIANTS.md#invariants) |
| The ledger and the broker disagree about a position | Halts once two readings show the same difference | [ADR-25](DECISIONS.md) |
| A price, margin or contract size is unknown | Refuses the order | [ADR-26](DECISIONS.md) |
| The daily loss limit is broken | Halts. Exits still work | [Risk rules](DESIGN.md#5-risk-gate--stop-controls) |
| Someone edits the audit log | Verification fails, and `tt doctor` reports it | [ADR-14](DECISIONS.md) |

## Glossary

| Term | Meaning |
| --- | --- |
| **Acknowledged** | The broker accepted the order. Nothing may have traded yet |
| **Anchor** | A signed record of the newest audit entry, kept outside the database. It shows if later entries were removed |
| **BOD capital** | Account capital at the beginning of the day. Percentage limits are measured against it |
| **Client tag** | A short code OM sends with each order, used to find the order again if the reply is lost |
| **CNC, MIS, NRML** | Zerodha product types: delivery, intraday, and overnight derivatives |
| **Draft** | An order saved but not approved, usually waiting for someone to accept a warning |
| **Exit** | An order that may only reduce a position. Exits go before entries in the queue |
| **Flatten** | Halt, then close every position. It continues after a restart |
| **Halt** | Stop new risk: cancel open entries and refuse new ones. Protective stops stay |
| **IST** | Indian Standard Time, UTC+05:30. OM stores UTC and uses IST for exchange rules |
| **Clean exit** | `accepted_position_diffs.clean_exit`. Today's accepted differences reload only when it is set, and startup clears it before trusting them |
| **Ledger** | The SQLite database that holds orders, fills and decisions |
| **LTP** | Last traded price |
| **Market protection** | A limit on how far from the last price a market order may trade |
| **MCX, CDS, NFO** | Commodity, currency, and equity derivatives segments |
| **Paper** | Simulated trading, with the same order path and no broker |
| **Postback** | An order update the broker pushes over the live feed |
| **Rate slot** | Room for one of the 8 broker calls a second (400 a minute) OM allows itself. Placements wait for one, a modify is refused without one, and cancels go ahead regardless. Every call counts from when it returns, even if the broker refuses it or the call times out |
| **Reconciliation** | Comparing the ledger with the broker's orders, trades and positions |
| **Risk Gate** | The rules (`RSK-1` to `RSK-11`) every order must pass twice: when placed and before it is sent |
| **Tick** | One price update from the feed. Also the smallest price step of an instrument |
| **Version** | A number that goes up each time an order is saved. A modify can name the version that was reviewed |
| **Unknown** | The broker may or may not have the order. OM never resends it |

IDs such as `RSK-4` are requirements from the [functional specification](spec/functional-specification.md). `ADR` marks a [decision](DECISIONS.md), `L` a check before live trading and `Z` an open question about Zerodha's API. [TRACEABILITY.md](TRACEABILITY.md) lists the files that name each requirement.
