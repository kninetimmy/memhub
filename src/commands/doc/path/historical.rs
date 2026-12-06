//! Metadata-only check for an MCP relocation veto, not a general file reader.

use std::path::Path;

/// A positive answer rules out a move. A missing or unverifiable old source
/// leaves the decision to stored evidence and the authorized input.
pub(in crate::commands::doc) fn direct_source_below(root: &Path, key: &str) -> bool {
    #[cfg(any(unix, windows))]
    {
        use std::path::Component;

        // Start at the filesystem anchor, so opening the approved canonical
        // root itself can't follow a redirect in one of its components.
        let source = Path::new(key);
        let Some(anchor) = root.ancestors().filter(|p| p.is_absolute()).last() else {
            return false;
        };
        let (Ok(scope), Some(parent), Some(name)) = (
            root.strip_prefix(anchor),
            source.parent(),
            source.file_name(),
        ) else {
            return false;
        };
        let Some(mut dir) = platform::anchor(anchor) else {
            return false;
        };
        for part in scope.components().chain(parent.components()) {
            let Component::Normal(name) = part else {
                return false;
            };
            let Some(child) = platform::directory(&dir, name) else {
                return false;
            };
            dir = child;
        }
        platform::is_file(&dir, name)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (root, key);
        false
    }
}

#[cfg(unix)]
mod platform {
    use std::ffi::{CString, OsStr};
    use std::fs::File;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};
    use std::path::Path;

    const DIR_FLAGS: libc::c_int = libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

    pub(super) fn anchor(path: &Path) -> Option<File> {
        File::options()
            .read(true)
            .custom_flags(DIR_FLAGS)
            .open(path)
            .ok()
    }

    pub(super) fn directory(parent: &File, name: &OsStr) -> Option<File> {
        let name = CString::new(name.as_bytes()).ok()?;
        // SAFETY: live directory descriptor, single NUL-terminated component,
        // no O_CREAT (so no mode argument).
        let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), DIR_FLAGS) };
        (fd >= 0).then(|| {
            // SAFETY: openat returned a new, owned descriptor.
            unsafe { File::from_raw_fd(fd) }
        })
    }

    pub(super) fn is_file(parent: &File, name: &OsStr) -> bool {
        let Ok(name) = CString::new(name.as_bytes()) else {
            return false;
        };
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: live directory descriptor, single NUL-terminated component,
        // and storage for fstatat's output.
        let result = unsafe {
            libc::fstatat(
                parent.as_raw_fd(),
                name.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        // SAFETY: successful fstatat initialized the output.
        result == 0 && (unsafe { stat.assume_init() }.st_mode & libc::S_IFMT) == libc::S_IFREG
    }
}

#[cfg(windows)]
mod platform {
    use std::ffi::{OsStr, c_void};
    use std::fs::File;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
    use std::path::Path;
    use std::ptr::null_mut;

    use crate::fs_identity::is_link_or_reparse_point;

    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    const FILE_TRAVERSE: u32 = 0x20;
    const SHARE_ALL: u32 = 7;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const OPEN_REPARSE_POINT: u32 = 0x0020_0000;

    pub(super) fn anchor(path: &Path) -> Option<File> {
        const BACKUP_SEMANTICS: u32 = 0x0200_0000;
        let file = File::options()
            .access_mode(FILE_READ_ATTRIBUTES | FILE_TRAVERSE)
            .share_mode(SHARE_ALL)
            .custom_flags(BACKUP_SEMANTICS | OPEN_REPARSE_POINT)
            .open(path)
            .ok()?;
        let meta = file.metadata().ok()?;
        (meta.is_dir() && !is_link_or_reparse_point(&meta)).then_some(file)
    }

    pub(super) fn directory(parent: &File, name: &OsStr) -> Option<File> {
        let file = open_entry(parent, name, true)?;
        let meta = file.metadata().ok()?;
        (meta.is_dir() && !is_link_or_reparse_point(&meta)).then_some(file)
    }

    pub(super) fn is_file(parent: &File, name: &OsStr) -> bool {
        open_entry(parent, name, false)
            .and_then(|file| file.metadata().ok())
            .is_some_and(|meta| meta.is_file() && !is_link_or_reparse_point(&meta))
    }

    fn open_entry(parent: &File, name: &OsStr, directory: bool) -> Option<File> {
        #[repr(C)]
        struct UnicodeString {
            length: u16,
            maximum_length: u16,
            buffer: *const u16,
        }

        #[repr(C)]
        struct ObjectAttributes {
            length: u32,
            root_directory: RawHandle,
            object_name: *const UnicodeString,
            attributes: u32,
            security_descriptor: *mut c_void,
            security_quality_of_service: *mut c_void,
        }

        #[link(name = "ntdll")]
        unsafe extern "system" {
            fn NtOpenFile(
                file: *mut RawHandle,
                access: u32,
                attributes: *const ObjectAttributes,
                // IO_STATUS_BLOCK: pointer-sized status union and information.
                status_block: *mut [usize; 2],
                share: u32,
                options: u32,
            ) -> i32;
        }

        const OBJ_DONT_REPARSE: u32 = 0x1000;
        const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x20;
        const FILE_DIRECTORY_FILE: u32 = 0x01;
        const FILE_NON_DIRECTORY_FILE: u32 = 0x40;
        let name: Vec<_> = name.encode_wide().collect();
        if name.iter().any(|&ch| matches!(ch, 0 | 47 | 58 | 92)) {
            return None;
        }
        let length = u16::try_from(name.len().checked_mul(2)?).ok()?;
        let name = UnicodeString {
            length,
            maximum_length: length,
            buffer: name.as_ptr(),
        };
        let attributes = ObjectAttributes {
            length: size_of::<ObjectAttributes>() as u32,
            root_directory: parent.as_raw_handle(),
            object_name: &name,
            attributes: OBJ_DONT_REPARSE,
            security_descriptor: null_mut(),
            security_quality_of_service: null_mut(),
        };
        let (extra_access, kind) = if directory {
            (FILE_TRAVERSE, FILE_DIRECTORY_FILE)
        } else {
            (0, FILE_NON_DIRECTORY_FILE)
        };
        let mut file: RawHandle = null_mut();
        // SAFETY: all structures and their buffers are valid for this
        // synchronous call. The name is one component relative to a live
        // verified directory handle, and reparsing is disabled.
        let status = unsafe {
            NtOpenFile(
                &mut file,
                FILE_READ_ATTRIBUTES | SYNCHRONIZE | extra_access,
                &attributes,
                &mut [0; 2],
                SHARE_ALL,
                OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT | kind,
            )
        };
        (status >= 0 && !file.is_null()).then(|| {
            // SAFETY: a successful NtOpenFile returns a new owned handle.
            unsafe { File::from_raw_handle(file) }
        })
    }
}

#[cfg(all(test, any(unix, windows)))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn document_historical_metadata_checks_only_direct_entries() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let direct = root.join("direct");
        fs::create_dir(&direct).unwrap();
        fs::write(direct.join("notes.md"), "disposable notes").unwrap();
        assert!(direct_source_below(&root, "direct/notes.md"));
        assert!(!direct_source_below(&root, "direct/missing.md"));
        assert!(!direct_source_below(&root, "direct"));

        let alias = root.join("alias");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&direct, &alias).unwrap();
        #[cfg(windows)]
        assert!(
            std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&alias)
                .arg(&direct)
                .output()
                .unwrap()
                .status
                .success()
        );
        assert!(!direct_source_below(&root, "alias/notes.md"));
        assert!(!direct_source_below(&alias, "notes.md"));
    }
}
