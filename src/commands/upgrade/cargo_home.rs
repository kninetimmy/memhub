//! Cargo and Memhub use different Windows home directories when HOME
//! and USERPROFILE differ. Use Cargo's rules only for Cargo paths.

use std::path::{Path, PathBuf};

use crate::{MemhubError, Result};

pub(super) fn resolve(cwd: &Path) -> Result<PathBuf> {
    if let Some(home) = std::env::var_os("CARGO_HOME").filter(|s| !s.is_empty()) {
        return Ok(cwd.join(home));
    }
    platform_home()
        .map(|home| cwd.join(home).join(".cargo"))
        .ok_or_else(|| {
            MemhubError::InvalidInput(
                "cannot resolve Cargo's home; set CARGO_HOME and retry".into(),
            )
        })
}

#[cfg(not(windows))]
fn platform_home() -> Option<PathBuf> {
    // This is also the fallback used by Cargo's `home` crate on Unix.
    std::env::home_dir()
}

#[cfg(windows)]
fn platform_home() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(windows_profile)
}

#[cfg(windows)]
fn windows_profile() -> Option<PathBuf> {
    use std::ffi::{OsString, c_void};
    use std::os::windows::ffi::OsStringExt;
    use std::{ptr, slice};

    #[repr(C)]
    struct Guid(u32, u16, u16, [u8; 8]);

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHGetKnownFolderPath(
            id: *const Guid,
            flags: u32,
            token: *mut c_void,
            path: *mut *mut u16,
        ) -> i32;
    }

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoTaskMemFree(ptr: *mut c_void);
    }

    const PROFILE: Guid = Guid(
        0x5e6c858f,
        0x0e22,
        0x4760,
        [0x9a, 0xfe, 0xea, 0x33, 0x17, 0xb6, 0x71, 0x73],
    );
    const DONT_VERIFY: u32 = 0x4000;
    let mut path = ptr::null_mut();
    // SAFETY: live GUID and output pointer; null token means current user.
    // On success the shell returns a NUL-terminated allocation; free any
    // output with CoTaskMemFree (which accepts null), even on failure.
    unsafe {
        let result = SHGetKnownFolderPath(&PROFILE, DONT_VERIFY, ptr::null_mut(), &mut path);
        let home = if result == 0 && !path.is_null() {
            let mut len = 0;
            while *path.add(len) != 0 {
                len += 1;
            }
            Some(PathBuf::from(OsString::from_wide(slice::from_raw_parts(
                path, len,
            ))))
        } else {
            None
        };
        CoTaskMemFree(path.cast());
        home
    }
}

#[cfg(all(test, windows))]
#[test]
fn windows_profile_fallback_returns_an_absolute_path() {
    assert!(windows_profile().is_some_and(|profile| profile.is_absolute()));
}
