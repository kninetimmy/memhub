//! Guard the paths that an ordinary warm Cargo install could relink.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::Result;
use crate::fs_identity::{FileIdentity, file_identity};

use super::{bin_name, build_error, path_error};

#[derive(serde::Deserialize)]
struct Layout {
    target_directory: PathBuf,
    // Older Cargo versions do not report a separate intermediate directory.
    build_directory: Option<PathBuf>,
}

pub(super) fn metadata_command(cwd: &Path) -> Command {
    let mut cmd = Command::new("cargo");
    cmd.args([
        "metadata",
        "--no-deps",
        "--format-version",
        "1",
        "--locked",
        "--offline",
    ])
    .current_dir(cwd);
    cmd
}

pub(super) fn check(mut metadata: Command, paths: &[&Path]) -> Result<()> {
    let error = |reason| build_error(format!("cannot determine Cargo's build layout ({reason})"));
    let output = metadata.output().map_err(|e| error(e.to_string()))?;
    if !output.status.success() {
        return Err(error(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }
    let layout: Layout =
        serde_json::from_slice(&output.stdout).map_err(|e| error(e.to_string()))?;
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    for path in paths {
        files.push(file_identity(path).map_err(|e| path_error("identify", path, e))?);
        for dir in path.ancestors().skip(1) {
            dirs.push(file_identity(dir).map_err(|e| path_error("identify", dir, e))?);
        }
    }
    for root in std::iter::once(&layout.target_directory).chain(
        layout
            .build_directory
            .as_ref()
            .filter(|dir| *dir != &layout.target_directory),
    ) {
        if !root.is_absolute() {
            return Err(error(format!(
                "not an absolute directory: {}",
                root.display()
            )));
        }
        if let Some(profile) = overlap(root, &files, &dirs)
            .map_err(|e| path_error("inspect Cargo outputs in", root, e))?
        {
            return Err(build_error(format!(
                "an executable overlaps Cargo's release output in {}; put a standalone copy \
                 of memhub on PATH and make sure the Cargo destination is not an alias into that \
                 output before retrying",
                profile.display()
            )));
        }
    }
    Ok(())
}

fn existing<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

fn overlap(
    root: &Path,
    files: &[FileIdentity],
    dirs: &[FileIdentity],
) -> io::Result<Option<PathBuf>> {
    let Some(entries) = existing(fs::read_dir(root))? else {
        return Ok(None);
    };
    // Cargo install uses the release profile, either directly in the root
    // or under a target triple. Do not treat other files in the cache as
    // release output (a standalone memhub in target/ can still be upgraded).
    let mut profiles = vec![root.join("release")];
    for entry in entries {
        profiles.push(entry?.path().join("release"));
    }
    for profile in profiles {
        if existing(file_identity(&profile))?.is_some_and(|id| dirs.contains(&id))
            || existing(file_identity(&profile.join(bin_name())))?
                .is_some_and(|id| files.contains(&id))
        {
            return Ok(Some(profile));
        }
        // The top-level executable and the hashed link output can have
        // hard-link aliases outside the build directory.
        if let Some(entries) = existing(fs::read_dir(profile.join("deps")))? {
            for entry in entries {
                let entry = entry?;
                if entry.file_name().to_string_lossy().starts_with("memhub-")
                    && existing(file_identity(&entry.path()))?.is_some_and(|id| files.contains(&id))
                {
                    return Ok(Some(profile));
                }
            }
        }
    }
    Ok(None)
}
