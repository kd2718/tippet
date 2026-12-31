---
name: implement-and-review
description: "Implement a ticket or spec, review the diff, and fix findings—each phase in a fresh agent context."
disable-model-invocation: true
---

Act strictly as a **thin coordinator**: gather pointers, launch the workflow, and report the outcome. Leave reading source files, writing code, and inspecting diffs to the fresh workflow agents.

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
   - `ScriptPath`: `<workspace-root>/.agents/skills/implement-and-review/scripts/pipeline.py` (absolute path)
   - `Description`: `"Implement, review, and fix <short title>"`
   - `Args`:
     ```json
     {
       "task": "<ticket reference + title and/or user task description>",
       "base_ref": "<40-char base commit SHA>",
       "branch": "<feature branch name>",
       "spec_source": "<#123, spec path, inline spec, or empty string>"
     }
     ```

5. **Report results.**
   When the workflow finishes, present:
   - the implementation summary and commits,
   - both review reports under `## Standards` and `## Spec` verbatim (keep the axes separate—do not merge or rerank findings across axes), and
   - the fixes applied (or note that the review was clean and fixing was skipped).

   If the branch has no pull request yet, remind or offer to open one per `AGENTS.md`.
