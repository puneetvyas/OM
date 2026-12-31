# Phase 1B — Code Review & Resolution Log

- **Phase:** 1B — Broker Adapters, Market Feed, Instruments & Pre-Market Checks (`ACC-1..3`, `ACC-6`, `MKT-1..2`, `MKT-4..5`, `ACT-12`, `ORD-13`, `NFR-8`)
- **Baseline Commit:** `de66e3f` (`phase-1b: baseline om-broker adapters, pre-market checks, and phase-1a minor audit fixes`)
- **Round 1 Commit:** `4af8489` (`phase-1b: apply round 1 review fixes`)
- **Round 2 Commit:** `b0272cf` (`phase-1b: apply round 2 review fixes and self-review hardening`)
- **Round 3 Commit:** `df47708` (`phase-1b: apply round 3 review fixes`)
- **Round 4 Commit:** `ff99917` (`phase-1b: apply round 4 pre-live hardening fixes`)
- **Round 5 Commit:** `be9850d` (`phase-1b: apply round 5 architecture and CLI compatibility fixes`)
- **Round 6 Commit:** `f23f5e7` (`phase-1b: apply round 6 sleep-guard and provisional-calendar fixes`)
- **Round 7 / Release Commit:** `5a37046` (`phase-1b: finalize round 7 interface-freeze fixes and sign off v0.3`, tags `v0.3`, `phase1B`)
- **Date:** 2026-12-31
- **Status:** Phase 1B complete & signed off for Phase 1C (`v0.3` / `phase1B`; live-trading readiness pending end-to-end Zerodha, Keychain & real sleep validation)

---

## 1. Must-Fix Items (8/8 Resolved)

| # | Area | Review Finding | Resolution | File(s) & Proof Test |
| --- | --- | --- | --- | --- |
| **MF-1** | `KiteConnectAdapter` & `KiteCliAdapter` | Paper mode allowed `place_order`, `modify_order`, and `cancel_order` to send live broker orders. | Added hard `ensure_live_mode()` guard on `place_order`, `modify_order`, and `cancel_order` in both adapters returning `BrokerError::PaperModeBlocksLiveOrder` (exit `3`) before any HTTP/CLI call unless `TradingMode::Live`. | `kite_connect.rs`, `kite_cli.rs`, `adapter.rs` · `mf1_paper_mode_blocks_place_modify_cancel_on_both_adapters_with_zero_calls` |
| **MF-2** | `KiteConnectAdapter` & `KiteCliAdapter` | Unclear order replies (HTTP 200 without `data`, unrecognized JSON, HTTP 302, CLI exit 0 non-JSON, `TimeoutError`, `GeneralException`) returned `Parse` or `Rejected` instead of `AmbiguousNetwork`. | Allowlisted definite rejection types (`InputException`, `OrderException`, `MarginException`, `PermissionException`, `HoldingException`; `DataException` was initially included in Round 1 and removed in Round 2 — see **R2-MF1**). Every ambiguous HTTP/CLI order reply now returns `BrokerError::AmbiguousNetwork` (exit `7` → `Unknown` state). Added exhaustive 3-operation reply matrix tests for both adapters. | `kite_connect.rs`, `kite_cli.rs` · `mf2_exhaustive_reply_matrix_for_kite_connect_place_modify_cancel`, `mf2_exhaustive_reply_matrix_for_kite_cli_place_modify_cancel` |
| **MF-3** | Order / Position / Trade / Holding Parsers | One unsupported row (e.g., Zerodha `MTF` order or `CO` position) failed the entire fetch and blinded reconciliation. | Introduced `FetchBatch<T>` / `PositionsFetchResult` carrying `unsupported: Vec<UnsupportedBrokerRow>` alongside parsed rows so all supported rows succeed while unsupported rows (`MTF`/`CO`/unknown exchange) are surfaced visibly with raw JSON and reason. | `adapter.rs`, `kite_connect.rs`, `kite_ws.rs` · `mf3_and_mf7_zerodha_samples_preserve_good_rows_surface_mtf_co_and_reject_missing_fields` |
| **MF-4** | `KiteConnectAdapter` Auth | Any HTTP `403` (including `PermissionException` like static-IP denial) marked the session `SignedOutElsewhere` and returned `SessionExpired`. | Restricted session invalidation strictly to `error_type == "TokenException"`. HTTP `403` `PermissionException` now reaches `explain_kite_rejection` (surfacing the static-IP explanation) and leaves the session `SignedIn`. | `kite_connect.rs` · `mf2_exhaustive_reply_matrix_for_kite_connect_place_modify_cancel` |
| **MF-5** | `KiteConnectAdapter` & `KiteCliAdapter` | `market_protection` was missing on `SL-M` orders and on `modify_order` (`ModifyOrderRequest` lacked the field). | Added `market_protection: Option<MarketProtection>` to `ModifyOrderRequest` and shared `validate_market_protection_param` enforcing non-zero protection on both `Market` and `StopLossMarket` across `place_order` and `modify_order` in both REST and CLI adapters. | `adapter.rs`, `kite_connect.rs`, `kite_cli.rs` · `mf5_market_protection_required_on_market_and_slm_for_place_and_modify` |
| **MF-6** | Instrument Master Refresh | Header-only / empty `/instruments` CSV parsed as `Ok` and wiped SQLite's `instruments` table. | Added `InstrumentRefreshGuard` + `validate_and_save_instruments_to_sqlite` rejecting empty files, >5% malformed ratios, or >50% row-count drops BEFORE deleting any SQLite row. | `instruments.rs` · `mf6_and_sf_i1_i2_empty_drop_malformed_guards_indices_and_exact_option_type_search` |
| **MF-7** | Broker Parsers & `om-domain` | Missing required fields silently defaulted to `0`/empty (position qty, `net` array, margins, trade price), and `BrokerOrderSnapshot` dropped `status_message`. | Added `status_message: Option<String>` to `BrokerOrderSnapshot` (`ORD-13`), made `commodity: Option<SegmentMargin>`, and replaced silent defaults with strict `BrokerError::Parse` errors on missing required fields across margins, positions, trades, holdings, and orders. | `om-domain/src/reconcile.rs`, `kite_connect.rs`, `kite_ws.rs` · `mf3_and_mf7_zerodha_samples_preserve_good_rows_surface_mtf_co_and_reject_missing_fields` |
| **MF-8** | `HttpRequest` / `HttpResponse` | Derived `Debug` leaked `Authorization` headers, API keys/tokens, and `/session/token` login response bodies into logs. | Implemented custom redacting `fmt::Debug` on `HttpRequest` (redacts auth headers & sensitive form keys) and `HttpResponse` (redacts body, prints `body_len` only). | `adapter.rs` · `http_request_and_response_debug_redact_tokens_and_secrets` |

---

## 2. Should-Fix Items (17/17 Resolved)

| # | Area | Review Finding | Resolution | File(s) & Proof Test |
| --- | --- | --- | --- | --- |
| **SF-S1** | Session | `signed_out_elsewhere` state was lost on restart. | Persisted `signed_out_elsewhere` inside the Keychain session bundle so restarts preserve `SignedOutElsewhere` until re-login. | `session.rs` · `oauth_session_persists_signed_out_pins_user_id_and_maps_503_to_connectivity` |
| **SF-S2** | Session | Adapter had no in-place re-login method after `TokenException`. | Added `KiteConnectAdapter::relogin_with_request_token()` to refresh credentials in place. | `kite_connect.rs` · `sf_s2_adapter_can_relogin_in_place_after_403_token_exception` |
| **SF-S3** | Session | Different Zerodha `user_id` could silently sign into the same OM account. | Added `with_expected_user_id` + automatic `user_id` pinning in `KiteSessionManager::exchange_request_token`. | `session.rs` · `oauth_session_persists_signed_out_pins_user_id_and_maps_503_to_connectivity` |
| **SF-S4** | Session | HTTP `503` during `/session/token` reported `SessionExpired` instead of connectivity error. | Mapped `5xx` / `408` to `BrokerError::Connectivity` and `429` to `BrokerError::RateLimited` during token exchange. | `session.rs` · `oauth_session_persists_signed_out_pins_user_id_and_maps_503_to_connectivity` |
| **SF-S5** | Session | Token and expiry used two separate Keychain writes. | Consolidated token, `user_id`, login/expiry timestamps, and `signed_out_elsewhere` into one atomic `PersistedSessionBundle` Keychain entry. | `session.rs` · `oauth_session_persists_signed_out_pins_user_id_and_maps_503_to_connectivity` |
| **SF-P1** | Pre-Market | Live check with Paper session and 2-day-old zero margins returned `Ready`. | Verified `session.mode == inputs.mode`, enforced `MAX_MARGIN_SNAPSHOT_AGE_SECS` (5 min) margin freshness, and failed disabled/zero equity margins in Live mode. | `premarket.rs` · `sf_p1_and_p2_premarket_blocks_mode_mismatch_stale_zero_margins_and_unverifiable_live_clock` |
| **SF-P2** | Pre-Market | Unverifiable clock in Live mode only warned while allowing automation. | Unverifiable reference clock in `TradingMode::Live` now fails `clock_drift` and sets `halt_automation = true` (`PreMarketVerdict::HaltAutomation`). | `premarket.rs` · `sf_p1_and_p2_premarket_blocks_mode_mismatch_stale_zero_margins_and_unverifiable_live_clock` |
| **SF-M1** | Market Feed | One unknown WS packet discarded the whole frame. | `parse_kite_binary_frame` now returns `BinaryFrameResult { ticks, skipped_unknown_packets }`, skipping unknown packet lengths without discarding good ticks. | `kite_ws.rs` · `sf_m1_to_m4_ws_skip_unknown_packet_never_ticked_stale_mcx_dst_and_calendar` |
| **SF-M2** | Market Feed | Never-ticked instrument counted as fresh for 5 seconds. | Added `TickFreshness::NoTickReceived`; never-ticked instruments report stale immediately during market hours. | `kite_ws.rs` · `sf_m1_to_m4_ws_skip_unknown_packet_never_ticked_stale_mcx_dst_and_calendar` |
| **SF-M3** | Market Feed | MCX close fixed at `23:30` instead of `23:55` in US winter time. | Added automatic US-DST calculation (`is_us_dst_date`): `23:30 IST` in US summer DST, `23:55 IST` in US winter standard time. | `kite_ws.rs` · `sf_m1_to_m4_ws_skip_unknown_packet_never_ticked_stale_mcx_dst_and_calendar` |
| **SF-M4** | Market Feed | No holiday calendar or weekend special-session support. | Added `MarketCalendar` supporting exchange holidays and weekend special sessions (e.g., Budget Day / Muhurat Trading). | `kite_ws.rs` · `sf_m1_to_m4_ws_skip_unknown_packet_never_ticked_stale_mcx_dst_and_calendar` |
| **SF-O1** | CLI Orders | CLI modify/cancel preview looked identical to live execution. | Returned `OrderMutationAck { broker_order_id, dry_run }` from `modify_order` and `cancel_order` so previews report `dry_run: true`. | `adapter.rs`, `kite_cli.rs` · `sf_o1_o3_o4_cli_dry_run_act12_ledger_record_and_subprocess_timeout` |
| **SF-O2** | REST Orders | HTTP `429` always became `Unknown`. | Added `BrokerError::RateLimited` (exit `6`) when HTTP `429` returns a valid Kite JSON error envelope; bare non-JSON `429` stays fail-safe `AmbiguousNetwork`. | `adapter.rs`, `kite_connect.rs` · `mf2_exhaustive_reply_matrix_for_kite_connect_place_modify_cancel` |
| **SF-O3** | CLI Policy | `ACT-12` blocked automated sources without recording the block. | Added `PolicyBlockRecorder` + `LedgerPolicyBlockRecorder` persisting `BLOCK` `risk_decisions` + HMAC `audit_log` rows on every `ACT-12` rejection. | `kite_cli.rs` · `sf_o1_o3_o4_cli_dry_run_act12_ledger_record_and_subprocess_timeout` |
| **SF-O4** | CLI Runner | `SystemCommandRunner` had no timeout. | Added configurable wall-clock `timeout` (default `15s`) with pipe reader threads + `child.kill()` on timeout. | `kite_cli.rs` · `sf_o1_o3_o4_cli_dry_run_act12_ledger_record_and_subprocess_timeout` |
| **SF-I1** | Instruments | `INDICES` rows like `NIFTY 50` with `tick_size == 0` / `lot_size == 0` were dropped. | Stored `instrument_type` and `segment` on `Instrument` (with additive SQLite **Migration 002**) and allowed `0` tick/lot specifically for `segment == "INDICES"`. | `om-domain/src/instrument.rs`, `om-storage/src/migrations.rs`, `instruments.rs` · `mf6_and_sf_i1_i2_empty_drop_malformed_guards_indices_and_exact_option_type_search` |
| **SF-I2** | Instruments | Searching `option_type = "CE"` matched `RELIANCE`. | Filtered `option_type` strictly against exact `Instrument.instrument_type` instead of symbol suffix. | `instruments.rs` · `mf6_and_sf_i1_i2_empty_drop_malformed_guards_indices_and_exact_option_type_search` |

---

## 3. Scope-Gap Implementations Added

- **Loopback OAuth Callback (`OAuthCallbackListener` in `net.rs`):** Real `127.0.0.1` HTTP callback server capturing Zerodha's `request_token` redirect (ignores `/favicon.ico`, checks `status=success`), tested over real loopback TCP.
- **RFC 4330 SNTP Clock Client (`SntpClockClient` in `net.rs`):** Real UDP SNTP client for `NFR-8` clock drift verification, tested over real loopback UDP.
- **Egress IP Lookup (`fetch_egress_ip` in `net.rs`):** Real IPv4/IPv6 validated lookup for Live static-IP pre-market checks.
- **Real HTTPS Transport (`CurlHttpTransport` in `net.rs`):** Production `HttpTransport` passing headers & URL-encoded form body strictly over stdin (`--config -`) so secrets never appear in `ps`/argv.
- **Live WebSocket socket transport** is explicitly scheduled in Phase 1D (`om-core` async daemon) in `docs/DESIGN.md`, while Phase 1B provides the complete binary/text codecs, buffering, priority allocator, and holiday/staleness tracker.

---

## 4. Round 2 Review Findings & Resolutions

### Must Fix (2/2 Resolved)

| # | Area | Review Finding | Resolution | File(s) & Proof Test |
| --- | --- | --- | --- | --- |
| **R2-MF1** | `KiteConnectAdapter` & `KiteCliAdapter` | `DataException` was in the definite-rejection allowlist; per Kite docs, `DataException` means the API failed to parse its OMS reply, so the order may already be live. | Removed `DataException` from `is_definite_kite_rejection` so both REST HTTP 400 and CLI exit 1 `DataException` map to `BrokerError::AmbiguousNetwork` (exit `7`). Added `DataException` to both 3-op reply matrix tests. | `kite_connect.rs`, `kite_cli.rs` · `mf2_exhaustive_reply_matrix_for_kite_connect_place_modify_cancel`, `mf2_exhaustive_reply_matrix_for_kite_cli_place_modify_cancel` |
| **R2-MF2** | `CurlHttpTransport` | `curl` loaded `~/.curlrc` (e.g. `retry = 2` silently resent 3 live POST orders) and did not decompress gzipped `/instruments`. | Pinned `/usr/bin/curl` on Unix, passed `-q` as the very first argument (`["-q", "--config", "-"]`), and added `retry = 0` + `compressed` to stdin config. Added real loopback test with hostile `.curlrc` (`retry = 2`) proving exactly 1 POST is sent. | `net.rs` · `net_oauth_parser_sntp_codec_egress_ip_and_curl_stdin_config`, `real_loopback_oauth_callback_and_sntp_udp_round_trip` |

### Completed Earlier Fixes (4/4 Resolved)

| # | Area | Review Finding | Resolution | File(s) & Proof Test |
| --- | --- | --- | --- | --- |
| **R2-INC1** | Session Pinning (`SF-S3`) | A different Zerodha user could sign in after `clear_session()` or a Keychain read error. | Stored pinned `user_id` under dedicated Keychain key `om:{account_id}:kite_pinned_user_id` (unaffected by `clear_session`) and failed closed on any Keychain read error before calling `/session/token`. | `session.rs` · `r2_inc1_inc2_sf2_session_pinning_after_clear_keychain_error_and_late_403` |
| **R2-INC2** | Signed-Out Latch (`SF-S1`) | If the Keychain write failed after `TokenException`, the session still reported `SignedIn`. | Added in-memory `signed_out_in_memory: bool` latch set immediately before attempting Keychain persistence so `session_info()` and `load_active_auth()` fail closed even if Keychain writes fail. | `session.rs` · `r2_inc1_inc2_sf2_session_pinning_after_clear_keychain_error_and_late_403` |
| **R2-INC3** | `ACT-12` Audit (`SF-O3`) | Cancels without `internal_id` or unknown order IDs wrote 0 rows and swallowed errors silently. | Added `Ledger::record_policy_block` writing standalone HMAC-chained `POLICY_BLOCK` rows to `audit_log` without requiring an `orders` FK (plus `risk_decisions` when the order exists), and surfaced recorder errors via `AutomatedOrderBlockedOnKiteCli { audit_error }`. | `om-storage/src/ledger.rs`, `kite_cli.rs`, `adapter.rs` · `r2_inc3_inc4_sf6_act12_without_order_grandchild_timeout_and_cli_modify_validity` |
| **R2-INC4** | CLI Timeout (`SF-O4`) | A grandchild holding stdout delayed a 300ms timeout to 6s. | Spawned child in its own Unix process group (`process_group(0)`), sent `SIGKILL` to the entire process group (`kill(-pid, 9)`) on timeout, and bounded stdout/stderr reader waits via `mpsc::recv_timeout`. | `kite_cli.rs`, `net.rs` · `r2_inc3_inc4_sf6_act12_without_order_grandchild_timeout_and_cli_modify_validity` |

### Should-Fix & Scope Items (10/10 Resolved)

| # | Area | Review Finding | Resolution | File(s) & Proof Test |
| --- | --- | --- | --- | --- |
| **R2-SF1** | SQLite Migrations | A crash between Migration 002's two `ALTER TABLE`s locked out future opens with `duplicate column name`. | Wrapped Migration 001 and Migration 002 each in an explicit atomic SQLite transaction (`ALTER TABLE` + `schema_migrations` insert commit or roll back together). | `om-storage/src/migrations.rs` · `r2_migration_002_is_atomic_and_reopen_safe` |
| **R2-SF2** | Session Concurrency | A late 403 `TokenException` for an old token could mark a newly re-logged-in session `SignedOutElsewhere`. | `KiteConnectAdapter` passes the exact `access_token` used on the request to `mark_signed_out_elsewhere_for_token`; stale tokens that no longer match the active session are ignored. | `session.rs`, `kite_connect.rs` · `r2_inc1_inc2_sf2_session_pinning_after_clear_keychain_error_and_late_403` |
| **R2-SF3** | OAuth Listener | Speculative empty browser connections aborted sign-in, and non-`/callback` or missing `status=success` were accepted. | Ignored empty preconnects and stray paths (404 + keep waiting), and strictly required path `/callback` AND `status=success`. | `net.rs` · `r2_sf7_sntp_rejects_li3_stratum16_originate_mismatch_and_computes_offset`, `real_loopback_oauth_callback_and_sntp_udp_round_trip` |
| **R2-SF4** | Instrument Guard | Losing all MCX rows (40% overall drop) or a 1-row first download passed. | Raised production default `min_instruments` to `100` and added per-exchange drop-ratio validation (`per_exchange_max_drop_ratio: 0.50` for exchanges with `>= 5` existing rows). | `instruments.rs` · `r2_sf4_sf5_sf8_per_exchange_drop_duplicates_negative_tick_and_holidays_toml` |
| **R2-SF5** | Instrument Duplicates | Duplicate instrument tokens (e.g. duplicate `INDICES` rows) rejected the whole refresh. | Deduplicated identical duplicate tokens (`deduplicated_identical`) and reported conflicting duplicates (`conflicting_duplicates`) without crashing SQLite primary-key inserts. | `instruments.rs` · `r2_sf4_sf5_sf8_per_exchange_drop_duplicates_negative_tick_and_holidays_toml` |
| **R2-SF6** | CLI Modify | `KiteCliAdapter::modify_order` dropped `--validity` (e.g. `IOC`). | Shared `push_validity_args` across `place_order` and `modify_order` so `DAY`/`IOC`/`TTL` + `--validity-ttl` are always forwarded. | `kite_cli.rs` · `r2_inc3_inc4_sf6_act12_without_order_grandchild_timeout_and_cli_modify_validity` |
| **R2-SF7** | SNTP Clock | Accepted `LI=3` / `stratum=16` unsynchronized servers, ignored peer IP and network RTT. | Added `SntpMeasurement` with peer-address verification, `LI != 3`, `stratum in 1..=15`, echoed T1 originate-timestamp verification, and RFC 4330 delay-compensated `offset_ms` + `round_trip_delay_ms`. | `net.rs` · `r2_sf7_sntp_rejects_li3_stratum16_originate_mismatch_and_computes_offset`, `real_loopback_oauth_callback_and_sntp_udp_round_trip` |
| **R2-SF8** | Binary WS Frame | One negative-price packet discarded the entire tick frame. | Added `skipped_invalid_packets` to `BinaryFrameResult`; negative/invalid packets are skipped and counted while preserving all valid ticks in the frame. | `kite_ws.rs` · `r2_sf4_sf5_sf8_per_exchange_drop_duplicates_negative_tick_and_holidays_toml` |
| **R2-SC1** | Roadmap Scope | `DESIGN.md` still listed live WS streaming under 1B instead of 1D. | Clarified `docs/DESIGN.md` Phase 1B (codecs, buffer, allocator, calendar, HTTP/SNTP/callback) vs Phase 1D (`om-core` live async WS connection driver). | `docs/DESIGN.md` |
| **R2-SC2** | Holiday Calendar | `MarketCalendar` had no data loader. | Added `MarketCalendar::from_toml_str` + `config/holidays.toml` (2026–2027 Indian exchange holidays & special sessions; expanded in Round 3 — see **R3-3**). | `kite_ws.rs`, `config/holidays.toml` · `r2_sf4_sf5_sf8_per_exchange_drop_duplicates_negative_tick_and_holidays_toml`, `r3_3_r3_4_r3_5_holidays_2026_2027_first_download_guards_and_quarantined_duplicates` |

---

## 5. Round 3 Review Findings & Resolutions

### Fix Before 1C (2/2 Resolved)

| # | Area | Review Finding | Resolution | File(s) & Proof Test |
| --- | --- | --- | --- | --- |
| **R3-1** | `CurlHttpTransport` & Order Adapters | `curl` expanded `[...]` / `{...}` URL globs so cancelling `[1001-1003]` sent 3 DELETEs; `broker_order_id` was interpolated without character validation. | Added `globoff` to `CurlHttpTransport::build_curl_stdin_config` and added shared `validate_broker_order_id` enforcing strictly non-empty ASCII alphanumeric IDs on `modify_order` and `cancel_order` in both `KiteConnectAdapter` and `KiteCliAdapter`. Verified with real loopback `DELETE /orders/regular/[1001-1003]` sending exactly 1 request. | `net.rs`, `kite_connect.rs`, `kite_cli.rs` · `r3_1_curl_globoff_and_broker_order_id_validation_blocks_ranges_and_traversal`, `real_loopback_oauth_callback_and_sntp_udp_round_trip` |
| **R3-2** | Pre-Market Clock Check (`NFR-8`) | `run_premarket_checks` compared `now_utc - reference_clock_utc`, so elapsed wall time after the SNTP query counted as clock drift (a perfect clock measured 3s earlier returned `HaltAutomation`). | Replaced `reference_clock_utc` with `clock_measurement: Option<SntpMeasurement>` in `PreMarketInputs`, evaluated `meas.offset_ms.unsigned_abs()` directly, and rejected measurements with `round_trip_delay_ms > MAX_SNTP_ROUND_TRIP_DELAY_MS` (1000ms). | `premarket.rs`, `net.rs` · `r3_2_premarket_uses_sntp_offset_not_elapsed_time_and_rejects_high_rtt` |

### Should-Fix & Minor Items (5/5 Resolved)

| # | Area | Review Finding | Resolution | File(s) & Proof Test |
| --- | --- | --- | --- | --- |
| **R3-3** | Holiday Calendar | `config/holidays.toml` had only 4 2026 dates, no 2027 dates, no BFO/CDS entries, no Diwali Muhurat session (`2026-11-08`), and no missing-year warning. | Populated `config/holidays.toml` from official 2026 & 2027 NSE (`NSE/CMTR/71775`), CDS (`CD71962`), BSE/BFO, and MCX circulars (including 2026/2027 Diwali Muhurat sessions and MCX partial sessions), added `covered_years` + `has_coverage_for_year(year)` on `MarketCalendar`, and surfaced a `holiday_calendar` pre-market warning when the current year has no coverage. | `config/holidays.toml`, `kite_ws.rs`, `premarket.rs` · `r3_3_r3_4_r3_5_holidays_2026_2027_first_download_guards_and_quarantined_duplicates` |
| **R3-4** | First Instrument Download Guard | Default `min_instruments = 100` accepted a 100-row NSE-only first download. | Raised production default `min_instruments` to `10_000` and added per-exchange minimums (`min_per_exchange`: NSE ≥ 1000, NFO ≥ 1000, BSE ≥ 500, MCX ≥ 100) checked on every download including the first. | `instruments.rs` · `r3_3_r3_4_r3_5_holidays_2026_2027_first_download_guards_and_quarantined_duplicates` |
| **R3-5** | Conflicting Duplicate Instruments | Conflicting duplicates (e.g. lot sizes 50 vs 75) kept the first row and saved silently. | Quarantined conflicting duplicate tokens out of `report.instruments` so they are never saved to SQLite or tradable, and surfaced `instrument_conflicting_duplicates` as a visible `instruments` pre-market warning. | `instruments.rs`, `premarket.rs` · `r3_3_r3_4_r3_5_holidays_2026_2027_first_download_guards_and_quarantined_duplicates` |
| **R3-M1** | `SystemCommandRunner` Stdin | Inherited parent stdin so an interactive prompt hung until timeout. | Set `.stdin(Stdio::null())` on spawned CLI processes so stdin reads hit EOF immediately. | `kite_cli.rs` · `r3_m1_m2_cli_stdin_null_and_oauth_state_binding` |
| **R3-M2** | OAuth Login `state` & Pinning | Login flow lacked a per-attempt `state` binding parameter. | Added `generate_oauth_state()`, `KiteSessionManager::build_login_url_with_state` (using Kite Connect v3 `redirect_params=state%3D...`), and `OAuthCallbackListener::wait_for_request_token_with_state` / `parse_oauth_callback_target_with_state`, plus documented pre-configuring `expected_user_id` before first sign-in in `config/defaults.toml`. | `session.rs`, `net.rs`, `config/defaults.toml` · `r3_m1_m2_cli_stdin_null_and_oauth_state_binding`, `real_loopback_oauth_callback_and_sntp_udp_round_trip` |

---

## 6. Round 4 Pre-Live Hardening (4/4 Resolved)

| # | Area | Review Finding | Resolution | File(s) & Proof Test |
| --- | --- | --- | --- | --- |
| **R4-1** | Index Duplicate Handling | Quarantining on any field difference removed indices like `NIFTY 50` when listed under both `INDICES` and `NSE-INDICES` segments. | Restricted quarantine strictly to differences in trading-critical fields (`exchange`, `tradingsymbol`, `instrument_type`, `lot_size`, `tick_size`, `expiry`, `strike`); metadata-only duplicates prefer and retain the `INDICES` segment row. | `instruments.rs` · `r4_1_index_duplicate_segment_keeps_indices_row_while_quarantining_trading_conflicts` |
| **R4-2** | Clock Measurement Freshness | A 2-day-old SNTP measurement still returned `Ready` in Live mode. | Stored `measured_utc` (`T4`) on `SntpMeasurement` and added `MAX_CLOCK_MEASUREMENT_AGE_SECS` (`300s`) in `run_premarket_checks`, halting Live automation (and warning in Paper) on stale measurements. | `net.rs`, `premarket.rs` · `r4_2_r4_3_r4_4_stale_clock_missing_calendar_and_unconfirmed_muhurat_warnings` |
| **R4-3** | Missing Calendar Warning | `calendar: None` in Live mode returned `Ready` with no warning. | Emitted a `holiday_calendar` `CheckStatus::Warn` whenever `inputs.calendar` is `None`. | `premarket.rs` · `r4_2_r4_3_r4_4_stale_clock_missing_calendar_and_unconfirmed_muhurat_warnings` |
| **R4-4** | Unconfirmed Muhurat Timings | 2026 & 2027 Diwali Muhurat timings (`18:00–19:00`) are provisional until official exchange circulars publish exact hours. | Added `confirmed` flag to `SpecialSession` & `config/holidays.toml` (`confirmed = false` on 2026-11-08 & 2027-10-29 Muhurat entries), `MarketCalendar::upcoming_unconfirmed_sessions`, and a 14-day advance pre-market warning. | `config/holidays.toml`, `kite_ws.rs`, `premarket.rs` · `r4_2_r4_3_r4_4_stale_clock_missing_calendar_and_unconfirmed_muhurat_warnings` |

---

## 7. Round 5 Architecture & Code Review Fixes (5/5 Resolved)

| # | Priority | Area | Review Finding | Resolution | File(s) & Proof Test |
| --- | --- | --- | --- | --- | --- |
| **R5-1** | **P0** | `KiteCliAdapter` Order Syntax | `modify_order` and `cancel_order` passed the order ID positionally, whereas installed `kite 0.2.8` requires `--order-id <ORDER_ID>`. | Updated both argument builders to pass `--order-id <ORDER_ID>`, added `with_config_path`, and added an always-on CLI contract test invoking the real installed `kite` executable in offline dry-run mode for place, modify, and cancel. | `kite_cli.rs` · `r5_1_kite_cli_contract_against_installed_binary_place_modify_cancel` |
| **R5-2** | **P0** | `KiteCliAdapter` Account Identity | `session_info()` returned `user_id: None` on `doctor` success and never verified the authenticated Kite account before live mutations. | Added `with_expected_user_id`, `fetch_authenticated_user_id` (`kite --json user profile`), and `ensure_verified_live_identity` — populating `user_id` in `session_info()` and refusing live `place`/`modify`/`cancel` whenever `expected_user_id` is unset, missing, or mismatched. | `kite_cli.rs` · `r5_2_cli_account_identity_blocks_missing_unpinned_or_mismatched_user` |
| **R5-3** | **P1** | `StalenessTracker` Monotonic Freshness | Negative elapsed durations (`now_utc < last_tick_utc` on clock rollback) were treated as `Fresh` and feed-healthy. | Added monotonic `Instant` tracking (`record_tick_mono`, `record_heartbeat_mono`, `freshness_mono`, `is_feed_healthy_mono`, `is_stale_mono`, plus `last_tick_utc` for audit) and made UTC helpers reject negative elapsed durations fail-closed as `Stale` / unhealthy. | `kite_ws.rs` · `r5_3_r5_4_monotonic_freshness_rejects_future_ticks_and_unconfirmed_sessions_halt_automation` |
| **R5-4** | **P1** | Unconfirmed Market Sessions | `is_within_market_hours_ist` still treated unconfirmed provisional sessions (`confirmed = false`) as active market hours. | Added explicit `MarketHoursStatus::UncertainProvisional`, `TickFreshness::UncertainMarketHours` (`is_stale == true`), and Live pre-market `HaltAutomation` on any unconfirmed special session date so automation never relies on provisional timings. | `kite_ws.rs`, `premarket.rs` · `r5_3_r5_4_monotonic_freshness_rejects_future_ticks_and_unconfirmed_sessions_halt_automation` |
| **R5-5** | **P1** | Order Acknowledgement Integrity | Neither adapter validated returned ack `order_id` format or checked that `modify`/`cancel` ack IDs matched the requested `broker_order_id`. | Added shared `validate_ack_order_id` used across `place_order`, `modify_order`, and `cancel_order` in both `KiteConnectAdapter` and `KiteCliAdapter`, routing missing, malformed, or mismatched IDs to `BrokerError::AmbiguousNetwork` (exit 7 → reconciliation). | `kite_connect.rs`, `kite_cli.rs` · `r5_5_order_ack_validates_format_and_matching_id_on_both_adapters` |

---

## 8. Round 6 Pre-Live Hardening (3/3 Resolved)

| # | Area | Review Finding | Resolution | File(s) & Proof Test |
| --- | --- | --- | --- | --- |
| **R6-1** | `StalenessTracker` macOS Sleep Guard | On macOS `std::time::Instant` pauses during sleep, so 1 hour of sleep with +1s monotonic elapsed looked `Fresh` and feed-healthy. | Required BOTH monotonic `Instant` AND wall-clock UTC elapsed durations to agree within `0..=threshold` in `freshness_mono` and `is_feed_healthy_mono(now_utc, now_mono)`. Simulated 1h sleep returns `Stale` & unhealthy. | `kite_ws.rs` · `r5_3_r5_4_monotonic_freshness_rejects_future_ticks_and_unconfirmed_sessions_halt_automation` |
| **R6-2** | Provisional 2027 Exchange Calendars | Unverified 2027 MCX and CDS dates were only noted in a comment, so Live pre-market on `2027-01-04` returned `Ready`. | Added `[[provisional_calendars]]` (`MCX` & `CDS` 2027) to `config/holidays.toml`, `MarketCalendar::provisional_exchanges_for_year(year)`, and a `holiday_calendar` pre-market warning naming provisional exchanges. | `config/holidays.toml`, `kite_ws.rs`, `premarket.rs` · `r5_3_r5_4_monotonic_freshness_rejects_future_ticks_and_unconfirmed_sessions_halt_automation` |
| **R6-M1** | Installed CLI Contract Test | Passed silently if `kite` binary was absent from `PATH`. | Printed an explicit `SKIPPED ...` diagnostic when absent and the verified `kite --version` when executed. | `phase_1b_review.rs` · `r5_1_kite_cli_contract_against_installed_binary_place_modify_cancel` |

---

## 9. Round 7 Interface-Freeze Fixes (6/6 Resolved)

| # | Priority | Area | Review Finding | Resolution | File(s) & Proof Test |
| --- | --- | --- | --- | --- | --- |
| **R7-1** | **P1** | `StalenessTracker` API Consistency | `stale_tokens()` and `is_feed_healthy()` were wall-clock-only while `freshness_mono()` and `is_feed_healthy_mono()` were dual-clock, allowing contradictory answers across consumers. | Made dual-clock `(now_utc, now_mono)` the default signature across `freshness`, `is_stale`, `stale_tokens`, and `is_feed_healthy`; explicitly isolated wall-clock-only helpers under `*_utc_replay` names for offline replay/tests. | `kite_ws.rs` · `r5_3_r5_4_monotonic_freshness_rejects_future_ticks_and_unconfirmed_sessions_halt_automation` |
| **R7-2** | **P1** | `KiteCliAdapter` Account-Scoped Reads | `fetch_margins`, `fetch_orders`, `fetch_trades`, `fetch_positions`, and `fetch_holdings` executed without checking authenticated account identity. | Added `ensure_verified_account_identity()` guard before all 5 account-scoped reads (requiring `expected_user_id` and matching `kite --json user profile`) while keeping market-data `fetch_quote_raw` free of extra profile calls. | `kite_cli.rs` · `r7_2_cli_account_scoped_reads_verify_identity_while_market_quotes_stay_lightweight` |
| **R7-3** | **P2** | Provisional Calendar Semantics | `market_hours_status_ist` returned definitive `Closed` for provisional exchange calendars (e.g. MCX on `2027-03-10 11:30 IST`), which could suppress stale-price detection. | Scoped `UncertainProvisional` (`TickFreshness::UncertainMarketHours`) on provisional exchange-years strictly to dates listed as holidays or special sessions, while regular weekdays return `Open` inside standard hours (so tick age decides) and `Closed` outside standard hours. | `kite_ws.rs` · `r5_3_r5_4_monotonic_freshness_rejects_future_ticks_and_unconfirmed_sessions_halt_automation` |
| **R7-M1** | Minor | Release CI CLI Contract Gate | Installed CLI contract test passed silently when `kite` was absent. | Added `OM_REQUIRE_KITE_CLI=1` env gate causing a hard test failure if `kite` is unavailable in release CI. | `phase_1b_review.rs` · `r5_1_kite_cli_contract_against_installed_binary_place_modify_cancel` |
| **R7-M2** | Minor | Isolated CLI Contract Temp Config | CLI contract test reused a fixed `/tmp` filename. | Generated a unique temp config path per run via `Uuid::now_v7()`. | `phase_1b_review.rs` · `r5_1_kite_cli_contract_against_installed_binary_place_modify_cancel` |
| **R7-M3** | Minor | Phase 1D Integration Contract | Document which freshness & OAuth APIs Phase 1D consumers must use. | Documented mandatory dual-clock freshness and state-bound OAuth APIs on `StalenessTracker` rustdoc and in `docs/DESIGN.md` Phase 1D roadmap. | `kite_ws.rs`, `docs/DESIGN.md` |

---

## 10. Round 8 Final Sign-Off Refinement & Documentation Audit (`v0.3`)

- **Provisional weekday scoping (`R7-3` refinement):** On provisional exchange-years (`[[provisional_calendars]]`), `market_hours_status_ist` now returns `UncertainProvisional` strictly on listed holidays/special sessions while regular weekdays return `Open`/`Closed` so live tick freshness decides (preventing an all-year MCX/CDS RSK-10 stale block in Paper and Live modes). Verified on `2027-01-04 11:00 IST` (`Fresh`), `2027-01-05 03:00 IST` (`MarketClosed`), and `2027-03-10 11:30 IST` (`UncertainMarketHours`).
- **Rustdoc & Documentation Sync:** Updated `StalenessTracker`, `ClientTag`, `InstrumentParseReport`, and `KiteCliAdapter` rustdocs, synced physical SQLite schema diagrams to `migrations.rs`, reconciled `DESIGN.md` / `DECISIONS.md` / `design-visual.html` / `README.md`, and added `docs/IMPLEMENTATION-STATUS.md`, `docs/DEVELOPMENT.md`, and `docs/PREMARKET-CHECKS.md`.
- **Outstanding Non-Blocking Item (`kite_cli.rs`):**
  - **R8-1 — Open, non-blocking for Phase 1C.** An unpinned Paper-mode `KiteCliAdapter` can report `SessionState::SignedIn` in `session_info()` while account-scoped reads require a pinned `expected_user_id` (`crates/om-broker/src/kite_cli.rs`). Align Paper-mode session readiness with account-scoped identity requirements before Phase 1D daemon integration.
- **Sign-Off Boundary:** Phase 1B (`v0.3` / `phase1B`, `67 passed, 0 failed, 2 ignored`, `OM_REQUIRE_KITE_CLI=1` passing against installed `kite 0.2.8`) is **signed off for Phase 1C**; Live trading enablement remains gated on `L-1`–`L-5` in [DECISIONS.md](../DECISIONS.md).
