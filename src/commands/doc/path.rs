use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::db::ProjectPaths;
use crate::fs_identity::{
    FileIdentity, entry_identity, file_identity, file_info_from_handle, identifies_directory,
    is_link_or_reparse_point, native_suffix, open_direct_file,
};
use crate::retrieval::util::sha256_hex;

pub(in crate::commands) fn protected_project_files(
    paths: &ProjectPaths,
) -> std::io::Result<Vec<FileIdentity>> {
    let mut ids = vec![file_identity(&paths.db_path)?];
    for name in [
        "project.sqlite-wal",
        "project.sqlite-shm",
        "project.sqlite-journal",
    ] {
        match file_identity(&paths.memhub_dir.join(name)) {
            Ok(id) => ids.push(id),
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(ids)
}

/// Encode only normal, portable components, not an absolute path or a
/// Unix filename that would turn into a separator or drive/stream on Windows.
pub(in crate::commands) fn relative_key(path: &Path) -> Option<String> {
    let parts: Vec<_> = path
        .components()
        .map(|part| {
            let Component::Normal(part) = part else {
                return None;
            };
            let part = part.to_str()?;
            (!part.contains(['/', '\\', ':', '\0'])).then_some(part)
        })
        .collect::<Option<_>>()?;
    (!parts.is_empty()).then(|| parts.join("/"))
}

pub(in crate::commands) fn repo_key(root: &Path, canonical: &Path) -> Option<String> {
    relative_key(canonical.strip_prefix(root).ok()?)
}

/// Resolve a lookup's location, not the current target of a link at that
/// location. Only the trusted caller directory and project root are anchors.
pub(super) fn lookup_location(
    start: &Path,
    root: Option<(&Path, &Path)>,
    argument: &Path,
) -> std::io::Result<Option<PathBuf>> {
    let (mut location, tail) = if argument.is_absolute() {
        root.and_then(|(supplied, canonical)| {
            let tail = native_suffix(argument, canonical)
                .or_else(|| native_suffix(argument, supplied))
                .or_else(|| {
                    // Walk from the outermost prefix and stop at the real
                    // repo root; never resolve the path below that anchor.
                    let prefixes: Vec<_> = argument.ancestors().skip(1).collect();
                    prefixes.into_iter().rev().find_map(|prefix| {
                        identifies_directory(prefix, canonical)
                            .then(|| argument.strip_prefix(prefix).ok())
                            .flatten()
                    })
                })?;
            Some((canonical.to_owned(), tail))
        })
        .unwrap_or_else(|| (PathBuf::new(), argument))
    } else {
        // Drive-relative and drive-less rooted arguments do not name an
        // unambiguous location relative to the caller.
        if argument.has_root() || matches!(argument.components().next(), Some(Component::Prefix(_)))
        {
            return Ok(None);
        }
        (start.canonicalize()?, argument)
    };
    for part in tail.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                // Do not collapse "redirect/.." to a different location.
                if !direct_path(&location)
                    || !fs::symlink_metadata(&location).is_ok_and(|meta| meta.is_dir())
                {
                    return Ok(None);
                }
                location.pop();
            }
            // Reparsing a Windows component must not turn it into a drive
            // prefix or split a slash preserved by a verbatim input.
            #[cfg(windows)]
            Component::Normal(name) if Path::new(name).components().next() != Some(part) => {
                return Ok(None);
            }
            _ => location.push(part.as_os_str()),
        }
    }
    Ok(Some(location))
}

pub(super) fn direct_path(path: &Path) -> bool {
    let ancestors: Vec<_> = path.ancestors().filter(|p| p.is_absolute()).collect();
    ancestors
        .into_iter()
        .rev()
        .all(|part| fs::symlink_metadata(part).is_ok_and(|meta| !is_link_or_reparse_point(&meta)))
}

/// Canonical Windows keys are usually verbatim DOS or UNC paths. Lookup
/// must recognize either spelling even when the recorded file is gone.
#[cfg(windows)]
pub(super) fn alternate_windows_spelling(path: &Path) -> Option<String> {
    use std::path::Prefix::{Disk, UNC, VerbatimDisk, VerbatimUNC};

    let Component::Prefix(prefix) = path.components().next()? else {
        return None;
    };
    let text = path.to_str()?;
    match prefix.kind() {
        Disk(_) => Some(format!(r"\\?\{text}")),
        UNC(..) => Some(format!(r"\\?\UNC\{}", text.strip_prefix(r"\\")?)),
        VerbatimDisk(_) => Some(text.strip_prefix(r"\\?\")?.to_owned()),
        VerbatimUNC(..) => Some(format!(r"\\{}", text.strip_prefix(r"\\?\UNC\")?)),
        _ => None,
    }
}

/// A missing direct source is evidence; a redirect or access error is not.
/// Do not open an old absolute source just to decide if it is a legacy row.
pub(super) fn missing_source(path: &Path) -> bool {
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return false;
    }
    let parents: Vec<_> = path.ancestors().filter(|p| p.has_root()).collect();
    for part in parents.into_iter().rev() {
        match fs::symlink_metadata(part) {
            Ok(meta) if !is_link_or_reparse_point(&meta) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => return true,
            _ => return false,
        }
    }
    false
}

/// The root is already authorized and canonical. Check only entries
/// beneath it, without using a stored path to walk through a redirect.
pub(super) fn missing_source_below(root: &Path, key: &str) -> bool {
    let mut path = root.to_owned();
    for part in key.split('/') {
        path.push(part);
        match fs::symlink_metadata(&path) {
            Ok(meta) if !is_link_or_reparse_point(&meta) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => return true,
            _ => return false,
        }
    }
    false
}

/// Construct a filesystem path without interpreting a relative key as a
/// Windows prefix or allowing it to walk out of the checkout.
pub(in crate::commands) fn recorded_path(root: &Path, path: &Path) -> Option<PathBuf> {
    if path.is_absolute() {
        return (!path.components().any(|c| c == Component::ParentDir)).then(|| path.to_path_buf());
    }
    let key = relative_key(path)?;
    let mut expected = root.to_path_buf();
    expected.extend(key.split('/'));
    Some(expected)
}

#[derive(Clone, Serialize)]
#[serde(untagged)]
pub(in crate::commands) enum Timestamp {
    SinceEpoch(SystemTime),
    BeforeEpoch {
        secs_before_epoch: u64,
        nanos_before_epoch: u32,
    },
}

pub(in crate::commands) fn timestamp(time: SystemTime) -> Timestamp {
    // Preserve the existing fingerprint for ordinary timestamps. Serde
    // only needs a different representation for dates before the epoch.
    match time.duration_since(UNIX_EPOCH) {
        Ok(_) => Timestamp::SinceEpoch(time),
        Err(err) => Timestamp::BeforeEpoch {
            secs_before_epoch: err.duration().as_secs(),
            nanos_before_epoch: err.duration().subsec_nanos(),
        },
    }
}

#[derive(Serialize)]
pub(in crate::commands) enum DocumentFile {
    Readable {
        hash: String,
        identity: FileIdentity,
        // Action eligibility is not part of the on-disk fingerprint.
        #[serde(skip)]
        ingest_key: bool,
    },
    Missing,
    Linked(
        Vec<u8>,
        Option<Vec<u8>>,
        Option<Timestamp>,
        #[serde(skip_serializing_if = "Option::is_none")] Option<FileIdentity>,
    ),
    Unreadable(
        Option<i32>,
        Option<(String, FileIdentity)>,
        Option<(u64, Option<Timestamp>)>,
        // Used when there is no content hash and identity from a read handle.
        #[serde(skip_serializing_if = "Option::is_none")] Option<FileIdentity>,
    ),
    LiveDatabase,
}

pub(in crate::commands) fn document_file(
    root: &Path,
    path: &Path,
    protected_files: &[FileIdentity],
) -> DocumentFile {
    read_document_file(root, path, false, protected_files).0
}

pub(in crate::commands) fn read_document_file(
    root: &Path,
    path: &Path,
    capture: bool,
    protected_files: &[FileIdentity],
) -> (DocumentFile, Option<String>) {
    let mut content = None;
    let file = inspect_document_file(root, path, protected_files, |bytes| {
        if capture {
            content = Some(bytes);
        }
    });
    (file, content)
}

fn inspect_document_file(
    root: &Path,
    path: &Path,
    protected_files: &[FileIdentity],
    capture: impl FnOnce(String),
) -> DocumentFile {
    // A directly recorded path, not a link's new destination, is the boundary.
    let canonical_root = fs::canonicalize(root).ok();
    let Some(expected) = recorded_path(canonical_root.as_deref().unwrap_or(root), path)
        .filter(|_| path.is_absolute() || canonical_root.is_some())
    else {
        return DocumentFile::Unreadable(None, None, None, None);
    };
    // Inspect from the root down. If a component is a link, record the
    // entry and its link text, not metadata from the destination.
    let ancestors: Vec<_> = expected.ancestors().filter(|p| p.has_root()).collect();
    for component in ancestors.into_iter().rev() {
        let meta = match fs::symlink_metadata(component) {
            Ok(meta) => meta,
            Err(e) if e.kind() == ErrorKind::NotFound => return DocumentFile::Missing,
            Err(e) => return DocumentFile::Unreadable(e.raw_os_error(), None, None, None),
        };
        let modified = meta.modified().ok().map(timestamp);
        if is_link_or_reparse_point(&meta) {
            return DocumentFile::Linked(
                component.as_os_str().as_encoded_bytes().to_vec(),
                fs::read_link(component)
                    .ok()
                    .map(|target| target.as_os_str().as_encoded_bytes().to_vec()),
                modified,
                entry_identity(component, &meta),
            );
        }
        if component == expected {
            if !protected_files.is_empty()
                && entry_identity(component, &meta).is_some_and(|id| protected_files.contains(&id))
            {
                return DocumentFile::LiveDatabase;
            }
            let stamp = Some((meta.len(), modified));
            // Keep the existing exact-path check before reading an ordinary file.
            if !meta.is_file() || fs::canonicalize(&expected).ok().as_ref() != Some(&expected) {
                return DocumentFile::Unreadable(
                    None,
                    None,
                    stamp,
                    entry_identity(component, &meta),
                );
            }
            let mut observed_identity = None;
            let mut read = || -> std::io::Result<_> {
                use std::io::Read;

                let mut file = open_direct_file(&expected, &meta)?;
                let identity = file_info_from_handle(&file)?.identity;
                if protected_files.contains(&identity) {
                    return Ok(None);
                }
                let canonical = fs::canonicalize(&expected)?;
                if canonical != expected {
                    return Err(std::io::Error::other(
                        "document path changed before reading",
                    ));
                }
                let ingest_key = canonical.as_os_str() == path.as_os_str()
                    || canonical_root
                        .as_deref()
                        .and_then(|root| repo_key(root, &canonical))
                        .as_deref()
                        == path.to_str();
                observed_identity = Some(identity.clone());
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)?;
                Ok(Some((identity, bytes, ingest_key)))
            };
            return match read() {
                Ok(None) => DocumentFile::LiveDatabase,
                Ok(Some((identity, bytes, ingest_key))) => match String::from_utf8(bytes) {
                    Ok(text) => {
                        let hash = sha256_hex(text.as_bytes());
                        capture(text);
                        DocumentFile::Readable {
                            hash,
                            identity,
                            ingest_key,
                        }
                    }
                    Err(err) => DocumentFile::Unreadable(
                        None,
                        Some((sha256_hex(err.as_bytes()), identity)),
                        stamp,
                        None,
                    ),
                },
                Err(e) => DocumentFile::Unreadable(
                    e.raw_os_error(),
                    None,
                    stamp,
                    observed_identity.or_else(|| entry_identity(component, &meta)),
                ),
            };
        }
    }
    DocumentFile::Unreadable(None, None, None, None)
}
