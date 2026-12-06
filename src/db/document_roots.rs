//! One previous registered checkout, only while legacy document keys need it.

use std::path::{Component, Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::Result;
use crate::fs_identity::{native_suffix, same_path_spelling};

use super::migrations::DOCUMENT_FORMER_ROOT_MIGRATION;

/// Translate only prefixes whose identity can be verified from the current
/// checkout. A persisted path never supplies a filesystem lookup target.
fn checkout_aliases(current: &Path, canonical: &Path) -> Vec<(PathBuf, PathBuf)> {
    let mut aliases = Vec::new();
    let mut add = |trusted: &Path, physical: &Path| {
        if !same_path_spelling(trusted, physical) {
            for prefix in trusted.ancestors().filter(|p| p.is_absolute()) {
                if let Ok(resolved) = prefix.canonicalize()
                    && canonical.starts_with(&resolved)
                    && !same_path_spelling(prefix, &resolved)
                {
                    aliases.push((prefix.to_owned(), resolved));
                }
            }
        }
    };
    add(current, canonical);
    // MCP pins the canonical repo. The process may still have been launched
    // through an alias, including a junction or a substituted drive.
    if let Ok(cwd) = std::env::current_dir()
        && native_suffix(&cwd, canonical).is_none()
        && !same_path_spelling(&cwd, current)
        && let Ok(physical) = cwd.canonicalize()
        && physical.starts_with(canonical)
    {
        add(&cwd, &physical);
    }
    // getcwd on macOS can lose this spelling even when TMPDIR used /var.
    // Only verify the fixed system prefix of the trusted current checkout.
    #[cfg(target_os = "macos")]
    if canonical.starts_with("/private/var")
        && std::fs::canonicalize("/var").is_ok_and(|path| path == Path::new("/private/var"))
    {
        aliases.push((PathBuf::from("/var"), PathBuf::from("/private/var")));
    }
    aliases
}

/// A missing explicit root can still have a prefix we know through the
/// current checkout. Match the suffix lexically, as for a stored root.
pub(crate) fn normalize_checkout_alias(
    path: &Path,
    current: &Path,
    canonical: &Path,
) -> Option<PathBuf> {
    rebase_alias(path, &checkout_aliases(current, canonical))
}

fn rebase_alias(path: &Path, aliases: &[(PathBuf, PathBuf)]) -> Option<PathBuf> {
    aliases.iter().find_map(|(alias, physical)| {
        let mut rebased = physical.clone();
        for part in native_suffix(path, alias)?.components() {
            let Component::Normal(name) = part else {
                return None;
            };
            // A component of verbatim Windows input must not reparse
            // as a rooted path, stream, or multiple components.
            if name.to_str()?.contains(['\\', '/', ':']) {
                return None;
            }
            rebased.push(name);
        }
        Some(rebased)
    })
}

fn former_root(stored: &str, canonical: &Path, aliases: &[(PathBuf, PathBuf)]) -> Option<PathBuf> {
    let path = Path::new(stored);
    // Older opens stored lossy project paths. Do not use one as identity
    // evidence if it could have been converted from different native bytes.
    if stored.contains('\u{fffd}')
        || !path.is_absolute()
        || path.components().any(|c| c == Component::ParentDir)
    {
        return None;
    }
    let path = rebase_alias(path, aliases).unwrap_or_else(|| path.to_owned());
    (!same_path_spelling(&path, canonical)).then_some(path)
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
        let aliases = checkout_aliases(root, &canonical_root);
        let former: Vec<_> = [
            (previous.as_str() != root_text).then_some(previous.as_str()),
            retained_before.as_deref(),
        ]
        .into_iter()
        .flatten()
        .filter_map(|value| former_root(value, &canonical_root, &aliases))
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
pub(crate) fn former_document_roots(
    conn: &Connection,
    current: &Path,
    canonical: &Path,
) -> Result<Vec<PathBuf>> {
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
    let aliases = checkout_aliases(current, canonical);
    Ok([registered, saved]
        .into_iter()
        .flatten()
        .filter_map(|path| former_root(&path, canonical, &aliases))
        .collect())
}
