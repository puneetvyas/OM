use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

pub const GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub seq: i64,
    pub event_type: String,
    pub payload_json: String,
    pub prev_hash: String,
    pub entry_hash: String,
    pub created_utc: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditVerification {
    pub entries_checked: usize,
    pub latest_hash: String,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum AuditError {
    #[error("audit log chain broken at seq {seq}: prev_hash mismatch (expected {expected}, found {found})")]
    PrevHashMismatch {
        seq: i64,
        expected: String,
        found: String,
    },
    #[error("audit log tampered at seq {seq}: entry_hash mismatch (expected {expected}, found {found})")]
    EntryHashMismatch {
        seq: i64,
        expected: String,
        found: String,
    },
    #[error("audit log sequence gap at seq {found}: expected {expected}")]
    SequenceGap { expected: i64, found: i64 },
}

fn compute_hash(
    seq: i64,
    prev_hash: &str,
    event_type: &str,
    payload_json: &str,
    created_utc: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(seq.to_string().as_bytes());
    hasher.update(b"|");
    hasher.update(prev_hash.as_bytes());
    hasher.update(b"|");
    hasher.update(event_type.as_bytes());
    hasher.update(b"|");
    hasher.update(payload_json.as_bytes());
    hasher.update(b"|");
    hasher.update(created_utc.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// Appends a tamper-evident hash-chained audit row inside the caller's connection/transaction (SEC-7).
pub fn append_entry(
    conn: &Connection,
    event_type: &str,
    payload_json: &str,
    now_utc: DateTime<Utc>,
) -> rusqlite::Result<AuditEntry> {
    let last: Option<(i64, String)> = conn
        .query_row(
            "SELECT seq, entry_hash FROM audit_log ORDER BY seq DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;

    let (next_seq, prev_hash) = match last {
        Some((seq, hash)) => (seq + 1, hash),
        None => (1, GENESIS_HASH.to_string()),
    };

    let created_utc = now_utc.to_rfc3339();
    let entry_hash = compute_hash(next_seq, &prev_hash, event_type, payload_json, &created_utc);

    conn.execute(
        "INSERT INTO audit_log (seq, event_type, payload_json, prev_hash, entry_hash, created_utc)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            next_seq,
            event_type,
            payload_json,
            prev_hash,
            entry_hash,
            created_utc
        ],
    )?;

    Ok(AuditEntry {
        seq: next_seq,
        event_type: event_type.to_string(),
        payload_json: payload_json.to_string(),
        prev_hash,
        entry_hash,
        created_utc,
    })
}

/// Verifies the entire SHA-256 hash chain from seq 1 to head (used by `tt doctor`, SEC-7).
pub fn verify_chain(conn: &Connection) -> Result<AuditVerification, Box<dyn std::error::Error>> {
    let mut stmt = conn.prepare(
        "SELECT seq, event_type, payload_json, prev_hash, entry_hash, created_utc
         FROM audit_log ORDER BY seq ASC",
    )?;

    let rows = stmt.query_map([], |r| {
        Ok(AuditEntry {
            seq: r.get(0)?,
            event_type: r.get(1)?,
            payload_json: r.get(2)?,
            prev_hash: r.get(3)?,
            entry_hash: r.get(4)?,
            created_utc: r.get(5)?,
        })
    })?;

    let mut expected_seq: i64 = 1;
    let mut expected_prev = GENESIS_HASH.to_string();
    let mut count = 0usize;

    for row in rows {
        let e = row?;
        if e.seq != expected_seq {
            return Err(Box::new(AuditError::SequenceGap {
                expected: expected_seq,
                found: e.seq,
            }));
        }
        if e.prev_hash != expected_prev {
            return Err(Box::new(AuditError::PrevHashMismatch {
                seq: e.seq,
                expected: expected_prev,
                found: e.prev_hash,
            }));
        }
        let recomputed = compute_hash(
            e.seq,
            &e.prev_hash,
            &e.event_type,
            &e.payload_json,
            &e.created_utc,
        );
        if e.entry_hash != recomputed {
            return Err(Box::new(AuditError::EntryHashMismatch {
                seq: e.seq,
                expected: recomputed,
                found: e.entry_hash,
            }));
        }
        expected_prev = e.entry_hash;
        expected_seq += 1;
        count += 1;
    }

    Ok(AuditVerification {
        entries_checked: count,
        latest_hash: expected_prev,
    })
}
