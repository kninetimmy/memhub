//! Optional upgrade GC must leave both executable paths usable.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Component, Path, PathBuf};

use crate::fs_identity::{FileIdentity, file_identity, is_link_or_reparse_point};

use super::{BACKUP_GC_DIRS, PROFILE_GC_DIRS, PROFILES, find_repo_root};

pub(in crate::commands) fn skip_reason(
    start: &Path,
    active: &Path,
    cargo: &Path,
) -> Option<&'static str> {
    let Ok(root) = find_repo_root(start) else {
        return Some("cannot locate the GC root");
    };
    let Ok(locations) = cleanup_locations(&root) else {
        return Some("cannot verify the GC locations");
    };
    match overlaps(active, &locations) {
        Ok(false) => {}
        Ok(true) => return Some("the active executable is in a GC location"),
        Err(_) => return Some("cannot verify the active executable for cleanup"),
    }
    match fs::symlink_metadata(cargo) {
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Ok(_) => match overlaps(cargo, &locations) {
            Ok(false) => None,
            Ok(true) => Some("the Cargo destination is in a GC location"),
            Err(_) => Some("cannot verify the Cargo destination for cleanup"),
        },
        Err(_) => Some("cannot verify the Cargo destination for cleanup"),
    }
}

fn cleanup_locations(root: &Path) -> io::Result<Vec<FileIdentity>> {
    let target = root.join("target");
    // GC can also enter relocated scan directories below target or backups.
    let profiles = PROFILES.iter().flat_map(|profile| {
        let dir = target.join(profile);
        PROFILE_GC_DIRS.map(|name| dir.join(name))
    });
    let backups = BACKUP_GC_DIRS.map(|name| root.join(".memhub/backups").join(name));
    let mut locations = Vec::new();
    for dir in profiles.chain(backups).chain([target.clone()]) {
        match fs::metadata(&dir) {
            Ok(meta) if meta.is_dir() => locations.push(file_identity(&dir)?),
            Ok(_) => {}
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(locations)
}

fn overlaps(path: &Path, locations: &[FileIdentity]) -> io::Result<bool> {
    let expected = path.canonicalize()?;
    let mut resolved = PathBuf::new();
    let mut hops_left = 40;
    if trace(path, &mut resolved, locations, &mut hops_left)? {
        return Ok(true);
    }
    if resolved.canonicalize()? != expected {
        return Err(io::Error::other("could not trace the executable path"));
    }
    file_identity(&resolved)?;
    Ok(false)
}

// Inspect each component before canonicalization can hide a required link.
// Compare directories by identity so alternate spellings and redirected GC roots
// don't conceal a shared directory. Unknown reparse targets fail closed.
fn trace(
    path: &Path,
    resolved: &mut PathBuf,
    locations: &[FileIdentity],
    hops_left: &mut u8,
) -> io::Result<bool> {
    if path.is_absolute() {
        *resolved = path.ancestors().last().unwrap().canonicalize()?;
        for dir in resolved.ancestors() {
            if locations.contains(&file_identity(dir)?) {
                return Ok(true);
            }
        }
    } else if !resolved.is_absolute()
        || path.has_root()
        || matches!(path.components().next(), Some(Component::Prefix(_)))
    {
        return Err(io::Error::other("ambiguous link target"));
    }
    let mut saw_name = false;
    for part in path.components() {
        match part {
            Component::Normal(name) => {
                saw_name = true;
                resolved.push(name);
                let meta = fs::symlink_metadata(&resolved)?;
                if is_link_or_reparse_point(&meta) {
                    *hops_left = hops_left
                        .checked_sub(1)
                        .ok_or_else(|| io::Error::other("too many links to verify cleanup"))?;
                    let target = fs::read_link(&resolved)?;
                    resolved.pop();
                    if trace(&target, resolved, locations, hops_left)? {
                        return Ok(true);
                    }
                } else if meta.is_dir() && locations.contains(&file_identity(resolved)?) {
                    return Ok(true);
                }
            }
            Component::ParentDir => {
                // On Windows dot segments can be collapsed before link traversal.
                if cfg!(windows) && (path.is_absolute() || saw_name) {
                    return Err(io::Error::other("ambiguous parent component"));
                }
                resolved.pop();
            }
            Component::RootDir | Component::Prefix(_) | Component::CurDir => {}
        }
    }
    Ok(false)
}

#[cfg(all(test, any(unix, windows)))]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::symlink as link_dir;
    #[cfg(windows)]
    use std::os::windows::fs::symlink_dir as link_dir;

    #[test]
    fn upgrade_guard_checks_relative_directory_links_and_redirected_gc_roots() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("source");
        let profile = root.join("target/debug");
        let relocated = scratch.path().join("relocated-deps");
        let install = scratch.path().join("install");
        for dir in [&profile, &relocated, &install] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(root.join("Cargo.toml"), "").unwrap();
        let name = "memhub-upgrade-portable.exe";
        fs::write(install.join(name), b"portable").unwrap();
        let cargo = scratch.path().join("missing-cargo");
        let alias = scratch.path().join("alias");
        link_dir(&relocated, profile.join("deps")).unwrap();
        link_dir(Path::new("..").join("install"), relocated.join("bridge")).unwrap();
        link_dir(Path::new("relocated-deps").join("bridge"), &alias).unwrap();

        assert_eq!(fs::read(alias.join(name)).unwrap(), b"portable");
        assert_eq!(skip_reason(&root, &install.join(name), &cargo), None);
        assert_eq!(
            skip_reason(&root, &alias.join(name), &cargo),
            Some("the active executable is in a GC location")
        );
    }
}
