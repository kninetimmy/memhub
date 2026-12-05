---
name: upgrade
description: Replace the memhub executable on PATH, refresh agent wrappers, and migrate known databases from the memhub source checkout.
framework: memhub
framework_version: 1.0.0
last_updated: 2026-11-07
---

`memhub upgrade` rebuilds and replaces the memhub executable selected by
PATH, refreshes installed agent wrappers, and migrates and smoke-tests
known repo DBs and the machine-global store.

This is the Antigravity CLI counterpart to the Claude Code `/upgrade` skill; both
drive the same `memhub upgrade` CLI and differ only in agent telemetry.

## When to reach for it

After pulling memhub changes that bump the schema or change behavior,
when you want **all** repos + the global store ready. This replaces a
machine executable and can migrate databases. **Suggest it and let the
user run it**; do not run it autonomously.

## Preconditions

- Run from the **memhub source repo** (it rebuilds from source and
  errors if `Cargo.toml` is not the `memhub` package).
- `cargo` and a native `memhub` executable on PATH (not a launcher).

## Enumeration is a registry, not a scan

memhub keeps a self-maintaining list of every repo it has actually
opened in `~/.memhub/global.sqlite` (`known_projects`). `upgrade`
iterates that — deterministic, never a filesystem scan. A repo memhub
has never opened since this feature landed is absent from the first
run's report but self-migrates on its next open anyway. Seed one
explicitly:

```bash
./target/release/memhub upgrade --also /path/to/untouched/repo
```

Repeat `--also` as needed; upgrade remembers each root.

## Usage

From the current source checkout, build first and invoke the result
directly. An older installed `memhub upgrade` runs the old workflow;
`cargo run` can put its own output on Windows PATH. The build can warm
the source cache; the preview does not replace binaries or migrate databases.
Use the normal build below only if its output cannot overwrite the PATH
executable or Cargo destination, including through a link. Otherwise use
the separate scratch target in `docs/reference/operations.md` (Machine-wide upgrade).

```bash
cargo build --release --locked
./target/release/memhub upgrade --dry-run
./target/release/memhub upgrade
```

Use `./target/release/memhub.exe` on Windows, or the actual output path
if Cargo's target directory or target triple is configured differently.
Review the preview before running the real upgrade.

Add `--json` for the machine-readable instance table and skills array,
`--no-skills` to skip wrapper resync, or `--no-hooks` to skip the
Claude Code and Codex hook install. Only add `--yes` with explicit
approval to replace a differing PATH executable.

Show the user `--dry-run` first if there is any doubt about what will
change.

## What it does, in order

Before #491, `cargo install --path . --force --locked` wrote to Cargo's
real bin, then upgrade offered to symlink a `~/.local/bin/memhub` shadow
there (a Windows copy if symlinking failed).
It left a symlink to Cargo alone but offered to repoint one from another
copy to Cargo. Now it keeps that link and, with approval, updates only
the executable it points to. Declining the old fix printed `ln -sf`
guidance but did not stop migration. Hooks ran from the installed binary.
Now the preview gates replacement and migration, and hooks run from
the private build.

1. **Preview:** compare the PATH entry and Cargo destination by file
   identity. A different or missing Cargo copy requires confirmation
   (`--yes` unattended); refusal changes neither executable nor databases.
   A script or an ambiguous Windows command selection blocks upgrade,
   even with `--yes`. Check that your shell runs the selected Memhub;
   this check cannot certify that a compiled executable is not a shim.
2. **Build and replace:** use Cargo's normal build cache and a disposable
   install root. Run the private build with `--version` before staging it
   beside the resolved PATH target. If it cannot launch or replacement
   fails, the old binary stays in place. No distinct Cargo copy or symlink
   is rewritten.
3. **Skill-wrapper resync:** refreshes existing Claude commands, Codex
   skills, OpenCode skills and commands, plus Antigravity skills at
   `~/.gemini/config/skills/`. Antigravity is installed only when its
   `~/.gemini/antigravity-cli/` directory already exists; `~/.gemini/`
   alone also belongs to Gemini CLI and is insufficient. The shared skill
   directory may be created for that configured host. Default builds
   skip the hibernated metrics wrapper. Copies are additive and owned
   files are updated only when the ownership manifest proves they are
   unchanged since memhub installed them. Customized/unowned files and
   obsolete wrappers are left in place and reported. A partial copy is
   a best-effort warning. `--no-skills` skips this step.
4. Runs migrations from the private fresh build after verifying the PATH
   executable. The child checks the PATH selection and bytes again
   before opening any DB.
5. Per instance: open (auto-migrates) → compare schema → tiny FTS
   recall smoke → table row.
6. **Session-start hook:** `memhub upgrade` installs the session-start
   hook for Claude Code and Codex (in that same private-build pass):
   a user-scope SessionStart entry running `memhub hook session-start`,
   into `~/.claude/settings.json` and `~/.codex/hooks.json` (only for an
   agent whose dir exists; never duplicated; a deleted entry stays out).
   `--no-hooks` skips it.
   Codex runs a new or changed hook only after a one-time approval in
   its `/hooks` screen, so tell the user to approve it there. OpenCode
   and Antigravity get no hook.

## Reading the table

```
  INSTANCE                    SCHEMA                       STATUS
  ~/memhub                    0014_documents -> 0015_...   migrated
  ~/src/projalpha             0015_known_projects          ready
  ~/work/legacy               (none)                       skipped (no memhub project)
  <global store>              0015_known_projects          ready

  skills: claude   ~/.claude/commands     synced N
  skills: codex    ~/.codex/skills        synced N
  skills: antigravity ~/.gemini/config/skills synced N
  3/4 instances ready
```

- `ready` already at head; `migrated` was behind, now at head.
- `skipped` nothing to do (path gone, or global store absent because
  no repo opted into M9).
- `ERROR` opened/verified and failed; the command exits non-zero.
- `skills:` rows — per-agent `synced N`, `skipped (reason)` (agent dir
  absent / not a directory / `--no-skills`), or `warn (...)` for a
  best-effort partial copy. A skills `warn` never fails the run.

## Notes

- The global store is migrated **only if it already exists**. `upgrade`
  never creates it — that stays the explicit `memhub global enable`
  choice.
- `known_projects` is machine-local and **not** exported by
  `memhub export`; it re-populates as repos are opened on a new
  machine.
- Registry membership is **not** M9 opt-in — recall never reads it and
  stays gated on each repo's own `[global] enabled`.
- Skill resync leaves absent legacy host directories untouched.
  Antigravity's existing CLI setup directory permits creating its shared
  skill directory; without that marker, no Antigravity directories are created.
- Restart running hosts and memhub servers after success.

## Windows: the staged relaunch (and what agents must do)

Windows locks a running `.exe`, so a self-upgrade uses a staged shim.
The staged run now requires and rechecks the parent's approved preview;
before #491 it did not require one.
The invoking process returns **exit 3** when that handoff is pending;
it has not yet finished upgrading. Non-interactive staging requires
`--allow-self-stage` (separate from `--yes`). If another process locks
the destination, close it and retry; no migration ran. Interactive
staging still needs the completion result, not an assumed success from
the launcher.

After a staged handoff, run the built executable with `upgrade --verify-last` (or add
`--json`) to inspect the durable result: exit 0 means success, exit 1
means failure or no completion record, and exit 3 means pending. Check
that the recorded launch/result belongs to this invocation. Report a
pending or failed result faithfully; do not rerun the upgrade merely
to poll it. Run the original upgrade as a plain foreground command so
its staged child can complete.

Non-Windows platforms never stage — this section is inert there.
