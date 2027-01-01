# Phase 1F — CLI-First Operational Hardening & Multi-Model Review Record

- **Branch:** `phase-1f` (branched cleanly off `main` @ `5ee38f4`)
- **Date:** 2027-01-01
- **Status:** Implemented, locally verified, and **APPROVED by both Claude CLI and Codex CLI (0 blocking, 0 P2)** on tree `2d2dd24bbf0f`. Awaiting explicit operator sign-off & PR merge.
- **Scope Adjustment (Explicit Operator Approval):** `ACT-6` (multi-leg basket rejection) was deferred to **Release 2** alongside `ORD-9`/`ORD-10` so Phase 1F ships without a partial basket state machine; `docs/spec/functional-specification.md` marks `ACT-6` as `R2 exit`.

---

## 1. Deliverables Summary

| Area | Key Implementation | Primary Files |
| --- | --- | --- |
| **Safe EOD Prior-Day Orders** | Prior-day `Day` orders absent from today's broker book are flagged unverified rather than silently guessed as zero-fill; explicit audited `tt order resolve-eod` validates prior-day `Day` eligibility, complete broker order list (`unsupported_count == 0`), and broker absence before terminal closure | `crates/om-core/src/reconciler/eod.rs`, `crates/om-core/src/actor/commands/orders.rs` |
| **Durable IST-Date Accepted Diffs (Migration 005)** | `accepted_position_diffs` scoped by `ist_date`, committed atomically with `resume`, immediately pruned on resolution, rolled over during continuous runs, and protected by a fail-closed clean-shutdown sentinel (`__SESSION_CLEAN__`) | `crates/om-storage/src/migrations.rs`, `crates/om-storage/src/ledger/state_blobs.rs`, `crates/om-core/src/actor/runtime.rs`, `crates/om-core/src/reconciler/cycle.rs` |
| **Paper Engine Delta Journal & O(1) Off-Lock Export** | Checksummed append-only `.journal.ndjson` with `generation_id` binding, torn-tail crash recovery, 2-crash stale-journal retirement, automatic compaction, and off-lock disk materialization verified against `generation_id` + `expected_journal_seq` | `crates/om-risk/src/paper/{persistence.rs,mod.rs}` |
| **Idle & Manual Trading Lock (`SEC-2`)** | Durable `trading_lock_state` table (Migration 005), idle timeout (`operations.idle_lock_timeout_secs`), manual `tt risk lock`/`unlock`, OS device authentication (`MacOsDeviceAuthenticator` via `Security.framework`), fail-closed startup timeout, withdrawal of queued entries on lock & recovery while preserving Halt/Cancel/Flatten | `crates/om-core/src/actor/lock_state.rs`, `crates/om-core/src/device_auth.rs`, `crates/om-core/src/actor/commands/risk.rs` |
| **Encrypted Backups & Disaster-Recovery Restore (`SEC-3`)** | Off-actor AES-256-GCM (HKDF-SHA256) binary-framed backups bundling SQLite `VACUUM INTO` + signed anchor + shared-checkpoint Paper snapshot (`seq_after == seq_before`), strict no-clobber & protected-home checks, `PRAGMA integrity_check` + audit-chain verify, offline `om-core --restore` with exclusive home lock, `.restore-in-progress.json` / `.restore-prev-*` recoverable cutover, disaster-recovery halt, `RiskCheck`/`Submitting` -> `Unknown` promotion, and active Flatten abandonment | `crates/om-storage/src/backup.rs`, `crates/om-core/src/main.rs`, `crates/om-core/src/actor/mod.rs` |
| **Live Non-Blocking OAuth & Feed Supervision** | Off-actor `KiteOAuthSessionController` on configurable `OM_KITE_CALLBACK_PORT` (default `8787`), unified `KiteSessionManager` Keychain bundle, logout epoch serialization preventing late callbacks from persisting tokens, `ExchangedKiteSession` bound to `(account_id, mode)` with Keychain pin revalidation, live feed `supervise_feed`, `om-core --store-kite-credentials`, and audited login/logout via private `Mailbox::post_internal` | `crates/om-core/src/session_ctl.rs`, `crates/om-broker/src/session.rs`, `crates/om-core/src/market_data/kite_feed.rs`, `crates/om-core/src/actor/mailbox.rs` |
| **Exact-Decimal Margin Estimation** | `KiteConnectAdapter::estimate_margin` (`POST /margins/orders`) using lossless `Box<serde_json::value::RawValue>` decimal serialization/parsing, zero floats, duplicate-key rejection | `crates/om-broker/src/kite_connect.rs` |
| **Daily Instrument Diffs & `tt` CLI Ergonomics** | Daily instrument diffs & quarantined duplicate tokens surfaced in `tt doctor` & `tt session premarket`; `tt` human tables/banners, `unsupported_count` incomplete coverage warning, `tt quote --depth` 5-level BID/ASK ladder, client-side relative backup path resolution | `crates/om-broker/src/premarket.rs`, `crates/tt/src/{commands.rs,render.rs}` |
| **Failure Drills, 10-Day Soak & `NFR-3` Endurance** | Executable `ACT-1..5` & `ACT-7..12` drills (including 50-order sliding-window rate-cap + exact exit priority for `ACT-11`), 10-day clock-advancing paper soak (0 unexplained diffs), sustained 3,000-instrument bounded-queue `NFR-3` test + release full-session 6.25-hour RSS endurance test | `crates/om-core/tests/{acceptance_drills.rs,soak_harness.rs,phase_1f_features.rs}`, `crates/tt/tests/cli.rs` |

---

## 2. Multi-Model Review Progression (Claude CLI + Codex CLI)

Every review ran against a locally verified git tree (`cargo fmt --check`, `cargo clippy --all-targets --locked --offline -- -D warnings`, `cargo test --locked --offline`, `cargo doc --no-deps --locked --offline`, `blueprint_index.py --check`, `traceability.py --check`, `check_links.py`).

| Round | Verified Tree | Claude Verdict | Codex Verdict | Highlights |
| --- | --- | --- | --- | --- |
| **1** | `9b3be09ca99b` | `CHANGES_REQUESTED` (`14` blocking) | `CHANGES_REQUESTED` (`25` blocking) | Off-actor OAuth & backup, home lock on `--restore`, Paper journal generation binding + torn-tail safety, `SEC-2` OS device auth + durable lock, safe EOD flagging + `resolve-eod`, `ACT-11` real 50-order burst, 10-day clock-advancing soak, `tt` `unsupported_count` & `--depth` fixes |
| **2** | `cca2eacbe57b` | `CHANGES_REQUESTED` (`3` blocking) | `CHANGES_REQUESTED` (`16` blocking) | Recoverable `.restore-in-progress.json` cutover + rollback preservation, Flatten abandonment on restore, Paper/SQLite shared quiescent checkpoint, OAuth logout epoch + private internal audit event, `RawValue` exact margin parsing, recovered-lock enforcement & fail-closed startup timeout |
| **3** | `4995f9d4175b` | **`APPROVED` (`0` blocking)** | `CHANGES_REQUESTED` (`11` blocking) | `resolve-eod` `unsupported_count` guard, startup `read_margins` for approved queued entries, OAuth mid-exchange logout serialization, 2-crash stale-journal retirement, `NFR-3` endurance harness |
| **4** | `479ff9c6fd20` | `CHANGES_REQUESTED` (`2` blocking) | `CHANGES_REQUESTED` (`13` blocking) | Both reviewers flagged premature `BasketCoordinator` (`ACT-6`) + missing process RSS measurement in `NFR-3` + 6 focused hardening items (`X1-3`, `X1-13`, `X1-18`, `X4-7`, `X4-8`, `C4-5`) |
| **5** | `2bd15809680c` | **`APPROVED` (`0` blocking, 3 P2)** | `PAUSED_RATE_LIMIT` -> resumed -> `CHANGES_REQUESTED` (`2` blocking) | Operator approved deferring `ACT-6` to R2; Codex rate-limit state saved cleanly and resumed skipping Claude; both converged on removing `paper_snapshot` from `Ledger::create_encrypted_backup` (`X1-13`/`C5-3`) and fixing `OLD.instrument` in the sentinel-clear test trigger (`X5-1`/`C5-1`) |
| **6** | `2d2dd24bbf0f` | **`APPROVED` (`0` blocking, 0 P2)** | **`APPROVED` (`0` blocking, 0 P2)** | Clean convergence across both independent reviewers with zero blocking and zero non-blocking findings |

---

## 3. Measured Verification Figures

- **Workspace verification (`2d2dd24bbf0f`):** `cargo fmt --all -- --check`, `cargo clippy --all-targets --locked --offline -- -D warnings`, `cargo test --locked --offline`, `cargo doc --no-deps --locked --offline`, `scripts/blueprint_index.py --check`, `scripts/traceability.py --check`, `scripts/check_links.py` — **all passed**.
- **Full-session `NFR-3` endurance & RSS check (`--release --locked --offline -p om-core --test soak_harness -- --ignored nfr3_full_session --nocapture`):**
  - Workload: `2,250` waves × `3,000` instruments = **`6,750,000` ticks** spanning **`375` simulated minutes (6.25-hour full NSE session)** and `375` 1-minute candle rollovers.
  - Result: **`13.89s` elapsed**, **`0` dropped ticks**, **`0` write errors**, flat retained store cardinality (`3,000 == 3,000`).
  - Process RSS (`ps -o rss=`): **`15.5 MiB`** (warm-up, wave 30) -> **`15.5 MiB`** (`+0.0 MiB`, midpoint) -> **`15.9 MiB`** (**`+0.5 MiB`**, end; well below `64 MiB` ceiling).
- **Pre-live gates remaining (unchanged):** Live 6-hour wall-clock Kite WebSocket feed soak and live readiness checks `L-1`–`L-5` in [DECISIONS.md](../DECISIONS.md) remain required before live trading.
