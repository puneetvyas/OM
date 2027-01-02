# OM code map

[Home](../README.md) · [Interactive visual blueprint](https://puneetvyas.github.io/OM/design-visual.html) · [Design](DESIGN.md) · [Decisions](DECISIONS.md) · [Verification](DEVELOPMENT.md)

The [workspace manifest](../Cargo.toml) lists the libraries. For a first overview, read [Architecture in ten minutes](ARCHITECTURE.md). The [design document](DESIGN.md) also describes planned parts; [Implementation status](IMPLEMENTATION-STATUS.md) says what exists.

## Crate boundaries

Each arrow points from a crate to a direct workspace dependency. Follow the crate links below to see what each library exports.

```mermaid
flowchart LR
    TT[tt] --> I[om-ipc]
    TT --> MH[om-market-history]
    TT --> D[om-domain]
    C[om-core] --> I
    C --> R[om-risk]
    C --> B[om-broker]
    C --> S[om-storage]
    C --> MH
    C -. optional .-> MHD[om-market-history-duckdb]
    C --> D
    MHD --> MH
    MHD --> D
    R --> B
    R --> S
    R --> D
    B --> S
    B --> D
    S --> D
    I --> MH
    I --> D
    MH --> D
```

| Library / Binary | Owns | Starting points |
| --- | --- | --- |
| [om-domain](../crates/om-domain/src/lib.rs) | Values and rules independent of external I/O | [Money](../crates/om-domain/src/money.rs), [order transitions](../crates/om-domain/src/order.rs), [tags](../crates/om-domain/src/tag.rs), [matching](../crates/om-domain/src/reconcile.rs) |
| [om-storage](../crates/om-storage/src/lib.rs) | Transactional persistence, audit integrity and encrypted backups (`SEC-3`) | [Ledger core](../crates/om-storage/src/ledger/mod.rs), [audited write](../crates/om-storage/src/ledger/audited_write.rs), [orders](../crates/om-storage/src/ledger/orders.rs), [fills](../crates/om-storage/src/ledger/fills.rs), [state blobs](../crates/om-storage/src/ledger/state_blobs.rs), [schema migrations](../crates/om-storage/src/migrations.rs), [audit chain](../crates/om-storage/src/audit.rs), [encrypted backup/restore](../crates/om-storage/src/backup.rs), [Keychain](../crates/om-storage/src/keychain.rs) |
| [om-market-history](../crates/om-market-history/src/lib.rs) | Analytical market-history storage contract (`ADR-23`) | [Store contract](../crates/om-market-history/src/store.rs), [in-memory adapter](../crates/om-market-history/src/memory.rs), [contract tests](../crates/om-market-history/src/contract_tests.rs) |
| [om-market-history-duckdb](../crates/om-market-history-duckdb/src/lib.rs) | Optional durable DuckDB + partitioned ZSTD Parquet adapter (`ADR-23`, excluded from default dev builds) | [DuckDB store](../crates/om-market-history-duckdb/src/lib.rs), [contract & Parquet tests](../crates/om-market-history-duckdb/tests/contract.rs) |
| [om-broker](../crates/om-broker/src/lib.rs) | Broker contracts, data and session checks | [Adapter contract](../crates/om-broker/src/adapter.rs), [Kite Connect](../crates/om-broker/src/kite_connect.rs), [Kite CLI](../crates/om-broker/src/kite_cli.rs), [Kite's rows and status words](../crates/om-broker/src/kite_rows.rs), [feed decoder](../crates/om-broker/src/kite_ws.rs), [sessions](../crates/om-broker/src/session.rs) |
| [om-risk](../crates/om-risk/src/lib.rs) | Risk policy, order execution, emergency controls and simulation | [Gate](../crates/om-risk/src/gate/), [executor](../crates/om-risk/src/execution/), [controls](../crates/om-risk/src/controls/), [Paper](../crates/om-risk/src/paper/) |
| [om-core](../crates/om-core/src/lib.rs) | The running service: one thread per account, reconciliation, live prices, OAuth, lock & local socket | [Account thread](../crates/om-core/src/actor/mod.rs), [trading lock](../crates/om-core/src/actor/lock_state.rs), [reconciler](../crates/om-core/src/reconciler/mod.rs), [accepted differences](../crates/om-core/src/reconciler/accepted.rs), [market data](../crates/om-core/src/market_data/mod.rs), [OAuth & feed supervisor](../crates/om-core/src/session_ctl.rs), [device auth](../crates/om-core/src/device_auth.rs), [server](../crates/om-core/src/server.rs), [history sink](../crates/om-core/src/history_sink.rs), [daemon assembly](../crates/om-core/src/daemon/mod.rs) |
| [om-ipc](../crates/om-ipc/src/lib.rs) | Messages between the service and its clients, and where the socket is (`ADR-28`) | [Messages](../crates/om-ipc/src/lib.rs), [typed replies](../crates/om-ipc/src/replies.rs), [lost-reply outcomes shared with the desktop](../crates/om-ipc/tests/lost_reply_fixture.rs), [folders and socket](../crates/om-ipc/src/location.rs) |
| [tt](../crates/tt/src/lib.rs) | Thin companion CLI binary (`CLI-1..8`, preview-first, Paper-by-default, typed human views, `--json`, exit codes `0..7`) | [arguments](../crates/tt/src/args.rs), [commands](../crates/tt/src/commands.rs), [output](../crates/tt/src/render.rs), [CLI tests](../crates/tt/tests/cli.rs) |
| [om-desktop](../desktop/src-tauri/src/lib.rs) | Tauri v2 shell and React terminal (`ADR-28`). Excluded from root `cargo` members so the service dev loop stays small | [shell](../desktop/src-tauri/src/lib.rs), [owner locks](../desktop/src-tauri/src/windows.rs), [order reservation](../desktop/src-tauri/src/reservation.rs), [popout windows](../desktop/src-tauri/src/popout.rs), [IPC bridge](../desktop/src-tauri/src/ipc_bridge.rs), [order dispatch](../desktop/src/services/orderDispatch.ts), [ticket](../desktop/src/components/panels/OrderTicketPanel.tsx), [modify form](../desktop/src/components/panels/ModifyOrderForm.tsx), [modify reservation](../desktop/src-tauri/src/modify_reservation.rs), [browser preview backend](../desktop/src/services/previewClient.ts), [window owners](../desktop/src/state/desktopWindows.ts) |

## Inside om-core

Calls go downwards only. Nothing below an account's thread calls back into it.

```mermaid
flowchart TB
    CLIENT["tt"] --> SERVER["server<br/>socket, routing"]
    SERVER --> OFF["actor/off_thread<br/>sign-in, backup, device authentication"]
    OFF --> MAIL["actor/mailbox<br/>Halts first"]
    SERVER --> HUB
    MAIL --> RUN["actor/runtime<br/>one thread per account"]
    RUN --> CMD["actor/commands<br/>account, orders, risk"]
    RUN --> FLAT["actor/flatten"]
    RUN --> CYCLE["reconciler/cycle<br/>every 60 s, on reconnect, on request"]
    RUN --> MERGE["reconciler/merge<br/>only writer of broker news"]
    CYCLE --> MERGE
    CYCLE --> POS["reconciler/positions<br/>mismatch check"]
    RUN --> HUB["market_data/hub<br/>prices, subscriptions"]
    FEED["market_data/kite_feed"] --> HUB
    HUB --> SINK["history_sink<br/>background thread"]
```

| Module | Owns | Does not do |
| --- | --- | --- |
| [`actor/off_thread`](../crates/om-core/src/actor/off_thread.rs) | Which commands never reach the account's thread, and running them | Write the ledger. It posts an audit event for the account's thread to record |
| `actor/mailbox` | Order in which commands run | Know what a command means, except that Halt goes first |
| `actor/schedule` | When repeated work is due, and waits after failure | The work itself |
| `actor/broker_view` | Last known positions, holdings and margins | Decide whether they are good enough |
| `actor/snapshot`, `actor/pnl` | The figures the Risk Gate and the loss limit see | Read the broker |
| `actor/commands` | One function per client command | Repeat background work |
| [Prior-day settlement](../crates/om-core/src/actor/commands/prior_day.rs) | Closing, by hand, an order reconciliation could not settle | Decide which day an order belongs to. `OrderDay` in [reconciler/eod](../crates/om-core/src/reconciler/eod.rs) does, for both |
| [Request replay](../crates/om-core/src/actor/commands/replay.rs) | Compare the original placement and report its current result | Decode private risk snapshots or submit another order |
| [History writer](../crates/om-core/src/history_sink/writer.rs) | Batch queued writes and report failures at flush | Block order execution or choose a storage backend |
| [Settling a modify](../crates/om-core/src/actor/commands/settle_modify.rs) | Telling a client whether a modify with a lost reply is over | Resend the modify, trust a list that lacks the order, or judge which order a fault is about |
| `reconciler/merge` | Applying broker orders and trades to the ledger | Read the broker or send orders |
| `reconciler/accepted` | Today's accepted position differences and the `clean_exit` flag | Trust a set after the flag has been cleared, or after an unclean exit |
| `actor/lock_state` | The idle and manual trading lock, restored at startup | Withdraw queued entries or write the row. The account thread does that |
| `market_data/contracts` | Contract sizes OM knows | Guess the others |
| `daemon` | Environment, Keychain, files and concrete adapters | Trading logic |

## Trace a placement

The service recovers the account at startup. For each placement, [order commands](../crates/om-core/src/actor/commands/orders.rs) check for a replay, then that the price is on a tick, before fetching positions, holdings and margins. The following steps trace the risk and execution libraries.

1. **Recover the account.** [Account recovery](../crates/om-risk/src/controls/recovery.rs) restores [orders](../crates/om-risk/src/execution/recovery.rs) and synchronises active Flatten sessions before enabling execution.
2. **Decide whether to queue.** [Admission](../crates/om-risk/src/execution/admission.rs) evaluates the [risk rules](../crates/om-risk/src/gate/rules.rs). An [admitted order](../crates/om-risk/src/execution/admitted.rs) binds approved terms to a saved order.
3. **Check again at dispatch.** [Rate limiting](../crates/om-risk/src/rate_limiter.rs) controls capacity; the executor counts a slot when each broker call returns. [Eligibility](../crates/om-risk/src/execution/revalidation.rs) checks the original constraints against current conditions. For example, a queued exit must still reduce exposure if another order has already filled.
4. **Call the adapter.** [Dispatch](../crates/om-risk/src/execution/dispatch.rs) persists `Submitting` first. [Outcome handling](../crates/om-risk/src/execution/outcomes.rs) records what is known after the call. A broker acknowledgement alone does not establish a fill.
5. **Investigate uncertainty.** Compare the [recovery matrix](RECOVERY-MATRIX.md) with the [execution invariants](EXECUTION-INVARIANTS.md) and their [regression tests](../crates/om-risk/tests/execution_invariants.rs).

## Where to make a change

| Change | Start with | Verify alongside |
| --- | --- | --- |
| Add an order state | [State transitions](../crates/om-domain/src/order.rs) | [Ledger orders](../crates/om-storage/src/ledger/orders.rs) and [schema](../crates/om-storage/src/migrations.rs) |
| Change broker behaviour | [Adapter contract](../crates/om-broker/src/adapter.rs) | [Broker contract tests](../crates/om-broker/tests/broker/main.rs) and [external references](THIRD-PARTY.md#reference) |
| Change a session or holiday | [Calendar](../config/holidays.toml) and [pre-market logic](../crates/om-broker/src/premarket.rs) or [market hours](../crates/om-broker/src/market_hours.rs) | [Pre-market contract](PREMARKET-CHECKS.md) |
| Add a risk rule | [Configuration](../crates/om-domain/src/config.rs), [defaults](../config/defaults.toml) and [rules](../crates/om-risk/src/gate/rules.rs) | Admission, queued rechecks and restart under changed policy |
| Modify an order attribute | [Modification terms](../crates/om-risk/src/execution/modification.rs) and [mutations](../crates/om-risk/src/execution/mutations.rs) | Saved terms, adapter request and reconciliation after a lost reply |
| Change how the desktop modifies an order | [Modify form](../desktop/src/components/panels/ModifyOrderForm.tsx), [native reservation](../desktop/src-tauri/src/modify_reservation.rs), [`settle_modify`](../crates/om-core/src/actor/commands/settle_modify.rs) and [`modify_order`](../crates/om-core/src/actor/commands/orders.rs) | [Desktop tests](../desktop/src/__tests__/orderBlotter.test.tsx), [terms](../crates/om-core/tests/account_behaviour/order_terms.rs), [news while preparing](../crates/om-core/tests/account_behaviour/modify_news.rs) and [settling](../crates/om-core/tests/account_behaviour/settle_modify.rs) tests, and the [client's duties](EXECUTION-INVARIANTS.md#duties-of-a-client-that-modifies-orders) |
| Change when a rate slot is counted | `count_broker_call` in the [executor](../crates/om-risk/src/execution/mod.rs) and the [queue](../crates/om-risk/src/rate_limiter.rs) | The slot tests in [execution_invariants.rs](../crates/om-risk/tests/execution_invariants.rs) and `ACT-11` |
| Change emergency behaviour | [Halt](../crates/om-risk/src/controls/halt.rs) and [Flatten](../crates/om-risk/src/controls/flatten.rs). Their shared inputs are in [controls](../crates/om-risk/src/controls/mod.rs) | Queued exits, partial fills and restarts in the [recovery matrix](RECOVERY-MATRIX.md) |
| Change placement fields | [IPC parameters](../crates/om-ipc/src/lib.rs) and [replay equality](../crates/om-core/src/actor/commands/replay.rs) | [Original, modified and conflicting requests](../crates/om-core/tests/account_behaviour/identity.rs) |
| Add a client command | [IPC contract](../crates/om-ipc/src/lib.rs) and [commands](../crates/om-core/src/actor/commands/mod.rs), or [off_thread](../crates/om-core/src/actor/off_thread.rs) if it is slow or waits for a person | `may_change_orders`, which decides exit 7, its sample in the [shared fixture](../crates/om-ipc/tests/lost_reply_fixture.rs), the [CLI](../crates/tt/src/commands.rs), and a [typed reply](../crates/om-ipc/src/replies.rs) when the command has a human view |
| Change a Doctor or Positions field | [Typed replies](../crates/om-ipc/src/replies.rs), which the service and `tt` both use | [Reply contents](../crates/om-core/tests/account_behaviour/replies.rs) and the [CLI tests](../crates/tt/tests/cli.rs) |
| Change prior-day settlement | [Settlement](../crates/om-core/src/actor/commands/prior_day.rs) and [`OrderDay`](../crates/om-core/src/reconciler/eod.rs) | [Broker-listed refusal](../crates/om-core/tests/account_behaviour/prior_day.rs) and the operator flow in [phase_1f_features.rs](../crates/om-core/tests/phase_1f_features.rs) |
| Add a broker | [Adapter contract](../crates/om-broker/src/adapter.rs), then [daemon assembly](../crates/om-core/src/daemon/mod.rs) | Nothing in `actor` or `reconciler` should need to change |
| Change reconciliation | [Cycle](../crates/om-core/src/reconciler/cycle.rs), [merge](../crates/om-core/src/reconciler/merge.rs), or [accepted differences](../crates/om-core/src/reconciler/accepted.rs) | [Recovery matrix](RECOVERY-MATRIX.md) and [account tests](../crates/om-core/tests/account_behaviour.rs) |
| Add repeated work to an account | [Schedule](../crates/om-core/src/actor/schedule.rs) and [runtime](../crates/om-core/src/actor/runtime.rs) | Give it its own timer, back off on failure, and give way to a waiting Halt |
| Add a contract size | [Contracts](../crates/om-core/src/market_data/contracts.rs) | P&L, margin and risk tests for that contract |
| Change candles or stored ticks | [Candles](../crates/om-core/src/market_data/candles.rs) | `is_complete` for every kind of gap |
| Add a daemon setting | [Settings](../crates/om-core/src/daemon/settings.rs) | [Settings table](DEVELOPMENT.md#5-running-the-service) |
| Change simulated fills | [Matching](../crates/om-risk/src/paper/matching.rs), [accounting](../crates/om-risk/src/paper/accounting.rs) and [charges](../config/charges.toml) | [Persistence](../crates/om-risk/src/paper/persistence.rs) and [latency tests](../crates/om-risk/tests/perf_nfr.rs) |

## Keeping the map current

[Interactive visual blueprint](https://puneetvyas.github.io/OM/design-visual.html) · [Offline HTML](design-visual.html)

After changing the requirements, the decisions or a requirement ID in the code, run these from the root (pass `--check` to verify without rewriting).

- `python3 scripts/blueprint_index.py` rewrites the table in the blueprint, and nothing else in it. A new decision names its phase in its title, such as `(Phase 1D)`.
- `python3 scripts/traceability.py` rewrites [TRACEABILITY.md](TRACEABILITY.md).

Update the blueprint's diagrams and explanations by hand when behaviour changes.

When a feature lands, update its [status](IMPLEMENTATION-STATUS.md), relevant contract and regression tests together. Record architectural choices in [decisions](DECISIONS.md). For a milestone, compare the arrows above with the crate manifests and run the [checks](DEVELOPMENT.md). Progress is stated only in [Implementation status](IMPLEMENTATION-STATUS.md), and measured figures only in dated [review records](history/README.md) and the blueprint's current-phase cards.
