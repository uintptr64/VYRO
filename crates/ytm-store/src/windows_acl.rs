//! Owner-only Windows DACL for the opt-in cleartext secrets file.
//!
//! `SetNamedSecurityInfoW` with a protected DACL (`D:P`) replaces the inherited profile
//! permissions with a single ACE for the current user's explicit SID. Unlike the Owner
//! Rights SID (`OW`), an explicit SID still works when the user is an Administrator or the
//! account was restored from a backup.

use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr;

use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SE_FILE_OBJECT,
    SetNamedSecurityInfoW,
};
use windows::Win32::Security::{
    ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, GetTokenInformation,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::{BOOL, PCWSTR, PWSTR};

use crate::error::StoreError;
use crate::secrets::owner_only_file_sddl;

/// Returns the current token's user SID as `S-1-...`.
fn current_user_sid_string() -> Result<String, StoreError> {
    let mut token = HANDLE::default();
    // SAFETY: OpenProcessToken only writes the out-parameter; the handle is closed below.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
        .map_err(|_| StoreError::Secret("the current user token is unavailable".into()))?;
    let result = (|| -> Result<String, StoreError> {
        let mut needed = 0u32;
        // SAFETY: a NULL buffer asks for the required size; the call fills `needed` even
        // when it fails with ERROR_INSUFFICIENT_BUFFER.
        let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
        if needed == 0 {
            return Err(StoreError::Secret("the current user SID is unavailable".into()));
        }
        let words = (needed as usize).div_ceil(std::mem::size_of::<usize>());
        let mut buffer = vec![0usize; words];
        // SAFETY: `buffer` has at least `needed` bytes and is aligned for TOKEN_USER.
        unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(buffer.as_mut_ptr().cast::<core::ffi::c_void>()),
                needed,
                &mut needed,
            )
        }
        .map_err(|_| StoreError::Secret("the current user SID is unavailable".into()))?;
        // SAFETY: GetTokenInformation(TokenUser) filled an aligned TOKEN_USER.
        let token_user = unsafe { std::ptr::read_unaligned(buffer.as_ptr().cast::<TOKEN_USER>()) };
        let mut raw = PWSTR(std::ptr::null_mut());
        // SAFETY: `token_user.User.Sid` is a valid SID from the token buffer; `raw` is freed
        // with LocalFree after copying.
        unsafe { ConvertSidToStringSidW(token_user.User.Sid, &mut raw) }
            .map_err(|_| StoreError::Secret("the current user SID is unavailable".into()))?;
        // SAFETY: `raw` is a NUL-terminated wide string allocated by ConvertSidToStringSidW.
        let sid = unsafe { raw.to_string() }
            .map_err(|_| StoreError::Secret("the current user SID is unavailable".into()));
        // SAFETY: `raw` came from ConvertSidToStringSidW, whose allocator is LocalAlloc.
        unsafe {
            let _ = LocalFree(Some(HLOCAL(raw.0.cast())));
        }
        sid
    })();
    // SAFETY: `token` came from OpenProcessToken and is closed exactly once.
    unsafe {
        let _ = CloseHandle(token);
    }
    result
}

/// Restricts `path` to a protected DACL granting full access to the current user only.
pub(crate) fn restrict_owner_only(path: &Path) -> Result<(), StoreError> {
    let sid = current_user_sid_string()?;
    let sddl = owner_only_file_sddl(&sid).map_err(|error| StoreError::Secret(error.into()))?;
    let sddl_w: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
    let path_w: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `sddl_w` is a live NUL-terminated wide SDDL string and `descriptor` is a
    // valid out-parameter; SDDL_REVISION_1 is 1.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl_w.as_ptr()),
            1,
            &mut descriptor,
            None,
        )
    }
    .map_err(|_| StoreError::Secret("the owner-only security descriptor is invalid".into()))?;
    let result = (|| -> Result<(), StoreError> {
        let mut present = BOOL::default();
        let mut defaulted = BOOL::default();
        let mut dacl: *mut ACL = ptr::null_mut();
        // SAFETY: `descriptor` is a valid security descriptor and the out-parameters are
        // local variables; `dacl` points inside `descriptor`.
        unsafe { GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut defaulted) }
            .map_err(|_| StoreError::Secret("the owner-only DACL is missing".into()))?;
        if !present.as_bool() || dacl.is_null() {
            return Err(StoreError::Secret("the owner-only DACL is missing".into()));
        }
        // SAFETY: `path_w` is a live wide path and `dacl` points into the live descriptor;
        // replacing with a protected DACL removes inherited profile ACEs.
        let status = unsafe {
            SetNamedSecurityInfoW(
                PCWSTR(path_w.as_ptr()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(dacl as *const ACL),
                None,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(StoreError::Secret(format!(
                "owner-only permissions failed (Windows error {})",
                status.0
            )));
        }
        Ok(())
    })();
    // SAFETY: `descriptor` came from ConvertStringSecurityDescriptorToSecurityDescriptorW
    // and is freed exactly once (LocalFree takes the allocation's base pointer).
    unsafe {
        let _ = LocalFree(Some(HLOCAL(descriptor.0)));
    }
    result
}
