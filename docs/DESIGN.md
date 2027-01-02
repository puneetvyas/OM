# OM — Technical Architecture & Design

> Derived from [Business & Functional Specification](spec/functional-specification.md) (Dec 25, 2026).
> Status: **Active — Phases 1A–1D and 1F are tagged through `v0.6`. Phase 1E-1 (desktop terminal core) is signed off. Chart indicators and alerts remain planned. Ledger, trading-lock, and CLI-view maintainability is merged in pull request 19. A second maintainability round is merged in pull request 20. Desktop order handling and layout fixes await operator sign-off.** (updated 2 Jan 2027).
> New to OM? Start with [Architecture in ten minutes](ARCHITECTURE.md). This document has the detail, including parts that are planned.

[Home](../README.md) · [Interactive visual blueprint](https://puneetvyas.github.io/OM/design-visual.html) · [Order transitions](#complete-state-transition-matrix) · [Requirements](spec/functional-specification.md)

## 1. Architectural Principles

1. **Single Core Service, Multiple Clients.** One Rust daemon (`om-core`) owns broker credentials, market feeds, order state, the risk gate, and the SQLite ledger. The desktop UI, `tt` CLI, and Python strategies are unprivileged clients over a local IPC boundary.
2. **Fail-Closed Risk Gate.** Every order—manual, CLI, basket, alert, or strategy—passes the same synchronous risk gate before leaving the machine. If the gate cannot evaluate, new risk-increasing orders are blocked.
3. **Broker-Agnostic Core.** All Zerodha-specific schemas, error strings, and transport quirks live inside the adapter layer so additional brokers can be added later without touching domain logic.
4. **Paper-First Parity.** The Paper Engine implements the same `BrokerAdapter` trait as Kite Connect, so UI flows, CLI commands, risk rules, and Python strategies run unchanged across paper and live modes.
5. **Write-Before-Send & Tag-Based Reconciliation.** Every order is persisted to SQLite with a unique client tag before any network call. Network timeouts enter `Unknown` and are reconciled by tag against Zerodha's order book—never blindly retried.
6. **Exact Money & Time Representation.** All monetary values use fixed-precision decimal arithmetic (never IEEE-754 floats). All timestamps are stored in UTC and formatted in IST (`Asia/Kolkata`) at display boundaries.

---

## 2. System Architecture

![System Architecture](spec/images/chart-c2d922e13df01eee.png)

```mermaid
flowchart TD
    subgraph Clients["Clients (Zero Broker Credentials)"]
        UI["Desktop Terminal (Tauri + React/TS)"]
        CLI["Command Line (tt CLI)"]
        STRAT["Strategies & Local Scripts (Python, isolated procs)"]
    end

    subgraph Core["om-core (Rust Local Daemon / Private Server in R3)"]
        API["Local IPC / Auth API (Unix Socket / Loopback TLS)"]
        MKT["Market Data Hub (WS multiplexer, candles, Greeks, staleness)"]
        OMS["Order Manager (10-state FSM, idempotency, reconciliation)"]
        RISK["Risk Gate (RSK-1..11, rate limiter, Halt & Flatten)"]
        LEDGER[("SQLite Ledger & Append-Only Audit Log")]
        HIST[("Parquet + DuckDB Tick/Candle Store")]
        KEYCHAIN["OS Secure Store (Keychain / DPAPI / Secret Service)"]
    end

    subgraph Adapters["Broker Adapter Layer"]
        PAPER["Paper Engine (R1 simulated fills, slippage, charges)"]
        KITE["Kite Connect Adapter (Primary live WS + REST, Static IP)"]
        KCLI["Kite CLI Adapter (Optional reads, diagnostics, manual fallback)"]
    end

    UI <--> API
    CLI <--> API
    STRAT <--> API

    API <--> MKT
    API <--> OMS
    OMS --> RISK
    RISK --> LEDGER
    OMS <--> LEDGER
    MKT <--> HIST
    KITE --> KEYCHAIN

    RISK --> PAPER
    RISK --> KITE
    RISK --> KCLI
```

### Component Responsibilities

| Component | Language | Responsibility |
| --- | --- | --- |
| **`om-core`** | Rust | Headless service managing sessions, market subscriptions, order FSM, risk gate, rate limits, reconciliation, SQLite ledger, and Parquet writers. |
| **`tt` CLI** | Rust | Thin client to `om-core`. Preview-by-default order commands, `--confirm` / `--live`, typed human views, versioned `--json` output, deterministic exit codes, shell completions. |
| **`om-desktop`** | Tauri + TypeScript (React) | Phase 1E-1 terminal: layouts, command palette, watchlists, depth, Paper order ticket, blotter with modify and cancel, and health. Holds no secrets. Chart indicators and alerts remain planned. |
| **`om-strategies`** | Python | Isolated child processes per strategy (R3) communicating over scoped local tokens; backtesting engine over DuckDB/Parquet. |

---

## 3. Repository Layout

```text
OM/
├── README.md, CONTRIBUTING.md, SECURITY.md, CODE_OF_CONDUCT.md, CHANGELOG.md, AGENTS.md
├── .github/                          # Pull request and issue templates
├── scripts/                          # Generated tables and link check
├── Cargo.toml                        # Rust workspace root (9 crates; the DuckDB adapter is outside default builds)
├── docs/
│   ├── ARCHITECTURE.md               # Ten-minute overview and glossary
│   ├── DESIGN.md                     # This technical design document
│   ├── DECISIONS.md                  # Settled ADRs (ADR-01..30), owner decisions, Zerodha API checks
│   ├── IMPLEMENTATION-STATUS.md      # Live implemented vs. planned capability inventory
│   ├── DEVELOPMENT.md                # Verified build/lint/test/doc commands & Phase 1D contracts
│   ├── EXECUTION-INVARIANTS.md       # Rules the execution pipeline must always keep, with tests
│   ├── RECOVERY-MATRIX.md            # What a restart does to every order and Flatten state
│   ├── PREMARKET-CHECKS.md           # 7-point pre-market readiness contract & decision matrix
│   ├── TRACEABILITY.md               # Generated: requirements and the files that name them
│   ├── CODE-MAP.md, THIRD-PARTY.md
│   ├── design-visual.html            # Self-contained interactive HTML architectural blueprint
│   ├── history/                      # Archive of reviews (1A through 1E-1). Not kept up to date
│   │   ├── phase-1a-review.md        # Phase 1A 8-round review & resolution log (v0.02)
│   │   ├── phase-1b-review.md        # Phase 1B 8-round review & resolution log (v0.3)
│   │   ├── phase-1c-review.md        # Phase 1C review, remediation & benchmark log
│   │   └── phase-1d-review.md        # Phase 1D Rounds 1–3, and open items
│   └── spec/
│       ├── functional-specification.md
│       └── images/                   # Order lifecycle & architecture diagrams
├── crates/
│   ├── om-domain/                    # [Phase 1A ✅] Money/Decimal, Instrument, 10-state Order FSM, Risk config (incl. RSK-11 restricted_hours & baseline tightening merge), Reconciliation
│   ├── om-storage/                   # [Phase 1A ✅] Atomic SQLite Migrations 001–006, audited writes, ledger, HMAC-SHA256 audit + anchor, Keychain
│   ├── om-broker/                    # [Phase 1B ✅] BrokerAdapter, KiteConnect REST, KiteCli fallback, curl, SNTP and OAuth, WS codecs, FeedHealth (5s/15s), Instruments, Pre-market
│   ├── om-risk/                      # [Phase 1C ✅] Risk, execution, stop controls and paper trading
│   │   └── src/
│   │       ├── gate/                 # Pure rules (RSK-1..11)
│   │       ├── execution/            # commands, admission, admitted, revalidation, dispatch, modification, mutations, outcomes, recovery, clock
│   │       ├── controls/             # halt, flatten, recovery
│   │       ├── paper/                # matching, charges, accounting, lifecycle, persistence, state
│   │       └── rate_limiter.rs       # Exit-first queue and rate budget (crate-private)
│   ├── om-market-history/            # [Phase 1D] Storage contract for ticks and candles, in-memory store
│   ├── om-market-history-duckdb/     # [Phase 1D] Optional DuckDB/Parquet store
│   ├── om-ipc/                       # [Phase 1D] Messages shared by the service and its clients, including typed human replies
│   ├── om-core/                      # [Phase 1D] The running service
│   │   └── src/
│   │       ├── actor/                # One thread per account: mailbox, schedule, commands, Flatten, P&L, trading lock
│   │       ├── reconciler/           # cycle, merge, positions, accepted differences, report
│   │       ├── market_data/          # instruments, contracts, hub, candles, kite_feed
│   │       ├── daemon/               # Settings, secrets, Paper setup, background jobs
│   │       └── server.rs, exit_code.rs, history_sink.rs, lock.rs
│   └── tt/                           # [Phase 1D] Companion CLI binary (`tt`)
├── desktop/                          # [Phase 1E-1 ✅] Tauri v2 + TypeScript + React workspace app. Charts and alerts remain planned
│   ├── src-tauri/                    # Minimal Tauri shell bridging to om-core
│   └── src/                          # Dockable panels, command palette, charts, watchlists, tickets
├── strategies/                       # [R3] Python SDK, strategy runner & backtest harness
└── config/
    ├── demo-instruments.csv          # Sample instruments for OM_DEMO=1, with invented prices
    ├── defaults.toml                 # Configurable Zerodha limits, risk defaults (incl. RSK-11 & 300s margin freshness), operations thresholds
    ├── charges.toml                  # Versioned, effective-dated Indian statutory & Zerodha charge schedule (`IN-ZERODHA-2026-04-01`)
    └── holidays.toml                 # 2026–2027 Indian exchange holidays, special sessions & provisional flags
```

---

## 4. Order Lifecycle & Integrity

![Order Lifecycle](spec/images/chart-966c1cbc70518fc7.png)

### Detailed State Machine (10 Core States + In-Flight Overlays)

The functional specification sketches 8 conceptual states with `Filled (in full or part)`. To harden the OMS for real Zerodha/NSE execution races (`ADR-07`–`ADR-13` in [DECISIONS.md](DECISIONS.md)):
- **`PartiallyFilled`** (non-terminal, live on Zerodha), **`Filled`** (terminal, 100% executed), and **`PartiallyCancelled`** (terminal, `filled_qty > 0`, remainder closed) are first-class states (`ADR-07`).
- Live exchange states (`Acknowledged`, `PartiallyFilled`) carry orthogonal in-flight overlays **`InFlightOps { pending_replace, pending_cancel }`** (`ADR-11`) so a modify reply (`ReplaceAccepted` / `ReplaceRejected`) never erases an in-flight cancel, `CancelRejected` unlocks retry/Flatten, modify rejections keep the old live order intact, risk reserves **`max(old, new)` exposure** during replace, and **`Flatten` barrier-waits** until conflicting exits reach a confirmed terminal state.
- **Anomaly vs. Duplicate Separation:** Consistent duplicate fills/closes on terminal `Filled`/`PartiallyCancelled`/`NotFilled` return `IgnoredStale` (`INT-5`). Live broker ACKs or fills on dead terminal orders (`Blocked`/`NotFilled`) or over-fills on already-terminal orders return **`AnomalyRequireHalt`** (`STP-4`). On **non-terminal** broker-facing states (`Submitting`, `Unknown`, `Acknowledged`, `PartiallyFilled`), an over-fill returns `Err(TransitionError::InvalidFillQuantity)` (`crates/om-domain/src/order.rs`)—Phase 1C/1D callers **must** treat `TransitionError::InvalidFillQuantity` as a reconciliation anomaly and trigger auto-Halt (`STP-4`). `ClosedZeroFill` is accepted directly from `Submitting` and `Unknown` as well as `Acknowledged`.
- **`Unknown` never auto-transitions to terminal `NotFilled` on a 30s timer** (`ADR-10`): at `t=30s` unmatched, it escalates to **`Unknown (Escalated · Symbol Held)`** (non-terminal) so late 09:15 IST exchange fills never hit a terminal state.
- **Monotonic forward progression (`ADR-12`)**. The domain accepts direct fills and IOC partial cancellations. The service applies streamed news only to an order with an established broker ID in the same account and mode. A late acknowledgement cannot undo a fill.

```mermaid
stateDiagram-v2
    [*] --> Draft : Order created (UI / CLI / Basket / Strategy)
    [*] --> Acknowledged : External open order discovered (tag-checked first, ACT-9)
    [*] --> PartiallyFilled : External partial order discovered (ACT-9)
    [*] --> Filled : External market order already filled (ACT-9)

    Draft --> RiskCheck : Confirmed and written to SQLite (INT-1)
    Draft --> NotFilled : Discarded / preview-only ends

    RiskCheck --> Blocked : RSK-1..11 breach, Halted, ACT-12, or dequeue/TTL fail
    RiskCheck --> Submitting : Passed + rate slot + dequeue re-check OK (RSK-8)

    Submitting --> Acknowledged : Broker 200 ACK (broker_order_id)
    Submitting --> PartiallyFilled : WS partial fill arrives before HTTP ACK (ADR-12)
    Submitting --> Filled : WS full fill arrives before HTTP ACK (ADR-12)
    Submitting --> PartiallyCancelled : IOC partial fill + cancel arrives before HTTP ACK
    Submitting --> Submitting : Cancel requested, latch cancel_requested=true (ADR-08)
    Submitting --> NotFilled : Broker sync 4xx rejection (ORD-13)
    Submitting --> Unknown : Timeout / drop / 5xx / crash boot (ACT-1, ACT-5)

    Unknown --> Unknown : 30s unmatched, Escalated and Symbol Held (non-terminal, ADR-10)
    Unknown --> Acknowledged : Tier-1 tag match open (0 filled, auto-cancel if latched)
    Unknown --> PartiallyFilled : Tier-1 tag match open + partial fills (auto-cancel rem. if latched)
    Unknown --> Filled : Tier-1 tag match fully filled (ACT-5)
    Unknown --> PartiallyCancelled : Tier-1 tag match partial + remainder cancelled
    Unknown --> NotFilled : Tier-1 matched rejected/cancelled (0 fill) OR operator/EOD resolution

    Acknowledged --> Acknowledged : PendingReplace (max exposure, mod under 25) OR PendingCancel
    Acknowledged --> PartiallyFilled : Partial trade fill (filled below qty, INT-5)
    Acknowledged --> Filled : Full trade fill (filled == qty, INT-5)
    Acknowledged --> PartiallyCancelled : IOC partial fill + instant remainder cancel (ADR-12)
    Acknowledged --> NotFilled : Exchange reject / confirmed cancel / Halt / IOC expiry (0 filled)

    PartiallyFilled --> PartiallyFilled : Next partial fill OR PendingReplace (mod under 25) OR PendingCancel
    PartiallyFilled --> Filled : Final fill brings remaining_qty == 0
    PartiallyFilled --> PartiallyCancelled : Confirmed user / Halt / Flatten cancel or IOC/Day expiry of remainder

    Blocked --> [*]
    NotFilled --> [*]
    PartiallyCancelled --> [*]
    Filled --> [*]
```

### Complete State Transition Matrix

Open [the interactive blueprint](https://puneetvyas.github.io/OM/design-visual.html#lifecycle) (or [design-visual.html](design-visual.html) locally) and select **Order FSM** to explore this table. The visual matrix splits the three filled outcomes from `Unknown` into separate rows. Direct deep links such as [`#state-Unknown`](https://puneetvyas.github.io/OM/design-visual.html#state-Unknown), [`#scenario-unknown_timeout`](https://puneetvyas.github.io/OM/design-visual.html#scenario-unknown_timeout), or [`#ref-ADR-10`](https://puneetvyas.github.io/OM/design-visual.html#ref-ADR-10) open a specific view.

| From | To | Trigger | Guards & Preconditions | Ledger / System Side Effects | Spec / Exit |
| --- | --- | --- | --- | --- | --- |
| `[*]` | `Draft` | User, CLI, basket, alert, or strategy creates order | Valid instrument; limit and trigger price on a tick (`PRICE_NOT_ON_TICK`, exit `2`, nothing saved); unique `(account_id, request_id)` | Persist `ORDERS` (`Draft`) + unique 20-char alphanumeric `client_tag` (`OM<role><17-id>`); child splits get distinct tags | `INT-1..2`, `CLI-6`, `ORD-7` |
| `Draft` | `RiskCheck` | Order submitted (`--confirm` or UI confirm) | Not dry-run preview; live requires `--live` | Log `ORDER_EVENTS`; capture portfolio & market snapshot | `CLI-1`, `CLI-2` |
| `Draft` | `NotFilled` | User cancels ticket or preview ends | Never sent to broker | Mark draft discarded locally; exit `0` for preview | `CLI-1` |
| `RiskCheck` | `Blocked` | Any `RSK-1..11` fails, `is_halted`, `ACT-12`, or **dequeue re-check / queue TTL fails** | Fail-closed (gate error or `Halt` purge while queued also blocks) | Insert `RISK_DECISIONS` + HMAC-SHA256 `AUDIT_LOG`; zero network calls | `RSK-1..11`, `ACT-12`, Exit `3` |
| `RiskCheck` | `Submitting` | Risk checks pass + `RSK-8` rate slot acquired + **dequeue re-validation OK** | Re-check `is_halted`, `RSK-10` staleness, `RSK-5` margin & queue TTL at dequeue; exits prioritized; non-zero market protection | Persist `Submitting` in SQLite **before** HTTP request fires | `INT-1`, `RSK-8`, `NFR-2` |
| `Submitting` | `Acknowledged` | Synchronous broker `200` ACK (or Paper ACK) | Valid `broker_order_id`; **monotonic check** (ignored if WS already advanced state) | Bind `broker_order_id`; fire `DELETE /orders` immediately if `cancel_requested == true` | `INT-2`, `ADR-08`, `ADR-12` |
| `Submitting` | `PartiallyFilled` / `Filled` / `PartiallyCancelled` | Domain transition for an identified fill before acknowledgement | Proven order identity and monotonic fill quantity | Apply the fill and ignore stale acknowledgements. The service defers tag-only evidence to reconciliation | `ADR-12`, `INT-5` |
| `Submitting` | `NotFilled` | Synchronous broker `4xx` rejection | Zero fills | Store raw + plain-language reason (`ORD-13`), save `broker_sub_status = Rejected`, bump consecutive-reject counter (`STP-4`). An adapter refusal before anything is sent also ends here and bumps that counter, without the status. HTTP 429 also ends here, without the status and without bumping the reject counter. Like every broker call, it still uses a rate slot | `ORD-13`, `STP-4`, Exit `4`; HTTP 429: Exit `6` |
| `Submitting` | `Unknown` | HTTP timeout, socket reset, `5xx`, or **crash boot promotion** | Reply absent/ambiguous (all persisted `Submitting` rows promote here on boot) | Start 3-tier `client_tag` reconciliation (WS + `GET /orders`); **never auto-resend**; preserve `cancel_requested` latch | `ACT-1`, `ACT-5`, Exit `7` |
| `Submitting` / `Unknown` | `Submitting` / `Unknown` *(Cancel Latched)* | User or `Halt` triggers cancel **before** `broker_order_id` exists | Order still in-flight (no `broker_order_id` yet) | Persist `cancel_requested = true` in SQLite + audit log (`ADR-08`); auto-fire `DELETE /orders` the instant `broker_order_id` lands | `ADR-08`, `STP-1` |
| `Unknown` | `Unknown` *(Escalated · Symbol Held)* | `30s` elapsed with no Tier-1 exact `client_tag` match | Non-terminal! Absence at 30s ≠ dead order (09:15 IST queue lag) | Raise critical alert, **hold symbol**, surface any Tier-3 heuristic candidates for manual confirmation only—never auto-bind or auto-close | `ADR-10`, `ACT-1`, Exit `7` |
| `Unknown` | `Acknowledged` | Tier-1 exact `client_tag` match found open (`filled_qty == 0`) | Single exact tag match (`count == 1`) | Bind `broker_order_id`, clear symbol hold, fire `DELETE` immediately if `cancel_requested == true` | `ADR-10`, `ADR-08`, `INT-4` |
| `Unknown` | `PartiallyFilled` / `Filled` / `PartiallyCancelled` | Tier-1 exact `client_tag` match with `filled_qty > 0` | Single exact tag match (`count == 1`) | Bind `broker_order_id`, import deduplicated fills (`INT-5`), auto-cancel remainder if `PartiallyFilled` & latched | `ADR-10`, `ACT-5`, `INT-5` |
| `Unknown` | `NotFilled` | Tier-1 matched rejected/cancelled (`filled_qty == 0`) **or** explicit operator/EOD resolution | Never triggered by 30s timer alone | Clear symbol hold & deferred cancel latch; record resolution source in audit log | `ADR-10`, `ACT-1` |
| `Acknowledged` | `Acknowledged` *(PendingReplace / PendingCancel)* | Modify (`PUT`) or Cancel (`DELETE`) dispatched | Modify: `expected_version`, if given, equals the saved version (`ORDER_CHANGED`, exit `3`); prices on a tick; re-passes Risk Gate reserving **`max(old, new)` exposure** + `mod_count < 25` (warn `>= 20`). Cancel: blocks duplicate cancel/modify | Set `in_flight.pending_replace` or `in_flight.pending_cancel` flag independently. If modify is rejected by exchange, order stays live at **old** price/qty and `in_flight.pending_replace` clears without disturbing any concurrent `pending_cancel` | `ADR-11`, `ORD-8` |
| `Acknowledged` | `PartiallyFilled` | First partial trade fill arrives | `0 < filled_qty < qty`; deduplicated by `(broker_order_id, broker_trade_id)` | Insert `FILLS`; update `filled_qty`, `remaining_qty`, positions & P&L; order stays **live** | `INT-5`, `POS-1` |
| `Acknowledged` | `Filled` | Single fill completes entire order quantity | `filled_qty == qty`, `remaining_qty == 0`; monotonic check | Insert `FILLS`; clear `in_flight` flags; finalize avg price, charges & position | `INT-5`, `POS-1` |
| `Acknowledged` | `PartiallyCancelled` | IOC partial fill + instant remainder cancel arrives in single event | `0 < filled_qty < qty`, `pending_quantity == 0` | Insert `FILLS`, preserve executed fills & release margin on cancelled remainder | `ADR-12`, `INT-5` |
| `Acknowledged` | `NotFilled` | Exchange rejection, confirmed cancel (`PendingCancel` ACK), Halt/Flatten cancel, or IOC/Day expiry | `filled_qty == 0` | Clear `in_flight` flags, release reserved margin, unblock any waiting `Flatten` barrier, log reason (`ORD-13`) | `ADR-11`, `STP-1..2`, `ORD-13` |
| `PartiallyFilled` | `PartiallyFilled` *(Next Fill / PendingReplace / PendingCancel)* | Additional partial fill, modify remaining, or cancel remaining | `0 < filled_qty < qty`; modify reserves `max(old, new)` & `mod_count < 25` | Append deduplicated `FILLS` or set `in_flight` flag (`pending_replace` / `pending_cancel`); stays **live** on exchange and included in `Halt`/`Flatten` sweeps | `ADR-11`, `INT-5`, `ORD-8` |
| `PartiallyFilled` | `Filled` | Final trade fill completes remaining quantity (even if `PendingCancel` raced) | `remaining_qty == 0`, `filled_qty == qty` (fill always wins over cancel) | Append final `FILLS`, clear `in_flight` flags, finalize avg price & charges; mark terminal | `INT-5`, `POS-1` |
| `PartiallyFilled` | `PartiallyCancelled` | Confirmed user / `Halt` / `Flatten` cancel or IOC/Day expiry of unfilled remainder | `filled_qty > 0`, broker confirms remainder closed | **Preserve executed fills & position**, set `remaining_qty = 0`, release unexecuted margin, unblock `Flatten` barrier | `ADR-07`, `ADR-11`, `INT-7` |
| `[*]` | `Acknowledged` / `PartiallyFilled` / `Filled` / `PartiallyCancelled` / `NotFilled` | Reconciliation finds order placed outside OM (Kite app/web) | **Tag-checked FIRST** against local `client_tag` (prevents double-counting `Unknown` as `EXTERNAL`) | Import directly into matching post-broker state with `source = EXTERNAL`; include immediately in `RSK-4..6` totals | `INT-6`, `ACT-9`, `ADR-13` |

### State Classifications, Monotonic Rank & Hard Invariants

- **Non-terminal states (6):** `Draft` (rank 1), `RiskCheck` (rank 2), `Submitting` (rank 3), `Unknown` (rank 3*, incl. `Escalated · Symbol Held`), `Acknowledged` (rank 4, live on exchange, supports `PendingReplace`/`PendingCancel`), and `PartiallyFilled` (rank 5, live on exchange, supports `PendingReplace`/`PendingCancel`, swept by `Halt`/`Flatten`).
- **Terminal states (4):** `Blocked` (rank 9, never sent), `NotFilled` (rank 9, `0` filled), `PartiallyCancelled` (rank 9, `0 < filled < qty`, remainder closed), and `Filled` (rank 9, 100% filled).
- **Monotonicity rule (`ADR-12`):** State transitions only advance monotonically by rank (plus valid same-rank `in_flight` / partial-fill updates). Out-of-order REST/HTTP responses with lower rank are logged and ignored—never regressing `Filled` back to `Acknowledged`.
- **Strictly forbidden transitions:**
  - `Unknown -> Submitting` (never auto-resend an unconfirmed order).
  - `Unknown -> NotFilled` on timer expiry alone (absence at 30s escalates to `Unknown (Escalated · Symbol Held)`, never false terminal).
  - `Draft -> Submitting` (no path may bypass `RiskCheck`).
  - `Blocked -> Submitting` (terminal; must create a new `Draft` after conditions/limits change).
  - `NotFilled / PartiallyCancelled / Filled -> Acknowledged / PartiallyFilled` (terminal; any late broker anomaly raises a reconciliation mismatch & auto-Halt per `STP-4`).
  - `PartiallyFilled -> NotFilled` (executed fills can never be discarded; cancelling a partially filled order **always** goes to `PartiallyCancelled`).

### Broker-Side Correlation & 3-Tier Reconciliation (`ADR-10`)

Kite Connect does not provide server-enforced idempotency like FIX `ClOrdID`; its `tag` parameter is a correlation key capped at **20 alphanumeric characters** (`^[A-Za-z0-9]{1,20}$`):

- **Tag encoding (`crates/om-domain/src/tag.rs` — Implemented):** `OM` (2 chars namespace) + role (`E` Entry, `X` Exit/Protective Stop, `F` Flatten, `B` Basket) + **17-char custom 85-bit Crockford Base32** (`42 bits` milliseconds since `2025-01-01T00:00:00Z` + `16 bits` per-process atomic sequence counter + `27 bits` UUIDv4 randomness). Every child order from a client-side freeze-quantity split (`ORD-7`) receives its own distinct 20-char `client_tag`, linked via `parent_internal_id` in SQLite.
- **3-Tier Reconciliation Ladder (matcher: `om_domain::reconcile::reconcile_unknown_order`; orchestration: `om-core/src/reconciler/`):**
  1. **Tier 1 — Exact Tag Match (`count == 1`):** Implemented matcher returns `ReconcileMatch::Tier1Exact { broker_order_id }`. The reconciler binds `broker_order_id`, promotes state monotonically, clears the symbol hold, and fires any persisted `cancel_requested` latch.
  2. **Tier 2 — Multi-Match Anomaly (`count > 1`):** Implemented matcher returns `ReconcileMatch::Tier2MultiMatch { broker_order_ids }` (does **not** auto-resolve legs). The reconciler reports it, holds the symbol at once and leaves the choice to the operator. Using `parent_order_id` to recognise split orders is still to be built.
  3. **Tier 3 — Missing/Stripped Tag Candidate (`count == 0`):** Implemented matcher scans unclaimed broker orders matching `(exchange, tradingsymbol, side, product, order_type, quantity, price)` with lower-bound timestamp check `order_timestamp_utc >= anchor_utc - 5s`, where `anchor_utc = submitted_utc.unwrap_or(created_utc)` (no upper timestamp bound is currently enforced in the pure matcher; the reconciler adds none). Returns `ReconcileMatch::Tier3HeuristicCandidates` — **never auto-binds**; keeps the symbol in **`Unknown (Escalated · Symbol Held)`** for explicit operator confirmation.

### How the service runs an account (`ADR-24`–`ADR-26`)

One thread owns each account. It takes one command at a time, Halts first, and after each command does whatever background work is due, so a busy client cannot hold that work up:

1. Write fills and closures reported by the broker to the ledger.
2. Move Flatten sessions on, or re-read positions after a fill.
3. Send queued orders that have rate capacity.
4. Halt if the daily loss limit is broken.
5. Reconcile if 60 s have passed or the feed has reconnected.

Work that reads the broker checks for a waiting Halt between reads and gives way. Failed work is retried after 1 s, then after longer waits. The rules are in [EXECUTION-INVARIANTS.md](EXECUTION-INVARIANTS.md#service-rules-om-core).

**Position check (`STP-4`, `ADR-25`).** The ledger's fills since midnight IST are compared with `quantity - overnight_quantity`. A difference halts the account only if a second reading shows the same one.

### In-Flight Cancel & Modify Race Guards (`ADR-08`, `ADR-11`)

- **Cancel before ACK (`Submitting` / `Unknown`):** Because `DELETE /orders/{variety}/{order_id}` requires `broker_order_id`, cancelling in-flight persists **`cancel_requested = true`** in SQLite + audit log. Once an acknowledgement or unique order-book match establishes the broker ID, `om-core` automatically dispatches `DELETE /orders`—resolving cleanly to `NotFilled`, `PartiallyCancelled`, or `Filled` (if execution beat cancel).
- **Modify in-flight (`PendingReplace`):** Risk checks reserve **`max(old_exposure, new_exposure)`** until replace ACK/reject. Exchange rejection of a modify clears `in_flight.pending_replace = None` (leaving any concurrent `in_flight.pending_cancel` untouched) and keeps the order live at its **old** price/qty (never `NotFilled`).
- **Reviewed modify (`ADR-30`):** The preview returns the order as `current`, including its `version`, and the terms as `proposed`. A confirm that carries that version as `expected_version` is refused with `ORDER_CHANGED` if the order has moved on. If the client gets no answer (exit `7`), the desktop's native app keeps its reservation of the order and refuses another modify of it from any window, until the service answers `order_settle_modify` with `settled`.

  ```mermaid
  flowchart LR
      P["Preview: current, proposed"] --> H{"Reserve the order<br/>with a new owner token"}
      H -->|Already reserved, or cannot write| N["Send nothing"]
      H -->|Reserved| C["Confirm with expected_version"]
      C -->|Order has moved on| X["ORDER_CHANGED<br/>release, preview again"]
      C -->|Accepted or refused| D["Release, if the token matches"]
      C -->|No answer| U["Blocked: outcome unknown"]
      U --> R{"order_settle_modify:<br/>reconcile, then decide"}
      R -->|Any fault, order not listed,<br/>or modify pending| U
      R -->|Never arrived| W["Save a new version,<br/>so a late copy is refused"]
      R -->|No modify pending,<br/>or order ended| D
      W --> D
  ```

  A modify is checked again just before it is sent, because updates can arrive while positions and margins are read. If the order changed, it is refused. If anything else was reported, OM reads them again and builds and judges the modify again.
- **Known limit (`ADR-30`, `L-6`):** OM does not take in a price, trigger, quantity or order type changed at the broker, outside OM. It keeps its own saved terms. This blocks live trading ([what can go wrong](RECOVERY-MATRIX.md#known-limit-terms-changed-at-the-broker)).
- **Known limit (`L-7`):** a price near 10^28 rupees overflows a calculation and stops the account thread, and Halt with it. This blocks live trading ([what can go wrong](RECOVERY-MATRIX.md#known-limit-a-value-too-large-to-calculate)).
- **Cancel in-flight (`PendingCancel`) & `Flatten` Barrier:** Duplicate cancels and concurrent modifies are blocked while `PendingCancel` is active. **`Flatten` (`STP-2`, `ACT-7`) barrier-waits** until every conflicting exit order reaches a confirmed terminal state (`NotFilled`, `PartiallyCancelled`, or `Filled`), then recalculates open net quantity (`INT-7`) before submitting the close order—preventing position reversal.

### Full State Machine Rebuild from Kite (`ADR-09`, `ADR-13`)

**Current implementation.** The Paper actor recovers its ledger and reads the broker before the daemon starts the optional feed. During each reconciliation it buffers incoming updates, checks the latest 2,000 ledger rows plus all active submissions, and drains updates by known broker ID. The storage query deduplicates overlapping rows. An unknown order outside the recent window still receives a match or escalation check. A tag-only update may have to wait until the next reconciliation.

**Target live workflow.** The following sequence describes the planned live rebuild, including connection before startup reads, GTTs and order history.

1. **Boot Lock (`RECONCILING`) & Crash Promotion:** Start with trading locked and strategies paused (`STR-9`, `ACT-5`). Immediately promote any local persisted `Submitting` rows to `Unknown` (never re-submitting them).
2. **Connect & Buffer WebSocket FIRST:** Establish Kite WebSocket connection and buffer all incoming order postbacks in memory before calling REST—closing the missed-fill window during snapshot fetch.
3. **Fetch Authoritative REST Snapshot:** Pull `GET /orders`, `GET /trades`, `GET /portfolio/positions`, `GET /portfolio/holdings`, `GET /user/margins`, and `GET /gtt/triggers`, plus throttled `GET /orders/{id}` history (under 10/s) for open orders to recover `mod_count`.
4. **Deterministic Kite → OM State Mapping & Tag-First Merge:**
   - `OPEN` / `OPEN PENDING` / `PUT ORDER REQ RECEIVED` / `VALIDATION PENDING` / `TRIGGER PENDING` / `AMO REQ RECEIVED` (`filled_quantity == 0`) → **`Acknowledged`** *(retaining broker sub-status & identifying protective stops via `OMX` tag prefix + position-reducing side check so `Halt` preserves stop-losses)*
   - `MODIFY PENDING` / `CANCEL PENDING` → **`Acknowledged`** or **`PartiallyFilled`** with independent `in_flight.pending_replace` / `in_flight.pending_cancel` flags
   - `OPEN` (`0 < filled_quantity < quantity`) → **`PartiallyFilled`**
   - `COMPLETE` (`filled_quantity == quantity`) → **`Filled`**
   - `CANCELLED` (`filled_quantity > 0`) → **`PartiallyCancelled`**
   - `CANCELLED` / `REJECTED` (`filled_quantity == 0`) → **`NotFilled`**
   - Save the broker's latest status in `broker_sub_status`, including the final one (`Complete`, `Cancelled`, `Rejected`), so the different endings of `NotFilled` can be told apart. Orders that ended before 2 January 2027 keep the last open status
   - Always run **Tier-1 `client_tag` matching BEFORE classifying unrecognized broker orders as `EXTERNAL`** (prevents double-counting `Unknown` orders). Drain buffered WS postbacks monotonically, import deduplicated `trades` into `FILLS`, and immediately fire any persisted `cancel_requested = true` latches.
5. **Verify & Unlock Policy (Empty-DB Boundary):**
   - Cross-check computed positions & P&L against Kite's `positions` and `margins`; any unexplained discrepancy forces **`HALTED`** (`STP-4`).
   - **Cold Empty-DB Boundary (`ADR-13`):** Kite *can* rebuild live/completed orders, fills, positions, holdings, margins, GTTs, and `mod_count`, but *cannot* hold unsent `Draft`/`Submitting` intents, unsent `cancel_requested` latches, BOD capital baseline, strategy attribution, or prior `is_halted`. Therefore, if `om-core` boots against an **empty SQLite DB**, it hydrates from Kite and **intentionally enters `HALTED`** until the operator reviews positions/BOD capital and explicitly clears the halt.

### Integrity Guarantees (`INT-1`–`INT-7`)

- **Write-ahead persistence (`INT-1`):** Every order transitions `Draft -> RiskCheck -> Submitting` in SQLite *before* the broker HTTP call fires.
- **Unique correlation tag (`INT-2`):** Every individual submission (including split child legs) receives a unique 20-char alphanumeric `client_tag` (`OM<role><17-id>`) plus optional caller `(account_id, request_id)` (`CLI-6`) for strict idempotency.
- **Unknown-order escalation (`ACT-1`, `ADR-10`):** Unmatched `Unknown` orders never auto-resend and never auto-close on a 30s timer—they escalate to `Unknown (Escalated · Symbol Held)` until matched or explicitly resolved.
- **Zerodha as source of truth (`INT-3`, `INT-4`, `INT-6`):** Reconciles orders, trades, and positions on startup (WS-buffer-first), on every reconnect, and every 60 seconds, even when flat. External orders enter directly into their true post-broker state (`Acknowledged` / `PartiallyFilled` / `Filled` / `PartiallyCancelled` / `NotFilled`) and count toward risk totals.
- **Deduplicated fills & safe exits (`INT-5`, `INT-7`):** Fill events are deduplicated by `(broker_order_id, broker_trade_id)`. Exit orders recalculate net open quantity immediately before submission (and after `Flatten` cancel barriers clear) so exits never reverse a position.
- **Market protection:** Market orders always include a non-zero market protection value (`auto` unless the order names a percentage) and never send `0`.

---

## 5. Risk Gate & Stop Controls

### Pre-Trade Risk Pipeline (`RSK-1`–`RSK-11`)

Every order enters `RiskGate::evaluate(req, portfolio, market, config)` and logs a `risk_decisions` record regardless of outcome.

| ID | Rule | Proposed Default | Breach Action |
| --- | --- | --- | --- |
| `RSK-1` | Order size (notional for equity / margin for F&O) | 10% of BOD capital | Block |
| `RSK-2` | Limit price distance from LTP | 3% equity / 20% options | Warn + require confirmation |
| `RSK-3` | Risk-to-stop per trade | 1% of BOD capital | Block |
| `RSK-4` | Daily loss (realised + unrealised) | 3% of BOD capital | Block new risk; allow exits; auto-Halt |
| `RSK-5` | Post-order margin utilisation | 80% | Block new risk; allow exits |
| `RSK-6` | Single-underlying exposure | 25% of BOD capital | Block |
| `RSK-7` | Duplicate order (symbol, side, qty) | Within 3 seconds of being sent | Confirm manual / block automated |
| `RSK-8` | Aggregate order rate | 8 orders/sec | Priority queue (exits first) + dequeue re-check (`is_halted`, `RSK-5`, `RSK-10`, TTL) |
| `RSK-9` | Daily order count | 1,000/day | Block new risk; allow exits |
| `RSK-10` | Price staleness | > 5s (liquid instruments) | Block automated & market orders |
| `RSK-11` | Restricted symbols / products / hours | User-configured (`restricted_symbols`, `restricted_products`, and IST `restricted_hours` windows in `defaults.toml`) | Block (emergency `OrderRole::Flatten` risk-reducing exits exempt) |

- **One execution owner per account (`AccountExecutor`, `ADR-20`):** Each `(account_id, TradingMode)` has one `AccountExecutor`, which privately holds the broker handle and the rate queue. Callers submit `ExecutionCommand::{Place, ConfirmWarningDraft, Replace, Cancel}` and name existing orders by ID. The rules it keeps are in [EXECUTION-INVARIANTS.md](EXECUTION-INVARIANTS.md).

  ```text
  submit()          request -> Risk Gate -> save RiskCheck + decision -> AdmittedOrder -> queue
  dispatch_ready()  queue -> ledger row unchanged? -> Risk Gate again -> save Submitting -> broker -> save answer
  recover()         ledger -> queue again | close | reconcile | monitor
  ```

  `submit()` returns a receipt for that command only. `dispatch_ready()` returns a `DispatchBatch`: every event, keyed by `internal_id`, plus the reason if it stopped early. Once the broker has been called, a failed save is reported on the event (`ledger_error`) and never hides the result. HTTP 429, or an adapter refusal before anything is sent, means not accepted (`NotFilled`); a definite broker refusal is `NotFilled` with the broker status `Rejected`; a lost reply means `Unknown`.
- **Measured latency (`NFR-2`, release, 3 runs of 200 orders on an idle machine, WAL + `FULL` + signed anchor, [January 2027](history/2027-01-readiness.md#results)):** confirmation to broker entry 15–16 ms median, 17–22 ms p99; end to end with the paper broker 22–24 ms median, 27–40 ms p99. Two durable commits account for nearly all of the time before the broker; the second gate pass takes about 0.12 ms. IPC and live HTTPS are not included.
- **Modify and cancel:** A modify needs a free rate slot beyond those queued exits need, otherwise nothing is saved or sent. If its reply is lost, the order keeps the pending change and the larger exposure until `reconcile_replace` settles it. A cancel never waits for capacity. Cancelling an unsent order withdraws it without a broker call.
- **Admission constraints:** The first approval fixes the exact terms, approval time, expiry and whether the order must reduce risk, and saves them with the decision. Dispatch and restart both call `check_eligible`, which requires those constraints **and** a fresh pass of the whole Risk Gate. Later checks can only be stricter.
- **Restart (`recover_account`):** Required: an executor refuses placements, modifies and dispatch until it succeeds, while cancels and Halt always work. See [RECOVERY-MATRIX.md](RECOVERY-MATRIX.md).
- **Limit change asymmetry & durability (`RiskConfigManager`, `ADR-19`):** Mixed updates are split field-by-field (`OmConfig::split_risk_change`): tightened fields take effect immediately while ONLY loosened fields queue for the next IST trading day, persisted with `baseline_default` in SQLite `risk_config_state` (Migration 003) so newly tightened `defaults.toml` bounds merge immediately on reload (`OmConfig::apply_tightened_defaults`) without clobbering approved next-day loosenings.
- **Dequeue safety & dual rate budgets (`RateLimitQueue`, `RSK-8`, `ADR-20`):** Owned per-account by `AccountExecutor`. Enforces BOTH `8/s` AND `400/min` (`max_orders_per_min`) with monotonic sliding windows (immune to backward wall-clock steps and macOS sleep bursts), isolates a dedicated reserved exit lane (`128` slots) from the entry lane (`256` slots). It decides capacity and priority only; `AccountExecutor` checks each order it takes, including the deadline on both clocks, before and after the gate. A placement waits in the queue for a free slot, and a modify is refused without one. Cancels bypass the check, so a run of them can exceed the caps. Every call to the broker is counted when it returns, whether the broker accepted it, refused it, answered HTTP `429` or gave no clear answer. After a timeout the request may still arrive, so the broker's own count is certain only for calls with a definite answer (`E14`). An order OM refuses before calling the broker uses no slot. Changed caps apply to orders already queued, and a changed TTL can only shorten their deadline.
- **Replace exposure rule (`ADR-11`):** While `PendingReplace` is in-flight, risk reserves `max(old_exposure, new_exposure)` until replace ACK or rejection.
- **Connection policy (`ACT-12`):** `KiteCliAdapter` explicitly rejects any order whose `source` is `Strategy`, `Schedule`, or `AlertRule`. When a `PolicyBlockRecorder` is configured (`LedgerPolicyBlockRecorder`), it writes a standalone HMAC-chained `POLICY_BLOCK` row to `audit_log` and also inserts a `BLOCK` `risk_decisions` row if the referenced `orders` row already exists; if no recorder is configured or auditing fails, `audit_error` is surfaced on `BrokerError::AutomatedOrderBlockedOnKiteCli`.

### Stop Controls (`STP-1`–`STP-6`, `crates/om-risk/src/controls/`, `ADR-21`)

- **Halt (`HaltController::trigger_halt`):** Immediate, no confirmation. Persists `is_halted = true` first (`STP-5`), loads the open orders from the ledger (the caller's in-memory copies are used only where the ledger cannot answer), dispatches all broker cancels (rate-budgeted, retrying failed/pending cancels, never aborting on stale versions or audit integrity failure), and commits all mutated + purged orders in **ONE atomic SQLite batch** (`Ledger::save_order_transitions_batch`: 11–21 ms for 50 orders in release) with per-order fallback. Preserves protective stops across both open positions and `CNC` delivery holdings ONLY up to aggregate remaining inventory (`P0-4`), preserves active `OrderRole::Flatten` closes, sets `strategy_pause_requested = true` (strategy runtime follows in R3), and reports per-order results (`HaltReport`). Clearing requires confirmed operator resume (`HaltController::resume_from_halt`) with a non-empty note.
- **Flatten (`FlattenSession`):** Requires `confirmed = true`, runs `Halt` ONCE and cancels ONLY `preserved_protective_stop_ids` (zero double-cancels), persists durably in SQLite `flatten_sessions` (Migration 003), tracks independent legs per `(Exchange, Symbol, Product)` (`WaitingForCancels -> Ready -> IntentPersisted -> Queued -> Submitted -> PositionVerifiedFlat`), requires each cancelled order's own ledger row to be terminal (`refresh_barriers`) and affirmative zero-position evidence (`reconcile_positions`) before sealing `FlattenStatus::Completed`, supports `FlattenPricing::BoundedLimit` on stale feeds, routes every close through `AccountExecutor`, and returns TTL-dropped / 429 / rejected legs cleanly to `Ready`. Before every decision, each leg is brought into line with the ledger row of its close order. A leg is finished only when the position is zero, its close is withdrawn or terminal, and no other open order exists on it.
- **Auto-Halt triggers (`STP-4`):** Daily loss breach (`RSK-4`), unresolved position mismatch during reconciliation, terminal-state broker anomaly (`AnomalyRequireHalt`) or non-terminal over-fill (`TransitionError::InvalidFillQuantity` via `classify_fsm_auto_halt`), empty-DB cold boot (`ADR-13`), or consecutive broker rejections above threshold (`ConsecutiveRejectTracker`).

### Offline Paper Engine (`STR-1`, `ORD-1..3`, `crates/om-risk/src/paper/`, `ADR-22`)

- **`PaperBrokerAdapter`** (`paper/`) implements `om_broker::BrokerAdapter` (`BrokerAdapterKind::Paper`) with zero network I/O across `Market`, `Limit`, `StopLossLimit` (`SL`), and `StopLossMarket` (`SL-M`) orders, `CNC`/`MIS`/`NRML` products, and `Day` (calendar-aware weekend/holiday-skipping session-close expiry) / `Ioc` / `TtlMinutes` validities.
- Uses one authoritative mutable `QuoteBook` per symbol (preventing depth double-fills across ticks and immediate orders), refuses fills during closed market hours (weekends/holidays), floors `MarketProtection::Auto` at `max(ltp * pct, 2 * tick_size)` (so ₹1 options fill), enforces cash/margin sufficiency (100% option buyer premium) and owned `CNC` holding checks, deducts statutory charges (`config/charges.toml`, `IN-ZERODHA-2026-04-01`) exactly once on split CNC position+holding sales, resets `SL`/`SL-M` `triggered = false` on modify, applies minimum 1-tick adverse slippage with 4-decimal CDS precision (`0.0025`) and `contract_multiplier` P&L scaling, saves to a file (`with_auto_save_path`) or SQLite `paper_snapshots` (Migration 003) in a checked envelope, pausing new orders while saves fail, indexes active orders & `positions_by_symbol` in O(1) (`NFR-3`: 0.33–0.35 ms for 3,000 ticks + 1,000 open positions + 5,000 historical orders), and exposes `PaperExecutionEvent` (`drain_events()`) plus injectable `PaperFault` drills.

---

## 6. Data Model & Storage Design

### SQLite Ledger (`~/.om/ledger.db` — WAL mode, encrypted on server in R3)

> Authoritative DDL source of truth: [`crates/om-storage/src/migrations.rs`](../crates/om-storage/src/migrations.rs) (atomic Migrations 001–006; also creates `schema_migrations`, `order_events`, `position_snapshots`, `strategy_versions`, `risk_config_state`, `flatten_sessions`, `paper_snapshots`, `accepted_position_diffs`, and `trading_lock_state`). Migration 005 adds the IST-date accepted differences and the trading lock. Migration 006 adds `clean_exit` on those difference rows and deletes the old `__SESSION_CLEAN__` instrument. Note: `orders.instrument_token` and `orders.source_json` reference instruments and strategies logically (no SQLite `FOREIGN KEY` constraints to `instruments` or `strategy_versions`).

```mermaid
erDiagram
    ACCOUNTS ||--o{ ORDERS : owns
    ACCOUNTS ||--o{ POSITION_SNAPSHOTS : tracks
    ORDERS ||--o{ ORDER_EVENTS : transitions
    ORDERS ||--o{ FILLS : executes
    ORDERS ||--o{ RISK_DECISIONS : evaluated_by

    ACCOUNTS {
        text account_id PK
        text label
        text color_hex
        text mode_default
        text bod_capital_dec
        int is_halted
        text halt_reason
        text updated_utc
    }
    INSTRUMENTS {
        int instrument_token PK
        text valid_date PK
        text exchange
        text tradingsymbol
        text name
        text instrument_type
        text segment
        text expiry
        text strike_dec
        int lot_size
        text tick_size_dec
    }
    ORDERS {
        text internal_id PK
        text parent_internal_id
        text account_id FK "UK(account_id, request_id)"
        text request_id "UK(account_id, request_id)"
        text client_tag UK
        text broker_order_id
        text mode
        text source_json
        text role
        text exchange
        text tradingsymbol
        int instrument_token
        text side
        text product
        text order_type
        text validity_json
        int quantity
        int filled_quantity
        text price_dec
        text trigger_price_dec
        text mkt_prot_json
        text state
        text pending_op_json
        int cancel_requested
        int mod_count
        text broker_sub_status
        text reject_plain
        text reject_raw
        int version
        text submitted_utc
        text created_utc
        text updated_utc
    }
    FILLS {
        text fill_id PK
        text internal_id FK
        text broker_order_id "UK(broker_order_id, broker_trade_id)"
        text broker_trade_id "UK(broker_order_id, broker_trade_id)"
        int qty
        text price_dec
        text est_charges_dec
        text actual_charges_dec
        text filled_utc
    }
    RISK_DECISIONS {
        text decision_id PK
        text internal_id FK
        text result
        text rules_json
        text snapshot_json
        text override_note
        text decided_utc
    }
    AUDIT_LOG {
        int seq PK
        text event_type
        text payload_json
        text prev_hash
        text entry_hash
        text created_utc
    }
```

- **Tamper-evident audit log (`SEC-7` — Implemented in `om-storage`):** `audit_log` is append-only, keyed with **HMAC-SHA256** (Keychain-backed key) across `(seq || prev_hash || event_type || payload_json || created_utc)` and anchored externally outside SQLite (`~/.om/audit.anchor`, HMAC-signed and `sync_all()`-flushed) so row tampering, binary corruption, dropped tables, and tail truncation all latch fail-closed halt. Currently verified via `Ledger::verify_audit_chain()` (shown by `tt doctor`). Standalone `POLICY_BLOCK` rows record `ACT-12` rejections without requiring an `orders` row. Order transition audit payloads record `price`, `trigger_price`, `quantity`, `filled_quantity`, `in_flight`, `version`, and `submitted_utc` *(field-name mapping across layers: Rust domain `Order.in_flight`, SQLite column `orders.pending_op_json`, audit JSON key `in_flight` in `crates/om-storage/src/ledger/`)*. Schema upgrades run atomically via SQLite transactions (Migration 001, additive Migration 002 for `instrument_type` and `segment`, then Migrations 003–006). Ledger mutations that seal the chain share one sequence in [`ledger/audited_write.rs`](../crates/om-storage/src/ledger/audited_write.rs): check integrity, copy the key and head, open a transaction, append, commit, advance the head, and save the anchor. A batch and a boot promotion append each audit entry before the next row, so a broken chain is latched before a later row error can hide it.
- **Writer lifecycle.** The [history writer](../crates/om-core/src/history_sink/writer.rs) groups at most 128 ticks and candles combined. A flush ends the batch and reports the first backend failure since the previous flush. Health retains cumulative failures. Queue drops are counted separately. The writer never replays a failed batch. IPC and the feed stop on an explicit signal or a closed control channel. The feed bounds the close handshake at one second.
- **Market Data Store (Implemented — Phase 1D, `ADR-23`):** Raw ticks (30-day rolling retention by default) and OHLCV candles are written off the live execution path via `om_core::OffPathHistorySink` behind the technology-agnostic `om_market_history::MarketHistoryStore` trait (`InMemoryMarketHistoryStore` for tests/dev; optional `om_market_history_duckdb::DuckDbMarketHistoryStore` persisting to DuckDB + atomically renamed ZSTD Parquet partitions under `exchange=<EX>/date=<IST_DATE>/ticks.parquet`). Production refuses silent fallback to in-memory storage.

---

## 7. Local IPC, CLI & Security Boundaries

### IPC & Secret Isolation
- `om-core` binds to a local Unix domain socket (`~/.om/core.sock`, mode `0600`) on macOS/Linux or named pipe on Windows.
- Daily access tokens, Kite app credentials (`om-core --store-kite-credentials`), and the audit key are kept in the OS secure store (`SEC-1`) and loaded only inside `om-core`. Live OAuth login (`tt session login`) starts a non-blocking loopback callback on the configured registered port (`OM_KITE_CALLBACK_PORT`, default `8787`), publishes live-feed credentials on success, and `tt session logout` clears Keychain and disconnects the feed. Neither `om-desktop` nor `tt` ever reads or prints secrets (`CLI-7`).
- **Session trading lock (`SEC-2` — Implemented in Phase 1F):** `om-core` tracks monotonic idle time (`operations.idle_lock_timeout_secs`, default 1800 s) and supports manual `tt risk lock`. Locking persists across daemon restarts (`trading_lock_state`, Migration 005), immediately withdraws queued Entry orders, and blocks new orders/modifies while keeping Halt, Cancel, Flatten, and read queries active. Unlocking (`tt risk unlock --confirm --note "..."`) requires OS device authentication (`MacOsDeviceAuthenticator` via `Security.framework`). `TradingLockState::restore` loads the row at startup. An unlocked row older than the idle window, or a missing row that cannot be saved, starts locked. Idle timeout and manual lock then share `lock_trading_now`.
- **Encrypted backups & disaster-recovery restore (`SEC-3` — Implemented in Phase 1F):** `tt backup create` / `verify` run off the account actor thread, writing binary-framed AES-256-GCM (HKDF-SHA256) archives bundling SQLite (`VACUUM INTO`), the signed audit anchor, and Paper Engine state with strict no-clobber & protected-home checks. Offline `om-core --restore` acquires the OM home lock, verifies `PRAGMA integrity_check` + the full HMAC audit chain, performs recoverable cutover, halts all accounts, and promotes `RiskCheck`/`Submitting` orders to `Unknown`.
- Pre-market check (`ACC-3`, 7-point evaluator **implemented** in `om-broker::premarket`; full matrix in [PREMARKET-CHECKS.md](PREMARKET-CHECKS.md)) verifies: Zerodha session validity & Paper/Live mode consistency, registered static IP match (Live mode), RFC 4330 SNTP clock offset + RTT reliability (`<= 1000ms`) + measurement freshness (`<= 5 min`; `500 ms..=2000 ms` warn / `> 2000 ms` halts automation in both Paper & Live, and unreachable/stale/high-RTT halts automation in Live per `NFR-8`), instrument master freshness + daily diffs + quarantined conflicting duplicates (`MKT-1`), data feed connectivity, margin freshness & Live non-zero equity check, and exchange holiday calendar coverage / provisional-circular & unconfirmed-Muhurat checks (`config/holidays.toml`).

#### Pre-Market Holiday & Market-Hours Decision Matrix (`premarket/calendar.rs` & `market_hours.rs`)

| Condition | Pre-Market Check (`holiday_calendar`) | Live Verdict Effect | Market-Hours / Staleness (`market_hours.rs`) |
| --- | --- | --- | --- |
| Missing calendar (`calendar: None`) | `Warn` | `ReadyWithWarnings` | Default exchange hours apply |
| Current year uncovered | `Warn` | `ReadyWithWarnings` | Default exchange hours apply |
| Provisional exchange-year (`[[provisional_calendars]]`) on regular weekday | `Warn` | `ReadyWithWarnings` | `Open` in regular hours / `Closed` outside (tick age decides) |
| Listed holiday or special session on provisional exchange-year | `Warn` | `ReadyWithWarnings` | `UncertainProvisional` → `TickFreshness::UncertainMarketHours` (`is_stale = true`) |
| Upcoming unconfirmed special session (`1..=14` days ahead) | `Warn` | `ReadyWithWarnings` | Normal schedule until date |
| Unconfirmed special session **today** (`confirmed = false`, Paper mode) | `Warn` | `ReadyWithWarnings` (Paper) | `UncertainProvisional` → `TickFreshness::UncertainMarketHours` (`is_stale = true`) |
| Unconfirmed special session **today** (`confirmed = false`, Live mode) | `Fail` | **`HaltAutomation`** (`halt_automation = true`) | `UncertainProvisional` → `TickFreshness::UncertainMarketHours` (`is_stale = true`) |

### `tt` CLI Contract (`CLI-1`–`CLI-8`)

For a repeated placement, [replay](../crates/om-core/src/actor/commands/replay.rs) compares the requested instrument, side, product, role, terms, planned stop and effective protection with the **first** saved risk request. Later changes affect the returned order but never redefine the original command. A mismatch or missing original cannot authorise a new placement. The risk crate owns snapshot decoding. The CLI service owns response codes.

- **Preview-first:** All mutating commands (`tt order buy ...`) print a dry-run preview (including margin, charges, and risk check outcome) unless `--confirm` is passed. Live execution additionally requires `--live` (default mode is `paper`).
- **Modify:** `tt order modify` sends no `expected_version`, so it changes the order as it is now. After exit `7`, run `tt reconcile` before trying again.
- **Structured output:** `--json` emits versioned envelopes (`{"schema_version": 1, "ok": true, "data": ...}`) on `stdout`; diagnostics and warnings always go to `stderr`.
- **Human views:** `positions`, `order list`, `doctor`, `risk status`, `quote`, and `session login` each deserialize a typed reply in [`crates/om-ipc/src/replies.rs`](../crates/om-ipc/src/replies.rs). A reply that does not match, including a missing body, prints pretty JSON on stdout and `warning: reply did not match the {view} view` on stderr (`positions`, `orders`, `doctor`, `risk status`, `quote`, or `session login`). Extra JSON fields are ignored. A doctor reply must include `unverified_prior_day_orders`. Preview output, and commands without a typed view, pretty-print with no mismatch warning.
- **Exit codes (`CLI-5`):**

| Code | Meaning (`CLI-5`, `BrokerError::cli_exit_code`) |
| --- | --- |
| `0` | Success (including dry-run preview) |
| `2` | Invalid input / usage error, including a price between ticks (`PRICE_NOT_ON_TICK`) |
| `3` | Blocked by Risk Gate, Halted state, an order that changed since it was reviewed (`ORDER_CHANGED`), Paper-mode live-order block, or `ACT-12` CLI automation block |
| `4` | Broker rejection |
| `5` | Expired or missing Zerodha session |
| `6` | Network / connectivity, rate-limit, parse, or storage failure |
| `7` | Unknown result: ambiguous broker reply, or the answer to a command that may have changed an order was lost |

---

## 8. Release 1 (Paper & Monitoring) Implementation Roadmap

R1 exit criterion: **10 trading days of live monitoring and paper trading with zero unexplained account differences.**

> **Versioning convention (`DOC-08`):** Git release tags (`v0.01`, `v0.02`, `v0.3`, `v0.4`, `v0.5`, `v0.6`, plus milestone tags `phase1A`, `phase1B`, `phase1C`, `phase1D`, `phase1F`) track project milestones, while internal workspace crates remain at `0.1.0` in `Cargo.toml` until R1 (`v1.0.0`) stabilizes public crate APIs. See [IMPLEMENTATION-STATUS.md](IMPLEMENTATION-STATUS.md) for the live capability-by-capability inventory. `v0.6` remains the latest tag.

| Phase | Status | Milestone | Key Spec IDs | Deliverable |
| --- | --- | --- | --- | --- |
| **1A** | ✅ Done (`v0.02` / `phase1A`) | Workspace & Ledger Foundation | `INT-1..2`, `SEC-1`, `SEC-7` | Rust workspace (`om-domain`, `om-storage`), atomic SQLite migrations, HMAC-SHA256 audit log + signed external anchor, configurable limits (`defaults.toml`), native macOS Keychain wrapper |
| **1B** | ✅ Signed off for 1C (`v0.3` / `phase1B`) | Broker Adapters & Pre-Market Checks | `ACC-1..3`, `ACC-6`, `MKT-1`, `MKT-5` | `om-broker`: Kite Connect OAuth (`state`-bound) & REST adapter, hardened `/usr/bin/curl` HTTPS transport (`-q`, `globoff`, `compressed`), daily instrument guards & diffing, binary WS codecs + postback buffer + subscription allocator + dual-clock staleness & 2026–2027 holiday calendar, account-verified `kite` CLI adapter + binary contract test, 7-point SNTP/IP pre-market checks *(live certification pending real Zerodha/Keychain/sleep tests)* |
| **1C** | ✅ Signed off for 1D (`v0.4` / `phase1C`) | Risk Gate, Execution Pipeline & Paper Engine (`om-risk`) | `RSK-1..11`, `STP-1..6`, `ORD-1..3`, `STR-1` | `crates/om-risk`: modular fail-closed `RiskGate` (`gate/`), account-owned `AccountExecutor` (`ExecutionCommand`, split `submit`/`dispatch_ready`, full re-check before sending, restart recovery), `8/s` + `400/min` monotonic rate queue, batched Halt & durable per-`(Exchange, Symbol, Product)` `FlattenSession` (incl. `BoundedLimit` stale-feed close), and modular `paper/` engine (shared `QuoteBook`, weekend/holiday expiry, April 2026 `charges.toml`, checked saves) |
| **1D** | ✅ Done (`v0.5` / `phase1D`) | Core Daemon, Live WS, `tt` CLI & Market History | `CLI-1..8`, `POS-1`, `POS-6`, `ADR-23` | `crates/om-market-history` contract + `InMemoryMarketHistoryStore` + reusable contract tests; `crates/om-ipc` shared IPC; `crates/om-core` headless daemon (`0600` Unix IPC, dedicated blocking per-account actor, WS-buffer-first reconciliation, live `tokio-tungstenite` Kite WS driver + dual-clock `StalenessTracker`, off-path history sink, `OM_DEMO=1`); `crates/tt` preview-first CLI (`--json`, `--request-id`, exit codes `0..7`); optional `crates/om-market-history-duckdb` Parquet/DuckDB adapter passing the shared contract suite |
| **1F** | ✅ Done (`v0.6` / `phase1F`) | R1 Exit, Operational Hardening & Pre-Live Gate | `SEC-2`, `SEC-3`, `ACT-1..5`, `ACT-7..12`, `NFR-1..9` | Safe EOD order flagging + `resolve-eod`, durable `ist_date`-scoped accepted diffs, Paper delta journal, OS device-authenticated trading lock (`SEC-2`), off-actor AES-256-GCM backups & recoverable `--restore` (`SEC-3`), non-blocking OAuth + feed supervision, exact-decimal margin estimate, `tt` CLI polish, `ACT-1..5` & `ACT-7..12` drills (`ACT-6` deferred to R2 alongside `ORD-9`/`ORD-10`), 10-day clock-advancing soak, and full-session `NFR-3` RSS endurance check |
| **1E-1** | ✅ Signed off on 2027-01-02, merged in pull request 17 | Desktop terminal core (Tauri + TS) | `WSP-1..6`, `MKT-2..4`, `POS-5` | Backwards-compatible IPC (`QuotesBatch`, expiry/strike search, `include_incomplete` candles), Tauri v2 shell with no credentials, layouts, themes, link groups, command palette, shortcuts, watchlists, 5-level depth, preview-first Paper ticket, blotter, health, and a fail-closed order latch. [Review](history/phase-1e-1-review.md) |
| **Maintainability** | Merged in [pull request 19](https://github.com/puneetvyas/OM/pull/19). Not tagged | Ledger, trading lock, and CLI views | `SEC-2`, `SEC-7`, `CLI-4` | Migration 006 stores the clean-exit mark in `accepted_position_diffs.clean_exit`. Sealing ledger writes share `audited_write`. Trading-lock restore and lock share one path. `tt` human views are typed replies; a mismatch prints JSON and a warning. [Section 11](history/phase-1e-1-review.md#11-whole-codebase-maintainability-review-claude-senior-reviewer) |
| **Desktop order handling** | Awaiting operator sign-off. Not tagged | Modify in the desktop, order states, tick check, layout | `ORD-8`, `ORD-13`, `RSK-8` | Modify form with reviewed version and a durable reservation for unanswered ones (`ADR-30`), `PRICE_NOT_ON_TICK`, final broker status, and rate slots counted from the broker's reply. [Review](history/2027-01-02-desktop-ui-review.md) |
| **1E rest** | Planned | Charts, indicators, alerts | `CHT-1..3`, `ALT-1..2`, `ALT-4` | Price charts with indicators, and alerts. The 1E-1 chart slot is a preview shell only |
