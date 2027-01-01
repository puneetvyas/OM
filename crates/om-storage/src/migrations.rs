use rusqlite::Connection;

const MIGRATION_001_INIT: &str = r#"
CREATE TABLE IF NOT EXISTS schema_migrations (
    version     INTEGER PRIMARY KEY,
    applied_utc TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS accounts (
    account_id      TEXT PRIMARY KEY,
    label           TEXT NOT NULL,
    color_hex       TEXT NOT NULL,
    mode_default    TEXT NOT NULL CHECK (mode_default IN ('paper', 'live')),
    bod_capital_dec TEXT NOT NULL,
    is_halted       INTEGER NOT NULL DEFAULT 0 CHECK (is_halted IN (0, 1)),
    halt_reason     TEXT,
    updated_utc     TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS instruments (
    instrument_token INTEGER NOT NULL,
    valid_date       TEXT NOT NULL,
    exchange         TEXT NOT NULL,
    tradingsymbol    TEXT NOT NULL,
    name             TEXT,
    expiry           TEXT,
    strike_dec       TEXT,
    lot_size         INTEGER NOT NULL,
    tick_size_dec    TEXT NOT NULL,
    PRIMARY KEY (instrument_token, valid_date)
);

CREATE TABLE IF NOT EXISTS strategy_versions (
    strategy_id      TEXT NOT NULL,
    version          TEXT NOT NULL,
    code_fingerprint TEXT NOT NULL,
    settings_json    TEXT NOT NULL,
    approved_live    INTEGER NOT NULL DEFAULT 0,
    paper_summary    TEXT,
    created_utc      TEXT NOT NULL,
    PRIMARY KEY (strategy_id, version)
);

CREATE TABLE IF NOT EXISTS orders (
    internal_id        TEXT PRIMARY KEY,
    parent_internal_id TEXT,
    request_id         TEXT,
    client_tag         TEXT NOT NULL UNIQUE,
    broker_order_id    TEXT,
    account_id         TEXT NOT NULL REFERENCES accounts(account_id),
    mode               TEXT NOT NULL CHECK (mode IN ('paper', 'live')),
    source_json        TEXT NOT NULL,
    role               TEXT NOT NULL,
    exchange           TEXT NOT NULL,
    tradingsymbol      TEXT NOT NULL,
    instrument_token   INTEGER NOT NULL,
    side               TEXT NOT NULL,
    product            TEXT NOT NULL,
    order_type         TEXT NOT NULL,
    validity_json      TEXT NOT NULL,
    quantity           INTEGER NOT NULL,
    filled_quantity    INTEGER NOT NULL DEFAULT 0,
    price_dec          TEXT,
    trigger_price_dec  TEXT,
    mkt_prot_json      TEXT,
    state              TEXT NOT NULL,
    pending_op_json    TEXT NOT NULL,
    cancel_requested   INTEGER NOT NULL DEFAULT 0 CHECK (cancel_requested IN (0, 1)),
    mod_count          INTEGER NOT NULL DEFAULT 0,
    broker_sub_status  TEXT,
    reject_plain       TEXT,
    reject_raw         TEXT,
    version            INTEGER NOT NULL DEFAULT 1,
    submitted_utc      TEXT,
    created_utc        TEXT NOT NULL,
    updated_utc        TEXT NOT NULL,
    UNIQUE (account_id, request_id)
);

CREATE INDEX IF NOT EXISTS idx_orders_broker_id ON orders(broker_order_id);
CREATE INDEX IF NOT EXISTS idx_orders_state ON orders(account_id, state);

CREATE TABLE IF NOT EXISTS order_events (
    event_id     INTEGER PRIMARY KEY AUTOINCREMENT,
    internal_id  TEXT NOT NULL REFERENCES orders(internal_id),
    from_state   TEXT,
    to_state     TEXT NOT NULL,
    event_label  TEXT NOT NULL,
    detail_json  TEXT NOT NULL,
    created_utc  TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS fills (
    fill_id            TEXT PRIMARY KEY,
    internal_id        TEXT NOT NULL REFERENCES orders(internal_id),
    broker_order_id    TEXT NOT NULL,
    broker_trade_id    TEXT NOT NULL,
    qty                INTEGER NOT NULL,
    price_dec          TEXT NOT NULL,
    est_charges_dec    TEXT NOT NULL,
    actual_charges_dec TEXT,
    filled_utc         TEXT NOT NULL,
    UNIQUE (broker_order_id, broker_trade_id)
);

CREATE TABLE IF NOT EXISTS position_snapshots (
    snapshot_id      INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id       TEXT NOT NULL REFERENCES accounts(account_id),
    mode             TEXT NOT NULL,
    instrument_token INTEGER NOT NULL,
    exchange         TEXT NOT NULL,
    tradingsymbol    TEXT NOT NULL,
    product          TEXT NOT NULL,
    quantity         INTEGER NOT NULL,
    avg_price_dec    TEXT NOT NULL,
    captured_utc     TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS risk_decisions (
    decision_id    TEXT PRIMARY KEY,
    internal_id    TEXT NOT NULL REFERENCES orders(internal_id),
    result         TEXT NOT NULL CHECK (result IN ('PASS', 'WARN', 'BLOCK')),
    rules_json     TEXT NOT NULL,
    snapshot_json  TEXT NOT NULL,
    override_note  TEXT,
    decided_utc    TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS audit_log (
    seq          INTEGER PRIMARY KEY AUTOINCREMENT,
    event_type   TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    prev_hash    TEXT NOT NULL,
    entry_hash   TEXT NOT NULL,
    created_utc  TEXT NOT NULL
);
"#;

const MIGRATION_002_INSTRUMENT_METADATA: &str = r#"
ALTER TABLE instruments ADD COLUMN instrument_type TEXT NOT NULL DEFAULT '';
ALTER TABLE instruments ADD COLUMN segment         TEXT NOT NULL DEFAULT '';
"#;

/// Additive Migration 003: durable Phase 1C risk config rollover, Flatten session crash recovery,
/// and offline Paper Engine snapshot state.
pub const MIGRATION_003_RISK_AND_PAPER_STATE: &str = r#"
CREATE TABLE IF NOT EXISTS risk_config_state (
    account_id                TEXT PRIMARY KEY,
    active_risk_json          TEXT NOT NULL,
    pending_effective_ist_date TEXT,
    pending_risk_json         TEXT,
    updated_utc               TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS flatten_sessions (
    flatten_id                TEXT PRIMARY KEY,
    account_id                TEXT NOT NULL,
    mode                      TEXT NOT NULL,
    status                    TEXT NOT NULL,
    state_json                TEXT NOT NULL,
    created_utc               TEXT NOT NULL,
    updated_utc               TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_flatten_sessions_account_status
    ON flatten_sessions(account_id, status);

CREATE TABLE IF NOT EXISTS paper_snapshots (
    account_id                TEXT PRIMARY KEY,
    snapshot_json             TEXT NOT NULL,
    updated_utc               TEXT NOT NULL
);
"#;

/// Every order reads recent submissions and today's count. Without these, both reads slow down as the
/// ledger grows.
const MIGRATION_004_ORDER_TIME_INDEXES: &str = r#"
CREATE INDEX IF NOT EXISTS idx_orders_submitted ON orders(account_id, mode, submitted_utc);
CREATE INDEX IF NOT EXISTS idx_orders_created ON orders(account_id, mode, created_utc);
"#;

/// Additive Migration 005: durable IST-date-scoped operator-accepted intraday position differences
/// and persistent trading lock state (`SEC-2`) across restarts.
const MIGRATION_005_ACCEPTED_POSITION_DIFFS: &str = r#"
CREATE TABLE IF NOT EXISTS accepted_position_diffs (
    account_id    TEXT NOT NULL,
    mode          TEXT NOT NULL CHECK (mode IN ('paper', 'live')),
    instrument    TEXT NOT NULL,
    accepted_diff INTEGER NOT NULL,
    ist_date      TEXT NOT NULL,
    note          TEXT NOT NULL,
    accepted_utc  TEXT NOT NULL,
    PRIMARY KEY (account_id, mode, instrument)
);

CREATE TABLE IF NOT EXISTS trading_lock_state (
    account_id  TEXT NOT NULL,
    mode        TEXT NOT NULL CHECK (mode IN ('paper', 'live')),
    is_locked   INTEGER NOT NULL CHECK (is_locked IN (0, 1)),
    reason      TEXT,
    locked_utc  TEXT,
    updated_utc TEXT NOT NULL,
    PRIMARY KEY (account_id, mode)
);
"#;

pub fn configure_connection(conn: &Connection) -> rusqlite::Result<()> {
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "FULL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "busy_timeout", 5000)?;
    Ok(())
}

pub fn run_migrations(conn: &mut Connection) -> rusqlite::Result<()> {
    configure_connection(conn)?;

    // Migration 001: atomic schema initialization + version record.
    {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_001_INIT)?;
        let v1_applied: i64 = tx.query_row(
            "SELECT COUNT(*) FROM schema_migrations WHERE version = 1",
            [],
            |r| r.get(0),
        )?;
        if v1_applied == 0 {
            tx.execute(
                "INSERT INTO schema_migrations (version, applied_utc) VALUES (1, ?1)",
                [chrono::Utc::now().to_rfc3339()],
            )?;
        }
        tx.commit()?;
    }

    // Migration 002: atomic ALTER TABLE + version record in ONE SQLite transaction so a crash
    // mid-migration rolls back cleanly and can never lock out future opens with duplicate columns.
    {
        let tx = conn.transaction()?;
        let v2_applied: i64 = tx.query_row(
            "SELECT COUNT(*) FROM schema_migrations WHERE version = 2",
            [],
            |r| r.get(0),
        )?;
        if v2_applied == 0 {
            tx.execute_batch(MIGRATION_002_INSTRUMENT_METADATA)?;
            tx.execute(
                "INSERT INTO schema_migrations (version, applied_utc) VALUES (2, ?1)",
                [chrono::Utc::now().to_rfc3339()],
            )?;
        }
        tx.commit()?;
    }

    // Migration 003: atomic durable tables for risk config rollover, Flatten sessions, and paper snapshots.
    {
        let tx = conn.transaction()?;
        let v3_applied: i64 = tx.query_row(
            "SELECT COUNT(*) FROM schema_migrations WHERE version = 3",
            [],
            |r| r.get(0),
        )?;
        if v3_applied == 0 {
            tx.execute_batch(MIGRATION_003_RISK_AND_PAPER_STATE)?;
            tx.execute(
                "INSERT INTO schema_migrations (version, applied_utc) VALUES (3, ?1)",
                [chrono::Utc::now().to_rfc3339()],
            )?;
        }
        tx.commit()?;
    }

    // Migration 004: indexes only, so an older build can still open the ledger.
    {
        let tx = conn.transaction()?;
        let v4_applied: i64 = tx.query_row(
            "SELECT COUNT(*) FROM schema_migrations WHERE version = 4",
            [],
            |r| r.get(0),
        )?;
        if v4_applied == 0 {
            tx.execute_batch(MIGRATION_004_ORDER_TIME_INDEXES)?;
            tx.execute(
                "INSERT INTO schema_migrations (version, applied_utc) VALUES (4, ?1)",
                [chrono::Utc::now().to_rfc3339()],
            )?;
        }
        tx.commit()?;
    }

    // Migration 005: additive table for durable operator-accepted position differences.
    {
        let tx = conn.transaction()?;
        let v5_applied: i64 = tx.query_row(
            "SELECT COUNT(*) FROM schema_migrations WHERE version = 5",
            [],
            |r| r.get(0),
        )?;
        if v5_applied == 0 {
            tx.execute_batch(MIGRATION_005_ACCEPTED_POSITION_DIFFS)?;
            tx.execute(
                "INSERT INTO schema_migrations (version, applied_utc) VALUES (5, ?1)",
                [chrono::Utc::now().to_rfc3339()],
            )?;
        }
        tx.commit()?;
    }

    Ok(())
}
