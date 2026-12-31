"""Fresh-context implement -> parallel code-review -> fix workflow.

Invoked via Antigravity's `run_workflow` tool from
`.agents/skills/implement-and-review/SKILL.md`.
"""

IMPLEMENT_SCHEMA = {
    "type": "object",
    "properties": {
        "head_sha": {"type": "string"},
        "commits": {"type": "array", "items": {"type": "string"}},
        "summary": {"type": "string"},
        "spec_pointer": {"type": "string"},
        "tests_run": {"type": "string"},
    },
    "required": ["head_sha", "commits", "summary"],
}

REVIEW_SCHEMA = {
    "type": "object",
    "properties": {
        "has_actionable_issues": {"type": "boolean"},
        "finding_count": {"type": "integer"},
        "worst_issue": {"type": "string"},
        "report": {"type": "string"},
    },
    "required": ["has_actionable_issues", "finding_count", "worst_issue", "report"],
}

SKIPPED_SPEC_REVIEW = {
    "has_actionable_issues": False,
    "finding_count": 0,
    "worst_issue": "none",
    "report": "No spec available; Spec review skipped.",
}

FIX_SCHEMA = {
    "type": "object",
    "properties": {
        "head_sha": {"type": "string"},
        "commits": {"type": "array", "items": {"type": "string"}},
        "fixes_applied": {"type": "array", "items": {"type": "string"}},
        "intentionally_skipped": {"type": "array", "items": {"type": "string"}},
        "tests_run": {"type": "string"},
    },
    "required": ["head_sha", "commits", "fixes_applied"],
}


def _require_arg(name):
    value = args.get(name)
    if not isinstance(value, str) or not value.strip():
        raise ValueError(f"Missing or blank required workflow arg: {name!r}")
    return value.strip()


def _implement_prompt(task, branch, base_ref, spec_source):
    spec_line = spec_source if spec_source else "(none provided; check the ticket or repo docs)"
    return (
        f"Implement task on branch {branch}\n\n"
        f"## Inputs\n"
        f"- Task: {task}\n"
        f"- Branch: `{branch}`\n"
        f"- Base ref: `{base_ref}`\n"
        f"- Spec source: {spec_line}\n\n"
        f"## Instructions\n"
        f"1. Verify the current git branch is `{branch}` before making edits.\n"
        f"2. Read `.agents/skills/tdd/SKILL.md`, `AGENTS.md`, and `GLOSSARY.md` (if present). "
        f"If the task or spec source references a GitHub issue, fetch it via `gh issue view` "
        f"following `docs/agents/issue-tracker.md`.\n"
        f"3. Implement the work in vertical red->green TDD slices. Choose clean public seams "
        f"autonomously without prompting the user.\n"
        f"4. Run typechecking and targeted tests regularly, then run the full test suite once at the end.\n"
        f"5. Commit all changes to `{branch}`.\n"
        f"6. Finish immediately after committing and passing tests by calling `finish` with:\n"
        f"   - `head_sha`: current `git rev-parse HEAD`\n"
        f"   - `commits`: oneline commit list from `git log {base_ref}..HEAD --oneline`\n"
        f"   - `summary`: concise summary of the behavior implemented\n"
        f"   - `spec_pointer`: issue reference, spec path, or empty string\n"
        f"   - `tests_run`: summary of typecheck and test commands executed and their outcome\n\n"
        f"Code review and review fixes run in separate fresh phases after this one ends."
    )


def _standards_prompt(base_ref):
    return (
        f"Review Standards axis for {base_ref}..HEAD\n\n"
        f"## Instructions\n"
        f"1. Read `.agents/skills/code-review/SKILL.md` and execute Steps 3 and 4 for the "
        f"**Standards** axis only (repo standards discovery + Fowler smell baseline + Standards brief).\n"
        f"2. Inspect the change using:\n"
        f"   - `git diff --merge-base {base_ref}`\n"
        f"   - `git ls-files --others --exclude-standard`\n"
        f"   - `git log {base_ref}..HEAD --oneline`\n"
        f"3. Follow the skill's rules: documented repo standards override the smell baseline, "
        f"baseline smells are judgement calls, and skip anything tooling already enforces.\n"
        f"4. Call `finish` with:\n"
        f"   - `has_actionable_issues`: `true` if there are any documented-standard violations "
        f"or high-value smells worth fixing; `false` if clean\n"
        f"   - `finding_count`: total number of findings reported\n"
        f"   - `worst_issue`: brief description of the worst finding on this axis, or `\"none\"`\n"
        f"   - `report`: the full Standards review report (Markdown, without the top `## Standards` heading)"
    )


def _spec_prompt(base_ref, effective_spec):
    return (
        f"Review Spec axis for {base_ref}..HEAD\n\n"
        f"## Spec source\n"
        f"{effective_spec}\n\n"
        f"## Instructions\n"
        f"1. Read `.agents/skills/code-review/SKILL.md` and execute Step 4 for the **Spec** axis only.\n"
        f"2. Resolve the spec source above: fetch via `gh issue view` if it references a GitHub issue, "
        f"read the file if it is a path, or use it directly if it contains inline requirements.\n"
        f"3. Inspect the change using:\n"
        f"   - `git diff --merge-base {base_ref}`\n"
        f"   - `git ls-files --others --exclude-standard`\n"
        f"   - `git log {base_ref}..HEAD --oneline`\n"
        f"4. Call `finish` with:\n"
        f"   - `has_actionable_issues`: `true` if any requirements are missing, partial, wrong, "
        f"or out-of-scope; `false` if clean\n"
        f"   - `finding_count`: total number of findings reported\n"
        f"   - `worst_issue`: brief description of the worst finding on this axis, or `\"none\"`\n"
        f"   - `report`: the full Spec review report (Markdown, without the top `## Spec` heading)"
    )


def _fix_prompt(branch, base_ref, effective_spec, standards_report, spec_report):
    spec_line = effective_spec if effective_spec else "(no spec available)"
    return (
        f"Fix code-review findings on branch {branch}\n\n"
        f"## Context\n"
        f"- Branch: `{branch}`\n"
        f"- Base ref: `{base_ref}`\n"
        f"- Spec source: {spec_line}\n\n"
        f"## Standards\n"
        f"{standards_report}\n\n"
        f"## Spec\n"
        f"{spec_report}\n\n"
        f"## Instructions\n"
        f"1. Verify the current git branch is `{branch}` before making edits.\n"
        f"2. Fix every valid documented-standard breach and every valid spec finding.\n"
        f"3. Evaluate each baseline smell judgement call: fix it when it clearly improves clarity "
        f"or maintainability, or leave it as-is and record a brief reason in `intentionally_skipped`.\n"
        f"4. Read `.agents/skills/tdd/SKILL.md` for any behavior changes. Run typechecking and the "
        f"full test suite before committing.\n"
        f"5. Commit all fixes on top of `{branch}`.\n"
        f"6. Call `finish` with:\n"
        f"   - `head_sha`: current `git rev-parse HEAD`\n"
        f"   - `commits`: oneline commit list of fix commits added in this phase\n"
        f"   - `fixes_applied`: list of fixes made\n"
        f"   - `intentionally_skipped`: list of skipped judgement calls with brief reasons\n"
        f"   - `tests_run`: summary of typecheck and test commands executed and their outcome"
    )


def _format_bullets(items):
    if not items:
        return "- (none)"
    return "\n".join(f"- {item}" for item in items)


def _format_usage():
    usage = tokens_used()
    return (
        f"- Input tokens: {usage.get('input_tokens', 0)}\n"
        f"- Output tokens: {usage.get('output_tokens', 0)}\n"
        f"- Cache read tokens: {usage.get('cache_read_tokens', 0)}\n"
        f"- Total tokens: {usage.get('total_tokens', 0)}"
    )


def _start_reviewer(job):
    role, prompt = job
    return agent(
        prompt,
        schema=REVIEW_SCHEMA,
        role=role,
        type_name="self",
        workspace="inherit",
    )


async def _run_code_review(base_ref, effective_spec):
    phase("Code Review")

    # Always run Standards; skip spawning a Spec agent when there is no spec.
    standards_job = ("Review: Standards", _standards_prompt(base_ref))
    if not effective_spec:
        standards = await _start_reviewer(standards_job)
        return standards, SKIPPED_SPEC_REVIEW

    # Run both axes concurrently in fresh contexts; results stay in input order.
    spec_job = ("Review: Spec", _spec_prompt(base_ref, effective_spec))
    standards, spec = await parallel([standards_job, spec_job], _start_reviewer)
    return standards, spec


async def run_pipeline():
    task = _require_arg("task")
    base_ref = _require_arg("base_ref")
    branch = _require_arg("branch")
    spec_source = (args.get("spec_source") or "").strip()

    phase("Implement")
    impl = await agent(
        _implement_prompt(task, branch, base_ref, spec_source),
        schema=IMPLEMENT_SCHEMA,
        role="Implementer",
        type_name="self",
        workspace="inherit",
    )

    if not impl["commits"] or impl["head_sha"].strip() == base_ref:
        log("No commits produced in Implement phase; skipping Review and Fix phases.")
        print(
            f"Branch: `{branch}` (`{base_ref}` -> `{impl['head_sha']}`)\n\n"
            f"## Implementation\n\n"
            f"{impl['summary']}\n\n"
            f"No commits produced in Implement phase; Review and Fix phases skipped.\n\n"
            f"## Workflow Usage\n\n"
            f"{_format_usage()}"
        )
        return

    impl_spec = (impl.get("spec_pointer") or "").strip()
    effective_spec = spec_source or impl_spec

    standards, spec = await _run_code_review(base_ref, effective_spec)

    review_summary = (
        f"Standards: {standards['finding_count']} finding(s), worst: {standards['worst_issue']} | "
        f"Spec: {spec['finding_count']} finding(s), worst: {spec['worst_issue']}"
    )
    log(review_summary)

    fix_result = None
    if standards["has_actionable_issues"] or spec["has_actionable_issues"]:
        phase("Fix Review Findings")
        fix_result = await agent(
            _fix_prompt(branch, base_ref, effective_spec, standards["report"], spec["report"]),
            schema=FIX_SCHEMA,
            role="Review Fixer",
            type_name="self",
            workspace="inherit",
        )
    else:
        log("Both review axes reported no actionable issues; skipping Fix phase.")

    if fix_result:
        final_sha = fix_result["head_sha"]
        fixes_section = (
            f"### Commits\n\n{_format_bullets(fix_result['commits'])}\n\n"
            f"### Applied\n\n{_format_bullets(fix_result['fixes_applied'])}\n\n"
            f"### Intentionally Skipped\n\n{_format_bullets(fix_result.get('intentionally_skipped'))}\n\n"
            f"**Tests run:** {fix_result.get('tests_run') or '(not reported)'}"
        )
    else:
        final_sha = impl["head_sha"]
        fixes_section = "Skipped — both review axes reported no actionable issues."

    print(
        f"Branch: `{branch}` (`{base_ref}` -> `{final_sha}`)\n\n"
        f"## Implementation\n\n"
        f"{impl['summary']}\n\n"
        f"### Commits\n\n{_format_bullets(impl['commits'])}\n\n"
        f"**Tests run:** {impl.get('tests_run') or '(not reported)'}\n\n"
        f"## Standards\n\n"
        f"{standards['report']}\n\n"
        f"## Spec\n\n"
        f"{spec['report']}\n\n"
        f"Summary: {review_summary}\n\n"
        f"## Fixes Applied\n\n"
        f"{fixes_section}\n\n"
        f"## Workflow Usage\n\n"
        f"{_format_usage()}"
    )


await run_pipeline()
