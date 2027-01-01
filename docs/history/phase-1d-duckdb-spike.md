# Phase 1D-0 — Isolated DuckDB & Parquet Feasibility Spike

- **Date:** 2027-01-01
- **Branch:** `phase-1d`
- **Related ADR:** [`ADR-23`](../DECISIONS.md) (`om-market-history` decoupled analytical storage contract)
- **Verdict:** ✅ **Feasible — proceed with `om-market-history-duckdb` in Phase 1D-3, kept outside `workspace.default-members`.**

---

## 1. Objective

Validate DuckDB Rust bindings, build impact, exact decimal/timestamp semantics, concurrent ingestion + query behaviour, and atomic partitioned Parquet persistence in a throwaway isolated crate **before** committing DuckDB into the OM workspace.

## 2. Environment & Dependency Footprint

- **Host:** macOS arm64 (Apple Silicon)
- **Crate spec:** `duckdb = { version = "1.1", features = ["bundled", "chrono", "parquet"] }`
- **Resolved versions:** `duckdb v1.20001.0`, `libduckdb-sys v1.20001.0`, `arrow v60.3.0`
- **Transitive dependency count:** **184 crates** (includes C++ DuckDB amalgamation, Arrow, `aws-lc-sys`, `ureq`)

## 3. Empirical Measurements

| Check | Result | Measurement / Evidence |
| --- | --- | --- |
| Cold debug build (`cargo build`) | ✅ Pass (heavy) | **`76.70s` wall-clock** (`553.28s` user CPU, `49.78s` sys) |
| Warm incremental rebuild (touch `main.rs`) | ✅ Pass | **`1.03s` wall-clock** |
| Exact `DECIMAL(18, 4)` + UTC microsecond `TIMESTAMP` | ✅ Pass | `83.1225` (CDS 4-decimal tick) and `2026-07-15 04:30:00.123456` round-tripped verbatim via `CAST(... AS VARCHAR)` and `strftime` |
| Concurrent ingestion + analytical reads | ✅ Pass | 500 ticks via `Connection::try_clone()` + `appender` concurrently with 40 reader `SELECT` queries completed in **`250.37ms`** with zero lock errors |
| Atomic partitioned ZSTD Parquet + crash reopen | ✅ Pass | `COPY (...) TO '.../ticks.parquet.tmp' (FORMAT PARQUET, COMPRESSION ZSTD)` + atomic `fs::rename` → `exchange=NSE/date=2026-07-15/ticks.parquet` (500 rows verified via `read_parquet`), followed by `CHECKPOINT`, drop, and reopen confirming **501 rows** durable in DuckDB |

## 4. Guardrails Confirmed for Phase 1D-3

1. **Workspace isolation is mandatory:** Pulling 184 crates and a 77-second cold C++ compile into the default workspace would destroy the ~2-second feedback cycle for `om-domain`, `om-storage`, `om-broker`, `om-risk`, `om-core`, and `tt`. Keeping `crates/om-market-history-duckdb` excluded from `[workspace] default-members` (and feature-gated in `om-core`) preserves fast daily builds while still allowing full verification (`cargo test -p om-market-history-duckdb`).
2. **Exact decimal extraction:** Read `DECIMAL(18, 4)` columns as exact decimal strings (`CAST(col AS VARCHAR)`) parsed via `rust_decimal::Decimal::from_str_exact` (never `f64`), matching `AGENTS.md` zero-float rules.
3. **Atomic Parquet writes:** Always export to a sibling `.tmp` file, `sync_all()` / flush, and atomically rename into `exchange=<EX>/date=<YYYY-MM-DD>/` so a mid-write crash never leaves a corrupt Parquet partition.
4. **Explicit durability & off-path ingestion:** Run the DuckDB appender on a dedicated bounded background worker off the live tick/execution path; flush/checkpoint explicitly on rotation and graceful shutdown.
