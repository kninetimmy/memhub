---
name: upgrade
description: Replace the memhub executable on PATH, refresh agent wrappers, and migrate known databases from the memhub source checkout.
framework: memhub
framework_version: 1.0.0
last_updated: 2026-05-18
---

`memhub upgrade` rebuilds and replaces the memhub executable selected by
PATH, refreshes installed agent wrappers, and migrates and smoke-tests
known repo DBs and the machine-global store.

It exists because the old hand-run recipe (`cargo install --path .
--force` + manual `cp`) silently left a stale binary on PATH across
many sessions, and M9 multiplied the problem (N per-repo DBs + one
global store, each possibly on an old schema).

## When to reach for it

After pulling memhub changes that bump the schema or change behavior,
and you want **all** repos + the global store ready, not just one.
This replaces a machine executable and can migrate databases. **Suggest
it and let the user run it**; do not run it autonomously.

## Preconditions

- Run from the **memhub source repo** (it rebuilds from source; it
  checks `Cargo.toml` is the `memhub` package and errors otherwise).
- `cargo` and a native `memhub` executable on PATH (not a launcher).

## Enumeration is a registry, not a scan

memhub keeps a self-maintaining list of every repo it has actually
opened, in `~/.memhub/global.sqlite` (`known_projects`). `upgrade`
iterates that — deterministic and reproducible, never a filesystem
scan (scans hang on cloud mounts, skip permission-denied subtrees, and
migrate repos you never meant to touch).

Bootstrap gap: a repo memhub has **never opened** since this feature
landed is absent from the first run's report — but it self-migrates on
its next `open_project` anyway, so only a report row is lost, not
correctness. Seed it explicitly with `--also`:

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

Always show the user `--dry-run` output first if there is any doubt
about what will change.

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
3. **Skill-wrapper resync (decision 97):** for each agent dir that
   *already exists* — `~/.claude/commands/` (flat `*.md`),
   `~/.codex/skills/` (dir-per-skill) — copies the source repo's
   `templates/skills/{claude,codex}/` over the installed wrappers so
   they never lag the binary. Additive (a skill removed from
   `templates/` leaves a harmless installed orphan; it does **not**
   prune shared user-global dirs), idempotent, best-effort (a
   partial/permission error is a `warn` row, never fatal). An agent dir
   that does not exist is skipped, never created. `--no-skills` skips
   this step. Internalizes the old manual `cp` recipe, which becomes a
   fallback only.
4. Runs migrations from the private fresh build after verifying the PATH
   executable. The child checks the PATH selection and bytes again
   before opening any DB.
5. For each instance: open (auto-applies migrations) → compare schema
   → tiny FTS recall smoke → row in the table.
6. **Session-start hook:** `memhub upgrade` installs the session-start
   hook for Claude Code and Codex (in that same private-build pass):
   a user-scope SessionStart entry running `memhub hook session-start`,
   into `~/.claude/settings.json` and `~/.codex/hooks.json` (only for an
   agent whose dir exists; never duplicated; a deleted entry stays out).
   `--no-hooks` skips it.
   Codex runs a new or changed hook only after a one-time approval in
   its `/hooks` screen, so tell the user to approve it there. OpenCode
   gets nothing.

## Reading the table

```
  INSTANCE                    SCHEMA                       STATUS
  ~/memhub                    0014_documents -> 0015_...   migrated
  ~/src/projalpha             0015_known_projects          ready
  ~/work/legacy               (none)                       skipped (no memhub project)
  <global store>              0015_known_projects          ready

  skills: claude   ~/.claude/commands     synced 11
  skills: codex    ~/.codex/skills        synced 11
  3/4 instances ready
```

- `ready` — already at head. `migrated` — was behind, now at head.
- `skipped` — known/asked-for but nothing to do (path gone, or the
  global store is absent because no repo opted into M9).
- `ERROR` — opened/verified and failed; the command exits non-zero so
  scripts notice. Investigate that instance.
- `skills:` rows — per-agent: `synced N`, `skipped (reason)` (agent dir
  absent / not a directory / `--no-skills`), or `warn (...)` for a
  best-effort partial copy. A skills `warn` never fails the run.

## Notes

- The global store is **migrated only if it already exists**. `upgrade`
  never creates it — opting into machine-global memory stays the
  explicit `memhub global enable` choice (see `/global`).
- The registry (`known_projects`) is machine-local and **not**
  exported by `memhub export`; on a new machine it simply re-populates
  as repos are opened.
- Registry membership is **not** M9 opt-in — recall never reads it and
  stays gated on each repo's own `[global] enabled`.
- Skill resync only writes into an agent dir that **already exists** —
  it never creates `~/.claude/commands` or `~/.codex/skills`.
- Restart running hosts and memhub servers after success.

## Windows: the staged relaunch (and what agents must do)

Windows locks a running `.exe`. When upgrading its own image, memhub
relaunches from a temporary copy and the original exits to release the
lock. Before #491, `--staged` did not require a parent preview; it now
requires and rechecks the parent's approved preview. The relaunch is
automatic with a terminal, or requires `--allow-self-stage`
unattended (separate from `--yes`). Older instructions described an exit 0
handoff; the invoking shell now receives exit 3, not a completion result.

After exit 3, run the built executable with `upgrade --verify-last`: exit 0 means success,
1 means failure or no record, and 3 means pending. Check the final
`memhub upgrade:` line or the timestamp in `~/.memhub/last_upgrade.json`
to confirm the result belongs to this invocation. If another process
locks the destination, close it and retry; no migration ran.

Non-Windows platforms never stage.
