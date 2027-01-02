---
name: implement-and-review
description: "Implement a ticket or spec, run a diff-scoped fresh review, auto-fix internal quality and clear spec findings, warm-verify fixes, and write a review summary artifact."
disable-model-invocation: true
---

Act strictly as a **thin coordinator**: gather pointers, launch the workflow, save the review artifact, and report a brief status. Leave reading source files, writing code, and inspecting diffs to the fresh workflow agents.

## Steps

1. **Resolve the request up front.**
   If the user passes a ticket reference (`#<n>` or URL), fetch it via `gh issue view` (following `docs/agents/issue-tracker.md`) and state its title. Ask the user to resolve any ambiguity now, because workflow agents run autonomously and cannot prompt the user mid-run.

2. **Prepare the branch and pin `base_ref`.**
   Ensure the workspace is on a feature branch off `main` (create one per `AGENTS.md` if currently on `main`). Record:
   - `base_ref`: `git rev-parse HEAD` (40-char SHA)
   - `branch`: `git branch --show-current`

3. **Identify `spec_source`.**
   Set `spec_source` to the GitHub issue reference (e.g. `#42`), a spec file path under `docs/` or `specs/`, or the user's inline requirements. Pass `""` only when the user says there is no spec.

4. **Launch `run_workflow`.**
   Call `run_workflow` with:
   - `ScriptPath`: `<repo-or-worktree-root>/.agents/skills/implement-and-review/scripts/pipeline.py` (absolute path)
   - `Cwd`: `<repo-or-worktree-root>` (so running from a git worktree works natively)
   - `Description`: `"Implement, review, auto-fix, and verify <short title>"`
   - `Args`:
     ```json
     {
       "task": "<ticket reference + title and/or user task description>",
       "base_ref": "<40-char base commit SHA>",
       "branch": "<feature branch name>",
       "spec_source": "<#123, spec path, inline spec, or empty string>"
     }
     ```

5. **Write artifact and report results.**
   Save the workflow's printed Markdown output verbatim as a user-facing artifact (`review-summary.md` in the conversation artifact directory, `UserFacing: true`, `RequestFeedback: false`, `Overwrite: true`), preserving all clickable `file:///` links and separated Standards / Spec axes. If artifacts are unavailable in the current host, output the summary directly.

   In chat, keep the reply concise without repeating the artifact contents: point the user to `review-summary.md`, give a 1–2 line status (branch/commits, auto-fixed count, verification verdict, and count of items needing their decision), and ask whether they want to apply any proposed solutions or open a PR per `AGENTS.md`.

6. **Follow-up decisions.**
   If the user approves one or more items under **Needs Your Decision** (e.g., `"apply STD-1"`), apply them directly in the coordinator chat following `AGENTS.md`, run `./scripts/check.sh`, commit to the branch, and report the commit SHA — do **not** re-run `/implement-and-review` from scratch unless the user explicitly asks for a full re-review. For codebase-wide reviews independent of a ticket, use `/improve-codebase-architecture`.
