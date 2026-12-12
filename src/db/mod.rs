mod document_roots;
mod migrations;
pub(crate) use document_roots::{former_document_roots, normalize_checkout_alias};
pub(crate) use migrations::{
    DOCUMENT_FORMER_ROOT_MIGRATION, GLOBAL_ACCEPT_IDENTITY_MIGRATION, MEMORY_LIFECYCLE_MIGRATION,
    PRUNE_DISMISSALS_MIGRATION, ledger_schema,
};
pub mod registry;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use log::debug;
use rusqlite::{Connection, params};

use crate::config::ProjectConfig;
use crate::models::InitResult;
use crate::{MemhubError, Result};

pub const MEMHUB_DIR: &str = ".memhub";
pub const DB_FILENAME: &str = "project.sqlite";
pub const CONFIG_FILENAME: &str = "config.toml";
pub const CONFIG_EXAMPLE_FILENAME: &str = "config.example.toml";
/// Machine-global store (M9). One optional DB per machine at
/// `~/.memhub/global.sqlite`, structurally identical to a repo DB
/// (same embedded migrations; `project_id = 1` is per-database).
pub const GLOBAL_MEMHUB_DIRNAME: &str = ".memhub";
pub const GLOBAL_DB_FILENAME: &str = "global.sqlite";

/// The latest schema version this build will migrate a DB to. Exposed so
/// tests can verify that `open_project` brought a DB up to head without
/// hand-coding the version string in every assertion.
pub fn latest_schema_version() -> &'static str {
    migrations::latest_version()
}

#[derive(Debug, Clone)]
pub struct ProjectPaths {
    pub repo_root: PathBuf,
    pub memhub_dir: PathBuf,
    pub db_path: PathBuf,
    pub config_path: PathBuf,
}

pub struct ProjectContext {
    pub paths: ProjectPaths,
    pub config: ProjectConfig,
    pub conn: Connection,
}

impl ProjectPaths {
    pub fn for_repo_root(repo_root: &Path) -> Self {
        let repo_root = repo_root.to_path_buf();
        let memhub_dir = repo_root.join(MEMHUB_DIR);

        Self {
            db_path: memhub_dir.join(DB_FILENAME),
            config_path: memhub_dir.join(CONFIG_FILENAME),
            memhub_dir,
            repo_root,
        }
    }
}

pub fn init_project(repo_root: &Path) -> Result<(ProjectContext, InitResult)> {
    init_project_inner(repo_root, false)
}

pub fn init_project_for_recovery(repo_root: &Path) -> Result<(ProjectContext, InitResult)> {
    init_project_inner(repo_root, true)
}

fn init_project_inner(
    repo_root: &Path,
    allow_missing_db_recovery: bool,
) -> Result<(ProjectContext, InitResult)> {
    let paths = ProjectPaths::for_repo_root(repo_root);
    let memhub_preexisting = paths.memhub_dir.exists();

    // Guard against "user accidentally deleted their DB but still has a
    // live local config that points at memory we don't want to silently
    // recreate." The presence of `.memhub/config.toml` (the gitignored
    // live config) is the signal of in-use state. A repo that's only
    // freshly cloned will have `.memhub/` with the tracked
    // `config.example.toml` but no `config.toml` — that's a legitimate
    // fresh-init scenario, not a data-loss case.
    if paths.config_path.exists() && !paths.db_path.exists() && !allow_missing_db_recovery {
        return Err(MemhubError::MissingDatabase {
            memhub_dir: paths.memhub_dir.clone(),
            db_path: paths.db_path.clone(),
        });
    }

    fs::create_dir_all(&paths.memhub_dir)?;

    let gitignore_updated = ensure_gitignore(repo_root)?;
    let repo_name = repo_root
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("memhub");

    let config_created =
        create_config_if_missing(&paths.memhub_dir, &paths.config_path, repo_name)?;

    let config = ProjectConfig::load(&paths.config_path)?;
    let mut conn = open_connection(&paths.db_path)?;
    let migrations_applied = migrate(&mut conn, &paths)?;
    document_roots::upsert_repo_project(&mut conn, repo_root)?;

    let result = InitResult {
        config_created,
        db_path: paths.db_path.clone(),
        gitignore_updated,
        memhub_preexisting,
        migrations_applied,
        repo_root: paths.repo_root.clone(),
    };

    Ok((
        ProjectContext {
            paths,
            config,
            conn,
        },
        result,
    ))
}

/// Open an existing project, performing full maintenance on every call —
/// not only when a command is about to write.
///
/// This is intentional design (decision 161; audit C6, task 120), not an
/// oversight: on every invocation `open_project` applies any pending
/// schema migrations, upserts the `projects` row, records the open in
/// the machine-wide upgrade registry (best-effort), runs the
/// opportunistic metrics scrape/maintenance pass when the `metrics`
/// feature is enabled, and auto-expires aged `pending_writes` rows
/// (reusing the same logic `memhub review expire` runs manually). Most
/// read commands — `recall`, `status`, `doctor`, `eval` — also use
/// this open, so they perform the same
/// maintenance a write command would. The migration apply and the
/// `projects` upsert are load-bearing and fail-closed: either one
/// returning an error propagates via `?` and fails the calling command,
/// by design — a read command is not exempt. Only the registry
/// recording, the metrics scrape/maintenance, and the pending-write
/// auto-expiry are best-effort and idempotent/debounced, so none of
/// those three can turn a read into a failure. There is deliberately no
/// general `open_project_readonly` / `open_project_maintained` switch.
/// The prune scan (also `review stale`) opens SQLite read-only directly
/// so even first use won't migrate or auto-expire proposals.
/// See "Maintenance-on-open contract" in
/// `docs/reference/operations.md` for the full rationale.
pub fn open_project(start: &Path) -> Result<ProjectContext> {
    open_project_with_claude_root(start, start)
}

tokio::task_local! {
    static BOUND_PROJECT_ROOTS: (PathBuf, PathBuf);
}

/// Carry the pinned memory and code roots through opens in this MCP request only.
pub(crate) async fn with_bound_project_roots<T>(
    memory_root: &Path,
    code_root: &Path,
    request: impl std::future::Future<Output = T>,
) -> T {
    BOUND_PROJECT_ROOTS
        .scope(
            (memory_root.to_path_buf(), code_root.to_path_buf()),
            request,
        )
        .await
}

/// Keep memory discovery/storage independent of the selected Claude checkout.
pub(crate) fn open_project_with_claude_root(
    start: &Path,
    claude_root: &Path,
) -> Result<ProjectContext> {
    open_project_at_paths(discover_project_paths(start)?, claude_root)
}

/// Reopen a selected memory store without rediscovering it from the checkout.
pub(crate) fn open_project_at_paths(
    paths: ProjectPaths,
    _claude_root: &Path,
) -> Result<ProjectContext> {
    if !paths.db_path.exists() {
        return Err(MemhubError::MissingDatabase {
            memhub_dir: paths.memhub_dir.clone(),
            db_path: paths.db_path.clone(),
        });
    }

    if !paths.config_path.exists() {
        let repo_name = paths
            .repo_root
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("memhub");
        create_config_if_missing(&paths.memhub_dir, &paths.config_path, repo_name)?;
    }

    let config = ProjectConfig::load(&paths.config_path)?;
    let mut conn = open_connection(&paths.db_path)?;
    let _ = migrate(&mut conn, &paths)?;
    document_roots::upsert_repo_project(&mut conn, &paths.repo_root)?;

    // Self-maintaining machine-wide upgrade registry (decision 96).
    // Best-effort, debounced, and a no-op unless a machine-global store
    // already exists — never creates it, never fails the command, and
    // (critically) never read by recall, so the M9 eval-regression
    // guarantee holds: a populated `known_projects` cannot change recall
    // output, which stays gated on this repo's `[global] enabled`.
    registry::record_open_best_effort(&paths.repo_root, migrations::latest_version());

    // Opportunistic, gated, never-fails token-accounting scrape. The
    // entire subsystem is absent from normal builds while hibernated.
    // (decision 74 component B, task #29). Off by default; a no-op
    // unless the user opted in via `memhub metrics enable`.
    #[cfg(feature = "metrics")]
    {
        let bound_claude_root = BOUND_PROJECT_ROOTS
            .try_with(|(memory_root, code_root)| {
                (memory_root == &paths.repo_root).then(|| code_root.clone())
            })
            .ok()
            .flatten();
        crate::metrics::session_scraper::scrape_with_claude_root(
            &conn,
            &config.metrics,
            &paths.repo_root,
            bound_claude_root.as_deref().unwrap_or(_claude_root),
        );
    }

    // Post-scrape upkeep (decision 74, task #30): attribute recall rows
    // to the freshly-updated session windows and prune past retention.
    // Master-switch gated, errors swallowed — same posture as the
    // scrape above. Runs after it so the reconciler sees current bounds.
    #[cfg(feature = "metrics")]
    crate::metrics::maintenance::run_if_enabled(&conn, &config.metrics);

    // Automatic pending-write expiry (Wave 3 Q6, PRD §11.3): reuses the
    // exact expiry logic the manual `memhub review expire` command runs
    // (`commands::review::expire_in_conn`) as a best-effort side effect
    // of every open — see `auto_expire_best_effort` for why this is a
    // single autocommit statement rather than an explicit transaction.
    crate::commands::review::auto_expire_best_effort(&conn);

    Ok(ProjectContext {
        paths,
        config,
        conn,
    })
}

/// Seed `.memhub/config.toml` if it is missing.
///
/// On a fresh machine the canonical config can travel with the repo as
/// `.memhub/config.example.toml` (tracked in git). When that file is
/// present we copy it verbatim, validating it parses as a
/// `ProjectConfig` first so a corrupt example fails fast instead of
/// writing garbage. When the example is absent, fall back to the
/// code-defined defaults seeded with the repo directory name.
///
/// Returns `true` iff the config file was newly created.
fn create_config_if_missing(
    memhub_dir: &Path,
    config_path: &Path,
    repo_name: &str,
) -> Result<bool> {
    if config_path.exists() {
        return Ok(false);
    }

    let example_path = memhub_dir.join(CONFIG_EXAMPLE_FILENAME);
    if example_path.exists() {
        let raw = fs::read_to_string(&example_path)?;
        // Validate so a corrupt example doesn't write nonsense that errors
        // on the very next `ProjectConfig::load` call.
        let _: ProjectConfig = toml::from_str(&raw)?;
        fs::write(config_path, raw)?;
    } else {
        ProjectConfig::default_for_repo_name(repo_name).save(config_path)?;
    }
    Ok(true)
}

/// Where an existing DB is copied before a pending migration runs: one
/// slot under the directory holding the DB, replaced by the next copy.
pub fn pre_migration_backup_path(paths: &ProjectPaths) -> PathBuf {
    paths
        .memhub_dir
        .join("backups")
        .join("migrations")
        .join("pre-migration.sqlite")
}

fn migrate(conn: &mut Connection, paths: &ProjectPaths) -> Result<Vec<String>> {
    migrations::apply_all(conn, Some(&pre_migration_backup_path(paths)))
}

/// Add dismissal storage only after the caller has verified schema 0026 and
/// a current candidate under the write lock. Keep the normal migration backup.
pub(crate) fn migrate_for_prune_dismissal(
    tx: &rusqlite::Transaction<'_>,
    paths: &ProjectPaths,
) -> Result<()> {
    migrations::apply_in_transaction(tx, Some(&pre_migration_backup_path(paths)))?;
    tx.execute(
        "UPDATE projects SET schema_version = MAX(schema_version, ?1) WHERE id = 1",
        [PRUNE_DISMISSALS_MIGRATION],
    )?;
    Ok(())
}

fn open_connection(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let conn = Connection::open(path)?;
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
         PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA busy_timeout = 5000;
         PRAGMA recursive_triggers = OFF;",
    )?;
    Ok(conn)
}

/// `VACUUM INTO '<path>'`: a consistent copy of `conn`'s DB, committed WAL
/// state included. SQLite parses the destination as a string expression;
/// we interpolate an escaped literal (double any single quote) rather than
/// bind, since `VACUUM` is not a prepared-parameter statement. The path is
/// memhub-internal, never user SQL. SQLite refuses an existing destination.
pub fn vacuum_into(conn: &Connection, dest: &Path) -> Result<()> {
    let dest = dest.to_str().ok_or_else(|| {
        MemhubError::InvalidInput(format!(
            "VACUUM INTO destination is not valid UTF-8: {}",
            dest.display()
        ))
    })?;
    let escaped = dest.replace('\'', "''");
    conn.execute_batch(&format!("VACUUM INTO '{escaped}';"))?;
    Ok(())
}

/// Makes each `write_backup_slot` temp name unique within this process.
static BACKUP_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

const BACKUP_READER_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Copy `conn`'s DB to the single backup slot `path`, replacing any earlier
/// copy there only once the new copy is complete: it is written to a unique
/// temp sibling, then renamed over the slot, so a failed copy leaves the
/// earlier one in place. Every failure is `BackupFailed` naming `path`, so
/// the caller can fail closed before the change the copy guards.
pub fn write_backup_slot(conn: &Connection, path: &Path) -> Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let prefix = format!(".{name}.");
    let tmp = path.with_file_name(format!(
        "{prefix}{}.{}.tmp",
        std::process::id(),
        BACKUP_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    write_backup_slot_to_temp(conn, path, &tmp, &prefix)
}

fn write_backup_slot_to_temp(
    conn: &Connection,
    path: &Path,
    tmp: &Path,
    prefix: &str,
) -> Result<()> {
    let write = || -> Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
            // Remove every matching temp, including an exact reused name
            // that `VACUUM INTO` would refuse. If one is still live, an OS
            // that permits unlinking it makes its owner fail closed at
            // publish; an OS that denies removal leaves it alone.
            for entry in fs::read_dir(dir)?.flatten() {
                let file = entry.file_name();
                let file = file.to_string_lossy();
                if file.starts_with(prefix) && file.ends_with(".tmp") {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        vacuum_into(conn, tmp)?;
        #[cfg(test)]
        tests::before_backup_publish(tmp);
        fs::rename(tmp, path)?;
        Ok(())
    };
    write().map_err(|e| {
        let _ = fs::remove_file(tmp);
        MemhubError::BackupFailed {
            path: path.to_path_buf(),
            cause: Box::new(e),
        }
    })
}

/// Copy a file-backed DB through an independent reader. Callers already
/// hold that DB's SQLite write lock, so the reader sees the last committed
/// state while no writer can commit between this copy and the guarded
/// transaction. Its wait is explicitly bounded like ordinary memhub opens.
pub(crate) fn write_backup_slot_from_path(db_path: &Path, slot: &Path) -> Result<()> {
    let reader = open_backup_reader(db_path, slot)?;
    write_backup_slot(&reader, slot)
}

fn open_backup_reader(db_path: &Path, slot: &Path) -> Result<Connection> {
    (|| -> Result<Connection> {
        let reader = Connection::open(db_path)?;
        reader.busy_timeout(BACKUP_READER_BUSY_TIMEOUT)?;
        Ok(reader)
    })()
    .map_err(|cause| MemhubError::BackupFailed {
        path: slot.to_path_buf(),
        cause: Box::new(cause),
    })
}

#[cfg(test)]
pub(crate) fn fail_next_backup_publish_for_test() {
    tests::fail_next_backup_publish();
}

fn upsert_project(conn: &Connection, repo_root: &Path) -> Result<()> {
    debug!("upserting project metadata for {}", repo_root.display());
    // `schema_version` is only ever ratcheted upward: an older binary
    // opening a newer DB must not stomp the recorded version down to its
    // own (it would then be writing into a schema it doesn't understand).
    // Migration ids are zero-padded `NNNN_name`, so a byte-wise `MAX`
    // matches version order. `apply_all` refuses outright before we get
    // here when the DB is genuinely newer; this is the belt-and-braces.
    conn.execute(
        "INSERT INTO projects(id, root_path, schema_version)
         VALUES (1, ?1, ?2)
         ON CONFLICT(id) DO UPDATE SET
             root_path = excluded.root_path,
             schema_version = MAX(projects.schema_version, excluded.schema_version)",
        params![
            repo_root.to_string_lossy().to_string(),
            migrations::latest_version()
        ],
    )?;
    Ok(())
}

/// Resolve the machine home directory without a third-party crate
/// (boring, offline). `$HOME` on Unix/macOS, `%USERPROFILE%` on
/// Windows.
pub fn home_dir() -> Result<PathBuf> {
    for key in ["HOME", "USERPROFILE"] {
        if let Some(val) = std::env::var_os(key)
            && !val.is_empty()
        {
            return Ok(PathBuf::from(val));
        }
    }
    Err(MemhubError::InvalidInput(
        "cannot resolve home directory ($HOME / %USERPROFILE% unset); \
         machine-global memory is unavailable"
            .to_string(),
    ))
}

/// `~/.memhub/global.sqlite`. The machine-global store path.
pub fn global_db_path() -> Result<PathBuf> {
    Ok(home_dir()?
        .join(GLOBAL_MEMHUB_DIRNAME)
        .join(GLOBAL_DB_FILENAME))
}

/// Read a DB's recorded schema version WITHOUT applying migrations.
/// Used by `memhub upgrade --dry-run` to preview which instances are
/// behind head without the side effect of bringing them to head.
/// Returns `Ok(None)` when the file is missing or has no `projects`
/// row yet.
pub fn probe_schema_version(db_path: &Path) -> Result<Option<String>> {
    if !db_path.exists() {
        return Ok(None);
    }
    let conn = Connection::open(db_path)?;
    let v: Option<String> = conn
        .query_row(
            "SELECT schema_version FROM projects WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .ok();
    Ok(v)
}

/// True iff the machine-global store file already exists on disk.
/// A plain existence check; it does not open, read or migrate the store.
/// Callers include the one-time disclosure on the first global write
/// (the "store was just created" flag), the openers that return `None` for
/// an absent store (`open_global_if_exists`, `open_global_unmigrated`),
/// the machine-global repo registry, `global status` and `memhub
/// upgrade` reporting, and recall's `global_store_not_searched`
/// diagnostic.
pub fn global_store_exists() -> Result<bool> {
    Ok(global_db_path()?.exists())
}

fn global_paths() -> Result<ProjectPaths> {
    let db_path = global_db_path()?;
    let memhub_dir = db_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from(GLOBAL_MEMHUB_DIRNAME));
    Ok(ProjectPaths {
        repo_root: memhub_dir.clone(),
        db_path,
        // The global store has no per-machine TOML; recall behavior is
        // governed entirely by the active repo's config. This path is
        // a never-read placeholder so `ProjectContext` stays uniform.
        config_path: memhub_dir.join("global.config.toml"),
        memhub_dir,
    })
}

/// Open (creating + migrating if necessary) the machine-global store.
///
/// Structurally identical to `open_project` but: fixed `~/.memhub`
/// path, no config discovery, no metrics scrape. The returned
/// `ProjectContext.config` is a defaulted placeholder — callers must
/// drive retrieval/embedding behavior from the *active repo's* config,
/// never from this field.
pub fn open_global() -> Result<ProjectContext> {
    let paths = global_paths()?;
    let mut conn = open_connection(&paths.db_path)?;
    let _ = migrate(&mut conn, &paths)?;
    upsert_project(&conn, &paths.repo_root)?;
    Ok(ProjectContext {
        config: ProjectConfig::default_for_repo_name("<global>"),
        paths,
        conn,
    })
}

/// Open the machine-global store only if it already exists, migrating
/// it like `open_global`. Before issue #353 recall and `doc ls|show
/// --global` opened the store through this too, so a read migrated it;
/// now only `doc rm --global` does (a write that must not create the
/// store), and read-only commands use `open_global_unmigrated`.
pub fn open_global_if_exists() -> Result<Option<ProjectContext>> {
    if !global_store_exists()? {
        return Ok(None);
    }
    Ok(Some(open_global()?))
}

/// Open the machine-global store, if it exists, WITHOUT migrating it.
/// Unlike a repo DB (decision 161, migrated on every open), the global
/// store is shared by every memhub binary on the machine, so a command
/// that only reads it must leave its schema alone: `memhub upgrade` and
/// the global write commands (`open_global`) own migration. Pair with
/// `global_schema_mismatch` before querying it.
pub fn open_global_unmigrated() -> Result<Option<ProjectContext>> {
    if !global_store_exists()? {
        return Ok(None);
    }
    let paths = global_paths()?;
    let conn = open_connection(&paths.db_path)?;
    Ok(Some(ProjectContext {
        config: ProjectConfig::default_for_repo_name("<global>"),
        paths,
        conn,
    }))
}

/// The global store's schema per its applied-migration ledger
/// (`migrations::ledger_schema`), or `None` when that cannot be read.
/// Not `projects.schema_version`: `upsert_project` only ratchets that
/// upward, so once a newer build touched the store it stays ahead even
/// after the ledger is back at head.
pub fn global_schema_version(conn: &Connection) -> Option<String> {
    migrations::ledger_schema(conn).ok().flatten()
}

/// `Some(message)` when the ledger of the global store opened by
/// `open_global_unmigrated` puts it at a schema other than this binary's
/// newest migration (older, newer, or unreadable). The message names
/// both schemas and the fix.
pub fn global_schema_mismatch(ctx: &ProjectContext) -> Option<String> {
    let recorded = global_schema_version(&ctx.conn);
    let head = migrations::latest_version();
    if recorded.as_deref() == Some(head) {
        return None;
    }
    let store = match &recorded {
        Some(v) => format!("is at schema '{v}'"),
        None => "has a schema that could not be read".to_string(),
    };
    Some(format!(
        "the machine-global store at {} {store}, but this memhub's newest schema \
         is '{head}'; commands that only read it never migrate it. Run `memhub \
         upgrade` to bring the binary and the store to the same schema.",
        ctx.paths.db_path.display()
    ))
}

/// Find the nearest metadata directory, including checkout-local code caches.
pub fn discover_paths(start: &Path) -> Result<ProjectPaths> {
    discover_paths_with_metadata(start).map(|(paths, _)| paths)
}

pub(crate) fn discover_project_paths(start: &Path) -> Result<ProjectPaths> {
    if BOUND_PROJECT_ROOTS
        .try_with(|(memory_root, _)| memory_root == start)
        .unwrap_or(false)
    {
        return Ok(ProjectPaths::for_repo_root(start));
    }
    let (paths, metadata) = discover_paths_with_metadata(start)?;
    if is_checkout_metadata_only(&paths, &metadata)?
        && let Some(ancestor) = paths.repo_root.parent()
        && let Ok(parent) = discover_paths(ancestor)
        && parent.db_path.is_file()
        && crate::git_checkout::can_share_worktree_memory(
            start,
            &paths.repo_root,
            &parent.repo_root,
        )
    {
        return Ok(parent);
    }
    Ok(paths)
}

fn discover_paths_with_metadata(start: &Path) -> Result<(ProjectPaths, fs::Metadata)> {
    // The machine-global store lives at `~/.memhub` and shares the
    // `.memhub` dirname with per-repo stores. Without this guard,
    // discovery walking up from a cwd that is *not* inside any repo
    // reaches `$HOME`, finds `~/.memhub`, and returns it as a project.
    // `open_project` then sees no `~/.memhub/project.sqlite` and raises
    // `MissingDatabase`, whose remedy ("remove ~/.memhub") would delete
    // the machine-global store. Never treat the global-store dir as a
    // repo project unless a repo DB actually lives alongside it (a real,
    // if unusual, project rooted at `$HOME`).
    let global_memhub_dir = home_dir().ok().map(|h| h.join(GLOBAL_MEMHUB_DIRNAME));

    for candidate in start.ancestors() {
        let paths = ProjectPaths::for_repo_root(candidate);
        let metadata = match fs::symlink_metadata(&paths.memhub_dir) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        if is_global_only_store(&paths, global_memhub_dir.as_deref()) {
            continue;
        }
        return Ok((paths, metadata));
    }

    Err(MemhubError::NotInitialized {
        start: start.to_path_buf(),
    })
}

/// A checkout can have a tracked sample and an independent code cache without
/// having its own memory store. Any other entry could be local recovery state.
fn is_checkout_metadata_only(paths: &ProjectPaths, metadata: &fs::Metadata) -> Result<bool> {
    use crate::fs_identity::is_link_or_reparse_point;

    if !metadata.is_dir()
        || is_link_or_reparse_point(metadata)
        || paths.db_path.try_exists()?
        || paths.config_path.try_exists()?
    {
        return Ok(false);
    }
    let mut found_checkout_metadata = false;
    for entry in fs::read_dir(&paths.memhub_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let index_suffix = name
            .to_str()
            .and_then(|name| name.strip_prefix(crate::code_index::CODE_INDEX_DB_FILENAME));
        if name != CONFIG_EXAMPLE_FILENAME
            && !matches!(index_suffix, Some("" | "-wal" | "-shm" | "-journal"))
        {
            return Ok(false);
        }
        let metadata = entry.metadata()?;
        if !metadata.is_file() || is_link_or_reparse_point(&metadata) {
            return Ok(false);
        }
        found_checkout_metadata = true;
    }
    Ok(found_checkout_metadata)
}

/// True iff `paths` points at the machine-global store directory and
/// that directory holds *only* the global store (no repo
/// `project.sqlite`). Such a dir must be skipped by project discovery
/// so it is never mistaken for — or destructively "recovered" as — a
/// per-repo project.
fn is_global_only_store(paths: &ProjectPaths, global_memhub_dir: Option<&Path>) -> bool {
    let Some(global_dir) = global_memhub_dir else {
        return false;
    };
    same_dir(&paths.memhub_dir, global_dir) && !paths.db_path.exists()
}

/// Path equality that tolerates relative/symlinked inputs by
/// canonicalizing when possible, falling back to literal comparison.
fn same_dir(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

fn ensure_gitignore(repo_root: &Path) -> Result<bool> {
    let gitignore_path = repo_root.join(".gitignore");
    let entries = [
        ".memhub/",
        "agent_docs/PROJECT.md",
        "agent_docs/PROJECT_LEDGER.md",
    ];

    let existing = if gitignore_path.exists() {
        fs::read_to_string(&gitignore_path)?
    } else {
        String::new()
    };

    let existing_entries: Vec<_> = existing.lines().map(normalize_gitignore_entry).collect();
    let missing: Vec<_> = entries
        .iter()
        .copied()
        .filter(|entry| {
            !existing_entries
                .iter()
                .any(|line| line == &normalize_gitignore_entry(entry))
        })
        .collect();

    if missing.is_empty() {
        return Ok(false);
    }

    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    for entry in missing {
        updated.push_str(entry);
        updated.push('\n');
    }

    fs::write(gitignore_path, updated)?;
    Ok(true)
}

fn normalize_gitignore_entry(entry: &str) -> String {
    entry.trim().trim_matches('/').to_string()
}

pub fn log_write(
    conn: &Connection,
    actor: &str,
    table_name: &str,
    row_id: Option<i64>,
    action: &str,
    reason: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO writes_log(project_id, actor, table_name, row_id, action, reason)
         VALUES (1, ?1, ?2, ?3, ?4, ?5)",
        params![actor, table_name, row_id, action, reason],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    thread_local! {
        static BEFORE_BACKUP_PUBLISH: std::cell::Cell<Option<fn(&Path)>> =
            const { std::cell::Cell::new(None) };
    }

    pub(super) fn before_backup_publish(tmp: &Path) {
        if let Some(hook) = BEFORE_BACKUP_PUBLISH.with(|h| h.take()) {
            hook(tmp);
        }
    }

    pub(super) fn fail_next_backup_publish() {
        BEFORE_BACKUP_PUBLISH.with(|h| {
            h.set(Some(|tmp| {
                fs::remove_file(tmp).expect("remove completed temp")
            }))
        });
    }

    #[test]
    fn bound_transcript_memory_does_not_rediscover_an_ancestor() {
        let temp = tempdir().unwrap();
        let parent_metadata = temp.path().join(MEMHUB_DIR);
        fs::create_dir(&parent_metadata).unwrap();
        fs::write(parent_metadata.join(CONFIG_FILENAME), "").unwrap();
        let bound = temp.path().join("worktree");
        let paths = ProjectPaths::for_repo_root(&bound);
        fs::create_dir(&bound).unwrap();
        assert_eq!(
            discover_project_paths(&bound).unwrap().repo_root,
            temp.path()
        );

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let result = runtime.block_on(with_bound_project_roots(&bound, &bound, async {
            open_project(&bound)
        }));
        assert!(matches!(
            result,
            Err(MemhubError::MissingDatabase { db_path, .. }) if db_path == paths.db_path
        ));
    }

    #[test]
    fn open_connection_sets_synchronous_normal() {
        // D5/Q35: WAL is paired with `synchronous = NORMAL` (decision 140)
        // rather than the SQLite default FULL, dropping one fsync per
        // commit. 1 is SQLite's integer encoding for NORMAL. This covers
        // both the main repo DB and the machine-global store, which open
        // through this same `open_connection` path.
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("project.sqlite");
        let conn = open_connection(&path).expect("open");

        let synchronous: i64 = conn
            .query_row("PRAGMA synchronous", [], |row| row.get(0))
            .expect("query synchronous pragma");
        assert_eq!(synchronous, 1, "expected synchronous = NORMAL (1)");
    }

    /// Issue #407: the sync adopt and import backups share this helper. A
    /// copy that fails (here `VACUUM INTO` refusing inside a transaction)
    /// keeps the earlier copy in the slot and leaves no temp file.
    #[test]
    fn failed_backup_copy_keeps_the_earlier_slot() {
        let temp = tempdir().expect("tempdir");
        let conn = open_connection(&temp.path().join("project.sqlite")).expect("open");
        let slot = temp.path().join("backups").join("last-replaced.sqlite");
        fs::create_dir_all(slot.parent().unwrap()).expect("mkdir");
        fs::write(&slot, "an earlier copy").expect("seed slot");

        conn.execute_batch("BEGIN").expect("begin");
        let err = write_backup_slot(&conn, &slot).expect_err("copy must fail");
        assert!(matches!(&err, MemhubError::BackupFailed { path, .. } if *path == slot));
        assert_eq!(fs::read_to_string(&slot).unwrap(), "an earlier copy");
        assert_eq!(fs::read_dir(slot.parent().unwrap()).unwrap().count(), 1);

        conn.execute_batch("ROLLBACK").expect("rollback");
        write_backup_slot(&conn, &slot).expect("copy succeeds");
        assert!(fs::read(&slot).unwrap().starts_with(b"SQLite format 3\0"));
        assert_eq!(fs::read_dir(slot.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn reused_backup_temp_name_is_removed_before_copy() {
        let temp = tempdir().expect("tempdir");
        let conn = open_connection(&temp.path().join("project.sqlite")).expect("open");
        let slot = temp.path().join("backups").join("last-replaced.sqlite");
        fs::create_dir_all(slot.parent().unwrap()).expect("mkdir");
        let prefix = ".last-replaced.sqlite.";
        let tmp = slot.with_file_name(format!("{prefix}reused.tmp"));
        fs::write(&tmp, "stale").expect("plant exact temp");

        write_backup_slot_to_temp(&conn, &slot, &tmp, prefix).expect("copy");

        assert!(fs::read(&slot).unwrap().starts_with(b"SQLite format 3\0"));
        assert_eq!(fs::read_dir(slot.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn failed_backup_publish_keeps_the_earlier_slot() {
        let temp = tempdir().expect("tempdir");
        let conn = open_connection(&temp.path().join("project.sqlite")).expect("open");
        let slot = temp.path().join("backups").join("last-replaced.sqlite");
        fs::create_dir_all(slot.parent().unwrap()).expect("mkdir");
        fs::write(&slot, "an earlier copy").expect("seed slot");

        fail_next_backup_publish();
        let err = write_backup_slot(&conn, &slot).expect_err("publish must fail");

        assert!(BEFORE_BACKUP_PUBLISH.with(|h| h.get().is_none()));
        assert!(matches!(&err, MemhubError::BackupFailed { path, .. } if *path == slot));
        assert_eq!(fs::read_to_string(&slot).unwrap(), "an earlier copy");
        assert_eq!(fs::read_dir(slot.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn independent_backup_reader_has_a_bounded_busy_timeout() {
        let temp = tempdir().expect("tempdir");
        let db_path = temp.path().join("project.sqlite");
        let _writer = open_connection(&db_path).expect("open");
        let slot = temp.path().join("backups").join("last-replaced.sqlite");

        let reader = open_backup_reader(&db_path, &slot).expect("reader");
        let timeout_ms: i64 = reader
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .expect("query timeout");

        assert_eq!(timeout_ms, BACKUP_READER_BUSY_TIMEOUT.as_millis() as i64);
    }
}
