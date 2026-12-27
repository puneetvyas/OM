# OM — Decisions & Pre-Build Checklist

Tracks settled architectural decisions, pending owner decisions, and Zerodha API facts to verify before live trading.

## 1. Settled Decisions (from Functional Specification)

| ID | Decision | Rationale |
| --- | --- | --- |
| **ADR-01** | **Kite Connect** is the primary broker connection for live data, order updates, and automated orders. | Documented API, binary WebSocket ticks, postbacks, and clear compliance path. |
| **ADR-02** | **Kite CLI** is an optional secondary connection for reads, diagnostics, and manual fallback only. | Beta status and no published Zerodha policy permitting automated/scripted orders; hard-blocked for strategies, schedules, and alert rules (`ACT-12`). |
| **ADR-03** | **Single Core Service + Unified Risk Gate.** | Guarantees zero bypass paths across UI, CLI, scripts, and strategies; keeps credentials out of UI and strategy processes. |
| **ADR-04** | **Paper trading ships before live trading (R1 before R2).** | Validates order lifecycle, reconciliation, and risk controls without capital exposure. |
| **ADR-05** | **Personal & immediate family scope for v1.** | Offering to external users triggers broker partnership, exchange empanelment, order tagging, and SEBI RA obligations. |
| **ADR-06** | **Tech stack: Rust (`om-core`, `tt`), Tauri + TypeScript (desktop), Python (strategies), SQLite (ledger), Parquet + DuckDB (market history).** | Predictable low-latency core (<50 ms order path), single binary distribution, cross-platform desktop UI, familiar Python ecosystem for traders. |
| **ADR-07** | **10-State Order Lifecycle FSM (`PartiallyFilled` and `PartiallyCancelled` promoted to first-class states).** | Separates live partially-filled orders still resting on Zerodha (which remain modifiable and must be swept by `Halt`/`Flatten`) from terminal `Filled` (100% executed) and terminal `PartiallyCancelled` (`filled_qty > 0`, unfilled remainder cancelled/expired). |
| **ADR-08** | **Deferred `cancel_requested` latch for in-flight cancellations (`Submitting` / `Unknown`).** | Rejecting a cancel before `broker_order_id` arrives risks leaving an unwanted live order on the exchange once ACK lands. Persisting `cancel_requested = true` guarantees automatic `DELETE /orders` the instant `broker_order_id` is known via ACK or tag-match. |
| **ADR-09** | **Deterministic WS-Buffer-First Cold Rebuild of State Machine from Kite.** | On exit, crash, or reconnect, `om-core` boots in `RECONCILING` lock, promotes persisted `Submitting` rows to `Unknown`, connects & buffers WebSocket postbacks **before** fetching REST snapshots (`/orders`, `/trades`, `/positions`, `/holdings`, `/margins`, `/gtt`, plus throttled `/orders/{id}` for `mod_count`), drains WS monotonically, replays latched cancels, and halts on any unexplained mismatch. |
| **ADR-10** | **3-Tier Kite `tag` Reconciliation & Non-Terminal Escalated `Unknown`.** | Kite `tag` is correlation-only (max 20 alphanumeric chars: `OM<role><17-id>`, distinct per split child leg), not FIX `ClOrdID` idempotency. Only Tier-1 exact single `tag` matches auto-bind; Tier-3 tuple matches surface for manual review only. At 30s unmatched, `Unknown` escalates non-terminally (`Symbol Held`)—never falsely transitioning to terminal `NotFilled` during 09:15 IST exchange queue spikes. |
| **ADR-11** | **In-Flight `PendingCancel` / `PendingReplace` Overlays & `Flatten` Terminal Barrier.** | Tracks `pending_op` on live states (`Acknowledged` / `PartiallyFilled`). Modify reserves `max(old, new)` exposure and keeps the old live order on exchange reject. `Flatten` barrier-waits until every conflicting exit reaches a confirmed terminal state before recomputing net qty (`INT-7`) and sending close orders. |
| **ADR-12** | **Monotonic State Ranking, Out-of-Order WS Correlation & Direct IOC `PartiallyCancelled`.** | WS postbacks correlate by `client_tag` before HTTP `200` ACK binds `broker_order_id`, allowing direct `Submitting → PartiallyFilled \| Filled \| PartiallyCancelled` and `Acknowledged → PartiallyCancelled` (IOC partial fill), while rejecting any lower-rank backward state regression. |
| **ADR-13** | **Empty-DB Cold Boot Enters `HALTED` + Tag-First `EXTERNAL` Deduplication.** | Kite cannot reconstruct unsent local intents, unsent cancel latches, BOD capital baseline, strategy tags, or prior `is_halted`. Hydrating an empty SQLite DB therefore intentionally boots into `HALTED` for explicit operator review. Reconciliation always matches `client_tag` before classifying external orders (`ACT-9`) across all post-broker states. |

---

## 2. Owner Decisions (Signed Off — Dec 27, 2026)

- [x] **OD-1 · Static IP Hosting:** Local machine for R1–R2 (paper mode requires no static IP); private server support planned for R3 unattended strategies.
- [x] **OD-2 · Target Scope:** Strictly personal & immediate family for v1 (no multi-tenant / commercial features).
- [x] **OD-3 · Initial Markets Priority:** All Zerodha segments modeled cleanly from R1 (`NSE`, `BSE`, `NFO`, `CDS`, `MCX`), starting with paper trading & monitoring.
- [x] **OD-4 · Opening Risk Limits:** Approved proposed defaults (stored in `config/defaults.toml`):
  - Order size: `10%` of start-of-day capital (`RSK-1`)
  - Limit price band: `3%` equity / `20%` options (`RSK-2`)
  - Risk-to-stop per trade: `1%` of capital (`RSK-3`)
  - Daily loss limit: `3%` of capital (`RSK-4`)
  - Max margin utilisation: `80%` (`RSK-5`)
  - Single-underlying exposure: `25%` (`RSK-6`)
  - Duplicate order window: `3 s` (`RSK-7`)
  - Internal order rate cap: `8/s`, `1,000/day` (`RSK-8`, `RSK-9`)
  - Stale price threshold: `5 s` (`RSK-10`)
- [x] **OD-5 · Data Retention:** `8 years` ledger/audit retention (to confirm with accountant before R2 live); `30 days` default for raw ticks.
- [x] **OD-6 · Tech Stack Confirmation:** Approved **Rust (`om-core`, `tt`) + Tauri/TypeScript + SQLite + DuckDB/Parquet + Python strategies**.

---

## 3. Zerodha API Facts to Verify Manually (Before R2 Live)

Because Zerodha's API documentation blocks automated scraping, confirm these points directly in the browser/support docs before R2 live trading:

- [ ] **Z-1:** Whether Kite CLI is permitted for scripted orders and whether the static IP requirement applies to it.
- [ ] **Z-2:** Whether order modifications and cancellations count toward the 10 orders/second rate limit.
- [ ] **Z-3:** Current daily order cap (`5,000` per Kite CLI guide vs. `3,000` in earlier Zerodha notes).
- [ ] **Z-4:** Market order and validity restrictions for MCX commodity contracts via API.
- [ ] **Z-5:** Current API support for mutual funds, MTF (margin trading), and broker-hosted alerts.
- [ ] **Z-6:** Historical candle retention by interval and availability of expired F&O contracts.
- [ ] **Z-7:** Availability of an official Zerodha sandbox / test environment.
- [ ] **Z-8:** Whether the static IP requirement applies to GTT trigger orders, position conversions, and cancellations.
