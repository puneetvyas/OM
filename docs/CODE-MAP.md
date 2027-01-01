# OM code map

[Home](../README.md) · [Design](DESIGN.md) · [Decisions](DECISIONS.md) · [Verification](DEVELOPMENT.md)

The [workspace manifest](../Cargo.toml) lists the libraries built on this branch. The [design document](DESIGN.md) also describes future applications and services. Use the [capability matrix](IMPLEMENTATION-STATUS.md) to check which pieces are available.

## Crate boundaries

Each arrow points from a crate to a direct workspace dependency. Follow the crate links below to see what each library exports.

```mermaid
flowchart LR
    B[om-broker] --> S[om-storage]
    B --> D[om-domain]
    S --> D
```

| Library | Owns | Starting points |
| --- | --- | --- |
| [om-domain](../crates/om-domain/src/lib.rs) | Values and rules independent of external I/O | [Money](../crates/om-domain/src/money.rs), [order transitions](../crates/om-domain/src/order.rs), [tags](../crates/om-domain/src/tag.rs), [matching](../crates/om-domain/src/reconcile.rs) |
| [om-storage](../crates/om-storage/src/lib.rs) | Persistence and audit integrity | [Ledger transactions](../crates/om-storage/src/ledger.rs), [schema migrations](../crates/om-storage/src/migrations.rs), [audit chain](../crates/om-storage/src/audit.rs), [Keychain](../crates/om-storage/src/keychain.rs) |
| [om-broker](../crates/om-broker/src/lib.rs) | Broker contracts, data and session checks | [Adapter contract](../crates/om-broker/src/adapter.rs), [Kite Connect](../crates/om-broker/src/kite_connect.rs), [Kite CLI](../crates/om-broker/src/kite_cli.rs), [sessions](../crates/om-broker/src/session.rs) |

## Trace an uncertain order

1. Read the [order model](../crates/om-domain/src/order.rs) to see which transitions are legal and how a pending change is represented.
2. Follow the [ledger](../crates/om-storage/src/ledger.rs) to see how the order and its history survive a restart. The [audit module](../crates/om-storage/src/audit.rs) checks the integrity of that history.
3. Compare the [broker contract](../crates/om-broker/src/adapter.rs) with the [Kite Connect](../crates/om-broker/src/kite_connect.rs) and [CLI](../crates/om-broker/src/kite_cli.rs) implementations.
4. Inspect [tag generation](../crates/om-domain/src/tag.rs) and the [reconciliation matcher](../crates/om-domain/src/reconcile.rs). The caller must decide what to do with ambiguous evidence. The planned service will coordinate this workflow.

## Where to make a change

| Change | Start with | Verify alongside |
| --- | --- | --- |
| Add an order state | [State transitions](../crates/om-domain/src/order.rs) | [Ledger representation](../crates/om-storage/src/ledger.rs) and [schema](../crates/om-storage/src/migrations.rs) |
| Change broker behaviour | [Adapter contract](../crates/om-broker/src/adapter.rs) | [Broker contract tests](../crates/om-broker/tests/phase_1b_review.rs) and [external references](../README.md#nse-and-kite-resources) |
| Change a session or holiday | [Calendar](../config/holidays.toml) and [pre-market logic](../crates/om-broker/src/premarket.rs) | [Pre-market contract](PREMARKET-CHECKS.md) |

## Keeping the map current

When a feature lands, update its [status](IMPLEMENTATION-STATUS.md), relevant contract and regression tests together. Record architectural choices in [decisions](DECISIONS.md). For a milestone, check the README links on the target branch, compare the arrows above with the crate manifests and run the [verification checklist](DEVELOPMENT.md). Keep measured timings and test counts in dated [review records](reviews/) so the landing page stays useful between releases.
