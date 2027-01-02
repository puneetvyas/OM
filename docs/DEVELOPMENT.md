# OM — Developer & Verification Guide

[Home](../README.md) · [Interactive visual blueprint](https://puneetvyas.github.io/OM/design-visual.html) · [Code map](CODE-MAP.md) · [Implementation status](IMPLEMENTATION-STATUS.md)

Operational reference for building, linting, testing, and verifying the OM Rust workspace.

---

## 1. Prerequisites

- **Rust** `1.100` or newer, with `rustfmt` and `clippy`. [rust-toolchain.toml](../rust-toolchain.toml) selects the pinned version, if you have `rustup`
- **macOS.** It is the only supported platform: credentials are kept in its Keychain
- **`/usr/bin/curl`**, which comes with macOS
- **Python 3**, for the document scripts
- **Zerodha's `kite` tool** (`0.2.8` or newer), only for one release check

---

## 2. Standard Verification Commands

Run these before each commit.

```sh
# 1. Format
cargo fmt --all -- --check

# 2. Lint
cargo clippy --all-targets --locked --offline -- -D warnings

# 3. Tests
cargo test --locked --offline

# 4. Documentation
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --locked --offline
python3 scripts/blueprint_index.py --check
python3 scripts/traceability.py --check
python3 scripts/check_links.py
```

The desktop shell is excluded from that workspace (`ADR-23`, `ADR-28`). Run its checks from the repository root as well. `cargo test` here includes the garbled-reply order test, which must use a socket path shorter than macOS `SUN_LEN` (104 bytes):

```sh
cargo fmt --manifest-path desktop/src-tauri/Cargo.toml -- --check
cargo clippy --manifest-path desktop/src-tauri/Cargo.toml --all-targets --locked --offline -- -D warnings
cargo test --manifest-path desktop/src-tauri/Cargo.toml --locked --offline --lib

cd desktop
npm run typecheck
npm test
```

If you change the market-history contract, also check the optional DuckDB store. It is outside the default build because its C++ code takes minutes to compile (`ADR-23`):

```sh
cargo clippy -p om-market-history-duckdb --all-targets --locked --offline -- -D warnings
cargo test -p om-market-history-duckdb --locked --offline
cargo check -p om-core --features duckdb-history --locked --offline
```

*(Omit `--offline` if dependencies are not yet cached in `~/.cargo`.)*

---

## 3. Where the tests are

| Location | What it covers |
| --- | --- |
| `om-domain` unit tests | Money, the order lifecycle, client tags, risk settings, matching lost orders |
| [`om-domain/tests/order_properties.rs`](../crates/om-domain/tests/order_properties.rs) | Random event sequences never break the order lifecycle |
| `om-storage` unit tests, [`tests/migrations.rs`](../crates/om-storage/tests/migrations.rs) | Ledger transactions, audit chain and anchor, Keychain redaction, schema upgrades |
| [`om-broker/tests/broker/`](../crates/om-broker/tests/broker/main.rs) | Orders, sessions, instruments, market data, Kite CLI and pre-market checks, against Zerodha's documented replies |
| [`om-broker/tests/feed_properties.rs`](../crates/om-broker/tests/feed_properties.rs) | Random bytes never crash the feed decoder |
| [`om-risk/tests/execution_invariants.rs`](../crates/om-risk/tests/execution_invariants.rs) | The rules in [EXECUTION-INVARIANTS.md](EXECUTION-INVARIANTS.md) |
| [`om-risk/tests/risk/`](../crates/om-risk/tests/risk/main.rs) | Risk rules, execution, Halt and Flatten, paper trading |
| [`om-ipc/tests/lost_reply_fixture.rs`](../crates/om-ipc/tests/lost_reply_fixture.rs), [`lostReply.test.ts`](../desktop/src/__tests__/lostReply.test.ts) | Rust and the desktop agree on which commands may have changed an order when the reply is lost |
| [`orderBlotter.test.tsx`](../desktop/src/__tests__/orderBlotter.test.tsx) | The desktop's order list and Modify form: what is shown, what is sent, and that an unanswered modify is sent once |
| [`modify_reservation.rs`](../desktop/src-tauri/src/modify_reservation.rs) (`desktop/src-tauri` crate) | Competing confirms from two windows or copies of the app, a crash while sending, and who may release a reservation |
| `om-risk` doctests | Other crates cannot reach the queue. These tests pass by failing to compile |
| [`om-core/tests/daemon.rs`](../crates/om-core/tests/daemon.rs) | Socket permissions and messages, startup, history writer |
| [`om-core/tests/account_safety.rs`](../crates/om-core/tests/account_safety.rs), [`account_behaviour.rs`](../crates/om-core/tests/account_behaviour.rs) | One account under slow, failing and contradictory broker replies, broker news that arrives while a modify is prepared, and settling a modify with a lost reply |
| [`om-core/tests/phase_1f_features.rs`](../crates/om-core/tests/phase_1f_features.rs) | Prior-day order resolution, durable accepted diffs (`clean_exit`), `SEC-2` lock/device-auth, `SEC-3` encrypted backup/restore, non-blocking OAuth & feed supervision |
| [`om-core/tests/acceptance_drills.rs`](../crates/om-core/tests/acceptance_drills.rs), [`soak_harness.rs`](../crates/om-core/tests/soak_harness.rs) | `ACT-1..5` & `ACT-7..12` drills, 10-day clock-advancing soak, sustained 3,000-instrument `NFR-3` check |
| [`om-core/tests/settings.rs`](../crates/om-core/tests/settings.rs) | Every key in `defaults.toml` is read, and the safety thresholds take effect |
| [`tt/tests/cli.rs`](../crates/tt/tests/cli.rs) | The command line from end to end, with exit codes |
| `om-market-history` contract tests | Run against both the in-memory and the DuckDB store |

[`om-core/tests/support`](../crates/om-core/tests/support/mod.rs) runs an account against a Paper broker whose delays and faults the test controls. Start there for a new service test. Older review records use [earlier test names](history/test-names.md).

### Tests that run only on request

| Test | Why it is separate | Command |
| --- | --- | --- |
| Latency (`NFR-2`, `NFR-3`) | Needs an idle machine and a release build | `cargo test --release --locked -p om-risk --test perf_nfr -- --ignored --nocapture` |
| Full-session feed endurance (`NFR-3`) | 3,000 instruments x 2,250 waves (6.75M ticks, 375 simulated minutes = full 6.25h session, `<= 64 MiB` RSS delta; override via `OM_NFR3_WAVES`) | `cargo test --release --locked -p om-core --test soak_harness -- --ignored nfr3_full_session --nocapture` |
| Sign-in callback, clock and `curl` | Opens local network sockets | `cargo test -p om-broker -- --ignored real_loopback_oauth` |
| Socket round trip | Opens a Unix socket | `cargo test -p om-core -- --ignored real_unix_domain_socket` |
| `kite` contract | Needs Zerodha's tool. Dry run only, nothing is sent | `cargo test -p om-broker -- --ignored kite_cli_contract` |
| Keychain | Writes to your login Keychain, then deletes the entry | `cargo test -p om-storage -- --ignored macos_native_keychain` |

Run all of them before a release. The latency figures depend on the disk, because each order is saved twice before it is sent. The latency tests take turns by themselves, but nothing else should use the disk while they run.

---

## 4. Phase 1D Consumer Contracts

Rules `om-core` follows, and any other caller of these libraries must follow too:

- **Market freshness (`StalenessTracker`):** Always call `record_tick_mono` / `record_heartbeat_mono` paired with the default dual-clock methods `freshness(tok, utc, mono)`, `is_stale(tok, utc, mono)`, `stale_tokens(utc, mono)`, and `is_feed_healthy(utc, mono)`. Never use `*_utc_replay` in live daemon paths.
- **OAuth login (`KiteSessionManager` + `OAuthCallbackListener`):** Always call `generate_oauth_state()`, `build_login_url_with_state(&state)`, and `wait_for_request_token_with_state(timeout, Some(&state))`, and configure `expected_user_id` before the first sign-in.
- **Kite CLI fallback (`KiteCliAdapter`):** Always configure `.with_expected_user_id(...)` and `.with_policy_recorder(...)`, and re-run the `kite` contract test after any `kite` CLI binary upgrade.
- **Execution, Risk Gate & Stop Controls (`om-risk`):** Create one `AccountExecutor` per `(account_id, TradingMode)` (which owns the broker handle and the rate queue), implement `ExecutionStateProvider` for authoritative portfolio/market reads, submit all mutations exclusively via `AccountExecutor::submit(ExecutionCommand::{Place, ConfirmWarningDraft, Replace, Cancel})` and drain with `AccountExecutor::dispatch_ready(...)`, handling every event in the returned `DispatchBatch` before its `interruption`. Call `recover_account` for each new executor; it returns `RecoveryRequired` for orders until then. Run each account on its own blocking thread or actor, never on an async worker. The full caller duties are in [EXECUTION-INVARIANTS.md](EXECUTION-INVARIANTS.md#duties-of-the-caller). Feed every `Order::apply` result through `classify_fsm_auto_halt` (catching both `AnomalyRequireHalt` and `TransitionError::InvalidFillQuantity`), trigger `HaltController::trigger_halt` whenever `RiskEvaluationResult::trigger_auto_halt` is `true`, and drive Flatten exclusively through `FlattenSession::{initiate, refresh_barriers, submit_ready_legs, apply_execution_events, reconcile_positions}` (sealing `Completed` only after verified flat positions).

---

## 5. Running the Service

See the [README](../README.md#try-it-in-five-minutes) for a first session. Settings are environment variables, read in `crates/om-core/src/daemon/settings.rs`:

| Variable | Default | Meaning |
| --- | --- | --- |
| `OM_DEMO` | off | `1` uses 20 sample instruments with invented prices, `~/.om-demo`, a published audit key and no Keychain. NSE counts as open all day. Cannot be combined with `OM_HOME`, or with any other socket. Also read by `tt` |
| `OM_HOME` | `~/.om` | Folder for the ledger, audit anchor, Paper book and history. Also read by `tt` |
| `OM_SOCKET` | `$OM_HOME/core.sock` | Local socket. Also read by `tt` |
| `OM_ACCOUNT_ID` | `PAPER-DEFAULT` | Account. Letters, digits, `-` and `_`. Also read by `tt` |
| `OM_INSTRUMENTS_CSV` | `$OM_HOME/instruments.csv` if present | Zerodha instrument list. Without one, the last saved list is used |
| `OM_PAPER_SEED_QUOTES` | none | Fixed prices for offline use, such as `NSE:INFY=1500.00`. Never stored as history |
| `OM_DEV_IN_MEMORY_HISTORY` | off | `1` accepts losing market history at exit. Otherwise build with `--features duckdb-history` |
| `OM_KITE_CALLBACK_PORT` | `8787` | Fixed registered loopback OAuth redirect port (`http://127.0.0.1:<port>/callback`) for `tt session login` |
| `OM_KITE_API_KEY`, `OM_KITE_API_SECRET` | none | Used only by `om-core --store-kite-credentials [--mode paper\|live]` to write app credentials into macOS Keychain (never passed as CLI flags) |
| `OM_AUDIT_HMAC_KEY` | from the Keychain | Overrides the audit key, for development without a Keychain |

### Offline `om-core` maintenance commands

Keychain access stays strictly inside `om-core` (`ADR-28`):

- **Store Kite app credentials in Keychain:** `OM_KITE_API_KEY=... OM_KITE_API_SECRET=... om-core --store-kite-credentials [--mode paper|live]`
- **Restore an encrypted backup (`SEC-3`, daemon stopped):** `om-core --restore /path/to/backup.ombackup [--restore-dir <dir>] [--force]` (acquires the OM home lock, verifies SQLite + HMAC audit chain, restores any bundled Paper snapshot, halts all accounts, and promotes `RiskCheck`/`Submitting` orders to `Unknown`)

To trade on paper with the full instrument list, save Zerodha's [public list](https://kite.trade/docs/connect/v3/market-quotes/) as `~/.om/instruments.csv`, then start the service with fixed prices:

```sh
OM_DEV_IN_MEMORY_HISTORY=1 OM_PAPER_SEED_QUOTES='NSE:INFY=1500.00' target/release/om-core
```

Risk limits and operating thresholds are in [defaults.toml](../config/defaults.toml), which is compiled in. Unknown keys are an error, and no time may be longer than one day.

If startup reports that the audit key is missing, restore it from the Keychain backup. Do not delete the ledger: a new key cannot verify it.

---

## 6. Release & Versioning Convention

- **Git tags:** Milestone releases use `v0.01`, `v0.02`, `v0.3`, `v0.4`, `v0.5`, ... alongside phase tags (`phase1A`, `phase1B`, `phase1C`, `phase1D`, ...).
- **Cargo workspace version:** Internal crate versions stay `0.1.0` in `Cargo.toml` until Release 1 (`v1.0.0`).
- **Review logs:** Every phase keeps its findings and fixes in [docs/history](history/README.md). Add the release to the [changelog](../CHANGELOG.md).
