//! Identify the PATH entry before building, and replace only the reviewed file.

mod build_layout;

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::commands::sync::sha256_file;
use crate::fs_identity::{FileIdentity, file_identity, file_info_from_handle};
use crate::{MemhubError, Result};

use super::{bin_name, cargo_home, install_root_override, now_stamp};

pub(super) const BUILD_COMMAND: &str =
    "cargo install --path . --locked (isolated install root; normal build cache)";
pub(super) const APPROVAL_ENV: &str = "MEMHUB_UPGRADE_APPROVED_TARGET";

#[derive(PartialEq, Eq, serde::Serialize)]
pub(super) struct Preview {
    pub(super) cargo_bin: PathBuf,
    cargo_identity: Option<FileIdentity>,
    pub(super) selected: Option<Selected>,
    pub(super) conflicting_windows_paths: Option<[Option<PathBuf>; 3]>,
}

#[derive(PartialEq, Eq, serde::Serialize)]
pub(super) struct Selected {
    pub(super) path: PathBuf,
    pub(super) resolved: PathBuf,
    identity: FileIdentity,
    replaceable: bool,
}

impl Selected {
    pub(super) fn is_running(&self) -> Result<bool> {
        Ok(file_identity(&std::env::current_exe()?)? == self.identity)
    }
}

impl Preview {
    pub(super) fn discover(cwd: &Path) -> Result<Self> {
        let home = cargo_home::resolve(cwd)?;
        let cargo_bin = home.join("bin").join(bin_name());
        if let Some(reason) = install_root_override(cwd, &home) {
            return Err(MemhubError::InvalidInput(format!(
                "Cargo's install destination is overridden ({reason}); cannot preview the \
                 default destination {} as Cargo's install path. Unset the override and retry.",
                cargo_bin.display()
            )));
        }
        let cargo_identity = match file_identity(&cargo_bin) {
            Ok(identity) => Some(identity),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(path_error("identify the Cargo destination", &cargo_bin, e)),
        };
        let (path, conflicting_windows_paths) = path_entry(cwd)?;
        let selected = path
            .map(|path| -> Result<Selected> {
                let resolved = path
                    .canonicalize()
                    .map_err(|e| path_error("resolve the PATH entry", &path, e))?;
                let identity = file_identity(&resolved)
                    .map_err(|e| path_error("identify the PATH entry", &resolved, e))?;
                let replaceable = native_executable(&path, &resolved)
                    .and_then(|native| {
                        if native {
                            has_memhub_description(&resolved)
                        } else {
                            Ok(false)
                        }
                    })
                    .map_err(|e| path_error("inspect the PATH entry", &path, e))?;
                Ok(Selected {
                    path,
                    resolved,
                    identity,
                    replaceable,
                })
            })
            .transpose()?;
        Ok(Self {
            cargo_bin,
            cargo_identity,
            selected,
            conflicting_windows_paths,
        })
    }

    pub(super) fn needs_approval(&self) -> bool {
        self.selected
            .as_ref()
            .is_some_and(|s| Some(&s.identity) != self.cargo_identity.as_ref())
    }

    pub(super) fn reject_cargo_run(&self, cwd: &Path) -> Result<()> {
        // On Windows Cargo injects the profile dir and its deps dir into
        // PATH for DLLs. That can make the running bootstrap binary look
        // like the user's installed executable.
        if cfg!(windows)
            && std::env::var("CARGO_PKG_NAME").as_deref() == Ok("memhub")
            && let Ok(target) = self.target()
            && target.is_running()?
            && let Some(path) = std::env::var_os("PATH")
            && let Some(dir) = target.resolved.parent()
        {
            let deps = dir.join("deps");
            if std::env::split_paths(&path)
                .any(|p| cwd.join(p).canonicalize().is_ok_and(|p| p == deps))
            {
                return Err(MemhubError::InvalidInput(format!(
                    "Cargo added the running source build {} to PATH; build into a separate \
                     scratch target directory and invoke that executable directly so upgrade \
                     sees your original PATH (see docs/reference/operations.md)",
                    target.path.display()
                )));
            }
        }
        Ok(())
    }

    pub(super) fn state(&self) -> &'static str {
        match &self.selected {
            None if self.conflicting_windows_paths.is_some() => {
                "ambiguous Windows command selection; upgrade blocked"
            }
            None => "no memhub on PATH; upgrade blocked",
            Some(s) if !s.replaceable => {
                "not a recognized native memhub executable; upgrade blocked"
            }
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
        } else if let Some(paths) = &self.conflicting_windows_paths {
            for (shell, path) in ["cmd", "PowerShell", "Git Bash"].into_iter().zip(paths) {
                println!(
                    "  {shell:17} {}",
                    path.as_deref()
                        .map_or_else(|| "(not found)".into(), |p| p.to_string_lossy())
                );
            }
        } else {
            println!("  PATH entry:        (not found)");
        }
        println!("  Target comparison: {}", self.state());
    }

    pub(super) fn target(&self) -> Result<&Selected> {
        self.selected
            .as_ref()
            .filter(|s| s.replaceable)
            .ok_or_else(|| {
                MemhubError::InvalidInput(format!(
                    "{}. Put an unambiguous native memhub executable on PATH and retry; \
                 launcher scripts are never replaced",
                    self.state()
                ))
            })
    }

    pub(super) fn guard_build(&self, cwd: &Path) -> Result<()> {
        let target = self.target()?;
        let mut paths = vec![target.path.as_path(), target.resolved.as_path()];
        let cargo_resolved;
        if self.cargo_identity.is_some() {
            cargo_resolved = self.cargo_bin.canonicalize()?;
            paths.extend([self.cargo_bin.as_path(), cargo_resolved.as_path()]);
        }
        build_layout::check(build_layout::metadata_command(cwd), &paths)?;
        self.require_unchanged(cwd)
    }

    fn require_unchanged(&self, cwd: &Path) -> Result<()> {
        if &Self::discover(cwd)? != self {
            return Err(MemhubError::InvalidInput(
                "PATH or Cargo target changed since preview; retry the upgrade".to_string(),
            ));
        }
        Ok(())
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
        self.require_unchanged(cwd)?;
        fs::rename(&staged, &target.resolved).map_err(|e| {
            path_error(
                "replace (close running hosts using this executable and retry)",
                &target.resolved,
                e,
            )
        })?;
        let identity = verify_bytes(&target.path, fresh)?;
        require_selection(cwd, &target.path, &target.resolved)?;
        require_verified_identity(&target.path, &identity)
    }
}

type WindowsCandidates = [Option<PathBuf>; 3];

fn path_entry(cwd: &Path) -> Result<(Option<PathBuf>, Option<WindowsCandidates>)> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    #[cfg(windows)]
    {
        // Read the raw spelling before split_paths can strip quotes. Each
        // shell must find its first match without relying on how it handles
        // whitespace, relative paths (including tilde and drive-relative
        // paths), or empty entries. Later entries cannot change that match.
        let mut dirs = Vec::new();
        let ambiguous = if path.is_empty() {
            None
        } else {
            path.as_encoded_bytes()
                .split(|&byte| byte == b';')
                .find(|entry| {
                    let Ok(dir) = std::str::from_utf8(entry) else {
                        return true;
                    };
                    let path = Path::new(dir);
                    if dir.trim() != dir || dir.contains('"') || !path.is_absolute() {
                        return true;
                    }
                    dirs.push(path);
                    false
                })
        };
        let extensions = match std::env::var("PATHEXT") {
            Ok(extensions) => extensions,
            Err(std::env::VarError::NotPresent) => String::new(),
            Err(e) => {
                return Err(MemhubError::InvalidInput(format!(
                    "cannot inspect PATHEXT: {e}"
                )));
            }
        };
        let mut cmd_names = Vec::new();
        for ext in extensions.split(';').filter(|ext| !ext.is_empty()) {
            if !ext.starts_with('.') || ext.contains(['/', '\\', ':']) {
                return Err(MemhubError::InvalidInput(format!(
                    "cannot inspect PATHEXT entry {ext:?}"
                )));
            }
            cmd_names.push(format!("memhub{}", ext.to_ascii_lowercase()));
        }
        // With no extensions, cmd's fallback does not describe PowerShell's
        // named search: it can still select a .ps1 later on PATH.
        if cmd_names.is_empty() {
            return Err(MemhubError::InvalidInput(
                "cannot resolve Windows command selection: set PATHEXT to an explicit extension \
                 list (for example .COM;.EXE;.BAT;.CMD) and retry"
                    .to_string(),
            ));
        }
        let cmd = if std::env::var_os("NoDefaultCurrentDirectoryInExePath").is_none() {
            first_match(&[cwd], &cmd_names)?
        } else {
            None
        };
        let cmd = match cmd {
            Some(path) => Some(path),
            None => first_match(&dirs, &cmd_names)?,
        };
        // The invoking shell cannot be inferred from a cargo-run child.
        // Look for disagreements instead of pretending PATHEXT is universal.
        let ps_names: Vec<_> = std::iter::once("memhub.ps1".to_string())
            .chain(cmd_names.iter().cloned())
            .collect();
        let powershell = first_match(&dirs, &ps_names)?;
        let bash = first_match(&dirs, &["memhub", bin_name()])?;
        if let Some(entry) = ambiguous
            && [&cmd, &powershell, &bash].into_iter().any(Option::is_none)
        {
            return Err(MemhubError::InvalidInput(format!(
                "cannot resolve Windows command selection: ambiguous PATH entry {:?} before \
                 a first match; use fully qualified directories without quotes or surrounding \
                 whitespace and retry",
                String::from_utf8_lossy(entry)
            )));
        }
        if cmd == powershell && cmd == bash {
            Ok((cmd, None))
        } else {
            Ok((None, Some([cmd, powershell, bash])))
        }
    }
    #[cfg(not(windows))]
    {
        let dirs: Vec<_> = std::env::split_paths(&path)
            .map(|dir| cwd.join(dir))
            .collect();
        Ok((first_match(&dirs, &[bin_name()])?, None))
    }
}

fn first_match(dirs: &[impl AsRef<Path>], names: &[impl AsRef<str>]) -> Result<Option<PathBuf>> {
    for dir in dirs {
        for name in names {
            let candidate = dir.as_ref().join(name.as_ref());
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
    Ok(None)
}

// A native header rejects text scripts, not compiled shims or unrelated
// programs. Use existing CLI metadata so this also works for older Memhub
// builds without executing a PATH candidate. This is not signature checking.
fn has_memhub_description(path: &Path) -> io::Result<bool> {
    const DESCRIPTION: &[u8] = b"Local-first project memory for Codex and Claude Code.";
    let mut file = File::open(path)?;
    let mut buf = [0; 64 * 1024];
    let mut keep = 0;
    loop {
        let n = file.read(&mut buf[keep..])?;
        if n == 0 {
            return Ok(false);
        }
        let end = keep + n;
        if buf[..end]
            .windows(DESCRIPTION.len())
            .any(|part| part == DESCRIPTION)
        {
            return Ok(true);
        }
        keep = end.min(DESCRIPTION.len() - 1);
        buf.copy_within(end - keep..end, 0);
    }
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

    pub(super) fn build(cwd: &Path) -> Result<(Self, PathBuf)> {
        let scratch = Self::create(&std::env::temp_dir(), "upgrade-build")?;
        let status = build_command(cwd, &scratch.0.join("install"))
            .status()
            .map_err(|e| build_error(format!("could not launch cargo ({e}); is it on PATH?")))?;
        if !status.success() {
            return Err(build_error(format!("build/install failed ({status})")));
        }
        let fresh = scratch.0.join("install").join("bin").join(bin_name());
        if !native_executable(&fresh, &fresh)
            .map_err(|e| path_error("read the fresh build at", &fresh, e))?
        {
            return Err(build_error(
                "Cargo did not produce a native executable".to_string(),
            ));
        }
        // A native header does not prove that the host can load the image
        // (e.g. Cargo can successfully cross-build). Probe only our private build.
        let fresh = fresh.canonicalize()?;
        let status = Command::new(&fresh)
            .arg("--version")
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()
            .map_err(|e| {
                build_error(format!(
                    "fresh build could not run --version on this host ({e})"
                ))
            })?;
        if !status.success() {
            return Err(build_error(format!(
                "fresh build could not run --version on this host ({status})"
            )));
        }
        Ok((scratch, fresh))
    }
}

fn build_command(cwd: &Path, install_root: &Path) -> Command {
    let mut cmd = Command::new("cargo");
    // For a local --path install, Cargo already uses the source's target
    // directory (or the configured override), including its OUT_DIR cache.
    cmd.args(["install", "--path", ".", "--locked", "--root"])
        .arg(install_root)
        .current_dir(cwd);
    cmd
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

fn require_selection(cwd: &Path, path: &Path, resolved: &Path) -> Result<()> {
    if path_entry(cwd)?.0.as_deref() != Some(path)
        || path.canonicalize().as_deref().ok() != Some(resolved)
    {
        return Err(MemhubError::InvalidInput(
            "PATH selection or target changed; not migrating instances".to_string(),
        ));
    }
    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct FinishHandoff {
    path: PathBuf,
    resolved: PathBuf,
    sha256: String,
}

impl FinishHandoff {
    pub(super) fn new(target: &Selected, fresh: &Path) -> Result<Self> {
        Ok(Self {
            path: target.path.clone(),
            resolved: target.resolved.clone(),
            sha256: sha256_file(fresh)?,
        })
    }

    pub(super) fn verify(&self, cwd: &Path) -> Result<()> {
        require_selection(cwd, &self.path, &self.resolved)?;
        let built = std::env::current_exe()?;
        let built_identity = file_identity(&built)?;
        if sha256_file(&built)? != self.sha256 {
            return Err(MemhubError::InvalidInput(
                "upgrade --finish is not running the verified fresh build; not migrating instances"
                    .to_string(),
            ));
        }
        let identity = verify_bytes(&self.path, &built)?;
        if identity == built_identity {
            return Err(MemhubError::InvalidInput(
                "upgrade --finish must run from the private build, not the installed executable"
                    .to_string(),
            ));
        }
        require_selection(cwd, &self.path, &self.resolved)?;
        require_verified_identity(&self.path, &identity)
    }
}

fn require_verified_identity(path: &Path, verified: &FileIdentity) -> Result<()> {
    if &file_identity(path).map_err(|e| path_error("reidentify", path, e))? != verified {
        return Err(MemhubError::InvalidInput(
            "PATH executable identity changed after byte verification; not migrating instances"
                .to_string(),
        ));
    }
    Ok(())
}

fn verify_bytes(active: &Path, fresh: &Path) -> Result<FileIdentity> {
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
    let file = open(active)?;
    let identity = file_info_from_handle(&file)
        .map_err(|e| path_error("identify the verified executable at", active, e))?
        .identity;
    if !equal(file, open(fresh)?)? {
        return Err(MemhubError::InvalidInput(format!(
            "PATH executable {} does not match the fresh build; not migrating instances",
            active.display()
        )));
    }
    Ok(identity)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrade_rejects_identity_change_after_matching_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let installed = dir.path().join("installed");
        let fresh = dir.path().join("fresh");
        fs::write(&installed, b"matching bytes").unwrap();
        fs::copy(&installed, &fresh).unwrap();
        let identity = verify_bytes(&installed, &fresh).unwrap();
        require_verified_identity(&installed, &identity).unwrap();
        fs::rename(&installed, dir.path().join("old")).unwrap();
        fs::copy(&fresh, &installed).unwrap();
        let err = require_verified_identity(&installed, &identity).unwrap_err();
        assert!(
            err.to_string()
                .contains("identity changed after byte verification")
        );
    }

    #[test]
    fn upgrade_staged_install_reuses_warm_offline_out_dir() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        fs::create_dir_all(source.join("src")).unwrap();
        fs::create_dir(source.join(".cargo")).unwrap();
        fs::write(
            source.join(".cargo/config.toml"),
            "[build]\ntarget-dir = '../cache'\n",
        )
        .unwrap();
        fs::write(
            source.join("Cargo.toml"),
            "[package]\nname = 'memhub'\nversion = '0.1.0'\nedition = '2024'\n[workspace]\n",
        )
        .unwrap();
        fs::write(
            source.join("src/main.rs"),
            r#"fn main() { print!("{}", include_str!(concat!(env!("OUT_DIR"), "/asset"))); }"#,
        )
        .unwrap();
        fs::write(
            source.join("build.rs"),
            r#"
            fn main() {
                println!("cargo:rerun-if-changed=build.rs");
                let asset = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("asset");
                if !asset.exists() {
                    assert!(std::env::var_os("UPGRADE_WARM_CACHE_ONLY").is_none(), "lost warm OUT_DIR");
                    std::fs::write(asset, "cached asset").unwrap();
                }
            }
            "#,
        ).unwrap();
        let configure = |cmd: &mut Command| {
            cmd.current_dir(&source)
                .env("CARGO_NET_OFFLINE", "true")
                .env("CARGO_HOME", dir.path().join("cargo-home"))
                .env_remove("CARGO_TARGET_DIR")
                .env_remove("CARGO_BUILD_TARGET")
                .env_remove("CARGO_BUILD_TARGET_DIR")
                .env_remove("CARGO_BUILD_BUILD_DIR")
                .env_remove("UPGRADE_WARM_CACHE_ONLY");
        };
        let check = |cmd: &mut Command| {
            let out = cmd.output().unwrap();
            assert!(
                out.status.success(),
                "{cmd:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            out.stdout
        };
        let mut cargo = Command::new("cargo");
        configure(&mut cargo);
        check(cargo.args(["build", "--release"]));
        let artifact = dir.path().join("cache/release").join(bin_name());
        let standalone = dir.path().join("standalone").join(bin_name());
        fs::create_dir(standalone.parent().unwrap()).unwrap();
        fs::copy(&artifact, &standalone).unwrap();
        let mut metadata = build_layout::metadata_command(&source);
        configure(&mut metadata);
        build_layout::check(metadata, &[&standalone]).unwrap();
        let alias = standalone.with_file_name("linked");
        fs::hard_link(&artifact, &alias).unwrap();
        for path in [&artifact, &alias] {
            let mut metadata = build_layout::metadata_command(&source);
            configure(&mut metadata);
            assert!(
                build_layout::check(metadata, &[path])
                    .unwrap_err()
                    .to_string()
                    .contains("overlaps Cargo's release output")
            );
        }

        for name in ["stage-one", "stage-two"] {
            let install = dir.path().join(name);
            let mut cargo = build_command(&source, &install);
            configure(&mut cargo);
            check(cargo.env("UPGRADE_WARM_CACHE_ONLY", "1"));
            let installed = install.join("bin").join(bin_name());
            assert_eq!(check(&mut Command::new(installed)), b"cached asset");
        }
    }
}
