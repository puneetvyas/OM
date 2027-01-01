//! Authenticated-encrypted ledger backup and verified disaster-recovery restore (`SEC-3`).
//!
//! Security and durability invariants:
//! - Binary length-prefixed framing inside `AES-256-GCM` (key derived via `HKDF-SHA256` from the
//!   Keychain-backed audit secret, random 96-bit nonce, header bound as AAD) — zero JSON byte-array
//!   bloat.
//! - Bundles a WAL-consistent SQLite snapshot (`VACUUM INTO`), the matching signed external
//!   [`AuditAnchor`], and optionally the Paper Engine state snapshot so a Paper account restores
//!   consistently without order-ID collisions.
//! - Atomic no-clobber publication (`O_CREAT | O_EXCL`): never overwrites an existing destination
//!   and refuses relative paths or any path inside the daemon's protected home directory.
//! - Verification runs `PRAGMA integrity_check` AND full HMAC-SHA256 audit-chain + anchor check.
//! - Restore uses a recoverable cutover (moving any prior ledger/WAL/SHM/anchor/paper files aside
//!   as one set with rollback on failure) and marks the restored database for disaster recovery
//!   (halting all accounts and promoting `RiskCheck`/`Submitting` orders to `Unknown` so startup
//!   recovery never auto-redispatches orders that may have left after the snapshot).

use crate::audit::{AuditAnchor, AuditVerification, FileAuditAnchor, InMemoryAuditAnchor};
use crate::keychain::SecretString;
use crate::ledger::{Ledger, StorageError, WriteOutcome};
use chrono::{DateTime, Utc};
use om_domain::OrderState;
use ring::aead::{self, Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM, NONCE_LEN};
use ring::hkdf;
use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use uuid::Uuid;

const BACKUP_MAGIC: &[u8; 4] = b"OMBK";
const BACKUP_FORMAT_VERSION: u16 = 2;
const HEADER_LEN: usize = 4 + 2 + NONCE_LEN; // magic (4) + version (2) + nonce (12)
const HKDF_SALT: &[u8] = b"om-ledger-backup-salt-v1";
const HKDF_INFO: &[u8] = b"om-ledger-backup-aes-256-gcm-v2";

#[derive(Serialize, Deserialize)]
struct BackupMetadata {
    format_version: u16,
    created_utc: DateTime<Utc>,
    paper_filename: Option<String>,
}

struct BackupPayload {
    meta: BackupMetadata,
    db_bytes: Vec<u8>,
    anchor_json: Option<String>,
    paper_bytes: Option<Vec<u8>>,
}

/// File paths needed to build an encrypted backup off the account actor's thread.
///
/// Paper snapshots MUST be supplied via the live `capture_paper` callback in
/// [`create_encrypted_backup_from_paths_with_paper`] so SQLite and Paper are always verified at a
/// shared quiescent checkpoint (`X1-13`).
#[derive(Debug, Clone)]
pub struct BackupSnapshotSource {
    pub db_path: PathBuf,
    pub anchor_path: Option<PathBuf>,
    /// Protected daemon home directory that a backup destination must never target.
    pub protected_dir: Option<PathBuf>,
}

/// Summary returned after creating an encrypted ledger backup (`SEC-3`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupSummary {
    pub path: PathBuf,
    pub created_utc: DateTime<Utc>,
    pub encrypted_bytes: usize,
    pub has_paper_snapshot: bool,
    pub audit_entries: usize,
    pub audit_latest_seq: i64,
    pub write_outcome: String,
}

/// Result of decrypting and verifying a backup archive (`SEC-3`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupVerification {
    pub format_version: u16,
    pub created_utc: DateTime<Utc>,
    pub db_bytes: usize,
    pub has_anchor: bool,
    pub has_paper_snapshot: bool,
    pub sqlite_integrity_ok: bool,
    pub audit_entries_checked: usize,
    pub audit_latest_seq: i64,
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn create(prefix: &str) -> Result<Self, StorageError> {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).map_err(io_err)?;
        set_mode_0700(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Validates backup output path: must be absolute, must not already exist, and must not resolve
/// inside `protected_dir` (the daemon's live state directory).
fn validate_backup_out_path(
    out_path: &Path,
    protected_dir: Option<&Path>,
) -> Result<(), StorageError> {
    if !out_path.is_absolute() {
        return Err(StorageError::Domain(format!(
            "backup destination must be an absolute path: '{}'",
            out_path.display()
        )));
    }
    if out_path.exists() {
        return Err(StorageError::Domain(format!(
            "refusing to overwrite existing file at '{}'",
            out_path.display()
        )));
    }
    if let Some(protected) = protected_dir {
        let norm_protected =
            fs::canonicalize(protected).unwrap_or_else(|_| protected.to_path_buf());
        let parent = out_path.parent().unwrap_or_else(|| Path::new("/"));
        let norm_parent = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
        if norm_parent.starts_with(&norm_protected) {
            return Err(StorageError::Domain(format!(
                "refusing to write backup inside live OM data directory '{}'",
                norm_protected.display()
            )));
        }
    }
    Ok(())
}

/// Builds an encrypted backup from on-disk SQLite + anchor (+ optional Paper snapshot) using a
/// read-only SQLite connection so it can run safely on a background worker thread without blocking
/// Halt/Cancel on the account actor (`SEC-3`).
///
/// Safe capture ordering (`C2-2`, `X1-13`, `X2-3`):
/// 1. Read the signed `audit.anchor` FIRST (an anchor behind the SQLite snapshot is valid when its
///    seq/hash matches; reading after `VACUUM INTO` would cause false truncation under live writes).
/// 2. Snapshot SQLite via `VACUUM INTO` on a read-only connection.
/// 3. Capture any Paper Engine snapshot AFTER `VACUUM INTO` (via `capture_paper`) so Paper is
///    never behind the ledger (preventing broker order-ID collisions after restore).
pub fn create_encrypted_backup_from_paths(
    source: &BackupSnapshotSource,
    secret_key: &SecretString,
    out_path: &Path,
    now_utc: DateTime<Utc>,
) -> Result<BackupSummary, StorageError> {
    create_encrypted_backup_from_paths_with_paper(source, secret_key, out_path, now_utc, None)
}

/// Same as [`create_encrypted_backup_from_paths`], accepting an optional post-snapshot Paper
/// capture callback.
///
/// Shared quiescent checkpoint (`X1-13`, `C2-2`, `X2-3`):
/// Captures `audit_log` head `seq_before`, reads the signed anchor, runs `VACUUM INTO`, invokes
/// `capture_paper`, and verifies `audit_log` head `seq_after == seq_before`. If any ledger write
/// intervened between the SQLite and Paper captures, retries up to 4 times so SQLite and Paper
/// NEVER ship out of skew (which could duplicate broker order IDs or break idempotency after
/// restore).
#[allow(clippy::type_complexity)]
pub fn create_encrypted_backup_from_paths_with_paper(
    source: &BackupSnapshotSource,
    secret_key: &SecretString,
    out_path: &Path,
    now_utc: DateTime<Utc>,
    capture_paper: Option<&dyn Fn(DateTime<Utc>) -> Result<(String, Vec<u8>), StorageError>>,
) -> Result<BackupSummary, StorageError> {
    validate_backup_out_path(out_path, source.protected_dir.as_deref())?;

    const MAX_CHECKPOINT_ATTEMPTS: usize = 5;
    let mut consistent_payload: Option<BackupPayload> = None;

    for attempt in 0..MAX_CHECKPOINT_ATTEMPTS {
        let ro_flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let ro_conn = Connection::open_with_flags(&source.db_path, ro_flags)?;
        ro_conn.pragma_update(None, "busy_timeout", 5000)?;
        let seq_before = read_audit_head_seq(&ro_conn)?;

        // 1. Capture signed anchor BEFORE `VACUUM INTO`.
        let anchor_json = match &source.anchor_path {
            Some(p) if p.exists() => {
                let raw = fs::read_to_string(p).map_err(io_err)?;
                let _: AuditAnchor = serde_json::from_str(&raw)?;
                Some(raw)
            }
            _ => None,
        };

        // 2. Snapshot SQLite via `VACUUM INTO`.
        let temp = TempDirGuard::create("om-backup-worker")?;
        let snap_path = temp.path().join("snapshot.db");
        let snap_str = snap_path
            .to_str()
            .ok_or_else(|| StorageError::Domain("non-UTF8 temp snapshot path".into()))?;
        ro_conn.execute("VACUUM INTO ?1", [snap_str])?;
        drop(ro_conn);
        set_mode_0600(&snap_path)?;
        let db_bytes = fs::read(&snap_path).map_err(io_err)?;

        // 3. Capture Paper snapshot (if any) strictly inside the shared quiescent checkpoint window.
        let (paper_filename, paper_bytes) = match capture_paper {
            Some(provider) => {
                let (name, bytes) = provider(now_utc)?;
                (Some(name), Some(bytes))
            }
            None => (None, None),
        };

        // 4. Verify zero ledger mutations intervened during capture (`X1-13`).
        let verify_conn = Connection::open_with_flags(&source.db_path, ro_flags)?;
        verify_conn.pragma_update(None, "busy_timeout", 5000)?;
        let seq_after = read_audit_head_seq(&verify_conn)?;
        drop(verify_conn);

        if seq_after == seq_before {
            consistent_payload = Some(BackupPayload {
                meta: BackupMetadata {
                    format_version: BACKUP_FORMAT_VERSION,
                    created_utc: now_utc,
                    paper_filename,
                },
                db_bytes,
                anchor_json,
                paper_bytes,
            });
            break;
        }
        if attempt + 1 < MAX_CHECKPOINT_ATTEMPTS {
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
    }

    let payload = consistent_payload.ok_or_else(|| {
        StorageError::Domain(
            "ledger was modified continuously during backup checkpoint capture; retry backup once trading settles"
                .into(),
        )
    })?;

    // Verify SQLite integrity + audit chain on the captured snapshot BEFORE publishing!
    let verified = verify_payload(&payload, secret_key)?;
    let plaintext = encode_payload(&payload)?;
    let ciphertext = encrypt_archive(&plaintext, secret_key)?;
    write_new_0600_no_clobber(out_path, &ciphertext)?;

    Ok(BackupSummary {
        path: out_path.to_path_buf(),
        created_utc: now_utc,
        encrypted_bytes: ciphertext.len(),
        has_paper_snapshot: verified.has_paper_snapshot,
        audit_entries: verified.audit_entries_checked,
        audit_latest_seq: verified.audit_latest_seq,
        write_outcome: "PendingAudit".into(),
    })
}

fn read_audit_head_seq(conn: &Connection) -> Result<i64, StorageError> {
    let seq: i64 = conn.query_row("SELECT COALESCE(MAX(seq), 0) FROM audit_log", [], |r| {
        r.get(0)
    })?;
    Ok(seq)
}

impl Ledger {
    /// Creates an authenticated-encrypted, WAL-consistent backup of the ledger and its signed
    /// external anchor (`SEC-3`), then logs `LEDGER_BACKUP_CREATED` in the audit chain.
    ///
    /// Refuses relative paths, existing destinations (no-clobber), and paths inside `protected_dir`.
    /// Paper-bundled backups must go through [`create_encrypted_backup_from_paths_with_paper`],
    /// which enforces a shared quiescent audit-sequence checkpoint between SQLite and Paper (`X1-13`).
    pub fn create_encrypted_backup(
        &mut self,
        out_path: &Path,
        protected_dir: Option<&Path>,
        now_utc: DateTime<Utc>,
    ) -> Result<BackupSummary, StorageError> {
        validate_backup_out_path(out_path, protected_dir)?;

        // Verify full audit chain + anchor BEFORE snapshotting so we never archive tampered data.
        let audit_check: AuditVerification = self.verify_audit_chain()?;

        let temp = TempDirGuard::create("om-backup-snap")?;
        let snap_path = temp.path().join("snapshot.db");
        let (conn, secret_key, anchor) = self.backup_snapshot_inputs()?;
        let snap_str = snap_path
            .to_str()
            .ok_or_else(|| StorageError::Domain("non-UTF8 temp snapshot path".into()))?;
        conn.execute("VACUUM INTO ?1", [snap_str])?;
        set_mode_0600(&snap_path)?;

        let db_bytes = fs::read(&snap_path).map_err(io_err)?;
        let anchor = anchor.or_else(|| {
            (audit_check.entries_checked > 0).then(|| {
                AuditAnchor::sign(
                    secret_key.expose_secret().as_bytes(),
                    audit_check.latest_seq,
                    audit_check.latest_hash.clone(),
                    now_utc.to_rfc3339(),
                )
            })
        });
        let anchor_json = anchor.as_ref().map(serde_json::to_string).transpose()?;

        let payload = BackupPayload {
            meta: BackupMetadata {
                format_version: BACKUP_FORMAT_VERSION,
                created_utc: now_utc,
                paper_filename: None,
            },
            db_bytes,
            anchor_json,
            paper_bytes: None,
        };
        let plaintext = encode_payload(&payload)?;
        let ciphertext = encrypt_archive(&plaintext, secret_key)?;
        write_new_0600_no_clobber(out_path, &ciphertext)?;

        let audit_payload = serde_json::json!({
            "backup_path": out_path.display().to_string(),
            "encrypted_bytes": ciphertext.len(),
            "has_paper_snapshot": false,
            "audit_entries": audit_check.entries_checked,
            "audit_latest_seq": audit_check.latest_seq,
        })
        .to_string();
        let outcome: WriteOutcome =
            self.record_operator_event("LEDGER_BACKUP_CREATED", &audit_payload, now_utc)?;

        Ok(BackupSummary {
            path: out_path.to_path_buf(),
            created_utc: now_utc,
            encrypted_bytes: ciphertext.len(),
            has_paper_snapshot: false,
            audit_entries: audit_check.entries_checked,
            audit_latest_seq: audit_check.latest_seq,
            write_outcome: format!("{outcome:?}"),
        })
    }

    /// Decrypts and verifies an encrypted backup archive using this ledger's Keychain key (`SEC-3`).
    pub fn verify_encrypted_backup_file(
        &self,
        backup_path: &Path,
    ) -> Result<BackupVerification, StorageError> {
        let (_, secret_key, _) = self.backup_snapshot_inputs()?;
        verify_encrypted_backup(backup_path, secret_key)
    }
}

/// Decrypts an encrypted backup archive and verifies both SQLite `PRAGMA integrity_check` and
/// the complete HMAC-SHA256 audit chain + external anchor (`SEC-3`).
pub fn verify_encrypted_backup(
    backup_path: &Path,
    key: &SecretString,
) -> Result<BackupVerification, StorageError> {
    let raw = fs::read(backup_path).map_err(io_err)?;
    let payload = decrypt_payload(&raw, key)?;
    verify_payload(&payload, key)
}

const RESTORE_MANIFEST_NAME: &str = ".restore-in-progress.json";
const RESTORE_ROLLBACK_PREFIX: &str = ".restore-prev-";

#[derive(Serialize, Deserialize)]
struct RestoreCutoverManifest {
    rollback_dir: String,
    started_utc: DateTime<Utc>,
    files_to_move: Vec<String>,
}

/// Checks whether a previous `om-core --restore` cutover was interrupted before completing
/// (`C2-1`, `X1-11`). Both daemon startup and restore refuse to proceed when a cutover manifest
/// or `.restore-prev-*` rollback directory exists so startup can NEVER silently create a new empty
/// ledger over an interrupted restore.
pub fn check_incomplete_restore_cutover(home_dir: &Path) -> Result<(), StorageError> {
    if !home_dir.exists() {
        return Ok(());
    }
    let manifest_path = home_dir.join(RESTORE_MANIFEST_NAME);
    if manifest_path.exists() {
        return Err(StorageError::Domain(format!(
            "incomplete restore cutover detected ('{}'); inspect and recover preserved files in '{}' before starting om-core or retrying restore",
            manifest_path.display(),
            home_dir.display()
        )));
    }
    let entries = fs::read_dir(home_dir).map_err(io_err)?;
    for entry in entries {
        let entry = entry.map_err(io_err)?;
        if let Some(name) = entry.file_name().to_str() {
            if name.starts_with(RESTORE_ROLLBACK_PREFIX) {
                return Err(StorageError::Domain(format!(
                    "leftover restore rollback directory '{}' exists; inspect and restore or archive its contents before starting om-core",
                    entry.path().display()
                )));
            }
        }
    }
    Ok(())
}

/// Verifies an encrypted backup archive, stages a complete disaster-recovery generation, and
/// installs it into `target_dir` using a recoverable cutover (`SEC-3`).
///
/// Safety guarantees:
/// - Caller MUST hold `ExclusiveFileLock::acquire_om_home(target_dir)` when restoring into a home
///   directory that could be used by a daemon.
/// - Refuses to run if a prior incomplete cutover manifest or `.restore-prev-*` directory exists.
/// - Refuses to overwrite an existing `ledger.db` unless `force == true`.
/// - Persists and fsyncs a cutover manifest BEFORE moving prior files aside, never deleting a
///   non-empty rollback directory if rollback encounters an error.
/// - Marks the restored ledger for disaster recovery: halts all accounts, abandons unfinished
///   Flatten sessions, and promotes `RiskCheck`/`Submitting` orders to `Unknown`.
pub fn restore_encrypted_backup(
    backup_path: &Path,
    target_dir: &Path,
    key: &SecretString,
    force: bool,
) -> Result<BackupVerification, StorageError> {
    check_incomplete_restore_cutover(target_dir)?;

    let raw = fs::read(backup_path).map_err(io_err)?;
    let payload = decrypt_payload(&raw, key)?;
    let verification = verify_payload(&payload, key)?;

    let target_db = target_dir.join("ledger.db");
    if target_db.exists() && !force {
        return Err(StorageError::Domain(format!(
            "refusing to overwrite existing ledger at {} without --force",
            target_db.display()
        )));
    }
    fs::create_dir_all(target_dir).map_err(io_err)?;
    set_mode_0700(target_dir)?;

    // Stage the complete restored generation inside target_dir (same filesystem for atomic rename).
    let stage_dir = target_dir.join(format!(".restore-stage-{}", Uuid::new_v4()));
    fs::create_dir_all(&stage_dir).map_err(io_err)?;
    set_mode_0700(&stage_dir)?;
    let _stage_cleanup = TempDirCleanup(stage_dir.clone());

    let staged_db = stage_dir.join("ledger.db");
    let staged_anchor = stage_dir.join("audit.anchor");
    write_staged_0600(&staged_db, &payload.db_bytes)?;
    if let Some(ref anchor_json) = payload.anchor_json {
        write_staged_0600(&staged_anchor, anchor_json.as_bytes())?;
    }

    // Mark the staged ledger for disaster recovery BEFORE cutover:
    // 1) Halt all accounts so operator must reconcile post-backup state before resuming.
    // 2) Promote any `RiskCheck`/`Submitting` orders to `Unknown` so startup recovery cannot
    //    auto-redispatch an order that may have been sent after this backup was taken.
    // 3) Abandon any active Flatten sessions captured mid-flight (`C2-7`).
    mark_staged_ledger_disaster_recovery(
        &staged_db,
        &staged_anchor,
        payload.anchor_json.is_some(),
        key,
    )?;

    let staged_paper = match (&payload.meta.paper_filename, &payload.paper_bytes) {
        (Some(name), Some(bytes)) => {
            let safe_name = Path::new(name)
                .file_name()
                .ok_or_else(|| StorageError::Domain("invalid paper filename in backup".into()))?;
            let p = stage_dir.join(safe_name);
            write_staged_0600(&p, bytes)?;
            Some((safe_name.to_os_string(), p))
        }
        _ => None,
    };

    // Recoverable cutover: persist & fsync cutover manifest BEFORE moving any prior file aside.
    let rollback_name = format!("{RESTORE_ROLLBACK_PREFIX}{}", Uuid::new_v4());
    let rollback_dir = target_dir.join(&rollback_name);
    let manifest_path = target_dir.join(RESTORE_MANIFEST_NAME);
    let mut moved_aside: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut candidates = vec![
        target_dir.join("ledger.db"),
        target_dir.join("ledger.db-wal"),
        target_dir.join("ledger.db-shm"),
        target_dir.join("audit.anchor"),
    ];
    if let Some((ref paper_name, _)) = staged_paper {
        let p = target_dir.join(paper_name);
        let mut j = p.as_os_str().to_os_string();
        j.push(".journal.ndjson");
        candidates.push(p);
        candidates.push(PathBuf::from(j));
    }

    // Recoverable cutover: create rollback dir BEFORE persisting cutover manifest; clean up
    // the empty rollback dir if mode setup or manifest write fails before any file moves (`C3-4`, `C4-5`).
    let existing: Vec<PathBuf> = candidates.into_iter().filter(|p| p.exists()).collect();
    if !existing.is_empty() {
        fs::create_dir_all(&rollback_dir).map_err(io_err)?;
        if let Err(e) = set_mode_0700(&rollback_dir) {
            let _ = fs::remove_dir(&rollback_dir);
            return Err(e);
        }
    }

    let manifest = RestoreCutoverManifest {
        rollback_dir: rollback_name,
        started_utc: Utc::now(),
        files_to_move: existing
            .iter()
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect(),
    };
    if let Err(e) = write_staged_0600(&manifest_path, &serde_json::to_vec(&manifest)?)
        .and_then(|()| sync_dir(target_dir))
    {
        let _ = fs::remove_file(&manifest_path);
        if rollback_dir.exists() {
            let _ = fs::remove_dir(&rollback_dir);
        }
        return Err(e);
    }

    if !existing.is_empty() {
        for src in existing {
            let fname = src.file_name().expect("file has name");
            let dst = rollback_dir.join(fname);
            if let Err(e) = fs::rename(&src, &dst) {
                return Err(abort_cutover_with_rollback(
                    &moved_aside,
                    &[],
                    &rollback_dir,
                    &manifest_path,
                    target_dir,
                    format!("failed moving '{}' aside: {e}", src.display()),
                ));
            }
            moved_aside.push((src, dst));
        }
    }

    // Install staged files; roll back previous set cleanly if any rename fails.
    let mut installed: Vec<PathBuf> = Vec::new();
    let mut to_install = vec![(staged_db, target_dir.join("ledger.db"))];
    if staged_anchor.exists() {
        to_install.push((staged_anchor, target_dir.join("audit.anchor")));
    }
    if let Some((paper_name, staged_p)) = staged_paper {
        to_install.push((staged_p, target_dir.join(paper_name)));
    }

    for (src, dst) in to_install {
        if let Err(e) = fs::rename(&src, &dst) {
            return Err(abort_cutover_with_rollback(
                &moved_aside,
                &installed,
                &rollback_dir,
                &manifest_path,
                target_dir,
                format!("failed installing '{}': {e}", dst.display()),
            ));
        }
        installed.push(dst);
    }

    sync_dir(target_dir)?;
    let _ = fs::remove_file(&manifest_path);
    if rollback_dir.exists() {
        let _ = fs::remove_dir_all(&rollback_dir);
    }
    let _ = sync_dir(target_dir);

    Ok(verification)
}

/// Attempts to remove every newly installed file and restore every file moved into `rollback_dir`.
///
/// NEVER deletes `rollback_dir` or clears the cutover manifest if ANY installed-file removal or
/// rollback rename fails, preventing a mixed generation from passing as clean (`X3-2`, `C2-1`).
fn abort_cutover_with_rollback(
    moved_aside: &[(PathBuf, PathBuf)],
    installed: &[PathBuf],
    rollback_dir: &Path,
    manifest_path: &Path,
    target_dir: &Path,
    cause: String,
) -> StorageError {
    let mut cleanup_errors = Vec::new();
    for p in installed {
        match fs::remove_file(p) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => cleanup_errors.push(format!("remove installed '{}': {e}", p.display())),
        }
    }
    if let Err(rb_errs) = rollback_moved(moved_aside) {
        cleanup_errors.extend(rb_errs);
    }

    if !cleanup_errors.is_empty() {
        return StorageError::Domain(format!(
            "restore cutover aborted ({cause}) AND rollback encountered errors ({}); original files and recovery marker are PRESERVED in '{}' (manifest '{}')",
            cleanup_errors.join("; "),
            rollback_dir.display(),
            manifest_path.display()
        ));
    }

    // Only remove rollback_dir if it is completely empty (never `remove_dir_all`!).
    let dir_clean = !rollback_dir.exists() || fs::remove_dir(rollback_dir).is_ok();
    if dir_clean {
        let _ = fs::remove_file(manifest_path);
        let _ = sync_dir(target_dir);
        StorageError::Domain(format!(
            "restore cutover aborted ({cause}); original files were rolled back cleanly"
        ))
    } else {
        StorageError::Domain(format!(
            "restore cutover aborted ({cause}); rollback directory '{}' and manifest '{}' were preserved because rollback directory is not empty",
            rollback_dir.display(),
            manifest_path.display()
        ))
    }
}

fn rollback_moved(moved: &[(PathBuf, PathBuf)]) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    for (orig, saved) in moved.iter().rev() {
        if let Err(e) = fs::rename(saved, orig) {
            errors.push(format!(
                "rename '{}' -> '{}': {e}",
                saved.display(),
                orig.display()
            ));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

struct TempDirCleanup(PathBuf);
impl Drop for TempDirCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn mark_staged_ledger_disaster_recovery(
    staged_db: &Path,
    staged_anchor: &Path,
    has_anchor: bool,
    key: &SecretString,
) -> Result<(), StorageError> {
    let anchor_store: Box<dyn crate::audit::AuditAnchorStore> = if has_anchor {
        Box::new(FileAuditAnchor::new(staged_anchor))
    } else {
        Box::new(InMemoryAuditAnchor::default())
    };
    let mut ledger = Ledger::open(staged_db, key.clone(), anchor_store)?;
    let now = Utc::now();

    // Promote every RiskCheck/Submitting order across all accounts to Unknown so startup recovery
    // never auto-redispatches orders that may have left after the snapshot was taken.
    let account_ids = ledger.list_account_ids()?;
    for account_id in &account_ids {
        for mode in [om_domain::TradingMode::Paper, om_domain::TradingMode::Live] {
            let open = ledger.load_open_orders(account_id, mode)?;
            for mut order in open {
                if matches!(order.state, OrderState::RiskCheck | OrderState::Submitting) {
                    let from = order.state;
                    if from == OrderState::RiskCheck {
                        order
                            .apply(om_domain::OrderEvent::RiskPassedAndDequeued, now)
                            .map_err(|e| StorageError::Domain(e.to_string()))?;
                    }
                    order
                        .apply(om_domain::OrderEvent::SubmissionAmbiguous, now)
                        .map_err(|e| StorageError::Domain(e.to_string()))?;
                    ledger.save_order_transition(
                        &mut order,
                        Some(from),
                        "RestoredFromBackupMarkUnknown",
                        r#"{"reason":"restored_from_backup_suppress_auto_redispatch"}"#,
                        now,
                    )?;
                }
            }
        }
        ledger.set_account_halted(
            account_id,
            true,
            Some("RESTORED_FROM_BACKUP: reconcile post-backup broker state before resuming"),
            now,
        )?;
    }

    // Abandon any mid-flight Flatten sessions captured in the backup so they cannot auto-resume
    // on startup and close positions opened after the backup (`C2-7`).
    let abandoned_flattens = ledger.abandon_active_flatten_sessions_for_disaster_recovery(now)?;

    let restore_payload = serde_json::json!({
        "disaster_recovery_halt": true,
        "abandoned_flatten_sessions": abandoned_flattens,
    })
    .to_string();
    ledger.record_operator_event("LEDGER_RESTORED_FROM_BACKUP", &restore_payload, now)?;

    // Checkpoint WAL cleanly back into the single staged DB file before cutover.
    let (conn, _, _) = ledger.backup_snapshot_inputs()?;
    conn.pragma_update(None, "wal_checkpoint", "TRUNCATE")?;
    drop(ledger);
    for suffix in ["-wal", "-shm"] {
        let sidecar = PathBuf::from(format!("{}{}", staged_db.display(), suffix));
        if sidecar.exists() {
            let _ = fs::remove_file(sidecar);
        }
    }
    Ok(())
}

fn verify_payload(
    payload: &BackupPayload,
    key: &SecretString,
) -> Result<BackupVerification, StorageError> {
    let temp = TempDirGuard::create("om-backup-verify")?;
    let db_path = temp.path().join("ledger.db");
    write_staged_0600(&db_path, &payload.db_bytes)?;

    // 1) SQLite PRAGMA integrity_check catches B-tree/index/page corruption outside audit_log.
    {
        let conn = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let check: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        if check != "ok" {
            return Err(StorageError::AuditIntegrity(format!(
                "SQLite PRAGMA integrity_check failed: {check}"
            )));
        }
    }

    // 2) Full HMAC-SHA256 audit chain + signed external anchor verification.
    let mut ledger = if let Some(ref anchor_json) = payload.anchor_json {
        let anchor_path = temp.path().join("audit.anchor");
        let _: AuditAnchor = serde_json::from_str(anchor_json)?;
        write_staged_0600(&anchor_path, anchor_json.as_bytes())?;
        Ledger::open(
            &db_path,
            key.clone(),
            Box::new(FileAuditAnchor::new(&anchor_path)),
        )?
    } else {
        Ledger::open(
            &db_path,
            key.clone(),
            Box::new(InMemoryAuditAnchor::default()),
        )?
    };

    let audit = ledger.verify_audit_chain()?;
    Ok(BackupVerification {
        format_version: payload.meta.format_version,
        created_utc: payload.meta.created_utc,
        db_bytes: payload.db_bytes.len(),
        has_anchor: payload.anchor_json.is_some(),
        has_paper_snapshot: payload.paper_bytes.is_some(),
        sqlite_integrity_ok: true,
        audit_entries_checked: audit.entries_checked,
        audit_latest_seq: audit.latest_seq,
    })
}

fn encode_payload(payload: &BackupPayload) -> Result<Vec<u8>, StorageError> {
    let meta_bytes = serde_json::to_vec(&payload.meta)?;
    let anchor_bytes = payload
        .anchor_json
        .as_deref()
        .map(str::as_bytes)
        .unwrap_or(&[]);
    let paper_bytes = payload.paper_bytes.as_deref().unwrap_or(&[]);

    let meta_len = u32::try_from(meta_bytes.len())
        .map_err(|_| StorageError::Domain("backup metadata too large".into()))?;
    let db_len = u64::try_from(payload.db_bytes.len())
        .map_err(|_| StorageError::Domain("backup db too large".into()))?;
    let anchor_len = u32::try_from(anchor_bytes.len())
        .map_err(|_| StorageError::Domain("backup anchor too large".into()))?;
    let paper_len = u64::try_from(paper_bytes.len())
        .map_err(|_| StorageError::Domain("backup paper snapshot too large".into()))?;

    let total = 4
        + meta_bytes.len()
        + 8
        + payload.db_bytes.len()
        + 4
        + anchor_bytes.len()
        + 8
        + paper_bytes.len();
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&meta_len.to_be_bytes());
    out.extend_from_slice(&meta_bytes);
    out.extend_from_slice(&db_len.to_be_bytes());
    out.extend_from_slice(&payload.db_bytes);
    out.extend_from_slice(&anchor_len.to_be_bytes());
    out.extend_from_slice(anchor_bytes);
    out.extend_from_slice(&paper_len.to_be_bytes());
    out.extend_from_slice(paper_bytes);
    Ok(out)
}

fn decode_payload(mut bytes: &[u8]) -> Result<BackupPayload, StorageError> {
    fn take<'a>(src: &mut &'a [u8], n: usize) -> Result<&'a [u8], StorageError> {
        if src.len() < n {
            return Err(StorageError::AuditIntegrity(
                "backup payload truncated".into(),
            ));
        }
        let (head, tail) = src.split_at(n);
        *src = tail;
        Ok(head)
    }

    let meta_len = u32::from_be_bytes(take(&mut bytes, 4)?.try_into().unwrap()) as usize;
    let meta: BackupMetadata = serde_json::from_slice(take(&mut bytes, meta_len)?)?;
    if meta.format_version != BACKUP_FORMAT_VERSION {
        return Err(StorageError::AuditIntegrity(format!(
            "backup payload version mismatch: {}",
            meta.format_version
        )));
    }
    let db_len = usize::try_from(u64::from_be_bytes(take(&mut bytes, 8)?.try_into().unwrap()))
        .map_err(|_| StorageError::AuditIntegrity("invalid db length".into()))?;
    let db_bytes = take(&mut bytes, db_len)?.to_vec();

    let anchor_len = u32::from_be_bytes(take(&mut bytes, 4)?.try_into().unwrap()) as usize;
    let anchor_slice = take(&mut bytes, anchor_len)?;
    let anchor_json = if anchor_slice.is_empty() {
        None
    } else {
        Some(
            String::from_utf8(anchor_slice.to_vec())
                .map_err(|e| StorageError::AuditIntegrity(format!("non-UTF8 anchor: {e}")))?,
        )
    };

    let paper_len = usize::try_from(u64::from_be_bytes(take(&mut bytes, 8)?.try_into().unwrap()))
        .map_err(|_| StorageError::AuditIntegrity("invalid paper length".into()))?;
    let paper_slice = take(&mut bytes, paper_len)?;
    let paper_bytes = (!paper_slice.is_empty()).then(|| paper_slice.to_vec());

    if !bytes.is_empty() {
        return Err(StorageError::AuditIntegrity(
            "unexpected trailing bytes in backup payload".into(),
        ));
    }

    Ok(BackupPayload {
        meta,
        db_bytes,
        anchor_json,
        paper_bytes,
    })
}

fn derive_aead_key(secret: &SecretString) -> Result<LessSafeKey, StorageError> {
    let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, HKDF_SALT);
    let prk = salt.extract(secret.expose_secret().as_bytes());
    let okm = prk
        .expand(&[HKDF_INFO], &AES_256_GCM)
        .map_err(|_| StorageError::Domain("backup key derivation failed".into()))?;
    let unbound = UnboundKey::from(okm);
    Ok(LessSafeKey::new(unbound))
}

fn encrypt_archive(plaintext: &[u8], secret: &SecretString) -> Result<Vec<u8>, StorageError> {
    let aead_key = derive_aead_key(secret)?;
    let rng = SystemRandom::new();
    let mut nonce_bytes = [0u8; NONCE_LEN];
    rng.fill(&mut nonce_bytes)
        .map_err(|_| StorageError::Domain("backup CSPRNG failure".into()))?;

    let mut header = Vec::with_capacity(HEADER_LEN);
    header.extend_from_slice(BACKUP_MAGIC);
    header.extend_from_slice(&BACKUP_FORMAT_VERSION.to_be_bytes());
    header.extend_from_slice(&nonce_bytes);

    let mut in_out = plaintext.to_vec();
    let nonce = Nonce::assume_unique_for_key(nonce_bytes);
    aead_key
        .seal_in_place_append_tag(nonce, Aad::from(&header), &mut in_out)
        .map_err(|_| StorageError::Domain("backup encryption failed".into()))?;

    let mut out = Vec::with_capacity(header.len() + in_out.len());
    out.extend_from_slice(&header);
    out.extend_from_slice(&in_out);
    Ok(out)
}

fn decrypt_payload(raw: &[u8], secret: &SecretString) -> Result<BackupPayload, StorageError> {
    if raw.len() < HEADER_LEN + aead::AES_256_GCM.tag_len() {
        return Err(StorageError::AuditIntegrity(
            "backup archive truncated or invalid".into(),
        ));
    }
    if &raw[0..4] != BACKUP_MAGIC {
        return Err(StorageError::AuditIntegrity(
            "backup archive has invalid magic header".into(),
        ));
    }
    let version = u16::from_be_bytes([raw[4], raw[5]]);
    if version != BACKUP_FORMAT_VERSION {
        return Err(StorageError::AuditIntegrity(format!(
            "unsupported backup format version {version} (expected {BACKUP_FORMAT_VERSION})"
        )));
    }
    let mut nonce_bytes = [0u8; NONCE_LEN];
    nonce_bytes.copy_from_slice(&raw[6..HEADER_LEN]);
    let header = &raw[..HEADER_LEN];

    let aead_key = derive_aead_key(secret)?;
    let mut ciphertext = raw[HEADER_LEN..].to_vec();
    let plaintext = aead_key
        .open_in_place(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::from(header),
            &mut ciphertext,
        )
        .map_err(|_| {
            StorageError::AuditIntegrity(
                "backup decryption/authentication failed (wrong key or tampered archive)".into(),
            )
        })?;
    decode_payload(plaintext)
}

/// Publishes a brand-new encrypted archive with `0600` permissions and strict no-clobber
/// (`O_CREAT | O_EXCL` via `hard_link` from synced temp file so `path` is never partially written
/// and can NEVER overwrite an existing file!).
fn write_new_0600_no_clobber(path: &Path, bytes: &[u8]) -> Result<(), StorageError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(io_err)?;

    let tmp = parent.join(format!(".ombackup-tmp-{}", Uuid::new_v4()));
    {
        let mut opts = OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp).map_err(io_err)?;
        f.write_all(bytes).map_err(io_err)?;
        f.sync_all().map_err(io_err)?;
    }

    // `hard_link` fails atomically with AlreadyExists if `path` already exists (no TOCTOU clobber!).
    let link_res = fs::hard_link(&tmp, path);
    let _ = fs::remove_file(&tmp);
    link_res.map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            StorageError::Domain(format!(
                "refusing to overwrite existing file at '{}'",
                path.display()
            ))
        } else {
            io_err(e)
        }
    })?;
    set_mode_0600(path)?;
    sync_dir(parent)
}

fn write_staged_0600(path: &Path, bytes: &[u8]) -> Result<(), StorageError> {
    let mut opts = OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path).map_err(io_err)?;
    f.write_all(bytes).map_err(io_err)?;
    f.sync_all().map_err(io_err)?;
    set_mode_0600(path)
}

fn sync_dir(dir: &Path) -> Result<(), StorageError> {
    File::open(dir).and_then(|d| d.sync_all()).map_err(io_err)
}

#[cfg(unix)]
fn set_mode_0600(path: &Path) -> Result<(), StorageError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(io_err)
}

#[cfg(not(unix))]
fn set_mode_0600(_path: &Path) -> Result<(), StorageError> {
    Ok(())
}

#[cfg(unix)]
fn set_mode_0700(path: &Path) -> Result<(), StorageError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(io_err)
}

#[cfg(not(unix))]
fn set_mode_0700(_path: &Path) -> Result<(), StorageError> {
    Ok(())
}

fn io_err(e: std::io::Error) -> StorageError {
    StorageError::Domain(format!("backup I/O error: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::AccountRecord;
    use om_domain::{
        Exchange, Money, Order, OrderEvent, OrderRole, OrderSource, OrderType, Price, Product,
        Side, TradingMode, Validity,
    };
    use rust_decimal::Decimal;

    fn sample_ledger(dir: &Path, key: &SecretString) -> Ledger {
        let db = dir.join("ledger.db");
        let anchor = dir.join("audit.anchor");
        let mut ledger =
            Ledger::open(&db, key.clone(), Box::new(FileAuditAnchor::new(&anchor))).unwrap();
        let now = Utc::now();
        ledger
            .upsert_account(&AccountRecord {
                account_id: "PAPER-BKP".into(),
                label: "Paper Backup".into(),
                color_hex: "#2563EB".into(),
                mode_default: TradingMode::Paper,
                bod_capital: Money::new(Decimal::from(500_000)),
                is_halted: false,
                halt_reason: None,
                updated_utc: now,
            })
            .unwrap();
        ledger
    }

    #[test]
    fn encrypted_backup_round_trip_no_clobber_disaster_recovery_and_paper_bundle() {
        let src = TempDirGuard::create("om-bkp-src").unwrap();
        let out_dir = TempDirGuard::create("om-bkp-out").unwrap();
        let dst = TempDirGuard::create("om-bkp-dst").unwrap();
        let key = SecretString::new("backup-test-hmac-key-32-bytes-ok");
        let mut ledger = sample_ledger(src.path(), &key);

        // Save a queued RiskCheck order so restore MUST promote it to Unknown (X1-12)!
        let now = Utc::now();
        let mut queued = Order::new_draft(
            "PAPER-BKP",
            TradingMode::Paper,
            OrderSource::Cli,
            OrderRole::Entry,
            Exchange::NSE,
            "INFY",
            408065,
            Side::Buy,
            Product::MIS,
            OrderType::Limit,
            Validity::Day,
            5,
            Some(Price::from_str_exact("1500.00").unwrap()),
            None,
            None,
            None,
            None,
            now,
        )
        .unwrap();
        ledger
            .save_order_transition(&mut queued, None, "Draft", "{}", now)
            .unwrap();
        let f = Some(queued.state);
        queued.apply(OrderEvent::BeginRiskCheck, now).unwrap();
        ledger
            .save_order_transition(&mut queued, f, "RiskCheck", "{}", now)
            .unwrap();

        // Refuses relative path and refuses writing inside protected live home dir!
        assert!(ledger
            .create_encrypted_backup(Path::new("rel.ombackup"), Some(src.path()), now)
            .is_err());
        assert!(ledger
            .create_encrypted_backup(&src.path().join("ledger.db"), Some(src.path()), now)
            .is_err());

        // Ledger-only backup API creates a verified encrypted archive without unchecked Paper bytes.
        let ledger_only_file = out_dir.path().join("ledger-only.ombackup");
        let lo_summary = ledger
            .create_encrypted_backup(&ledger_only_file, Some(src.path()), now)
            .unwrap();
        assert!(!lo_summary.has_paper_snapshot);
        assert!(ledger
            .create_encrypted_backup(&ledger_only_file, Some(src.path()), now)
            .is_err());

        // Paper-bundled backups go through the checked quiescent-checkpoint path (`X1-13`).
        let backup_file = out_dir.path().join("om.ombackup");
        let source = BackupSnapshotSource {
            db_path: src.path().join("ledger.db"),
            anchor_path: Some(src.path().join("audit.anchor")),
            protected_dir: Some(src.path().to_path_buf()),
        };
        let summary = create_encrypted_backup_from_paths_with_paper(
            &source,
            &key,
            &backup_file,
            now,
            Some(&|_ts| Ok(("paper-PAPER-BKP.json".into(), br#"{"paper":"ok"}"#.to_vec()))),
        )
        .unwrap();
        assert!(summary.encrypted_bytes > HEADER_LEN);
        assert!(summary.has_paper_snapshot);

        // No-clobber: creating at the same path a second time MUST fail and keep original intact!
        let orig_bytes = fs::read(&backup_file).unwrap();
        assert!(ledger
            .create_encrypted_backup(&backup_file, Some(src.path()), now)
            .is_err());
        assert_eq!(fs::read(&backup_file).unwrap(), orig_bytes);

        // Plaintext account name must not appear in the encrypted archive.
        assert!(!orig_bytes.windows(9).any(|w| w == b"PAPER-BKP"));

        // Verify passes with matching key and runs PRAGMA integrity_check.
        let ver = verify_encrypted_backup(&backup_file, &key).unwrap();
        assert!(ver.has_anchor);
        assert!(ver.has_paper_snapshot);
        assert!(ver.sqlite_integrity_ok);

        // Wrong key & single-bit tamper fail closed.
        let wrong_key = SecretString::new("different-key-must-fail-decrypt!!");
        assert!(matches!(
            verify_encrypted_backup(&backup_file, &wrong_key),
            Err(StorageError::AuditIntegrity(_))
        ));
        let mut tampered = orig_bytes.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;
        let tampered_path = out_dir.path().join("tampered.ombackup");
        fs::write(&tampered_path, &tampered).unwrap();
        assert!(matches!(
            verify_encrypted_backup(&tampered_path, &key),
            Err(StorageError::AuditIntegrity(_))
        ));

        // Restore into fresh directory succeeds, restores paper file, halts account, and promotes
        // RiskCheck order to Unknown (X1-12)!
        let restored = restore_encrypted_backup(&backup_file, dst.path(), &key, false).unwrap();
        assert_eq!(restored.audit_entries_checked, summary.audit_entries);
        assert_eq!(
            fs::read(dst.path().join("paper-PAPER-BKP.json")).unwrap(),
            br#"{"paper":"ok"}"#
        );

        let opened = Ledger::open(
            dst.path().join("ledger.db"),
            key.clone(),
            Box::new(FileAuditAnchor::new(dst.path().join("audit.anchor"))),
        )
        .unwrap();
        let acc = opened.get_account("PAPER-BKP").unwrap().unwrap();
        assert!(acc.is_halted, "restored account MUST start halted");
        assert!(acc
            .halt_reason
            .as_deref()
            .unwrap_or("")
            .contains("RESTORED_FROM_BACKUP"));
        let restored_ord = opened
            .find_by_internal_id(queued.internal_id)
            .unwrap()
            .unwrap();
        assert!(
            matches!(restored_ord.state, OrderState::Unknown { .. }),
            "restored RiskCheck order must become Unknown, got {:?}",
            restored_ord.state
        );

        // Refuses overwrite without --force, allows recoverable cutover with --force.
        assert!(restore_encrypted_backup(&backup_file, dst.path(), &key, false).is_err());
        assert!(restore_encrypted_backup(&backup_file, dst.path(), &key, true).is_ok());
    }

    #[test]
    fn restore_abandons_active_flatten_detects_interrupted_cutover_and_preserves_failed_rollback() {
        let src = TempDirGuard::create("om-bkp-flat-src").unwrap();
        let out_dir = TempDirGuard::create("om-bkp-flat-out").unwrap();
        let dst = TempDirGuard::create("om-bkp-flat-dst").unwrap();
        let key = SecretString::new("backup-flatten-cutover-key-32b!!");
        let mut ledger = sample_ledger(src.path(), &key);
        let now = Utc::now();

        // Persist an active Flatten session before backup (`C2-7`).
        let flat_id = Uuid::new_v4();
        ledger
            .save_flatten_session_state(
                flat_id,
                "PAPER-BKP",
                TradingMode::Paper,
                "Active",
                r#"{"flatten_id":"test","status":"Active"}"#,
                now,
                now,
            )
            .unwrap();

        // Anchor-before-VACUUM ordering (`C2-2`, `X2-3`): even if a new audited write lands on the
        // live ledger right before/during backup, off-actor backup captures anchor first and passes
        // verification cleanly.
        let backup_file = out_dir.path().join("with-flatten.ombackup");
        let source = BackupSnapshotSource {
            db_path: src.path().join("ledger.db"),
            anchor_path: Some(src.path().join("audit.anchor")),
            protected_dir: Some(src.path().to_path_buf()),
        };
        let paper_captured_after_db = std::sync::atomic::AtomicBool::new(false);
        let summary = create_encrypted_backup_from_paths_with_paper(
            &source,
            &key,
            &backup_file,
            now,
            Some(&|_ts| {
                paper_captured_after_db.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(("paper-PAPER-BKP.json".into(), br#"{"seq":2}"#.to_vec()))
            }),
        )
        .unwrap();
        assert!(paper_captured_after_db.load(std::sync::atomic::Ordering::SeqCst));
        assert!(summary.has_paper_snapshot);

        // Restore marks active Flatten session as Abandoned so startup cannot auto-resume it (`C2-7`).
        restore_encrypted_backup(&backup_file, dst.path(), &key, false).unwrap();
        let restored_ledger = Ledger::open(
            dst.path().join("ledger.db"),
            key.clone(),
            Box::new(FileAuditAnchor::new(dst.path().join("audit.anchor"))),
        )
        .unwrap();
        assert!(
            restored_ledger
                .load_flatten_sessions_json("PAPER-BKP", true)
                .unwrap()
                .is_empty(),
            "active Flatten sessions must be abandoned on disaster-recovery restore"
        );

        // Interrupted cutover detection (`C2-1`, `X1-11`): a leftover manifest or rollback dir
        // MUST cause both startup check and restore to fail closed.
        let manifest_path = dst.path().join(RESTORE_MANIFEST_NAME);
        fs::write(&manifest_path, b"{}").unwrap();
        assert!(check_incomplete_restore_cutover(dst.path()).is_err());
        assert!(restore_encrypted_backup(&backup_file, dst.path(), &key, true).is_err());
        fs::remove_file(&manifest_path).unwrap();

        let leftover_rb = dst.path().join(format!("{RESTORE_ROLLBACK_PREFIX}manual"));
        fs::create_dir_all(&leftover_rb).unwrap();
        assert!(check_incomplete_restore_cutover(dst.path()).is_err());
        fs::remove_dir(&leftover_rb).unwrap();
        assert!(check_incomplete_restore_cutover(dst.path()).is_ok());

        // Failed rollback preservation (`C2-1`, `X1-11`): when a rollback rename fails, the
        // rollback directory and surviving original file MUST NOT be deleted.
        let rb_dir = dst
            .path()
            .join(format!("{RESTORE_ROLLBACK_PREFIX}failtest"));
        fs::create_dir_all(&rb_dir).unwrap();
        let saved_original = rb_dir.join("ledger.db");
        fs::write(&saved_original, b"precious-original-ledger").unwrap();
        let impossible_orig = dst.path().join("missing-parent-dir").join("ledger.db");
        let manifest = dst.path().join(RESTORE_MANIFEST_NAME);
        fs::write(&manifest, b"{}").unwrap();

        let err = abort_cutover_with_rollback(
            &[(impossible_orig, saved_original.clone())],
            &[],
            &rb_dir,
            &manifest,
            dst.path(),
            "simulated install failure".into(),
        );
        assert!(err.to_string().contains("PRESERVED"), "{err}");
        assert!(
            saved_original.exists(),
            "failed rollback MUST NEVER delete the surviving original file"
        );
        assert_eq!(
            fs::read(&saved_original).unwrap(),
            b"precious-original-ledger"
        );

        // Installed-file removal failure (`X3-2`): if removing a newly installed path fails during
        // rollback, `.restore-in-progress.json` MUST remain so a mixed generation is not masked!
        let bad_installed_dir = dst.path().join("nonempty-installed-dir");
        fs::create_dir_all(&bad_installed_dir).unwrap();
        fs::write(bad_installed_dir.join("child"), b"x").unwrap();
        let rb_dir2 = dst.path().join(format!("{RESTORE_ROLLBACK_PREFIX}cleanrb"));
        fs::create_dir_all(&rb_dir2).unwrap();
        let manifest2 = dst.path().join(RESTORE_MANIFEST_NAME);
        fs::write(&manifest2, b"{}").unwrap();
        let err2 = abort_cutover_with_rollback(
            &[],
            std::slice::from_ref(&bad_installed_dir),
            &rb_dir2,
            &manifest2,
            dst.path(),
            "simulated later install failure".into(),
        );
        assert!(err2.to_string().contains("PRESERVED"), "{err2}");
        assert!(
            manifest2.exists(),
            "cutover manifest must stay on disk when removing an installed file fails"
        );
        let _ = fs::remove_dir_all(&bad_installed_dir);
        let _ = fs::remove_dir_all(&rb_dir2);
        let _ = fs::remove_file(&manifest2);

        // Shared quiescent checkpoint (`X1-13`): if a ledger write lands between SQLite capture
        // and Paper capture, the checkpoint retries and succeeds cleanly on the next quiescent try.
        let src_db = src.path().join("ledger.db");
        let retry_backup = out_dir.path().join("checkpoint-retry.ombackup");
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let mut live_ledger = Ledger::open(
            &src_db,
            key.clone(),
            Box::new(FileAuditAnchor::new(src.path().join("audit.anchor"))),
        )
        .unwrap();
        let summary2 = create_encrypted_backup_from_paths_with_paper(
            &source,
            &key,
            &retry_backup,
            now,
            Some(&|_ts| {
                if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    // Simulate an intervening ledger mutation right between SQLite and Paper capture!
                    let mut conn = Connection::open(&src_db).unwrap();
                    let mut tmp_l = Ledger::open(
                        &src_db,
                        key.clone(),
                        Box::new(FileAuditAnchor::new(src.path().join("audit.anchor"))),
                    )
                    .unwrap();
                    let _ = tmp_l.record_operator_event("CONCURRENT_TEST", "{}", Utc::now());
                    let _ = &mut conn;
                }
                Ok(("paper-PAPER-BKP.json".into(), br#"{"seq":3}"#.to_vec()))
            }),
        )
        .unwrap();
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "checkpoint must retry when an intervening ledger write occurred"
        );
        assert!(summary2.has_paper_snapshot);

        // Unsettled checkpoint (`X1-13`): if the ledger keeps advancing relative to Paper capture
        // on every attempt, backup MUST fail closed and write NO mismatched archive.
        let never_settled_backup = out_dir.path().join("never-settled.ombackup");
        let unsettled = create_encrypted_backup_from_paths_with_paper(
            &source,
            &key,
            &never_settled_backup,
            now,
            Some(&|_ts| {
                let mut tmp_l = Ledger::open(
                    &src_db,
                    key.clone(),
                    Box::new(FileAuditAnchor::new(src.path().join("audit.anchor"))),
                )
                .unwrap();
                let _ = tmp_l.record_operator_event("ALWAYS_ADVANCING", "{}", Utc::now());
                Ok((
                    "paper-PAPER-BKP.json".into(),
                    br#"{"seq":"stale"}"#.to_vec(),
                ))
            }),
        );
        assert!(
            unsettled.is_err(),
            "stale Paper capture paired with continuously advancing ledger must fail closed"
        );
        assert!(
            !never_settled_backup.exists(),
            "failed unsettled checkpoint must never publish a mismatched archive"
        );
        let _ = &mut live_ledger;
    }
}
