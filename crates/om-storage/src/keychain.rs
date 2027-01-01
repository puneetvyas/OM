use std::collections::HashMap;
use std::fmt;
use std::sync::RwLock;
use thiserror::Error;

pub const DEFAULT_KEYCHAIN_SERVICE: &str = "com.om.terminal";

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
    #[error("keychain operation failed (OSStatus {status}): {context}")]
    OsStatus { status: i32, context: &'static str },
    #[error("keychain backend error: {0}")]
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

/// Native macOS Security.framework Keychain store (SEC-1).
///
/// Uses `SecItemAdd` / `SecItemUpdate` / `SecItemCopyMatching` / `SecItemDelete` directly via FFI:
/// - Zero `/usr/bin/security` subprocesses (Keychain ACLs bind natively to this binary, not `/usr/bin/security`).
/// - Zero shell/command escaping risks (raw UTF-8 bytes passed directly via `CFDataCreate`).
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

/// Calls to Apple's Security framework.
///
/// Every object returned by a `Create` or `Copy` function is owned by a [`CfGuard`], which
/// releases it once. Dictionaries retain what is put into them (`kCFType…CallBacks`), and the
/// guards of keys and values outlive each call that uses them.
#[cfg(target_os = "macos")]
mod macos_ffi {
    use super::{KeychainError, SecretString};
    use std::ffi::c_void;
    use std::ptr;

    type CFAllocatorRef = *const c_void;
    type CFTypeRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFDataRef = *const c_void;
    type CFMutableDictionaryRef = *mut c_void;
    type CFDictionaryRef = *const c_void;
    type CFBooleanRef = *const c_void;
    type OSStatus = i32;

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const ERR_SEC_SUCCESS: OSStatus = 0;
    const ERR_SEC_DUPLICATE_ITEM: OSStatus = -25299;
    const ERR_SEC_ITEM_NOT_FOUND: OSStatus = -25300;

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;
        static kCFBooleanTrue: CFBooleanRef;

        fn CFDictionaryCreateMutable(
            allocator: CFAllocatorRef,
            capacity: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> CFMutableDictionaryRef;
        fn CFDictionarySetValue(
            dict: CFMutableDictionaryRef,
            key: *const c_void,
            val: *const c_void,
        );
        fn CFStringCreateWithBytes(
            alloc: CFAllocatorRef,
            bytes: *const u8,
            num_bytes: isize,
            encoding: u32,
            is_external_representation: u8,
        ) -> CFStringRef;
        fn CFDataCreate(alloc: CFAllocatorRef, bytes: *const u8, length: isize) -> CFDataRef;
        fn CFDataGetBytePtr(the_data: CFDataRef) -> *const u8;
        fn CFDataGetLength(the_data: CFDataRef) -> isize;
        fn CFRelease(cf: CFTypeRef);
    }

    #[link(name = "Security", kind = "framework")]
    extern "C" {
        static kSecClass: CFStringRef;
        static kSecClassGenericPassword: CFStringRef;
        static kSecAttrService: CFStringRef;
        static kSecAttrAccount: CFStringRef;
        static kSecValueData: CFStringRef;
        static kSecReturnData: CFStringRef;
        static kSecMatchLimit: CFStringRef;
        static kSecMatchLimitOne: CFStringRef;

        fn SecItemAdd(attributes: CFDictionaryRef, result: *mut CFTypeRef) -> OSStatus;
        fn SecItemCopyMatching(query: CFDictionaryRef, result: *mut CFTypeRef) -> OSStatus;
        fn SecItemUpdate(query: CFDictionaryRef, attributes_to_update: CFDictionaryRef)
            -> OSStatus;
        fn SecItemDelete(query: CFDictionaryRef) -> OSStatus;
    }

    struct CfGuard(CFTypeRef);
    impl Drop for CfGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: the pointer is a non-null object this guard owns and releases only here.
                unsafe { CFRelease(self.0) };
            }
        }
    }

    fn cf_str(s: &str) -> Result<CfGuard, KeychainError> {
        // SAFETY: the pointer and length describe `s`, which is valid UTF-8 and is copied.
        let ptr = unsafe {
            CFStringCreateWithBytes(
                ptr::null(),
                s.as_ptr(),
                s.len() as isize,
                K_CF_STRING_ENCODING_UTF8,
                0,
            )
        };
        if ptr.is_null() {
            return Err(KeychainError::Backend(
                "CFStringCreateWithBytes returned null".into(),
            ));
        }
        Ok(CfGuard(ptr))
    }

    fn cf_data(bytes: &[u8]) -> Result<CfGuard, KeychainError> {
        // SAFETY: the pointer and length describe `bytes`, which is copied.
        let ptr = unsafe { CFDataCreate(ptr::null(), bytes.as_ptr(), bytes.len() as isize) };
        if ptr.is_null() {
            return Err(KeychainError::Backend("CFDataCreate returned null".into()));
        }
        Ok(CfGuard(ptr))
    }

    fn new_dict(cap: isize) -> Result<(CFMutableDictionaryRef, CfGuard), KeychainError> {
        // SAFETY: the callbacks are constants exported by CoreFoundation.
        let d = unsafe {
            CFDictionaryCreateMutable(
                ptr::null(),
                cap,
                &kCFTypeDictionaryKeyCallBacks as *const c_void,
                &kCFTypeDictionaryValueCallBacks as *const c_void,
            )
        };
        if d.is_null() {
            return Err(KeychainError::Backend(
                "CFDictionaryCreateMutable returned null".into(),
            ));
        }
        Ok((d, CfGuard(d as CFTypeRef)))
    }

    pub fn set_generic_password(
        service: &str,
        account: &str,
        secret: &SecretString,
    ) -> Result<(), KeychainError> {
        let cf_svc = cf_str(service)?;
        let cf_acc = cf_str(account)?;
        let cf_val = cf_data(secret.expose_secret().as_bytes())?;

        let (add_dict, _add_guard) = new_dict(4)?;
        // SAFETY: the dictionary and all keys and values are live objects held by guards or the system.
        unsafe {
            CFDictionarySetValue(add_dict, kSecClass, kSecClassGenericPassword);
            CFDictionarySetValue(add_dict, kSecAttrService, cf_svc.0);
            CFDictionarySetValue(add_dict, kSecAttrAccount, cf_acc.0);
            CFDictionarySetValue(add_dict, kSecValueData, cf_val.0);
        }

        // SAFETY: `add_dict` is a live dictionary, and a null result pointer means "no result wanted".
        let status = unsafe { SecItemAdd(add_dict as CFDictionaryRef, ptr::null_mut()) };
        if status == ERR_SEC_SUCCESS {
            return Ok(());
        }
        if status == ERR_SEC_DUPLICATE_ITEM {
            let (query, _q_guard) = new_dict(3)?;
            let (update, _u_guard) = new_dict(1)?;
            // SAFETY: the dictionary and all keys and values are live objects held by guards or the system.
            unsafe {
                CFDictionarySetValue(query, kSecClass, kSecClassGenericPassword);
                CFDictionarySetValue(query, kSecAttrService, cf_svc.0);
                CFDictionarySetValue(query, kSecAttrAccount, cf_acc.0);
                CFDictionarySetValue(update, kSecValueData, cf_val.0);
            }
            // SAFETY: both dictionaries are live for the whole call.
            let upd_status =
                unsafe { SecItemUpdate(query as CFDictionaryRef, update as CFDictionaryRef) };
            if upd_status == ERR_SEC_SUCCESS {
                return Ok(());
            }
            return Err(KeychainError::OsStatus {
                status: upd_status,
                context: "SecItemUpdate",
            });
        }
        Err(KeychainError::OsStatus {
            status,
            context: "SecItemAdd",
        })
    }

    pub fn get_generic_password(
        service: &str,
        account: &str,
    ) -> Result<SecretString, KeychainError> {
        let cf_svc = cf_str(service)?;
        let cf_acc = cf_str(account)?;
        let (query, _q_guard) = new_dict(5)?;
        // SAFETY: the dictionary and all keys and values are live objects held by guards or the system.
        unsafe {
            CFDictionarySetValue(query, kSecClass, kSecClassGenericPassword);
            CFDictionarySetValue(query, kSecAttrService, cf_svc.0);
            CFDictionarySetValue(query, kSecAttrAccount, cf_acc.0);
            CFDictionarySetValue(query, kSecReturnData, kCFBooleanTrue);
            CFDictionarySetValue(query, kSecMatchLimit, kSecMatchLimitOne);
        }

        let mut result: CFTypeRef = ptr::null();
        // SAFETY: `query` is live and `result` is a valid place to write one pointer.
        let status = unsafe { SecItemCopyMatching(query as CFDictionaryRef, &mut result) };
        if status == ERR_SEC_ITEM_NOT_FOUND {
            return Err(KeychainError::NotFound(account.to_string()));
        }
        if status != ERR_SEC_SUCCESS {
            return Err(KeychainError::OsStatus {
                status,
                context: "SecItemCopyMatching",
            });
        }
        let _res_guard = CfGuard(result);
        // SAFETY: success with `kSecReturnData` means `result` is a live CFData, held by `_res_guard`.
        let len = unsafe { CFDataGetLength(result as CFDataRef) };
        if len < 0 {
            return Err(KeychainError::Backend("negative CFData length".into()));
        }
        // SAFETY: as above.
        let ptr = unsafe { CFDataGetBytePtr(result as CFDataRef) };
        let slice = if len == 0 {
            &[]
        } else {
            // SAFETY: CoreFoundation guarantees `len` readable bytes at `ptr` while `_res_guard` lives.
            unsafe { std::slice::from_raw_parts(ptr, len as usize) }
        };
        let utf8 = String::from_utf8(slice.to_vec())
            .map_err(|e| KeychainError::Backend(format!("non-UTF8 keychain secret: {e}")))?;
        Ok(SecretString::new(utf8))
    }

    pub fn delete_generic_password(service: &str, account: &str) -> Result<(), KeychainError> {
        let cf_svc = cf_str(service)?;
        let cf_acc = cf_str(account)?;
        let (query, _q_guard) = new_dict(3)?;
        // SAFETY: the dictionary and all keys and values are live objects held by guards or the system.
        unsafe {
            CFDictionarySetValue(query, kSecClass, kSecClassGenericPassword);
            CFDictionarySetValue(query, kSecAttrService, cf_svc.0);
            CFDictionarySetValue(query, kSecAttrAccount, cf_acc.0);
        }
        // SAFETY: `query` is a live dictionary.
        let status = unsafe { SecItemDelete(query as CFDictionaryRef) };
        if status == ERR_SEC_ITEM_NOT_FOUND {
            return Err(KeychainError::NotFound(account.to_string()));
        }
        if status != ERR_SEC_SUCCESS {
            return Err(KeychainError::OsStatus {
                status,
                context: "SecItemDelete",
            });
        }
        Ok(())
    }
}

impl SecretStore for MacOsKeychainStore {
    fn set_secret(&self, key: &str, value: &SecretString) -> Result<(), KeychainError> {
        #[cfg(target_os = "macos")]
        {
            macos_ffi::set_generic_password(&self.service, key, value)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (key, value);
            Err(KeychainError::UnsupportedPlatform)
        }
    }

    fn get_secret(&self, key: &str) -> Result<SecretString, KeychainError> {
        #[cfg(target_os = "macos")]
        {
            macos_ffi::get_generic_password(&self.service, key)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = key;
            Err(KeychainError::UnsupportedPlatform)
        }
    }

    fn delete_secret(&self, key: &str) -> Result<(), KeychainError> {
        #[cfg(target_os = "macos")]
        {
            macos_ffi::delete_generic_password(&self.service, key)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = key;
            Err(KeychainError::UnsupportedPlatform)
        }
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

    /// Verifies native macOS Security.framework Keychain round-trip, overwrite, delete,
    /// and lossless handling of quotes, backslashes, and newlines (no shell escaping!).
    /// Run with `cargo test -- --ignored` outside a sandboxed environment.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "requires unlocked macOS Login Keychain outside sandbox"]
    fn macos_native_keychain_round_trip_with_special_chars() {
        let service = format!("com.om.terminal.test.{}", uuid::Uuid::now_v7());
        let store = MacOsKeychainStore::new(service);
        let key = "kite_token_test";
        let tricky = SecretString::new("tok\"with\\slashes\nand-newlines");
        let updated = SecretString::new("updated\\token\"v2\nline2");

        store.set_secret(key, &tricky).unwrap();
        assert_eq!(
            store.get_secret(key).unwrap().expose_secret(),
            tricky.expose_secret()
        );

        // Overwrite existing entry via SecItemUpdate
        store.set_secret(key, &updated).unwrap();
        assert_eq!(
            store.get_secret(key).unwrap().expose_secret(),
            updated.expose_secret()
        );

        store.delete_secret(key).unwrap();
        assert!(matches!(
            store.get_secret(key),
            Err(KeychainError::NotFound(_))
        ));
    }
}
