//! One audited-write sequence for every ledger mutation that seals the audit chain.
//!
//! The sequence is: check integrity, copy the key and head, open a transaction, let the
//! caller change rows and append any earlier entries, append this write's own entry,
//! commit, latch integrity on an audit failure, advance the head, and save the anchor.

use super::{AnchorWritePolicy, Ledger, StorageError, WriteOutcome};
use crate::audit::{self, AuditEntry};
use crate::keychain::SecretString;
use chrono::{DateTime, Utc};
use rusqlite::Transaction;

/// What the caller's SQL did with the open transaction.
pub(super) enum AuditedBody<T> {
    /// Append `event` with this payload, then commit and save the anchor.
    Seal { value: T, payload: String },
    /// The caller already appended every entry, in order, after each row change.
    /// Commit and anchor the last of those entries.
    Appended { value: T },
    /// Commit without an audit row. The head and the anchor stay unchanged.
    Commit { value: T },
    /// The caller already rolled the transaction back.
    RolledBack { value: T },
}

impl<T> AuditedBody<T> {
    pub(super) fn seal(value: T, payload: String) -> Self {
        Self::Seal { value, payload }
    }
}

/// Open transaction plus the copied HMAC key and the running audit head.
pub(super) struct AuditSession<'a> {
    tx: Option<Transaction<'a>>,
    key: SecretString,
    head: Option<(i64, String)>,
    last_entry: Option<AuditEntry>,
}

impl<'a> AuditSession<'a> {
    pub(super) fn transaction(&self) -> &Transaction<'a> {
        self.tx.as_ref().expect("audit transaction is open")
    }

    /// Append one chained entry and advance the head used by the next append.
    pub(super) fn append(
        &mut self,
        event: &str,
        payload: &str,
        at: DateTime<Utc>,
    ) -> Result<AuditEntry, StorageError> {
        let entry = {
            let tx = self.tx.as_ref().expect("audit transaction is open");
            let expected = self.head.as_ref().map(|(seq, hash)| (*seq, hash.as_str()));
            audit::append_entry_checked(
                tx,
                self.key.expose_secret().as_bytes(),
                expected,
                event,
                payload,
                at,
            )?
        };
        self.head = Some((entry.seq, entry.entry_hash.clone()));
        self.last_entry = Some(entry.clone());
        Ok(entry)
    }

    pub(super) fn rollback(&mut self) -> Result<(), StorageError> {
        self.tx
            .take()
            .expect("audit transaction is open")
            .rollback()?;
        Ok(())
    }

    fn commit(&mut self) -> Result<(), StorageError> {
        self.tx
            .take()
            .expect("audit transaction is open")
            .commit()?;
        Ok(())
    }
}

impl Ledger {
    /// `event` / the payload inside [`AuditedBody::Seal`] are this write's audit entry.
    /// `work` runs in the transaction and may append earlier entries on the same head.
    pub(super) fn audited_write<T>(
        &mut self,
        event: &str,
        now_utc: DateTime<Utc>,
        work: impl FnOnce(&mut AuditSession<'_>) -> Result<AuditedBody<T>, StorageError>,
    ) -> Result<(T, WriteOutcome), StorageError> {
        let anchor_policy = self.ensure_writable_integrity()?;
        self.audited_write_open(event, now_utc, anchor_policy, work)
    }

    /// Same sequence as [`Self::audited_write`] after the caller has already checked integrity.
    ///
    /// `record_fill_and_order_transition` checks the fill before opening a transaction, and a
    /// bad anchor must still fail before that check.
    pub(super) fn audited_write_open<T>(
        &mut self,
        event: &str,
        now_utc: DateTime<Utc>,
        anchor_policy: AnchorWritePolicy,
        work: impl FnOnce(&mut AuditSession<'_>) -> Result<AuditedBody<T>, StorageError>,
    ) -> Result<(T, WriteOutcome), StorageError> {
        let key = self.audit_hmac_key.clone();
        let expected = self.expected_head.clone();
        let finished = {
            let tx = self.conn.transaction()?;
            let mut session = AuditSession {
                tx: Some(tx),
                key,
                head: expected,
                last_entry: None,
            };
            let result = (|| -> Result<(T, Option<AuditEntry>), StorageError> {
                match work(&mut session)? {
                    AuditedBody::RolledBack { value } => Ok((value, None)),
                    AuditedBody::Commit { value } => {
                        session.commit()?;
                        Ok((value, None))
                    }
                    AuditedBody::Seal { value, payload } => {
                        let entry = session.append(event, &payload, now_utc)?;
                        session.commit()?;
                        Ok((value, Some(entry)))
                    }
                    AuditedBody::Appended { value } => {
                        let entry = session.last_entry.clone().ok_or_else(|| {
                            StorageError::AuditIntegrity("audited write appended no entry".into())
                        })?;
                        session.commit()?;
                        Ok((value, Some(entry)))
                    }
                }
            })();
            drop(session);
            result
        };
        let (value, entry) = self.mark_integrity_failed_if_audit_err(finished)?;
        match entry {
            Some(entry) => {
                self.expected_head = Some((entry.seq, entry.entry_hash.clone()));
                Ok((value, self.persist_anchor_nonfatal(&entry, anchor_policy)))
            }
            None => Ok((value, WriteOutcome::Committed)),
        }
    }
}
