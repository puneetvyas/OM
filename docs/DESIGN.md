# OM — Technical Architecture & Design

> Derived from [Business & Functional Specification](spec/functional-specification.md) (Dec 25, 2026).
> Status: **Draft for review (pre-commit)**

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
        OMS["Order Manager (8-state FSM, idempotency, reconciliation)"]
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
| **`tt` CLI** | Rust | Thin client to `om-core`. Preview-by-default order commands, `--confirm` / `--live`, versioned `--json` output, deterministic exit codes, shell completions. |
| **`om-desktop`** | Tauri + TypeScript (React) | Keyboard-first multi-monitor dockable workspace, command palette, watchlists, charts, option chain, order tickets, and system health panel. Holds no secrets. |
| **`om-strategies`** | Python | Isolated child processes per strategy (R3) communicating over scoped local tokens; backtesting engine over DuckDB/Parquet. |

---

## 3. Proposed Repository Layout

```text
OM/
├── README.md
├── Cargo.toml                        # Rust workspace root (om-core, om-domain, om-adapters, tt)
├── docs/
│   ├── DESIGN.md                     # This technical design document
│   ├── DECISIONS.md                  # Settled ADRs, open owner decisions, Zerodha API checks
│   └── spec/
│       ├── functional-specification.md
│       └── images/                   # Order lifecycle & architecture diagrams
├── crates/
│   ├── om-domain/                    # Broker-agnostic types: Money/Decimal, Instrument, Order, Risk, Events
│   ├── om-storage/                   # SQLite migrations, ledger repo, hash-chained audit log, Parquet/DuckDB
│   ├── om-risk/                      # Risk Gate (RSK-1..11), token-bucket rate limiter, Halt/Flatten engine
│   ├── om-adapters/
│   │   ├── paper/                    # Paper trading simulator (charges, slippage, partial fills, rejects)
│   │   ├── kite-connect/             # Kite Connect REST + WebSocket binary tick parser + order postbacks
│   │   └── kite-cli/                 # Optional kite --json wrapper (reads, doctor, manual fallback only)
│   ├── om-core/                      # Daemon binary: IPC server, reconciliation loop, pre-market checks, alerts
│   └── tt/                           # Companion CLI binary (`tt`)
├── desktop/                          # Tauri v2 + TypeScript + React workspace app
│   ├── src-tauri/                    # Minimal Tauri shell bridging to om-core
│   └── src/                          # Dockable panels, command palette, charts, watchlists, tickets
├── strategies/                       # Python SDK, strategy runner & backtest harness (R3)
└── config/
    └── defaults.toml                 # Configurable Zerodha limits, risk defaults, market hours
```

---

## 4. Order Lifecycle & Integrity

![Order Lifecycle](spec/images/chart-966c1cbc70518fc7.png)

### Detailed State Machine (10 Core States + In-Flight Overlays)

The functional specification sketches 8 conceptual states with `Filled (in full or part)`. To harden the OMS for real Zerodha/NSE execution races (`ADR-07`–`ADR-13` in [DECISIONS.md](DECISIONS.md)):
- **`PartiallyFilled`** (non-terminal, live on Zerodha), **`Filled`** (terminal, 100% executed), and **`PartiallyCancelled`** (terminal, `filled_qty > 0`, remainder closed) are first-class states (`ADR-07`).
- Live exchange states (`Acknowledged`, `PartiallyFilled`) carry orthogonal in-flight overlays **`InFlightOps { pending_replace, pending_cancel }`** (`ADR-11`) so a modify reply (`ReplaceAccepted` / `ReplaceRejected`) never erases an in-flight cancel, `CancelRejected` unlocks retry/Flatten, modify rejections keep the old live order intact, risk reserves **`max(old, new)` exposure** during replace, and **`Flatten` barrier-waits** until conflicting exits reach a confirmed terminal state.
- **Anomaly vs. Duplicate Separation:** Consistent duplicate fills/closes on terminal `Filled`/`PartiallyCancelled`/`NotFilled` return `IgnoredStale` (`INT-5`), whereas live broker ACKs or fills on dead terminal orders (`Blocked`/`NotFilled`) or over-fills return **`AnomalyRequireHalt`** (`STP-4`). `ClosedZeroFill` is accepted directly from `Submitting` and `Unknown` as well as `Acknowledged`.
- **`Unknown` never auto-transitions to terminal `NotFilled` on a 30s timer** (`ADR-10`): at `t=30s` unmatched, it escalates to **`Unknown (Escalated · Symbol Held)`** (non-terminal) so late 09:15 IST exchange fills never hit a terminal state.
- **Monotonic forward progression (`ADR-12`):** WebSocket postbacks correlate by `client_tag` even before HTTP `POST /orders` returns `broker_order_id`, allowing direct `Submitting → PartiallyFilled | Filled | PartiallyCancelled` and `Acknowledged → PartiallyCancelled` (IOC partial fill) while rejecting any out-of-order backward state regression.

```mermaid
stateDiagram-v2
    [*] --> Draft : Order created (UI / CLI / Basket / Strategy)
    [*] --> Acknowledged : External open order discovered (tag-checked first, ACT-9)
    [*] --> PartiallyFilled : External partial order discovered (ACT-9)
    [*] --> Filled : External market order already filled (ACT-9)

    Draft --> RiskCheck : Confirmed & written to SQLite (INT-1)
    Draft --> NotFilled : Discarded / preview-only ends

    RiskCheck --> Blocked : RSK-1..11 breach, Halted, ACT-12, or dequeue/TTL fail
    RiskCheck --> Submitting : Passed + rate slot + dequeue re-check OK (RSK-8)

    Submitting --> Acknowledged : Broker 200 ACK (broker_order_id)
    Submitting --> PartiallyFilled : WS partial fill arrives before HTTP ACK (ADR-12)
    Submitting --> Filled : WS full fill arrives before HTTP ACK (ADR-12)
    Submitting --> PartiallyCancelled : IOC partial fill + cancel arrives before HTTP ACK
    Submitting --> Submitting : Cancel requested -> latch cancel_requested=true (ADR-08)
    Submitting --> NotFilled : Broker sync 4xx rejection (ORD-13)
    Submitting --> Unknown : Timeout / drop / 5xx / crash boot (ACT-1, ACT-5)

    Unknown --> Unknown : 30s unmatched -> Escalated & Symbol Held (non-terminal, ADR-10)
    Unknown --> Acknowledged : Tier-1 tag match open (0 filled; auto-cancel if latched)
    Unknown --> PartiallyFilled : Tier-1 tag match open + partial fills (auto-cancel rem. if latched)
    Unknown --> Filled : Tier-1 tag match fully filled (ACT-5)
    Unknown --> PartiallyCancelled : Tier-1 tag match partial + remainder cancelled
    Unknown --> NotFilled : Tier-1 matched rejected/cancelled (0 fill) OR operator/EOD resolution

    Acknowledged --> Acknowledged : PendingReplace (max exposure, mod<25) OR PendingCancel
    Acknowledged --> PartiallyFilled : Partial trade fill (0 < filled < qty, INT-5)
    Acknowledged --> Filled : Full trade fill (filled == qty, INT-5)
    Acknowledged --> PartiallyCancelled : IOC partial fill + instant remainder cancel (ADR-12)
    Acknowledged --> NotFilled : Exchange reject / confirmed cancel / Halt / IOC expiry (0 filled)

    PartiallyFilled --> PartiallyFilled : Next partial fill OR PendingReplace (mod<25) OR PendingCancel
    PartiallyFilled --> Filled : Final fill brings remaining_qty == 0
    PartiallyFilled --> PartiallyCancelled : Confirmed user / Halt / Flatten cancel or IOC/Day expiry of remainder

    Blocked --> [*]
    NotFilled --> [*]
    PartiallyCancelled --> [*]
    Filled --> [*]
```

### Complete State Transition Matrix

| From | To | Trigger | Guards & Preconditions | Ledger / System Side Effects | Spec / Exit |
| --- | --- | --- | --- | --- | --- |
| `[*]` | `Draft` | User, CLI, basket, alert, or strategy creates order | Valid instrument, lot/tick size, unique `(account_id, request_id)` | Persist `ORDERS` (`Draft`) + unique 20-char alphanumeric `client_tag` (`OM<role><17-id>`); child splits get distinct tags | `INT-1..2`, `CLI-6`, `ORD-7` |
| `Draft` | `RiskCheck` | Order submitted (`--confirm` or UI confirm) | Not dry-run preview; live requires `--live` | Log `ORDER_EVENTS`; capture portfolio & market snapshot | `CLI-1`, `CLI-2` |
| `Draft` | `NotFilled` | User cancels ticket or preview ends | Never sent to broker | Mark draft discarded locally; exit `0` for preview | `CLI-1` |
| `RiskCheck` | `Blocked` | Any `RSK-1..11` fails, `is_halted`, `ACT-12`, or **dequeue re-check / queue TTL fails** | Fail-closed (gate error or `Halt` purge while queued also blocks) | Insert `RISK_DECISIONS` + SHA-256 `AUDIT_LOG`; zero network calls | `RSK-1..11`, `ACT-12`, Exit `3` |
| `RiskCheck` | `Submitting` | Risk checks pass + `RSK-8` rate slot acquired + **dequeue re-validation OK** | Re-check `is_halted`, `RSK-10` staleness, `RSK-5` margin & queue TTL at dequeue; exits prioritized; non-zero market protection | Persist `Submitting` in SQLite **before** HTTP request fires | `INT-1`, `RSK-8`, `NFR-2` |
| `Submitting` | `Acknowledged` | Synchronous broker `200` ACK (or Paper ACK) | Valid `broker_order_id`; **monotonic check** (ignored if WS already advanced state) | Bind `broker_order_id`; fire `DELETE /orders` immediately if `cancel_requested == true` | `INT-2`, `ADR-08`, `ADR-12` |
| `Submitting` | `PartiallyFilled` / `Filled` / `PartiallyCancelled` | WS postback correlated by `client_tag` arrives **before** HTTP `200` reply | Monotonic rank strictly higher than `Submitting`; deduplicated `trade_id` | Bind `broker_order_id`, insert `FILLS`, ignore late HTTP `200` state regression | `ADR-12`, `INT-5` |
| `Submitting` | `NotFilled` | Synchronous broker `4xx` rejection | Zero fills | Store raw + plain-language reason (`ORD-13`), bump consecutive-reject counter (`STP-4`) | `ORD-13`, `STP-4`, Exit `4` |
| `Submitting` | `Unknown` | HTTP timeout, socket reset, `5xx`, or **crash boot promotion** | Reply absent/ambiguous (all persisted `Submitting` rows promote here on boot) | Start 3-tier `client_tag` reconciliation (WS + `GET /orders`); **never auto-resend**; preserve `cancel_requested` latch | `ACT-1`, `ACT-5`, Exit `7` |
| `Submitting` / `Unknown` | `Submitting` / `Unknown` *(Cancel Latched)* | User or `Halt` triggers cancel **before** `broker_order_id` exists | Order still in-flight (no `broker_order_id` yet) | Persist `cancel_requested = true` in SQLite + audit log (`ADR-08`); auto-fire `DELETE /orders` the instant `broker_order_id` lands | `ADR-08`, `STP-1` |
| `Unknown` | `Unknown` *(Escalated · Symbol Held)* | `30s` elapsed with no Tier-1 exact `client_tag` match | Non-terminal! Absence at 30s ≠ dead order (09:15 IST queue lag) | Raise critical alert, **hold symbol**, surface any Tier-3 heuristic candidates for manual confirmation only—never auto-bind or auto-close | `ADR-10`, `ACT-1`, Exit `7` |
| `Unknown` | `Acknowledged` | Tier-1 exact `client_tag` match found open (`filled_qty == 0`) | Single exact tag match (`count == 1`) | Bind `broker_order_id`, clear symbol hold, fire `DELETE` immediately if `cancel_requested == true` | `ADR-10`, `ADR-08`, `INT-4` |
| `Unknown` | `PartiallyFilled` / `Filled` / `PartiallyCancelled` | Tier-1 exact `client_tag` match with `filled_qty > 0` | Single exact tag match (`count == 1`) | Bind `broker_order_id`, import deduplicated fills (`INT-5`), auto-cancel remainder if `PartiallyFilled` & latched | `ADR-10`, `ACT-5`, `INT-5` |
| `Unknown` | `NotFilled` | Tier-1 matched rejected/cancelled (`filled_qty == 0`) **or** explicit operator/EOD resolution | Never triggered by 30s timer alone | Clear symbol hold & deferred cancel latch; record resolution source in audit log | `ADR-10`, `ACT-1` |
| `Acknowledged` | `Acknowledged` *(PendingReplace / PendingCancel)* | Modify (`PUT`) or Cancel (`DELETE`) dispatched | Modify: re-passes Risk Gate reserving **`max(old, new)` exposure** + `mod_count < 25` (warn `>= 20`). Cancel: blocks duplicate cancel/modify | Set `pending_op` overlay. If modify is rejected by exchange, order stays live at **old** price/qty and `pending_op` resets to `None` | `ADR-11`, `ORD-8` |
| `Acknowledged` | `PartiallyFilled` | First partial trade fill arrives | `0 < filled_qty < qty`; deduplicated by `(broker_order_id, broker_trade_id)` | Insert `FILLS`; update `filled_qty`, `remaining_qty`, positions & P&L; order stays **live** | `INT-5`, `POS-1` |
| `Acknowledged` | `Filled` | Single fill completes entire order quantity | `filled_qty == qty`, `remaining_qty == 0`; monotonic check | Insert `FILLS`; clear any `pending_op`; finalize avg price, charges & position | `INT-5`, `POS-1` |
| `Acknowledged` | `PartiallyCancelled` | IOC partial fill + instant remainder cancel arrives in single event | `0 < filled_qty < qty`, `pending_quantity == 0` | Insert `FILLS`, preserve executed fills & release margin on cancelled remainder | `ADR-12`, `INT-5` |
| `Acknowledged` | `NotFilled` | Exchange rejection, confirmed cancel (`PendingCancel` ACK), Halt/Flatten cancel, or IOC/Day expiry | `filled_qty == 0` | Clear `pending_op`, release reserved margin, unblock any waiting `Flatten` barrier, log reason (`ORD-13`) | `ADR-11`, `STP-1..2`, `ORD-13` |
| `PartiallyFilled` | `PartiallyFilled` *(Next Fill / PendingReplace / PendingCancel)* | Additional partial fill, modify remaining, or cancel remaining | `0 < filled_qty < qty`; modify reserves `max(old, new)` & `mod_count < 25` | Append deduplicated `FILLS` or set `pending_op`; stays **live** on exchange and included in `Halt`/`Flatten` sweeps | `ADR-11`, `INT-5`, `ORD-8` |
| `PartiallyFilled` | `Filled` | Final trade fill completes remaining quantity (even if `PendingCancel` raced) | `remaining_qty == 0`, `filled_qty == qty` (fill always wins over cancel) | Append final `FILLS`, clear `pending_op`, finalize avg price & charges; mark terminal | `INT-5`, `POS-1` |
| `PartiallyFilled` | `PartiallyCancelled` | Confirmed user / `Halt` / `Flatten` cancel or IOC/Day expiry of unfilled remainder | `filled_qty > 0`, broker confirms remainder closed | **Preserve executed fills & position**, set `remaining_qty = 0`, release unexecuted margin, unblock `Flatten` barrier | `ADR-07`, `ADR-11`, `INT-7` |
| `[*]` | `Acknowledged` / `PartiallyFilled` / `Filled` / `PartiallyCancelled` / `NotFilled` | Reconciliation finds order placed outside OM (Kite app/web) | **Tag-checked FIRST** against local `client_tag` (prevents double-counting `Unknown` as `EXTERNAL`) | Import directly into matching post-broker state with `source = EXTERNAL`; include immediately in `RSK-4..6` totals | `INT-6`, `ACT-9`, `ADR-13` |

### State Classifications, Monotonic Rank & Hard Invariants

- **Non-terminal states (6):** `Draft` (rank 1), `RiskCheck` (rank 2), `Submitting` (rank 3), `Unknown` (rank 3*, incl. `Escalated · Symbol Held`), `Acknowledged` (rank 4, live on exchange, supports `PendingReplace`/`PendingCancel`), and `PartiallyFilled` (rank 5, live on exchange, supports `PendingReplace`/`PendingCancel`, swept by `Halt`/`Flatten`).
- **Terminal states (4):** `Blocked` (rank 9, never sent), `NotFilled` (rank 9, `0` filled), `PartiallyCancelled` (rank 9, `0 < filled < qty`, remainder closed), and `Filled` (rank 9, 100% filled).
- **Monotonicity rule (`ADR-12`):** State transitions only advance monotonically by rank (plus valid same-rank `pending_op` / partial-fill updates). Out-of-order REST/HTTP responses with lower rank are logged and ignored—never regressing `Filled` back to `Acknowledged`.
- **Strictly forbidden transitions:**
  - `Unknown -> Submitting` (never auto-resend an unconfirmed order).
  - `Unknown -> NotFilled` on timer expiry alone (absence at 30s escalates to `Unknown (Escalated · Symbol Held)`, never false terminal).
  - `Draft -> Submitting` (no path may bypass `RiskCheck`).
  - `Blocked -> Submitting` (terminal; must create a new `Draft` after conditions/limits change).
  - `NotFilled / PartiallyCancelled / Filled -> Acknowledged / PartiallyFilled` (terminal; any late broker anomaly raises a reconciliation mismatch & auto-Halt per `STP-4`).
  - `PartiallyFilled -> NotFilled` (executed fills can never be discarded; cancelling a partially filled order **always** goes to `PartiallyCancelled`).

### Broker-Side Correlation & 3-Tier Reconciliation (`ADR-10`)

Kite Connect does not provide server-enforced idempotency like FIX `ClOrdID`; its `tag` parameter is a correlation key capped at **20 alphanumeric characters** (`^[A-Za-z0-9]{1,20}$`):

- **Tag encoding:** `OM` (2 chars namespace) + role (`E` Entry, `X` Exit/Protective Stop, `F` Flatten, `B` Basket) + 17-char time-ordered base36/ULID (e.g., `OME01J9X4K8M2P7Q3R9V`). Every child order from a client-side freeze-quantity split (`ORD-7`) receives its own distinct 20-char `client_tag`, linked via `parent_internal_id` in SQLite.
- **3-Tier Reconciliation Ladder (WS postbacks + `GET /orders`):**
  1. **Tier 1 — Exact Tag Match (`count == 1`):** Deterministically bind `broker_order_id`, promote state monotonically, clear symbol hold, and immediately fire any persisted `cancel_requested` latch.
  2. **Tier 2 — Multi-Match Anomaly (`count > 1`):** Link via `parent_order_id` if structurally expected (Zerodha Cover/Iceberg child legs); otherwise **do not guess**—hold symbol and alert operator.
  3. **Tier 3 — Missing/Stripped Tag Candidate (`count == 0`):** Scan unmatched broker orders in `[submit_utc - 5s, now]` matching `(instrument, side, product, order_type, qty, price)`. **Never auto-bind** (could be a simultaneous manual Kite mobile order)—surface candidate `broker_order_id`(s) while keeping the symbol in **`Unknown (Escalated · Symbol Held)`** for explicit operator confirmation.

### In-Flight Cancel & Modify Race Guards (`ADR-08`, `ADR-11`)

- **Cancel before ACK (`Submitting` / `Unknown`):** Because `DELETE /orders/{variety}/{order_id}` requires `broker_order_id`, cancelling in-flight persists **`cancel_requested = true`** in SQLite + audit log. The millisecond `broker_order_id` lands (via HTTP ACK, WS postback, or Tier-1 tag match), `om-core` automatically dispatches `DELETE /orders`—resolving cleanly to `NotFilled`, `PartiallyCancelled`, or `Filled` (if execution beat cancel).
- **Modify in-flight (`PendingReplace`):** Risk checks reserve **`max(old_exposure, new_exposure)`** until replace ACK/reject. Exchange rejection of a modify resets `pending_op = None` and leaves the order live at its **old** price/qty (never `NotFilled`).
- **Cancel in-flight (`PendingCancel`) & `Flatten` Barrier:** Duplicate cancels and concurrent modifies are blocked while `PendingCancel` is active. **`Flatten` (`STP-2`, `ACT-7`) barrier-waits** until every conflicting exit order reaches a confirmed terminal state (`NotFilled`, `PartiallyCancelled`, or `Filled`), then recalculates open net quantity (`INT-7`) before submitting the close order—preventing position reversal.

### Full State Machine Rebuild from Kite (`ADR-09`, `ADR-13`)

On client exit, crash, or fresh-machine startup, `om-core` uses an institutional **WS-Buffer-First** rebuild sequence to eliminate the snapshot-to-stream gap:

1. **Boot Lock (`RECONCILING`) & Crash Promotion:** Start with trading locked and strategies paused (`STR-9`, `ACT-5`). Immediately promote any local persisted `Submitting` rows to `Unknown` (never re-submitting them).
2. **Connect & Buffer WebSocket FIRST:** Establish Kite WebSocket connection and buffer all incoming order postbacks in memory before calling REST—closing the missed-fill window during snapshot fetch.
3. **Fetch Authoritative REST Snapshot:** Pull `GET /orders`, `GET /trades`, `GET /portfolio/positions`, `GET /portfolio/holdings`, `GET /user/margins`, and `GET /gtt/triggers`, plus throttled `GET /orders/{id}` history (under 10/s) for open orders to recover `mod_count`.
4. **Deterministic Kite → OM State Mapping & Tag-First Merge:**
   - `OPEN` / `OPEN PENDING` / `PUT ORDER REQ RECEIVED` / `VALIDATION PENDING` / `TRIGGER PENDING` / `AMO REQ RECEIVED` (`filled_quantity == 0`) → **`Acknowledged`** *(retaining broker sub-status & identifying protective stops via `OMX` tag prefix + position-reducing side check so `Halt` preserves stop-losses)*
   - `MODIFY PENDING` / `CANCEL PENDING` → **`Acknowledged`** or **`PartiallyFilled`** with `pending_op = PendingReplace` / `PendingCancel`
   - `OPEN` (`0 < filled_quantity < quantity`) → **`PartiallyFilled`**
   - `COMPLETE` (`filled_quantity == quantity`) → **`Filled`**
   - `CANCELLED` (`filled_quantity > 0`) → **`PartiallyCancelled`**
   - `CANCELLED` / `REJECTED` (`filled_quantity == 0`) → **`NotFilled`**
   - Always run **Tier-1 `client_tag` matching BEFORE classifying unrecognized broker orders as `EXTERNAL`** (prevents double-counting `Unknown` orders). Drain buffered WS postbacks monotonically, import deduplicated `trades` into `FILLS`, and immediately fire any persisted `cancel_requested = true` latches.
5. **Verify & Unlock Policy (Empty-DB Boundary):**
   - Cross-check computed positions & P&L against Kite's `positions` and `margins`; any unexplained discrepancy forces **`HALTED`** (`STP-4`).
   - **Cold Empty-DB Boundary (`ADR-13`):** Kite *can* rebuild live/completed orders, fills, positions, holdings, margins, GTTs, and `mod_count`, but *cannot* hold unsent `Draft`/`Submitting` intents, unsent `cancel_requested` latches, BOD capital baseline, strategy attribution, or prior `is_halted`. Therefore, if `om-core` boots against an **empty SQLite DB**, it hydrates from Kite and **intentionally enters `HALTED`** until the operator reviews positions/BOD capital and explicitly clears the halt.

### Integrity Guarantees (`INT-1`–`INT-7`)

- **Write-ahead persistence (`INT-1`):** Every order transitions `Draft -> RiskCheck -> Submitting` in SQLite *before* the broker HTTP call fires.
- **Unique correlation tag (`INT-2`):** Every individual submission (including split child legs) receives a unique 20-char alphanumeric `client_tag` (`OM<role><17-id>`) plus optional caller `(account_id, request_id)` (`CLI-6`) for strict idempotency.
- **Unknown-order escalation (`ACT-1`, `ADR-10`):** Unmatched `Unknown` orders never auto-resend and never auto-close on a 30s timer—they escalate to `Unknown (Escalated · Symbol Held)` until matched or explicitly resolved.
- **Zerodha as source of truth (`INT-3`, `INT-4`, `INT-6`):** Reconciles orders, trades, and positions on startup (WS-buffer-first), on every reconnect, and every 60 seconds while orders are open. External orders enter directly into their true post-broker state (`Acknowledged` / `PartiallyFilled` / `Filled` / `PartiallyCancelled` / `NotFilled`) and count toward risk totals.
- **Deduplicated fills & safe exits (`INT-5`, `INT-7`):** Fill events are deduplicated by `(broker_order_id, broker_trade_id)`. Exit orders recalculate net open quantity immediately before submission (and after `Flatten` cancel barriers clear) so exits never reverse a position.
- **Market protection:** Market orders always include a non-zero market protection value (`auto` or configured %) and never send `0`.

---

## 5. Risk Gate & Stop Controls

### Pre-Trade Risk Pipeline (`RSK-1`–`RSK-11`)

Every order enters `RiskGate::evaluate(order, portfolio_state, market_state, config)` and logs a `risk_decisions` record regardless of outcome.

| ID | Rule | Proposed Default | Breach Action |
| --- | --- | --- | --- |
| `RSK-1` | Order size (notional for equity / margin for F&O) | 10% of BOD capital | Block |
| `RSK-2` | Limit price distance from LTP | 3% equity / 20% options | Warn + require confirmation |
| `RSK-3` | Risk-to-stop per trade | 1% of BOD capital | Block |
| `RSK-4` | Daily loss (realised + unrealised) | 3% of BOD capital | Block new risk; allow exits; auto-Halt |
| `RSK-5` | Post-order margin utilisation | 80% | Block new risk; allow exits |
| `RSK-6` | Single-underlying exposure | 25% of BOD capital | Block |
| `RSK-7` | Duplicate order (symbol, side, qty) | Within 3 seconds | Confirm manual / block automated |
| `RSK-8` | Aggregate order rate | 8 orders/sec | Priority queue (exits first) + dequeue re-check (`is_halted`, `RSK-5`, `RSK-10`, TTL) |
| `RSK-9` | Daily order count | 1,000/day | Block new risk; allow exits |
| `RSK-10` | Price staleness | > 5s (liquid instruments) | Block automated & market orders |
| `RSK-11` | Restricted symbols / products / hours | User-configured | Block |

- **Limit change asymmetry:** Tightening any limit takes effect immediately; loosening a limit is queued and takes effect on the next trading day.
- **Dequeue safety (`RSK-8`):** Any order delayed in the 8/s rate-limit queue is re-validated for `is_halted`, price staleness (`RSK-10`), available margin (`RSK-5`), and queue TTL right before entering `Submitting`; pressing `Halt` immediately purges all non-exit queued entries to `Blocked`.
- **Replace exposure rule (`ADR-11`):** While `PendingReplace` is in-flight, risk reserves `max(old_exposure, new_exposure)` until replace ACK or rejection.
- **Connection policy (`ACT-12`):** `KiteCliAdapter` explicitly rejects any order whose `source` is `Strategy`, `Schedule`, or `AlertRule` and logs a blocked risk decision.

### Stop Controls (`STP-1`–`STP-6`)

- **Halt (`tt risk halt` / global hotkey / persistent UI button):** Immediate, no confirmation. Sets `halted = true` in SQLite (survives crash/restart), purges queued non-exit entries, pauses all strategies, cancels open entry orders (across both `Acknowledged` and `PartiallyFilled`, and latches `cancel_requested = true` on in-flight `Submitting`/`Unknown` entries), **preserves protective stop-loss orders** (identified via `OMX` tag prefix + position-reducing check), and reports per-order cancellation results.
- **Flatten:** Executes Halt first, then (after confirmation) issues cancels for conflicting open exits and **barrier-waits until every conflicting exit reaches a confirmed terminal state** (`NotFilled`, `PartiallyCancelled`, or `Filled`), then recomputes open net quantity (`INT-7`) before closing selected or all positions (`ACT-7`)—preventing accidental position reversal.
- **Auto-Halt triggers (`STP-4`):** Daily loss breach (`RSK-4`), unresolved position mismatch during reconciliation, terminal-state broker anomaly, empty-DB cold boot (`ADR-13`), or consecutive broker rejections above threshold.

---

## 6. Data Model & Storage Design

### SQLite Ledger (`~/.om/ledger.db` — WAL mode, encrypted on server in R3)

```mermaid
erDiagram
    ACCOUNTS ||--o{ ORDERS : owns
    ACCOUNTS ||--o{ POSITION_SNAPSHOTS : tracks
    INSTRUMENTS ||--o{ ORDERS : references
    ORDERS ||--o{ ORDER_EVENTS : transitions
    ORDERS ||--o{ FILLS : executes
    ORDERS ||--o{ RISK_DECISIONS : evaluated_by
    STRATEGY_VERSIONS ||--o{ ORDERS : emits

    ACCOUNTS {
        text account_id PK
        text label
        text color_hex
        text mode_default
        text bod_capital_dec
        int is_halted
    }
    INSTRUMENTS {
        int instrument_token PK
        text exchange
        text tradingsymbol
        text expiry
        text strike_dec
        int lot_size
        text tick_size_dec
        text valid_date
    }
    ORDERS {
        text internal_id PK
        text request_id UK
        text client_tag UK
        text broker_order_id
        text account_id FK
        text mode
        text source
        text state
        int mod_count
        text created_utc
    }
    FILLS {
        text fill_id PK
        text internal_id FK
        text broker_trade_id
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

- **Tamper-evident audit log (`SEC-7`):** `audit_log` is append-only, keyed with **HMAC-SHA256** (Keychain-backed key) across `(seq || prev_hash || event_type || payload_json || created_utc)` and anchored externally outside SQLite (`~/.om/audit.anchor`) so both row tampering and tail truncation are detected by `tt doctor`. Order transitions record `price`, `trigger_price`, `quantity`, `filled_quantity`, `in_flight`, `version`, and `submitted_utc`.
- **Market Data Store:** Raw ticks (30-day rolling retention by default) and OHLCV candles are appended to partitioned Parquet files under `~/.om/market_data/` and queried via embedded DuckDB for charting and R3 backtests.

---

## 7. Local IPC, CLI & Security Boundaries

### IPC & Secret Isolation
- `om-core` binds to a local Unix domain socket (`~/.om/core.sock`, mode `0600`) on macOS/Linux or named pipe on Windows.
- API keys and daily access tokens are stored exclusively in the OS secure store (`SEC-1`) and loaded only inside `om-core`. Neither `om-desktop` nor `tt` ever reads or prints secrets (`CLI-7`).
- Session lock (`SEC-2`) locks trading after configurable idle timeout and requires OS biometric/device unlock.
- Pre-market check (`ACC-3`) verifies: Zerodha session validity, registered static IP match (for live mode), NTP clock drift (`< 500 ms` warn / `> 2 s` halt automation per `NFR-8`), instrument master freshness (`MKT-1`), data feed connectivity, and margin fetch.

### `tt` CLI Contract (`CLI-1`–`CLI-8`)

- **Preview-first:** All mutating commands (`tt order buy ...`) print a dry-run preview (including margin, charges, and risk check outcome) unless `--confirm` is passed. Live execution additionally requires `--live` (default mode is `paper`).
- **Structured output:** `--json` emits versioned envelopes (`{"schema_version": 1, "ok": true, "data": ...}`) on `stdout`; diagnostics and warnings always go to `stderr`.
- **Exit codes (`CLI-5`):**

| Code | Meaning |
| --- | --- |
| `0` | Success (including dry-run preview) |
| `2` | Invalid input / usage error |
| `3` | Blocked by Risk Gate or Halted state |
| `4` | Broker rejection |
| `5` | Expired or missing Zerodha session |
| `6` | Network / connectivity failure |
| `7` | Unknown order state (reconciliation pending) |

---

## 8. Release 1 (Paper & Monitoring) Implementation Roadmap

R1 exit criterion: **10 trading days of live monitoring and paper trading with zero unexplained account differences.**

| Phase | Milestone | Key Spec IDs | Deliverable |
| --- | --- | --- | --- |
| **1A** | Workspace & Ledger Foundation | `INT-1..2`, `SEC-1`, `SEC-7` | Rust workspace, SQLite migrations, hash-chained audit log, configurable limits (`defaults.toml`), Keychain wrapper |
| **1B** | Broker Adapters & Pre-Market Checks | `ACC-1..3`, `ACC-6`, `MKT-1`, `MKT-5` | Kite Connect OAuth/session manager, REST & HTTPS transport, daily instrument master diffing, binary WS codec + postback buffer + subscription allocator + staleness/holiday calendar, optional `kite` CLI read/doctor adapter, pre-market checks (SNTP + IP) |
| **1C** | Risk Gate & Paper Engine | `RSK-1..11`, `STP-1..6`, `ORD-1..3`, `STR-1` | Synchronous risk gate, rate limiter, Halt/Flatten state machine, realistic Paper Engine (slippage, charges, partial fills, rejections) |
| **1D** | Core Daemon, Live WS & `tt` CLI | `CLI-1..8`, `POS-1`, `POS-5..6` | `om-core` async IPC daemon + live Kite WebSocket connection driver (must use dual-clock `StalenessTracker::freshness`/`is_stale`/`stale_tokens`/`is_feed_healthy` and state-bound OAuth `build_login_url_with_state`/`wait_for_request_token_with_state`) + `tt` CLI (`session`, `quote`, `order`, `positions`, `risk`, `doctor`), idempotent `--request-id`, `--json`, exit codes |
| **1E** | Desktop Terminal (Tauri + TS) | `WSP-1..6`, `MKT-2..4`, `CHT-1..3`, `ALT-1..2`, `ALT-4` | Dockable multi-monitor layout, colour-linked panels, command palette, watchlists, 5-level depth, charts + 40 indicators, paper order ticket, alerts, health screen |
| **1F** | R1 Acceptance & Soak Test | `ACT-1..5`, `ACT-8..12`, `NFR-1..9` | Simulated failure drills (lost replies, crashes, stale feeds, rate bursts, Kite CLI strategy block) + 10-day soak validation |
