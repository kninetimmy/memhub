//! One previous registered checkout, only while legacy document keys need it.

use std::path::{Component, Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::Result;
use crate::fs_identity::{identifies_directory, native_suffix, same_path_spelling};

use super::migrations::DOCUMENT_FORMER_ROOT_MIGRATION;

fn former_root(stored: &str, current: &Path) -> Option<PathBuf> {
    let path = Path::new(stored);
    // Older opens stored lossy project paths. Do not use one as identity
    // evidence if it could have been converted from different native bytes.
    // Do not rebase this evidence through a redirect to a different tree.
    (!stored.contains('\u{fffd}')
        && path.is_absolute()
        && !path.components().any(|c| c == Component::ParentDir)
        && !same_path_spelling(path, current)
        && !identifies_directory(path, current))
    .then(|| path.to_owned())
}

pub(super) fn upsert_repo_project(conn: &mut Connection, root: &Path) -> Result<()> {
    let root_text = root.to_string_lossy();
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let recorded = tx
        .query_row(
            "SELECT root_path, former_document_root FROM projects WHERE id = 1",
            [],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()?;
    let mut retained = None;
    if let Some((previous, retained_before)) = &recorded
        && (previous.as_str() != root_text || retained_before.is_some())
    {
        let canonical_root = root.canonicalize()?;
        let former: Vec<_> = [
            (previous.as_str() != root_text).then_some(previous.as_str()),
            retained_before.as_deref(),
        ]
        .into_iter()
        .flatten()
        .filter_map(|value| former_root(value, &canonical_root))
        .collect();
        if !former.is_empty() {
            let mut needed = vec![false; former.len()];
            let mut stmt = tx.prepare("SELECT path FROM documents WHERE project_id = 1")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let path: String = row.get(0)?;
                for (index, candidate) in former.iter().enumerate() {
                    needed[index] |= native_suffix(Path::new(&path), candidate)
                        .is_some_and(|suffix| !suffix.as_os_str().is_empty());
                }
                if needed[0] {
                    break;
                }
            }
            retained = former.iter().zip(needed).find_map(|(path, needed)| {
                needed.then(|| path.to_str()).flatten().map(str::to_owned)
            });
        }
    }
    super::upsert_project(&tx, root)?;
    if recorded.and_then(|(_, saved)| saved) != retained {
        tx.execute(
            "UPDATE projects SET former_document_root = ?1 WHERE id = 1",
            params![retained],
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// A read-only scan may see the old `root_path` before any maintained open,
/// and can also run against supported schemas older than the saved hint.
pub(crate) fn former_document_roots(conn: &Connection, current: &Path) -> Result<Vec<PathBuf>> {
    let registered: Option<String> = conn
        .query_row("SELECT root_path FROM projects WHERE id = 1", [], |r| {
            r.get(0)
        })
        .optional()?;
    let has_hint: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE version = ?1)",
        [DOCUMENT_FORMER_ROOT_MIGRATION],
        |row| row.get(0),
    )?;
    let saved = if has_hint {
        conn.query_row(
            "SELECT former_document_root FROM projects WHERE id = 1",
            [],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten()
    } else {
        None
    };
    Ok([registered, saved]
        .into_iter()
        .flatten()
        .filter_map(|path| former_root(&path, current))
        .collect())
}
