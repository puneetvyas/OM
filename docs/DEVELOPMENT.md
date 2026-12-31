# OM — Developer & Verification Guide

Operational reference for building, linting, testing, and verifying the OM Rust workspace.

---

## 1. Prerequisites

- **Rust toolchain** (edition 2021, with `rustfmt` and `clippy`)
- **macOS `/usr/bin/curl`** (used by `CurlHttpTransport`; invoked with `-q --config -`)
- **Zerodha `kite` CLI** (`0.2.8+`, optional for routine local dev, **required** for release verification via `OM_REQUIRE_KITE_CLI=1`)

---

## 2. Standard Verification Commands

Run all four commands before committing or tagging a release (no checked-in CI workflow exists yet, so these are the mandatory local release gates):

```sh
# 1. Formatting check
cargo fmt --all -- --check

# 2. Strict lint across all targets (lib, tests, future bins)
cargo clippy --workspace --all-targets --locked --offline -- -D warnings

# 3. Full workspace test suite including mandatory installed `kite` CLI dry-run contract test
OM_REQUIRE_KITE_CLI=1 cargo test --workspace --locked --offline

# 4. Rustdoc build with warnings denied
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked --offline
```

*(Omit `--offline` if dependencies are not yet cached in `~/.cargo`.)*

---

## 3. Test Suite Breakdown

As of `v0.3` / `phase1B`: **67 default tests pass, 0 fail, 2 ignored**.

| Crate / Target | Tests | Coverage |
| --- | ---: | --- |
| `om-domain` (unit) | 17 | Decimal money/ticks, 10-state FSM + exhaustive state×event matrix, `ClientTag`, risk config loosening, 3-tier reconciliation matcher |
| `om-storage` (unit) | 18 (+1 ignored) | Atomic migrations, ledger transactions, fills, HMAC-SHA256 audit chain + external anchor failure matrix, Keychain redaction |
| `om-broker` (unit) | 3 | HTTP secret redaction, IST `06:00` expiry boundaries, OAuth session persistence & pinning |
| `om-broker` (`tests/phase_1b_review.rs`) | 29 (+1 ignored) | Paper-mode isolation, 3-op REST & CLI reply matrices, Zerodha sample fixtures, `market_protection`, instrument guards & quarantine, binary WS codecs, dual-clock staleness + macOS sleep simulation, 2026–2027 holiday calendar, 7-point pre-market checks, `curl` `globoff` + `broker_order_id`, account-verified CLI reads/mutations, and real installed `kite` CLI dry-run contract test |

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

---

## 4. Phase 1D Consumer Contracts

When integrating `om-broker` into `om-core` (Phase 1D):

- **Market freshness (`StalenessTracker`):** Always call `record_tick_mono` / `record_heartbeat_mono` paired with the default dual-clock methods `freshness(tok, utc, mono)`, `is_stale(tok, utc, mono)`, `stale_tokens(utc, mono)`, and `is_feed_healthy(utc, mono)`. Never use `*_utc_replay` in live daemon paths.
- **OAuth login (`KiteSessionManager` + `OAuthCallbackListener`):** Always call `generate_oauth_state()`, `build_login_url_with_state(&state)`, and `wait_for_request_token_with_state(timeout, Some(&state))`, and configure `expected_user_id` before the first sign-in.
- **Kite CLI fallback (`KiteCliAdapter`):** Always configure `.with_expected_user_id(...)` and `.with_policy_recorder(...)`, and re-run `r5_1_kite_cli_contract_against_installed_binary_place_modify_cancel` after any `kite` CLI binary upgrade.

---

## 5. Release & Versioning Convention

- **Git tags:** Milestone releases use `v0.01`, `v0.02`, `v0.3`, ... alongside phase tags (`phase1A`, `phase1B`, ...).
- **Cargo workspace version:** Internal crate versions stay `0.1.0` in `Cargo.toml` until Release 1 (`v1.0.0`).
- **Review logs:** Every phase keeps its audit trail and verified proof-test table under `docs/reviews/phase-<id>-review.md`.
