//! Secrets from the macOS Keychain (`ADR-14`).

use om_storage::{KeychainError, MacOsKeychainStore, SecretStore, SecretString};
use uuid::Uuid;

const KEYCHAIN_SERVICE: &str = "com.om.terminal";
const AUDIT_KEY_ITEM: &str = "om_audit_hmac_key";

/// The key that signs the audit chain.
///
/// A new key is created only together with a new ledger. With an existing ledger, a missing key
/// means the wrong Keychain or a lost item: a fresh key would make every old entry look forged,
/// halt trading, and hide the real cause.
pub fn audit_key(ledger_exists: bool) -> Result<SecretString, String> {
    if let Ok(key) = std::env::var("OM_AUDIT_HMAC_KEY") {
        if !key.trim().is_empty() {
            return Ok(SecretString::new(key.trim().to_string()));
        }
    }
    resolve_audit_key(&MacOsKeychainStore::new(KEYCHAIN_SERVICE), ledger_exists)
}

fn resolve_audit_key(
    keychain: &dyn SecretStore,
    ledger_exists: bool,
) -> Result<SecretString, String> {
    let advice = "unlock the Keychain, or set OM_AUDIT_HMAC_KEY for headless development";
    match keychain.get_secret(AUDIT_KEY_ITEM) {
        Ok(key) => Ok(key),
        Err(KeychainError::NotFound(_)) if ledger_exists => Err(format!(
            "the ledger exists but its audit key '{AUDIT_KEY_ITEM}' is not in the Keychain. \
             Restore the key; a new one cannot verify this ledger"
        )),
        Err(KeychainError::NotFound(_)) => {
            let key = SecretString::new(format!(
                "{}{}",
                Uuid::new_v4().simple(),
                Uuid::new_v4().simple()
            ));
            keychain
                .set_secret(AUDIT_KEY_ITEM, &key)
                .map_err(|e| format!("cannot store the new audit key: {e} ({advice})"))?;
            Ok(key)
        }
        Err(e) => Err(format!("cannot read the audit key: {e} ({advice})")),
    }
}

/// Today's Kite access token for an account, if one was stored.
pub fn kite_access_token(account_id: &str) -> Option<SecretString> {
    MacOsKeychainStore::new(KEYCHAIN_SERVICE)
        .get_secret(&format!("kite_access_token_{account_id}"))
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use om_storage::InMemorySecretStore;

    #[test]
    fn a_key_is_created_only_for_a_new_ledger() {
        let keychain = InMemorySecretStore::default();
        let error = resolve_audit_key(&keychain, true).unwrap_err();
        assert!(error.contains("Restore the key"), "{error}");
        assert!(keychain.get_secret(AUDIT_KEY_ITEM).is_err());

        let created = resolve_audit_key(&keychain, false).unwrap();
        let again = resolve_audit_key(&keychain, true).unwrap();
        assert_eq!(created.expose_secret(), again.expose_secret());
    }
}
