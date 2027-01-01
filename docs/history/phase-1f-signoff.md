# Phase 1F — Release Verification & Sign-Off Record (`v0.6` / `phase1F`)

- **Date:** 2027-01-02
- **Baseline Commit:** `f9cb618` (`main`, PR #15)
- **Milestone Tags:** `v0.6`, `phase1F` (to be applied on `main` after merging `phase-1f-signoff`)
- **Review Record:** [Phase 1F multi-model review log](phase-1f-review.md)

---

## 1. Release Verification Results

All optional DuckDB and on-request macOS host checks from [DEVELOPMENT.md](../DEVELOPMENT.md#2-standard-verification-commands) passed on `phase-1f-signoff` off `main` (`f9cb618`):

| Check | Command | Result |
| --- | --- | --- |
| Format | `cargo fmt --all -- --check` | ✅ Pass |
| Lint | `cargo clippy --all-targets --locked --offline -- -D warnings` | ✅ Pass |
| Default test suite | `cargo test --locked --offline` | ✅ `232` passed, `0` failed, `9` ignored (`33` suites; all `9` ignored checks listed below) |
| Documentation & links | `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --locked --offline` + `python3 scripts/blueprint_index.py --check` + `python3 scripts/traceability.py --check` + `python3 scripts/check_links.py` | ✅ Pass |
| `om-broker` 2027 holiday tests (`L-5`) | `cargo test --locked --offline -p om-broker` | ✅ `36` passed (`5` unit, `28` integration, `3` property), `0` failed, `2` ignored |
| Optional DuckDB adapter | `cargo clippy -p om-market-history-duckdb --all-targets --locked --offline -- -D warnings && cargo test -p om-market-history-duckdb --locked --offline && cargo check -p om-core --features duckdb-history --locked --offline` | ✅ `2` passed, `0` failed (`2.20 s`) |
| Native macOS Login Keychain (`L-3`) | `cargo test --locked --offline -p om-storage -- --ignored macos_native_keychain` | ✅ `1` passed (`0.03 s`) |
| Loopback OAuth & SNTP | `cargo test --locked --offline -p om-broker -- --ignored real_loopback_oauth` | ✅ `1` passed (`4.08 s`) |
| Unix socket (`0600`) round-trip | `cargo test --locked --offline -p om-core -- --ignored real_unix_domain_socket` | ✅ `1` passed (`0.01 s`) |
| Installed `kite` CLI contract | `cargo test --locked --offline -p om-broker -- --ignored kite_cli_contract` | ✅ `1` passed (`0.08 s`) |
| Release latency (`NFR-2`, `NFR-3`) | `cargo test --release --locked --offline -p om-risk --test perf_nfr -- --ignored --nocapture` | ✅ `4` passed (`13.34 s`, details below) |
| Full-session `NFR-3` RSS endurance | `cargo test --release --locked --offline -p om-core --test soak_harness -- --ignored nfr3_full_session --nocapture` *(from Phase 1F PR #15)* | ✅ `2,250` waves × `3,000` instruments (`6.75M` ticks / `375` sim min), `0` drops, RSS `15.5 → 15.9 MiB` (`+0.5 MiB`) |

> **Verification fix included in this sign-off:** Running the suite between `00:00` and `05:30 IST` exposed a UTC-vs-IST date mismatch in `crates/om-core/tests/phase_1f_features.rs` (`oauth_login_is_non_blocking_updates_status_supervises_feed_and_surfaces_instrument_diff`), which passed `now.date_naive()` (UTC) while `premarket.rs` compares against the IST date. Fixed to pass `now.with_timezone(&ist).date_naive()`.

### Release Latency Measurements (`perf_nfr`)

| Benchmark | Measured | Budget |
| --- | --- | --- |
| Confirmation → broker adapter entry (`200` orders, WAL + `FULL` + signed anchor) | median `20.95 ms`, p99 `25.31 ms` | `<= 50 ms` (`NFR-2`) |
| `submit()` complete (admission write `10.45 ms` median / `14.53 ms` p99) | median `10.56 ms`, p99 `14.69 ms` | — |
| `dispatch_ready()` complete (`revalidation` `0.14 ms` median, `Submitting` write `10.20 ms`, `outcome` write `10.15 ms`) | median `20.61 ms`, p99 `23.00 ms` | — |
| End-to-end durable order cycle | median `31.23 ms`, p99 `35.79 ms` | — |
| Batched 50-order Halt (WAL + `FULL` + 1 anchor sync) | `27.62 ms` (`outcomes=50`, `ledger_errs=0`) | `<= 100 ms` (`NFR-2`) |
| Paper Engine `3,000` ticks / `1,000` open positions / `5,000` historical orders | `0.32 ms` | Paper-engine hot-path benchmark |
| Paper Engine delta journal save (`0` earlier fills, `0 KiB`) | place median `4.08 ms` / p99 `4.64 ms`, fill tick median `4.11 ms` / p99 `19.60 ms` | — |
| Paper Engine delta journal save (`2,000` earlier fills, `2,418 KiB`) | place median `4.18 ms` / p99 `5.47 ms`, fill tick median `4.25 ms` / p99 `5.36 ms` | — |

---

## 2. Pre-Live Readiness Progress & Operator Runbooks

Closed or updated in this sign-off (recorded in [DECISIONS.md](../DECISIONS.md)):

- **`Z-1`–`Z-6`:** Verified — Kite CLI static-IP clarification (distinct from Kite Connect API & OM's `ACT-12` block), shared `10/s` & `400/min` modify/cancel limits, `5,000/day` cap, `25` modifies/order, MCX `DAY`-only algo validity + mandatory non-zero `market_protection` + 10-minute MIS auto square-off, `MTF`/MF/Alerts API scope, and historical lookback / `continuous=1`.
- **`Z-7`–`Z-8` (still open):** Demo sandbox (`sandbox.kite.trade`) general availability vs. FAQ conflict, and GTT / position-conversion static-IP scope remain open pending broker confirmation.
- **`L-3` (partial — still open for rebuilds):** Native macOS Login Keychain round-trip passed on `2027-01-02` (`0.03 s`) with a single test binary and fresh service name; code-signing and rebuilt-binary access to existing credentials remain open before Live mode.
- **`L-5`:** Official 2027 MCX (`MCX/TRD/719/2026`), 2027 NSE-CD (`NSE/CD/78114` Ref `53/2026`, `NCL/CD/78137` Ref `55/2026`), and historical 2026 Diwali Muhurat circulars (`NSE/CMTR/76941`, `NSE/FAOP/76940`, BSE `20261019-9`/`20261019-10`, `MCX/TRD/590/2026`) applied to `config/holidays.toml`; both `[[provisional_calendars]]` entries removed. `2027-10-29` Diwali Muhurat remains `confirmed = false` until per-exchange October 2027 circulars publish exact timings.

**R1 exit criterion (still pending — separate from R2 live gates):**
- **10 real trading days** of live monitoring and paper trading with zero unexplained account differences. Neither the 10-day clock-advancing simulation nor the 6-hour feed soak closes this R1 criterion.

**Remaining R2 live-enablement gates (required before enabling Live mode):**

1. **`L-1` — Live Zerodha Kite Connect OAuth, gzipped `/instruments` download & authenticated `GET /orders` read:**
   - Store Kite app credentials via `OM_KITE_API_KEY=... OM_KITE_API_SECRET=... om-core --store-kite-credentials --mode paper` (never pass secrets as CLI flags).
   - Run `om-core` with `OM_KITE_CALLBACK_PORT=8787`, execute `tt session login`, and complete browser 2FA against Zerodha's redirect to `http://127.0.0.1:8787/callback`.
   - **Limitation note:** `om-core` runs `PaperBrokerAdapter` today, `tt order list` reads only the local SQLite ledger (not Kite), and `om-core` loads instruments from disk (stamping today's IST date regardless of file age). Neither `tt order list` nor `tt session premarket` can verify `L-1`.
   - **Credential boundary:** Keep the stored Kite session token strictly inside `om-core` (`ADR-03`/`ADR-28`) — never extract it for external HTTP calls. The authenticated portion of `L-1` (fresh gzipped `KiteConnectAdapter::fetch_instruments_csv` download and `KiteConnectAdapter::fetch_orders` / order-history read) remains **pending until a read-only `om-core` helper** calls both endpoints in-process using the Keychain session and reports row counts and parse results without exposing credentials.
   - Confirm GTT and position-conversion static-IP behavior (`Z-8`) before enabling Live mode.
2. **`L-2` — Signed-in `kite` CLI live read check (read-only, never `--confirm`):**
   - Run `kite --json user profile`, `kite --json user margins`, `kite --json orders list`, and `kite --json portfolio positions` against a signed-in session; compare schemas with `om-broker::kite_rows`.
   - Re-run `cargo test -p om-broker -- --ignored kite_cli_contract` after any `kite` CLI upgrade.
3. **`L-3` (remaining part) — Code-signing & rebuilt-binary Keychain access:**
   - Store a test entry via one build, rebuild `om-core`, and verify uninterrupted Keychain access without breaking permissions or prompting unexpectedly.
4. **`L-4` — Physical macOS sleep/wake soak:**
   - Start `om-core` with a live Kite WebSocket feed during market hours, sleep the Mac for > 30 s, wake it, and confirm `StalenessTracker` immediately flags ticks stale until fresh frames arrive.

---

## 3. Roadmap Sequencing

- **Phase 1F (`v0.6` / `phase1F`):** Signed off and verified (`ACT-6` remains deferred to R2 alongside `ORD-9`/`ORD-10`).
- **Next up:** **Phase 1E** — Desktop Terminal UI (Tauri v2 + React/TypeScript over `om-ipc`, zero broker credentials in UI).
- **R1 exit (paper & monitoring):** Requires the **10 real trading days** live-monitoring and paper-trading criterion above.
- **R2 live enablement:** Separately requires `L-1` (incl. a read-only `fetch_instruments_csv` / `fetch_orders` check), `L-2`, `L-3` (rebuild/signing), `L-4`, `Z-7`/`Z-8`, the MCX non-`DAY` refusal (`Z-4` R2 prerequisite), the live 6-hour wall-clock Kite WebSocket soak, and per-exchange October 2027 Diwali Muhurat circulars.
