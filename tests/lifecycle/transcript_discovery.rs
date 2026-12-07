//! Real CLI lookups with disposable homes; never read personal session folders.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use memhub::config::ProjectConfig;
use rusqlite::Connection;
use serde_json::Value;
use tempfile::TempDir;

struct Fixture {
    temp: TempDir,
    home: PathBuf,
    repo: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let repo = temp.path().join("checkout-before");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&repo).unwrap();
        let fixture = Self { temp, home, repo };
        fixture.ok(&["init"]);
        let mut cfg = fixture.config();
        cfg.retrieval.mode = memhub::config::RetrievalMode::Fts;
        cfg.wrap_up.transcript_retention_days = 0;
        cfg.metrics.retention_days = 0;
        cfg.save(&fixture.config_path()).unwrap();
        fixture
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_from(&self.repo, args)
    }

    fn run_from(&self, start: &Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_memhub"))
            .current_dir(start)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("MEMHUB_LOG", "off")
            .args(args)
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> Vec<u8> {
        self.ok_from(&self.repo, args)
    }

    fn ok_from(&self, start: &Path, args: &[&str]) -> Vec<u8> {
        let out = self.run_from(start, args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    }

    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_slice(&self.ok(args)).unwrap()
    }

    fn config_path(&self) -> PathBuf {
        self.repo.join(".memhub/config.toml")
    }

    fn config(&self) -> ProjectConfig {
        ProjectConfig::load(&self.config_path()).unwrap()
    }

    fn set_override(&self, dir: &Path) {
        let mut cfg = self.config();
        cfg.metrics.claude_transcripts_dir = dir.to_str().unwrap().to_string();
        cfg.save(&self.config_path()).unwrap();
    }

    fn automatic_dir(&self) -> PathBuf {
        let name = self.repo.file_name().unwrap().to_str().unwrap();
        claude_fixture_dir(&self.home, self.temp.path(), &format!("-{name}"))
    }

    fn move_checkout(&mut self) {
        let moved = self.temp.path().join("checkout-after");
        fs::rename(&self.repo, &moved).unwrap();
        self.repo = moved;
    }

    fn seed_git(&self) {
        use super::mcp_protocol::git;

        git(&self.repo, &["init"]);
        let example = ".memhub/config.example.toml";
        fs::copy(self.config_path(), self.repo.join(example)).unwrap();
        git(&self.repo, &["add", ".gitignore"]);
        git(&self.repo, &["add", "-f", example]);
        git(
            &self.repo,
            &[
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@test.invalid",
                "commit",
                "-m",
                "fixture",
            ],
        );
    }

    fn nested_checkout(&self) -> PathBuf {
        use super::mcp_protocol::git;

        self.seed_git();
        let worktree = self.repo.join(".claude/worktrees/topic_fix");
        git(
            &self.repo,
            &[
                "worktree",
                "add",
                "--detach",
                worktree.to_str().unwrap(),
                "HEAD",
            ],
        );
        let subdir = worktree.join("src");
        fs::create_dir(&subdir).unwrap();
        subdir
    }

    fn independent_checkout_without_metadata(&self) -> PathBuf {
        self.seed_git();
        let checkout = self.repo.join("independent");
        let subdir = checkout.join("src");
        fs::create_dir_all(&subdir).unwrap();
        super::mcp_protocol::git(&checkout, &["init"]);
        assert!(!checkout.join(".memhub").exists());
        subdir
    }

    fn worktree_automatic_dir(&self) -> PathBuf {
        claude_fixture_dir(
            &self.home,
            self.temp.path(),
            "-checkout-before--claude-worktrees-topic-fix",
        )
    }

    fn archive(&self, session: &str, dir: &Path) -> PathBuf {
        let result = self.json(&[
            "transcript",
            "archive",
            "--agent",
            "claude",
            "--session-id",
            session,
            "--yes",
            "--json",
        ]);
        let report = &result["transcript_archive"];
        assert_eq!(
            Path::new(report["source_path"].as_str().unwrap()),
            dir.join(format!("{session}.jsonl"))
        );
        let archive = PathBuf::from(report["archive_path"].as_str().unwrap());
        assert_eq!(
            zstd::decode_all(fs::File::open(&archive).unwrap()).unwrap(),
            fs::read(dir.join(format!("{session}.jsonl"))).unwrap()
        );
        archive
    }

    fn missing_archive(&self, session: &str, dir: &Path) {
        let out = self.run(&[
            "transcript",
            "archive",
            "--agent",
            "claude",
            "--session-id",
            session,
            "--yes",
        ]);
        assert!(!out.status.success());
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(error.contains("no Claude transcript found"), "{error}");
        assert!(error.contains(dir.to_str().unwrap()), "{error}");
    }

    fn db(&self) -> Connection {
        Connection::open(self.repo.join(".memhub/project.sqlite")).unwrap()
    }

    fn db_bytes(&self) -> Vec<u8> {
        fs::read(self.repo.join(".memhub/project.sqlite")).unwrap()
    }

    fn historical_row(&self) -> String {
        self.db()
            .query_row(
                "SELECT json_array(id, session_id, agent, source_path, archive_path,
                source_bytes, archive_bytes, created_at)
             FROM session_transcripts WHERE session_id = 'history'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn enable_metrics(&self) {
        #[cfg(feature = "metrics")]
        {
            let before = self.config().metrics.claude_transcripts_dir;
            let result = self.json(&["metrics", "enable", "--json"]);
            assert_eq!(self.config().metrics.claude_transcripts_dir, before);
            assert_eq!(result["claude_transcripts_dir"], before);
            let detected = before.is_empty() && self.automatic_dir().is_dir();
            assert_eq!(result["auto_detected"], detected);
            if detected {
                assert_eq!(
                    Path::new(result["auto_detected_dir"].as_str().unwrap()),
                    self.automatic_dir()
                );
            } else {
                assert!(result["auto_detected_dir"].is_null());
            }
        }
    }

    fn assert_metrics(&self, expected: &[(&str, i64)]) {
        #[cfg(feature = "metrics")]
        {
            let status = self.json(&["metrics", "status", "--json"]);
            assert_eq!(status["stats"]["session_rows"], expected.len());
            let configured = self.config().metrics.claude_transcripts_dir;
            let resolved = if configured.is_empty() {
                self.automatic_dir()
            } else {
                PathBuf::from(configured)
            };
            assert_eq!(
                Path::new(status["resolved_claude_transcripts_dir"].as_str().unwrap()),
                resolved
            );
            let doctor = self.json(&["doctor", "--json"]);
            let health = doctor["doctor"]["checks"]
                .as_array()
                .unwrap()
                .iter()
                .find(|check| check["id"] == "metrics_health")
                .unwrap();
            assert_eq!(
                health["status"],
                if resolved.is_dir() { "ok" } else { "warn" }
            );
            let db = self.db();
            for (session, tokens) in expected {
                let actual: (String, i64) = db
                    .query_row(
                        "SELECT agent, input_tokens FROM session_metrics WHERE session_id = ?1",
                        [session],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .unwrap();
                assert_eq!(actual, ("claude-code".to_string(), *tokens));
            }
        }
        #[cfg(not(feature = "metrics"))]
        let _ = expected;
    }
}

// Only the temp root is dynamic. Each caller supplies the expected fixture suffix.
pub(super) fn claude_fixture_dir(home: &Path, temp_root: &Path, suffix: &str) -> PathBuf {
    let root = temp_root.canonicalize().unwrap();
    let root = root.to_str().unwrap();
    let prefix = root
        .strip_prefix(r"\\?\")
        .unwrap_or(root)
        .split(|c: char| !c.is_ascii_alphanumeric())
        .collect::<Vec<_>>()
        .join("-");
    assert!((prefix.len() + suffix.len()) <= 200);
    home.join(".claude/projects")
        .join(format!("{prefix}{suffix}"))
}

pub(super) fn session(dir: &Path, id: &str, input: i64) -> Vec<u8> {
    fs::create_dir_all(dir).unwrap();
    let body = format!(
        "{{\"type\":\"assistant\",\"timestamp\":\"2026-01-01T09:00:00Z\",\
         \"sessionId\":\"{id}\",\"message\":{{\"usage\":{{\"input_tokens\":{input},\
         \"output_tokens\":2}}}}}}\n"
    )
    .into_bytes();
    fs::write(dir.join(format!("{id}.jsonl")), &body).unwrap();
    body
}

#[cfg(windows)]
#[test]
fn transcript_reset_write_error_preserves_handwritten_config_and_database() {
    use std::os::windows::fs::OpenOptionsExt;

    let mut f = Fixture::new();
    f.set_override(&f.automatic_dir());
    f.move_checkout();
    let handwritten = fs::read_to_string(f.config_path()).unwrap()
        + "\n# Keep this handwritten setting.\n[future]\nlabel = 'unchanged'\n";
    fs::write(f.config_path(), &handwritten).unwrap();
    let db_before = f.db_bytes();
    let _lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(f.config_path())
        .unwrap();
    let failed = f.run(&["transcript", "discover", "--yes", "--json"]);
    assert!(!failed.status.success());
    assert_eq!(fs::read_to_string(f.config_path()).unwrap(), handwritten);
    assert_eq!(f.db_bytes(), db_before);
    assert!(fs::read_dir(f.repo.join(".memhub")).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".memhub-tmp")
    }));
}

#[test]
fn transcript_session_scraper_nested_git_worktree_uses_invoking_checkout_not_memory_root() {
    let f = Fixture::new();
    let subdir = f.nested_checkout();
    let metadata = subdir.parent().unwrap().join(".memhub");
    let example_before = fs::read(metadata.join("config.example.toml")).unwrap();
    let old = f.automatic_dir();
    let new = f.worktree_automatic_dir();
    let history = session(&old, "primary-only", 99);
    f.set_override(&old);
    let before = fs::read(f.config_path()).unwrap();
    let db_before = f.db_bytes();
    let run = |args: &[&str]| {
        let out = f.run_from(&subdir, args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    assert_eq!(
        run(&["transcript", "discover", "--json"])["transcript_discovery"]["automatic_dir"]
            .as_str(),
        new.to_str()
    );
    run(&["code", "index", "--json"]);
    let cache = metadata.join("code_index.sqlite");
    let cache_before = fs::read(&cache).unwrap();
    let preview = run(&["transcript", "discover", "--json"]);
    assert_eq!(
        preview["transcript_discovery"]["configured_dir"].as_str(),
        old.to_str()
    );
    assert_eq!(
        preview["transcript_discovery"]["automatic_dir"].as_str(),
        new.to_str()
    );
    assert_eq!(preview["transcript_discovery"]["can_use_automatic"], true);
    assert_eq!(fs::read(f.config_path()).unwrap(), before);
    assert_eq!(f.db_bytes(), db_before);
    assert!(!new.exists());
    assert_eq!(
        run(&["transcript", "discover", "--yes", "--json"])["transcript_discovery"]["switched"],
        true
    );
    #[cfg(feature = "metrics")]
    {
        let out = f.run_from(&subdir, &["metrics", "enable"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("will check again automatically"));
        let enabled = run(&["metrics", "enable", "--json"]);
        assert_eq!(enabled["auto_detected"], false);
        assert!(enabled["auto_detected_dir"].is_null());
    }
    let out = f.run_from(
        &subdir,
        &[
            "transcript",
            "archive",
            "--agent",
            "claude",
            "--session-id",
            "primary-only",
            "--yes",
        ],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains(new.to_str().unwrap()));
    let body = session(&new, "worktree-only", 7);
    let archived = run(&[
        "transcript",
        "archive",
        "--agent",
        "claude",
        "--session-id",
        "worktree-only",
        "--yes",
        "--json",
    ]);
    let report = &archived["transcript_archive"];
    assert_eq!(
        Path::new(report["source_path"].as_str().unwrap()),
        new.join("worktree-only.jsonl")
    );
    let archive = Path::new(report["archive_path"].as_str().unwrap());
    let expected_dir = f
        .repo
        .canonicalize()
        .unwrap()
        .join(".memhub")
        .join("transcripts");
    assert_eq!(
        archive.canonicalize().unwrap().parent(),
        Some(expected_dir.as_path())
    );
    assert_eq!(
        zstd::decode_all(fs::File::open(archive).unwrap()).unwrap(),
        body
    );
    #[cfg(feature = "metrics")]
    {
        let status = run(&["metrics", "status", "--json"]);
        assert_eq!(status["stats"]["session_rows"], 1);
        assert_eq!(
            status["resolved_claude_transcripts_dir"].as_str(),
            new.to_str()
        );
        let enabled = run(&["metrics", "enable", "--json"]);
        assert_eq!(enabled["auto_detected"], true);
        assert_eq!(
            f.db()
                .query_row(
                    "SELECT session_id, input_tokens FROM session_metrics",
                    [],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                )
                .unwrap(),
            ("worktree-only".to_string(), 7)
        );
    }
    assert_eq!(fs::read(old.join("primary-only.jsonl")).unwrap(), history);
    assert!(!metadata.join("config.toml").exists());
    assert!(!metadata.join("project.sqlite").exists());
    assert_eq!(fs::read(cache).unwrap(), cache_before);
    assert_eq!(
        fs::read(metadata.join("config.example.toml")).unwrap(),
        example_before
    );
}

#[cfg(feature = "metrics")]
#[test]
fn session_scraper_cli_sync_adopt_reopens_the_shared_store_for_the_invoking_checkout() {
    let local = Fixture::new();
    let source = Fixture::new();
    let drive = local.temp.path().join("drive");
    for f in [&local, &source] {
        let mut config = f.config();
        config.sync.enabled = true;
        config.sync.project_id = "transcript-adopt-test".into();
        config.sync.drive_subpath = drive.to_str().unwrap().into();
        config.save(&f.config_path()).unwrap();
    }
    let subdir = local.nested_checkout();
    source.ok(&["fact", "add", "from-snapshot", "remote content"]);
    source.ok(&["sync", "snapshot"]);
    local.ok(&["fact", "add", "before-restore", "local content"]);
    local.enable_metrics();
    let primary_dir = local.automatic_dir();
    let worktree_dir = local.worktree_automatic_dir();
    let primary = session(&primary_dir, "primary-only", 99);
    let worktree = session(&worktree_dir, "worktree-only", 7);

    // Use the CLI's default Drive path (another maintained open) and inspect
    // SQLite directly afterwards so verification cannot trigger another scrape.
    let out = local.run_from(&subdir, &["sync", "adopt", "--yes", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let adopted: Value = serde_json::from_slice(&out.stdout).unwrap();
    let backup = Path::new(adopted["backup_path"].as_str().unwrap());
    assert_eq!(
        backup.canonicalize().unwrap(),
        local
            .repo
            .canonicalize()
            .unwrap()
            .join(".memhub/backups/sync/last-replaced.sqlite")
    );
    let fact = |db: &Connection| {
        db.query_row("SELECT key FROM facts", [], |r| r.get::<_, String>(0))
            .unwrap()
    };
    assert_eq!(fact(&local.db()), "from-snapshot");
    assert_eq!(fact(&Connection::open(backup).unwrap()), "before-restore");
    let sessions = |db: &Connection| {
        db.prepare("SELECT session_id, input_tokens FROM session_metrics ORDER BY session_id")
            .unwrap()
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    let expected = [("worktree-only".to_string(), 7)];
    assert_eq!(sessions(&Connection::open(backup).unwrap()), expected);
    assert_eq!(sessions(&local.db()), expected);
    assert_eq!(
        fs::read(primary_dir.join("primary-only.jsonl")).unwrap(),
        primary
    );
    assert_eq!(
        fs::read(worktree_dir.join("worktree-only.jsonl")).unwrap(),
        worktree
    );
}

#[test]
fn transcript_cli_does_not_bypass_damaged_local_memory() {
    let f = Fixture::new();
    let subdir = f.nested_checkout();
    let metadata = subdir.parent().unwrap().join(".memhub");
    for marker in ["config.toml", "project.sqlite-wal"] {
        let marker = metadata.join(marker);
        fs::write(&marker, "").unwrap();
        assert_local_missing_database(f.run_from(&subdir, &["status", "--json"]), &metadata);
        fs::remove_file(marker).unwrap();
    }
}

fn assert_local_missing_database(out: Output, metadata: &Path) {
    assert!(
        !out.status.success(),
        "opened parent memory: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let error = String::from_utf8_lossy(&out.stderr);
    let (missing, _) = error
        .split_once("memhub database missing at ")
        .and_then(|(_, rest)| rest.split_once(" but "))
        .unwrap_or_else(|| panic!("{error}"));
    let missing = Path::new(missing);
    assert_eq!(
        missing.parent().unwrap().canonicalize().unwrap(),
        metadata.canonicalize().unwrap()
    );
    assert_eq!(missing.file_name().unwrap(), "project.sqlite");
}

#[test]
fn transcript_session_scraper_independent_nested_clone_cannot_open_parent_store() {
    use super::mcp_protocol::git;

    let f = Fixture::new();
    f.seed_git();
    f.ok(&["fact", "add", "parent-only", "keep this fact"]);
    f.enable_metrics();
    // Cloning the same commits still creates an independent Git common directory.
    git(&f.repo, &["clone", "--local", ".", "independent"]);
    let clone = f.repo.join("independent");
    let clone_dir = claude_fixture_dir(&f.home, f.temp.path(), "-checkout-before-independent");
    session(&clone_dir, "clone-only", 99);
    let db_before = f.db_bytes();
    let config_before = fs::read(f.config_path()).unwrap();

    let write = f.run_from(&clone, &["fact", "add", "clone-only", "not a parent fact"]);
    let status = f.run_from(&clone, &["status", "--json"]);
    for out in [write, status] {
        assert_local_missing_database(out, &clone.join(".memhub"));
    }
    assert_eq!(f.db_bytes(), db_before);
    assert_eq!(fs::read(f.config_path()).unwrap(), config_before);
    assert!(!clone.join(".memhub/project.sqlite").exists());
}

#[test]
fn transcript_archive_cannot_copy_from_independent_checkout_without_metadata() {
    let f = Fixture::new();
    let start = f.independent_checkout_without_metadata();
    let dir = claude_fixture_dir(&f.home, f.temp.path(), "-checkout-before-independent");
    let body = session(&dir, "independent-only", 99);
    let out = f.run_from(
        &start,
        &[
            "transcript",
            "archive",
            "--agent",
            "claude",
            "--session-id",
            "independent-only",
            "--yes",
        ],
    );

    let rows: i64 = f
        .db()
        .query_row("SELECT COUNT(*) FROM session_transcripts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 0, "archived a session into the parent database");
    assert!(!f.repo.join(".memhub/transcripts").exists());
    assert_eq!(fs::read(dir.join("independent-only.jsonl")).unwrap(), body);

    f.set_override(&f.automatic_dir());
    let config_before = fs::read(f.config_path()).unwrap();
    let reset = f.run_from(&start, &["transcript", "discover", "--yes"]);
    for refusal in [out, reset] {
        assert!(!refusal.status.success());
        let error = String::from_utf8_lossy(&refusal.stderr);
        assert!(
            error.contains("cannot use automatic Claude transcript discovery"),
            "{error}"
        );
    }
    assert_eq!(fs::read(f.config_path()).unwrap(), config_before);
}

#[cfg(feature = "metrics")]
#[test]
fn transcript_session_scraper_skips_independent_checkout_without_metadata() {
    let f = Fixture::new();
    let start = f.independent_checkout_without_metadata();
    f.enable_metrics();
    let dir = claude_fixture_dir(&f.home, f.temp.path(), "-checkout-before-independent");
    session(&dir, "independent-only", 99);

    for args in [
        ["status", "--json"].as_slice(),
        ["metrics", "rescan", "--json"].as_slice(),
    ] {
        f.ok_from(&start, args);
        let rows: (i64, i64) = f
            .db()
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(input_tokens), 0) FROM session_metrics",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(rows, (0, 0), "{args:?} imported sessions into the parent");
    }
    let out = f.ok_from(&start, &["metrics", "status", "--json"]);
    let metrics: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(
        metrics.get("resolved_claude_transcripts_dir"),
        Some(&Value::Null)
    );
    assert_eq!(metrics["stats"]["session_rows"], 0);
}

#[test]
fn transcript_cli_requires_verifiable_registered_worktree_identity_for_shared_store() {
    let f = Fixture::new();
    let subdir = f.nested_checkout();
    let worktree = subdir.parent().unwrap();
    let gitfile = fs::read(worktree.join(".git")).unwrap();
    let db_before = f.db_bytes();

    for (name, marker) in [
        ("not-registered", gitfile.as_slice()),
        ("missing-gitdir", b"gitdir: unavailable\n".as_slice()),
    ] {
        let checkout = f.repo.join(name);
        let metadata = checkout.join(".memhub");
        fs::create_dir_all(&metadata).unwrap();
        fs::write(checkout.join(".git"), marker).unwrap();
        fs::copy(
            worktree.join(".memhub/config.example.toml"),
            metadata.join("config.example.toml"),
        )
        .unwrap();
        assert_local_missing_database(f.run_from(&checkout, &["status", "--json"]), &metadata);
    }
    assert_eq!(f.db_bytes(), db_before);
}

#[test]
fn transcript_session_scraper_initialized_subproject_uses_its_own_claude_folder() {
    let f = Fixture::new();
    f.seed_git();
    let subproject = f.repo.join("frontend");
    let deeper = subproject.join("src");
    fs::create_dir_all(&deeper).unwrap();
    f.ok_from(&subproject, &["init"]);
    let subproject_config = subproject.join(".memhub/config.toml");
    let mut cfg = ProjectConfig::load(&subproject_config).unwrap();
    cfg.metrics.enabled = true;
    cfg.metrics.retention_days = 0;
    cfg.save(&subproject_config).unwrap();
    let parent = f.automatic_dir();
    let local = claude_fixture_dir(&f.home, f.temp.path(), "-checkout-before-frontend");
    session(&parent, "parent-only", 99);
    let body = session(&local, "frontend-only", 7);
    let parent_before = f.db_bytes();
    let json =
        |cwd: &Path, args: &[&str]| serde_json::from_slice::<Value>(&f.ok_from(cwd, args)).unwrap();

    #[cfg(feature = "metrics")]
    {
        let status = json(&subproject, &["metrics", "status", "--json"]);
        assert_eq!(
            status["resolved_claude_transcripts_dir"].as_str(),
            local.to_str()
        );
        assert_eq!(status["stats"]["session_rows"], 1);
        let db = Connection::open(subproject.join(".memhub/project.sqlite")).unwrap();
        let marker: (String, i64) = db
            .query_row(
                "SELECT session_id, input_tokens FROM session_metrics",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(marker, ("frontend-only".to_string(), 7));
    }
    let archived = json(
        &deeper,
        &[
            "transcript",
            "archive",
            "--agent",
            "claude",
            "--session-id",
            "frontend-only",
            "--yes",
            "--json",
        ],
    );
    let report = &archived["transcript_archive"];
    assert_eq!(
        Path::new(report["source_path"].as_str().unwrap()),
        local.join("frontend-only.jsonl")
    );
    let archive = Path::new(report["archive_path"].as_str().unwrap());
    let archive_dir = subproject
        .canonicalize()
        .unwrap()
        .join(".memhub/transcripts");
    assert_eq!(
        archive.canonicalize().unwrap().parent(),
        Some(archive_dir.as_path())
    );
    assert_eq!(
        zstd::decode_all(fs::File::open(archive).unwrap()).unwrap(),
        body
    );
    assert_eq!(f.db_bytes(), parent_before);
}

#[test]
fn transcript_session_scraper_automatic_follows_move_and_late_folder() {
    let mut f = Fixture::new();
    let old = f.automatic_dir();
    let original = session(&old, "history", 10);
    f.enable_metrics();
    let archive = f.archive("history", &old);
    let archive_name = archive.file_name().unwrap().to_owned();
    let archived_bytes = fs::read(&archive).unwrap();
    let row = f.historical_row();
    f.assert_metrics(&[("history", 10)]);

    f.move_checkout();
    let new = f.automatic_dir();
    assert_ne!(old, new);
    assert!(old.is_dir());
    assert!(!new.exists());
    f.enable_metrics();
    assert!(f.config().metrics.claude_transcripts_dir.is_empty());
    let preview = f.json(&["transcript", "discover", "--json"]);
    assert!(preview["transcript_discovery"]["configured_dir"].is_null());
    assert_eq!(
        preview["transcript_discovery"]["automatic_dir"].as_str(),
        new.to_str()
    );
    session(&old, "old-only", 99);
    f.missing_archive("old-only", &new);
    f.assert_metrics(&[("history", 10)]);

    session(&new, "future", 20);
    f.archive("future", &new);
    f.assert_metrics(&[("history", 10), ("future", 20)]);
    assert!(f.config().metrics.claude_transcripts_dir.is_empty());
    assert_eq!(f.historical_row(), row);
    assert_eq!(fs::read(old.join("history.jsonl")).unwrap(), original);
    assert_eq!(
        fs::read(f.repo.join(".memhub/transcripts").join(archive_name)).unwrap(),
        archived_bytes
    );
}

#[test]
fn transcript_session_scraper_conventional_reset_requires_confirmation_and_preserves_history() {
    let mut f = Fixture::new();
    let old = f.automatic_dir();
    let original = session(&old, "history", 10);
    f.set_override(&old);
    f.enable_metrics();
    let archive = f.archive("history", &old);
    let archive_name = archive.file_name().unwrap().to_owned();
    let archived_bytes = fs::read(archive).unwrap();
    let row = f.historical_row();
    let handwritten = fs::read_to_string(f.config_path()).unwrap().replace(
        "[retrieval.scoring]",
        "[retrieval.scoring]\n# Keep this read-only legacy field.\nstale_penalty = 0.37",
    ) + "\n# Handwritten extension: keep its spacing, quotes and trailing comment.\n[future_settings]\nlabel  = 'claude_transcripts_dir' # not the override\n";
    fs::write(f.config_path(), handwritten).unwrap();
    f.move_checkout();
    let new = f.automatic_dir();
    assert!(old.is_dir());
    assert!(!new.exists());

    let config_before = fs::read(f.config_path()).unwrap();
    let db_before = f.db_bytes();
    session(&old, "old-only", 99);
    let preview = f.json(&["transcript", "discover", "--json"]);
    let report = &preview["transcript_discovery"];
    assert_eq!(report["configured_dir"].as_str(), old.to_str());
    assert_eq!(report["automatic_dir"].as_str(), new.to_str());
    assert_eq!(report["can_use_automatic"], true);
    assert_eq!(report["switched"], false);
    let declined = String::from_utf8(f.ok(&["transcript", "discover"])).unwrap();
    assert!(declined.contains(old.to_str().unwrap()));
    assert!(declined.contains(new.to_str().unwrap()));
    assert!(declined.contains("not created yet"));
    assert!(declined.contains("Setting unchanged"));
    assert!(declined.contains("memhub transcript discover --yes"));
    assert_eq!(fs::read(f.config_path()).unwrap(), config_before);
    assert_eq!(f.db_bytes(), db_before, "preview must not scrape or prune");

    let confirmed = f.json(&["transcript", "discover", "--yes", "--json"]);
    assert_eq!(confirmed["transcript_discovery"]["switched"], true);
    assert!(f.config().metrics.claude_transcripts_dir.is_empty());
    let before = std::str::from_utf8(&config_before).unwrap();
    assert!(before.contains("stale_penalty = 0.37"));
    let old_value = toml::Value::String(old.to_str().unwrap().to_string()).to_string();
    let expected = before.replace(
        &format!("claude_transcripts_dir = {old_value}"),
        "claude_transcripts_dir = \"\"",
    );
    assert_ne!(expected, before);
    assert_eq!(
        fs::read_to_string(f.config_path()).unwrap(),
        expected,
        "only the Claude override value changes"
    );
    assert_eq!(f.db_bytes(), db_before, "switch must not open the DB");
    assert!(!new.exists(), "switch must not create a guessed folder");
    f.missing_archive("old-only", &new);
    f.assert_metrics(&[("history", 10)]);
    session(&new, "future", 20);
    f.archive("future", &new);
    f.assert_metrics(&[("history", 10), ("future", 20)]);
    assert_eq!(f.historical_row(), row);
    assert_eq!(fs::read(old.join("history.jsonl")).unwrap(), original);
    assert!(old.join("old-only.jsonl").is_file());
    assert_eq!(
        fs::read(f.repo.join(".memhub/transcripts").join(archive_name)).unwrap(),
        archived_bytes
    );
}

#[test]
fn transcript_session_scraper_custom_override_survives_move_even_when_missing() {
    let mut f = Fixture::new();
    let custom = f.temp.path().join("custom-sessions");
    f.set_override(&custom);
    session(&f.automatic_dir(), "selected", 99);
    f.enable_metrics();
    f.missing_archive("selected", &custom);
    f.move_checkout();
    session(&f.automatic_dir(), "selected", 999);
    session(&f.automatic_dir(), "automatic-only", 999);
    f.enable_metrics();
    let config_before = fs::read(f.config_path()).unwrap();
    let db_before = f.db_bytes();
    let result = f.json(&["transcript", "discover", "--yes", "--json"]);
    let report = &result["transcript_discovery"];
    assert_eq!(report["configured_dir"].as_str(), custom.to_str());
    assert_eq!(report["can_use_automatic"], false);
    assert_eq!(report["switched"], false);
    assert_eq!(fs::read(f.config_path()).unwrap(), config_before);
    assert_eq!(f.db_bytes(), db_before);
    f.missing_archive("selected", &custom);
    f.assert_metrics(&[]);

    session(&custom, "selected", 5);
    f.archive("selected", &custom);
    f.assert_metrics(&[("selected", 5)]);
    assert_eq!(
        f.config().metrics.claude_transcripts_dir,
        custom.to_str().unwrap()
    );
}
