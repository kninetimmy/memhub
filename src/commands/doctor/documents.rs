use std::path::Path;

use crate::Result;
use crate::commands::doc::{
    path::{DocumentFile, document_file, protected_project_files, relative_key},
    possible_move,
};
use crate::db;

use super::{Check, Group, Status};

pub(super) fn check_sources(ctx: &db::ProjectContext) -> Result<Check> {
    let root = ctx.paths.repo_root.canonicalize()?;
    let protected = protected_project_files(&ctx.paths)?;
    let mut stmt = ctx
        .conn
        .prepare("SELECT path FROM documents WHERE project_id = 1 AND archived_at IS NULL")?;
    let (mut portable, mut absolute, mut other, mut unavailable, mut relocatable) = (0, 0, 0, 0, 0);
    for row in stmt.query_map([], |row| row.get::<_, String>(0))? {
        let key = row?;
        let path = Path::new(&key);
        if path.is_absolute() {
            absolute += 1;
        } else if relative_key(path).as_deref() == Some(&key) {
            portable += 1;
        } else {
            other += 1;
        }
        let file = document_file(&root, path, &protected);
        if !matches!(file, DocumentFile::Readable { .. }) {
            unavailable += 1;
            if matches!(file, DocumentFile::Missing) && possible_move(&root, path, &protected) {
                relocatable += 1;
            }
        }
    }
    let other_count = if other == 0 {
        String::new()
    } else {
        format!(", {other} nonportable keys")
    };
    let mut check = Check::new(
        "document_sources",
        Group::Project,
        if unavailable == 0 && other == 0 {
            Status::Ok
        } else {
            Status::Warn
        },
        format!(
            "{portable} checkout-relative, {absolute} absolute{other_count}; {unavailable} unavailable ({relocatable} possible relocations)"
        ),
    );
    if relocatable != 0 {
        check = check.with_detail("Preview possible path repairs with `memhub doc repair-paths`.");
    }
    Ok(check)
}
