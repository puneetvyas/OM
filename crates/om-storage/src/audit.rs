use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::RwLock;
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

/// HMAC-signed external checkpoint anchored outside SQLite to detect tail truncation and anchor tampering (SEC-7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditAnchor {
    pub seq: i64,
    pub entry_hash: String,
    pub updated_utc: String,
    pub signature: String,
}

impl AuditAnchor {
    pub fn sign(hmac_key: &[u8], seq: i64, entry_hash: String, updated_utc: String) -> Self {
        let signature = compute_anchor_sig(hmac_key, seq, &entry_hash, &updated_utc);
        Self {
            seq,
            entry_hash,
            updated_utc,
            signature,
        }
    }

    pub fn verify_signature(&self, hmac_key: &[u8]) -> bool {
        let expected = compute_anchor_sig(hmac_key, self.seq, &self.entry_hash, &self.updated_utc);
        constant_time_eq(self.signature.as_bytes(), expected.as_bytes())
    }
}

/// Distinguishes transient storage/I/O failures from corrupted/malformed anchor contents (R6-3).
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum AnchorStoreError {
    /// Transient storage / I/O failure (e.g., disk full, permissions, lock error).
    #[error("anchor I/O error: {0}")]
    Io(String),
    /// Anchor exists on disk/store, but its contents are malformed/corrupted (fail-closed integrity error).
    #[error("external audit anchor malformed/corrupted: {0}")]
    Malformed(String),
}

pub trait AuditAnchorStore: Send + Sync {
    fn save_anchor(&self, anchor: &AuditAnchor) -> Result<(), AnchorStoreError>;
    fn load_anchor(&self) -> Result<Option<AuditAnchor>, AnchorStoreError>;
    /// Quarantines (renames aside) a malformed/damaged anchor so it is preserved as forensic
    /// evidence during explicit operator recovery, returning the archived path/identifier if any.
    fn quarantine_malformed_anchor(&self, suffix: &str)
        -> Result<Option<String>, AnchorStoreError>;
}

fn sync_parent_dir(path: &std::path::Path) -> Result<(), AnchorStoreError> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let dir_file = std::fs::File::open(dir).map_err(|e| AnchorStoreError::Io(e.to_string()))?;
    dir_file
        .sync_all()
        .map_err(|e| AnchorStoreError::Io(e.to_string()))?;
    Ok(())
}

/// Atomic, fsync-durable file-backed anchor stored outside SQLite (e.g., `~/.om/audit.anchor`).
pub struct FileAuditAnchor {
    path: PathBuf,
}

impl FileAuditAnchor {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
}

impl AuditAnchorStore for FileAuditAnchor {
    fn save_anchor(&self, anchor: &AuditAnchor) -> Result<(), AnchorStoreError> {
        use std::io::Write;
        let json = serde_json::to_string_pretty(anchor)
            .map_err(|e| AnchorStoreError::Io(e.to_string()))?;
        let tmp = self.path.with_extension("anchor.tmp");
        {
            #[cfg(unix)]
            let mut file = {
                use std::os::unix::fs::OpenOptionsExt;
                std::fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(&tmp)
                    .map_err(|e| AnchorStoreError::Io(e.to_string()))?
            };
            #[cfg(not(unix))]
            let mut file =
                std::fs::File::create(&tmp).map_err(|e| AnchorStoreError::Io(e.to_string()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
            }
            file.write_all(json.as_bytes())
                .map_err(|e| AnchorStoreError::Io(e.to_string()))?;
            file.sync_all()
                .map_err(|e| AnchorStoreError::Io(e.to_string()))?;
        }
        std::fs::rename(&tmp, &self.path).map_err(|e| AnchorStoreError::Io(e.to_string()))?;
        sync_parent_dir(&self.path)?;
        Ok(())
    }

    fn load_anchor(&self) -> Result<Option<AuditAnchor>, AnchorStoreError> {
        // R7-3 & R8-1: Do NOT call `path.exists()` (returns false on permission errors) and
        // read raw bytes (not `read_to_string`) so binary / non-UTF-8 corruption (e.g. 0xFF)
        // is classified as `Malformed` rather than a transient `Io` error.
        let raw = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(AnchorStoreError::Io(e.to_string())),
        };
        let anchor: AuditAnchor =
            serde_json::from_slice(&raw).map_err(|e| AnchorStoreError::Malformed(e.to_string()))?;
        Ok(Some(anchor))
    }

    fn quarantine_malformed_anchor(
        &self,
        suffix: &str,
    ) -> Result<Option<String>, AnchorStoreError> {
        let stem = self
            .path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("audit");
        let ext = self
            .path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("anchor");
        let quarantine_name = format!("{stem}.corrupt-{suffix}.{ext}");
        let quarantined = self.path.with_file_name(quarantine_name);
        match std::fs::rename(&self.path, &quarantined) {
            Ok(()) => {
                sync_parent_dir(&self.path)?;
                Ok(Some(quarantined.display().to_string()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(AnchorStoreError::Io(e.to_string())),
        }
    }
}

/// In-memory anchor store for deterministic unit tests.
#[derive(Default)]
pub struct InMemoryAuditAnchor {
    inner: RwLock<Option<AuditAnchor>>,
}

impl AuditAnchorStore for InMemoryAuditAnchor {
    fn save_anchor(&self, anchor: &AuditAnchor) -> Result<(), AnchorStoreError> {
        *self
            .inner
            .write()
            .map_err(|_| AnchorStoreError::Io("lock poisoned".to_string()))? = Some(anchor.clone());
        Ok(())
    }

    fn load_anchor(&self) -> Result<Option<AuditAnchor>, AnchorStoreError> {
        Ok(self
            .inner
            .read()
            .map_err(|_| AnchorStoreError::Io("lock poisoned".to_string()))?
            .clone())
    }

    fn quarantine_malformed_anchor(
        &self,
        _suffix: &str,
    ) -> Result<Option<String>, AnchorStoreError> {
        Ok(None)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditVerification {
    pub entries_checked: usize,
    pub latest_seq: i64,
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
    #[error(
        "audit log tampered at seq {seq}: entry_hash mismatch (expected {expected}, found {found})"
    )]
    EntryHashMismatch {
        seq: i64,
        expected: String,
        found: String,
    },
    #[error("audit log sequence gap at seq {found}: expected {expected}")]
    SequenceGap { expected: i64, found: i64 },
    #[error("external audit anchor missing while audit_log has {db_seq} rows (possible anchor deletion / truncation)")]
    MissingAnchor { db_seq: i64 },
    #[error("external audit anchor HMAC signature invalid (anchor file tampered)")]
    AnchorSignatureInvalid,
    #[error("audit log truncated: external anchor at seq {anchor_seq}, DB ends at seq {db_seq}")]
    Truncated { anchor_seq: i64, db_seq: i64 },
    #[error("audit log diverges from external anchor at seq {anchor_seq}: expected hash {expected}, found {found}")]
    AnchorHashMismatch {
        anchor_seq: i64,
        expected: String,
        found: String,
    },
    #[error("active-session audit head diverged: expected {expected:?}, found {found:?}")]
    HeadDiverged {
        expected: Option<(i64, String)>,
        found: Option<(i64, String)>,
    },
    #[error("audit log row contains invalid/corrupted persisted data: {0}")]
    CorruptedRowData(String),
}

/// Typed audit operation error separating transient SQLite failures from true integrity violations (R7-1, R8-2).
#[derive(Debug, Error)]
pub enum AuditOpError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Integrity(#[from] AuditError),
}

/// Classifies SQLite errors when reading/writing `audit_log` so invalid persisted column types,
/// invalid UTF-8/conversion errors, or DB file corruption map to `AuditError::CorruptedRowData`
/// (fail-closed integrity failure), while busy/locked/disk-full/trigger errors stay operational (R8-2).
fn classify_audit_sqlite_error(err: rusqlite::Error) -> AuditOpError {
    match &err {
        rusqlite::Error::InvalidColumnType(_, _, _)
        | rusqlite::Error::IntegralValueOutOfRange(_, _)
        | rusqlite::Error::Utf8Error(_)
        | rusqlite::Error::NulError(_)
        | rusqlite::Error::FromSqlConversionFailure(_, _, _) => {
            AuditOpError::Integrity(AuditError::CorruptedRowData(err.to_string()))
        }
        rusqlite::Error::SqliteFailure(ffi_err, _)
            if matches!(
                ffi_err.code,
                rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
            ) =>
        {
            AuditOpError::Integrity(AuditError::CorruptedRowData(err.to_string()))
        }
        rusqlite::Error::SqliteFailure(e, _) | rusqlite::Error::SqlInputError { error: e, .. }
            if e.extended_code & 0xff == 1 =>
        {
            // SQLITE_ERROR (1): audit_log table missing or schema altered.
            AuditOpError::Integrity(AuditError::CorruptedRowData(err.to_string()))
        }
        _ => AuditOpError::Sqlite(err),
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// RFC 2104 HMAC-SHA256 using `sha2::Sha256`.
fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;
    let mut k_block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let hashed = Sha256::digest(key);
        k_block[..32].copy_from_slice(&hashed);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut i_pad = [0x36u8; BLOCK_SIZE];
    let mut o_pad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        i_pad[i] ^= k_block[i];
        o_pad[i] ^= k_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(i_pad);
    inner.update(msg);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(o_pad);
    outer.update(inner_digest);
    outer.finalize().into()
}

fn to_hex(digest: [u8; 32]) -> String {
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn compute_anchor_sig(hmac_key: &[u8], seq: i64, entry_hash: &str, updated_utc: &str) -> String {
    let msg = format!("ANCHOR|{seq}|{entry_hash}|{updated_utc}");
    to_hex(hmac_sha256(hmac_key, msg.as_bytes()))
}

fn compute_entry_hash(
    hmac_key: &[u8],
    seq: i64,
    prev_hash: &str,
    event_type: &str,
    payload_json: &str,
    created_utc: &str,
) -> String {
    let mut msg = Vec::with_capacity(
        prev_hash.len() + event_type.len() + payload_json.len() + created_utc.len() + 24,
    );
    msg.extend_from_slice(seq.to_string().as_bytes());
    msg.push(b'|');
    msg.extend_from_slice(prev_hash.as_bytes());
    msg.push(b'|');
    msg.extend_from_slice(event_type.as_bytes());
    msg.push(b'|');
    msg.extend_from_slice(payload_json.as_bytes());
    msg.push(b'|');
    msg.extend_from_slice(created_utc.as_bytes());

    to_hex(hmac_sha256(hmac_key, &msg))
}

/// Appends a keyed HMAC-SHA256 hash-chained audit row after verifying inside the transaction
/// that the current DB head matches `expected_head` (fail-closed active-session continuity, R4-3).
pub fn append_entry_checked(
    conn: &Connection,
    hmac_key: &[u8],
    expected_head: Option<(i64, &str)>,
    event_type: &str,
    payload_json: &str,
    now_utc: DateTime<Utc>,
) -> Result<AuditEntry, AuditOpError> {
    let last: Option<(i64, String)> = conn
        .query_row(
            "SELECT seq, entry_hash FROM audit_log ORDER BY seq DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(classify_audit_sqlite_error)?;

    let matches = match (expected_head, &last) {
        (None, None) => true,
        (Some((exp_seq, exp_hash)), Some((cur_seq, cur_hash))) => {
            exp_seq == *cur_seq && constant_time_eq(exp_hash.as_bytes(), cur_hash.as_bytes())
        }
        _ => false,
    };
    if !matches {
        return Err(AuditOpError::Integrity(AuditError::HeadDiverged {
            expected: expected_head.map(|(s, h)| (s, h.to_string())),
            found: last,
        }));
    }

    let (next_seq, prev_hash) = match last {
        Some((seq, hash)) => (seq + 1, hash),
        None => (1, GENESIS_HASH.to_string()),
    };

    let created_utc = now_utc.to_rfc3339();
    let entry_hash = compute_entry_hash(
        hmac_key,
        next_seq,
        &prev_hash,
        event_type,
        payload_json,
        &created_utc,
    );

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
    )
    .map_err(classify_audit_sqlite_error)?;

    Ok(AuditEntry {
        seq: next_seq,
        event_type: event_type.to_string(),
        payload_json: payload_json.to_string(),
        prev_hash,
        entry_hash,
        created_utc,
    })
}

/// Fetches the latest committed audit entry (used by `Ledger::sync_anchor`).
pub fn latest_entry(conn: &Connection) -> Result<Option<AuditEntry>, AuditOpError> {
    conn.query_row(
        "SELECT seq, event_type, payload_json, prev_hash, entry_hash, created_utc
         FROM audit_log ORDER BY seq DESC LIMIT 1",
        [],
        |r| {
            Ok(AuditEntry {
                seq: r.get(0)?,
                event_type: r.get(1)?,
                payload_json: r.get(2)?,
                prev_hash: r.get(3)?,
                entry_hash: r.get(4)?,
                created_utc: r.get(5)?,
            })
        },
    )
    .optional()
    .map_err(classify_audit_sqlite_error)
}

/// Verifies the full HMAC-SHA256 audit chain AND signed external anchor.
///
/// If `anchor_required` is true (an anchor store is configured) and the audit log is non-empty,
/// a missing anchor file fails with `AuditError::MissingAnchor` (Should Fix #4).
pub fn verify_chain(
    conn: &Connection,
    hmac_key: &[u8],
    anchor_required: bool,
    anchor: Option<&AuditAnchor>,
) -> Result<AuditVerification, AuditOpError> {
    if let Some(a) = anchor {
        if !a.verify_signature(hmac_key) {
            return Err(AuditOpError::Integrity(AuditError::AnchorSignatureInvalid));
        }
    }

    let mut stmt = conn
        .prepare(
            "SELECT seq, event_type, payload_json, prev_hash, entry_hash, created_utc
             FROM audit_log ORDER BY seq ASC",
        )
        .map_err(classify_audit_sqlite_error)?;

    let rows = stmt
        .query_map([], |r| {
            Ok(AuditEntry {
                seq: r.get(0)?,
                event_type: r.get(1)?,
                payload_json: r.get(2)?,
                prev_hash: r.get(3)?,
                entry_hash: r.get(4)?,
                created_utc: r.get(5)?,
            })
        })
        .map_err(classify_audit_sqlite_error)?;

    let mut expected_prev = GENESIS_HASH.to_string();
    let mut latest_seq: i64 = 0;
    let mut count = 0usize;
    let mut hash_at_anchor_seq: Option<String> = None;

    for (expected_seq, row) in (1_i64..).zip(rows) {
        let e = row.map_err(classify_audit_sqlite_error)?;
        if e.seq != expected_seq {
            return Err(AuditOpError::Integrity(AuditError::SequenceGap {
                expected: expected_seq,
                found: e.seq,
            }));
        }
        if e.prev_hash != expected_prev {
            return Err(AuditOpError::Integrity(AuditError::PrevHashMismatch {
                seq: e.seq,
                expected: expected_prev,
                found: e.prev_hash,
            }));
        }
        let recomputed = compute_entry_hash(
            hmac_key,
            e.seq,
            &e.prev_hash,
            &e.event_type,
            &e.payload_json,
            &e.created_utc,
        );
        if !constant_time_eq(e.entry_hash.as_bytes(), recomputed.as_bytes()) {
            return Err(AuditOpError::Integrity(AuditError::EntryHashMismatch {
                seq: e.seq,
                expected: recomputed,
                found: e.entry_hash,
            }));
        }
        if let Some(a) = anchor {
            if e.seq == a.seq {
                hash_at_anchor_seq = Some(e.entry_hash.clone());
            }
        }
        expected_prev = e.entry_hash;
        latest_seq = e.seq;
        count += 1;
    }

    if anchor_required && count > 0 && anchor.is_none() {
        return Err(AuditOpError::Integrity(AuditError::MissingAnchor {
            db_seq: latest_seq,
        }));
    }

    if let Some(a) = anchor {
        if latest_seq < a.seq {
            return Err(AuditOpError::Integrity(AuditError::Truncated {
                anchor_seq: a.seq,
                db_seq: latest_seq,
            }));
        }
        if let Some(found) = hash_at_anchor_seq {
            if !constant_time_eq(found.as_bytes(), a.entry_hash.as_bytes()) {
                return Err(AuditOpError::Integrity(AuditError::AnchorHashMismatch {
                    anchor_seq: a.seq,
                    expected: a.entry_hash.clone(),
                    found,
                }));
            }
        }
    }

    Ok(AuditVerification {
        entries_checked: count,
        latest_seq,
        latest_hash: expected_prev,
    })
}
