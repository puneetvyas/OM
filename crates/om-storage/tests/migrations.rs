use rusqlite::Connection;

#[test]
fn migration_002_is_atomic_and_reopen_safe() {
    let mut conn = Connection::open_in_memory().unwrap();
    om_storage::migrations::run_migrations(&mut conn).unwrap();
    om_storage::migrations::run_migrations(&mut conn).unwrap();
    let max_v: i64 = conn
        .query_row("SELECT MAX(version) FROM schema_migrations", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(max_v >= 2);
    let has_v2: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM schema_migrations WHERE version = 2",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(has_v2, 1);

    // Simulate an interrupted Migration 002 transaction rolling back before commit:
    // the DB remains cleanly at v1 and a subsequent run_migrations succeeds without duplicate-column error!
    let mut conn2 = Connection::open_in_memory().unwrap();
    {
        let tx = conn2.transaction().unwrap();
        tx.execute_batch(
            "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, applied_utc TEXT NOT NULL);
             CREATE TABLE instruments (instrument_token INTEGER, valid_date TEXT, exchange TEXT, tradingsymbol TEXT, name TEXT, expiry TEXT, strike_dec TEXT, lot_size INTEGER, tick_size_dec TEXT);
             INSERT INTO schema_migrations VALUES (1, '2026-12-31T00:00:00Z');",
        )
        .unwrap();
        tx.commit().unwrap();
    }
    {
        let tx = conn2.transaction().unwrap();
        tx.execute(
            "ALTER TABLE instruments ADD COLUMN instrument_type TEXT NOT NULL DEFAULT ''",
            [],
        )
        .unwrap();
        drop(tx); // simulated crash rolls back partial ALTER!
    }
    om_storage::migrations::run_migrations(&mut conn2).unwrap();
    let v: i64 = conn2
        .query_row("SELECT MAX(version) FROM schema_migrations", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(v >= 2);
}
