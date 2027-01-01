# OM — Developer & Verification Guide

[Home](../README.md) · [Visual walkthrough](../README.md#visual-blueprint) · [Interactive HTML blueprint](design-visual.html) · [Code map](CODE-MAP.md) · [Implementation status](IMPLEMENTATION-STATUS.md)

Operational reference for building, linting, testing, and verifying the OM Rust workspace.

---

## 1. Prerequisites

- **Rust toolchain** (edition 2021, with `rustfmt` and `clippy`)
- **macOS `/usr/bin/curl`** (used by `CurlHttpTransport`; invoked with `-q --config -`)
- **Zerodha `kite` CLI** (`0.2.8+`, optional for routine local dev, **required** for release verification via `OM_REQUIRE_KITE_CLI=1`)

---

## 2. Standard Verification Commands

Run all four commands before committing or tagging a release (no checked-in CI workflow exists yet, so these are the mandatory local release gates). By design (`ADR-23`), `[workspace] default-members` excludes `om-market-history-duckdb` so routine builds stay fast (~1–2s incremental):

```sh
# 1. Formatting check
cargo fmt --all -- --check

# 2. Strict lint across default workspace crates (lib, tests, bins)
cargo clippy --all-targets --locked --offline -- -D warnings

# 3. Default workspace test suite including mandatory installed `kite` CLI dry-run contract test
OM_REQUIRE_KITE_CLI=1 cargo test --locked --offline

# 4. Rustdoc build with warnings denied
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --locked --offline

# 5. Optional DuckDB + Parquet adapter verification (Phase 1D-3; ~77s cold C++ compile, ~1s warm)
cargo clippy -p om-market-history-duckdb --all-targets --locked --offline -- -D warnings
cargo test -p om-market-history-duckdb --locked --offline
cargo check -p om-core --features duckdb-history --locked --offline
```

*(Omit `--offline` if dependencies are not yet cached in `~/.cargo`.)*

---

## 3. Test Suite Breakdown

Phase 1D Round 3 has 185 default checks plus 3 explicitly ignored integration tests. In this restricted environment 182 passed and 3 failed at socket bind. Both optional DuckDB tests passed. Run the full suite on a host that permits Unix and loopback TCP listeners before sign-off. The [review record](reviews/phase-1d-review.md#round-3) identifies the affected tests.

`perf_nfr` measures durable disk writes. Its debug limit can be missed while the disk is busy, for example during a large build; repeat it on an idle machine and rely on the release figures.

| Crate / Target | Tests | Coverage |
| --- | ---: | --- |
| `om-domain` (unit) | 20 | Decimal money/ticks, 10-state FSM + exhaustive state×event matrix, `ClientTag`, risk config + `RSK-11` `restricted_hours` + mixed tightening split & baseline tightening merge, 3-tier reconciliation matcher |
| `om-storage` (unit) | 20 (+1 ignored) | Atomic Migrations 001–003, chronological 1-tx admission, `find_by_internal_id`, batched Halt transitions, ledger transactions (`ledger/` split), fills, HMAC-SHA256 audit chain + external anchor failure matrix, Keychain redaction |
| `om-market-history` (unit) | 2 | Reusable `MarketHistoryStore` contract test suite (`InMemoryMarketHistoryStore`: UTC microsecond ordering, deduplication, late ticks, monotonic candle revision corrections, retention pruning, explicit durability & fault injection) |
| `om-broker` (unit) | 4 | Mutation failure classes, HTTP secret redaction, IST `06:00` expiry boundaries, OAuth session persistence & pinning |
| `om-broker` (`tests/phase_1b_review.rs`) | 29 (+1 ignored) | Paper-mode isolation, 3-op REST & CLI reply matrices, Zerodha sample fixtures, `market_protection`, instrument guards & quarantine, binary WS codecs, dual-clock staleness + macOS sleep simulation, 2026–2027 holiday calendar, 7-point pre-market checks, `curl` `globoff` + `broker_order_id`, account-verified CLI reads/mutations/`session_info()` (`R8-1`), and real installed `kite` CLI dry-run contract test |
| `om-risk` (unit + doctests) | 8 + 2 | Approval-to-order binding, exit-first queue, both rate caps, clock steps, deadlines; proof that other crates cannot reach the queue |
| `om-risk` (`tests/execution_invariants.rs`) | 39 | One or more tests per Phase 1C Round 3, 4 and 5 finding, including restarts with a new executor, and 4 for Phase 1D Round 2 (Flatten retries and saved pricing, delivery stock, margin estimates). See [EXECUTION-INVARIANTS.md](EXECUTION-INVARIANTS.md) |
| `om-risk` (`tests/phase_1c_review.rs`) | 12 | Full `RSK-1..11` + `MarginFresh` + MCX multiplier + `G-5.3` `InstrumentMeta` in Flatten + `P0-E` double-sell block, baseline-aware `defaults.toml` tightening merge + rollover persistence, `AccountExecutor`, batched Halt, durable per-`(Exchange, Symbol, Product)` Flatten, modular `paper/` engine, and `NFR-7` 5s feed warning |
| `om-risk` (`tests/perf_nfr.rs`) | 4 | `NFR-2` wall time from confirmation to broker entry (p99 limit 50 ms in release), 50-order Halt, paper trading with saves on every change, and `NFR-3` tick scaling |
| `om-core` (`tests/phase_1d_core.rs`) | 4 (+1 ignored) | History flush error recovery,  `0600` Unix socket permissions, IPC `schema_version` enforcement, zero secrets, off-path `MarketHistoryStore` fault isolation & production backend guard (`ADR-23`), 44B Kite binary frame decode, dual-clock macOS sleep staleness (`R7-1`), Empty-DB Cold Boot `HALTED` + external order import (`ADR-13`), Tier-1 `client_tag` match + `cancel_requested` latch auto-cancel (`ADR-08`), and WS-Buffer-First postback drain (`ADR-09`) |
| `om-core` (`tests/phase_1d_review_r1.rs`) | 7 | Phase 1D Round-1 regressions: `P0-1` Flatten barrier continuation via `AccountRuntime::tick()`, `P0-2` fail-closed halted exit when position fetch fails, `P0-3` exclusive home lock + socket non-file protection + dual-daemon refusal, `P0-4` broker-reduced `Complete` exact fill quantity, `P1` Paper fill immediate persistence under 15ms continuous polling, autonomous `RSK-4` daily loss auto-Halt, immediate Halt despite 1.5s broker reads, failed-reconcile postback requeue + error reporting, WS reconnect reconcile when flat, `STP-4` position mismatch auto-Halt, `P2` same-second tick sequencing + 1m candle aggregation + `0600` ledger/anchor + bounded 1 MiB IPC line read + WS backoff + explicit MCX/CDS multipliers |
| `om-core` (unit, library and daemon) | 8 + 3 | Feed shutdown after owner loss, mailbox order and shutdown, retry schedules, P&L, contract sizes; Paper restart, simulated prices, audit key creation |
| `om-core` (`tests/phase_1d_review_r2.rs`) | 21 | Includes three [identity regressions](../crates/om-core/tests/regressions/identity.rs). Phase 1D Round 2 findings, named `r2_<finding>_…`. [`tests/support`](../crates/om-core/tests/support/mod.rs) runs an account against a Paper broker whose faults and delays the test controls |
| `tt` (`tests/phase_1d_cli.rs`) | 2 | Exit 7 for lost answers, and the full CLI end-to-end suite: `completions`, `quote`, `instruments search`, preview-first `order buy`, `--request-id` idempotency (`CLI-6`), `RSK-1` block (`exit 3`), `RSK-7` draft + `confirm-draft` preview & `--confirm`, broker reject (`exit 4`), ambiguous reply (`exit 7`) + `reconcile`, immediate `risk halt`, confirmed `risk resume` & `risk flatten`, `doctor --json`, transport unavailable (`exit 6`), and post-send order timeout (`exit 7` + auto-generated `request_id`) |
| `om-market-history-duckdb` (`tests/contract.rs`, optional) | 2 | Runs the full shared `run_market_history_contract_suite` against `DuckDbMarketHistoryStore`, plus reopen durability (`DECIMAL(18, 4)` + UTC micros) and atomic ZSTD Parquet partition export verified via `read_parquet` |

### Release Performance Regression Command (`NFR-2` & `NFR-3`)

```sh
cargo test --release --locked --offline -p om-risk --test perf_nfr -- --nocapture
```

### Ignored Integration Tests (Run Explicitly Outside Restricted Sandboxes)

1. **Loopback TCP/UDP OAuth + SNTP + real `curl` `.curlrc`/`globoff` test** (requires loopback sockets, zero live broker calls):
   ```sh
   cargo test --offline -p om-broker --test phase_1b_review \
     real_loopback_oauth_callback_and_sntp_udp_round_trip -- --ignored
   ```
2. **Native macOS Login Keychain test** (writes and deletes a temporary test item in your unlocked macOS Login Keychain):
   ```sh
   cargo test --offline -p om-storage \
     macos_native_keychain_round_trip_with_special_chars -- --ignored
   ```
3. **Real Unix domain socket IPC round-trip test** (binds `0600` Unix socket and connects via `UnixStream` outside restricted sandboxes):
   ```sh
   cargo test --offline -p om-core --test phase_1d_core \
     real_unix_domain_socket_round_trip_0600 -- --ignored
   ```

---

## 4. Phase 1D Consumer Contracts

Rules `om-core` follows, and any other caller of these libraries must follow too:

- **Market freshness (`StalenessTracker`):** Always call `record_tick_mono` / `record_heartbeat_mono` paired with the default dual-clock methods `freshness(tok, utc, mono)`, `is_stale(tok, utc, mono)`, `stale_tokens(utc, mono)`, and `is_feed_healthy(utc, mono)`. Never use `*_utc_replay` in live daemon paths.
- **OAuth login (`KiteSessionManager` + `OAuthCallbackListener`):** Always call `generate_oauth_state()`, `build_login_url_with_state(&state)`, and `wait_for_request_token_with_state(timeout, Some(&state))`, and configure `expected_user_id` before the first sign-in.
- **Kite CLI fallback (`KiteCliAdapter`):** Always configure `.with_expected_user_id(...)` and `.with_policy_recorder(...)`, and re-run `r5_1_kite_cli_contract_against_installed_binary_place_modify_cancel` after any `kite` CLI binary upgrade.
- **Execution, Risk Gate & Stop Controls (`om-risk`):** Create one `AccountExecutor` per `(account_id, TradingMode)` (which owns the broker handle and the rate queue), implement `ExecutionStateProvider` for authoritative portfolio/market reads, submit all mutations exclusively via `AccountExecutor::submit(ExecutionCommand::{Place, ConfirmWarningDraft, Replace, Cancel})` and drain with `AccountExecutor::dispatch_ready(...)`, handling every event in the returned `DispatchBatch` before its `interruption`. Call `recover_account` for each new executor; it returns `RecoveryRequired` for orders until then. Run each account on its own blocking thread or actor, never on an async worker. The full caller duties are in [EXECUTION-INVARIANTS.md](EXECUTION-INVARIANTS.md#duties-of-the-caller). Feed every `Order::apply` result through `classify_fsm_auto_halt` (catching both `AnomalyRequireHalt` and `TransitionError::InvalidFillQuantity`), trigger `HaltController::trigger_halt` whenever `RiskEvaluationResult::trigger_auto_halt` is `true`, and drive Flatten exclusively through `FlattenSession::{initiate, refresh_barriers, submit_ready_legs, apply_execution_events, reconcile_positions}` (sealing `Completed` only after verified flat positions).

---

## 5. Running the Service

See the [README](../README.md#try-it-in-paper-mode) for a first session. Settings are environment variables, read in `crates/om-core/src/daemon/settings.rs`:

| Variable | Default | Meaning |
| --- | --- | --- |
| `OM_HOME` | `~/.om` | Folder for the ledger, audit anchor, Paper book and history. Also read by `tt` |
| `OM_SOCKET` | `$OM_HOME/core.sock` | Local socket. Also read by `tt` |
| `OM_ACCOUNT_ID` | `PAPER-DEFAULT` | Account. Letters, digits, `-` and `_`. Also read by `tt` |
| `OM_INSTRUMENTS_CSV` | `$OM_HOME/instruments.csv` if present | Zerodha instrument list. Without one, the last saved list is used |
| `OM_PAPER_SEED_QUOTES` | none | Fixed prices for offline use, such as `NSE:INFY=1500.00`. Never stored as history |
| `OM_DEV_IN_MEMORY_HISTORY` | off | `1` accepts losing market history at exit. Otherwise build with `--features duckdb-history` |
| `OM_KITE_API_KEY` | none | Starts the live feed if an access token is in the Keychain |
| `OM_AUDIT_HMAC_KEY` | from the Keychain | Overrides the audit key, for development without a Keychain |

If startup reports that the audit key is missing, restore it from the Keychain backup. Do not delete the ledger: a new key cannot verify it.

---

## 6. Release & Versioning Convention

- **Git tags:** Milestone releases use `v0.01`, `v0.02`, `v0.3`, `v0.4`, ... alongside phase tags (`phase1A`, `phase1B`, `phase1C`, ...).
- **Cargo workspace version:** Internal crate versions stay `0.1.0` in `Cargo.toml` until Release 1 (`v1.0.0`).
- **Review logs:** Every phase keeps its audit trail and verified proof-test table under `docs/reviews/phase-<id>-review.md`.
