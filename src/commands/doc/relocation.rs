//! Explicit path-only repair of missing, legacy absolute sources.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use serde::Serialize;

use crate::commands::prune::LocalDatabaseBinding;
use crate::config::PathMatcher;
use crate::db::{self, ProjectPaths};
use crate::fs_identity::{
    FileIdentity, file_info, identifies_directory, is_link_or_reparse_point, native_suffix,
    same_path_spelling,
};
use crate::retrieval::util::sha256_hex;
use crate::{MemhubError, Result};

use super::path::{
    DocumentFile, direct_source_below, document_file, missing_source, protected_project_files,
    relative_key,
};

pub(in crate::commands) const LEGACY_MOVE_HINT: &str =
    "Possible checkout move. Review `memhub doc repair-paths` before changing the stored document.";

/// Consider exact suffixes only, not a basename or content search across
/// the checkout. The old source must be missing, not every parent directory.
fn old_suffixes<'a>(root: &Path, old: &'a Path) -> impl Iterator<Item = (&'a Path, String)> {
    old.ancestors().skip(1).filter_map(move |ancestor| {
        if !ancestor.is_absolute() || same_path_spelling(root, ancestor) {
            return None;
        }
        Some((ancestor, relative_key(old.strip_prefix(ancestor).ok()?)?))
    })
}

enum Witness<'a> {
    Checkout(&'a [FileIdentity]),
    Authorized {
        key: &'a str,
        hash: &'a str,
        deny: &'a PathMatcher,
        allowed_dirs: &'a [PathBuf],
    },
}

#[derive(Default)]
pub(in crate::commands) struct MoveEvidence {
    observed: BTreeMap<String, DocumentFile>,
    inferred_roots: BTreeSet<PathBuf>,
    claims: HashMap<String, BTreeSet<i64>>,
}

impl MoveEvidence {
    pub(in crate::commands) fn inspect(
        conn: &Connection,
        root: &Path,
        protected: &[FileIdentity],
    ) -> Result<Self> {
        Self::collect(conn, root, Witness::Checkout(protected))
    }

    pub(super) fn inspect_authorized(
        conn: &Connection,
        root: &Path,
        key: &str,
        hash: &str,
        deny: &PathMatcher,
        allowed_dirs: &[PathBuf],
    ) -> Result<Self> {
        Self::collect(
            conn,
            root,
            Witness::Authorized {
                key,
                hash,
                deny,
                allowed_dirs,
            },
        )
    }

    fn collect(conn: &Connection, root: &Path, witness: Witness<'_>) -> Result<Self> {
        let canonical = root.canonicalize()?;
        let former = db::former_document_roots(conn, root, &canonical)?;
        let root = canonical;
        let mut evidence = Self::default();
        let mut candidates = Vec::new();
        let mut local_protected = None;
        let mut allowed = None;
        let mut stmt =
            conn.prepare("SELECT id, path, content_hash FROM documents WHERE project_id = 1")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let stored_path: String = row.get(1)?;
            let path = Path::new(&stored_path);
            if !path.is_absolute()
                || path
                    .components()
                    .any(|c| c == std::path::Component::ParentDir)
            {
                continue;
            }
            let stored_hash: String = row.get(2)?;
            let id: i64 = row.get(0)?;
            let mut missing = None;
            for (old_root, key) in old_suffixes(&root, path) {
                let known_root = former.iter().any(|root| same_path_spelling(old_root, root));
                let matches_hash = match witness {
                    Witness::Authorized {
                        key: target,
                        hash,
                        deny,
                        allowed_dirs,
                    } => {
                        if key != target || (!known_root && hash != stored_hash) {
                            continue;
                        }
                        // A known former checkout is a deny scope, not an
                        // authorization to contact its filesystem.
                        if former.iter().any(|former| {
                            native_suffix(path, former).is_some_and(|suffix| {
                                deny.is_denied(&suffix.to_string_lossy().replace('\\', "/"))
                            })
                        }) {
                            continue;
                        }
                        let scope = native_suffix(path, &root)
                            .map(|suffix| (&root, suffix))
                            .or_else(|| {
                                allowed
                                    .get_or_insert_with(|| {
                                        allowed_dirs
                                            .iter()
                                            .filter_map(|dir| dir.canonicalize().ok())
                                            .collect::<Vec<_>>()
                                    })
                                    .iter()
                                    .find_map(|dir| {
                                        native_suffix(path, dir).map(|suffix| (dir, suffix))
                                    })
                            });
                        if let Some((dir, suffix)) = scope {
                            let Some(relative) = relative_key(suffix) else {
                                continue;
                            };
                            if deny.is_denied(&relative) || direct_source_below(dir, &relative) {
                                continue;
                            }
                        }
                        // If the old source can't be verified directly or is
                        // outside approved roots, use only stored evidence and
                        // the requested bytes. Do not assume it went missing.
                        hash == stored_hash
                    }
                    Witness::Checkout(protected) => {
                        if !*missing.get_or_insert_with(|| missing_source(path)) {
                            break;
                        }
                        if protected.is_empty() && local_protected.is_none() {
                            local_protected = Some(protected_project_files(
                                &ProjectPaths::for_repo_root(&root),
                            )?);
                        }
                        let ids = local_protected.as_deref().unwrap_or(protected);
                        match evidence
                            .observed
                            .entry(key.clone())
                            .or_insert_with(|| document_file(&root, Path::new(&key), ids))
                        {
                            DocumentFile::Readable {
                                hash,
                                ingest_key: true,
                                ..
                            } => *hash == stored_hash,
                            _ => continue,
                        }
                    }
                };
                if known_root || matches_hash {
                    evidence.inferred_roots.insert(old_root.to_owned());
                }
                candidates.push((id, old_root.to_owned(), key));
            }
        }
        for (id, old_root, key) in candidates {
            // A suffix of any depth is just a mapping. A snapshot
            // match or registered former root corroborates edited rows.
            if evidence.inferred_roots.contains(&old_root) {
                evidence.claims.entry(key).or_default().insert(id);
            }
        }
        Ok(evidence)
    }

    pub(in crate::commands) fn possible_move(&self, id: i64) -> bool {
        self.claims.values().any(|rows| rows.contains(&id))
    }

    pub(super) fn blocked_add(&self, target: &str) -> Option<i64> {
        self.claims.get(target)?.first().copied()
    }
}

struct Row {
    id: i64,
    path: String,
    hash: String,
    state: String,
}

#[derive(Serialize)]
pub struct RepairChange {
    pub id: i64,
    pub from: String,
    pub to: String,
    pub file_changed: bool,
}

#[derive(Serialize)]
pub struct RepairSkip {
    pub id: i64,
    pub from: String,
    pub reason: &'static str,
}

#[derive(Serialize)]
pub struct RepairReport {
    pub checkout: PathBuf,
    pub previous_root: Option<PathBuf>,
    pub inferred_roots: BTreeSet<PathBuf>,
    pub changes: Vec<RepairChange>,
    pub skipped: Vec<RepairSkip>,
    pub confirmation: Option<String>,
    pub applied: bool,
}

fn invalid(message: impl Into<String>) -> MemhubError {
    MemhubError::InvalidInput(message.into())
}

pub fn repair_paths(
    start: &Path,
    previous_root: Option<&Path>,
    confirm: Option<&str>,
    actor: &str,
) -> Result<RepairReport> {
    let root = db::discover_paths(start)?.repo_root;
    let paths = ProjectPaths::for_repo_root(&root.canonicalize()?);
    let binding = LocalDatabaseBinding::read(&paths)?;
    require_local_sidecars(&paths)?;
    let flags = OpenFlags::SQLITE_OPEN_NOFOLLOW
        | if confirm.is_some() {
            OpenFlags::SQLITE_OPEN_READ_WRITE
        } else {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        };
    let mut conn = Connection::open_with_flags(&paths.db_path, flags)?;
    binding.require_connection(&conn, &paths)?;
    let tx = conn.transaction_with_behavior(if confirm.is_some() {
        TransactionBehavior::Immediate
    } else {
        TransactionBehavior::Deferred
    })?;
    if db::ledger_schema(&tx)?.as_deref() != Some(db::latest_schema_version()) {
        return Err(invalid(
            "document repair requires the current database schema; run `memhub upgrade` first",
        ));
    }
    // SQLite may have materialized sidecars while opening this snapshot.
    let protected = protected_project_files(&paths)?;
    let mut report = plan(
        &tx,
        &root,
        paths.repo_root.clone(),
        previous_root,
        &protected,
        &binding.fingerprint,
    )?;
    if let Some(confirm) = confirm {
        if report.confirmation.as_deref() != Some(confirm) {
            return Err(invalid(
                "document repair preview is missing or stale; preview again without --confirm",
            ));
        }
        binding.require_connection(&tx, &paths)?;
        require_local_sidecars(&paths)?;
        for change in &report.changes {
            tx.execute(
                "UPDATE documents SET path = ?1 WHERE project_id = 1 AND id = ?2",
                params![change.to, change.id],
            )?;
            db::log_write(
                &tx,
                actor,
                "documents",
                Some(change.id),
                "update",
                &format!("doc repair-paths: {} -> {}", change.from, change.to),
            )?;
        }
        tx.commit()?;
        report.applied = true;
        report.confirmation = None;
    }
    Ok(report)
}

fn require_local_sidecars(paths: &ProjectPaths) -> Result<()> {
    // Do not allow SQLite to open a sidecar redirected onto a different file.
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut path = paths.db_path.as_os_str().to_os_string();
        path.push(suffix);
        let path = Path::new(&path);
        match fs::symlink_metadata(path) {
            Ok(meta)
                if meta.is_file()
                    && !is_link_or_reparse_point(&meta)
                    && fs::canonicalize(path)? == path
                    && file_info(path)?.links == 1 => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
            _ => {
                return Err(invalid(
                    "document repair requires direct, unshared SQLite sidecars",
                ));
            }
        }
    }
    Ok(())
}

fn plan(
    conn: &Connection,
    root: &Path,
    checkout: PathBuf,
    explicit_root: Option<&Path>,
    protected: &[FileIdentity],
    database_binding: &str,
) -> Result<RepairReport> {
    let explicit_root = explicit_root
        .map(|supplied| {
            if !supplied.is_absolute()
                || supplied
                    .components()
                    .any(|c| c == std::path::Component::ParentDir)
            {
                return Err(invalid(
                    "--previous-root must be an absolute directory path without `..`",
                ));
            }
            let previous = match supplied.canonicalize() {
                Ok(path) if path.is_dir() => path,
                Ok(_) => return Err(invalid("--previous-root is not a directory")),
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    db::normalize_checkout_alias(supplied, root, &checkout)
                        .unwrap_or_else(|| supplied.to_owned())
                }
                Err(err) => return Err(err.into()),
            };
            if same_path_spelling(&checkout, &previous)
                || identifies_directory(&previous, &checkout)
            {
                return Err(invalid(
                    "--previous-root must differ from the current checkout",
                ));
            }
            Ok(previous)
        })
        .transpose()?;
    let rows: Vec<Row> = conn.prepare(
        "SELECT id, path, content_hash,
                json_array(id, path, title, content_hash, byte_len, source, ingested_at, archived_at, archived_reason)
         FROM documents WHERE project_id = 1 ORDER BY id"
    )?.query_map([], |r| Ok(Row {
        id: r.get(0)?, path: r.get(1)?, hash: r.get(2)?, state: r.get(3)?,
    }))?.collect::<rusqlite::Result<_>>()?;
    let MoveEvidence {
        mut observed,
        inferred_roots,
        claims,
    } = MoveEvidence::inspect(conn, root, protected)?;
    let previous_root = explicit_root
        .clone()
        .or_else(|| (inferred_roots.len() == 1).then(|| inferred_roots.first().unwrap().clone()));
    let mut changes = Vec::new();
    let mut skipped = Vec::new();
    let mut evidence = Vec::new();
    if let Some(root) = &previous_root {
        let occupied: BTreeSet<_> = rows
            .iter()
            .filter_map(|row| {
                let path = Path::new(&row.path);
                relative_key(if path.is_absolute() {
                    native_suffix(path, &checkout)?
                } else {
                    path
                })
            })
            .collect();
        for row in &rows {
            let path = Path::new(&row.path);
            let Some(suffix) = native_suffix(path, root) else {
                continue;
            };
            let mut skip = |reason| {
                skipped.push(RepairSkip {
                    id: row.id,
                    from: row.path.clone(),
                    reason,
                })
            };
            if !missing_source(path) {
                skip("old path still exists or could not be verified missing");
                continue;
            }
            let Some(key) = relative_key(suffix) else {
                skip("old path does not have a safe portable suffix");
                continue;
            };
            if occupied.contains(&key)
                || claims
                    .get(&key)
                    .is_some_and(|ids| ids.iter().any(|&id| id != row.id))
            {
                skip("another document claims this checkout path");
                continue;
            }
            let file = observed
                .entry(key.clone())
                .or_insert_with(|| document_file(&checkout, Path::new(&key), protected));
            let DocumentFile::Readable {
                hash,
                ingest_key: true,
                ..
            } = &*file
            else {
                skip("checkout file is missing or is not a direct readable UTF-8 source");
                continue;
            };
            evidence.push((&row.state, serde_json::to_value(&*file)?));
            changes.push(RepairChange {
                id: row.id,
                from: row.path.clone(),
                to: key,
                file_changed: *hash != row.hash,
            });
        }
    }
    // Explicit spelling variants can map distinct SQL keys to the same
    // suffix (for example DOS and extended DOS). Do not pick either row.
    let mut destinations = BTreeMap::new();
    for change in &changes {
        *destinations.entry(change.to.clone()).or_insert(0) += 1;
    }
    changes.retain(|change| {
        if destinations[&change.to] == 1 {
            return true;
        }
        skipped.push(RepairSkip {
            id: change.id,
            from: change.from.clone(),
            reason: "another document claims this checkout path",
        });
        false
    });
    let confirmation = (!changes.is_empty())
        .then(|| {
            serde_json::to_vec(&(
                "doc-repair-paths-v1",
                &checkout,
                database_binding,
                &previous_root,
                explicit_root.is_some(),
                &changes,
                &evidence,
            ))
            .map(|bytes| sha256_hex(&bytes))
        })
        .transpose()?;
    Ok(RepairReport {
        checkout,
        previous_root,
        inferred_roots,
        changes,
        skipped,
        confirmation,
        applied: false,
    })
}
