//! OS device authentication for unlocking a locked trading session (`SEC-2`).
//!
//! Unlock requests execute off the account thread (`CoreRouter` blocking worker) so an OS
//! authentication prompt can never stall Halt, Cancel, Flatten or reconciliation.

use std::sync::Arc;

/// Verifies local operator presence via OS device authentication before unlocking trading (`SEC-2`).
pub trait DeviceAuthenticator: Send + Sync {
    fn authenticate(&self, reason: &str) -> Result<(), String>;
}

/// Fail-closed default authenticator used when no OS or test authenticator is supplied.
#[derive(Debug, Default)]
pub struct DenyAllAuthenticator;

impl DeviceAuthenticator for DenyAllAuthenticator {
    fn authenticate(&self, _reason: &str) -> Result<(), String> {
        Err("device authentication is not available in this session; trading remains locked".into())
    }
}

/// Explicit demo-only authenticator used exclusively under `OM_DEMO=1` (invented data, no Keychain).
#[derive(Debug, Default)]
pub struct DemoDeviceAuthenticator;

impl DeviceAuthenticator for DemoDeviceAuthenticator {
    fn authenticate(&self, _reason: &str) -> Result<(), String> {
        Ok(())
    }
}

/// Native macOS `Security.framework` interactive user authorization (`SEC-2`).
///
/// Prompts the logged-in macOS user via Authorization Services (`authenticate-session-owner`) and
/// fails closed on user cancellation, timeout, or headless/non-GUI execution.
#[cfg(target_os = "macos")]
#[derive(Debug, Default)]
pub struct MacOsDeviceAuthenticator;

#[cfg(target_os = "macos")]
impl MacOsDeviceAuthenticator {
    pub fn shared() -> Arc<dyn DeviceAuthenticator> {
        Arc::new(Self)
    }
}

#[cfg(target_os = "macos")]
impl DeviceAuthenticator for MacOsDeviceAuthenticator {
    fn authenticate(&self, reason: &str) -> Result<(), String> {
        macos_security::authenticate_session_owner(reason)
    }
}

#[cfg(target_os = "macos")]
mod macos_security {
    use std::ffi::{c_char, c_void, CString};
    use std::ptr;

    type OSStatus = i32;
    type AuthorizationRef = *mut c_void;
    type AuthorizationFlags = u32;

    const ERR_AUTHORIZATION_SUCCESS: OSStatus = 0;
    const ERR_AUTHORIZATION_CANCELED: OSStatus = -60006;
    const K_AUTH_FLAG_INTERACTION_ALLOWED: AuthorizationFlags = 1 << 0;
    const K_AUTH_FLAG_EXTEND_RIGHTS: AuthorizationFlags = 1 << 1;
    const K_AUTH_FLAG_DESTROY_RIGHTS: AuthorizationFlags = 1 << 3;

    #[repr(C)]
    struct AuthorizationItem {
        name: *const c_char,
        value_length: usize,
        value: *mut c_void,
        flags: u32,
    }

    #[repr(C)]
    struct AuthorizationItemSet {
        count: u32,
        items: *mut AuthorizationItem,
    }

    #[link(name = "Security", kind = "framework")]
    extern "C" {
        fn AuthorizationCreate(
            rights: *const AuthorizationItemSet,
            environment: *const AuthorizationItemSet,
            flags: AuthorizationFlags,
            authorization: *mut AuthorizationRef,
        ) -> OSStatus;

        fn AuthorizationCopyRights(
            authorization: AuthorizationRef,
            rights: *const AuthorizationItemSet,
            environment: *const AuthorizationItemSet,
            flags: AuthorizationFlags,
            authorized_rights: *mut *mut AuthorizationItemSet,
        ) -> OSStatus;

        fn AuthorizationFree(
            authorization: AuthorizationRef,
            flags: AuthorizationFlags,
        ) -> OSStatus;
    }

    struct AuthGuard(AuthorizationRef);
    impl Drop for AuthGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was created by `AuthorizationCreate` and is freed exactly once.
                unsafe {
                    AuthorizationFree(self.0, K_AUTH_FLAG_DESTROY_RIGHTS);
                }
            }
        }
    }

    pub(super) fn authenticate_session_owner(prompt: &str) -> Result<(), String> {
        let mut auth: AuthorizationRef = ptr::null_mut();
        // SAFETY: passing null rights/environment creates an empty authorization reference in `auth`.
        let create_status = unsafe { AuthorizationCreate(ptr::null(), ptr::null(), 0, &mut auth) };
        if create_status != ERR_AUTHORIZATION_SUCCESS || auth.is_null() {
            return Err(format!(
                "macOS AuthorizationCreate failed (OSStatus {create_status})"
            ));
        }
        let _guard = AuthGuard(auth);

        let right_name = CString::new("authenticate-session-owner")
            .map_err(|_| "invalid authorization right name".to_string())?;
        let mut right_item = AuthorizationItem {
            name: right_name.as_ptr(),
            value_length: 0,
            value: ptr::null_mut(),
            flags: 0,
        };
        let rights = AuthorizationItemSet {
            count: 1,
            items: &mut right_item,
        };

        let env_prompt_name =
            CString::new("prompt").map_err(|_| "invalid authorization prompt key".to_string())?;
        let prompt_bytes = prompt.as_bytes();
        let mut env_item = AuthorizationItem {
            name: env_prompt_name.as_ptr(),
            value_length: prompt_bytes.len(),
            value: prompt_bytes.as_ptr() as *mut c_void,
            flags: 0,
        };
        let env = AuthorizationItemSet {
            count: 1,
            items: &mut env_item,
        };

        // SAFETY: `auth` is live via `_guard`, and `rights`/`env` point to stack-pinned C structs
        // valid for the entire duration of `AuthorizationCopyRights`.
        let status = unsafe {
            AuthorizationCopyRights(
                auth,
                &rights,
                &env,
                K_AUTH_FLAG_INTERACTION_ALLOWED | K_AUTH_FLAG_EXTEND_RIGHTS,
                ptr::null_mut(),
            )
        };
        if status == ERR_AUTHORIZATION_SUCCESS {
            Ok(())
        } else if status == ERR_AUTHORIZATION_CANCELED {
            Err("device authentication was cancelled by the user".into())
        } else {
            Err(format!(
                "macOS device authentication failed or unavailable (OSStatus {status})"
            ))
        }
    }
}
