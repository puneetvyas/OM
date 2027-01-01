# Guide for coding agents

OM sends orders for real money once live mode is enabled. Prefer refusing an order to guessing.

## Read first

1. [docs/CODE-MAP.md](docs/CODE-MAP.md): where things are and where to make a change.
2. [docs/EXECUTION-INVARIANTS.md](docs/EXECUTION-INVARIANTS.md): rules that must hold, and the duties of any caller of `om-risk`.
3. [docs/RECOVERY-MATRIX.md](docs/RECOVERY-MATRIX.md): what a restart does to each saved state.
4. [docs/IMPLEMENTATION-STATUS.md](docs/IMPLEMENTATION-STATUS.md): what exists. [docs/DESIGN.md](docs/DESIGN.md) and the [interactive visual blueprint](https://puneetvyas.github.io/OM/design-visual.html) ([offline source](docs/design-visual.html)) also describe planned parts.

New here? [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) is the short overview, with a glossary.

## Rules

- Send, modify and cancel orders only through `AccountExecutor`. Never call a `BrokerAdapter` mutation directly outside `om-risk` and adapter tests.
- Save `Submitting` before calling the broker. Never resend an order whose reply was lost.
- Use `Decimal`, `Money` and `Price` for money. Never use floats.
- Store UTC; convert to IST only for display and exchange rules. Measure elapsed time with a monotonic clock.
- Keep Zerodha-specific behaviour in `om-broker`.
- Dependencies point one way: `om-core` → `om-risk` → `om-broker` → `om-storage` → `om-domain`. Clients such as `tt` depend on `om-ipc`, never on `om-core`.
- Above `om-broker`, use `BrokerOrderStatus`. Kite's own status words stay in `kite_rows.rs`.
- In `om-core`, name a concrete broker adapter only in `src/daemon/`. Everything else uses the `BrokerAdapter` trait.
- Only an account's own thread writes its ledger. Check `halt_waiting` between broker reads in any new long step.
- An unknown price, margin, contract size or instrument is a refusal, never a default number.
- `om-risk` is synchronous. Run it on a dedicated blocking thread, never on an async worker.
- Every key in `config/defaults.toml` must have an effect. Unknown keys are an error.
- Explain each `unsafe` block with a `// SAFETY:` comment; the lint requires it.
- Never log or commit credentials, tokens or ledger files.
- Never run `kite` with `--confirm`, and never contact a live broker from a test.

## Making a change

- Reproduce a defect with a failing test first, and keep the test. Name it after the behaviour, not the review.
- To change an invariant, update its document and ADR before the code.
- Update the status page, the affected contract and the tests together. Leave `docs/history/` alone, except to add a record.
- After changing the specification, the decisions or a requirement ID in the code, run `python3 scripts/blueprint_index.py` and `python3 scripts/traceability.py`.
- Run the [required checks](docs/DEVELOPMENT.md#2-standard-verification-commands). Report failures and skipped tests as they are.
