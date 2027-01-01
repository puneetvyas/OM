# OM code map

[Home](../README.md) · [Design](DESIGN.md) · [Decisions](DECISIONS.md) · [Verification](DEVELOPMENT.md)

The [workspace manifest](../Cargo.toml) lists the libraries built on this branch. The [design document](DESIGN.md) also describes future applications and services. Use the [capability matrix](IMPLEMENTATION-STATUS.md) to check which pieces are available.

## Crate boundaries

Each arrow points from a crate to a direct workspace dependency. Follow the crate links below to see what each library exports.

```mermaid
flowchart LR
    TT[tt] --> C[om-core]
    TT --> D[om-domain]
    C --> R[om-risk]
    C --> B[om-broker]
    C --> S[om-storage]
    C --> MH[om-market-history]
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
    MH --> D
```

| Library / Binary | Owns | Starting points |
| --- | --- | --- |
| [om-domain](../crates/om-domain/src/lib.rs) | Values and rules independent of external I/O | [Money](../crates/om-domain/src/money.rs), [order transitions](../crates/om-domain/src/order.rs), [tags](../crates/om-domain/src/tag.rs), [matching](../crates/om-domain/src/reconcile.rs) |
| [om-storage](../crates/om-storage/src/lib.rs) | Transactional persistence and audit integrity | [Ledger core](../crates/om-storage/src/ledger/mod.rs), [orders](../crates/om-storage/src/ledger/orders.rs), [fills](../crates/om-storage/src/ledger/fills.rs), [state blobs](../crates/om-storage/src/ledger/state_blobs.rs), [schema migrations](../crates/om-storage/src/migrations.rs), [audit chain](../crates/om-storage/src/audit.rs), [Keychain](../crates/om-storage/src/keychain.rs) |
| [om-market-history](../crates/om-market-history/src/lib.rs) | Analytical market-history storage contract (`ADR-23`) | [Store contract](../crates/om-market-history/src/store.rs), [in-memory adapter](../crates/om-market-history/src/memory.rs), [contract tests](../crates/om-market-history/src/contract_tests.rs) |
| [om-market-history-duckdb](../crates/om-market-history-duckdb/src/lib.rs) | Optional durable DuckDB + partitioned ZSTD Parquet adapter (`ADR-23`, excluded from default dev builds) | [DuckDB store](../crates/om-market-history-duckdb/src/lib.rs), [contract & Parquet tests](../crates/om-market-history-duckdb/tests/contract.rs) |
| [om-broker](../crates/om-broker/src/lib.rs) | Broker contracts, data and session checks | [Adapter contract](../crates/om-broker/src/adapter.rs), [Kite Connect](../crates/om-broker/src/kite_connect.rs), [Kite CLI](../crates/om-broker/src/kite_cli.rs), [sessions](../crates/om-broker/src/session.rs) |
| [om-risk](../crates/om-risk/src/lib.rs) | Risk policy, order execution, emergency controls and simulation | [Gate](../crates/om-risk/src/gate/), [executor](../crates/om-risk/src/execution/), [controls](../crates/om-risk/src/controls/), [Paper](../crates/om-risk/src/paper/) |
| [om-core](../crates/om-core/src/lib.rs) | Headless daemon, exclusive lock, `0600` Unix IPC server, modular blocking per-account actors (`AccountRuntime`), WS-buffer-first reconciler, live WS market hub + 1m candles, off-path history sink | [IPC](../crates/om-core/src/ipc.rs), [lock](../crates/om-core/src/lock.rs), [actor runtime](../crates/om-core/src/actor/), [reconciler](../crates/om-core/src/reconciler.rs), [market hub](../crates/om-core/src/market_hub.rs), [off-path sink](../crates/om-core/src/history_sink.rs), [server](../crates/om-core/src/server.rs) |
| [tt](../crates/tt/src/lib.rs) | Thin companion CLI binary (`CLI-1..8`, preview-first, Paper-by-default, `--json`, exit codes `0..7`) | [CLI router & renderer](../crates/tt/src/lib.rs), [CLI tests](../crates/tt/tests/phase_1d_cli.rs) |

## Trace a placement

1. **Recover the account.** [Account recovery](../crates/om-risk/src/controls/recovery.rs) restores [orders](../crates/om-risk/src/execution/recovery.rs) and synchronises active Flatten sessions before enabling execution.
2. **Decide whether to queue.** [Admission](../crates/om-risk/src/execution/admission.rs) evaluates the [risk rules](../crates/om-risk/src/gate/rules.rs). An [admitted order](../crates/om-risk/src/execution/admitted.rs) binds approved terms to a saved order.
3. **Check again at dispatch.** [Rate limiting](../crates/om-risk/src/rate_limiter.rs) controls capacity. [Eligibility](../crates/om-risk/src/execution/revalidation.rs) checks the original constraints against current conditions. For example, a queued exit must still reduce exposure if another order has already filled.
4. **Call the adapter.** [Dispatch](../crates/om-risk/src/execution/dispatch.rs) persists `Submitting` first. [Outcome handling](../crates/om-risk/src/execution/outcomes.rs) records what is known after the call. A broker acknowledgement alone does not establish a fill.
5. **Investigate uncertainty.** Compare the [recovery matrix](RECOVERY-MATRIX.md) with the [execution invariants](EXECUTION-INVARIANTS.md) and their [regression tests](../crates/om-risk/tests/execution_invariants.rs).

## Where to make a change

| Change | Start with | Verify alongside |
| --- | --- | --- |
| Add an order state | [State transitions](../crates/om-domain/src/order.rs) | [Ledger orders](../crates/om-storage/src/ledger/orders.rs) and [schema](../crates/om-storage/src/migrations.rs) |
| Change broker behaviour | [Adapter contract](../crates/om-broker/src/adapter.rs) | [Broker contract tests](../crates/om-broker/tests/phase_1b_review.rs) and [external references](../README.md#nse-and-kite-resources) |
| Change a session or holiday | [Calendar](../config/holidays.toml) and [pre-market logic](../crates/om-broker/src/premarket.rs) | [Pre-market contract](PREMARKET-CHECKS.md) |
| Add a risk rule | [Configuration](../crates/om-domain/src/config.rs), [defaults](../config/defaults.toml) and [rules](../crates/om-risk/src/gate/rules.rs) | Admission, queued rechecks and restart under changed policy |
| Modify an order attribute | [Modification terms](../crates/om-risk/src/execution/modification.rs) and [mutations](../crates/om-risk/src/execution/mutations.rs) | Saved terms, adapter request and reconciliation after a lost reply |
| Change emergency behaviour | [Halt](../crates/om-risk/src/controls/halt.rs) and [Flatten](../crates/om-risk/src/controls/flatten.rs) | Queued exits, partial fills and restarts in the [recovery matrix](RECOVERY-MATRIX.md) |
| Change simulated fills | [Matching](../crates/om-risk/src/paper/matching.rs), [accounting](../crates/om-risk/src/paper/accounting.rs) and [charges](../config/charges.toml) | [Persistence](../crates/om-risk/src/paper/persistence.rs) and [latency tests](../crates/om-risk/tests/perf_nfr.rs) |

## Keeping the map current

When a feature lands, update its [status](IMPLEMENTATION-STATUS.md), relevant contract and regression tests together. Record architectural choices in [decisions](DECISIONS.md). For a milestone, check the README links on the target branch, compare the arrows above with the crate manifests and run the [verification checklist](DEVELOPMENT.md). Keep measured timings and test counts in dated [review records](reviews/) so the landing page stays useful between releases.
