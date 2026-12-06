//! `memhub doc` command surface: ingest external reference documents
//! into the per-repo store, RAG-searchable through the same hybrid
//! recall path as facts/decisions/tasks.
//!
//! Documents are deliberately OPT-IN to recall — `doc_chunk` is never in
//! the default source-type set. They are user-initiated reference
//! material (a design spec, an API contract), not durable project
//! knowledge and not an agent claim, so ingestion writes directly with
//! `source = 'user'` and no review gate.
//!
//! Trigger invariant: a foreign-key cascade delete of `doc_chunks` fires
//! `doc_chunks_delete_embeddings` / `doc_chunks_fts_ad` for every cascaded
//! row, even with `recursive_triggers` OFF (see `db::open_project`); a
//! test below pins that. Every code path that drops a document's chunks
//! still deletes the `doc_chunks` rows EXPLICITLY first and only then
//! touches the parent `documents` row, so the cleanup does not depend on
//! the cascade. The `ON DELETE CASCADE` FK stays as a row-integrity
//! backstop.

use std::fs;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::Result;
use crate::config::PathMatcher;
use crate::db;
use crate::fs_identity::native_suffix;
use crate::models::{DocChunk, Document};
use crate::retrieval::util::sha256_hex;

pub(super) mod path;
mod relocation;
pub(super) use relocation::{LEGACY_MOVE_HINT, MoveEvidence};
pub use relocation::{RepairReport, repair_paths};

/// Largest chunk body (in chars) before a section is soft-split on
/// paragraph boundaries. Generous enough that well-structured docs chunk
/// at their natural section headings; the split only guards against a
/// pathologically long heading-free section.
const MAX_CHUNK_CHARS: usize = 2000;

#[derive(Debug, PartialEq, Eq)]
pub enum IngestStatus {
    Created,
    Updated,
    Unchanged,
}

#[derive(Debug)]
pub struct DocAddOutcome {
    pub doc_id: i64,
    pub title: String,
    pub path: String,
    pub chunk_count: usize,
    pub status: IngestStatus,
    /// True when this call flipped `[retrieval] include_docs_in_default`
    /// on for the repo (first successful repo doc add; always false for
    /// `add_global`). The CLI surfaces a one-line notice so the behavior
    /// change is visible, not silent.
    pub enabled_default_recall: bool,
    /// True only for `add_global` when this call created
    /// `~/.memhub/global.sqlite` (first global write on the machine).
    /// Always false for the repo path.
    pub store_created: bool,
}

struct PreparedDoc {
    content: String,
    path_str: String,
    byte_len: i64,
    content_hash: String,
    resolved_title: String,
}

fn prepare_doc(file: &Path, title: Option<&str>) -> Result<PreparedDoc> {
    let content = fs::read_to_string(file).map_err(|e| {
        crate::MemhubError::InvalidInput(format!("cannot read {}: {e}", file.display()))
    })?;
    let canonical = file.canonicalize()?;
    let path_str = utf8_absolute_key(&canonical)?;
    Ok(prepare_snapshot(content, &canonical, path_str, title))
}

fn utf8_absolute_key(path: &Path) -> Result<String> {
    path.to_str().map(str::to_owned).ok_or_else(|| {
        crate::MemhubError::InvalidInput("an absolute document key requires a UTF-8 path".into())
    })
}

fn prepare_snapshot(
    content: String,
    canonical: &Path,
    path_str: String,
    title: Option<&str>,
) -> PreparedDoc {
    let byte_len = content.len() as i64;
    let content_hash = sha256_hex(content.as_bytes());
    let resolved_title = title
        .map(str::to_string)
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| derive_title(&content, canonical));
    PreparedDoc {
        content,
        path_str,
        byte_len,
        content_hash,
        resolved_title,
    }
}

struct IngestResult {
    doc_id: i64,
    status: IngestStatus,
    chunk_count: usize,
    /// `documents` table was empty before this ingest. Connection-agnostic,
    /// so in the global DB this is the store's own emptiness (true once,
    /// for whichever repo happens to add the very first global doc on the
    /// machine), NOT "first global doc for this repo". `add` (repo-scoped)
    /// uses it as its config-flip trigger, since there the `documents`
    /// table it queries genuinely is scoped to the calling repo. `add_global`
    /// must NOT use it for that purpose: it makes no config flip at all, and
    /// relies on the calling repo's `[retrieval] include_docs_in_default`
    /// alone to decide whether a global doc joins default recall.
    was_first_doc: bool,
}

/// Connection-agnostic ingest core. Operates entirely on `tx`, so the
/// caller chooses repo vs. global DB. Does NOT commit — the caller
/// commits and then applies its target-specific config flip / sync.
fn ingest_in_tx(
    tx: &Transaction<'_>,
    doc: &PreparedDoc,
    actor: &str,
    mode: crate::config::RetrievalMode,
    selected: Option<i64>,
) -> Result<IngestResult> {
    let was_first_doc: bool = tx.query_row(
        "SELECT COUNT(*) FROM documents WHERE project_id = 1",
        [],
        |r| r.get::<_, i64>(0),
    )? == 0;

    let (filter, key): (_, &dyn rusqlite::ToSql) = match &selected {
        Some(id) => ("id", id),
        None => ("path", &doc.path_str),
    };
    let existing: Option<(i64, String, bool)> = tx
        .query_row(
            &format!(
                "SELECT id, content_hash, archived_at IS NOT NULL
             FROM documents WHERE project_id = 1 AND {filter} = ?1"
            ),
            [key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;

    let (doc_id, status) = match existing {
        Some((id, _, true)) => {
            return Err(crate::MemhubError::InvalidInput(format!(
                "document #{id} is archived; run `memhub doc unarchive {id}` before re-ingesting it"
            )));
        }
        Some((id, old_hash, false)) if old_hash == doc.content_hash => {
            let chunk_count: i64 = tx.query_row(
                "SELECT COUNT(*) FROM doc_chunks WHERE doc_id = ?1",
                params![id],
                |r| r.get(0),
            )?;
            return Ok(IngestResult {
                doc_id: id,
                status: IngestStatus::Unchanged,
                chunk_count: chunk_count.max(0) as usize,
                was_first_doc,
            });
        }
        Some((id, _, false)) => {
            // Explicit chunk delete first so the AFTER-DELETE triggers
            // clear embeddings + FTS without relying on the FK cascade.
            tx.execute("DELETE FROM doc_chunks WHERE doc_id = ?1", params![id])?;
            tx.execute(
                "UPDATE documents
                 SET title = ?1, content_hash = ?2, byte_len = ?3,
                     ingested_at = CURRENT_TIMESTAMP
                 WHERE id = ?4",
                params![doc.resolved_title, doc.content_hash, doc.byte_len, id],
            )?;
            (id, IngestStatus::Updated)
        }
        None if selected.is_some() => {
            return Err(crate::MemhubError::InvalidInput(
                "reviewed document no longer exists".into(),
            ));
        }
        None => {
            tx.execute(
                "INSERT INTO documents(project_id, path, title, content_hash, byte_len, source)
                 VALUES (1, ?1, ?2, ?3, ?4, 'user')",
                params![
                    doc.path_str,
                    doc.resolved_title,
                    doc.content_hash,
                    doc.byte_len
                ],
            )?;
            (tx.last_insert_rowid(), IngestStatus::Created)
        }
    };

    let chunks = chunk_markdown(&doc.content);
    insert_chunks(tx, doc_id, &chunks, mode)?;

    db::log_write(
        tx,
        actor,
        "documents",
        Some(doc_id),
        if status == IngestStatus::Created {
            "insert"
        } else {
            "update"
        },
        &format!("doc add: {} ({} chunks)", doc.path_str, chunks.len()),
    )?;

    Ok(IngestResult {
        doc_id,
        status,
        chunk_count: chunks.len(),
        was_first_doc,
    })
}

/// The caller validated the recorded path and exact row in this transaction.
pub(super) fn reingest_in_tx(
    tx: &Transaction<'_>,
    id: i64,
    path: String,
    title: String,
    content: String,
    actor: &str,
    mode: crate::config::RetrievalMode,
) -> Result<()> {
    let doc = PreparedDoc {
        byte_len: content.len() as i64,
        content_hash: sha256_hex(content.as_bytes()),
        content,
        path_str: path,
        resolved_title: title,
    };
    ingest_in_tx(tx, &doc, actor, mode, Some(id))?;
    Ok(())
}

/// Ingest (or re-ingest) a markdown file into this repo's store.
/// Before archiving, unchanged content (same SHA-256) was a no-op and changed
/// content replaced every chunk on any stored path. Unarchived paths still
/// work that way; archived paths refuse until `memhub doc unarchive`.
pub fn add(start: &Path, file: &Path, title: Option<&str>, actor: &str) -> Result<DocAddOutcome> {
    let file = start.join(file);
    let canonical = file.canonicalize().map_err(|e| {
        crate::MemhubError::InvalidInput(format!("cannot resolve {}: {e}", file.display()))
    })?;
    let content = fs::read_to_string(&canonical).map_err(|e| {
        crate::MemhubError::InvalidInput(format!("cannot read {}: {e}", file.display()))
    })?;
    ingest_repo(
        db::open_project(start)?,
        &canonical,
        content,
        title,
        actor,
        None,
    )
}

/// MCP's policy authorized these bytes, not other potential checkout witnesses.
pub(crate) fn add_confined(
    ctx: db::ProjectContext,
    canonical: &Path,
    title: Option<&str>,
    actor: &str,
    deny: &PathMatcher,
) -> Result<DocAddOutcome> {
    let content = fs::read_to_string(canonical).map_err(|e| {
        crate::MemhubError::InvalidInput(format!("cannot read {}: {e}", canonical.display()))
    })?;
    ingest_repo(ctx, canonical, content, title, actor, Some(deny))
}

fn ingest_repo(
    mut ctx: db::ProjectContext,
    canonical: &Path,
    content: String,
    title: Option<&str>,
    actor: &str,
    confined: Option<&PathMatcher>,
) -> Result<DocAddOutcome> {
    let root = ctx.paths.repo_root.canonicalize()?;
    let portable = path::repo_key(&root, canonical);
    let mode = ctx.config.retrieval.mode;
    let tx = ctx.conn.transaction()?;
    let exact = find_doc_path(&tx, [portable.as_deref(), canonical.to_str()])?;
    let (selected, stored_key) = if let Some((id, key)) = exact {
        // An existing absolute key still identifies the same row. A normal
        // refresh does not change it, even if the file is inside the repo.
        (Some(id), key)
    } else if let Some(key) = portable {
        let moves = match confined {
            Some(deny) => MoveEvidence::inspect_authorized(
                &tx,
                &ctx.paths.repo_root,
                &key,
                &sha256_hex(content.as_bytes()),
                deny,
                &ctx.config.doc.allowed_dirs,
            )?,
            None => MoveEvidence::inspect(&tx, &ctx.paths.repo_root, &[])?,
        };
        if let Some(id) = moves.blocked_add(&key) {
            return Err(crate::MemhubError::InvalidInput(format!(
                "document #{id}: {LEGACY_MOVE_HINT}"
            )));
        }
        (None, key)
    } else if canonical.starts_with(&root) {
        return Err(crate::MemhubError::InvalidInput(
            "document path is not portable".into(),
        ));
    } else {
        (None, utf8_absolute_key(canonical)?)
    };
    let doc = prepare_snapshot(content, canonical, stored_key, title);
    let r = ingest_in_tx(&tx, &doc, actor, mode, selected)?;
    tx.commit()?;

    let enabled_default_recall = r.was_first_doc && maybe_enable_default_doc_recall(&mut ctx)?;

    Ok(DocAddOutcome {
        doc_id: r.doc_id,
        title: doc.resolved_title,
        path: doc.path_str,
        chunk_count: r.chunk_count,
        status: r.status,
        enabled_default_recall,
        store_created: false,
    })
}

/// Ingest a markdown file into the machine-global store (M9). A
/// global doc is a broadly-applicable guide visible to every repo
/// that has opted in. Requires `memhub global enable` in this repo.
/// Whether a global doc joins this repo's default recall is governed
/// only by the repo's `[retrieval] include_docs_in_default`; this path
/// never touches the config.
pub fn add_global(
    start: &Path,
    file: &Path,
    title: Option<&str>,
    actor: &str,
) -> Result<DocAddOutcome> {
    let doc = prepare_doc(file, title)?;

    let repo = db::open_project(start)?;
    crate::commands::global::ensure_enabled(&repo.config)?;
    let mode = repo.config.retrieval.mode;
    let store_created = !db::global_store_exists()?;

    let mut g = db::open_global()?;
    let tx = g.conn.transaction()?;
    let r = ingest_in_tx(&tx, &doc, actor, mode, None)?;
    tx.commit()?;

    Ok(DocAddOutcome {
        doc_id: r.doc_id,
        title: doc.resolved_title,
        path: doc.path_str,
        chunk_count: r.chunk_count,
        status: r.status,
        enabled_default_recall: false,
        store_created,
    })
}

/// Flip `[retrieval] include_docs_in_default` on (decision 90). Only
/// called when `was_first_doc` held — i.e. the documents table was
/// empty before this ingest — so the user-pointed write that
/// establishes the very first doc also wires up retrieval, while a
/// later `false` set by the user is never silently re-flipped by a
/// re-add or a second doc. Returns whether it changed the config.
fn maybe_enable_default_doc_recall(ctx: &mut db::ProjectContext) -> Result<bool> {
    if ctx.config.retrieval.include_docs_in_default {
        return Ok(false);
    }
    ctx.config.retrieval.include_docs_in_default = true;
    ctx.config.save(&ctx.paths.config_path)?;
    Ok(true)
}

fn insert_chunks(
    tx: &Transaction<'_>,
    doc_id: i64,
    chunks: &[(String, String)],
    mode: crate::config::RetrievalMode,
) -> Result<()> {
    // Insert every chunk row first, collecting (chunk_id, embed_text) pairs,
    // then hand the whole batch to eager_embed_batch_in_tx so the embedding
    // model runs once for the document instead of once per chunk (issue
    // #66) — same pattern as index::rebuild's per-source-type batching.
    let mut embed_rows: Vec<(i64, String)> = Vec::with_capacity(chunks.len());
    for (ord, (heading_path, body)) in chunks.iter().enumerate() {
        tx.execute(
            "INSERT INTO doc_chunks(project_id, doc_id, ord, heading_path, body)
             VALUES (1, ?1, ?2, ?3, ?4)",
            params![doc_id, ord as i64, heading_path, body],
        )?;
        let chunk_id = tx.last_insert_rowid();
        embed_rows.push((
            chunk_id,
            crate::retrieval::doc_chunk_embed_text(heading_path, body),
        ));
    }
    crate::retrieval::eager_embed_batch_in_tx(
        tx,
        mode,
        crate::retrieval::SourceType::DocChunk,
        embed_rows,
    )
}

fn list_in_conn(conn: &Connection) -> Result<Vec<Document>> {
    let mut stmt = conn.prepare(
        "SELECT d.id, d.path, d.title, d.content_hash, d.byte_len, d.source,
                d.ingested_at,
                (SELECT COUNT(*) FROM doc_chunks c WHERE c.doc_id = d.id) AS chunk_count,
                d.archived_at, d.archived_reason
         FROM documents d
         ORDER BY d.ingested_at DESC, d.id DESC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(Document {
            id: r.get(0)?,
            path: r.get(1)?,
            title: r.get(2)?,
            content_hash: r.get(3)?,
            byte_len: r.get(4)?,
            source: r.get(5)?,
            ingested_at: r.get(6)?,
            chunk_count: r.get(7)?,
            archived_at: r.get(8)?,
            archived_reason: r.get(9)?,
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

pub fn list(start: &Path) -> Result<Vec<Document>> {
    let ctx = db::open_project(start)?;
    list_in_conn(&ctx.conn)
}

/// List documents in the machine-global store (M9). Requires this repo
/// to have opted in (`memhub global enable`), mirroring the gate on
/// `doc add --global`. Returns empty when the store does not yet exist
/// — a read never creates it, nor migrates it: a store at another schema
/// than this binary's is refused (see `read_global`).
pub fn list_global(start: &Path) -> Result<Vec<Document>> {
    match read_global(start)? {
        Some(g) => list_in_conn(&g.conn),
        None => Ok(Vec::new()),
    }
}

/// The opt-in gate plus a non-migrating open shared by the global doc
/// reads: `Err` when the store's schema differs from this binary's.
fn read_global(start: &Path) -> Result<Option<db::ProjectContext>> {
    let repo = db::open_project(start)?;
    crate::commands::global::ensure_enabled(&repo.config)?;
    let Some(g) = db::open_global_unmigrated()? else {
        return Ok(None);
    };
    match db::global_schema_mismatch(&g) {
        Some(msg) => Err(crate::MemhubError::InvalidInput(msg)),
        None => Ok(Some(g)),
    }
}

fn find_doc_path<const N: usize>(
    conn: &Connection,
    keys: [Option<&str>; N],
) -> Result<Option<(i64, String)>> {
    let placeholders = ["?"; N].join(", ");
    let mut stmt = conn.prepare(&format!(
        "SELECT id, path FROM documents WHERE project_id = 1 AND path IN ({placeholders})"
    ))?;
    let mut rows = stmt.query(rusqlite::params_from_iter(keys))?;
    let result = rows
        .next()?
        .map(|r| Ok::<_, rusqlite::Error>((r.get(0)?, r.get(1)?)))
        .transpose()?;
    if rows.next()?.is_some() {
        return Err(crate::MemhubError::InvalidInput(
            "multiple documents match the path; inspect `memhub doc ls` and use an ID".into(),
        ));
    }
    Ok(result)
}

/// Resolve an ID first, then a path from the caller's directory. An exact
/// absolute key also identifies a snapshot whose source is no longer present.
pub(super) fn resolve_doc_id(
    conn: &Connection,
    start: &Path,
    root: Option<&Path>,
    ident: &str,
) -> Result<Option<i64>> {
    if let Ok(id) = ident.parse::<i64>() {
        let found: Option<i64> = conn
            .query_row("SELECT id FROM documents WHERE id = ?1", params![id], |r| {
                r.get(0)
            })
            .optional()?;
        if found.is_some() {
            return Ok(found);
        }
    }
    let argument = Path::new(ident);
    let canonical_root = root.map(fs::canonicalize).transpose()?;
    let Some(location) =
        path::lookup_location(start, root.zip(canonical_root.as_deref()), argument)?
    else {
        return Ok(None);
    };
    let key =
        |location: &Path| path::relative_key(native_suffix(location, canonical_root.as_deref()?)?);
    let portable = key(&location);
    // Only use canonicalization as alternate spelling for a direct source,
    // never as a fallback that follows a redirect to a different document.
    let direct = path::direct_path(&location)
        .then(|| location.canonicalize().ok())
        .flatten()
        .filter(|_| path::direct_path(&location));
    let direct_portable = direct.as_deref().and_then(key);
    #[cfg(windows)]
    let alternate = path::alternate_windows_spelling(&location);
    #[cfg(not(windows))]
    let alternate: Option<String> = None;
    Ok(find_doc_path(
        conn,
        [
            argument.is_absolute().then_some(ident),
            location.to_str(),
            alternate.as_deref(),
            portable.as_deref(),
            direct.as_deref().and_then(Path::to_str),
            direct_portable.as_deref(),
        ],
    )?
    .map(|(id, _)| id))
}

/// Resolve + delete a document and its chunks/embeddings within `tx`.
/// Connection-agnostic so the caller picks repo vs. global DB. Returns
/// false (leaving `tx` to roll back) when nothing matched `ident`.
fn remove_in_tx(
    tx: &Transaction<'_>,
    start: &Path,
    root: Option<&Path>,
    ident: &str,
    actor: &str,
) -> Result<bool> {
    let Some(doc_id) = resolve_doc_id(tx, start, root, ident)? else {
        return Ok(false);
    };
    // Explicit chunk delete first so embeddings + FTS are cleaned without
    // relying on the FK cascade; then the parent row.
    tx.execute("DELETE FROM doc_chunks WHERE doc_id = ?1", params![doc_id])?;
    tx.execute("DELETE FROM documents WHERE id = ?1", params![doc_id])?;
    db::log_write(
        tx,
        actor,
        "documents",
        Some(doc_id),
        "delete",
        &format!("doc rm: {ident}"),
    )?;
    Ok(true)
}

/// Remove a document and all its chunks/embeddings. Returns false when
/// no document matched `ident`.
pub fn remove(start: &Path, ident: &str, actor: &str) -> Result<bool> {
    let mut ctx = db::open_project(start)?;
    let tx = ctx.conn.transaction()?;
    if !remove_in_tx(&tx, start, Some(&ctx.paths.repo_root), ident, actor)? {
        return Ok(false);
    }
    tx.commit()?;
    Ok(true)
}

/// Remove a document from the machine-global store (M9). Requires this
/// repo opted in, mirroring `doc add --global`. Returns false when the
/// store does not exist or nothing matched `ident`. No markdown sync —
/// the global store has no rendered view.
pub fn remove_global(start: &Path, ident: &str, actor: &str) -> Result<bool> {
    let repo = db::open_project(start)?;
    crate::commands::global::ensure_enabled(&repo.config)?;
    let Some(mut g) = db::open_global_if_exists()? else {
        return Ok(false);
    };
    let tx = g.conn.transaction()?;
    if !remove_in_tx(&tx, start, None, ident, actor)? {
        return Ok(false);
    }
    tx.commit()?;
    Ok(true)
}

fn show_in_conn(
    conn: &Connection,
    start: &Path,
    root: Option<&Path>,
    ident: &str,
) -> Result<Option<(Document, Vec<DocChunk>)>> {
    let Some(id) = resolve_doc_id(conn, start, root, ident)? else {
        return Ok(None);
    };
    let Some(doc) = list_in_conn(conn)?.into_iter().find(|d| d.id == id) else {
        return Ok(None);
    };

    let mut stmt = conn.prepare(
        "SELECT id, doc_id, ord, heading_path, body, created_at
         FROM doc_chunks WHERE doc_id = ?1 ORDER BY ord",
    )?;
    let chunks = stmt
        .query_map(params![doc.id], |r| {
            Ok(DocChunk {
                id: r.get(0)?,
                doc_id: r.get(1)?,
                ord: r.get(2)?,
                heading_path: r.get(3)?,
                body: r.get(4)?,
                created_at: r.get(5)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(Some((doc, chunks)))
}

pub fn show(start: &Path, ident: &str) -> Result<Option<(Document, Vec<DocChunk>)>> {
    let ctx = db::open_project(start)?;
    show_in_conn(&ctx.conn, start, Some(&ctx.paths.repo_root), ident)
}

/// Show a document from the machine-global store (M9). Requires this
/// repo opted in, mirroring `doc add --global`. Returns None when the
/// store does not exist or nothing matched `ident`; never migrates it.
pub fn show_global(start: &Path, ident: &str) -> Result<Option<(Document, Vec<DocChunk>)>> {
    match read_global(start)? {
        Some(g) => show_in_conn(&g.conn, start, None, ident),
        None => Ok(None),
    }
}

/// Count of ingested documents (for `status`).
pub fn count(start: &Path) -> Result<i64> {
    let ctx = db::open_project(start)?;
    let n: i64 = ctx
        .conn
        .query_row("SELECT COUNT(*) FROM documents", [], |r| r.get(0))?;
    Ok(n)
}

fn derive_title(content: &str, path: &Path) -> String {
    for (heading_path, _) in chunk_markdown(content) {
        if !heading_path.trim().is_empty() {
            // First heading's leaf is the most document-like title.
            return heading_path
                .rsplit(" > ")
                .next()
                .unwrap_or(&heading_path)
                .to_string();
        }
    }
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "untitled".to_string())
}

/// Split markdown into retrievable chunks.
///
/// One chunk per ATX heading section; the heading line is kept in the
/// body so the chunk is self-describing, and `heading_path` carries the
/// ancestor breadcrumb (e.g. `Components > Buttons`). Content before the
/// first heading (including YAML front matter) becomes a leading chunk
/// with an empty `heading_path`. Fenced code blocks (``` or ~~~) are
/// never split: a `#` inside a fence is body text, not a heading, and a
/// soft-split for over-long sections only breaks on blank lines outside
/// a fence.
///
/// Returns `(heading_path, body)` pairs in document order.
pub fn chunk_markdown(content: &str) -> Vec<(String, String)> {
    let mut sections: Vec<(String, Vec<String>)> = Vec::new();
    let mut stack: Vec<(usize, String)> = Vec::new();
    let mut current_path = String::new();
    let mut current_body: Vec<String> = Vec::new();
    let mut fence: Option<String> = None;

    let flush = |path: &str, body: &Vec<String>, out: &mut Vec<(String, Vec<String>)>| {
        if body.iter().any(|l| !l.trim().is_empty()) {
            out.push((path.to_string(), body.clone()));
        }
    };

    for line in content.lines() {
        let trimmed = line.trim_start();
        if let Some(open) = fence.clone() {
            current_body.push(line.to_string());
            if is_fence_token(trimmed, Some(&open)) {
                fence = None;
            }
            continue;
        }
        if is_fence_token(trimmed, None) {
            fence = Some(fence_marker(trimmed));
            current_body.push(line.to_string());
            continue;
        }
        if let Some((level, text)) = parse_heading(trimmed) {
            flush(&current_path, &current_body, &mut sections);
            current_body = vec![line.to_string()];
            while stack.last().is_some_and(|(l, _)| *l >= level) {
                stack.pop();
            }
            stack.push((level, text));
            current_path = stack
                .iter()
                .map(|(_, t)| t.as_str())
                .collect::<Vec<_>>()
                .join(" > ");
        } else {
            current_body.push(line.to_string());
        }
    }
    flush(&current_path, &current_body, &mut sections);

    let mut out = Vec::new();
    for (path, body_lines) in sections {
        let body = body_lines.join("\n");
        let trimmed_body = body.trim();
        if trimmed_body.is_empty() {
            continue;
        }
        if body.chars().count() <= MAX_CHUNK_CHARS {
            out.push((path, trimmed_body.to_string()));
        } else {
            for piece in soft_split(&body) {
                out.push((path.clone(), piece));
            }
        }
    }
    out
}

/// Greedily pack paragraphs (blank-line separated, never breaking inside
/// a fence) into pieces of at most `MAX_CHUNK_CHARS`.
fn soft_split(body: &str) -> Vec<String> {
    let mut blocks: Vec<String> = Vec::new();
    let mut cur: Vec<String> = Vec::new();
    let mut fence: Option<String> = None;
    for line in body.lines() {
        let trimmed = line.trim_start();
        if let Some(open) = fence.clone() {
            cur.push(line.to_string());
            if is_fence_token(trimmed, Some(&open)) {
                fence = None;
            }
            continue;
        }
        if is_fence_token(trimmed, None) {
            fence = Some(fence_marker(trimmed));
            cur.push(line.to_string());
            continue;
        }
        if line.trim().is_empty() {
            if !cur.is_empty() {
                blocks.push(std::mem::take(&mut cur).join("\n"));
            }
        } else {
            cur.push(line.to_string());
        }
    }
    if !cur.is_empty() {
        blocks.push(cur.join("\n"));
    }

    let mut pieces: Vec<String> = Vec::new();
    let mut acc = String::new();
    for block in blocks {
        let candidate_len = acc.chars().count() + block.chars().count() + 2;
        if !acc.is_empty() && candidate_len > MAX_CHUNK_CHARS {
            pieces.push(std::mem::take(&mut acc));
        }
        if !acc.is_empty() {
            acc.push_str("\n\n");
        }
        acc.push_str(&block);
    }
    if !acc.trim().is_empty() {
        pieces.push(acc);
    }
    pieces
}

pub(crate) fn parse_heading(trimmed: &str) -> Option<(usize, String)> {
    if !trimmed.starts_with('#') {
        return None;
    }
    let level = trimmed.chars().take_while(|c| *c == '#').count();
    if level == 0 || level > 6 {
        return None;
    }
    let rest = &trimmed[level..];
    // ATX requires a space after the hashes ("#foo" is not a heading).
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let text = rest.trim().trim_end_matches('#').trim();
    if text.is_empty() {
        return None;
    }
    Some((level, text.to_string()))
}

/// A fence token is 3+ backticks or 3+ tildes at the start of a
/// (trimmed) line. When `open` is set, only the matching marker family
/// closes the fence.
fn is_fence_token(trimmed: &str, open: Option<&str>) -> bool {
    let matches = |ch: char| trimmed.chars().take_while(|c| *c == ch).count() >= 3;
    match open {
        Some(marker) => {
            let ch = marker.chars().next().unwrap_or('`');
            matches(ch)
        }
        None => matches('`') || matches('~'),
    }
}

fn fence_marker(trimmed: &str) -> String {
    if trimmed.starts_with('~') {
        "~~~"
    } else {
        "```"
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::init;
    use tempfile::tempdir;

    #[test]
    fn chunker_splits_on_headings_with_breadcrumb() {
        let md =
            "# Top\n\nintro\n\n## Alpha\n\nbody a\n\n### Nested\n\ndeep\n\n## Beta\n\nbody b\n";
        let chunks = chunk_markdown(md);
        let paths: Vec<&str> = chunks.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            paths,
            vec!["Top", "Top > Alpha", "Top > Alpha > Nested", "Top > Beta"]
        );
        assert!(chunks[1].1.contains("body a"));
    }

    #[test]
    fn chunker_does_not_split_inside_fences() {
        let md = "## Code\n\n```yaml\n# this is not a heading\nkey: value\n```\n\nafter\n";
        let chunks = chunk_markdown(md);
        assert_eq!(chunks.len(), 1, "fenced # must not start a new chunk");
        assert!(chunks[0].1.contains("# this is not a heading"));
        assert!(chunks[0].1.contains("after"));
    }

    #[test]
    fn chunker_keeps_preamble_as_leading_chunk() {
        let md = "---\nname: spec\n---\n\nlead prose\n\n# First\n\nbody\n";
        let chunks = chunk_markdown(md);
        assert_eq!(chunks[0].0, "", "preamble has empty heading_path");
        assert!(chunks[0].1.contains("name: spec"));
        assert_eq!(chunks[1].0, "First");
    }

    #[test]
    fn add_then_show_roundtrips_and_reingest_is_noop() {
        let temp = tempdir().expect("tempdir");
        init::run(temp.path()).expect("init");
        let doc = temp.path().join("spec.md");
        fs::write(&doc, "# Title\n\n## A\n\nalpha\n\n## B\n\nbeta\n").expect("write");

        let first = add(temp.path(), &doc, None, "cli:user").expect("add");
        assert_eq!(first.status, IngestStatus::Created);
        assert!(first.chunk_count >= 3);

        let again = add(temp.path(), &doc, None, "cli:user").expect("re-add");
        assert_eq!(again.status, IngestStatus::Unchanged);
        assert_eq!(again.doc_id, first.doc_id);

        fs::write(&doc, "# Title\n\n## A\n\nalpha edited\n").expect("rewrite");
        let updated = add(temp.path(), &doc, None, "cli:user").expect("update");
        assert_eq!(updated.status, IngestStatus::Updated);

        let (meta, chunks) = show(temp.path(), &first.doc_id.to_string())
            .expect("show")
            .expect("present");
        assert_eq!(meta.id, first.doc_id);
        assert!(chunks.iter().any(|c| c.body.contains("alpha edited")));
        assert!(
            !chunks.iter().any(|c| c.body.contains("beta")),
            "stale chunk from prior ingest must be gone"
        );
    }

    #[test]
    fn hybrid_reingest_and_remove_leave_no_orphan_embeddings() {
        // The load-bearing invariant: a doc's chunks (and their
        // embeddings + FTS rows) are cleaned because the writer deletes
        // doc_chunks EXPLICITLY before the parent, independent of the FK
        // cascade. This must hold in hybrid mode, where
        // eager_embed_in_tx actually writes embedding rows. FTS-mode
        // tests can't catch a regression here.
        let temp = tempdir().expect("tempdir");
        init::run(temp.path()).expect("init");
        let cfg_path = temp.path().join(".memhub/config.toml");
        let mut cfg = crate::config::ProjectConfig::load(&cfg_path).expect("load cfg");
        cfg.retrieval.mode = crate::config::RetrievalMode::Hybrid;
        cfg.save(&cfg_path).expect("save cfg");

        let counts = |label: &str| -> (i64, i64) {
            let ctx = db::open_project(temp.path()).expect("open");
            let chunks: i64 = ctx
                .conn
                .query_row("SELECT COUNT(*) FROM doc_chunks", [], |r| r.get(0))
                .expect(label);
            let embs: i64 = ctx
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM embeddings WHERE source_type = 'doc_chunk'",
                    [],
                    |r| r.get(0),
                )
                .expect(label);
            (chunks, embs)
        };

        let doc = temp.path().join("spec.md");
        fs::write(
            &doc,
            "# Spec\n\n## A\n\nalpha\n\n## B\n\nbeta\n\n## C\n\ngamma\n",
        )
        .expect("write");
        let first = add(temp.path(), &doc, None, "cli:user").expect("add");
        let (c1, e1) = counts("after add");
        assert!(c1 >= 3);
        assert_eq!(c1, e1, "every chunk must have exactly one embedding");
        assert_eq!(e1 as usize, first.chunk_count);

        // Edit + re-ingest: stale chunks AND their embeddings must go.
        fs::write(&doc, "# Spec\n\n## A\n\nalpha edited\n").expect("rewrite");
        let updated = add(temp.path(), &doc, None, "cli:user").expect("re-add");
        assert_eq!(updated.status, IngestStatus::Updated);
        let (c2, e2) = counts("after re-add");
        assert_eq!(c2, e2, "no orphan embeddings after re-ingest");
        assert_eq!(e2 as usize, updated.chunk_count);
        assert!(c2 < c1, "shrunk doc has fewer chunks");

        // Remove: everything for the doc is gone.
        assert!(remove(temp.path(), &first.doc_id.to_string(), "cli:user").expect("rm"));
        let (c3, e3) = counts("after rm");
        assert_eq!((c3, e3), (0, 0), "remove clears chunks and embeddings");
    }

    #[test]
    fn deleting_a_document_row_cascades_chunk_cleanup_through_the_triggers() {
        // On the connection memhub opens (foreign_keys ON, recursive_triggers
        // OFF), the ON DELETE CASCADE from documents to doc_chunks still fires
        // the doc_chunks AFTER DELETE triggers, so embeddings and FTS rows go.
        let temp = tempdir().expect("tempdir");
        init::run(temp.path()).expect("init");
        let cfg_path = temp.path().join(".memhub/config.toml");
        let mut cfg = crate::config::ProjectConfig::load(&cfg_path).expect("load cfg");
        cfg.retrieval.mode = crate::config::RetrievalMode::Hybrid;
        cfg.save(&cfg_path).expect("save cfg");
        let doc = temp.path().join("spec.md");
        fs::write(
            &doc,
            "# Spec

## A

zebrafish

## B

beta
",
        )
        .expect("write");
        let added = add(temp.path(), &doc, None, "cli:user").expect("add");

        let ctx = db::open_project(temp.path()).expect("open");
        let count = |sql: &str| -> i64 { ctx.conn.query_row(sql, [], |r| r.get(0)).expect(sql) };
        let embeddings = "SELECT COUNT(*) FROM embeddings WHERE source_type = 'doc_chunk'";
        let fts = "SELECT COUNT(*) FROM doc_chunks_fts WHERE doc_chunks_fts MATCH 'zebrafish'";
        assert_eq!(count(embeddings) as usize, added.chunk_count);
        assert_eq!(count(fts), 1);

        // The parent row only: no explicit doc_chunks delete.
        ctx.conn
            .execute("DELETE FROM documents WHERE id = ?1", params![added.doc_id])
            .expect("delete document");
        assert_eq!(count("SELECT COUNT(*) FROM doc_chunks"), 0);
        assert_eq!(count(embeddings), 0, "cascade fires the embeddings trigger");
        assert_eq!(count(fts), 0, "cascade fires the FTS trigger");
    }

    #[test]
    fn remove_clears_document_and_chunks() {
        let temp = tempdir().expect("tempdir");
        init::run(temp.path()).expect("init");
        let doc = temp.path().join("d.md");
        fs::write(&doc, "# T\n\n## S\n\nbody\n").expect("write");
        let added = add(temp.path(), &doc, None, "cli:user").expect("add");

        assert!(remove(temp.path(), &added.doc_id.to_string(), "cli:user").expect("rm"));
        assert!(list(temp.path()).expect("list").is_empty());
        assert!(
            !remove(temp.path(), &added.doc_id.to_string(), "cli:user").expect("rm again"),
            "second remove finds nothing"
        );
    }

    #[test]
    fn batched_chunk_embeddings_match_solo_embed_and_stay_in_order() {
        // Issue #66: insert_chunks now embeds every chunk of a document in
        // one embed_batch call instead of one embed_one call per chunk.
        // hybrid_reingest_and_remove_leave_no_orphan_embeddings already
        // proves the *count* of embeddings matches the chunk count; this
        // test proves the *values* are unchanged and correctly associated
        // per chunk (not swapped/shuffled by the batch pass), by comparing
        // each stored vector against an independent solo embed_one() of
        // that same chunk's text.
        let temp = tempdir().expect("tempdir");
        init::run(temp.path()).expect("init");
        let cfg_path = temp.path().join(".memhub/config.toml");
        let mut cfg = crate::config::ProjectConfig::load(&cfg_path).expect("load cfg");
        cfg.retrieval.mode = crate::config::RetrievalMode::Hybrid;
        cfg.save(&cfg_path).expect("save cfg");

        let doc = temp.path().join("spec.md");
        fs::write(
            &doc,
            "# Spec\n\n## Alpha\n\nfirst distinct chunk body\n\n\
             ## Beta\n\nsecond distinct chunk body\n\n\
             ## Gamma\n\nthird distinct chunk body\n",
        )
        .expect("write");
        let added = add(temp.path(), &doc, None, "cli:user").expect("add");
        assert!(added.chunk_count >= 3);

        let ctx = db::open_project(temp.path()).expect("open");
        let mut stmt = ctx
            .conn
            .prepare(
                "SELECT id, heading_path, body FROM doc_chunks
                 WHERE doc_id = ?1 ORDER BY ord",
            )
            .expect("prepare");
        let chunks: Vec<(i64, String, String)> = stmt
            .query_map(params![added.doc_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .expect("query")
            .collect::<std::result::Result<Vec<_>, _>>()
            .expect("collect");
        assert!(chunks.len() >= 3);

        for (chunk_id, heading_path, body) in &chunks {
            let blob: Vec<u8> = ctx
                .conn
                .query_row(
                    "SELECT vector FROM embeddings
                     WHERE source_type = 'doc_chunk' AND source_id = ?1",
                    params![chunk_id],
                    |r| r.get(0),
                )
                .expect("stored embedding");
            let stored: Vec<f32> = blob
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| f32::from_le_bytes(*b))
                .collect();

            let expected = crate::retrieval::embed_one(&crate::retrieval::doc_chunk_embed_text(
                heading_path,
                body,
            ))
            .expect("solo embed");

            assert_eq!(stored.len(), expected.len());
            let max_delta = stored
                .iter()
                .zip(&expected)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0_f32, f32::max);
            assert!(
                max_delta < 1e-3,
                "batched embedding for chunk {chunk_id} ({heading_path}) diverged \
                 from solo embed (max delta {max_delta})"
            );
        }
    }
}
