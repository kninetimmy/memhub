use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{Transaction, TransactionBehavior, params};

use crate::commands::{index, narrative, search};
use crate::config::RetrievalMode;
use crate::db;
use crate::export::{decode, v1, v2};
use crate::{MemhubError, Result};

pub struct ImportSummary {
    pub source: PathBuf,
    pub target_root: PathBuf,
    pub forced: bool,
    pub facts: usize,
    pub decisions: usize,
    pub tasks: usize,
    pub commands: usize,
    pub pending_writes: usize,
    pub writes_log: usize,
    pub session_notes: usize,
    pub project_state: usize,
    pub project_arch: usize,
    /// Doc chunks that already existed in the target and were left
    /// untouched. Ingested docs are export-excluded, re-ingestable cache
    /// (decisions 86/90): import neither carries nor wipes them, and they
    /// are not counted by `count_durable_rows`, so a docs-only target
    /// passes the no-`--force` emptiness guard. The CLI prints a hint keyed
    /// on this count either way (tracker X2): >0 tells the operator
    /// pre-existing docs survived; 0 (the fresh-machine case, which needs
    /// the guidance most) tells them docs were never carried and how to
    /// re-ingest via `memhub doc add`.
    pub retained_doc_chunks: usize,
    /// Pre-existing target `writes_log` rows destroyed by this import's
    /// wipe (issue #148 / audit C3). `writes_log` is the audit trail of
    /// every prior write to this target; `wipe_durable_tables` deletes it
    /// unconditionally, but it is deliberately NOT counted by
    /// `count_durable_rows` -- counting it would mean a target whose only
    /// content is e.g. ingested docs (which themselves log a `writes_log`
    /// row on `doc add`) could no longer pass the docs-only no-`--force`
    /// path guaranteed by decisions 86/90. Instead this is the loud,
    /// non-blocking counterpart: nonzero here means real audit history was
    /// just overwritten, `--force` or not, and the CLI surfaces it
    /// unconditionally rather than letting it vanish with no signal at all.
    pub overwritten_writes_log: usize,
    /// Where the target was copied before this import removed any of its
    /// rows (issue #405). `None` when the import removed none.
    pub backup_path: Option<PathBuf>,
    /// Rows embedded after the import committed, in a hybrid-mode target
    /// (every imported row lacks a vector: export carries none). `None` in
    /// an fts-mode target, which writes no embeddings.
    pub embedded: Option<usize>,
}

pub fn run(start: &Path, source: &Path, force: bool) -> Result<ImportSummary> {
    let raw = fs::read_to_string(source)?;
    let payload = decode(&raw)?;
    for fact in &payload.facts {
        if fact.retired_at.is_none() && fact.retired_reason.is_none() {
            continue;
        }
        if !nonblank(fact.retired_at.as_deref()) || !nonblank(fact.retired_reason.as_deref()) {
            return Err(MemhubError::InvalidInput(format!(
                "fact {} has invalid retirement metadata: expected nonblank retired_at and retired_reason",
                fact.base.id
            )));
        }
    }
    for task in &payload.tasks {
        validate_task_undo(task)?;
    }

    let mut ctx = db::open_project(start)?;
    let paths = ctx.paths.clone();
    let mode = ctx.config.retrieval.mode;

    #[cfg(test)]
    tests::before_lock(&paths.repo_root);

    // One protected state governs the emptiness decision, reported counts,
    // safety copy and replacement. A writer that commits before this lock is
    // included; one that arrives later waits (or hits its bounded timeout)
    // until the import commits.
    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let retained_doc_chunks = count_doc_chunks(&tx)?;
    let overwritten_writes_log = count_writes_log(&tx)?;
    let durable = count_durable_rows(&tx)?;
    if !force && durable > 0 {
        return Err(MemhubError::InvalidInput(format!(
            "target memhub project at {} has {} durable row(s); pass --force to overwrite",
            paths.repo_root.display(),
            durable
        )));
    }

    // `VACUUM INTO` cannot run on `tx`, so an independent reader copies the
    // last committed state while this transaction keeps other writers out.
    // `arch_sections` rows cascade from `project_arch`, so they are covered
    // by `durable`.
    let backup_path =
        if durable > 0 || overwritten_writes_log > 0 || count_decision_chunks(&tx)? > 0 {
            let path = import_backup_path(&paths);
            db::write_backup_slot_from_path(&paths.db_path, &path)?;
            #[cfg(test)]
            tests::after_copy(&tx, &path);
            Some(path)
        } else {
            None
        };

    let summary_counts = (
        payload.facts.len(),
        payload.decisions.len(),
        payload.tasks.len(),
        payload.commands.len(),
        payload.pending_writes.len(),
        payload.writes_log.len(),
        payload.session_notes.len(),
        payload.project_state.len(),
        payload.project_arch.len(),
    );

    tx.execute_batch("PRAGMA defer_foreign_keys = ON")?;

    wipe_durable_tables(&tx)?;
    insert_facts(&tx, &payload.facts)?;
    insert_decisions(&tx, &payload.decisions)?;
    insert_tasks(&tx, &payload.tasks)?;
    insert_commands(&tx, &payload.commands)?;
    insert_pending_writes(&tx, &payload.pending_writes)?;
    insert_writes_log(&tx, &payload.writes_log)?;
    insert_session_notes(&tx, &payload.session_notes)?;
    insert_narrative(&tx, "project_state", &payload.project_state)?;
    insert_narrative(&tx, "project_arch", &payload.project_arch)?;
    // Sections are export-excluded derived data: rebuild them from the
    // imported latest body. FTS-only inside this transaction like every
    // other imported row; a hybrid target embeds them all after the commit.
    narrative::rederive_arch_sections(&tx, RetrievalMode::Fts)?;

    search::sync_decision_chunks(&tx)?;

    let reason = if force {
        format!("imported from {} (forced)", source.display())
    } else {
        format!("imported from {}", source.display())
    };
    db::log_write(&tx, "cli:user", "import", None, "import", &reason)?;

    tx.commit()?;

    // Outside the import transaction so the model load and embedding do not
    // hold the write lock (same reason `index rebuild` embeds before writing).
    let embedded = if mode == RetrievalMode::Hybrid {
        Some(
            index::fill_missing(|| db::open_project(start), "cli:user").map_err(|e| {
                MemhubError::Embedding(format!(
                    "import committed, but embedding its rows failed: {e}; \
                     run `memhub index rebuild` to embed them"
                ))
            })?,
        )
    } else {
        None
    };

    Ok(ImportSummary {
        source: source.to_path_buf(),
        target_root: paths.repo_root,
        forced: force,
        facts: summary_counts.0,
        decisions: summary_counts.1,
        tasks: summary_counts.2,
        commands: summary_counts.3,
        pending_writes: summary_counts.4,
        writes_log: summary_counts.5,
        session_notes: summary_counts.6,
        project_state: summary_counts.7,
        project_arch: summary_counts.8,
        retained_doc_chunks,
        overwritten_writes_log,
        backup_path,
        embedded,
    })
}

/// The single slot an import copies its target to before overwriting it,
/// replaced by the next such copy.
pub fn import_backup_path(paths: &db::ProjectPaths) -> PathBuf {
    paths
        .memhub_dir
        .join("backups")
        .join("import")
        .join("last-replaced.sqlite")
}

fn count_decision_chunks(conn: &rusqlite::Connection) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM chunks WHERE project_id = 1 AND source_type = 'decision'",
        [],
        |row| row.get(0),
    )?)
}

fn count_doc_chunks(conn: &rusqlite::Connection) -> Result<usize> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM doc_chunks WHERE project_id = 1",
        [],
        |row| row.get(0),
    )?;
    Ok(count as usize)
}

fn count_writes_log(conn: &rusqlite::Connection) -> Result<usize> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM writes_log WHERE project_id = 1",
        [],
        |row| row.get(0),
    )?;
    Ok(count as usize)
}

fn count_durable_rows(conn: &rusqlite::Connection) -> Result<i64> {
    let mut total: i64 = 0;
    for table in [
        "facts",
        "decisions",
        "tasks",
        "commands",
        "pending_writes",
        "session_notes",
        "project_state",
        "project_arch",
    ] {
        let count: i64 = conn.query_row(
            &format!("SELECT COUNT(*) FROM {table} WHERE project_id = 1"),
            [],
            |row| row.get(0),
        )?;
        total += count;
    }
    Ok(total)
}

fn wipe_durable_tables(tx: &Transaction<'_>) -> Result<()> {
    tx.execute(
        "DELETE FROM chunks WHERE project_id = 1 AND source_type = 'decision'",
        [],
    )?;
    // Before `project_arch`: an explicit delete fires the FTS/embedding
    // triggers without relying on the FK cascade.
    tx.execute("DELETE FROM arch_sections WHERE project_id = 1", [])?;
    for table in [
        "writes_log",
        "pending_writes",
        "commands",
        "tasks",
        "facts",
        "session_notes",
        "project_state",
        "project_arch",
    ] {
        tx.execute(&format!("DELETE FROM {table} WHERE project_id = 1"), [])?;
    }
    tx.execute("DELETE FROM decisions WHERE project_id = 1", [])?;
    Ok(())
}

fn insert_facts(tx: &Transaction<'_>, rows: &[v2::Fact]) -> Result<()> {
    // `superseded_by` is a self-referential FK; the enclosing import
    // transaction sets `PRAGMA defer_foreign_keys = ON`, so an old fact
    // that points at a not-yet-inserted newer fact resolves at commit
    // (same handling decisions already rely on).
    let mut stmt = tx.prepare(
        "INSERT INTO facts(id, project_id, key, value, confidence, source, verified_at, created_at,
                           superseded_by, kind, retired_at, retired_reason)
         VALUES (?1, 1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
    )?;
    for fact in rows {
        stmt.execute(params![
            fact.base.id,
            fact.base.key,
            fact.base.value,
            fact.base.confidence,
            fact.base.source,
            fact.base.verified_at,
            fact.base.created_at,
            fact.base.superseded_by,
            fact.base.kind,
            fact.retired_at,
            fact.retired_reason,
        ])?;
    }
    Ok(())
}

fn insert_decisions(tx: &Transaction<'_>, rows: &[v1::Decision]) -> Result<()> {
    let mut stmt = tx.prepare(
        "INSERT INTO decisions(id, project_id, title, rationale, status, decided_at, superseded_by, source, summary)
         VALUES (?1, 1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?;
    for decision in rows {
        stmt.execute(params![
            decision.id,
            decision.title,
            decision.rationale,
            decision.status,
            decision.decided_at,
            decision.superseded_by,
            decision.source,
            decision.summary,
        ])?;
    }
    Ok(())
}

fn nonblank(value: Option<&str>) -> bool {
    value.is_some_and(|value| !value.trim().is_empty())
}

fn validate_task_undo(task: &v2::Task) -> Result<()> {
    let invalid = |detail: &str| {
        MemhubError::InvalidInput(format!("task {} has invalid {detail}", task.base.id))
    };
    let dropped = task.base.status == "dropped";
    // Saved prior timestamps are verbatim copies of updated_at, which can
    // be any non-null string (including blank on a legacy import).
    if dropped {
        if !nonblank(task.dropped_reason.as_deref())
            || !matches!(task.pre_drop_status.as_deref(), Some("open" | "blocked"))
            || task.pre_drop_updated_at.is_none()
        {
            return Err(invalid(
                "drop metadata: expected a nonblank reason, an open or blocked prior status, \
                 and a prior update time",
            ));
        }
    } else if task.dropped_reason.is_some()
        || task.pre_drop_status.is_some()
        || task.pre_drop_updated_at.is_some()
    {
        return Err(invalid("drop metadata: only dropped tasks can carry it"));
    }

    // A drop suspends keep undo until undrop restores the kept timestamp.
    let kept_update_time = if dropped {
        task.pre_drop_updated_at.as_deref()
    } else {
        Some(task.base.updated_at.as_str())
    };
    let keep_is_valid = match (task.pre_keep_updated_at.as_deref(), task.kept_at.as_deref()) {
        (None, None) => true,
        (prior, kept_at) => {
            matches!(task.base.status.as_str(), "open" | "blocked" | "dropped")
                && prior.is_some()
                && nonblank(kept_at)
                && kept_at == kept_update_time
        }
    };
    if !keep_is_valid {
        return Err(invalid(
            "keep metadata: expected both keep timestamps on an open, blocked, or dropped task, \
             with kept_at matching its current or pre-drop update time",
        ));
    }
    Ok(())
}

fn insert_tasks(tx: &Transaction<'_>, rows: &[v2::Task]) -> Result<()> {
    let mut stmt = tx.prepare(
        "INSERT INTO tasks(id, project_id, title, status, notes, created_at, updated_at,
                           dropped_reason, pre_drop_status, pre_drop_updated_at,
                           pre_keep_updated_at, kept_at)
         VALUES (?1, 1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
    )?;
    for task in rows {
        stmt.execute(params![
            task.base.id,
            task.base.title,
            task.base.status,
            task.base.notes,
            task.base.created_at,
            task.base.updated_at,
            task.dropped_reason,
            task.pre_drop_status,
            task.pre_drop_updated_at,
            task.pre_keep_updated_at,
            task.kept_at,
        ])?;
    }
    Ok(())
}

fn insert_commands(tx: &Transaction<'_>, rows: &[v1::Command]) -> Result<()> {
    let mut stmt = tx.prepare(
        "INSERT INTO commands(id, project_id, kind, cmdline, last_exit_code, last_run_at, success_count, fail_count)
         VALUES (?1, 1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;
    for command in rows {
        stmt.execute(params![
            command.id,
            command.kind,
            command.cmdline,
            command.last_exit_code,
            command.last_run_at,
            command.success_count,
            command.fail_count,
        ])?;
    }
    Ok(())
}

fn insert_pending_writes(tx: &Transaction<'_>, rows: &[v1::PendingWrite]) -> Result<()> {
    let mut stmt = tx.prepare(
        "INSERT INTO pending_writes(
             id, project_id, kind, payload_json, rationale, status,
             actor, actor_raw, created_at, provenance_json, reviewed_at
         )
         VALUES (?1, 1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
    )?;
    for pending in rows {
        stmt.execute(params![
            pending.id,
            pending.kind,
            pending.payload_json,
            pending.rationale,
            pending.status,
            pending.actor,
            pending.actor_raw,
            pending.created_at,
            pending.provenance_json,
            pending.reviewed_at,
        ])?;
    }
    Ok(())
}

fn insert_writes_log(tx: &Transaction<'_>, rows: &[v1::WriteLogEntry]) -> Result<()> {
    let mut stmt = tx.prepare(
        "INSERT INTO writes_log(id, project_id, actor, table_name, row_id, action, reason, at)
         VALUES (?1, 1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;
    for entry in rows {
        stmt.execute(params![
            entry.id,
            entry.actor,
            entry.table_name,
            entry.row_id,
            entry.action,
            entry.reason,
            entry.at,
        ])?;
    }
    Ok(())
}

fn insert_session_notes(tx: &Transaction<'_>, rows: &[v1::SessionNote]) -> Result<()> {
    let mut stmt = tx.prepare(
        "INSERT INTO session_notes(
             id, project_id, actor, actor_raw, text, session_id, agent_id,
             provider_id, model_id, variant, created_at
         ) VALUES (?1, 1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
    )?;
    for note in rows {
        stmt.execute(params![
            note.id,
            note.actor,
            note.actor_raw,
            note.text,
            note.session_id,
            note.agent_id,
            note.provider_id,
            note.model_id,
            note.variant,
            note.created_at,
        ])?;
    }
    Ok(())
}

fn insert_narrative(tx: &Transaction<'_>, table: &str, rows: &[v1::NarrativeEntry]) -> Result<()> {
    // `table` is a static caller-controlled identifier — never user input.
    let sql = format!(
        "INSERT INTO {table}(id, project_id, body, actor, actor_raw, created_at)
         VALUES (?1, 1, ?2, ?3, ?4, ?5)"
    );
    let mut stmt = tx.prepare(&sql)?;
    for entry in rows {
        stmt.execute(params![
            entry.id,
            entry.body,
            entry.actor,
            entry.actor_raw,
            entry.created_at,
        ])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{export, fact, init};
    use rusqlite::{Connection, ErrorCode};

    type AfterCopyHook = fn(&Connection, &Path);

    thread_local! {
        static BEFORE_LOCK: std::cell::Cell<Option<fn(&Path)>> =
            const { std::cell::Cell::new(None) };
        static AFTER_COPY: std::cell::Cell<Option<AfterCopyHook>> =
            const { std::cell::Cell::new(None) };
    }

    pub(super) fn before_lock(root: &Path) {
        if let Some(hook) = BEFORE_LOCK.with(|h| h.take()) {
            hook(root);
        }
    }

    pub(super) fn after_copy(tx: &Connection, slot: &Path) {
        if let Some(hook) = AFTER_COPY.with(|h| h.take()) {
            hook(tx, slot);
        }
    }

    fn source_export() -> (tempfile::TempDir, PathBuf) {
        let source = tempfile::tempdir().expect("source");
        init::run(source.path()).expect("init source");
        fact::add(source.path(), "incoming", "1", "user", "cli:user").expect("seed source");
        let export_path = source.path().join("export.json");
        export::run(source.path(), &export_path).expect("export");
        (source, export_path)
    }

    fn use_fts(root: &Path) {
        let path = root.join(".memhub").join("config.toml");
        let mut config = crate::config::ProjectConfig::load(&path).expect("load config");
        config.retrieval.mode = RetrievalMode::Fts;
        config.save(&path).expect("save config");
    }

    fn commit_competing_fact(root: &Path) {
        fact::add(root, "raced", "1", "user", "cli:user").expect("competing write commits");
    }

    fn assert_copy_blocks_competing_write(tx: &Connection, slot: &Path) {
        let copy = Connection::open(slot).expect("open safety copy");
        let copied: i64 = copy
            .query_row(
                "SELECT COUNT(*) FROM facts WHERE key = 'preexisting'",
                [],
                |row| row.get(0),
            )
            .expect("inspect copy");
        assert_eq!(copied, 1, "copy includes the protected state");

        let intruder = Connection::open(tx.path().unwrap()).expect("independent writer");
        intruder.busy_timeout(std::time::Duration::ZERO).unwrap();
        let err = intruder
            .execute_batch("CREATE TABLE import_intruder(x)")
            .expect_err("the import keeps its write lock after the copy");
        assert!(matches!(
            err.sqlite_error_code(),
            Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
        ));
    }

    #[test]
    fn no_force_rechecks_emptiness_after_a_competing_commit() {
        let (_source, export_path) = source_export();
        let target = tempfile::tempdir().expect("target");
        init::run(target.path()).expect("init target");

        BEFORE_LOCK.with(|h| h.set(Some(commit_competing_fact)));
        let err = match run(target.path(), &export_path, false) {
            Err(err) => err,
            Ok(_) => panic!("must refuse"),
        };

        assert!(BEFORE_LOCK.with(|h| h.get().is_none()), "hook ran");
        assert!(matches!(err, MemhubError::InvalidInput(_)));
        let keys: Vec<String> = fact::list(target.path())
            .expect("list target")
            .into_iter()
            .map(|row| row.key)
            .collect();
        assert_eq!(keys, vec!["raced"]);
        assert!(
            !import_backup_path(&db::ProjectPaths::for_repo_root(target.path())).exists(),
            "a refused import publishes no new safety copy"
        );
    }

    #[test]
    fn competing_writer_cannot_commit_between_import_copy_and_replacement() {
        let (_source, export_path) = source_export();
        let target = tempfile::tempdir().expect("target");
        init::run(target.path()).expect("init target");
        use_fts(target.path());
        fact::add(target.path(), "preexisting", "1", "user", "cli:user").expect("seed target");

        AFTER_COPY.with(|h| h.set(Some(assert_copy_blocks_competing_write)));
        let summary = run(target.path(), &export_path, true).expect("forced import");

        assert!(AFTER_COPY.with(|h| h.get().is_none()), "hook ran");
        assert!(summary.backup_path.is_some());
        let keys: Vec<String> = fact::list(target.path())
            .expect("list target")
            .into_iter()
            .map(|row| row.key)
            .collect();
        assert_eq!(keys, vec!["incoming"]);
    }
}
