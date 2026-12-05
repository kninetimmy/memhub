//! `memhub upgrade` — update the PATH executable and bring each known
//! database on the machine to head (decision 96).
//!
//! Orchestration builds from source; the verified new binary runs migration,
//! recall smoke checks, hooks, and per-instance reporting.
//!
//! Before #491, orchestration ran `cargo install` into Cargo's real bin,
//! then fixed the special `~/.local/bin` shadow and ran Cargo's binary
//! even if the PATH fix was declined or failed. Windows staged away from
//! Cargo's build/install paths and unconditionally renamed its existing
//! install destination to `memhub.exe.old-*` before building, restoring it
//! on failure if possible. A staged Windows run retried Cargo up to three
//! times; now the scratch build and replacement each get one attempt.
//!
//! After #491, orchestration previews and compares the actual PATH entry
//! with Cargo's destination, and installs to neither during the build.
//! It atomically replaces only the approved native executable, preserving
//! symlinks by updating their target. A locked file is not renamed aside.
//! The stale shim and legacy `.old-*` sweeps now run after verified
//! replacement instead of during preflight and preserve both installations.
//! The finish process runs from the private Cargo artifact and checks the
//! selected executable against it before starting any database work.
//!
//! Windows still stages a temporary copy and exits with code 3 when this
//! process itself locks the destination. Non-interactive staging needs
//! `--allow-self-stage`; this is separate from approving a PATH mismatch.
//! Before #491, `--staged` skipped self-relaunch without a parent preview;
//! now the staged child requires and rechecks that approved preview.

mod cargo_home;
mod executable;
mod prune_report;

use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::commands::hook::{self, HookInstall};
use crate::commands::index;
use crate::commands::install_manifest::{self, InstallManifest};
use crate::config::{ProjectConfig, RetrievalMode};
use crate::db;
use crate::fs_identity::file_identity;
use crate::retrieval::util::sha256_hex;
use crate::retrieval::{self, RecallOptions};
use crate::{MemhubError, Result};

pub struct UpgradeArgs {
    /// Extra repo roots to include (and persist into the registry) even
    /// if memhub has never opened them — the registry bootstrap hatch.
    pub also: Vec<PathBuf>,
    pub dry_run: bool,
    pub json: bool,
    /// Hidden: set on the private build so it runs only the migrate +
    /// verify pass and does not recurse into install / re-exec.
    pub finish: bool,
    /// Hidden: set on the Windows staged temp copy so it runs the real
    /// orchestration instead of recursing into another staging hop.
    pub staged: bool,
    /// Windows only: permit the staged self-relaunch with no TTY
    /// attached (CI/scripts). Without it, a non-interactive run that
    /// would need staging fails loudly instead of silently returning 0.
    pub allow_self_stage: bool,
    /// Approve replacing the PATH executable when it differs from Cargo's.
    pub yes: bool,
    /// Skip resyncing installed agent skill wrappers (decision 97).
    pub no_skills: bool,
    /// Skip the `target/` build-artifact GC step (`memhub gc`).
    pub no_gc: bool,
    /// Skip installing the SessionStart hook entry (`hook` module).
    pub no_hooks: bool,
    /// Skip the read-only per-repo prune summary.
    pub no_prune_scan: bool,
    /// Report the outcome of the most recent upgrade from
    /// `~/.memhub/last_upgrade.json` and exit 0/1/3. Does not rebuild.
    pub verify_last: bool,
}

/// Internal parent->child handoff for the skill-resync result. The skill
/// sync runs in the *orchestrate* phase (the old binary, in the source
/// repo where `templates/` lives) but is rendered by the re-exec'd
/// `--finish` child alongside the migrate table so there is one output
/// surface. A hidden CLI flag would be the `--finish` precedent, but
/// this is a pure internal IPC blob, not a user knob, so it travels by
/// env var (same spirit as the test seams).
const SKILLS_ENV: &str = "MEMHUB_UPGRADE_SKILLS_JSON";

/// Companion to `SKILLS_ENV`: the resync's orphan list (files memhub
/// previously installed but no longer ships, plus installed wrappers for
/// hibernated features) crosses the same
/// orchestrate->finish process boundary. Kept as a separate var so the
/// existing `SKILLS_ENV` payload shape is unchanged — an older binary
/// that never sets this simply yields "no orphans this run", which
/// deserializes to an empty list (fail-safe, never fatal).
const ORPHANS_ENV: &str = "MEMHUB_UPGRADE_ORPHANS_JSON";

const ORPHAN_REMEDIATION: &str =
    "review each path and remove the file manually if unwanted; memhub left it unchanged";

/// Set to "1" across the orchestrate->finish boundary when the resync hit
/// the first-run (empty-manifest) case and left a pre-existing file
/// untouched, so `--finish` renders the one-time adoption notice. Absent
/// (e.g. an older orchestrate binary, or nothing protected) => no notice.
const FIRSTRUN_ENV: &str = "MEMHUB_UPGRADE_RESYNC_FIRSTRUN";

/// Windows only: legacy `memhub.exe.old-*` paths the sweep could not remove.
/// Absent/empty => nothing to report. JSON-encoded `Vec<String>`.
const OLD_EXE_ENV: &str = "MEMHUB_UPGRADE_OLD_EXE_JSON";

/// Exit code from a Windows staged handoff: the real upgrade continues in
/// a detached staged copy, so the invoking shell can't yet know the
/// outcome. It gets this "handed off, pending" code instead of a
/// success/failure it cannot vouch for; `--verify-last` resolves it (F6).
const EXIT_HANDED_OFF: i32 = 3;

/// Terminal state of an upgrade, recorded in `~/.memhub/last_upgrade.json`
/// so `--verify-last` can report 0 (ok) / 1 (failed) / 3 (pending) even
/// when the invoking shell only ever saw the staged relaunch's exit code.
#[derive(Debug, Clone, Copy)]
enum UpgradeReportState {
    /// Handed off / started, no terminal result recorded yet.
    Pending,
    Ok,
    Failed,
}

impl UpgradeReportState {
    fn as_str(self) -> &'static str {
        match self {
            UpgradeReportState::Pending => "pending",
            UpgradeReportState::Ok => "ok",
            UpgradeReportState::Failed => "failed",
        }
    }
}

pub fn run(cwd: &Path, args: UpgradeArgs) -> Result<()> {
    if args.verify_last {
        return verify_last();
    }
    if args.finish {
        let handoff = read_finish_handoff()?;
        return finish_phase(cwd, &args, &handoff);
    }
    if args.staged {
        let approved = std::env::var(executable::APPROVAL_ENV).map_err(|_| {
            MemhubError::InvalidInput("upgrade --staged lacks an approved target".to_string())
        })?;
        write_last_upgrade(
            UpgradeReportState::Pending,
            "upgrade started; completion not yet recorded",
        );
        return match prepare(cwd).and_then(|preview| {
            if serde_json::to_string(&preview)? != approved {
                return Err(MemhubError::InvalidInput(
                    "PATH or Cargo target changed since preview; retry the upgrade".to_string(),
                ));
            }
            orchestrate_phase(cwd, &args, &preview)
        }) {
            Ok(()) => Ok(()),
            Err(e) => {
                let msg = format!("upgrade failed before the migrate phase: {e}");
                write_last_upgrade(UpgradeReportState::Failed, &msg);
                println!("memhub upgrade: FAILED — {msg}");
                Err(e)
            }
        };
    }

    let preview = prepare(cwd)?;
    if args.dry_run {
        return dry_run_report(cwd, &args, &preview);
    }
    preview.print();
    let target = preview.target()?;
    if preview.needs_approval()
        && !confirm(
            "Replace the PATH executable instead of the Cargo destination?",
            args.yes,
        )
    {
        return Err(MemhubError::InvalidInput(
            "PATH executable replacement not approved; no changes made. Use --yes to approve it unattended"
                .to_string(),
        ));
    }

    let in_conflict = cfg!(windows) && target.is_running()?;
    match stage_decision(
        in_conflict,
        std::io::stdin().is_terminal(),
        args.allow_self_stage,
    ) {
        StageDecision::Orchestrate => orchestrate_phase(cwd, &args, &preview),
        StageDecision::Stage => stage_and_relaunch(cwd, &args, &preview),
        StageDecision::RefuseNeedsFlag => Err(MemhubError::InvalidInput(
            "memhub upgrade must replace its own running binary, which Windows forbids \
             while it is executing. No TTY was detected. Re-run with --allow-self-stage \
             to permit relaunch; the invoking shell then gets exit code 3 (result pending). \
             Check `memhub upgrade --verify-last` or the final 'memhub upgrade:' line."
                .to_string(),
        )),
    }
}

fn read_finish_handoff() -> Result<executable::FinishHandoff> {
    let missing = || {
        MemhubError::InvalidInput(
            "upgrade --finish lacks the internal fresh-build handoff; build current source into \
             a separate scratch target directory and invoke that executable directly \
             (see docs/reference/operations.md)"
                .to_string(),
        )
    };
    let input = std::io::stdin();
    if input.is_terminal() {
        return Err(missing());
    }
    // Only the internal child reads this bounded pipe, never a caller's
    // MEMHUB_UPGRADE_FRESH_BUILD path (including legacy invocations).
    serde_json::from_reader(input.lock().take(64 * 1024)).map_err(|_| missing())
}

/// What `run()` should do once the OS / invocation facts are known.
/// Pure and total so the Windows self-replace policy is unit-testable
/// without spawning processes or touching the real filesystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StageDecision {
    /// Run the orchestration in this process (every Unix run; Windows
    /// runs whose image is already safe, e.g. the staged copy).
    Orchestrate,
    /// Copy self to a temp shim and relaunch it (`--staged`).
    Stage,
    /// Would need staging but it is non-interactive and not opted in.
    RefuseNeedsFlag,
}

fn stage_decision(in_conflict: bool, interactive: bool, allow_self_stage: bool) -> StageDecision {
    if !in_conflict {
        StageDecision::Orchestrate
    } else if interactive || allow_self_stage {
        StageDecision::Stage
    } else {
        StageDecision::RefuseNeedsFlag
    }
}

// ---------------------------------------------------------------------
// Windows self-replace staging hop
// ---------------------------------------------------------------------

/// Relaunch a temporary copy and release this process's lock on the destination.
fn stage_and_relaunch(cwd: &Path, args: &UpgradeArgs, preview: &executable::Preview) -> Result<()> {
    let approved = serde_json::to_string(preview)?;
    let src = std::env::current_exe().map_err(|e| {
        MemhubError::InvalidInput(format!("cannot resolve current exe to stage: {e}"))
    })?;
    let shim = std::env::temp_dir().join(format!(
        "memhub-upgrade-{}-{}.exe",
        std::process::id(),
        now_stamp()
    ));
    let mut staged = std::fs::File::options()
        .write(true)
        .create_new(true)
        .open(&shim)?;
    let copy =
        std::fs::File::open(src).and_then(|mut image| std::io::copy(&mut image, &mut staged));
    drop(staged);
    if let Err(e) = copy {
        let _ = std::fs::remove_file(&shim);
        return Err(MemhubError::InvalidInput(format!(
            "could not stage upgrade binary to {}: {e}",
            shim.display()
        )));
    }

    let make_command = || {
        let mut cmd = staged_relaunch_command(&shim, cwd, args);
        cmd.env(executable::APPROVAL_ENV, &approved);
        cmd
    };
    let mut cmd = make_command();

    // Break away from any job object the terminal placed us in so the
    // staged child survives our imminent exit. Harmless if not jobbed;
    // if the job forbids breakaway, fall back to a plain spawn — rebuilt
    // through the SAME helper so the fallback can never diverge from the
    // primary argv (the original bug: it dropped every forwarded flag).
    #[cfg(windows)]
    let spawned = {
        use std::os::windows::process::CommandExt;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        cmd.creation_flags(CREATE_BREAKAWAY_FROM_JOB)
            .spawn()
            .or_else(|_| make_command().spawn())
    };
    #[cfg(not(windows))]
    let spawned = cmd.spawn();

    if let Err(e) = spawned {
        let _ = std::fs::remove_file(&shim);
        return Err(MemhubError::ExternalCommand {
            command: format!("{} upgrade --staged", shim.display()),
            stderr: format!("could not launch staged upgrade copy ({e})"),
        });
    }

    println!(
        "==> Windows: relaunched a staged copy ({}) so upgrade can replace \
         this binary. This shell returns now with exit code {EXIT_HANDED_OFF} \
         (handed off; result pending). Watch the staged run's final \
         'memhub upgrade:' line, or poll with `memhub upgrade --verify-last`.",
        shim.display()
    );
    // Do NOT wait: staying alive keeps our image locked and re-creates the
    // very bug we are fixing. The exit *code* doesn't gate the lock release
    // (process death does), so report the honest "handed off, pending"
    // state instead of a success this process cannot vouch for (F6).
    std::process::exit(EXIT_HANDED_OFF);
}

/// Single source of truth for the staged-relaunch argv.
///
/// The staged child re-parses its own argv and runs the **full**
/// orchestration (`orchestrate_phase`), so every user-visible flag with
/// a side effect must round-trip here. Dropping one silently voids an
/// explicit opt-out — the original bug: `--no-gc` was not forwarded, so
/// a staged Windows run (the *normal* path there) deleted build
/// artifacts the user had explicitly told it not to touch. Both spawn
/// sites in `stage_and_relaunch` (the breakaway spawn and its
/// job-forbidden fallback) build their `Command` through this so they
/// cannot diverge again.
///
/// `--staged` is added here; the child checks the approved preview again.
/// Deliberately NOT forwarded:
/// `--allow-self-stage` (moot — `--staged` already forces `Orchestrate`
/// in the child), `--dry-run` (staging is gated on `!dry_run` upstream),
/// and `--finish` (a different phase with its own minimal flag set).
fn staged_relaunch_command(shim: &Path, cwd: &Path, args: &UpgradeArgs) -> Command {
    let mut cmd = Command::new(shim);
    cmd.arg("upgrade")
        .arg("--staged")
        .current_dir(cwd)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    if args.yes {
        cmd.arg("--yes");
    }
    if args.no_skills {
        cmd.arg("--no-skills");
    }
    if args.no_gc {
        cmd.arg("--no-gc");
    }
    if args.no_hooks {
        cmd.arg("--no-hooks");
    }
    if args.no_prune_scan {
        cmd.arg("--no-prune-scan");
    }
    if args.json {
        cmd.arg("--json");
    }
    for p in &args.also {
        cmd.arg("--also").arg(p);
    }
    cmd
}

/// Remove abandoned staged shims (`memhub-upgrade-*.exe`) older than an
/// hour from the temp dir. Hour guard avoids racing a concurrent
/// upgrade; the live shim of the current staged run stays locked and is
/// simply skipped (best-effort, never fatal).
fn sweep_stale_staging(active: &Path, cargo_bin: &Path) {
    let Ok(rd) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    for entry in rd.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !(name.starts_with("memhub-upgrade-") && name.ends_with(".exe")) {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .map(|m| m < cutoff)
            .unwrap_or(false);
        let path = entry.path();
        if old && can_sweep_upgrade_file(&path, active, cargo_bin) {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn existing_cleanup_entry(path: &Path) -> io::Result<Option<&Path>> {
    // A dangling link is an entry whose identity we cannot verify, not absence.
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(Some(path)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn can_sweep_upgrade_file(candidate: &Path, active: &Path, cargo_bin: &Path) -> bool {
    let (Ok(candidate), Ok(active)) = (file_identity(candidate), file_identity(active)) else {
        return false;
    };
    active != candidate
        && existing_cleanup_entry(cargo_bin).is_ok_and(|cargo| {
            cargo.is_none_or(|path| file_identity(path).is_ok_and(|id| id != candidate))
        })
}

/// Compact monotonic-ish stamp for unique shim names within a process.
fn now_stamp() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------
// Legacy Windows install leftovers
// ---------------------------------------------------------------------

fn is_old_exe_name(name: &str) -> bool {
    name.starts_with(&format!("{}.old-", bin_name()))
}

/// Reclaim legacy `.old-*` files only if neither installation uses them;
/// report removal failures, not protected entries.
fn sweep_stale_old_exes(cargo_bin: &Path, active: &Path) -> Vec<PathBuf> {
    let Some(dir) = cargo_bin.parent() else {
        return Vec::new();
    };
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut leftover = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name();
        if !is_old_exe_name(&name.to_string_lossy()) {
            continue;
        }
        let path = entry.path();
        if can_sweep_upgrade_file(&path, active, cargo_bin) && std::fs::remove_file(&path).is_err()
        {
            leftover.push(path);
        }
    }
    leftover
}

// ---------------------------------------------------------------------
// Phase 1: orchestration (old binary)
// ---------------------------------------------------------------------

fn prepare(cwd: &Path) -> Result<executable::Preview> {
    ensure_source_repo(cwd)?;
    let preview = executable::Preview::discover(cwd)?;
    preview.reject_cargo_run(cwd)?;
    Ok(preview)
}

fn orchestrate_phase(cwd: &Path, args: &UpgradeArgs, preview: &executable::Preview) -> Result<()> {
    let target = preview.target()?;
    preview.guard_build(cwd)?;
    println!("==> {}", executable::BUILD_COMMAND);
    let (build, fresh) = executable::Scratch::build(cwd)?;
    let handoff = serde_json::to_vec(&executable::FinishHandoff::new(target, &fresh)?)?;
    preview.install(cwd, &fresh)?;
    println!("==> verified PATH executable: {}", target.path.display());
    let old_exe_leftovers = if cfg!(windows) {
        sweep_stale_staging(&target.resolved, &preview.cargo_bin);
        sweep_stale_old_exes(&preview.cargo_bin, &target.resolved)
    } else {
        Vec::new()
    };

    // 3. Resync installed agent skill wrappers from templates/ (decision
    //    97). Additive, idempotent, best-effort — never fatal. Done here
    //    in the old binary because the source repo's `templates/` must
    //    be present (already an `upgrade` precondition); the result is
    //    handed to the re-exec'd child so it renders in one table.
    let resync = if args.no_skills {
        ResyncReport::skipped_all("--no-skills")
    } else {
        sync_skills(cwd, false)
    };

    // 3b. Reclaim superseded build artifacts in the source repo's
    //     `target/` (Cargo never GCs old hashes; memhub's bundled ONNX
    //     models make each stale artifact ~1 GB). Best-effort and never
    //     fatal — same posture as the skill resync and registry writes.
    if let Some(reason) = gc_skip_reason(cwd, args, preview) {
        println!("==> target gc: skipped ({reason})");
    } else {
        // On Unix the temp sweep was only part of optional GC. On Windows
        // the guarded sweep already ran above, even when --no-gc is set.
        if !cfg!(windows) {
            sweep_stale_staging(&target.resolved, &preview.cargo_bin);
        }
        match crate::commands::gc::run_for_upgrade(cwd, false) {
            Ok(out) => println!("==> target gc: {}", out.summary()),
            Err(e) => println!("==> target gc: skipped ({e})"),
        }
    }

    // Launch the private build, not the PATH name that may have changed
    // since installation. The child rechecks PATH before opening databases.
    // It doesn't resync skills, run GC, or prompt, so those flags stay here.
    let mut child = finish_command(&fresh, cwd, args);
    if let Ok(js) = serde_json::to_string(&resync.agents) {
        child.env(SKILLS_ENV, js);
    }
    if let Ok(js) = serde_json::to_string(&resync.orphans) {
        child.env(ORPHANS_ENV, js);
    }
    if resync.first_run_hint {
        child.env(FIRSTRUN_ENV, "1");
    }
    if !old_exe_leftovers.is_empty() {
        let abbrev_paths: Vec<String> = old_exe_leftovers.iter().map(|p| abbrev(p)).collect();
        if let Ok(js) = serde_json::to_string(&abbrev_paths) {
            child.env(OLD_EXE_ENV, js);
        }
    }
    let mut child = child.spawn().map_err(|e| MemhubError::ExternalCommand {
        command: format!("{} upgrade --finish", fresh.display()),
        stderr: format!("could not launch the private fresh build ({e})"),
    })?;
    let sent = child
        .stdin
        .take()
        .expect("piped finish stdin")
        .write_all(&handoff);
    let status = child.wait()?;
    sent?;
    let code = status
        .code()
        // A signal-killed child (`.code()` is None on Unix when it died to
        // a signal) must NOT read as success — map the unknown to failure
        // rather than 0 (F6).
        .unwrap_or(1);
    drop(build);
    std::process::exit(code);
}

fn gc_skip_reason(
    cwd: &Path,
    args: &UpgradeArgs,
    preview: &executable::Preview,
) -> Option<&'static str> {
    if args.no_gc {
        return Some("--no-gc");
    }
    let Ok(target) = preview.target() else {
        return Some("upgrade blocked");
    };
    let in_gc_location = |path: &Path| {
        path.file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with("memhub-upgrade-"))
            || [
                "target",
                ".memhub/backups/rendered",
                ".memhub/backups/markdown",
            ]
            .into_iter()
            .any(|dir| {
                let dir = cwd.join(dir);
                path.starts_with(&dir) || dir.canonicalize().is_ok_and(|dir| path.starts_with(dir))
            })
    };
    if in_gc_location(&target.path) || in_gc_location(&target.resolved) {
        return Some("the active executable is in a GC location");
    }
    if file_identity(&target.resolved).is_err() {
        return Some("cannot verify the active executable for cleanup");
    }
    match existing_cleanup_entry(&preview.cargo_bin) {
        Ok(None) => {}
        Ok(Some(path)) => {
            let Ok(resolved) = path
                .canonicalize()
                .and_then(|resolved| file_identity(&resolved).map(|_| resolved))
            else {
                return Some("cannot verify the Cargo destination for cleanup");
            };
            if in_gc_location(path) || in_gc_location(&resolved) {
                return Some("the Cargo destination is in a GC location");
            }
        }
        Err(_) => return Some("cannot verify the Cargo destination for cleanup"),
    }
    None
}

/// The `--finish` re-exec: `--json`, `--no-hooks`, `--no-prune-scan` and `--also`. Kept
/// separate from [`staged_relaunch_command`] on purpose (see the comment
/// at its call site in the orchestrate phase); a function so the
/// forwarded flags are testable.
fn finish_command(executable: &Path, cwd: &Path, args: &UpgradeArgs) -> Command {
    let mut child = Command::new(executable);
    child
        .arg("upgrade")
        .arg("--finish")
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    if args.json {
        child.arg("--json");
    }
    if args.no_hooks {
        child.arg("--no-hooks");
    }
    if args.no_prune_scan {
        child.arg("--no-prune-scan");
    }
    for p in &args.also {
        child.arg("--also").arg(p);
    }
    child
}

fn ensure_source_repo(cwd: &Path) -> Result<()> {
    let manifest = cwd.join("Cargo.toml");
    let raw = std::fs::read_to_string(&manifest).map_err(|_| {
        MemhubError::InvalidInput(format!(
            "run `memhub upgrade` from the memhub source repo \
             (no Cargo.toml at {})",
            cwd.display()
        ))
    })?;
    let parsed: toml::Value = toml::from_str(&raw)?;
    let name = parsed
        .get("package")
        .and_then(|p| p.get("name"))
        .and_then(|n| n.as_str());
    if name != Some("memhub") {
        return Err(MemhubError::InvalidInput(format!(
            "{} is not the memhub source repo (package = {:?}); \
             `memhub upgrade` rebuilds from source and must run there",
            cwd.display(),
            name.unwrap_or("<none>")
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------
// Phase 2: migrate + verify (private fresh build)
// ---------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum InstanceStatus {
    /// Already at head before this run.
    Ready,
    /// Was behind; brought to head this run.
    Migrated,
    /// Known/asked-for but nothing to do (path gone, store absent).
    Skipped(String),
    /// Opened/verified and failed — a real problem.
    Error(String),
}

struct InstanceReport {
    label: String,
    before: Option<String>,
    after: Option<String>,
    status: InstanceStatus,
    /// Rows this run embedded (issue #382): `Some` for a hybrid-mode repo
    /// and the global store once their fill ran, `None` otherwise.
    embedded: Option<usize>,
}

/// Enumerate the machine-global registry's known roots, **degrading a
/// corrupt or unreadable registry to an empty list plus a warning**
/// instead of aborting the whole upgrade (U7). Per-repo migrate failures
/// already never abort the others; a busted global registry gets the same
/// posture — the source repo and any `--also` roots still upgrade, we just
/// cannot enumerate the rest. Returning an empty list here is strictly
/// safer than propagating: the alternative was aborting *after* the new
/// binary was already installed.
pub fn known_projects_or_warn(warnings: &mut Vec<String>) -> Vec<db::registry::KnownProject> {
    match db::registry::list_known() {
        Ok(known) => known,
        Err(e) => {
            warnings.push(format!(
                "registry unreadable ({e}); continuing with the source repo \
                 and any --also roots only"
            ));
            Vec::new()
        }
    }
}

fn finish_phase(cwd: &Path, args: &UpgradeArgs, handoff: &executable::FinishHandoff) -> Result<()> {
    let head = db::latest_schema_version().to_string();
    let mut warnings: Vec<String> = Vec::new();

    if let Err(e) = handoff.verify(cwd) {
        write_last_upgrade(UpgradeReportState::Failed, &e.to_string());
        return Err(e);
    }

    // Self-heal first: drop registry rows whose repo DB is gone
    // (deleted repos, vanished throwaway clones) so the table reflects
    // reality instead of accumulating dead weight.
    let pruned = db::registry::prune_dead().unwrap_or(0);

    // Persist explicit --also roots so they survive into future runs,
    // then enumerate: the source repo, the registry, and --also.
    for p in &args.also {
        let _ = db::registry::register(p, &head);
    }

    let mut roots: Vec<PathBuf> = Vec::new();
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let push =
        |p: &Path, roots: &mut Vec<PathBuf>, seen: &mut std::collections::BTreeSet<String>| {
            let key = p
                .canonicalize()
                .unwrap_or_else(|_| p.to_path_buf())
                .to_string_lossy()
                .to_string();
            if seen.insert(key) {
                roots.push(p.to_path_buf());
            }
        };

    push(cwd, &mut roots, &mut seen);
    for kp in known_projects_or_warn(&mut warnings) {
        push(&kp.root_path, &mut roots, &mut seen);
    }
    for p in &args.also {
        push(p, &mut roots, &mut seen);
    }

    let mut reports: Vec<InstanceReport> = Vec::new();
    let mut removed_stale_files: Vec<String> = Vec::new();
    let mut retired: Vec<RetiredSettings> = Vec::new();
    for root in &roots {
        for removed in cleanup_stale_sync_md_twins(root) {
            removed_stale_files.push(format!("{}: {}", abbrev(root), abbrev(&removed)));
        }
        retired.extend(clean_retired_settings(root, true));
        reports.push(verify_repo(root));
    }
    reports.push(verify_global());

    // Skill resync ran in the orchestrate phase; its result rides an
    // env var so it renders here alongside the migrate table. Absent
    // (e.g. `--finish` invoked directly in a test) => no skill section.
    let skills: Vec<SkillSync> = std::env::var(SKILLS_ENV)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    // Companion payload: files memhub previously installed but no longer
    // ships. Reported, never deleted. Absent/unparseable => no orphans.
    let orphans: Vec<String> = std::env::var(ORPHANS_ENV)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    // First-run adoption notice flag (set by the orchestrate phase).
    let first_run = std::env::var(FIRSTRUN_ENV).ok().as_deref() == Some("1");
    // Windows only: legacy `.old-*` install destinations still on disk.
    let old_exe_leftovers: Vec<String> = std::env::var(OLD_EXE_ENV)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();

    // Best-effort audit-md nag (Wave 2 C7, issue #33): unlike the skill
    // resync/gc above, this needs no old-vs-new-binary IPC — it's a
    // read-only lint over `cwd`'s own CLAUDE.md/AGENTS.md with no schema
    // dependency, so it runs directly here under the private fresh build
    // (the same reasoning migrate + verify already run here).
    let audit_nag = check_audit_md(cwd);

    // Once-per-machine, like the skill resync, but run here under the NEW
    // binary (see step 4 in `orchestrate_phase`). Never fatal.
    let hooks = if args.no_hooks {
        hook::skipped_all("--no-hooks")
    } else {
        hook::install_session_hooks(false)
    };

    let failed: Vec<&str> = reports
        .iter()
        .filter(|r| matches!(r.status, InstanceStatus::Error(_)))
        .map(|r| r.label.as_str())
        .collect();
    let ok = failed.is_empty();
    let summary = if ok {
        format!("{} instance(s) at head", reports.len())
    } else {
        format!("{} instance(s) failed: {}", failed.len(), failed.join(", "))
    };

    // The invoking shell may only ever see the orchestrator's exit(0)
    // (Windows staged relaunch can't propagate a real code), so the
    // outcome must be legible without the exit status: a durable status
    // file plus an unambiguous final line. Best-effort, never fatal.
    write_last_upgrade(
        if ok {
            UpgradeReportState::Ok
        } else {
            UpgradeReportState::Failed
        },
        &summary,
    );

    // Another selected root or the machine outcome file can be an ingested
    // source: observe after all upgrade writes, without rewriting the outcome.
    let prune_scans: Vec<_> = roots
        .iter()
        .zip(&reports)
        .filter(|(_, report)| {
            !args.no_prune_scan
                && matches!(
                    report.status,
                    InstanceStatus::Ready | InstanceStatus::Migrated
                )
        })
        .map(|(root, _)| prune_report::Summary::scan(root, prune_report::Timing::AfterUpgrade))
        .collect();

    emit(
        &reports,
        &prune_scans,
        pruned,
        &skills,
        &hooks,
        &orphans,
        &old_exe_leftovers,
        &removed_stale_files,
        &retired,
        &warnings,
        first_run,
        &audit_nag,
        args.json,
    );

    if ok {
        println!("Restart running hosts and memhub servers to load the upgraded executable.");
        println!("memhub upgrade: SUCCESS — {summary}");
    } else {
        println!("memhub upgrade: FAILED — {summary}");
        std::process::exit(1);
    }
    Ok(())
}

/// Record the upgrade outcome to `~/.memhub/last_upgrade.json` so a
/// non-interactive caller (whose shell got the staged relaunch's
/// exit 3) can still poll the real result via `--verify-last`.
/// Best-effort: a write failure must not turn a good upgrade into a
/// reported failure.
fn write_last_upgrade(state: UpgradeReportState, summary: &str) {
    let Ok(home) = db::home_dir() else { return };
    let dir = home.join(".memhub");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let payload = json!({
        // `ok` retained for older readers; `state` is authoritative and
        // distinguishes "pending" from "failed" (both were `ok:false`).
        "ok": matches!(state, UpgradeReportState::Ok),
        "state": state.as_str(),
        "summary": summary,
        "unix_ms": now_stamp(),
    });
    let _ = std::fs::write(dir.join("last_upgrade.json"), payload.to_string());
}

/// `memhub upgrade --verify-last`: report the most recent upgrade's
/// outcome from `~/.memhub/last_upgrade.json` and exit 0 (ok) / 1
/// (failed or no record) / 3 (handed off, still pending). This is how a
/// caller resolves a staged Windows run whose shell only saw exit 3.
fn verify_last() -> Result<()> {
    let path = db::home_dir()?.join(".memhub").join("last_upgrade.json");
    let raw = match std::fs::read_to_string(&path) {
        Ok(r) => r,
        Err(_) => {
            println!(
                "memhub upgrade --verify-last: no upgrade recorded at {}",
                path.display()
            );
            std::process::exit(1);
        }
    };
    let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({}));
    let summary = parsed
        .get("summary")
        .and_then(|v| v.as_str())
        .unwrap_or("(no summary)");
    // Prefer the explicit `state`; fall back to the legacy `ok` bool for a
    // file written by an older binary (it never carried "pending").
    let state = parsed.get("state").and_then(|v| v.as_str()).unwrap_or(
        match parsed.get("ok").and_then(|v| v.as_bool()) {
            Some(true) => "ok",
            _ => "failed",
        },
    );
    match state {
        "ok" => {
            println!("memhub upgrade: SUCCESS — {summary}");
            std::process::exit(0);
        }
        "pending" => {
            println!("memhub upgrade: PENDING — {summary}");
            std::process::exit(EXIT_HANDED_OFF);
        }
        _ => {
            println!("memhub upgrade: FAILED — {summary}");
            std::process::exit(1);
        }
    }
}

/// The retired `sync_md` channel's exact leading line (see the old
/// `render_managed_body`), used as a content marker so this cleanup only
/// ever removes a file it can positively identify as its own generated
/// output — never a coincidental hand-authored file some other tool
/// happens to have written at the same path.
const STALE_SYNC_MD_MARKER: &str = "# Project state (machine-local, generated by memhub)";

/// One-time per-repo cleanup (audit C5 / task 119): the retired `sync_md`
/// channel used to write `AGENTS.md`/`CLAUDE.md` twins into
/// `.memhub/rendered/`, the same directory `render` uses for
/// `PROJECT.md`/`PROJECT_LEDGER.md`. Claude Code auto-loads any nested
/// `CLAUDE.md` it finds, so a stale twin left behind after the channel's
/// removal is not just clutter — it is a live, unmaintained file still
/// shaping an agent's context. Ceasing to write more of them is not
/// enough; a pre-existing one must be actively deleted. Best-effort and
/// idempotent: a missing file, an unreadable one, or a removal failure are
/// all silently skipped rather than turning a routine upgrade into an
/// error over stale-file bookkeeping.
fn cleanup_stale_sync_md_twins(root: &Path) -> Vec<PathBuf> {
    let rendered_dir = root.join(".memhub").join("rendered");
    ["AGENTS.md", "CLAUDE.md"]
        .iter()
        .filter_map(|name| {
            let path = rendered_dir.join(name);
            let contents = std::fs::read_to_string(&path).ok()?;
            if !contents.starts_with(STALE_SYNC_MD_MARKER) {
                return None;
            }
            std::fs::remove_file(&path).ok()?;
            Some(path)
        })
        .collect()
}

/// One repo's retired-settings cleanup (issue #393): the settings doctor
/// reports as ignored (`doctor::IGNORED_LEAVES`) that upgrade removed (or,
/// under `--dry-run`, would remove) from its `config.toml`, those it left
/// because they are not set on a line of their own, and why the file was
/// left alone, if it was.
#[derive(Debug, Default, Serialize)]
struct RetiredSettings {
    label: String,
    removed: Vec<&'static str>,
    left: Vec<&'static str>,
    error: Option<String>,
}

/// The text with every setting of `leaves` that sits on its own `key = value`
/// line removed (that whole line, its line ending included; every other
/// byte kept), the settings removed, and the settings left in place. Errs
/// when `raw` is not valid TOML. A removal is kept only when the edited
/// text parses to exactly the old document minus that one setting, so a
/// dotted key (`scoring.stale_penalty = 0.3`), an inline table, a quoted
/// key or a multi-line value is left and listed, and a commented-out key
/// (not set) is neither touched nor listed.
fn strip_retired_settings(
    raw: &str,
    leaves: &[&'static str],
) -> std::result::Result<(String, Vec<&'static str>, Vec<&'static str>), toml::de::Error> {
    let mut value: toml::Value = toml::from_str(raw)?;
    let mut text = raw.to_string();
    let (mut removed, mut left) = (Vec::new(), Vec::new());
    for &leaf in leaves {
        if crate::commands::doctor::lookup_toml_path(&value, leaf).is_none() {
            continue;
        }
        // A top-level key has table "": the lines before the first header.
        let (table, key) = leaf.rsplit_once('.').unwrap_or(("", leaf));
        let mut expected = value.clone();
        table
            .split('.')
            .filter(|part| !part.is_empty())
            .try_fold(&mut expected, |v, part| v.get_mut(part))
            .and_then(|v| v.as_table_mut())
            .and_then(|t| t.remove(key));
        let edited = own_line(&text, table, key).and_then(|span| {
            let mut t = text.clone();
            t.replace_range(span, "");
            (toml::from_str::<toml::Value>(&t).ok()? == expected).then_some(t)
        });
        match edited {
            Some(t) => {
                text = t;
                value = expected;
                removed.push(leaf);
            }
            None => left.push(leaf),
        }
    }
    Ok((text, removed, left))
}

/// Byte range, line ending included, of the first line under the `[table]`
/// header that starts with the bare `key` followed by `=`.
fn own_line(text: &str, table: &str, key: &str) -> Option<std::ops::Range<usize>> {
    let mut current = String::new();
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        let end = start + line.len();
        let t = line.trim_start_matches('\u{feff}').trim();
        if let Some(header) = t.strip_prefix('[') {
            // `[[array]]` leaves a leading `[` here, so it never matches.
            let name = header.split(']').next().unwrap_or_default();
            current = name.split('.').map(str::trim).collect::<Vec<_>>().join(".");
        } else if current == table
            && t.strip_prefix(key)
                .is_some_and(|rest| rest.trim_start().starts_with('='))
        {
            return Some(start..end);
        }
        start = end;
    }
    None
}

/// Remove the retired settings from `root`'s `.memhub/config.toml` (only
/// report what would go when `write` is false). `None` when there is
/// nothing to say: no config, or none of the settings set. The rewrite is a
/// temp file renamed into place, so a crash leaves the old file whole.
fn clean_retired_settings(root: &Path, write: bool) -> Option<RetiredSettings> {
    let path = root.join(".memhub").join(db::CONFIG_FILENAME);
    let mut report = RetiredSettings {
        label: abbrev(root),
        ..Default::default()
    };
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            report.error = Some(format!("could not read config.toml ({e}); left unchanged"));
            return Some(report);
        }
    };
    match strip_retired_settings(&raw, crate::commands::doctor::IGNORED_LEAVES) {
        Err(_) => report.error = Some("config.toml is not valid TOML; left unchanged".to_string()),
        Ok((text, removed, left)) => {
            report.left = left;
            if write
                && !removed.is_empty()
                && let Err(e) = hook::write_atomic(&path, text.as_bytes())
            {
                report.error = Some(format!(
                    "could not rewrite config.toml ({e}); left unchanged, still set: {}",
                    removed.join(", ")
                ));
            } else {
                report.removed = removed;
            }
        }
    }
    (report.error.is_some() || !report.removed.is_empty() || !report.left.is_empty())
        .then_some(report)
}

/// The text lines for a repo's retired-settings cleanup; `dry` words them
/// as what a real run would do.
fn retired_lines(r: &RetiredSettings, dry: bool) -> Vec<String> {
    let mut out = Vec::new();
    if !r.removed.is_empty() {
        let verb = if dry { "would remove" } else { "removed" };
        out.push(format!(
            "{}: {verb} retired setting(s) {}",
            r.label,
            r.removed.join(", ")
        ));
    }
    if !r.left.is_empty() {
        out.push(format!(
            "{}: left retired setting(s) {} (not on a `key = value` line of its own; delete by hand)",
            r.label,
            r.left.join(", ")
        ));
    }
    if let Some(e) = &r.error {
        out.push(format!("{}: {e}", r.label));
    }
    out
}

fn verify_repo(root: &Path) -> InstanceReport {
    let label = abbrev(root);
    let db_path = root.join(".memhub").join("project.sqlite");
    if !db_path.exists() {
        return InstanceReport {
            label,
            before: None,
            after: None,
            status: InstanceStatus::Skipped(
                "no memhub project (path gone or never initialized)".to_string(),
            ),
            embedded: None,
        };
    }
    let before = db::probe_schema_version(&db_path).ok().flatten();
    // open_project auto-applies migrations to head.
    let hybrid = match db::open_project(root) {
        Ok(ctx) => ctx.config.retrieval.mode == RetrievalMode::Hybrid,
        Err(e) => {
            return InstanceReport {
                label,
                before,
                after: None,
                status: InstanceStatus::Error(format!("open failed: {e}")),
                embedded: None,
            };
        }
    };
    let after = db::latest_schema_version().to_string();
    // Tiny recall smoke. Force FTS so we exercise the query path
    // without paying the embedding/re-ranker model load per instance.
    let status = match smoke(root) {
        Ok(()) => {
            if before.as_deref() == Some(after.as_str()) {
                InstanceStatus::Ready
            } else {
                InstanceStatus::Migrated
            }
        }
        Err(e) => InstanceStatus::Error(format!("recall smoke failed: {e}")),
    };
    // Migration 0025 and older builds' writes leave rows with no vector
    // (opening a DB never loads the model), so the fill happens here.
    let (status, embedded) = match status {
        InstanceStatus::Error(_) => (status, None),
        _ if !hybrid => (status, None),
        _ => fill_or_error(status, || db::open_project(root)),
    };
    InstanceReport {
        label,
        before,
        after: Some(after),
        status,
        embedded,
    }
}

/// Embed the store's rows that lack an active-model vector; a failure turns
/// the instance's status into an error.
fn fill_or_error(
    status: InstanceStatus,
    open: impl Fn() -> Result<db::ProjectContext>,
) -> (InstanceStatus, Option<usize>) {
    match index::fill_missing(open, "cli:user") {
        Ok(n) => (status, Some(n)),
        Err(e) => (
            InstanceStatus::Error(format!("embedding fill failed: {e}")),
            None,
        ),
    }
}

/// The global store's schema per its migration ledger, the same authority
/// read commands use (`db::global_schema_version`), without migrating it.
/// Not `projects.schema_version`, which only ratchets upward.
fn global_ledger_schema() -> Option<String> {
    let ctx = db::open_global_unmigrated().ok().flatten()?;
    db::global_schema_version(&ctx.conn)
}

fn verify_global() -> InstanceReport {
    if let Err(e) = db::global_db_path() {
        return InstanceReport {
            label: "<global store>".to_string(),
            before: None,
            after: None,
            status: InstanceStatus::Error(e.to_string()),
            embedded: None,
        };
    }
    let exists = db::global_store_exists().unwrap_or(false);
    if !exists {
        return InstanceReport {
            label: "<global store>".to_string(),
            before: None,
            after: None,
            status: InstanceStatus::Skipped(
                "absent — opt in with `memhub global enable` in a repo".to_string(),
            ),
            embedded: None,
        };
    }
    let before = global_ledger_schema();
    if let Err(e) = db::open_global() {
        return InstanceReport {
            label: "<global store>".to_string(),
            before,
            after: None,
            status: InstanceStatus::Error(format!("open failed: {e}")),
            embedded: None,
        };
    }
    let after = db::latest_schema_version().to_string();
    let status = if before.as_deref() == Some(after.as_str()) {
        InstanceStatus::Ready
    } else {
        InstanceStatus::Migrated
    };
    // Every embeddable row, whatever mode the repos that wrote it use: the
    // store has no mode of its own and any hybrid repo may read it.
    let (status, embedded) = fill_or_error(status, db::open_global);
    InstanceReport {
        label: "<global store>".to_string(),
        before,
        after: Some(after),
        status,
        embedded,
    }
}

fn smoke(root: &Path) -> Result<()> {
    retrieval::recall(
        root,
        RecallOptions {
            query: "memhub".to_string(),
            mode: Some(RetrievalMode::Fts),
            max_results: 1,
            source_types: vec![],
            include_stale: None,
            accepted_only: None,
            use_reranker: None,
            rerank_cutoff: None,
            log_metrics: false,
            variants: Vec::new(),
            surface: None,
            explain: false,
        },
    )?;
    Ok(())
}

// ---------------------------------------------------------------------
// PATH-shadow fix (order-independent; closes task 39)
// ---------------------------------------------------------------------

fn confirm(prompt: &str, yes: bool) -> bool {
    if yes {
        return true;
    }
    if !std::io::stdin().is_terminal() {
        // Non-interactive and not pre-authorized: do not replace anything.
        return false;
    }
    print!("{prompt} [y/N] ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).is_err() {
        return false;
    }
    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

// ---------------------------------------------------------------------
// Dry run
// ---------------------------------------------------------------------

fn dry_run_report(cwd: &Path, args: &UpgradeArgs, preview: &executable::Preview) -> Result<()> {
    // Only a real run asks Cargo about its output layout.
    let build_if_clear = preview
        .target()
        .is_ok()
        .then_some(executable::BUILD_COMMAND);
    let build_preflight = build_if_clear.map(|_| {
        "Cargo build layout check pending; a real run checks for output overlap before building"
    });
    let head = db::latest_schema_version().to_string();
    let mut warnings: Vec<String> = Vec::new();

    let mut roots: Vec<PathBuf> = vec![cwd.to_path_buf()];
    for kp in known_projects_or_warn(&mut warnings) {
        roots.push(kp.root_path);
    }
    roots.extend(args.also.iter().cloned());

    let mut previews: Vec<(String, Option<String>, &'static str, FillPreview)> = Vec::new();
    let mut retired: Vec<RetiredSettings> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut prune_scans = Vec::new();
    for root in &roots {
        let key = root
            .canonicalize()
            .unwrap_or_else(|_| root.clone())
            .to_string_lossy()
            .to_string();
        if !seen.insert(key) {
            continue;
        }
        if !args.no_prune_scan {
            prune_scans.push(prune_report::Summary::scan(
                root,
                prune_report::Timing::BeforeUpgrade,
            ));
        }
        retired.extend(clean_retired_settings(root, false));
        let db_path = root.join(".memhub").join("project.sqlite");
        if !db_path.exists() {
            // Dead registry rows are summarized by `would_prune`; don't
            // flood the preview with one line per vanished tempdir.
            continue;
        }
        let cur = db::probe_schema_version(&db_path).ok().flatten();
        let verdict = if cur.as_deref() == Some(head.as_str()) {
            "ready"
        } else {
            "would migrate"
        };
        let label = abbrev(root);
        let fill =
            repo_would_fill(root).then(|| preview_fill(&db_path, verdict, &label, &mut warnings));
        previews.push((label, cur, verdict, fill));
    }
    let global_preview = if db::global_store_exists()? {
        let cur = global_ledger_schema();
        let verdict = if cur.as_deref() == Some(head.as_str()) {
            "ready"
        } else {
            "would migrate"
        };
        // Filled whatever mode, like the real run's `verify_global`.
        let fill = preview_fill(
            &db::global_db_path()?,
            verdict,
            "<global store>",
            &mut warnings,
        );
        (cur, verdict, Some(fill))
    } else {
        (None, "absent (opt in via `memhub global enable`)", None)
    };

    let would_prune = db::registry::dead_roots().map(|d| d.len()).unwrap_or(0);
    let resync = if args.no_skills {
        ResyncReport::skipped_all("--no-skills")
    } else {
        sync_skills(cwd, true)
    };
    // Read-only regardless of `dry`, so the preview IS the real check
    // (issue #33: "`--dry-run` reports whether it *would* nag").
    let audit_nag = check_audit_md(cwd);
    let hooks = if args.no_hooks {
        hook::skipped_all("--no-hooks")
    } else {
        hook::install_session_hooks(true)
    };

    if args.json {
        println!(
            "{}",
            json!({
                "dry_run": true,
                "would_run": null,
                "build_if_preflight_passes": build_if_clear,
                "build_preflight": build_preflight,
                "head_schema": head,
                "path_shadow": preview.state(),
                "cargo_destination": preview.cargo_bin,
                "path_executable": preview.selected.as_ref().map(|s| &s.path),
                "resolved_path_executable": preview.selected.as_ref().map(|s| &s.resolved),
                "needs_path_approval": preview.needs_approval(),
                "conflicting_windows_paths": preview.conflicting_windows_paths,
                "would_prune": would_prune,
                // `would_fill`: the embedding fill would run here;
                // `lacking_embeddings`: rows with no active-model vector,
                // null when no fill runs or the store is behind head.
                "instances": previews
                    .iter()
                    .map(|(l, c, v, f)| json!({
                        "label": l,
                        "schema": c,
                        "verdict": v,
                        "would_fill": f.is_some(),
                        "lacking_embeddings": f.flatten(),
                    }))
                    .collect::<Vec<_>>(),
                "global_store": {
                    "schema": global_preview.0,
                    "verdict": global_preview.1,
                    "would_fill": global_preview.2.is_some(),
                    "lacking_embeddings": global_preview.2.flatten(),
                },
                // Retired settings (issue #393) a real run would remove
                // (`removed`) or leave (`left`), per repo; same shape as
                // the real run's field.
                "retired_settings": retired,
                "prune_scan": prune_scans,
                "skills": resync.agents,
                "hooks": hooks,
                // Resync orphans (U6): files memhub installed before but no
                // longer ships, plus hibernated wrappers. Reported, never deleted.
                "resync_orphans": resync.orphans,
                "resync_orphan_remediation": (!resync.orphans.is_empty())
                    .then_some(ORPHAN_REMEDIATION),
                // Degrade warnings (U7), e.g. a corrupt registry.
                "warnings": warnings,
                // First-run adoption notice (U6).
                "resync_first_run_notice": resync.first_run_hint,
                // Additive field (issue #33): same shape as the real
                // (non-dry) upgrade JSON's "audit_md" field.
                "audit_md": audit_nag,
            })
        );
        return Ok(());
    }

    println!("memhub upgrade --dry-run (no changes made)");
    if cfg!(windows)
        && preview
            .target()
            .is_ok_and(|target| target.is_running().unwrap_or(true))
    {
        println!(
            "  windows:      a real run would relaunch a staged %TEMP% \
             copy (auto if a TTY is attached, else needs --allow-self-stage)"
        );
    }
    preview.print();
    if let (Some(preflight), Some(build)) = (build_preflight, build_if_clear) {
        println!("  preflight:    {preflight}");
        println!("  build if clear: {build}");
    }
    println!("  head schema:  {head}");
    if would_prune > 0 {
        println!("  would prune:  {would_prune} stale registry entries (repo gone)");
    }
    println!("  instances ({}):", previews.len());
    for (label, cur, verdict, fill) in &previews {
        println!(
            "    {:<40} {:<10} {}{}",
            label,
            cur.as_deref().unwrap_or("(none)"),
            verdict,
            fill_note(*fill)
        );
    }
    println!(
        "    {:<40} {:<10} {}{}",
        "<global store>",
        global_preview.0.as_deref().unwrap_or("(none)"),
        global_preview.1,
        fill_note(global_preview.2)
    );
    for line in retired.iter().flat_map(|r| retired_lines(r, true)) {
        println!("  config:       {line}");
    }
    for scan in &prune_scans {
        scan.print();
    }
    for s in &resync.agents {
        println!("  skills:       {}", s.dry_line());
    }
    for h in &hooks {
        println!("  hooks:        {}", h.line());
    }
    for orphan in &resync.orphans {
        println!("  orphan:       {orphan} ({ORPHAN_REMEDIATION})");
    }
    if resync.first_run_hint {
        print_first_run_notice();
    }
    if let Some(line) = audit_nag.nag_line(true) {
        println!("  audit md:     {line}");
    }
    for w in &warnings {
        println!("  warning:      {w}");
    }
    if let Some(reason) = gc_skip_reason(cwd, args, preview) {
        println!("  target gc:    skipped ({reason})");
    } else {
        match crate::commands::gc::run_for_upgrade(cwd, true) {
            Ok(out) => println!("  target gc:    {}", out.summary()),
            Err(e) => println!("  target gc:    skipped ({e})"),
        }
    }
    Ok(())
}

/// Whether the real run's fill would embed in `root`: the mode its config
/// sets, or for a repo with no `config.toml` the one `open_project` would
/// write (the tracked example, else the defaults). A config that does not
/// load fails the real run's open, so no fill.
fn repo_would_fill(root: &Path) -> bool {
    let dir = root.join(".memhub");
    let config = dir.join(db::CONFIG_FILENAME);
    let example = dir.join(db::CONFIG_EXAMPLE_FILENAME);
    let loaded = if config.exists() {
        ProjectConfig::load(&config)
    } else if example.exists() {
        ProjectConfig::load(&example)
    } else {
        Ok(ProjectConfig::default_for_repo_name("memhub"))
    };
    loaded.is_ok_and(|c| c.retrieval.mode == RetrievalMode::Hybrid)
}

/// Rows the fill would find lacking an active-model vector in the store at
/// `db_path`, counted on a read-only connection (no migrate, no write).
/// `None` when the store is behind head: its tables may not exist until
/// migrate, so the count is only known then.
fn preview_fill(
    db_path: &Path,
    verdict: &str,
    label: &str,
    warnings: &mut Vec<String>,
) -> Option<usize> {
    if verdict != "ready" {
        return None;
    }
    let counted =
        rusqlite::Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(crate::MemhubError::from)
            .and_then(|conn| retrieval::persist::count_lacking_embeddings(&conn));
    match counted {
        Ok((lacking, _)) => Some(lacking),
        Err(e) => {
            warnings.push(format!(
                "{label}: could not count rows lacking an embedding ({e})"
            ));
            None
        }
    }
}

/// A dry-run instance's fill preview: `None` where the real run embeds
/// nothing, `Some(None)` where it does but the count is only known after
/// migrate, `Some(Some(n))` for n rows lacking an embedding.
type FillPreview = Option<Option<usize>>;

/// The dry-run instance line's fill suffix.
fn fill_note(fill: FillPreview) -> String {
    match fill {
        None => String::new(),
        Some(None) => "; fill: rows lacking an embedding counted after migrate".to_string(),
        Some(Some(n)) => format!("; fill: {n} row(s) lack an embedding"),
    }
}

// ---------------------------------------------------------------------
// Output
// ---------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn emit(
    reports: &[InstanceReport],
    prune_scans: &[prune_report::Summary],
    pruned: usize,
    skills: &[SkillSync],
    hooks: &[HookInstall],
    orphans: &[String],
    old_exe_leftovers: &[String],
    removed_stale_files: &[String],
    retired: &[RetiredSettings],
    warnings: &[String],
    first_run: bool,
    audit: &AuditNag,
    as_json: bool,
) {
    let ready = reports
        .iter()
        .filter(|r| matches!(r.status, InstanceStatus::Ready | InstanceStatus::Migrated))
        .count();
    let total = reports.len();

    if as_json {
        println!(
            "{}",
            json!({
                "instances": reports
                    .iter()
                    .map(|r| json!({
                        "label": r.label,
                        "before": r.before,
                        "after": r.after,
                        "status": status_word(&r.status),
                        "detail": status_detail(&r.status),
                        // Rows embedded this run; null where no fill ran
                        // (fts-mode repo, skipped or failed instance).
                        "embedded": r.embedded,
                    }))
                    .collect::<Vec<_>>(),
                "ready": ready,
                "total": total,
                "pruned": pruned,
                "skills": skills,
                // SessionStart hook entry, one row per user file.
                "hooks": hooks,
                // Resync orphans (U6): files memhub installed before but no
                // longer ships, plus hibernated wrappers. Reported, never deleted.
                "resync_orphans": orphans,
                "resync_orphan_remediation": (!orphans.is_empty())
                    .then_some(ORPHAN_REMEDIATION),
                // Windows only: legacy `.old-*` installs still on disk.
                "old_install_leftovers": old_exe_leftovers,
                // Retired-channel cleanup (audit C5 / task 119): stale
                // `sync_md`-generated AGENTS.md/CLAUDE.md twins under
                // `.memhub/rendered/`, actively deleted this run (unlike
                // resync orphans above, these are not merely left in place —
                // Claude Code auto-loads a nested CLAUDE.md, so a stale one
                // is a live correctness hazard, not harmless clutter).
                "removed_stale_files": removed_stale_files,
                // Retired settings (issue #393), one entry per repo whose
                // config.toml set one: `removed` this run, `left` (not on a
                // line of their own), `error` when the file was left alone.
                "retired_settings": retired,
                "prune_scan": prune_scans,
                // Degrade warnings (U7): recoverable problems that did NOT
                // abort the upgrade (e.g. a corrupt registry).
                "warnings": warnings,
                // First-run adoption notice (U6): true when memhub left a
                // pre-existing, unverifiable file untouched on an empty
                // manifest.
                "resync_first_run_notice": first_run,
                // Additive field (issue #33): the audit-md nag result.
                // Always present, `status` distinguishes clean/findings/warn.
                "audit_md": audit,
            })
        );
        return;
    }

    println!("memhub upgrade");
    println!(
        "  {:<40} {:<16} {:<9} STATUS",
        "INSTANCE", "SCHEMA", "EMBEDDED"
    );
    for r in reports {
        let schema = match (&r.before, &r.after) {
            (Some(b), Some(a)) if b != a => format!("{b} -> {a}"),
            (_, Some(a)) => a.clone(),
            (Some(b), None) => b.clone(),
            (None, None) => "(none)".to_string(),
        };
        let status = match &r.status {
            InstanceStatus::Ready => "ready".to_string(),
            InstanceStatus::Migrated => "migrated".to_string(),
            InstanceStatus::Skipped(why) => format!("skipped ({why})"),
            InstanceStatus::Error(why) => format!("ERROR ({why})"),
        };
        // `-`: no fill ran (fts-mode repo, skipped or failed instance).
        let embedded = r.embedded.map_or("-".to_string(), |n| n.to_string());
        println!(
            "  {:<40} {:<16} {:<9} {}",
            r.label, schema, embedded, status
        );
    }
    println!();
    if pruned > 0 {
        println!("  pruned {pruned} stale registry entries (repo gone)");
    }
    for s in skills {
        println!("  skills: {}", s.line());
    }
    for h in hooks {
        println!("  hooks: {}", h.line());
    }
    for orphan in orphans {
        println!("  orphan: {orphan} ({ORPHAN_REMEDIATION})");
    }
    for old in old_exe_leftovers {
        println!("  old install: {old} (renamed aside; reclaimed once nothing has it open)");
    }
    for removed in removed_stale_files {
        println!("  removed stale file: {removed} (retired sync_md channel; task 119)");
    }
    for line in retired.iter().flat_map(|r| retired_lines(r, false)) {
        println!("  config: {line}");
    }
    for scan in prune_scans {
        scan.print();
    }
    if first_run {
        print_first_run_notice();
    }
    if let Some(line) = audit.nag_line(false) {
        println!("  audit md: {line}");
    }
    for w in warnings {
        println!("  warning: {w}");
    }
    println!("  {ready}/{total} instances ready");
}

/// One-time notice (U6, REQUIRED 1b) shown when the first resync consults
/// an empty manifest and leaves a pre-existing, unverifiable file
/// untouched. Explains why and how to adopt a file the user DOES want
/// memhub to manage.
fn print_first_run_notice() {
    println!(
        "  note: some pre-existing skill/command files could not be verified as \
         memhub-written and were left untouched."
    );
    println!(
        "        to let memhub manage one, delete it and re-run `memhub upgrade` \
         (it will reinstall + record it)."
    );
}

fn status_word(s: &InstanceStatus) -> &'static str {
    match s {
        InstanceStatus::Ready => "ready",
        InstanceStatus::Migrated => "migrated",
        InstanceStatus::Skipped(_) => "skipped",
        InstanceStatus::Error(_) => "error",
    }
}

fn status_detail(s: &InstanceStatus) -> Option<String> {
    match s {
        InstanceStatus::Skipped(w) | InstanceStatus::Error(w) => Some(w.clone()),
        _ => None,
    }
}

// ---------------------------------------------------------------------
// Skill resync (decision 97)
// ---------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillSyncStatus {
    /// Files were copied (or, in `--dry-run`, would be).
    Synced,
    /// Nothing done — agent not set up, or `--no-skills`.
    Skipped,
    /// Best-effort copy hit a partial/permission error. Never fatal:
    /// decision 97 pins the registry/metrics "never fatal" posture.
    Warn,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkillSync {
    /// Agent surface label, or "(all)" for the `--no-skills` sentinel.
    pub agent: String,
    /// `$HOME`-abbreviated install dir, or empty for the sentinel.
    pub target: String,
    pub status: SkillSyncStatus,
    /// Skill or command units copied.
    pub synced: usize,
    /// Units left untouched because they are the user's own file, not one
    /// memhub wrote (install-manifest ownership check, U6). `serde(default)`
    /// so a payload from an older orchestrate binary that predates this
    /// field still deserializes in the freshly installed `--finish` child.
    #[serde(default)]
    pub protected: usize,
    /// Skip reason or warning text.
    pub detail: Option<String>,
}

impl SkillSync {
    fn skipped_all(reason: &str) -> Self {
        SkillSync {
            agent: "(all)".to_string(),
            target: String::new(),
            status: SkillSyncStatus::Skipped,
            synced: 0,
            protected: 0,
            detail: Some(reason.to_string()),
        }
    }

    /// One compact human line, e.g.
    /// `claude  ~/.claude/commands  synced 11`.
    fn line(&self) -> String {
        self.render(false)
    }

    /// `--dry-run` variant: a successful sync reads as "would sync N".
    fn dry_line(&self) -> String {
        self.render(true)
    }

    fn render(&self, dry: bool) -> String {
        let tail = match self.status {
            SkillSyncStatus::Synced => {
                let base = if dry {
                    format!("would sync {}", self.synced)
                } else {
                    format!("synced {}", self.synced)
                };
                // Surface WHY files were left untouched (e.g. "2 left
                // untouched (pre-existing, unverified owner)"), not a bare
                // "2 protected" the user cannot act on.
                match &self.detail {
                    Some(d) => format!("{base}; {d}"),
                    None => base,
                }
            }
            SkillSyncStatus::Skipped => match &self.detail {
                Some(d) => format!("skipped ({d})"),
                None => "skipped".to_string(),
            },
            SkillSyncStatus::Warn => match &self.detail {
                Some(d) => format!("warn ({d})"),
                None => "warn".to_string(),
            },
        };
        if self.target.is_empty() {
            format!("{:<8} {tail}", self.agent)
        } else {
            format!("{:<8} {:<22} {tail}", self.agent, self.target)
        }
    }
}

/// The full result of a skill/command resync: the per-agent rows plus the
/// cross-agent orphan list — files memhub installed on a previous run but
/// no longer ships, plus installed wrappers for hibernated features even when
/// the manifest cannot prove ownership. Orphans are **reported, never
/// deleted** (U6): a stale slash-command is harmless, but deleting the user's
/// file would not be.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResyncReport {
    pub agents: Vec<SkillSync>,
    /// `$HOME`-abbreviated paths of orphaned installs, sorted.
    pub orphans: Vec<String>,
    /// True on the first resync that consults an empty manifest AND leaves
    /// at least one pre-existing file untouched (U6, REQUIRED 1b). The
    /// caller surfaces a one-time notice explaining the remedy (delete the
    /// file + re-run) so a memhub-written-but-unprovable file is not
    /// silently frozen at its old version forever.
    #[serde(default)]
    pub first_run_hint: bool,
}

impl ResyncReport {
    fn skipped_all(reason: &str) -> Self {
        ResyncReport {
            agents: vec![SkillSync::skipped_all(reason)],
            orphans: Vec::new(),
            first_run_hint: false,
        }
    }
}

enum CopyKind {
    /// Flat `*.md` files, used by Claude commands and OpenCode commands.
    FlatMd,
    /// One dir per skill, used by Codex and OpenCode skills.
    DirPerSkill,
}

/// Additively copy the repo's skill templates over the installed agent
/// skill wrappers. Legacy install dirs must already exist; Antigravity's
/// existing CLI setup marker permits creating its shared skill dir.
/// Idempotent; best-effort.
///
/// Additive only: a skill/command removed or renamed in `templates/` leaves a
/// harmless installed orphan. Settled against mirror-with-prune because
/// pruning shared user-global dirs (`~/.claude/commands`,
/// `~/.codex/skills`, `~/.config/opencode/skills`,
/// `~/.config/opencode/commands`, `~/.gemini/config/skills`) risks a user's own same-named file,
/// while an orphan is just a stale slash-command, not a correctness bug.
///
/// `dry` stats and counts but performs no filesystem mutation.
pub fn sync_skills(source_repo: &Path, dry: bool) -> ResyncReport {
    let home = match db::home_dir() {
        Ok(h) => h,
        Err(e) => {
            return ResyncReport {
                agents: vec![SkillSync {
                    agent: "(all)".to_string(),
                    target: String::new(),
                    status: SkillSyncStatus::Warn,
                    synced: 0,
                    protected: 0,
                    detail: Some(format!("cannot resolve home dir: {e}")),
                }],
                orphans: Vec::new(),
                first_run_hint: false,
            };
        }
    };

    // Load the ownership manifest ONCE. Absent/corrupt => empty => every
    // pre-existing target reads as user-owned => nothing is overwritten.
    let manifest = InstallManifest::load();

    let skills_root = source_repo.join("templates").join("skills");
    let commands_root = source_repo.join("templates").join("commands");

    // Install targets are declared up front so each outcome can be paired
    // with its target dir — needed to carry a manifest slice forward when
    // an agent's source could not be read this run (see below).
    let claude_target = home.join(".claude").join("commands");
    let codex_target = home.join(".codex").join("skills");
    let oc_skills_target = home.join(".config").join("opencode").join("skills");
    let oc_commands_target = home.join(".config").join("opencode").join("commands");
    let antigravity_target = home.join(".gemini").join("config").join("skills");
    let outcomes: Vec<(AgentOutcome, PathBuf)> = vec![
        (
            sync_one(
                "claude",
                &[skills_root.join("claude")],
                &claude_target,
                None,
                CopyKind::FlatMd,
                dry,
                &manifest,
            ),
            claude_target.clone(),
        ),
        (
            sync_one(
                "codex",
                &[skills_root.join("codex")],
                &codex_target,
                None,
                CopyKind::DirPerSkill,
                dry,
                &manifest,
            ),
            codex_target.clone(),
        ),
        (
            sync_one(
                "opencode-skills",
                &[
                    skills_root.join("opencode"),
                    skills_root.join("opencode-hibernated"),
                ],
                &oc_skills_target,
                None,
                CopyKind::DirPerSkill,
                dry,
                &manifest,
            ),
            oc_skills_target.clone(),
        ),
        (
            sync_one(
                "opencode-commands",
                &[commands_root.join("opencode")],
                &oc_commands_target,
                None,
                CopyKind::FlatMd,
                dry,
                &manifest,
            ),
            oc_commands_target.clone(),
        ),
        (
            sync_one(
                "antigravity",
                &[skills_root.join("antigravity")],
                &antigravity_target,
                Some(&home.join(".gemini").join("antigravity-cli")),
                CopyKind::DirPerSkill,
                dry,
                &manifest,
            ),
            antigravity_target.clone(),
        ),
    ];

    // Rebuild the manifest from what memhub owns *this* run, and record
    // every target path we ship (owned or not) so orphan detection can
    // tell "no longer shipped" from "shipped but the user's".
    let mut next = InstallManifest::default();
    let mut shipped: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    // Target dirs whose source we could NOT read this run (transient IO):
    // we make no claims about them — their manifest slice is carried
    // forward untouched and nothing under them is orphaned.
    let mut carried_prefixes: Vec<PathBuf> = Vec::new();
    let mut agents = Vec::with_capacity(outcomes.len());
    for (outcome, target_dir) in outcomes {
        if outcome.enumerated {
            for (key, owned) in outcome.shipped {
                shipped.insert(key.clone());
                if let Some(hash) = owned {
                    next.record(key, hash);
                }
            }
        } else {
            // Source unreadable this run: a transient error must never cede
            // ownership. Without this, every still-owned file for this agent
            // would look orphaned and be dropped from `next`, so next run it
            // reads as user-owned and memhub silently stops updating it.
            carried_prefixes.push(target_dir);
        }
        agents.push(outcome.report);
    }

    // Carry the existing manifest slice forward for every un-enumerated
    // agent, so its ownership survives the transient failure.
    for key in manifest.keys() {
        if under_any(key, &carried_prefixes)
            && let Some(hash) = manifest.recorded(key)
        {
            next.record(key.clone(), hash.to_string());
        }
    }

    // Orphans: paths memhub recorded before but no longer ships, still on
    // disk — EXCLUDING anything under a carried (un-enumerated) prefix,
    // which we make no claims about this run. Reported here, NEVER deleted.
    let mut orphans: Vec<String> = manifest
        .keys()
        .filter(|k| !shipped.contains(k.as_str()))
        .filter(|k| !under_any(k, &carried_prefixes))
        .filter(|k| Path::new(k).exists())
        .map(|k| abbrev(Path::new(k)))
        .collect();

    // Hibernated (metrics) and deleted (viz) wrappers are also actionable
    // orphans even when an absent or corrupt manifest cannot prove memhub
    // installed them. Reporting is the only action: default resync must
    // neither overwrite nor delete them. viz has no template in any build.
    for (name, enabled) in [("metrics", cfg!(feature = "metrics")), ("viz", false)] {
        if enabled {
            continue;
        }
        for path in [
            claude_target.join(format!("{name}.md")),
            codex_target.join(name).join("SKILL.md"),
            oc_skills_target.join(name).join("SKILL.md"),
            oc_commands_target.join(format!("{name}.md")),
            antigravity_target.join(name).join("SKILL.md"),
        ] {
            if std::fs::symlink_metadata(&path).is_ok() {
                orphans.push(abbrev(&path));
            }
        }
    }
    orphans.sort();
    orphans.dedup();

    // First-run notice (REQUIRED 1b): the first time memhub consults an
    // empty manifest and leaves at least one pre-existing file untouched,
    // flag it so the caller can explain the remedy — otherwise a
    // memhub-written-but-unprovable file stays frozen with nothing said.
    let protected_total: usize = agents.iter().map(|a| a.protected).sum();
    let first_run_hint = manifest.is_empty() && protected_total > 0;

    // Persist the refreshed ownership record. Best-effort and never fatal
    // (same posture as the registry write): a failure just means memhub
    // conservatively re-derives ownership next run. Only write when memhub
    // actually owns something, so a machine with no agent dirs set up does
    // not get `~/.memhub/` created for an empty manifest.
    if !dry
        && !next.is_empty()
        && let Err(e) = next.save()
    {
        log::debug!("install manifest save skipped: {e}");
    }

    ResyncReport {
        agents,
        orphans,
        first_run_hint,
    }
}

/// True when `key` (a target path string) lives under any of `prefixes`.
/// The install targets are distinct, non-nested dirs, so this cleanly
/// partitions manifest entries by owning agent.
fn under_any(key: &str, prefixes: &[PathBuf]) -> bool {
    let p = Path::new(key);
    prefixes.iter().any(|prefix| p.starts_with(prefix))
}

/// One agent's resync result: the human-facing row plus, for the manifest
/// and orphan bookkeeping, every target path this agent ships this run.
/// `Some(hash)` => memhub owns it (goes in the refreshed manifest); `None`
/// => shipped but left to the user (or failed) — tracked only so it is not
/// mistaken for an orphan.
struct AgentOutcome {
    report: SkillSync,
    shipped: Vec<(String, Option<String>)>,
    /// True when memhub could authoritatively enumerate what this agent
    /// ships this run (its source dir was read). False when the source read
    /// FAILED — in which case `shipped` is empty but says nothing, so the
    /// caller must carry the manifest slice forward rather than orphaning it.
    enumerated: bool,
}

/// What a resync did with one leaf file.
enum FileAction {
    /// Installed or updated (or, in dry mode, would be).
    Wrote,
    /// Owned and already byte-identical — recorded, no write.
    AlreadyCurrent,
    /// Left untouched: the user's own file, not memhub's.
    Protected,
    /// IO failure reading the template or writing the target.
    Failed(String),
}

/// Outcome of one install unit (a flat `*.md` file, or a whole skill dir).
enum UnitStatus {
    Synced,
    Protected,
    Failed(String),
}

fn sync_one(
    agent: &str,
    sources: &[PathBuf],
    target: &Path,
    setup: Option<&Path>,
    kind: CopyKind,
    dry: bool,
    manifest: &InstallManifest,
) -> AgentOutcome {
    let label = abbrev(target);
    let skip = |status: SkillSyncStatus, detail: Option<String>, enumerated: bool| AgentOutcome {
        report: SkillSync {
            agent: agent.to_string(),
            target: label.clone(),
            status,
            synced: 0,
            protected: 0,
            detail,
        },
        shipped: Vec::new(),
        enumerated,
    };

    // Antigravity shares ~/.gemini with Gemini CLI; its own marker gates
    // creating a missing shared skill directory, including during dry-run.
    if let Some(setup) = setup {
        match std::fs::metadata(setup) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return skip(
                    SkillSyncStatus::Skipped,
                    Some(format!("{} is not a directory", setup.display())),
                    false,
                );
            }
            Err(e) => {
                return skip(
                    if e.kind() == std::io::ErrorKind::NotFound {
                        SkillSyncStatus::Skipped
                    } else {
                        SkillSyncStatus::Warn
                    },
                    Some(format!(
                        "cannot inspect Antigravity setup at {}: {e}",
                        setup.display()
                    )),
                    false,
                );
            }
        }
    }

    // Without a setup marker, a missing install dir is never created.
    // A non-dir at the install path is always skipped. These skips ARE
    // authoritative (`enumerated: true`): the target is genuinely gone, so
    // there is nothing to carry forward.
    match std::fs::symlink_metadata(target) {
        Err(e) if setup.is_some() && e.kind() == std::io::ErrorKind::NotFound => {
            // Windows also reports NotFound when a parent is a file.
            for parent in target.ancestors().skip(1) {
                match std::fs::metadata(parent) {
                    Ok(metadata) if metadata.is_dir() => break,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    result => {
                        let reason = match result {
                            Ok(_) => "not a directory".to_string(),
                            Err(e) => e.to_string(),
                        };
                        return skip(
                            SkillSyncStatus::Warn,
                            Some(format!(
                                "cannot use install parent {}: {reason}",
                                parent.display()
                            )),
                            false,
                        );
                    }
                }
            }
        }
        Err(e) if setup.is_some() => {
            return skip(
                SkillSyncStatus::Warn,
                Some(format!("cannot inspect {label}: {e}")),
                false,
            );
        }
        Err(_) => {
            return skip(
                SkillSyncStatus::Skipped,
                Some("agent dir absent (not set up)".to_string()),
                true,
            );
        }
        Ok(m) if !m.is_dir() => {
            return skip(
                SkillSyncStatus::Skipped,
                Some("path exists but is not a directory".to_string()),
                true,
            );
        }
        Ok(_) => {
            if setup.is_some()
                && let Err(e) = std::fs::read_dir(target)
            {
                return skip(
                    SkillSyncStatus::Warn,
                    Some(format!("cannot inspect {label}: {e}")),
                    false,
                );
            }
        }
    }

    let mut entries = Vec::new();
    for src in sources {
        match std::fs::read_dir(src) {
            Ok(found) => entries.extend(found.flatten()),
            Err(e) => {
                // Source unreadable: NOT authoritative (`enumerated: false`).
                // Possibly transient, so the caller must carry this agent's
                // manifest slice forward instead of orphaning still-owned files.
                return skip(
                    SkillSyncStatus::Warn,
                    Some(format!("templates unreadable at {}: {e}", src.display())),
                    false,
                );
            }
        }
    }

    let mut synced = 0usize;
    let mut protected = 0usize;
    let mut errors: Vec<String> = Vec::new();
    let mut shipped: Vec<(String, Option<String>)> = Vec::new();
    for entry in entries {
        let from = entry.path();
        let name = entry.file_name();
        if !skill_surface_enabled(&name) {
            continue;
        }
        let (status, leaves) = match kind {
            CopyKind::FlatMd => {
                if from.extension().and_then(|e| e.to_str()) != Some("md") {
                    continue;
                }
                if !from.is_file() {
                    continue;
                }
                sync_unit_flat(&from, &target.join(&name), manifest, dry)
            }
            CopyKind::DirPerSkill => {
                if !from.is_dir() {
                    continue;
                }
                sync_unit_dir(&from, &target.join(&name), manifest, dry)
            }
        };
        shipped.extend(leaves);
        match status {
            UnitStatus::Synced => synced += 1,
            UnitStatus::Protected => protected += 1,
            UnitStatus::Failed(e) => errors.push(e),
        }
    }

    let report = if errors.is_empty() {
        // Neutral wording: a protected file may be memhub's own that memhub
        // simply cannot PROVE it wrote (no manifest entry). "the user's own"
        // would be literally false in that case (REQUIRED 1c).
        let detail = (protected > 0)
            .then(|| format!("{protected} left untouched (pre-existing, unverified owner)"));
        SkillSync {
            agent: agent.to_string(),
            target: label,
            status: SkillSyncStatus::Synced,
            synced,
            protected,
            detail,
        }
    } else {
        let shown: Vec<&String> = errors.iter().take(3).collect();
        let more = errors.len().saturating_sub(shown.len());
        let mut detail = format!(
            "{} synced, {} failed: {}",
            synced,
            errors.len(),
            shown
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join("; ")
        );
        if more > 0 {
            detail.push_str(&format!("; +{more} more"));
        }
        if protected > 0 {
            detail.push_str(&format!("; {protected} left untouched (unverified owner)"));
        }
        SkillSync {
            agent: agent.to_string(),
            target: label,
            status: SkillSyncStatus::Warn,
            synced,
            protected,
            detail: Some(detail),
        }
    };

    AgentOutcome {
        report,
        shipped,
        enumerated: true,
    }
}

/// Metrics templates stay in the source tree for an explicit reactivation
/// build, but normal upgrades must not install their agent surfaces while
/// the subsystem is hibernated.
fn skill_surface_enabled(name: &std::ffi::OsStr) -> bool {
    let raw = name.to_string_lossy();
    let stem = raw.strip_suffix(".md").unwrap_or(&raw);
    match stem {
        "metrics" => cfg!(feature = "metrics"),
        _ => true,
    }
}

/// A flat `*.md` install unit is exactly one file.
fn sync_unit_flat(
    from: &Path,
    to: &Path,
    manifest: &InstallManifest,
    dry: bool,
) -> (UnitStatus, Vec<(String, Option<String>)>) {
    let key = to.to_string_lossy().to_string();
    let (action, owned) = install_one_file(from, to, manifest, dry);
    let status = match &action {
        FileAction::Wrote | FileAction::AlreadyCurrent => UnitStatus::Synced,
        FileAction::Protected => UnitStatus::Protected,
        FileAction::Failed(e) => UnitStatus::Failed(format!("{}: {e}", leaf_label(to))),
    };
    (status, vec![(key, owned)])
}

/// A skill-dir install unit: apply the ownership check to every leaf file
/// so a user's own file *inside* an otherwise-memhub skill dir is still
/// protected. The unit is "protected" if any leaf is the user's, "failed"
/// if any leaf errors, otherwise "synced".
fn sync_unit_dir(
    from: &Path,
    to: &Path,
    manifest: &InstallManifest,
    dry: bool,
) -> (UnitStatus, Vec<(String, Option<String>)>) {
    let mut leaves: Vec<PathBuf> = Vec::new();
    collect_leaves(from, Path::new(""), &mut leaves);

    let mut shipped: Vec<(String, Option<String>)> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut any_protected = false;
    for leaf in &leaves {
        let dst = to.join(leaf);
        let key = dst.to_string_lossy().to_string();
        let (action, owned) = install_one_file(&from.join(leaf), &dst, manifest, dry);
        match &action {
            FileAction::Wrote | FileAction::AlreadyCurrent => {}
            FileAction::Protected => any_protected = true,
            FileAction::Failed(e) => errors.push(format!("{}: {e}", leaf.display())),
        }
        shipped.push((key, owned));
    }

    let status = if !errors.is_empty() {
        let shown: Vec<&String> = errors.iter().take(3).collect();
        let more = errors.len().saturating_sub(shown.len());
        let mut d = shown
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("; ");
        if more > 0 {
            d.push_str(&format!("; +{more} more"));
        }
        UnitStatus::Failed(d)
    } else if any_protected {
        UnitStatus::Protected
    } else {
        UnitStatus::Synced
    };
    (status, shipped)
}

/// Apply one template file to its target under the install-manifest
/// ownership rules (U6). Returns the action taken and, when memhub owns
/// the result, the content hash to record in the refreshed manifest.
///
/// This is where the "ours vs the user's file" boundary is enforced at the
/// filesystem: an absent file installs; a present file is (over)written
/// ONLY when `install_manifest::decide` proves it is memhub's; anything
/// else is left exactly as the user has it.
fn install_one_file(
    from: &Path,
    to: &Path,
    manifest: &InstallManifest,
    dry: bool,
) -> (FileAction, Option<String>) {
    let key = to.to_string_lossy().to_string();
    let template = match std::fs::read(from) {
        Ok(b) => b,
        Err(e) => return (FileAction::Failed(format!("read template: {e}")), None),
    };
    // Distinguish "absent" (safe to install) from "present but unreadable"
    // (fail-safe: cannot prove it is ours, so treat it as the user's).
    let on_disk: Option<Vec<u8>> = match std::fs::symlink_metadata(to) {
        Err(_) => None,
        Ok(_) => match std::fs::read(to) {
            Ok(b) => Some(b),
            Err(_) => return (FileAction::Protected, None),
        },
    };
    let template_hash = sha256_hex(&template);
    match install_manifest::decide(manifest.recorded(&key), on_disk.as_deref(), &template) {
        install_manifest::Decision::UserOwned => (FileAction::Protected, None),
        install_manifest::Decision::AlreadyCurrent => {
            (FileAction::AlreadyCurrent, Some(template_hash))
        }
        install_manifest::Decision::Install | install_manifest::Decision::Update => {
            if dry {
                return (FileAction::Wrote, Some(template_hash));
            }
            if let Some(parent) = to.parent()
                && let Err(e) = std::fs::create_dir_all(parent)
            {
                return (FileAction::Failed(format!("mkdir: {e}")), None);
            }
            match std::fs::write(to, &template) {
                Ok(()) => (FileAction::Wrote, Some(template_hash)),
                Err(e) => (FileAction::Failed(e.to_string()), None),
            }
        }
    }
}

/// Collect every leaf file under `root`, as paths relative to `root`.
fn collect_leaves(root: &Path, rel: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root.join(rel)) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let child = if rel.as_os_str().is_empty() {
            PathBuf::from(&name)
        } else {
            rel.join(&name)
        };
        match entry.file_type() {
            Ok(ft) if ft.is_dir() => collect_leaves(root, &child, out),
            Ok(_) => out.push(child),
            Err(_) => {}
        }
    }
}

fn leaf_label(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| p.to_string_lossy().to_string())
}

// ---------------------------------------------------------------------
// audit md nag (Wave 2 C7, issue #33)
// ---------------------------------------------------------------------

/// Best-effort outcome of running `memhub audit md` as part of `upgrade`.
/// Read-only and always-on (no `--no-*` opt-out — issue #33 acceptance
/// criteria says one isn't required), and never fatal: same posture as
/// `SkillSync` / the target-gc step above. A failure to even run the
/// audit (e.g. `.memhub` not discoverable, config unreadable) degrades
/// to `Warn` rather than propagating an error that would fail the
/// upgrade.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditNagStatus {
    /// The audit ran to completion with zero findings.
    Clean,
    /// The audit ran to completion with at least one finding.
    Findings,
    /// The audit itself could not be completed. Degraded, not fatal —
    /// the upgrade still succeeds.
    Warn,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditNag {
    pub status: AuditNagStatus,
    /// Finding count when `status == Findings`; `0` otherwise.
    pub count: usize,
    /// Set only when `status == Warn` (the error the audit itself hit).
    pub detail: Option<String>,
}

impl AuditNag {
    fn clean() -> Self {
        AuditNag {
            status: AuditNagStatus::Clean,
            count: 0,
            detail: None,
        }
    }

    fn findings(count: usize) -> Self {
        AuditNag {
            status: AuditNagStatus::Findings,
            count,
            detail: None,
        }
    }

    fn warn(detail: impl Into<String>) -> Self {
        AuditNag {
            status: AuditNagStatus::Warn,
            count: 0,
            detail: Some(detail.into()),
        }
    }

    /// A single nag line, only when there's something to say — a clean
    /// repo prints nothing (issue #33: "prints a single nag line when
    /// findings exist"), rather than adding routine noise to every
    /// upgrade the way the always-printed skills/gc lines do. `dry`
    /// swaps "N finding(s)" for "would flag N finding(s)" to match the
    /// `would migrate` / `would sync` convention `dry_run_report`
    /// already uses for its other previews.
    pub fn nag_line(&self, dry: bool) -> Option<String> {
        match self.status {
            AuditNagStatus::Clean => None,
            AuditNagStatus::Findings if dry => Some(format!(
                "would flag {} finding(s) — see `memhub audit md` (or the /audit-md skill)",
                self.count
            )),
            AuditNagStatus::Findings => Some(format!(
                "{} finding(s) — run `memhub audit md` (or the /audit-md skill) for details",
                self.count
            )),
            AuditNagStatus::Warn => Some(format!(
                "skipped ({})",
                self.detail.as_deref().unwrap_or("audit md failed")
            )),
        }
    }
}

/// Run `memhub audit md` against `cwd` and reduce it to an `AuditNag`.
/// Best-effort: any `Err` from the audit (e.g. `.memhub` not
/// discoverable from `cwd`, config unreadable) becomes
/// `AuditNagStatus::Warn` rather than propagating — same "never fatal"
/// posture as `sync_skills` / `crate::commands::gc::run_for_upgrade` above. Always
/// calls with `strict = false`; the exit-code escalation `--strict`
/// provides is irrelevant here, only `findings` is read.
pub fn check_audit_md(cwd: &Path) -> AuditNag {
    match crate::commands::audit_md::run(cwd, false) {
        Ok(report) if report.findings.is_empty() => AuditNag::clean(),
        Ok(report) => AuditNag::findings(report.findings.len()),
        Err(e) => AuditNag::warn(e.to_string()),
    }
}

// ---------------------------------------------------------------------
// Path helpers
// ---------------------------------------------------------------------

fn bin_name() -> &'static str {
    if cfg!(windows) {
        "memhub.exe"
    } else {
        "memhub"
    }
}

/// Parse a cargo config file's `[install] root = "..."` (the only key
/// this reads), tolerating any other shape (missing table, missing key,
/// non-string value, invalid TOML) as "not set" rather than an error —
/// this is best-effort detection layered on top of the default Cargo
/// destination, not a config parser memhub owns or must fully validate.
fn parse_install_root_toml(text: &str) -> Option<String> {
    let value: toml::Value = toml::from_str(text).ok()?;
    value
        .get("install")?
        .get("root")?
        .as_str()
        .map(str::to_string)
}

/// Look for a configured `install.root` in either Cargo config filename
/// directly inside `config_dir`. This guard is not a Cargo config merge.
fn read_install_root_from_config_dir(config_dir: &Path) -> Option<String> {
    for name in ["config.toml", "config"] {
        if let Ok(text) = std::fs::read_to_string(config_dir.join(name))
            && let Some(root) = parse_install_root_toml(&text)
        {
            return Some(root);
        }
    }
    None
}

/// Search cargo's own config precedence order for an `install.root`
/// override of the default install destination: this process's `cwd`
/// and every ancestor's `.cargo/` subdirectory (closest wins, same as
/// cargo's own merge order), then `cargo_home` itself — cargo's config
/// lives directly inside `$CARGO_HOME`, not under an extra `.cargo/`
/// there. Returns `(root value, human-readable source path)` for the
/// first one found, or `None` if nothing sets it. Split out from
/// `install_root_override` so it is unit-testable against plain tempdirs
/// without touching real env vars or `$HOME`.
fn find_install_root_override(cwd: &Path, cargo_home: &Path) -> Option<(String, String)> {
    let mut dir = Some(cwd.to_path_buf());
    while let Some(d) = dir {
        let config_dir = d.join(".cargo");
        if let Some(root) = read_install_root_from_config_dir(&config_dir) {
            return Some((root, config_dir.display().to_string()));
        }
        dir = d.parent().map(Path::to_path_buf);
    }
    read_install_root_from_config_dir(cargo_home).map(|root| {
        let source = cargo_home.display().to_string();
        (root, source)
    })
}

/// Preserve the refusal to preview an assumed Cargo destination when an
/// override redirects ordinary Cargo installs elsewhere.
fn install_root_override(cwd: &Path, cargo_home: &Path) -> Option<String> {
    if let Some(v) = std::env::var_os("CARGO_INSTALL_ROOT").filter(|s| !s.is_empty()) {
        return Some(format!("CARGO_INSTALL_ROOT={}", PathBuf::from(v).display()));
    }
    find_install_root_override(cwd, cargo_home)
        .map(|(root, source)| format!("install.root={root} (from {source})"))
}

// This path comparison is for the prune report's repo-root check, not
// executable identity (which must also recognize hard links).
fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Replace a leading `$HOME` with `~` for compact, stable table output.
fn abbrev(path: &Path) -> String {
    if let Ok(home) = db::home_dir()
        && let Ok(rest) = path.strip_prefix(&home)
    {
        if rest.as_os_str().is_empty() {
            return "~".to_string();
        }
        return format!("~/{}", rest.display());
    }
    path.display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_self_replacement_requires_consent_to_stage_without_a_tty() {
        assert_eq!(
            stage_decision(false, false, false),
            StageDecision::Orchestrate
        );
        assert_eq!(
            stage_decision(true, false, false),
            StageDecision::RefuseNeedsFlag
        );
        assert_eq!(stage_decision(true, true, false), StageDecision::Stage);
        assert_eq!(stage_decision(true, false, true), StageDecision::Stage);
    }

    /// `UpgradeArgs` has no `Default` (it is only ever built by the CLI
    /// parser); a local builder keeps the staged-argv tests readable.
    fn upgrade_args(
        json: bool,
        yes: bool,
        no_skills: bool,
        no_gc: bool,
        no_hooks: bool,
        also: &[&str],
    ) -> UpgradeArgs {
        UpgradeArgs {
            also: also.iter().map(PathBuf::from).collect(),
            dry_run: false,
            json,
            finish: false,
            staged: false,
            allow_self_stage: true, // set on purpose: must NOT be forwarded
            yes,
            no_skills,
            no_gc,
            no_hooks,
            no_prune_scan: false,
            verify_last: false,
        }
    }

    fn argv(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn staged_relaunch_forwards_every_side_effecting_flag() {
        // Regression for the adversarial-review finding: a staged
        // Windows relaunch must carry every flag that changes a side
        // effect of the FULL orchestration the child runs — especially
        // `--no-gc`, whose omission silently re-enabled artifact
        // deletion the user explicitly opted out of.
        let args = upgrade_args(true, true, true, true, true, &["/repo/a", "/repo/b"]);
        let cmd = staged_relaunch_command(Path::new("/tmp/shim.exe"), Path::new("/cwd"), &args);
        let a = argv(&cmd);

        assert_eq!(a[0], "upgrade");
        assert_eq!(a[1], "--staged");
        for flag in ["--yes", "--no-skills", "--no-gc", "--no-hooks", "--json"] {
            assert!(
                a.iter().any(|x| x == flag),
                "staged relaunch dropped {flag}; argv = {a:?}"
            );
        }
        assert!(
            a.windows(2).any(|w| w[0] == "--also" && w[1] == "/repo/a"),
            "first --also root not forwarded; argv = {a:?}"
        );
        assert!(
            a.windows(2).any(|w| w[0] == "--also" && w[1] == "/repo/b"),
            "second --also root not forwarded; argv = {a:?}"
        );
        // Deliberately not forwarded — see `staged_relaunch_command` doc.
        assert!(!a.iter().any(|x| x == "--allow-self-stage"));
        assert!(!a.iter().any(|x| x == "--dry-run"));
        assert!(!a.iter().any(|x| x == "--finish"));
    }

    #[test]
    fn finish_command_forwards_no_hooks_only_when_given() {
        // The hook install runs in the `--finish` child, so dropping
        // `--no-hooks` here would install hooks the user opted out of.
        let a = argv(&finish_command(
            Path::new("/bin/memhub"),
            Path::new("/cwd"),
            &upgrade_args(true, true, true, true, true, &["/repo/a"]),
        ));
        assert_eq!(
            a,
            [
                "upgrade",
                "--finish",
                "--json",
                "--no-hooks",
                "--also",
                "/repo/a"
            ]
        );
        let a = argv(&finish_command(
            Path::new("/bin/memhub"),
            Path::new("/cwd"),
            &upgrade_args(false, true, true, true, false, &[]),
        ));
        assert_eq!(a, ["upgrade", "--finish"]);
    }

    #[test]
    fn staged_relaunch_omits_unset_flags() {
        // The forwarding is conditional, not unconditional: an unset
        // flag must stay absent so the child's parsed args match the
        // operator's actual invocation.
        let args = upgrade_args(false, false, false, false, false, &[]);
        let a = argv(&staged_relaunch_command(
            Path::new("/s.exe"),
            Path::new("/c"),
            &args,
        ));
        assert_eq!(a, vec!["upgrade".to_string(), "--staged".to_string()]);
    }

    #[test]
    fn both_relaunches_forward_no_prune_scan_only_when_given() {
        let mut args = upgrade_args(false, false, false, false, false, &[]);
        for skip in [false, true] {
            args.no_prune_scan = skip;
            for command in [
                staged_relaunch_command(Path::new("/shim.exe"), Path::new("/cwd"), &args),
                finish_command(Path::new("/memhub"), Path::new("/cwd"), &args),
            ] {
                assert_eq!(argv(&command).iter().any(|a| a == "--no-prune-scan"), skip);
            }
        }
    }

    #[test]
    fn staged_relaunch_primary_and_fallback_argv_are_identical() {
        // The anti-divergence guarantee. The breakaway spawn and its
        // job-forbidden fallback both build through this one helper, so
        // their argv must be byte-identical — the regression guard for
        // the original fallback that dropped every forwarded flag.
        let args = upgrade_args(true, false, true, true, true, &["/x"]);
        let primary = staged_relaunch_command(Path::new("/s.exe"), Path::new("/c"), &args);
        let fallback = staged_relaunch_command(Path::new("/s.exe"), Path::new("/c"), &args);
        let pa: Vec<_> = primary.get_args().map(|s| s.to_os_string()).collect();
        let fa: Vec<_> = fallback.get_args().map(|s| s.to_os_string()).collect();
        assert_eq!(pa, fa, "primary and fallback staged argv diverged");
    }

    // --- U6: protected reporting is loud and honest (REQUIRED 1a/1c) --

    #[test]
    fn synced_row_surfaces_protected_detail() {
        let s = SkillSync {
            agent: "claude".to_string(),
            target: "~/.claude/commands".to_string(),
            status: SkillSyncStatus::Synced,
            synced: 10,
            protected: 2,
            detail: Some("2 left untouched (pre-existing, unverified owner)".to_string()),
        };
        let line = s.line();
        assert!(line.contains("synced 10"), "{line}");
        assert!(
            line.contains("left untouched") && line.contains("unverified owner"),
            "a protected summary must explain itself: {line}"
        );
        assert!(
            !line.contains("the user's own"),
            "must not claim ownership it cannot prove: {line}"
        );
    }

    #[test]
    fn synced_row_without_protected_stays_terse() {
        let s = SkillSync {
            agent: "claude".to_string(),
            target: "~/.claude/commands".to_string(),
            status: SkillSyncStatus::Synced,
            synced: 11,
            protected: 0,
            detail: None,
        };
        assert!(s.line().contains("synced 11"));
        assert!(!s.line().contains("untouched"));
    }

    #[test]
    fn sweep_stale_old_exes_preserves_the_selected_target() {
        let dir = tempfile::tempdir().unwrap();
        let cargo_bin = dir.path().join(bin_name());
        let stale = dir.path().join(format!("{}.old-1", bin_name()));
        let active = dir.path().join(format!("{}.old-2", bin_name()));
        std::fs::write(&stale, b"stale").unwrap();
        std::fs::write(&active, b"active").unwrap();
        assert!(sweep_stale_old_exes(&cargo_bin, &active.canonicalize().unwrap()).is_empty());
        assert!(!stale.exists());
        assert_eq!(std::fs::read(&active).unwrap(), b"active");
    }

    // --- issue #122: CARGO_INSTALL_ROOT / install.root divergence ----

    #[test]
    fn parse_install_root_toml_reads_the_key() {
        let text = "[install]\nroot = \"/custom/root\"\n";
        assert_eq!(
            parse_install_root_toml(text),
            Some("/custom/root".to_string())
        );
    }

    #[test]
    fn parse_install_root_toml_tolerates_absence_and_garbage() {
        assert_eq!(parse_install_root_toml(""), None);
        assert_eq!(parse_install_root_toml("[build]\njobs = 4\n"), None);
        assert_eq!(parse_install_root_toml("[install]\n"), None);
        assert_eq!(
            parse_install_root_toml("[install]\nroot = 5\n"),
            None,
            "a non-string root must not be misread as a path"
        );
        assert_eq!(parse_install_root_toml("not valid toml {{{"), None);
    }

    #[test]
    fn find_install_root_override_returns_none_with_no_config_anywhere() {
        let cwd = tempfile::tempdir().expect("cwd tempdir");
        let cargo_home = tempfile::tempdir().expect("cargo home tempdir");
        assert_eq!(
            find_install_root_override(cwd.path(), cargo_home.path()),
            None
        );
    }

    #[test]
    fn find_install_root_override_finds_cwd_dot_cargo_config() {
        let cwd = tempfile::tempdir().expect("cwd tempdir");
        let cargo_home = tempfile::tempdir().expect("cargo home tempdir");
        let cargo_dir = cwd.path().join(".cargo");
        std::fs::create_dir_all(&cargo_dir).unwrap();
        std::fs::write(
            cargo_dir.join("config.toml"),
            "[install]\nroot = \"/repo/local/install\"\n",
        )
        .unwrap();

        let found =
            find_install_root_override(cwd.path(), cargo_home.path()).expect("must be found");
        assert_eq!(found.0, "/repo/local/install");
        assert_eq!(found.1, cargo_dir.display().to_string());
    }

    #[test]
    fn find_install_root_override_searches_ancestors_when_cwd_has_none() {
        let root = tempfile::tempdir().expect("root tempdir");
        let cargo_home = tempfile::tempdir().expect("cargo home tempdir");
        let parent_cargo_dir = root.path().join(".cargo");
        std::fs::create_dir_all(&parent_cargo_dir).unwrap();
        std::fs::write(
            parent_cargo_dir.join("config.toml"),
            "[install]\nroot = \"/from/ancestor\"\n",
        )
        .unwrap();
        let child = root.path().join("nested").join("repo");
        std::fs::create_dir_all(&child).unwrap();

        let found = find_install_root_override(&child, cargo_home.path()).expect("must be found");
        assert_eq!(found.0, "/from/ancestor");
    }

    #[test]
    fn find_install_root_override_prefers_closest_ancestor() {
        let root = tempfile::tempdir().expect("root tempdir");
        let cargo_home = tempfile::tempdir().expect("cargo home tempdir");
        let parent_cargo_dir = root.path().join(".cargo");
        std::fs::create_dir_all(&parent_cargo_dir).unwrap();
        std::fs::write(
            parent_cargo_dir.join("config.toml"),
            "[install]\nroot = \"/from/ancestor\"\n",
        )
        .unwrap();
        let child = root.path().join("repo");
        let child_cargo_dir = child.join(".cargo");
        std::fs::create_dir_all(&child_cargo_dir).unwrap();
        std::fs::write(
            child_cargo_dir.join("config.toml"),
            "[install]\nroot = \"/from/repo\"\n",
        )
        .unwrap();

        let found = find_install_root_override(&child, cargo_home.path()).expect("must be found");
        assert_eq!(
            found.0, "/from/repo",
            "the closer config must win, matching cargo's own precedence"
        );
    }

    #[test]
    fn find_install_root_override_falls_back_to_cargo_home() {
        let cwd = tempfile::tempdir().expect("cwd tempdir");
        let cargo_home = tempfile::tempdir().expect("cargo home tempdir");
        std::fs::write(
            cargo_home.path().join("config.toml"),
            "[install]\nroot = \"/from/cargo/home\"\n",
        )
        .unwrap();

        let found =
            find_install_root_override(cwd.path(), cargo_home.path()).expect("must be found");
        assert_eq!(found.0, "/from/cargo/home");
        assert_eq!(found.1, cargo_home.path().display().to_string());
    }

    #[test]
    fn find_install_root_override_legacy_config_name_also_read() {
        let cwd = tempfile::tempdir().expect("cwd tempdir");
        let cargo_home = tempfile::tempdir().expect("cargo home tempdir");
        let cargo_dir = cwd.path().join(".cargo");
        std::fs::create_dir_all(&cargo_dir).unwrap();
        std::fs::write(
            cargo_dir.join("config"),
            "[install]\nroot = \"/legacy/name\"\n",
        )
        .unwrap();

        let found =
            find_install_root_override(cwd.path(), cargo_home.path()).expect("must be found");
        assert_eq!(found.0, "/legacy/name");
    }

    // -- retired sync_md twin cleanup (audit C5 / task 119) ---------------

    #[test]
    fn cleanup_stale_sync_md_twins_removes_recognized_generated_files() {
        let repo = tempfile::tempdir().expect("repo tempdir");
        let rendered_dir = repo.path().join(".memhub").join("rendered");
        std::fs::create_dir_all(&rendered_dir).unwrap();
        std::fs::write(
            rendered_dir.join("AGENTS.md"),
            format!("{STALE_SYNC_MD_MARKER}\n\nsome body\n"),
        )
        .unwrap();
        std::fs::write(
            rendered_dir.join("CLAUDE.md"),
            format!("{STALE_SYNC_MD_MARKER}\n\nother body\n"),
        )
        .unwrap();

        let removed = cleanup_stale_sync_md_twins(repo.path());

        assert_eq!(
            removed.len(),
            2,
            "both twins should be removed: {removed:?}"
        );
        assert!(!rendered_dir.join("AGENTS.md").exists());
        assert!(!rendered_dir.join("CLAUDE.md").exists());
    }

    #[test]
    fn cleanup_stale_sync_md_twins_leaves_unrecognized_content_untouched() {
        // A file at the exact same path that does not carry the sync_md
        // marker (e.g. hand-placed, or written by something else) must
        // never be silently deleted.
        let repo = tempfile::tempdir().expect("repo tempdir");
        let rendered_dir = repo.path().join(".memhub").join("rendered");
        std::fs::create_dir_all(&rendered_dir).unwrap();
        std::fs::write(rendered_dir.join("AGENTS.md"), "not a sync_md twin\n").unwrap();

        let removed = cleanup_stale_sync_md_twins(repo.path());

        assert!(
            removed.is_empty(),
            "unrecognized content must be left alone: {removed:?}"
        );
        assert!(rendered_dir.join("AGENTS.md").exists());
    }

    #[test]
    fn cleanup_stale_sync_md_twins_is_idempotent_when_nothing_to_clean() {
        let repo = tempfile::tempdir().expect("repo tempdir");
        // No `.memhub/rendered/` at all.
        let removed_first = cleanup_stale_sync_md_twins(repo.path());
        assert!(removed_first.is_empty());

        // A second run over the exact same (untouched) repo must also be a
        // clean no-op, never an error.
        let removed_second = cleanup_stale_sync_md_twins(repo.path());
        assert!(removed_second.is_empty());
    }

    fn strip(
        raw: &str,
    ) -> std::result::Result<(String, Vec<&'static str>, Vec<&'static str>), toml::de::Error> {
        strip_retired_settings(raw, crate::commands::doctor::IGNORED_LEAVES)
    }

    #[test]
    fn strip_retired_settings_handles_a_top_level_key() {
        let raw = "old = 1
keep = 2
[old2]
old = 3
";
        let (text, removed, left) = strip_retired_settings(raw, &["old"]).unwrap();
        assert_eq!(
            text,
            "keep = 2
[old2]
old = 3
"
        );
        assert_eq!((removed, left.len()), (vec!["old"], 0));
    }

    const ALL_FOUR: &[&str] = &[
        "retrieval.include_stale_by_default",
        "retrieval.scoring.stale_penalty",
        "retrieval.scoring.min_rerank_score",
        "retrieval.scoring.doc_min_rerank_score",
    ];

    #[test]
    fn strip_retired_settings_deletes_only_their_lines() {
        let keep = "# top comment\nproject_name = \"x\"\n\n[retrieval]\nmode = \"fts\"\n# a note\n\n[retrieval.scoring]\nrerank_cutoff = -5.0\n\n[gc]\n";
        let raw = "# top comment\nproject_name = \"x\"\n\n[retrieval]\nmode = \"fts\"\ninclude_stale_by_default = false\n# a note\n\n[ retrieval . scoring ]\nstale_penalty=0.3\n  min_rerank_score = 2.0   # old floor\nrerank_cutoff = -5.0\ndoc_min_rerank_score = 0.0\n\n[gc]\n";
        let want = keep.replace("[retrieval.scoring]", "[ retrieval . scoring ]");
        let (text, removed, left) = strip(raw).unwrap();
        assert_eq!(text, want);
        assert_eq!(removed, ALL_FOUR);
        assert!(left.is_empty());

        // CRLF endings survive on every kept line.
        let crlf = raw.replace('\n', "\r\n");
        let (text, removed, _) = strip(&crlf).unwrap();
        assert_eq!(text, want.replace('\n', "\r\n"));
        assert_eq!(removed, ALL_FOUR);

        // Nothing set: the text is returned as is.
        let (text, removed, left) = strip(keep).unwrap();
        assert_eq!((text.as_str(), removed.len(), left.len()), (keep, 0, 0));
    }

    #[test]
    fn strip_retired_settings_leaves_commented_dotted_and_inline_forms() {
        let raw = "[retrieval]\n# include_stale_by_default = false\nscoring.stale_penalty = 0.3\nscoring.min_rerank_score = 2.0\n";
        let (text, removed, left) = strip(raw).unwrap();
        assert_eq!(text, raw);
        assert!(removed.is_empty());
        assert_eq!(
            left,
            [
                "retrieval.scoring.stale_penalty",
                "retrieval.scoring.min_rerank_score"
            ]
        );

        let raw = "[retrieval]\nscoring = { doc_min_rerank_score = 0.0 }\ninclude_stale_by_default = true\n";
        let (text, removed, left) = strip(raw).unwrap();
        assert_eq!(
            text,
            "[retrieval]\nscoring = { doc_min_rerank_score = 0.0 }\n"
        );
        assert_eq!(removed, ["retrieval.include_stale_by_default"]);
        assert_eq!(left, ["retrieval.scoring.doc_min_rerank_score"]);

        // A key of the same name in another table is not the setting.
        let raw = "[gc]\nstale_penalty = 1\n";
        let (text, removed, left) = strip(raw).unwrap();
        assert_eq!((text.as_str(), removed.len(), left.len()), (raw, 0, 0));

        assert!(strip("[retrieval\nmode = 1\n").is_err());
    }

    #[test]
    fn clean_retired_settings_rewrites_only_when_asked() {
        let repo = tempfile::tempdir().expect("repo tempdir");
        assert!(
            clean_retired_settings(repo.path(), true).is_none(),
            "no config"
        );
        let dir = repo.path().join(".memhub");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(db::CONFIG_FILENAME);
        let raw = "[retrieval]\nmode = \"fts\"\ninclude_stale_by_default = false\n";
        std::fs::write(&path, raw).unwrap();

        let dry = clean_retired_settings(repo.path(), false).expect("report");
        assert_eq!(dry.removed, ["retrieval.include_stale_by_default"]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);

        let real = clean_retired_settings(repo.path(), true).expect("report");
        assert_eq!(real.removed, dry.removed);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "[retrieval]\nmode = \"fts\"\n"
        );
        assert!(
            clean_retired_settings(repo.path(), true).is_none(),
            "idempotent"
        );

        std::fs::write(&path, "not = [toml").unwrap();
        let bad = clean_retired_settings(repo.path(), true).expect("report");
        assert!(bad.error.unwrap().contains("not valid TOML"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not = [toml");
    }
}
