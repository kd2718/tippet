---
name: implement-and-review
description: "Implement a ticket or spec, auto-fix minor review findings, run an independent post-fix review, and write a concise review artifact."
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
   - `ScriptPath`: `<workspace-root>/.agents/skills/implement-and-review/scripts/pipeline.py` (absolute path)
   - `Description`: `"Implement, review, fix, and verify <short title>"`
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

   In chat, keep the reply concise without repeating the artifact contents: point the user to `review-summary.md`, give a 1–2 line status (branch/commits, auto-fixed count, independent verification verdict, and count of items needing their decision), and ask whether they want to apply any proposed solutions or open a PR per `AGENTS.md`.
