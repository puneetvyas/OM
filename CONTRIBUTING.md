# Contributing

Thank you for looking at OM. It will send orders for real money one day, so a small, well-tested change is worth more here than a large one.

**Licence:** OM is licensed under the [Apache License, Version 2.0](LICENSE). Under Section 5 of the Apache-2.0 licence, any contribution you intentionally submit for inclusion in OM is licensed under the same terms. Questions, bug reports, reviews, and pull requests are welcome.

## Read in this order

1. [README](README.md), and run the demo.
2. [Architecture in ten minutes](docs/ARCHITECTURE.md). It ends with a glossary.
3. [Code map](docs/CODE-MAP.md): where things are, and where to make a change.
4. If your change touches orders: [execution invariants](docs/EXECUTION-INVARIANTS.md) and the [recovery matrix](docs/RECOVERY-MATRIX.md).

## Make a change

1. Create a branch from `main`.
2. For a defect, write the failing test first. Name it after the behaviour, such as `a_late_cancel_does_not_undo_a_fill`.
3. Keep to the rules in [AGENTS.md](AGENTS.md#rules). They apply to people too.
4. Update the documents that describe the behaviour in the same pull request. If you change the specification, the decisions or a requirement ID in the code, run `python3 scripts/blueprint_index.py` and `python3 scripts/traceability.py`.
5. Run the [required checks](docs/DEVELOPMENT.md#2-standard-verification-commands). CI runs them again.
6. Open a pull request and fill in the template. Report failures and skipped tests as they are.

Record a choice that is hard to reverse as a new decision in [DECISIONS.md](docs/DECISIONS.md), with the alternative you rejected.

## Three rules with no exceptions

- Never put credentials, account numbers, ledger files or real orders in code, tests, issues or pull requests.
- Never contact a live broker from a test, and never run `kite` with `--confirm`.
- Never use floats for money.

## Good first changes

Each is small and does not touch the order path.

| Change | Where to start |
| --- | --- |
| Name the requirement in tests that already cover it. [TRACEABILITY.md](docs/TRACEABILITY.md) shows the gaps | `crates/*/tests` |
| Add more shares to the demo | `config/demo-instruments.csv` |
| Report what fails on Linux. CI runs the tests there without blocking | `crates/om-storage/src/keychain.rs` |
| Confirm the 2027 MCX and currency holidays once the exchanges publish them (`L-5`) | `config/holidays.toml` |
| Add contract sizes for more commodities, with a source for each | `crates/om-core/src/market_data/contracts.rs` |
| Pass real instrument differences to the pre-market check, which now receives none | `crates/om-core/src/actor/commands/account.rs` |

Larger open work is in the [Phase 1D open items](docs/history/phase-1d-review.md#5-open-items).

## Conduct and security

Everyone follows the [code of conduct](CODE_OF_CONDUCT.md). Report security problems privately, as [SECURITY.md](SECURITY.md) explains.
