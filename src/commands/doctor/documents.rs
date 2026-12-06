use std::path::Path;

use crate::Result;
use crate::commands::doc::{
    MoveEvidence,
    path::{DocumentFile, document_file, protected_project_files, relative_key},
};
use crate::db;

use super::{Check, Group, Status};

pub(super) fn check_sources(ctx: &db::ProjectContext) -> Result<Check> {
    let root = ctx.paths.repo_root.canonicalize()?;
    let protected = protected_project_files(&ctx.paths)?;
    let mut stmt = ctx
        .conn
        .prepare("SELECT id, path FROM documents WHERE project_id = 1 AND archived_at IS NULL")?;
    let (mut portable, mut absolute, mut other, mut unavailable, mut relocatable) = (0, 0, 0, 0, 0);
    let mut moves = None;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let key: String = row.get(1)?;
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
            if matches!(file, DocumentFile::Missing) && path.is_absolute() {
                if moves.is_none() {
                    moves = Some(MoveEvidence::inspect(
                        &ctx.conn,
                        &ctx.paths.repo_root,
                        &protected,
                    )?);
                }
                let id = row.get(0)?;
                if moves.as_ref().is_some_and(|moves| moves.possible_move(id)) {
                    relocatable += 1;
                }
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
