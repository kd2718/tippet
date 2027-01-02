---
name: clean-local
description: Inspect and clean up temporary artifacts, handoffs, reports, and stale git worktrees inside the repository's `.local/` directory.
argument-hint: "[optional: e.g. 'delete all without asking', 'worktrees only', 'keep handoffs']"
disable-model-invocation: true
---

Inspect and clean up files and git worktrees inside `.local/` at the repository root. Never delete anything outside `.local/`.

## Steps

1. **Check `.local/`.**
   If `.local/` does not exist or is empty, tell the user and stop.

2. **Inventory contents (read-only).**
   - **Files and folders:** list each entry under `.local/` (excluding git worktree internals) with relative path, size, last-modified date, and a short description (e.g., handoff doc, HTML architecture report, scratch file).
   - **Git worktrees:** check `git worktree list` for any worktree whose path is inside `.local/`. For each one, note its branch, whether it has uncommitted changes (`git -C <path> status --short`), and whether its HEAD is already merged into `main`.

3. **Ask before deleting — unless the user explicitly opted out in their prompt.**
   - **Default:** Present the inventory as a concise numbered list (flagging dirty or unmerged worktrees clearly) and ask the user which items to delete before removing anything.
   - **No-confirmation mode:** If the user explicitly stated in their prompt not to ask (e.g., *"without asking"*, *"don't ask"*, *"clean all"*), proceed directly to deletion for matching items.
   - **Safety guardrail:** Even in no-confirmation mode, never force-delete a git worktree that has uncommitted changes or unpushed/unmerged commits unless the user explicitly asked to force-remove dirty/unmerged worktrees; skip those and report them.

4. **Remove cleanly.**
   - **Git worktrees:** Remove via `git worktree remove <path>` (never raw `rm -rf`), then run `git worktree prune`. Do not delete local git branches unless the user explicitly asks.
   - **Regular files and directories:** Delete only the selected/approved paths inside `.local/`. Remove empty subdirectories (such as an empty `.local/worktrees/`), and leave `.git/info/exclude` / `.gitignore` untouched.

5. **Report.**
   Summarize what was deleted, what was kept or skipped (and why), and confirm `git status` remains clean.
