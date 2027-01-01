# OM — Pre-Market Checks Reference (`ACC-3`, `ACC-6`, `NFR-8`)

[Home](../README.md) · [Interactive visual blueprint](https://puneetvyas.github.io/OM/design-visual.html) · [Design](DESIGN.md) · [Decisions](DECISIONS.md)

Authoritative specification of the 7-point pre-market readiness evaluator implemented in [`crates/om-broker/src/premarket.rs`](../crates/om-broker/src/premarket.rs). `om-core` runs it for `tt doctor`. It passes no instrument differences or duplicates yet, so those two warnings cannot appear there.

---

## 1. Verdict Precedence (`PreMarketVerdict`)

`run_premarket_checks(&PreMarketInputs)` evaluates all 7 checks and derives one overall verdict in strict priority order:

1. **`HaltAutomation`** (`halt_automation == true`) — Automation **MUST** remain halted: triggered by clock drift `> 2000 ms` in **either Paper or Live**, by an unreachable/stale/high-RTT clock in **Live**, or by an unconfirmed special trading session occurring **today** in **Live**.
2. **`Blocked`** — One or more required checks returned `CheckStatus::Fail` (with `halt_automation == false`).
3. **`ReadyWithWarnings`** — Zero `Fail` checks, one or more `CheckStatus::Warn` checks.
4. **`Ready`** — All 7 checks returned `CheckStatus::Pass`.

---

## 2. Constants & Configurable Thresholds

| Constant / Config Key | Default | Location | Purpose |
| --- | ---: | --- | --- |
| `MAX_MARGIN_SNAPSHOT_AGE_SECS` | `300 s` (5 min) | `premarket.rs` | Rejects stale margin snapshots (also rejects timestamps >60s in future) |
| `MAX_CLOCK_MEASUREMENT_AGE_SECS` | `300 s` (5 min) | `premarket.rs` | Rejects stale SNTP measurements (also rejects timestamps >60s in future) |
| `MAX_SNTP_ROUND_TRIP_DELAY_MS` | `1000 ms` | `premarket/clock.rs` | Rejects high-RTT SNTP measurements (>±500ms asymmetric uncertainty) |
| `UNCONFIRMED_SESSION_WARN_HORIZON_DAYS` | `14 days` | `premarket.rs` | Advance warning window before unconfirmed special sessions (e.g., Muhurat Trading) |
| `operations.clock_warn_drift_ms` | `500 ms` | `config/defaults.toml` | `abs(offset_ms) >= 500ms` emits `Warn` |
| `operations.clock_halt_automation_drift_ms` | `2000 ms` | `config/defaults.toml` | `abs(offset_ms) > 2000ms` sets `Fail` + `halt_automation = true` (both Paper & Live) |

---

## 3. Seven Implemented Checks

| # | Check ID | Input(s) | `Pass` | `Warn` | `Fail` | `halt_automation` |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | `session` | `session`, `mode` | `session.mode == mode` and `SignedIn` | `session.mode == mode` and `ExpiringSoon` (≤30 min) | Mode mismatch, `Expired`, `SignedOutElsewhere`, or `Unauthenticated` | No (`Blocked`) |
| 2 | `static_ip` | `mode`, `observed_egress_ip`, `registered_static_ips` | Paper mode (not required, `OD-1`), or Live IP in registered list | — | Live mode with missing IP or IP not in registered list | No (`Blocked`) |
| 3 | `clock_drift` | `clock_measurement: Option<SntpMeasurement>`, `now_utc`, `config` | Fresh (`≤300s`, `≥-60s`), `rtt ≤ 1000ms`, `abs(offset_ms) < 500ms` | Paper: unreachable, stale, or high RTT (evaluated *before* drift, so a stale/high-RTT measurement with a large offset in Paper produces `Warn`); Any mode (fresh & valid RTT): `500ms ≤ abs(offset_ms) ≤ 2000ms` | Live: unreachable, stale (`>300s` or `<-60s`), or high RTT (`>1000ms`); Any mode (fresh & valid RTT): `abs(offset_ms) > 2000ms` | **Yes (`HaltAutomation`)** on any `Fail` |
| 4 | `instruments` | `instrument_master_valid_date`, `instrument_diff`, `instrument_conflicting_duplicates` | `valid_date == today_ist`, `diff.changed` empty (added/removed tokens alone do not warn), zero quarantined duplicates | Fresh for today, with non-empty `diff.changed` (lot/tick/expiry changes) and/or quarantined conflicting duplicate tokens | Missing (`None`) or `valid_date != today_ist` | No (`Blocked`) |
| 5 | `market_feed` | `feed_healthy: bool` | `true` (recent dual-clock heartbeat/tick) | — | `false` (disconnected or heartbeat timed out) | No (`Blocked`) |
| 6 | `margins` | `margins: Result<&MarginsSnapshot, &BrokerError>`, `now_utc`, `mode` | Fresh (`≤300s`, `≥-60s`), and in Live mode equity enabled with `available_cash > 0` or `net_available > 0` | — | Fetch error, stale snapshot, or Live equity disabled or both `available_cash <= 0` and `net_available <= 0` (including negative balances) | No (`Blocked`) |
| 7 | `holiday_calendar` | `calendar: Option<&MarketCalendar>`, `now_utc`, `mode` | Calendar loaded, covers current IST year, no provisional exchanges for year, no unconfirmed session within 14 days | `calendar: None`; year uncovered; any provisional exchange-year (`[[provisional_calendars]]`, evaluated globally); upcoming unconfirmed session (`1..=14` days); or unconfirmed session **today** in Paper mode | Unconfirmed special session (`confirmed = false`) occurring **today** in **Live** mode | **Yes (`HaltAutomation`)** on Live `Fail` |

---

## 4. Interaction with `market_hours::market_hours_status_ist` & `StalenessTracker`

> **Scope distinction:** The `holiday_calendar` pre-market check is evaluated **globally** across all loaded exchanges for the current IST year, whereas `market_hours_status_ist` and `StalenessTracker` are **exchange-specific**. Both `MCX` and `CDS` 2027 calendars are confirmed (`MCX/TRD/719/2026`, `NSE/CD/78114`), so `2027-01-04` returns `Pass`. When an exchange-year is marked provisional (tested with a synthetic 2028 calendar), `NSE` evaluates as `Open` on a regular weekday while the global `holiday_calendar` check returns `Warn`.

| Calendar Scenario | `holiday_calendar` Check | `market_hours_status_ist` | `StalenessTracker::freshness` |
| --- | --- | --- | --- |
| Confirmed trading weekday (in hours) | `Pass` | `Open` | `Fresh` / `Stale` / `NoTickReceived` by dual-clock tick age |
| Confirmed holiday or outside hours | `Pass` | `Closed` | `MarketClosed` (`is_stale = false`) |
| Provisional exchange-year (e.g., synthetic 2028 fixture), regular weekday in hours | `Warn` | `Open` | Dual-clock tick age decides (unlisted holidays naturally stall as `NoTickReceived`) |
| Provisional exchange-year, regular weekday outside hours | `Warn` | `Closed` | `MarketClosed` |
| Provisional exchange-year, date listed as holiday or special session | `Warn` | `UncertainProvisional` | `UncertainMarketHours` (`is_stale = true`) |
| Unconfirmed special session (`confirmed = false`, e.g., Diwali Muhurat) **today** | Paper: `Warn` · Live: `Fail` + **`HaltAutomation`** | `UncertainProvisional` | `UncertainMarketHours` (`is_stale = true`) |
