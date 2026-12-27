use std::collections::HashMap;
use std::fmt;
use std::process::Command;
use std::sync::RwLock;
use thiserror::Error;

pub const DEFAULT_KEYCHAIN_SERVICE: &str = "com.puneetvyas.om";

/// Redacted secret wrapper so API keys & access tokens can NEVER appear in logs or CLI output (SEC-1, CLI-7).
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }

    /// Explicit opt-in accessor used only inside `om-core` broker connectors.
    pub fn expose_secret(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Debug, Error)]
pub enum KeychainError {
    #[error("secret not found for key '{0}'")]
    NotFound(String),
    #[error("keychain command failed: {0}")]
    Backend(String),
    #[error("unsupported platform for macOS Keychain backend")]
    UnsupportedPlatform,
}

/// Abstract OS secure store boundary (macOS Keychain / Windows DPAPI / Linux Secret Service).
pub trait SecretStore: Send + Sync {
    fn set_secret(&self, key: &str, value: &SecretString) -> Result<(), KeychainError>;
    fn get_secret(&self, key: &str) -> Result<SecretString, KeychainError>;
    fn delete_secret(&self, key: &str) -> Result<(), KeychainError>;
}

/// macOS Login Keychain implementation using `/usr/bin/security` (zero plaintext files on disk, SEC-1).
pub struct MacOsKeychainStore {
    service: String,
}

impl MacOsKeychainStore {
    pub fn new(service: impl Into<String>) -> Self {
        Self {
            service: service.into(),
        }
    }
}

impl Default for MacOsKeychainStore {
    fn default() -> Self {
        Self::new(DEFAULT_KEYCHAIN_SERVICE)
    }
}

impl SecretStore for MacOsKeychainStore {
    fn set_secret(&self, key: &str, value: &SecretString) -> Result<(), KeychainError> {
        if !cfg!(target_os = "macos") {
            return Err(KeychainError::UnsupportedPlatform);
        }
        // Pass secret via `security -i` stdin so the token NEVER shows up in `ps` process argv!
        use std::io::Write;
        use std::process::Stdio;

        let mut child = Command::new("/usr/bin/security")
            .arg("-i")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| KeychainError::Backend(e.to_string()))?;

        if let Some(mut stdin) = child.stdin.take() {
            // Quote safely for `security -i` interactive grammar.
            let esc_service = self.service.replace('"', "\\\"");
            let esc_key = key.replace('"', "\\\"");
            let esc_val = value.expose_secret().replace('"', "\\\"");
            writeln!(
                stdin,
                "add-generic-password -U -s \"{esc_service}\" -a \"{esc_key}\" -w \"{esc_val}\""
            )
            .map_err(|e| KeychainError::Backend(e.to_string()))?;
        }
        let output = child
            .wait_with_output()
            .map_err(|e| KeychainError::Backend(e.to_string()))?;
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(KeychainError::Backend(err));
        }
        Ok(())
    }

    fn get_secret(&self, key: &str) -> Result<SecretString, KeychainError> {
        if !cfg!(target_os = "macos") {
            return Err(KeychainError::UnsupportedPlatform);
        }
        let output = Command::new("/usr/bin/security")
            .args([
                "find-generic-password",
                "-s",
                &self.service,
                "-a",
                key,
                "-w",
            ])
            .output()
            .map_err(|e| KeychainError::Backend(e.to_string()))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.contains("could not be found") {
                return Err(KeychainError::NotFound(key.to_string()));
            }
            return Err(KeychainError::Backend(stderr.trim().to_string()));
        }
        let secret = String::from_utf8_lossy(&output.stdout)
            .trim_end_matches(&['\r', '\n'][..])
            .to_string();
        Ok(SecretString::new(secret))
    }

    fn delete_secret(&self, key: &str) -> Result<(), KeychainError> {
        if !cfg!(target_os = "macos") {
            return Err(KeychainError::UnsupportedPlatform);
        }
        let output = Command::new("/usr/bin/security")
            .args(["delete-generic-password", "-s", &self.service, "-a", key])
            .output()
            .map_err(|e| KeychainError::Backend(e.to_string()))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.contains("could not be found") {
                return Err(KeychainError::NotFound(key.to_string()));
            }
            return Err(KeychainError::Backend(stderr.trim().to_string()));
        }
        Ok(())
    }
}

/// In-memory secret store strictly for deterministic unit/integration tests.
#[derive(Default)]
pub struct InMemorySecretStore {
    inner: RwLock<HashMap<String, SecretString>>,
}

impl SecretStore for InMemorySecretStore {
    fn set_secret(&self, key: &str, value: &SecretString) -> Result<(), KeychainError> {
        self.inner
            .write()
            .map_err(|_| KeychainError::Backend("lock poisoned".into()))?
            .insert(key.to_string(), value.clone());
        Ok(())
    }

    fn get_secret(&self, key: &str) -> Result<SecretString, KeychainError> {
        self.inner
            .read()
            .map_err(|_| KeychainError::Backend("lock poisoned".into()))?
            .get(key)
            .cloned()
            .ok_or_else(|| KeychainError::NotFound(key.to_string()))
    }

    fn delete_secret(&self, key: &str) -> Result<(), KeychainError> {
        self.inner
            .write()
            .map_err(|_| KeychainError::Backend("lock poisoned".into()))?
            .remove(key)
            .map(|_| ())
            .ok_or_else(|| KeychainError::NotFound(key.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_string_never_leaks_via_debug_or_display() {
        let s = SecretString::new("super-secret-kite-token");
        assert_eq!(format!("{s}"), "[REDACTED]");
        assert_eq!(format!("{s:?}"), "[REDACTED]");
        assert_eq!(s.expose_secret(), "super-secret-kite-token");
    }

    #[test]
    fn in_memory_store_round_trip() {
        let store = InMemorySecretStore::default();
        store
            .set_secret("kite_api_key", &SecretString::new("abc123"))
            .unwrap();
        assert_eq!(
            store.get_secret("kite_api_key").unwrap().expose_secret(),
            "abc123"
        );
        store.delete_secret("kite_api_key").unwrap();
        assert!(matches!(
            store.get_secret("kite_api_key"),
            Err(KeychainError::NotFound(_))
        ));
    }
}
