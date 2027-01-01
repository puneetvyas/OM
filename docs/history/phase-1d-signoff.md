# Phase 1D — Release Verification & Sign-Off Record (`v0.5` / `phase1D`)

- **Date:** 2027-01-01
- **Baseline Commit:** `8aae967` (`main`)
- **Milestone Tags:** `v0.5`, `phase1D`
- **Previous Review Logs:** [Phase 1D engineering log](phase-1d-review.md) · [January 2027 readiness review](2027-01-readiness.md)

---

## 1. Release Verification Results

All default, optional DuckDB, and on-request host checks from [DEVELOPMENT.md](../DEVELOPMENT.md#2-standard-verification-commands) passed on macOS against `main` (`8aae967`):

| Check | Command | Result |
| --- | --- | --- |
| Format | `cargo fmt --all -- --check` | ✅ Pass |
| Lint | `cargo clippy --all-targets --locked --offline -- -D warnings` | ✅ Pass |
| Default test suite | `cargo test --locked --offline` | ✅ 203 passed, 0 failed, 8 ignored (on-request below) |
| Documentation & links | `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --locked --offline` + `blueprint_index.py --check` + `traceability.py --check` + `check_links.py` | ✅ Pass |
| Optional DuckDB adapter | `cargo clippy -p om-market-history-duckdb --all-targets --locked --offline -- -D warnings` + `cargo test -p om-market-history-duckdb --locked --offline` + `cargo check -p om-core --features duckdb-history --locked --offline` | ✅ 2 passed, 0 failed |
| Loopback OAuth & SNTP | `cargo test --locked --offline -p om-broker -- --ignored real_loopback_oauth` | ✅ 1 passed (4.07 s) |
| Unix socket (`0600`) round-trip | `cargo test --locked --offline -p om-core -- --ignored real_unix_domain_socket` | ✅ 1 passed (0.01 s) |
| Installed `kite` CLI contract | `cargo test --locked --offline -p om-broker -- --ignored kite_cli_contract` | ✅ 1 passed (0.07 s) |
| Native macOS Login Keychain | `cargo test --locked --offline -p om-storage -- --ignored macos_native_keychain` | ✅ 1 passed (0.04 s) |
| Release latency (`NFR-2`, `NFR-3`) | `cargo test --release --locked --offline -p om-risk --test perf_nfr -- --ignored --nocapture` | ✅ 4 passed (details below) |

**Total:** 213 passed, 0 failed, 0 unrun.

### Release Latency Measurements (`perf_nfr`)

| Benchmark | Measured | Budget |
| --- | --- | --- |
| Confirmation → broker adapter entry (200 orders, WAL + `FULL` + signed anchor) | median `21.25 ms`, p99 `26.02 ms` | `<= 50 ms` (`NFR-2`) |
| End-to-end durable order cycle (admission → broker → outcome save) | median `31.71 ms`, p99 `36.77 ms` | — |
| Batched 50-order Halt (WAL + `FULL` + 1 anchor sync) | `23.82 ms` (`outcomes=50`, `ledger_errs=0`) | `<= 100 ms` (`NFR-2`) |
| Paper Engine 3,000 ticks / 1,000 open positions / 5,000 historical orders | `0.40 ms` | Paper-engine hot-path benchmark *(full-session 3,000-instrument `NFR-3` soak verification pending Phase 1F)* |
| Paper Engine persistence (2,000 earlier fills, 2,479 KiB snapshot) | place p99 `18.29 ms`, fill tick p99 `19.03 ms` | — |

---

## 2. Roadmap Sequencing Update

Following Phase 1D verification, the owner prioritized a **CLI-first** track:

- **Next phase:** **Phase 1F** (failure drills `ACT-1..5`, `ACT-8..12`, paper soak harness, and CLI polish) runs ahead of Phase 1E.
- **Deferred:** **Phase 1E** (Tauri v2 + React/TypeScript Desktop Terminal) moves after Phase 1F.
- **Live trading:** Remains off until pre-live checks `L-1`–`L-5`, Zerodha API checks `Z-1`–`Z-8`, and the open live items in [phase-1d-review.md](phase-1d-review.md#5-open-items) are closed.
