"""Fresh-context implement -> parallel code-review -> fix workflow.

Invoked via Antigravity's `run_workflow` tool from
`.agents/skills/implement-and-review/SKILL.md`.
"""

from textwrap import dedent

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


def _optional_arg(name):
    value = args.get(name)
    if not isinstance(value, str):
        return ""
    return value.strip()


def _implement_prompt(task, branch, base_ref, spec_source):
    spec_line = spec_source or "(none provided; check the ticket or repo docs)"
    return dedent(
        """
        Implement task on branch {branch}

        ## Inputs
        - Task: {task}
        - Branch: `{branch}`
        - Base ref: `{base_ref}`
        - Spec source: {spec_line}

        ## Instructions
        1. Verify the current git branch is `{branch}` before making edits.
        2. Read `.agents/skills/tdd/SKILL.md`, `AGENTS.md`, and `GLOSSARY.md` (if present). If the task or spec source references a GitHub issue, fetch it via `gh issue view` following `docs/agents/issue-tracker.md`.
        3. Implement the work in vertical red->green TDD slices. Choose clean public seams autonomously without prompting the user.
        4. Run typechecking and targeted tests regularly, then run the full test suite once at the end.
        5. Commit all changes to `{branch}`.
        6. Finish immediately after committing and passing tests by calling `finish` with:
           - `head_sha`: current `git rev-parse HEAD`
           - `commits`: oneline commit list from `git log {base_ref}..HEAD --oneline`
           - `summary`: concise summary of the behavior implemented
           - `spec_pointer`: issue reference, spec path, or empty string
           - `tests_run`: summary of typecheck and test commands executed and their outcome

        Code review and review fixes run in separate fresh phases after this one ends.
        """
    ).strip().format(
        task=task,
        branch=branch,
        base_ref=base_ref,
        spec_line=spec_line,
    )


def _standards_prompt(base_ref):
    return dedent(
        """
        Review Standards axis for {base_ref}..HEAD

        ## Instructions
        1. Read `.agents/skills/code-review/SKILL.md` and execute Steps 3 and 4 for the **Standards** axis only (repo standards discovery + Fowler smell baseline + Standards brief).
        2. Inspect the change using:
           - `git diff --merge-base {base_ref}`
           - `git ls-files --others --exclude-standard`
           - `git log {base_ref}..HEAD --oneline`
        3. Follow the skill's rules: documented repo standards override the smell baseline, baseline smells are judgement calls, and skip anything tooling already enforces.
        4. Call `finish` with:
           - `has_actionable_issues`: `true` if there are any documented-standard violations or high-value smells worth fixing; `false` if clean
           - `finding_count`: total number of findings reported
           - `worst_issue`: brief description of the worst finding on this axis, or `"none"`
           - `report`: the full Standards review report (Markdown, without the top `## Standards` heading)
        """
    ).strip().format(base_ref=base_ref)


def _spec_prompt(base_ref, effective_spec):
    return dedent(
        """
        Review Spec axis for {base_ref}..HEAD

        ## Spec source
        {effective_spec}

        ## Instructions
        1. Read `.agents/skills/code-review/SKILL.md` and execute Step 4 for the **Spec** axis only.
        2. Resolve the spec source above: fetch via `gh issue view` if it references a GitHub issue, read the file if it is a path, or use it directly if it contains inline requirements.
        3. Inspect the change using:
           - `git diff --merge-base {base_ref}`
           - `git ls-files --others --exclude-standard`
           - `git log {base_ref}..HEAD --oneline`
        4. Call `finish` with:
           - `has_actionable_issues`: `true` if any requirements are missing, partial, wrong, or out-of-scope; `false` if clean
           - `finding_count`: total number of findings reported
           - `worst_issue`: brief description of the worst finding on this axis, or `"none"`
           - `report`: the full Spec review report (Markdown, without the top `## Spec` heading)
        """
    ).strip().format(base_ref=base_ref, effective_spec=effective_spec)


def _fix_prompt(branch, base_ref, effective_spec, standards_report, spec_report):
    spec_line = effective_spec or "(no spec available)"
    return dedent(
        """
        Fix code-review findings on branch {branch}

        ## Context
        - Branch: `{branch}`
        - Base ref: `{base_ref}`
        - Spec source: {spec_line}

        ## Standards
        {standards_report}

        ## Spec
        {spec_report}

        ## Instructions
        1. Verify the current git branch is `{branch}` before making edits.
        2. Fix every valid documented-standard breach and every valid spec finding.
        3. Evaluate each baseline smell judgement call: fix it when it clearly improves clarity or maintainability, or leave it as-is and record a brief reason in `intentionally_skipped`.
        4. Read `.agents/skills/tdd/SKILL.md` for any behavior changes. Run typechecking and the full test suite before committing.
        5. Commit all fixes on top of `{branch}`.
        6. Call `finish` with:
           - `head_sha`: current `git rev-parse HEAD`
           - `commits`: oneline commit list of fix commits added in this phase
           - `fixes_applied`: list of fixes made
           - `intentionally_skipped`: list of skipped judgement calls with brief reasons
           - `tests_run`: summary of typecheck and test commands executed and their outcome
        """
    ).strip().format(
        branch=branch,
        base_ref=base_ref,
        spec_line=spec_line,
        standards_report=standards_report,
        spec_report=spec_report,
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

    standards_job = ("Review: Standards", _standards_prompt(base_ref))
    if not effective_spec:
        standards = await _start_reviewer(standards_job)
        return standards, SKIPPED_SPEC_REVIEW

    spec_job = ("Review: Spec", _spec_prompt(base_ref, effective_spec))
    standards, spec = await parallel([standards_job, spec_job], _start_reviewer)
    return standards, spec


def _format_bullets(items):
    if not items:
        return "- (none)"
    return "\n".join(f"- {item}" for item in items)


def _format_usage():
    usage = tokens_used()
    return dedent(
        """
        - Input tokens: {input_tokens}
        - Output tokens: {output_tokens}
        - Cache read tokens: {cache_read_tokens}
        - Total tokens: {total_tokens}
        """
    ).strip().format(
        input_tokens=usage.get("input_tokens", 0),
        output_tokens=usage.get("output_tokens", 0),
        cache_read_tokens=usage.get("cache_read_tokens", 0),
        total_tokens=usage.get("total_tokens", 0),
    )


def _format_fixes(fix_result):
    if not fix_result:
        return "Skipped — both review axes reported no actionable issues."

    return dedent(
        """
        ### Commits

        {commits}

        ### Applied

        {applied}

        ### Intentionally Skipped

        {skipped}

        **Tests run:** {tests_run}
        """
    ).strip().format(
        commits=_format_bullets(fix_result["commits"]),
        applied=_format_bullets(fix_result["fixes_applied"]),
        skipped=_format_bullets(fix_result.get("intentionally_skipped")),
        tests_run=fix_result.get("tests_run") or "(not reported)",
    )


def _format_report(branch, base_ref, final_sha, impl, standards, spec, review_summary, fix_result):
    return dedent(
        """
        Branch: `{branch}` (`{base_ref}` -> `{final_sha}`)

        ## Implementation

        {summary}

        ### Commits

        {commits}

        **Tests run:** {tests_run}

        ## Standards

        {standards_report}

        ## Spec

        {spec_report}

        Summary: {review_summary}

        ## Fixes Applied

        {fixes_section}

        ## Workflow Usage

        {usage}
        """
    ).strip().format(
        branch=branch,
        base_ref=base_ref,
        final_sha=final_sha,
        summary=impl["summary"],
        commits=_format_bullets(impl["commits"]),
        tests_run=impl.get("tests_run") or "(not reported)",
        standards_report=standards["report"],
        spec_report=spec["report"],
        review_summary=review_summary,
        fixes_section=_format_fixes(fix_result),
        usage=_format_usage(),
    )


def _format_no_commits_report(branch, base_ref, impl):
    return dedent(
        """
        Branch: `{branch}` (`{base_ref}` -> `{head_sha}`)

        ## Implementation

        {summary}

        No commits produced in Implement phase; Review and Fix phases skipped.

        ## Workflow Usage

        {usage}
        """
    ).strip().format(
        branch=branch,
        base_ref=base_ref,
        head_sha=impl["head_sha"],
        summary=impl["summary"],
        usage=_format_usage(),
    )


async def run_pipeline():
    task = _require_arg("task")
    base_ref = _require_arg("base_ref")
    branch = _require_arg("branch")
    spec_source = _optional_arg("spec_source")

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
        print(_format_no_commits_report(branch, base_ref, impl))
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

    final_sha = impl["head_sha"]
    if fix_result:
        final_sha = fix_result["head_sha"]

    print(
        _format_report(
            branch=branch,
            base_ref=base_ref,
            final_sha=final_sha,
            impl=impl,
            standards=standards,
            spec=spec,
            review_summary=review_summary,
            fix_result=fix_result,
        )
    )


await run_pipeline()
