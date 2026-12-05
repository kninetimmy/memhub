//! Identify the PATH entry before building, and replace only the reviewed file.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::fs_identity::{FileIdentity, file_identity};
use crate::{MemhubError, Result};

use super::{bin_name, cargo_bin_path, now_stamp};

pub(super) const BUILD_COMMAND: &str =
    "cargo install --path . --locked (isolated install root and target directory)";
pub(super) const BUILD_ENV: &str = "MEMHUB_UPGRADE_FRESH_BUILD";
pub(super) const APPROVAL_ENV: &str = "MEMHUB_UPGRADE_APPROVED_TARGET";

#[derive(PartialEq, Eq, serde::Serialize)]
pub(super) struct Preview {
    pub(super) cargo_bin: PathBuf,
    cargo_identity: Option<FileIdentity>,
    pub(super) selected: Option<Selected>,
}

#[derive(PartialEq, Eq, serde::Serialize)]
pub(super) struct Selected {
    pub(super) path: PathBuf,
    pub(super) resolved: PathBuf,
    identity: FileIdentity,
    native: bool,
}

impl Selected {
    pub(super) fn is_running(&self) -> Result<bool> {
        Ok(file_identity(&std::env::current_exe()?)? == self.identity)
    }
}

impl Preview {
    pub(super) fn discover(cwd: &Path) -> Result<Self> {
        let cargo_bin = cwd.join(cargo_bin_path()?);
        let cargo_identity = match file_identity(&cargo_bin) {
            Ok(identity) => Some(identity),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(path_error("identify the Cargo destination", &cargo_bin, e)),
        };
        let selected = path_entry(cwd)?
            .map(|path| -> Result<Selected> {
                let resolved = path
                    .canonicalize()
                    .map_err(|e| path_error("resolve the PATH entry", &path, e))?;
                let identity = file_identity(&resolved)
                    .map_err(|e| path_error("identify the PATH entry", &resolved, e))?;
                let native = native_executable(&path, &resolved)
                    .map_err(|e| path_error("inspect the PATH entry", &path, e))?;
                Ok(Selected {
                    path,
                    resolved,
                    identity,
                    native,
                })
            })
            .transpose()?;
        Ok(Self {
            cargo_bin,
            cargo_identity,
            selected,
        })
    }

    pub(super) fn needs_approval(&self) -> bool {
        self.selected
            .as_ref()
            .is_some_and(|s| Some(&s.identity) != self.cargo_identity.as_ref())
    }

    pub(super) fn state(&self) -> &'static str {
        match &self.selected {
            None => "no memhub on PATH; upgrade blocked",
            Some(s) if !s.native => "launcher or non-native file; upgrade blocked",
            Some(_) if self.cargo_identity.is_none() => "Cargo copy not found; approval required",
            Some(_) if self.needs_approval() => "different files; approval required",
            Some(_) => "same file; no mismatch approval required",
        }
    }

    pub(super) fn print(&self) {
        println!("  Cargo destination: {}", self.cargo_bin.display());
        if let Some(s) = &self.selected {
            println!("  PATH entry:        {}", s.path.display());
            if s.path != s.resolved {
                println!("  Resolves to:       {}", s.resolved.display());
            }
        } else {
            println!("  PATH entry:        (not found)");
        }
        println!("  Target comparison: {}", self.state());
    }

    pub(super) fn target(&self) -> Result<&Selected> {
        self.selected.as_ref().filter(|s| s.native).ok_or_else(|| {
            MemhubError::InvalidInput(format!(
                "{}. Put a native memhub executable on PATH and retry; launchers are never replaced",
                self.state()
            ))
        })
    }

    pub(super) fn install(&self, cwd: &Path, fresh: &Path) -> Result<()> {
        let target = self.target()?;
        let dir = Scratch::create(
            target.resolved.parent().expect("file has a parent"),
            "replace",
        )?;
        let staged = dir.0.join(bin_name());
        fs::copy(fresh, &staged).map_err(|e| path_error("stage the fresh build at", &staged, e))?;
        verify_bytes(&staged, fresh)?;
        // Never unlink or move the old file aside. The single same-filesystem
        // rename either replaces it or leaves the old file at its usable path.
        if &Self::discover(cwd)? != self {
            return Err(MemhubError::InvalidInput(
                "PATH or Cargo target changed since preview; retry the upgrade".to_string(),
            ));
        }
        fs::rename(&staged, &target.resolved).map_err(|e| {
            path_error(
                "replace (close running hosts using this executable and retry)",
                &target.resolved,
                e,
            )
        })?;
        if path_entry(cwd)?.as_ref() != Some(&target.path) {
            return Err(MemhubError::InvalidInput(
                "PATH selection changed during replacement; not migrating instances".to_string(),
            ));
        }
        verify_bytes(&target.path, fresh)
    }
}

fn path_entry(cwd: &Path) -> Result<Option<PathBuf>> {
    #[cfg(windows)]
    let names = {
        let extensions =
            std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
        // PowerShell can resolve a .ps1 even when PATHEXT doesn't list it.
        std::iter::once("memhub.ps1".to_string())
            .chain(extensions.split(';').filter_map(|ext| {
                let suffix = ext.strip_prefix('.')?;
                (!suffix.is_empty() && suffix.bytes().all(|c| c.is_ascii_alphanumeric()))
                    .then(|| format!("memhub.{suffix}"))
            }))
            .collect::<Vec<_>>()
    };
    #[cfg(not(windows))]
    let names = [bin_name()];

    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            for name in &names {
                let candidate = cwd.join(&dir).join(name);
                let metadata = match fs::metadata(&candidate) {
                    Ok(meta) => meta,
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                        ) =>
                    {
                        continue;
                    }
                    Err(e) => return Err(path_error("inspect a PATH candidate", &candidate, e)),
                };
                if !metadata.is_file() {
                    continue;
                }
                #[cfg(unix)]
                if !can_execute(&candidate)
                    .map_err(|e| path_error("check execute access for", &candidate, e))?
                {
                    continue;
                }
                return Ok(Some(candidate));
            }
        }
    }
    Ok(None)
}

#[cfg(unix)]
fn can_execute(path: &Path) -> io::Result<bool> {
    use std::os::unix::ffi::OsStrExt;

    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: path is a live NUL-terminated string. No memory is written.
    if unsafe { libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::X_OK, libc::AT_EACCESS) } == 0
    {
        return Ok(true);
    }
    match io::Error::last_os_error() {
        e if matches!(
            e.kind(),
            io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound
        ) =>
        {
            Ok(false)
        }
        e => Err(e),
    }
}

// An extension/execute bit alone would also accept launcher scripts.
fn native_executable(path: &Path, resolved: &Path) -> io::Result<bool> {
    #[cfg(windows)]
    {
        use std::io::{Seek, SeekFrom};

        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        {
            return Ok(false);
        }
        let mut file = File::open(resolved)?;
        let mut header = [0; 64];
        if !read_header(&mut file, &mut header)? || &header[..2] != b"MZ" {
            return Ok(false);
        }
        let pe_offset = u32::from_le_bytes(header[60..64].try_into().expect("four bytes"));
        file.seek(SeekFrom::Start(u64::from(pe_offset)))?;
        let mut signature = [0; 4];
        Ok(read_header(&mut file, &mut signature)? && &signature == b"PE\0\0")
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        let mut header = [0; 4];
        Ok(read_header(&mut File::open(resolved)?, &mut header)?
            && matches!(
                u32::from_be_bytes(header),
                // ELF, Mach-O, or a universal Mach-O binary.
                0x7f454c46
                    | 0xfeedface
                    | 0xcefaedfe
                    | 0xfeedfacf
                    | 0xcffaedfe
                    | 0xcafebabe
                    | 0xbebafeca
                    | 0xcafebabf
                    | 0xbfbafeca
            ))
    }
}

fn read_header(file: &mut File, buf: &mut [u8]) -> io::Result<bool> {
    match file.read_exact(buf) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(e),
    }
}

pub(super) struct Scratch(PathBuf);

impl Scratch {
    fn create(parent: &Path, purpose: &str) -> Result<Self> {
        let dir = parent.join(format!(
            ".memhub-{purpose}-{}-{}",
            std::process::id(),
            now_stamp()
        ));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        // `recursive(false)` also makes pre-existing scratch paths an error.
        builder.recursive(false);
        builder
            .create(&dir)
            .map_err(|e| path_error("create a private scratch directory at", &dir, e))?;
        Ok(Self(dir))
    }

    pub(super) fn build(cwd: &Path) -> Result<Self> {
        let scratch = Self::create(&std::env::temp_dir(), "upgrade-build")?;
        let status = Command::new("cargo")
            .args(["install", "--path", ".", "--locked", "--root"])
            .arg(scratch.0.join("install"))
            .arg("--target-dir")
            .arg(scratch.0.join("target"))
            .current_dir(cwd)
            .status()
            .map_err(|e| build_error(format!("could not launch cargo ({e}); is it on PATH?")))?;
        if !status.success() {
            return Err(build_error(format!("build/install failed ({status})")));
        }
        let fresh = scratch.binary();
        if !native_executable(&fresh, &fresh)
            .map_err(|e| path_error("read the fresh build at", &fresh, e))?
        {
            return Err(build_error(
                "Cargo did not produce a native executable".to_string(),
            ));
        }
        Ok(scratch)
    }

    pub(super) fn binary(&self) -> PathBuf {
        self.0.join("install").join("bin").join(bin_name())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(e) = fs::remove_dir_all(&self.0) {
            eprintln!(
                "memhub upgrade: could not clean up {}: {e}",
                self.0.display()
            );
        }
    }
}

fn build_error(reason: String) -> MemhubError {
    MemhubError::ExternalCommand {
        command: BUILD_COMMAND.to_string(),
        stderr: format!("{reason}; not migrating instances"),
    }
}

fn path_error(action: &str, path: &Path, err: io::Error) -> MemhubError {
    MemhubError::InvalidInput(format!("could not {action} {}: {err}", path.display()))
}

pub(super) fn verify_finish(cwd: &Path) -> Result<()> {
    let fresh = std::env::var_os(BUILD_ENV).ok_or_else(|| {
        MemhubError::InvalidInput(
            "upgrade --finish lacks a fresh build to verify; start with the current source \
             using `cargo run --release -- upgrade`"
                .to_string(),
        )
    })?;
    let preview = Preview::discover(cwd)?;
    let selected = preview.target()?;
    if file_identity(&std::env::current_exe()?)? != selected.identity {
        return Err(MemhubError::InvalidInput(
            "upgrade --finish is not running the PATH-selected executable; not migrating instances"
                .to_string(),
        ));
    }
    verify_bytes(&selected.path, Path::new(&fresh))
}

fn verify_bytes(active: &Path, fresh: &Path) -> Result<()> {
    fn equal(mut a: File, mut b: File) -> io::Result<bool> {
        let mut a_bytes = [0; 64 * 1024];
        let mut b_bytes = [0; 64 * 1024];
        loop {
            let size = a.read(&mut a_bytes)?;
            if size == 0 {
                return Ok(b.read(&mut b_bytes[..1])? == 0);
            }
            if !read_header(&mut b, &mut b_bytes[..size])? || a_bytes[..size] != b_bytes[..size] {
                return Ok(false);
            }
        }
    }
    let open = |path: &Path| File::open(path).map_err(|e| path_error("verify", path, e));
    if !equal(open(active)?, open(fresh)?)? {
        return Err(MemhubError::InvalidInput(format!(
            "PATH executable {} does not match the fresh build; not migrating instances",
            active.display()
        )));
    }
    Ok(())
}
