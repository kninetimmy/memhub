//! Run the real CLI and migrations on disposable Windows paths. Only the
//! cargo build is substituted, so there is no network or second Memhub build.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{Seek, Write};
use std::os::windows::fs::{OpenOptionsExt, symlink_file};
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
        Self::with_portable_dir("portable")
    }

    fn with_portable_dir(dir: &str) -> Self {
        let scratch = tempdir().unwrap();
        let source = scratch.path().join("source");
        let home = scratch.path().join("home");
        let portable = scratch.path().join(dir).join("memhub.exe");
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
            .env("PATHEXT", ".EXE;.CMD")
            .env_remove("CARGO_INSTALL_ROOT")
            .env_remove("MEMHUB_UPGRADE_APPROVED_TARGET")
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
                let root = PathBuf::from(env::var_os("UPGRADE_TEST_ROOT").unwrap());
                if args.first().is_some_and(|arg| arg == "metadata") {
                    assert_eq!(&args[1..], ["--no-deps", "--format-version", "1", "--locked", "--offline"]);
                    fs::write(root.join("metadata-ran"), b"yes").unwrap();
                    let target = env::var_os("UPGRADE_TEST_TARGET_DIR").map(PathBuf::from)
                        .unwrap_or_else(|| env::current_dir().unwrap().join("target"));
                    // This disposable Windows path needs only backslash escaping.
                    println!("{{\"target_directory\":\"{}\"}}", target.display().to_string().replace('\\', "\\\\"));
                    return;
                }
                assert_eq!(args.len(), 6, "staging must not redirect the build cache");
                assert_eq!(&args[..5], ["install", "--path", ".", "--locked", "--root"]);
                let install = PathBuf::from(&args[5]);
                assert!(install.starts_with(&root));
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

fn copy_prior_build(path: &Path) {
    fs::copy(BUILT, path).unwrap();
    // PE images allow an overlay: different bytes, still runnable.
    File::options()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(b"prior portable build")
        .unwrap();
}

fn powershell_first_memhub(f: &Fixture, path: &str) -> PathBuf {
    let powershell = PathBuf::from(std::env::var_os("SystemRoot").unwrap())
        .join("System32/WindowsPowerShell/v1.0/powershell.exe");
    PathBuf::from(assert_ok(
        f.command(powershell)
            .env("PATH", path)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "[Console]::OutputEncoding = [Text.Encoding]::UTF8; \
                 $command = Get-Command memhub -CommandType Application -ErrorAction Stop | \
                 Select-Object -First 1; [Console]::Write($command.Source)",
            ])
            .output()
            .unwrap(),
    ))
}

#[test]
fn portable_upgrade_checks_approval_replacement_and_real_migration() {
    let f = Fixture::new();
    f.prepare_db();
    f.stub_cargo();
    copy_prior_build(&f.portable);
    fs::copy(&f.portable, &f.cargo).unwrap();
    let old = fs::read(&f.portable).unwrap();
    let original_db = fs::read(&f.database).unwrap();
    let stale_shim = f.scratch.path().join("memhub-upgrade-stale.exe");
    let shim = File::create(&stale_shim).unwrap();
    shim.set_modified(std::time::UNIX_EPOCH).unwrap();
    drop(shim);
    let stale_old = f.cargo.with_extension("exe.old-stale");
    fs::write(&stale_old, b"old executable fixture").unwrap();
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
        assert!(
            stale_shim.exists(),
            "stale shim was swept before verification"
        );
        assert!(stale_old.exists(), ".old-* was swept before verification");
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
        f.upgrade(BUILT).arg("--staged").output().unwrap(),
        "lacks an approved target",
    );
    assert!(!f.home.join(".memhub/last_upgrade.json").exists());
    assert_refused(
        f.upgrade(&f.portable).arg("--finish").output().unwrap(),
        "lacks the internal fresh-build handoff",
    );
    assert_refused(
        f.upgrade(&f.portable)
            .arg("--finish")
            .env("MEMHUB_UPGRADE_FRESH_BUILD", &f.portable)
            .output()
            .unwrap(),
        "lacks the internal fresh-build handoff",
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
    assert!(
        !stale_shim.exists(),
        "verified upgrade did not sweep stale shim"
    );
    assert!(!stale_old.exists(), "verified upgrade did not sweep .old-*");
}

#[test]
fn upgrade_preserves_distinct_cargo_alias_in_cleanup_locations() {
    for location in ["old-exe", "staging", "rendered-backup"] {
        let f = Fixture::new();
        f.prepare_db();
        copy_prior_build(&f.portable);
        let cargo_target = match location {
            "old-exe" => f.cargo.with_extension("exe.old-cargo"),
            "staging" => f.scratch.path().join("memhub-upgrade-cargo.exe"),
            _ => {
                let dir = f.source.join(".memhub/backups/rendered");
                fs::create_dir_all(&dir).unwrap();
                for n in 0..20 {
                    fs::write(dir.join(format!("backup-{n}.md")), b"fixture").unwrap();
                }
                let cfg_path = f.database.with_file_name("config.toml");
                let mut cfg: toml::Value = fs::read_to_string(&cfg_path).unwrap().parse().unwrap();
                cfg["gc"]
                    .as_table_mut()
                    .unwrap()
                    .insert("delete_stale_backups".into(), toml::Value::Boolean(true));
                fs::write(cfg_path, toml::to_string(&cfg).unwrap()).unwrap();
                dir.join("cargo-backup.exe")
            }
        };
        fs::copy(&f.portable, &cargo_target).unwrap();
        if let Err(e) = symlink_file(&cargo_target, &f.cargo) {
            // Some Windows runners lack the privilege to create file symlinks.
            if e.raw_os_error() == Some(1314) {
                eprintln!("skipping Cargo symlink case: {e}");
                return;
            }
            panic!("could not create Cargo symlink: {e}");
        }
        f.stub_cargo();
        let cargo_bytes = fs::read(&cargo_target).unwrap();
        let stale_old = f.cargo.with_extension("exe.old-stale");
        fs::write(&stale_old, b"unreferenced leftover").unwrap();
        let unresolved = f.cargo.with_extension("exe.old-unresolved");
        symlink_file(f.cargo.with_extension("exe.missing"), &unresolved).unwrap();
        let stale_shim = f.scratch.path().join("memhub-upgrade-stale.exe");
        File::create(&stale_shim)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        File::options()
            .write(true)
            .open(&cargo_target)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        assert_ok(f.command(&f.cargo).arg("--version").output().unwrap());

        // Allow ordinary GC as well as the two upgrade-specific sweeps.
        let upgrade = || {
            let mut cmd = f.command(BUILT);
            cmd.args(["upgrade", "--no-hooks", "--no-skills", "--no-prune-scan"]);
            cmd
        };
        let preview = assert_ok(upgrade().arg("--dry-run").output().unwrap());
        assert!(preview.contains("no executable replacement or database migrations"));
        let out = assert_ok(upgrade().arg("--yes").output().unwrap());
        if location == "rendered-backup" {
            let skip = "skipped (the Cargo destination is in a GC location)";
            assert!(preview.contains(skip), "{preview}");
            assert!(out.contains(skip), "{out}");
        } else {
            // The dedicated sweeps guard these locations; neither should
            // suppress unrelated build GC (even with a staging-style name).
            for text in [&preview, &out] {
                assert!(
                    text.lines().any(|line| {
                        line.contains("target gc:") && line.contains("nothing to reclaim")
                    }),
                    "{text}"
                );
            }
        }
        assert!(fs::symlink_metadata(&f.cargo).unwrap().is_symlink());
        assert_eq!(
            f.cargo.canonicalize().unwrap(),
            cargo_target.canonicalize().unwrap()
        );
        assert!(fs::read(&f.cargo).unwrap() == cargo_bytes);
        assert_ok(f.command(&f.cargo).arg("--version").output().unwrap());
        assert!(fs::read(&f.portable).unwrap() == fs::read(BUILT).unwrap());
        assert!(f.migrated());
        assert!(!stale_old.exists());
        assert!(!stale_shim.exists());
        assert!(fs::symlink_metadata(&unresolved).unwrap().is_symlink());
    }
}

#[test]
fn upgrade_preserves_intermediate_staging_links_with_default_gc() {
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let f = Fixture::new();
    f.prepare_db();
    f.stub_cargo();

    let portable_target = f.scratch.path().join("portable-real.exe");
    let cargo_target = f.scratch.path().join("cargo-real.exe");
    let portable_link = f.scratch.path().join("memhub-upgrade-portable.exe");
    let cargo_link = f.scratch.path().join("memhub-upgrade-cargo.exe");
    let chains = [
        (&f.portable, &portable_link, &portable_target),
        (&f.cargo, &cargo_link, &cargo_target),
    ];
    for (entry, link, target) in chains {
        copy_prior_build(target);
        symlink_file(target, link).unwrap();
        symlink_file(link, entry).unwrap();
        // Age the link itself, not the ordinary executable it points to.
        File::options()
            .write(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(link)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
    }
    let old = fs::read(&f.portable).unwrap();
    let fresh = fs::read(BUILT).unwrap();
    let run = |path: &Path| f.command(path).arg("--version").output();
    let check_links = || {
        for (entry, link, target) in chains {
            assert_eq!(fs::read_link(entry).unwrap(), *link);
            assert_eq!(fs::read_link(link).unwrap(), *target);
        }
    };
    check_links();
    assert_ok(run(&f.portable).unwrap());
    assert_ok(run(&f.cargo).unwrap());
    assert!(old != fresh);
    assert!(fs::read(&f.cargo).unwrap() == old);
    assert!(!f.migrated());
    eprintln!("before: both link chains intact and runnable with prior bytes; ledger entry absent");

    let stale_shim = f.scratch.path().join("memhub-upgrade-unreferenced.exe");
    let deps = f.source.join("target/debug/deps");
    fs::create_dir_all(&deps).unwrap();
    let stale_build = deps.join("memhub-aaaaaaaa.exe");
    let current_build = deps.join("memhub-bbbbbbbb.exe");
    for stale in [&stale_shim, &stale_build] {
        fs::write(stale, b"old").unwrap();
        File::options()
            .write(true)
            .open(stale)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
    }
    fs::write(&current_build, b"current").unwrap();
    let upgrade = || {
        let mut cmd = f.command(BUILT);
        cmd.args(["upgrade", "--no-hooks", "--no-skills", "--no-prune-scan"]);
        cmd
    };
    let preview = assert_ok(upgrade().arg("--dry-run").output().unwrap());
    let preview_gc = preview
        .lines()
        .find(|line| line.contains("target gc:"))
        .unwrap();
    eprintln!("dry run: {}", preview_gc.trim());
    check_links();
    assert!(stale_build.is_file() && stale_shim.is_file());
    assert!(fs::read(&f.portable).unwrap() == old && !f.migrated());

    let out = upgrade().arg("--yes").output().unwrap();
    let real_gc = String::from_utf8_lossy(&out.stdout);
    let real_gc = real_gc
        .lines()
        .find(|line| line.contains("target gc:"))
        .unwrap();
    let intermediate_links = [portable_link.is_symlink(), cargo_link.is_symlink()];
    let runnable = [
        run(&f.portable).is_ok_and(|out| out.status.success()),
        run(&f.cargo).is_ok_and(|out| out.status.success()),
    ];
    let fresh_portable = fs::read(&portable_target).unwrap() == fresh;
    let unchanged_cargo = fs::read(&cargo_target).unwrap() == old;
    let migrated = f.migrated();
    eprintln!(
        "real: {real_gc}; exit={:?}; intermediate links={intermediate_links:?}; \
         runnable={runnable:?}; portable target fresh={fresh_portable}; \
         Cargo target unchanged={unchanged_cargo}; ledger entry present={migrated}",
        out.status.code()
    );
    assert!(out.status.success(), "{out:?}");
    assert!(preview_gc.contains("1 stale artifact group(s): would free 3 B (1 files, 0 dirs)"));
    assert!(real_gc.contains("1 stale artifact group(s): freed 3 B (1 files, 0 dirs)"));
    check_links();
    assert_eq!(runnable, [true, true]);
    assert!(fresh_portable && unchanged_cargo);
    assert!(migrated);
    assert!(!stale_shim.exists() && !stale_build.exists() && current_build.is_file());
}

#[test]
fn upgrade_preserves_intermediate_build_artifact_links() {
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let mut failures = Vec::new();
    for location in ["PATH", "Cargo"] {
        let f = Fixture::new();
        f.prepare_db();
        f.stub_cargo();
        let deps = f.source.join("target/debug/deps");
        fs::create_dir_all(&deps).unwrap();
        let stale = deps.join("memhub-aaaaaaaa.exe");
        let newer = deps.join("memhub-bbbbbbbb.exe");
        let (entry, other) = if location == "PATH" {
            (&f.portable, &f.cargo)
        } else {
            (&f.cargo, &f.portable)
        };
        let target = f.scratch.path().join("real.exe");
        copy_prior_build(&target);
        copy_prior_build(other);
        symlink_file(&target, &stale).unwrap();
        symlink_file(&stale, entry).unwrap();
        File::options()
            .write(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&stale)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        fs::write(&newer, b"newer artifact").unwrap();
        let old = fs::read(&target).unwrap();
        let fresh = fs::read(BUILT).unwrap();
        let runnable = |path: &Path| {
            f.command(path)
                .arg("--version")
                .output()
                .is_ok_and(|out| out.status.success())
        };
        assert!(runnable(&f.portable) && runnable(&f.cargo));
        assert!(fs::read(&f.portable).unwrap() == old && fs::read(&f.cargo).unwrap() == old);
        assert!(old != fresh && !f.migrated());

        let upgrade = || {
            let mut cmd = f.command(BUILT);
            cmd.args(["upgrade", "--no-hooks", "--no-skills", "--no-prune-scan"]);
            cmd
        };
        let preview = assert_ok(upgrade().arg("--dry-run").output().unwrap());
        assert!(stale.is_symlink() && !f.migrated());
        let out = upgrade().arg("--yes").output().unwrap();
        let output = String::from_utf8_lossy(&out.stdout);
        let skip = if location == "PATH" {
            "skipped (the active executable is in a GC location)"
        } else {
            "skipped (the Cargo destination is in a GC location)"
        };
        let link_intact = fs::read_link(&stale).is_ok_and(|p| p == target);
        let runnable = [runnable(&f.portable), runnable(&f.cargo)];
        let correct_bytes = [
            fs::read(&f.portable).is_ok_and(|bytes| bytes == fresh),
            fs::read(&f.cargo).is_ok_and(|bytes| bytes == old),
        ];
        let migrated = f.migrated();
        eprintln!(
            "{location}: exit={:?}; intermediate link intact={link_intact}; PATH/Cargo runnable={runnable:?}; \
             PATH fresh/Cargo unchanged via installed names={correct_bytes:?}; ledger entry present={migrated}",
            out.status.code()
        );
        for (phase, text) in [("preview", preview.as_str()), ("actual", output.as_ref())] {
            let gc = text.lines().find(|line| line.contains("target gc:"));
            eprintln!("{location} {phase}: {gc:?}");
        }
        if !(out.status.success()
            && preview.contains(skip)
            && output.contains(skip)
            && link_intact
            && fs::read_link(entry).is_ok_and(|p| p == stale)
            && newer.is_file()
            && runnable == [true, true]
            && correct_bytes == [true, true]
            && migrated)
        {
            failures.push(location);
        }
    }
    assert!(
        failures.is_empty(),
        "upgrade broke these cases: {failures:?}"
    );
}

#[test]
fn upgrade_refuses_unlaunchable_fresh_build_before_replacement() {
    let f = Fixture::new();
    f.prepare_db();
    f.stub_cargo();
    copy_prior_build(&f.portable);
    fs::copy(&f.portable, &f.cargo).unwrap();
    let old = fs::read(&f.portable).unwrap();
    let original_db = fs::read(&f.database).unwrap();

    // Pass the native header check but supply no PE image the host can load.
    let mut header = [0; 68];
    header[..2].copy_from_slice(b"MZ");
    header[60] = 64;
    header[64..].copy_from_slice(b"PE\0\0");
    let invalid = f.scratch.path().join("unlaunchable.exe");
    fs::write(&invalid, header).unwrap();
    assert_refused(
        f.upgrade(BUILT)
            .arg("--yes")
            .env("UPGRADE_TEST_BUILD", invalid)
            .output()
            .unwrap(),
        "fresh build could not run --version on this host",
    );
    assert!(f.scratch.path().join("build-ran").exists());
    assert!(fs::read(&f.portable).unwrap() == old);
    assert!(fs::read(&f.cargo).unwrap() == old);
    assert!(fs::read(&f.database).unwrap() == original_db);
    assert!(!f.migrated());
    assert_ok(f.command(&f.portable).arg("--version").output().unwrap());
}

#[test]
fn approved_upgrade_does_not_create_cargo_copy_and_protects_active_target_from_gc() {
    let f = Fixture::with_portable_dir("source/target");
    f.prepare_db();
    f.stub_cargo();
    copy_prior_build(&f.portable);
    assert!(!f.cargo.exists());
    let command = || {
        let mut cmd = f.command(BUILT);
        cmd.args(["upgrade", "--no-hooks", "--no-skills", "--no-prune-scan"]);
        cmd
    };
    let preview = assert_ok(command().arg("--dry-run").output().unwrap());
    let skipped = "skipped (the active executable is in a GC location)";
    assert!(preview.contains(skipped), "{preview}");
    assert!(!f.migrated());
    assert!(!f.scratch.path().join("build-ran").exists());
    let output = assert_ok(command().arg("--yes").output().unwrap());
    assert!(output.contains(skipped), "{output}");
    assert!(!f.cargo.exists(), "upgrade created a second executable");
    assert!(fs::read(&f.portable).unwrap() == fs::read(BUILT).unwrap());
    assert!(f.migrated());
}

#[test]
fn upgrade_refuses_when_cargo_run_puts_the_source_build_on_path() {
    let f = Fixture::with_portable_dir("source/target/release");
    f.prepare_db();
    fs::copy(BUILT, &f.portable).unwrap();
    fs::copy(BUILT, &f.cargo).unwrap();
    let profile = f.portable.parent().unwrap();
    let deps = profile.join("deps");
    fs::create_dir(&deps).unwrap();
    assert_refused(
        f.upgrade(&f.portable)
            .args(["--yes", "--allow-self-stage"])
            .env("CARGO_PKG_NAME", "memhub")
            .env(
                "PATH",
                std::env::join_paths([profile, &deps, f.cargo.parent().unwrap()]).unwrap(),
            )
            .output()
            .unwrap(),
        "Cargo added the running source build",
    );
    assert!(!f.home.join(".memhub/last_upgrade.json").exists());
    assert!(!f.migrated());
}

#[test]
fn upgrade_refuses_cargo_build_output_and_hard_link_alias_before_install() {
    for aliased in [false, true] {
        let f = if aliased {
            Fixture::new()
        } else {
            Fixture::with_portable_dir("source/target/release")
        };
        f.prepare_db();
        f.stub_cargo();
        copy_prior_build(&f.portable);
        fs::copy(&f.portable, &f.cargo).unwrap();
        let old = fs::read(&f.portable).unwrap();
        let configured = f.scratch.path().join("configured-target");
        if aliased {
            let output_dir = configured.join("x86_64-pc-windows-msvc/release");
            fs::create_dir_all(&output_dir).unwrap();
            fs::hard_link(&f.portable, output_dir.join("memhub.exe")).unwrap();
        }
        let original_db = fs::read(&f.database).unwrap();
        let command = || {
            let mut cmd = f.upgrade(BUILT);
            if aliased {
                cmd.env("UPGRADE_TEST_TARGET_DIR", &configured);
            }
            cmd
        };
        let text = assert_ok(command().arg("--dry-run").output().unwrap());
        let pending = "Cargo build layout check pending";
        assert!(text.contains(pending), "{text}");
        assert!(!text.contains("would run:"), "{text}");
        let json = assert_ok(command().args(["--dry-run", "--json"]).output().unwrap());
        let report: Value = serde_json::from_str(&json).unwrap();
        assert!(
            report["build_preflight"]
                .as_str()
                .unwrap()
                .contains(pending)
        );
        assert!(report["would_run"].is_null());
        assert!(!f.scratch.path().join("metadata-ran").exists());
        assert!(!f.scratch.path().join("build-ran").exists());
        assert!(fs::read(&f.database).unwrap() == original_db);
        assert_refused(
            command().arg("--yes").output().unwrap(),
            "overlaps Cargo's release output",
        );
        assert!(f.scratch.path().join("metadata-ran").exists());
        assert!(!f.scratch.path().join("build-ran").exists());
        assert!(fs::read(&f.portable).unwrap() == old);
        assert!(fs::read(&f.cargo).unwrap() == old);
        assert!(fs::read(&f.database).unwrap() == original_db);
        assert!(!f.migrated());
    }
}

#[test]
fn finish_refuses_selection_changed_after_verified_replacement() {
    let f = Fixture::new();
    f.prepare_db();
    fs::copy(BUILT, &f.portable).unwrap();
    // Even identical bytes at the other entry must not stand in for the
    // approved target. A private build can run, but migration cannot start.
    fs::hard_link(&f.portable, &f.cargo).unwrap();
    let sha256 = memhub::commands::sync::sha256_file(Path::new(BUILT)).unwrap();
    let mut input = tempfile::tempfile().unwrap();
    crate::support::write_finish_handoff(&mut input, &f.portable, &sha256);
    input.rewind().unwrap();
    assert_refused(
        f.upgrade(BUILT)
            .arg("--finish")
            .stdin(input)
            .env("PATH", f.cargo.parent().unwrap())
            .output()
            .unwrap(),
        "PATH selection or target changed",
    );
    File::options()
        .append(true)
        .open(&f.portable)
        .unwrap()
        .write_all(b"portable bytes changed after install")
        .unwrap();
    let mut input = tempfile::tempfile().unwrap();
    crate::support::write_finish_handoff(&mut input, &f.portable, &sha256);
    input.rewind().unwrap();
    assert_refused(
        f.upgrade(BUILT)
            .arg("--finish")
            .stdin(input)
            .output()
            .unwrap(),
        "does not match the fresh build",
    );
    assert!(!f.migrated());
}

#[test]
fn windows_shell_disagreement_and_unrecognized_native_candidate_block_upgrade() {
    let f = Fixture::new();
    fs::copy(BUILT, &f.cargo).unwrap();
    let preview = || {
        let output = assert_ok(
            f.upgrade(BUILT)
                .args(["--dry-run", "--json"])
                .output()
                .unwrap(),
        );
        serde_json::from_str::<Value>(&output).unwrap()
    };
    for (script, shell) in [
        (f.portable.with_extension(""), 2),
        (f.portable.with_extension("ps1"), 1),
    ] {
        fs::write(&script, b"# benign launcher fixture\n").unwrap();
        let report = preview();
        assert!(report["path_executable"].is_null(), "{report}");
        assert!(report["would_run"].is_null(), "{report}");
        assert_eq!(
            report["conflicting_windows_paths"][0],
            f.cargo.to_str().unwrap()
        );
        assert_eq!(
            report["conflicting_windows_paths"][shell],
            script.to_str().unwrap()
        );
        assert_refused(
            f.upgrade(BUILT).arg("--yes").output().unwrap(),
            "ambiguous Windows command selection",
        );
        assert_eq!(fs::read(&script).unwrap(), b"# benign launcher fixture\n");
        fs::remove_file(script).unwrap();
    }
    assert_eq!(preview()["path_executable"], f.cargo.to_str().unwrap());
    f.stub_cargo();
    let other = f.scratch.path().join("cargo.exe");
    fs::copy(&other, &f.portable).unwrap();
    assert_refused(
        f.upgrade(BUILT).arg("--yes").output().unwrap(),
        "not a recognized native memhub executable",
    );
    assert_eq!(fs::read(&f.portable).unwrap(), fs::read(other).unwrap());
    assert!(!f.scratch.path().join("build-ran").exists());
}

#[test]
fn literal_quotes_in_windows_path_cannot_hide_a_portable_executable() {
    let f = Fixture::with_portable_dir("portable with spaces");
    f.prepare_db();
    f.stub_cargo();
    copy_prior_build(&f.portable);
    fs::copy(&f.portable, &f.cargo).unwrap();
    let old = fs::read(&f.portable).unwrap();
    let original_db = fs::read(&f.database).unwrap();
    let portable_dir = f.portable.parent().unwrap();
    let path = format!(
        "\"{}\";{};{}",
        f.cargo.parent().unwrap().display(),
        portable_dir.display(),
        f.scratch.path().display()
    );
    // PowerShell skips the quoted Cargo directory. Observe its selection
    // without executing either PATH candidate.
    assert_eq!(powershell_first_memhub(&f, &path), f.portable);
    for flags in [&["--dry-run", "--json"][..], &[][..], &["--yes"][..]] {
        assert_refused(
            f.upgrade(BUILT)
                .env("PATH", &path)
                .args(flags)
                .output()
                .unwrap(),
            "ambiguous PATH entry",
        );
    }

    // An ordinary unquoted directory with spaces still wins on PATH.
    let text = assert_ok(
        f.upgrade(BUILT)
            .args(["--dry-run", "--json"])
            .output()
            .unwrap(),
    );
    let report: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(report["path_executable"], f.portable.to_str().unwrap());
    assert_eq!(report["needs_path_approval"], true);
    assert!(!f.scratch.path().join("metadata-ran").exists());
    assert!(!f.scratch.path().join("build-ran").exists());
    assert!(fs::read(&f.portable).unwrap() == old);
    assert!(fs::read(&f.cargo).unwrap() == old);
    assert!(fs::read(&f.database).unwrap() == original_db);
    assert!(!f.migrated());
}

#[test]
fn powershell_home_relative_path_disagreement_leaves_executables_and_db_unchanged() {
    let f = Fixture::with_portable_dir("home/portable");
    f.prepare_db();
    f.stub_cargo();
    copy_prior_build(&f.portable);
    fs::copy(&f.portable, &f.cargo).unwrap();
    let old = fs::read(&f.portable).unwrap();
    let original_db = fs::read(&f.database).unwrap();
    let command = || {
        let mut cmd = f.upgrade(BUILT);
        cmd.env(
            "PATH",
            std::env::join_paths([
                Path::new(r"~\portable"),
                f.cargo.parent().unwrap(),
                f.scratch.path(),
            ])
            .unwrap(),
        );
        cmd
    };
    for flags in [&["--dry-run", "--json"][..], &[][..], &["--yes"][..]] {
        assert_refused(
            command().args(flags).output().unwrap(),
            "ambiguous PATH entry",
        );
    }
    assert!(!f.scratch.path().join("build-ran").exists());
    assert!(fs::read(&f.portable).unwrap() == old);
    assert!(fs::read(&f.cargo).unwrap() == old);
    assert!(fs::read(&f.database).unwrap() == original_db);
    assert!(!f.migrated());
    let preview: Value = serde_json::from_str(&assert_ok(
        f.upgrade(BUILT)
            .env(
                "PATH",
                std::env::join_paths([f.portable.parent().unwrap(), Path::new(r"~\elsewhere")])
                    .unwrap(),
            )
            .args(["--dry-run", "--json"])
            .output()
            .unwrap(),
    ))
    .unwrap();
    assert_eq!(preview["path_executable"], f.portable.to_str().unwrap());
}

#[test]
fn windows_upgrade_stops_before_a_path_entry_shells_can_interpret_differently() {
    let f = Fixture::with_portable_dir("source/portable");
    f.prepare_db();
    f.stub_cargo();
    copy_prior_build(&f.portable);
    fs::copy(BUILT, &f.cargo).unwrap();
    let files = [&f.portable, &f.cargo, &f.database];
    let before = files.map(|path| fs::read(path).unwrap());
    let cargo_dir = f.cargo.parent().unwrap().to_str().unwrap();
    assert_eq!(powershell_first_memhub(&f, cargo_dir), f.cargo);

    for entry in [" portable", "\tportable"] {
        let path = format!("{entry};{cargo_dir}");
        let found = powershell_first_memhub(&f, &path);
        assert_eq!(
            f.source.join(found).canonicalize().unwrap(),
            f.portable.canonicalize().unwrap()
        );
        for flags in [&["--dry-run", "--json"][..], &[][..], &["--yes"][..]] {
            assert_refused(
                f.upgrade(BUILT)
                    .env("PATH", &path)
                    .args(flags)
                    .output()
                    .unwrap(),
                "ambiguous PATH entry",
            );
        }
    }

    for entry in [
        "portable",
        r"\portable",
        "C:portable",
        &format!("{cargo_dir} "),
        "",
    ] {
        assert_refused(
            f.upgrade(BUILT)
                .env("PATH", format!("{entry};{cargo_dir}"))
                .arg("--dry-run")
                .output()
                .unwrap(),
            "ambiguous PATH entry",
        );
    }

    let path = format!("{cargo_dir}; portable;\tportable;\"{cargo_dir}\";~\\portable");
    let preview: Value = serde_json::from_str(&assert_ok(
        f.upgrade(BUILT)
            .env("PATH", path)
            .args(["--dry-run", "--json"])
            .output()
            .unwrap(),
    ))
    .unwrap();
    assert_eq!(preview["path_executable"], f.cargo.to_str().unwrap());
    assert_eq!(preview["needs_path_approval"], false);
    assert!(!f.scratch.path().join("metadata-ran").exists());
    assert!(!f.scratch.path().join("build-ran").exists());
    for (path, before) in files.into_iter().zip(before) {
        assert!(
            fs::read(path).unwrap() == before,
            "changed: {}",
            path.display()
        );
    }
    assert!(!f.migrated());
}

#[test]
fn windows_upgrade_uses_cargos_home_for_both_destination_and_global_config() {
    let f = Fixture::new();
    f.prepare_db();
    f.stub_cargo();
    let profile = f.scratch.path().join("profile");
    let profile_cargo = profile.join(".cargo");
    let profile_bin = profile_cargo.join("bin");
    fs::create_dir_all(&profile_bin).unwrap();
    let profile_exe = profile_bin.join("memhub.exe");
    copy_prior_build(&profile_exe);
    fs::copy(BUILT, &f.cargo).unwrap();
    let files = [&profile_exe, &f.cargo, &f.database];
    let before = files.map(|path| fs::read(path).unwrap());
    let path = std::env::join_paths([
        f.cargo.parent().unwrap(),
        profile_bin.as_path(),
        f.scratch.path(),
    ])
    .unwrap();
    let configured = |cmd: &mut Command| {
        cmd.env("USERPROFILE", &profile)
            .env_remove("CARGO_HOME")
            .env("PATH", &path);
    };
    let probe = |root: &Path, name: &str| {
        fs::write(
            root.join(".crates.toml"),
            format!("[v1]\n'{name} 0.1.0 (path+file:///unused)' = ['memhub.exe']\n"),
        )
        .unwrap();
    };
    probe(&profile_cargo, "profile-probe");
    probe(f.cargo.parent().unwrap().parent().unwrap(), "home-probe");
    let cargo_list = |cargo_home: Option<&OsStr>| {
        let mut cmd = f.command(env!("CARGO"));
        configured(&mut cmd);
        if let Some(cargo_home) = cargo_home {
            cmd.env("CARGO_HOME", cargo_home);
        }
        assert_ok(
            cmd.args(["install", "--list", "--offline"])
                .output()
                .unwrap(),
        )
    };
    assert!(cargo_list(None).contains("profile-probe"));

    let preview = |cargo_home: Option<&OsStr>| {
        let mut cmd = f.upgrade(BUILT);
        configured(&mut cmd);
        if let Some(cargo_home) = cargo_home {
            cmd.env("CARGO_HOME", cargo_home);
        }
        serde_json::from_str::<Value>(&assert_ok(
            cmd.args(["--dry-run", "--json"]).output().unwrap(),
        ))
        .unwrap()
    };
    for cargo_home in [None, Some(OsStr::new(""))] {
        let report = preview(cargo_home);
        assert_eq!(report["cargo_destination"], profile_exe.to_str().unwrap());
        assert_eq!(report["path_executable"], f.cargo.to_str().unwrap());
        assert_eq!(report["needs_path_approval"], true);
    }

    // An actual refusal must not even add the registry to an older store.
    let global = f.home.join(".memhub").join("global.sqlite");
    fs::create_dir_all(global.parent().unwrap()).unwrap();
    Connection::open(&global)
        .unwrap()
        .execute_batch("CREATE TABLE old_store(value TEXT);")
        .unwrap();
    let global_before = fs::read(&global).unwrap();
    let mut cmd = f.upgrade(BUILT);
    configured(&mut cmd);
    assert_refused(cmd.output().unwrap(), "replacement not approved");
    assert_eq!(fs::read(&global).unwrap(), global_before);

    // The same profile's global config must also be consulted. An explicit
    // relative CARGO_HOME redirects both checks, not Memhub database paths.
    let override_root = f.scratch.path().join("install-override");
    fs::create_dir(&override_root).unwrap();
    probe(&override_root, "override-probe");
    let config = format!("[install]\nroot = '{}'\n", override_root.display());
    fs::write(profile_cargo.join("config.toml"), &config).unwrap();
    assert!(cargo_list(None).contains("override-probe"));
    for flags in [&["--dry-run", "--json"][..], &["--yes"][..]] {
        let mut cmd = f.upgrade(BUILT);
        configured(&mut cmd);
        assert_refused(
            cmd.args(flags).output().unwrap(),
            "install destination is overridden",
        );
    }
    assert_eq!(fs::read(&global).unwrap(), global_before);

    let explicit = OsStr::new(r"..\home\.cargo");
    assert!(cargo_list(Some(explicit)).contains("home-probe"));
    let report = preview(Some(explicit));
    let destination = Path::new(report["cargo_destination"].as_str().unwrap());
    assert_eq!(
        destination.canonicalize().unwrap(),
        f.cargo.canonicalize().unwrap()
    );
    assert_eq!(report["needs_path_approval"], false);

    fs::write(f.home.join(".cargo/config.toml"), config).unwrap();
    assert!(cargo_list(Some(explicit)).contains("override-probe"));
    let mut cmd = f.upgrade(BUILT);
    configured(&mut cmd);
    assert_refused(
        cmd.env("CARGO_HOME", explicit)
            .arg("--dry-run")
            .output()
            .unwrap(),
        "install destination is overridden",
    );
    assert!(!f.scratch.path().join("metadata-ran").exists());
    assert!(!f.scratch.path().join("build-ran").exists());
    for (path, before) in files.into_iter().zip(before) {
        assert!(
            fs::read(path).unwrap() == before,
            "changed: {}",
            path.display()
        );
    }
    assert!(!f.migrated());
}

#[test]
fn upgrade_with_no_path_executable_does_not_install_cargo_copy() {
    let f = Fixture::new();
    f.prepare_db();
    f.stub_cargo();
    let original_db = fs::read(&f.database).unwrap();
    assert_refused(
        f.upgrade(BUILT).arg("--yes").output().unwrap(),
        "no memhub on PATH",
    );
    assert!(!f.scratch.path().join("build-ran").exists());
    assert!(!f.cargo.exists());
    assert!(fs::read(&f.database).unwrap() == original_db);
    assert!(!f.migrated());
}

#[test]
fn upgrade_refuses_missing_or_empty_pathext_even_with_approval() {
    let f = Fixture::new();
    f.prepare_db();
    f.stub_cargo();
    copy_prior_build(&f.cargo);
    let launcher = f.scratch.path().join("memhub.ps1");
    let script = b"throw 'This launcher must not be invoked'\r\n";
    fs::write(&launcher, script).unwrap();
    let path = std::env::join_paths([f.cargo.parent().unwrap(), f.scratch.path()]).unwrap();
    let original_db = fs::read(&f.database).unwrap();
    let original_cargo = fs::read(&f.cargo).unwrap();
    let upgrade = || {
        let mut cmd = f.upgrade(BUILT);
        cmd.env("PATH", &path);
        cmd
    };
    let preview = assert_ok(upgrade().args(["--dry-run", "--json"]).output().unwrap());
    let preview: Value = serde_json::from_str(&preview).unwrap();
    assert_eq!(preview["path_executable"], f.cargo.to_str().unwrap());
    assert_eq!(preview["needs_path_approval"], false);

    for pathext in [None, Some(""), Some(";;")] {
        for flags in [&["--dry-run", "--json"][..], &[], &["--yes"]] {
            let mut cmd = upgrade();
            match pathext {
                Some(ext) => cmd.env("PATHEXT", ext),
                None => cmd.env_remove("PATHEXT"),
            };
            assert_refused(cmd.args(flags).output().unwrap(), "set PATHEXT");
        }
    }
    for marker in ["metadata-ran", "build-ran"] {
        assert!(!f.scratch.path().join(marker).exists());
    }
    assert!(fs::read(&f.cargo).unwrap() == original_cargo);
    assert_eq!(fs::read(launcher).unwrap(), script);
    assert!(fs::read(&f.database).unwrap() == original_db);
    assert!(!f.migrated());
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
        "launcher scripts are never replaced",
    );
    assert_eq!(fs::read(launcher).unwrap(), b"@echo off\r\n");
    assert!(!f.home.join(".memhub").exists());

    // A file with the executable name but script bytes is also rejected.
    fs::write(&f.portable, b"@echo off\r\n").unwrap();
    assert_refused(
        f.upgrade(BUILT).arg("--yes").output().unwrap(),
        "launcher scripts are never replaced",
    );
    assert_eq!(fs::read(&f.portable).unwrap(), b"@echo off\r\n");
}
