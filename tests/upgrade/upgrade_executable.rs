//! Run the real CLI and migrations on disposable Windows paths. Only the
//! cargo build is substituted, so there is no network or second Memhub build.

use std::fs::{self, File};
use std::io::Write;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use rusqlite::Connection;
use serde_json::Value;
use tempfile::{TempDir, tempdir};

const BUILT: &str = env!("CARGO_BIN_EXE_memhub");
const PROBE: &str = "0010_embeddings_delete_triggers";

struct Fixture {
    scratch: TempDir,
    source: PathBuf,
    home: PathBuf,
    portable: PathBuf,
    cargo: PathBuf,
    database: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let scratch = tempdir().unwrap();
        let source = scratch.path().join("source");
        let home = scratch.path().join("home");
        let portable = scratch.path().join("portable").join("memhub.exe");
        let cargo = home.join(".cargo").join("bin").join("memhub.exe");
        for dir in [
            &source,
            &home,
            portable.parent().unwrap(),
            cargo.parent().unwrap(),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(source.join("Cargo.toml"), "[package]\nname = 'memhub'\n").unwrap();
        let database = source.join(".memhub").join("project.sqlite");
        Self {
            scratch,
            source,
            home,
            portable,
            cargo,
            database,
        }
    }

    fn command(&self, binary: impl AsRef<Path>) -> Command {
        let mut cmd = Command::new(binary.as_ref());
        cmd.current_dir(&self.source)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("CARGO_HOME", self.home.join(".cargo"))
            .env("TEMP", self.scratch.path())
            .env("TMP", self.scratch.path())
            .env(
                "PATH",
                std::env::join_paths([
                    self.portable.parent().unwrap(),
                    self.cargo.parent().unwrap(),
                    self.scratch.path(),
                ])
                .unwrap(),
            )
            .env("PATHEXT", ".exe;.cmd")
            .env_remove("CARGO_INSTALL_ROOT")
            .env_remove("MEMHUB_UPGRADE_FRESH_BUILD")
            .env("MEMHUB_LOG", "off")
            .env("UPGRADE_TEST_BUILD", BUILT)
            .env("UPGRADE_TEST_ROOT", self.scratch.path());
        cmd
    }

    fn upgrade(&self, binary: impl AsRef<Path>) -> Command {
        let mut cmd = self.command(binary);
        cmd.args([
            "upgrade",
            "--no-hooks",
            "--no-skills",
            "--no-gc",
            "--no-prune-scan",
        ]);
        cmd
    }

    fn prepare_db(&self) {
        assert_ok(self.command(BUILT).arg("init").output().unwrap());
        let cfg = self.database.with_file_name("config.toml");
        fs::write(
            &cfg,
            fs::read_to_string(&cfg)
                .unwrap()
                .replace("mode = \"hybrid\"", "mode = \"fts\""),
        )
        .unwrap();
        let conn = Connection::open(&self.database).unwrap();
        assert_eq!(
            conn.execute("DELETE FROM schema_migrations WHERE version = ?1", [PROBE])
                .unwrap(),
            1
        );
    }

    fn migrated(&self) -> bool {
        Connection::open_with_flags(&self.database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE version = ?1)",
                [PROBE],
                |r| r.get(0),
            )
            .unwrap()
    }

    fn stub_cargo(&self) {
        let stub = self.scratch.path().join("cargo.rs");
        fs::write(&stub, r#"
            use std::{env, fs, path::PathBuf};
            fn main() {
                let args: Vec<_> = env::args_os().skip(1).collect();
                assert_eq!(&args[..5], ["install", "--path", ".", "--locked", "--root"]);
                assert_eq!(args[6], "--target-dir");
                let root = PathBuf::from(env::var_os("UPGRADE_TEST_ROOT").unwrap());
                let install = PathBuf::from(&args[5]);
                let target = PathBuf::from(&args[7]);
                assert!(install.starts_with(&root) && target.starts_with(&root));
                fs::write(root.join("build-ran"), b"yes").unwrap();
                if env::var_os("UPGRADE_TEST_FAIL_BUILD").is_some() {
                    std::process::exit(2);
                }
                fs::create_dir_all(install.join("bin")).unwrap();
                fs::copy(env::var_os("UPGRADE_TEST_BUILD").unwrap(), install.join("bin/memhub.exe")).unwrap();
            }
        "#).unwrap();
        assert_ok(
            Command::new("rustc")
                .arg(&stub)
                .arg("-o")
                .arg(self.scratch.path().join("cargo.exe"))
                .output()
                .unwrap(),
        );
    }
}

fn assert_ok(out: Output) -> String {
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn assert_refused(out: Output, message: &str) {
    assert!(!out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(message),
        "{out:?}"
    );
}

#[test]
fn portable_upgrade_checks_approval_replacement_and_real_migration() {
    let f = Fixture::new();
    f.prepare_db();
    f.stub_cargo();
    fs::copy(BUILT, &f.portable).unwrap();
    // PE images allow an overlay. The old copy remains runnable, but has
    // observably different bytes from the new build.
    File::options()
        .append(true)
        .open(&f.portable)
        .unwrap()
        .write_all(b"prior portable build")
        .unwrap();
    fs::copy(&f.portable, &f.cargo).unwrap();
    let old = fs::read(&f.portable).unwrap();
    let original_db = fs::read(&f.database).unwrap();
    let unchanged = || {
        assert!(
            fs::read(&f.portable).unwrap() == old,
            "portable bytes changed"
        );
        assert!(fs::read(&f.cargo).unwrap() == old, "Cargo bytes changed");
        assert!(!f.migrated(), "a migration ran before verified replacement");
        assert!(
            fs::read(&f.database).unwrap() == original_db,
            "database bytes changed"
        );
    };

    let text = assert_ok(
        f.upgrade(BUILT)
            .args(["--dry-run", "--json"])
            .output()
            .unwrap(),
    );
    let preview: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(preview["path_executable"], f.portable.to_str().unwrap());
    assert_eq!(preview["cargo_destination"], f.cargo.to_str().unwrap());
    assert_eq!(
        preview["needs_path_approval"], true,
        "equal bytes aren't equal identity"
    );
    assert_refused(
        f.upgrade(&f.portable)
            .arg("--allow-self-stage")
            .output()
            .unwrap(),
        "not approved",
    );
    assert!(!f.scratch.path().join("build-ran").exists());
    assert!(!f.home.join(".memhub/last_upgrade.json").exists());
    unchanged();

    assert_refused(
        f.upgrade(&f.portable).arg("--finish").output().unwrap(),
        "lacks a fresh build",
    );
    assert_refused(
        f.upgrade(&f.portable)
            .arg("--finish")
            .env("MEMHUB_UPGRADE_FRESH_BUILD", BUILT)
            .output()
            .unwrap(),
        "does not match the fresh build",
    );
    unchanged();

    assert_refused(
        f.upgrade(BUILT)
            .arg("--yes")
            .env("UPGRADE_TEST_FAIL_BUILD", "1")
            .output()
            .unwrap(),
        "build/install failed",
    );
    unchanged();

    // Allow reading/identity checks, but deny FILE_SHARE_DELETE so the
    // same-directory replacement itself (not the build) fails.
    let locked = File::options()
        .read(true)
        .share_mode(1 | 2)
        .open(&f.portable)
        .unwrap();
    assert_refused(
        f.upgrade(BUILT).arg("--yes").output().unwrap(),
        "could not replace",
    );
    unchanged();
    drop(locked);
    assert_ok(f.command(&f.portable).arg("--version").output().unwrap());

    // Invoke the portable copy itself, exercising the Windows self-stage.
    // The staged process inherits stdout, so the capture includes its result.
    let staged = f
        .upgrade(&f.portable)
        .args(["--yes", "--allow-self-stage"])
        .output()
        .unwrap();
    assert_eq!(staged.status.code(), Some(3), "{staged:?}");
    let finished = assert_ok(f.upgrade(BUILT).arg("--verify-last").output().unwrap());
    assert!(finished.contains("SUCCESS"), "{staged:?}");
    assert!(
        String::from_utf8_lossy(&staged.stdout).contains("Restart running hosts"),
        "{staged:?}"
    );
    assert!(
        fs::read(&f.portable).unwrap() == fs::read(BUILT).unwrap(),
        "PATH bytes are not the fresh build"
    );
    assert!(
        fs::read(&f.cargo).unwrap() == old,
        "distinct Cargo binary changed"
    );
    assert!(
        f.migrated(),
        "real migrate phase did not replay the missing migration"
    );
}

#[test]
fn hard_link_identity_needs_no_mismatch_approval_and_launcher_is_never_replaced() {
    let f = Fixture::new();
    fs::copy(BUILT, &f.cargo).unwrap();
    fs::hard_link(&f.cargo, &f.portable).unwrap();
    let output = assert_ok(
        f.upgrade(BUILT)
            .args(["--dry-run", "--json"])
            .output()
            .unwrap(),
    );
    assert_eq!(
        serde_json::from_str::<Value>(&output).unwrap()["needs_path_approval"],
        false
    );

    fs::remove_file(&f.cargo).unwrap();
    let output = assert_ok(
        f.upgrade(BUILT)
            .args(["--dry-run", "--json"])
            .output()
            .unwrap(),
    );
    let preview = serde_json::from_str::<Value>(&output).unwrap();
    assert_eq!(preview["needs_path_approval"], true);
    assert_eq!(
        preview["path_shadow"],
        "Cargo copy not found; approval required"
    );
    assert!(!f.cargo.exists());
    fs::hard_link(&f.portable, &f.cargo).unwrap();

    // A launcher in the earlier directory must not be skipped in favor of
    // the real Cargo executable later on PATH, even with --yes.
    fs::remove_file(&f.portable).unwrap();
    let launcher = f.portable.with_extension("cmd");
    fs::write(&launcher, b"@echo off\r\n").unwrap();
    assert_refused(
        f.upgrade(BUILT).arg("--yes").output().unwrap(),
        "launchers are never replaced",
    );
    assert_eq!(fs::read(launcher).unwrap(), b"@echo off\r\n");
    assert!(!f.home.join(".memhub").exists());

    // A file with the executable name but script bytes is also rejected.
    fs::write(&f.portable, b"@echo off\r\n").unwrap();
    assert_refused(
        f.upgrade(BUILT).arg("--yes").output().unwrap(),
        "launchers are never replaced",
    );
    assert_eq!(fs::read(&f.portable).unwrap(), b"@echo off\r\n");
}
