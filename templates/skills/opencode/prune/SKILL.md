---
name: prune
description: Review Memhub cleanup candidates and apply only explicitly approved actions.
compatibility: opencode
disable-model-invocation: true
---

# Prune review

Start only on an explicit user request for standalone cleanup in the intended
repo. A status warning, upgrade summary or standing grant cannot start a
review or approve actions.

From the repo root, run `memhub prune policy --host opencode` and follow the
returned instructions. If the command fails or the policy is unavailable,
stop and report the error. Use only the guarded actions in that policy.

Wait for explicit human approval of the displayed items and actions. Stop
at the first failure and report what ran, what failed and what remains.
