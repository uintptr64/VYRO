//! Platform-neutral helpers for the Windows-only backends.
//!
//! These are compiled and tested on Linux as well, so the security descriptor SDDL and
//! the SMTC translations cannot drift from their tests just because the WinRT/Win32 calls
//! only compile on Windows.

#![cfg_attr(all(not(target_os = "windows"), not(test)), allow(dead_code))]

use std::marker::PhantomData;
use std::mem::ManuallyDrop;
use std::ops::Deref;

use crate::media::MediaControl;
use ytm_core::RepeatMode;

/// An FFI value that points into memory the caller still owns.
///
/// Some `windows` types free what they point at when dropped (`PROPVARIANT` calls
/// `PropVariantClear`, which `CoTaskMemFree`s a `VT_LPWSTR`). One that merely borrows a
/// Rust buffer must never run that destructor, or the buffer is freed twice. This wrapper
/// never drops the value, and its lifetime keeps the buffer alive for as long as the
/// value can be read.
pub(crate) struct Borrowing<'a, T> {
    value: ManuallyDrop<T>,
    buffer: PhantomData<&'a [u16]>,
}

impl<'a, T> Borrowing<'a, T> {
    /// `make` receives the buffer's pointer and must store it without taking ownership of
    /// anything else: whatever `T` owns is leaked, never dropped.
    pub(crate) fn new(buffer: &'a [u16], make: impl FnOnce(*mut u16) -> T) -> Self {
        Self { value: ManuallyDrop::new(make(buffer.as_ptr().cast_mut())), buffer: PhantomData }
    }
}

impl<T> Deref for Borrowing<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.value
    }
}

/// The reason shown by the installer and Settings when a shortcut step fails.
pub(crate) fn step_error(step: &str, hresult: i32, message: &str) -> String {
    format!("{step} failed: HRESULT 0x{:08X} {}", hresult as u32, message.trim())
}

/// Builds a protected DACL granting full access only to the current user's explicit
/// SID, plus a medium mandatory integrity label (`NO_WRITE_UP`).
///
/// Used for our named pipes (single-instance and companion IPC). The ACE deliberately
/// names the user SID instead of the Owner Rights SID (`OW`): when a process runs
/// elevated, Windows sets the default object owner to the Administrators group, so an
/// `OW`-only DACL would deny a normal, non-elevated client token of the *same* user.
/// An explicit user SID ACE allows both elevated and filtered tokens of that user while
/// still excluding every other local user; the protected (`P`) DACL blocks inherited
/// ACEs. The explicit medium mandatory label keeps a pipe created by an elevated
/// (high-integrity) process writable by a normal medium-integrity client of the same
/// user; without it the object inherits the creator's high label and the default
/// `NO_WRITE_UP` policy blocks medium-integrity writes even when the DACL allows them.
/// Low-integrity processes still cannot write, and other users remain denied by the DACL.
pub fn pipe_security_sddl(user_sid: &str) -> Result<String, &'static str> {
    let Some(rest) = user_sid.strip_prefix("S-1-") else {
        return Err("invalid user SID for the pipe security descriptor");
    };
    if user_sid.len() > 184
        || !rest.bytes().next().is_some_and(|byte| byte.is_ascii_digit())
        || !rest.bytes().all(|byte| byte == b'-' || byte.is_ascii_digit())
    {
        return Err("invalid user SID for the pipe security descriptor");
    }
    Ok(format!("D:P(A;;GA;;;{user_sid})S:(ML;;NW;;;ME)"))
}

/// `PIPE_REJECT_REMOTE_CLIENTS`: remote SMB clients may not connect to the pipe.
pub const PIPE_REJECT_REMOTE_CLIENTS: u32 = 0x0000_0008;

/// The SMTC auto-repeat request mapped to a media control (F318).
pub fn smtc_repeat_control(mode: SmtcRepeatMode) -> MediaControl {
    MediaControl::SetLoop(match mode {
        SmtcRepeatMode::None => RepeatMode::None,
        SmtcRepeatMode::Track => RepeatMode::One,
        SmtcRepeatMode::List => RepeatMode::All,
    })
}

/// The SMTC shuffle toggle mapped to a media control (F318).
pub fn smtc_shuffle_control(enabled: bool) -> MediaControl {
    MediaControl::SetShuffle(enabled)
}

/// Platform-neutral mirror of `Windows.Media.MediaPlaybackAutoRepeatMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmtcRepeatMode {
    /// Repeat off.
    None,
    /// Repeat one track.
    Track,
    /// Repeat the queue.
    List,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_borrowing_value_never_runs_the_destructor() {
        struct Frees<'a>(*mut u16, &'a std::cell::Cell<u32>);
        impl Drop for Frees<'_> {
            fn drop(&mut self) {
                self.1.set(self.1.get() + 1);
            }
        }
        let drops = std::cell::Cell::new(0);
        let buffer = [b'a' as u16, 0];
        {
            let value = Borrowing::new(&buffer, |pointer| Frees(pointer, &drops));
            assert_eq!(value.0.cast_const(), buffer.as_ptr());
        }
        assert_eq!(drops.get(), 0);
    }

    #[test]
    fn step_errors_name_the_step_and_the_hresult() {
        assert_eq!(
            step_error("IPersistFile::Save", 0x8007_0005_u32 as i32, "Access is denied.\r\n"),
            "IPersistFile::Save failed: HRESULT 0x80070005 Access is denied."
        );
    }
    #[test]
    fn smtc_loop_and_shuffle_requests_map_to_media_controls() {
        assert_eq!(
            smtc_repeat_control(SmtcRepeatMode::None),
            MediaControl::SetLoop(RepeatMode::None)
        );
        assert_eq!(
            smtc_repeat_control(SmtcRepeatMode::Track),
            MediaControl::SetLoop(RepeatMode::One)
        );
        assert_eq!(
            smtc_repeat_control(SmtcRepeatMode::List),
            MediaControl::SetLoop(RepeatMode::All)
        );
        assert_eq!(smtc_shuffle_control(true), MediaControl::SetShuffle(true));
        assert_eq!(smtc_shuffle_control(false), MediaControl::SetShuffle(false));
    }

    #[test]
    fn the_pipe_dacl_is_owner_only_and_remote_clients_are_rejected() {
        let sddl = pipe_security_sddl("S-1-5-21-1000-2000-3000-1001").unwrap();
        assert_eq!(sddl, "D:P(A;;GA;;;S-1-5-21-1000-2000-3000-1001)S:(ML;;NW;;;ME)");
        // Medium mandatory label with NO_WRITE_UP: a non-elevated client of the same
        // user can write to a pipe created by the elevated app, while low integrity
        // remains unable to write.
        assert!(sddl.contains("S:(ML;;NW;;;ME)"), "{sddl}");
        // An explicit user SID (not OW) keeps same-user non-elevated clients working
        // when the server process is elevated, and grants no broad group.
        assert!(!sddl.contains("OW"), "{sddl}");
        for broad in [";;;WD", ";;;BU", ";;;AU", ";;;AN"] {
            assert!(!sddl.contains(broad), "{broad} must not be granted");
        }
        assert_eq!(sddl.matches("(A;;GA;;;").count(), 1);
        assert!(pipe_security_sddl("OW").is_err());
        assert!(pipe_security_sddl("S-1-5-21-1;WD").is_err());
        assert!(pipe_security_sddl("S-1-5-21-x").is_err());
        assert!(pipe_security_sddl("").is_err());
        assert_eq!(PIPE_REJECT_REMOTE_CLIENTS, 0x0000_0008);
    }
}
