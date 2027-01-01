# January 2027: readiness review

- **Date:** 1 January 2027
- **Covers:** documents, auditability, readiness to open the code, and feedback from a new team member
- **Starting point:** commit `d305082`

Finding numbers are those of the new team member's feedback: `B` is openness, `C` structure, `D` documents, `T` tests. Findings from the audit have no number.

## Fixed

| Finding | Change |
| --- | --- |
| B2, B6 No automatic checks | CI (`.github/workflows/ci.yml`, later removed) for format, lint, tests, DuckDB, documents, dependencies and secrets. Linux and latency run for information |
| B3, B4 No guidance for contributors or security reports | [CONTRIBUTING.md](../../CONTRIBUTING.md), [SECURITY.md](../../SECURITY.md), [CODE_OF_CONDUCT.md](../../CODE_OF_CONDUCT.md), issue and pull request templates |
| B5, B8 No fixed toolchain or crate details | [rust-toolchain.toml](../../rust-toolchain.toml), `rust-version`, descriptions, `publish = false` |
| B7 A real-looking name in test data | Replaced with `test-account` |
| C1 `tt` depended on the whole service | New crate `om-ipc` ([ADR-28](../DECISIONS.md)) |
| C3 Kite's status words in the domain | `BrokerOrderStatus`; parsing moved to `kite_rows.rs` |
| C4 Trading mode worked out from the adapter's name | `BrokerAdapterKind::trading_mode` |
| C6 Adapters reached into SQLite | Instrument queries moved into `om-storage`, and the raw connection is available only to tests |
| C8 (tests only), C9, C10, C11 Very large files | Order tests, `om-broker`, pre-market checks and `tt` split by responsibility |
| D1 The table generator produced another format than the page used | It now writes the page's own format. It reproduced all 165 existing rows exactly before anything was regenerated |
| D2, D3, D4 Settings that did nothing | Ten removed, the others connected, and unknown keys refused. A test fails if a key is not read anywhere, and four of the newly connected behaviours are tested directly |
| D5, D6 Progress stated in many places; a long README | Progress is only in [IMPLEMENTATION-STATUS.md](../IMPLEMENTATION-STATUS.md). The README is short and starts with a demo that needs no account |
| D7, T1, T2 Review codes in comments, tests and file names | Removed. [Old and new test names](test-names.md) |
| D8 Archive mixed with current documents | This folder, with a notice |
| D9, D10 (overviews only) No glossary or crate overviews | [ARCHITECTURE.md](../ARCHITECTURE.md), and an overview at the top of `om-domain`, `om-storage` and `om-broker` |
| T7 Timing tests in the normal suite | Run on request, one at a time |
| T8 The `kite` test passed silently without the tool | Runs on request and then requires the tool |
| T9 No random-input tests | Order lifecycle and feed decoder |
| SQLite had a known vulnerability (RUSTSEC-2026-0459) | Updated |
| Documents said Phase 1D was not merged, that the idle lock was built, and that every key was in the Keychain | Corrected |
| No way to follow a requirement to the code | [TRACEABILITY.md](../TRACEABILITY.md), generated and checked in CI |

## Review of these changes

A second reviewer examined the changes before they were committed and asked for five corrections. All five were confirmed and fixed, and each code change has a test.

| Finding | Change |
| --- | --- |
| P1: duplicate protection missed an old draft sent a moment ago, and could be crowded out by unsent orders | `Ledger::submissions_since` selects by the time an order was sent. Nothing limits the number of rows |
| P1: a demo command could reach the real service through an inherited `OM_SOCKET` or `--socket` | Folder and socket are resolved together. Demo mode refuses any other socket, in `tt` and in the service |
| P2: misspelled risk settings were ignored, and a misspelled exchange widened a restricted window to all exchanges | Unknown keys are refused in every section |
| P2: very large times could stop the account's thread | Every time must be between one second and one day |
| P3: the README lost its NSE and forum links | Restored |

Their note that the benchmark does not cover the duplicate lookup led to one more fix. The old lookup took about 12 ms with 20,000 orders and 130 ms with 200,000, more than the whole 50 ms allowance. Migration 004 adds two indexes, and a test with 200,000 orders keeps that lookup and the daily count fast.

A third reviewer then approved the changes and suggested seven small ones.

| Suggestion | Outcome |
| --- | --- |
| Old counts in the blueprint's table footer and filter buttons | Fixed. The page counts its own rows, and the generator stops if the page names an old range of decisions |
| A feed test could hang where local connections stall | Fixed. Every step fails after five seconds |
| `tt` did not trim `OM_ACCOUNT_ID`, unlike the service | Fixed. Both use the same function |
| The demo market closed at midnight | Fixed. It stays open for a week |
| CI would pass if a renamed test no longer matched its filter | Fixed by checking that both tests ran. `--exact` would not have helped, because it also succeeds when nothing matches |
| Run the latency tests with `--test-threads=1` | Not needed. They already take turns through a lock |
| Licence | Still waiting for the owner (B1) |

## Not done, with the reason

| Finding | Reason |
| --- | --- |
| B1 Licence and permitted use | Waiting for the owner's decision. [ADR-05](../DECISIONS.md) and the README are unchanged |
| C5, C7, T5 Preparing for other brokers | Worth doing only if a second broker is planned. Without one, the right abstraction is a guess |
| C2, C12 to C15, T3, T4, T6, splitting `Order::apply` | They move code on the order path or rework its tests. Each belongs in its own pull request, where it can be reviewed alone |
| The rest of D10: a comment on every public item | Better added crate by crate, as each public surface is settled |
| `chrono` is unmaintained (RUSTSEC-2026-0543) | No known vulnerability and no fixed version. Accepted in [deny.toml](../../deny.toml) with this reason |
| Requirements without a test that names them | Listed in the traceability table. Several are tested without naming the ID |

## History and privacy

Every commit was searched with patterns for keys, tokens and passwords. Only invented test values were found. `gitleaks` 8.30.1 then scanned all 37 commits and the new files and found nothing in OM's own files. No scan can prove that nothing was missed.

Commit details contain a personal email address and a computer name. The repository is already public, so rewriting history would break every copy and tag without reliably removing them. The recommendation is to leave history as it is and use a GitHub no-reply address from now on.

## Results

| Check | Result |
| --- | --- |
| Default tests | 203 passed, 0 failed, after both reviews |
| DuckDB tests | 2 passed |
| On request: `kite` dry run, sign-in and clock, socket round trip | 3 passed |
| On request: Keychain | **Not run.** It writes to the user's login Keychain |
| Format, lint, rustdoc, links, generated tables | Clean |
| `cargo deny` | Advisories, licences, bans and sources pass, with the one exception above |
| CI workflow | Syntax checked. **It has not run yet** |
| Demo in the README | Every command run as written |

Latency in a release build, three runs of 200 orders, nothing else running on the machine:

| Measure | Median | p99 | Limit |
| --- | --- | --- | --- |
| Confirmation to broker call (`NFR-2`) | 15.0 to 16.0 ms | 16.7 to 22.0 ms | 50 ms |
| The same, to the saved answer | 22.2 to 24.0 ms | 26.8 to 40.3 ms | none |

Halting 50 open orders took 14.0 to 21.1 ms over five runs. Applying 3,000 ticks with 1,000 open positions took 0.33 to 0.39 ms (`NFR-3`). Nearly all of the order time is two durable disk writes, so a busy disk changes it a lot: earlier runs alongside other work gave 40 to 52 ms. Reading the broker over HTTPS, which comes before each live order, is not included.
