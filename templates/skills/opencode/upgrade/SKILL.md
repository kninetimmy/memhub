---
name: upgrade
description: Upgrade memhub and resync agent wrappers from OpenCode; use after code changes or stale installed skills.
compatibility: opencode
---

# Skill: upgrade

Run the machine-wide memhub upgrade flow from the memhub source repo.

Workflow:
- Confirm the current repo is the memhub source repo.
- Run `memhub upgrade --dry-run` and show the PATH executable and Cargo destination.
- For a real upgrade, use `--yes` only after explicit approval to replace a differing PATH executable. On Windows `--allow-self-stage` is separate; after exit 3, check the result with `memhub upgrade --verify-last`.
- Report binary, DB, GC, and skill/command sync results. After success, advise restarting running hosts and memhub servers.
- OpenCode sync covers `~/.config/opencode/skills/` and `~/.config/opencode/commands/` when those directories already exist.
- `memhub upgrade` also installs the session-start hook for Claude Code and Codex (not OpenCode); `--no-hooks` skips it. Codex runs the hook only after a one-time approval in its `/hooks` screen, so tell the user to approve it there.
- Do not commit anything.

Before #491, the preview could be skipped for a requested upgrade, and
upgrade described a `~/.local/bin` symlink fix and migrated with the Cargo
copy. Now preview both paths and upgrade only the verified PATH target;
launcher scripts are left untouched.
