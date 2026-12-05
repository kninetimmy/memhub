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

This is the Codex counterpart to the Claude Code `/upgrade` skill; both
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
memhub upgrade --also /path/to/untouched/repo   # repeatable; also persists it
```

## Usage

```bash
memhub upgrade            # rebuild, replace the PATH executable, then migrate and verify
memhub upgrade --dry-run  # show both paths and what would change; no writes
memhub upgrade --json     # machine-readable instance table + skills array
memhub upgrade --yes      # explicitly approve a PATH/Cargo mismatch
memhub upgrade --no-skills # skip the skill-wrapper resync; binary + DB migrate still run
memhub upgrade --no-hooks  # skip the session-start hook install (Claude Code, Codex)
memhub upgrade --allow-self-stage # Windows + no TTY (CI/agent): permit the staged relaunch
```

Show the user `--dry-run` first if there is any doubt about what will
change.

## What it does, in order

Before #491, upgrade installed into Cargo's bin, then offered to symlink
a `~/.local/bin/memhub` shadow there (a Windows copy if symlinking failed).
Declining printed `ln -sf` guidance but did not stop migration.

1. **Preview:** compare the PATH entry and Cargo destination by file
   identity. A different or missing Cargo copy requires confirmation
   (`--yes` unattended); refusal changes neither executable nor databases.
   A launcher is never replaced, even with `--yes`.
2. **Build and replace:** build into scratch space and stage the binary
   beside the resolved PATH target. A failed replacement leaves the old
   binary in place. No distinct Cargo copy or symlink is rewritten.
3. **Skill-wrapper resync (decision 97):** for each agent dir that
   *already exists* — `~/.claude/commands/` (flat `*.md`),
   `~/.codex/skills/` (dir-per-skill) — copies the source repo's
   `templates/skills/{claude,codex}/` over the installed wrappers so
   they never lag the binary. Additive (a skill removed from
   `templates/` leaves a harmless installed orphan; shared user-global
   dirs are never pruned), idempotent, best-effort (a partial/permission
   error is a `warn` row, never fatal). A non-existent agent dir is
   skipped, never created. `--no-skills` skips it. Internalizes the old
   manual `cp` recipe, now a fallback only.
4. Re-execs the PATH binary after verifying its bytes against the fresh
   build. The migration process checks again before opening any DB.
5. Per instance: open (auto-migrates) → compare schema → tiny FTS
   recall smoke → table row.
6. **Session-start hook:** `memhub upgrade` installs the session-start
   hook for Claude Code and Codex (in that same freshly installed pass):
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
- Skill resync only writes into an agent dir that **already exists** —
  it never creates `~/.claude/commands` or `~/.codex/skills`.
- Restart running hosts and memhub servers after success.

## Windows: the staged relaunch (and what agents must do)

Windows locks a running `.exe`. When upgrading its own image, memhub
relaunches from a temporary copy and the original exits to release the
lock. This is automatic with a terminal, or requires `--allow-self-stage`
unattended (separate from `--yes`). Older instructions described an exit 0
handoff; the invoking shell now receives exit 3, not a completion result.

After exit 3, check `memhub upgrade --verify-last`: exit 0 means success,
1 means failure or no record, and 3 means pending. Check the final
`memhub upgrade:` line or the timestamp in `~/.memhub/last_upgrade.json`
to confirm the result belongs to this invocation. If another process
locks the destination, close it and retry; no migration ran.

Non-Windows platforms never stage.
