//! Durable records and secrets.
//!
//! | Module | Contents |
//! | --- | --- |
//! | [`ledger`] | [`Ledger`], the only access to the SQLite database: orders, fills, decisions, instruments |
//! | [`audit`] | The audit chain, and the signed anchor kept outside the database |
//! | [`keychain`] | [`SecretStore`] and its macOS Keychain implementation |
//! | [`migrations`] | Database schema, applied in order when a ledger is opened |
//!
//! An order change and its audit entry are saved in one transaction. The anchor shows whether
//! entries were later removed from the end of the chain, which the chain alone cannot show.

pub mod audit;
pub mod backup;
pub mod keychain;
pub mod ledger;
pub mod migrations;

pub use audit::{
    AnchorStoreError, AuditAnchor, AuditAnchorStore, AuditEntry, AuditError, AuditOpError,
    AuditVerification, FileAuditAnchor, InMemoryAuditAnchor,
};
pub use backup::{
    check_incomplete_restore_cutover, create_encrypted_backup_from_paths,
    create_encrypted_backup_from_paths_with_paper, restore_encrypted_backup,
    verify_encrypted_backup, BackupSnapshotSource, BackupSummary, BackupVerification,
};
pub use keychain::{
    InMemorySecretStore, KeychainError, MacOsKeychainStore, SecretStore, SecretString,
};
pub use ledger::{
    AccountRecord, FillCompleteness, FillRecord, FillWriteOutcome, Ledger, OrderFillShortfall,
    RecentSubmission, RiskConfigStateRow, RiskDecisionRecord, StorageError, TradingLockStateRow,
    WriteOutcome,
};
