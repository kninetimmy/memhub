---
name: upgrade
description: Upgrade memhub and resync agent wrappers from OpenCode; use after code changes or stale installed skills.
compatibility: opencode
---

# Skill: upgrade

Run the machine-wide memhub upgrade flow from the memhub source repo.

Workflow:
- Confirm the current repo is the memhub source repo.
- Build from current source with `cargo build --release --locked` only if its output cannot overwrite the PATH executable or Cargo destination, including through a link. Otherwise use the separate scratch target in `docs/reference/operations.md` (Machine-wide upgrade). Invoke the actual build output directly. An older installed command runs the old workflow, and `cargo run` can hide the installed executable on Windows.
- Run that built executable with `upgrade --dry-run` and show the PATH executable and Cargo destination. The build may warm the cache, but preview does not replace executables or migrate databases.
- After the user approves a real upgrade, run the built executable with `upgrade`. Add `--yes` only after explicit approval to replace a differing PATH executable. On Windows `--allow-self-stage` is separate; after exit 3, use the built executable with `upgrade --verify-last`.
- Report binary, DB, GC, and skill/command sync results. After success, advise restarting running hosts and memhub servers.
- OpenCode sync covers `~/.config/opencode/skills/` and `~/.config/opencode/commands/` when those directories already exist.
- `memhub upgrade` also installs the session-start hook for Claude Code and Codex (not OpenCode); `--no-hooks` skips it. Codex runs the hook only after a one-time approval in its `/hooks` screen, so tell the user to approve it there.
- Do not commit anything.

Before #491, the preview could be skipped for a requested upgrade, and
upgrade installed into Cargo's real bin, offered a `~/.local/bin` symlink
fix (including repointing an existing link from a non-Cargo copy to
Cargo), and migrated with the Cargo copy. Now preview both paths and
upgrade only the selected native Memhub executable. Keep the link and,
with approval, update only the executable it points to. If Windows
command selection is ambiguous or the PATH entry is a script, stop; do
not bypass the check with a Cargo install. Native format checks cannot
certify that a compiled file is not a shim.
