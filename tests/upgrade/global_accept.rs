//! Global acceptance spans two commits. Restoring a pending queue must
//! distinguish a genuinely new proposal from a retry of a committed one.

use std::path::Path;

use memhub::commands::{export, global, import, init, pending_write, review};
use memhub::config::{ProjectConfig, RetrievalMode};
use memhub::db;
use tempfile::{TempDir, tempdir};

use crate::global_memory::isolated_home;

fn repo() -> TempDir {
    let repo = tempdir().unwrap();
    init::run(repo.path()).unwrap();
    let config = repo.path().join(".memhub/config.toml");
    let mut cfg = ProjectConfig::load(&config).unwrap();
    cfg.retrieval.mode = RetrievalMode::Fts;
    cfg.save(&config).unwrap();
    global::enable(repo.path()).unwrap();
    repo
}

fn decision(repo: &Path, rationale: &str) -> i64 {
    pending_write::propose_decision_scoped(
        repo,
        "Cache policy",
        rationale,
        true,
        "codex",
        "codex",
        "{}",
    )
    .unwrap()
}

#[test]
fn imported_decisions_sharing_an_id_can_each_be_accepted_and_replayed() {
    let (_guard, home) = isolated_home();
    let a = repo();
    let b = repo();
    let id = decision(a.path(), "Original rationale");
    assert_eq!(decision(b.path(), "Imported rationale"), id);
    // The rationale alone must distinguish these proposals, even when
    // both were staged in the same second with the same title and actor.
    let created = review::show(a.path(), id).unwrap().created_at;
    db::open_project(b.path())
        .unwrap()
        .conn
        .execute(
            "UPDATE pending_writes SET created_at = ?1 WHERE id = ?2",
            rusqlite::params![created, id],
        )
        .unwrap();
    let first = home.path().join("first.json");
    let second = home.path().join("second.json");
    export::run(a.path(), &first).unwrap();
    export::run(b.path(), &second).unwrap();

    let accept = || {
        review::accept(a.path(), id, "cli:user", None, false)
            .unwrap()
            .durable_id
    };
    let original = accept();
    import::run(a.path(), &second, true).unwrap();
    let imported = accept();
    assert_ne!(original, imported, "the import is not a retry");
    let global = db::open_global().unwrap();
    let rationale = |row: i64| {
        global
            .conn
            .query_row(
                "SELECT rationale FROM decisions WHERE id = ?1",
                [row],
                |r| r.get::<_, String>(0),
            )
            .unwrap()
    };
    assert_eq!(rationale(original), "Original rationale");
    assert_eq!(rationale(imported), "Imported rationale");

    for (backup, expected) in [(&first, original), (&second, imported)] {
        import::run(a.path(), backup, true).unwrap();
        assert_eq!(accept(), expected);
        assert_eq!(review::show(a.path(), id).unwrap().status, "accepted");
    }
    assert_eq!(global::status(a.path()).unwrap().decision_count, 2);
}

#[test]
fn missing_global_target_cannot_be_reported_as_an_accepted_retry() {
    let (_guard, home) = isolated_home();
    let repo = repo();
    let id = decision(repo.path(), "Keep the original");
    let backup = home.path().join("pending.json");
    export::run(repo.path(), &backup).unwrap();
    review::accept(repo.path(), id, "cli:user", None, false).unwrap();
    import::run(repo.path(), &backup, true).unwrap();
    db::open_global()
        .unwrap()
        .conn
        .execute(
            "UPDATE global_accept_markers SET durable_id = 999 WHERE pending_id = ?1",
            [id],
        )
        .unwrap();
    let err = review::accept(repo.path(), id, "cli:user", None, false).unwrap_err();
    assert!(
        err.to_string().contains("missing decisions row 999"),
        "{err}"
    );
    assert_eq!(review::show(repo.path(), id).unwrap().status, "pending");
    assert_eq!(global::status(repo.path()).unwrap().decision_count, 1);
}

#[test]
fn replaying_an_older_fact_does_not_undo_an_imported_update() {
    let (_guard, home) = isolated_home();
    let a = repo();
    let b = repo();
    let propose = |repo: &Path, value| {
        pending_write::propose_fact_scoped(
            repo,
            "cache",
            value,
            "Cache policy",
            None,
            true,
            "codex",
            "codex",
            "{}",
        )
        .unwrap()
    };
    let id = propose(a.path(), "first");
    assert_eq!(propose(b.path(), "second"), id);
    let first = home.path().join("first.json");
    let second = home.path().join("second.json");
    export::run(a.path(), &first).unwrap();
    export::run(b.path(), &second).unwrap();
    let saved = review::accept(a.path(), id, "cli:user", None, false).unwrap();
    let global = db::open_global().unwrap();
    for backup in [&second, &first] {
        import::run(a.path(), backup, true).unwrap();
        let result = review::accept(a.path(), id, "cli:review", None, false).unwrap();
        assert_eq!(result.durable_id, saved.durable_id);
        let value: String = global
            .conn
            .query_row("SELECT value FROM facts WHERE key = 'cache'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(value, "second");
    }
}

#[test]
fn legacy_receipt_survives_migration_and_leaves_ambiguous_proposal_pending() {
    let (_guard, _home) = isolated_home();
    let repo = repo();
    let id = decision(repo.path(), "Imported rationale");
    let conn = db::open_global().unwrap().conn;
    crate::support::legacy_accept_markers(&conn);
    conn.execute_batch(
        "DELETE FROM schema_migrations WHERE version = '0029_global_accept_identity';
         UPDATE projects SET schema_version = '0028_document_former_root';
         INSERT INTO decisions(id, title, rationale, status, source)
         VALUES (42, 'Cache policy', 'Original rationale', 'active', 'user');",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO global_accept_markers(repo_key, pending_id, durable_table, durable_id, created_at)
         VALUES (?1, ?2, 'decisions', 42, '2026-01-01')",
        rusqlite::params![repo.path().canonicalize().unwrap().to_string_lossy(), id],
    ).unwrap();
    drop(conn);

    for force in [false, true] {
        let err = review::accept(repo.path(), id, "cli:user", None, force)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("without a proposal fingerprint")
                && err.contains("get-row decision 42 --scope global"),
            "{err}"
        );
        assert_eq!(review::show(repo.path(), id).unwrap().status, "pending");
    }
    let global = db::open_global().unwrap();
    let preserved: bool = global
        .conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM global_accept_markers
             WHERE durable_id = 42 AND created_at = '2026-01-01' AND proposal_sha256 = '')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(preserved);
    assert_eq!(global::status(repo.path()).unwrap().decision_count, 1);
    let fresh = decision(repo.path(), "Re-staged");
    review::accept(repo.path(), fresh, "cli:user", None, false).unwrap();
    assert_eq!(global::status(repo.path()).unwrap().decision_count, 2);
}
