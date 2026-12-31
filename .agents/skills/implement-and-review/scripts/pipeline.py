"""Fresh-context implement -> tiered review -> minor fix -> verification workflow.

Invoked via Antigravity's `run_workflow` tool from
`.agents/skills/implement-and-review/SKILL.md`.
"""

import os
from pathlib import Path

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

FINDING_SCHEMA = {
    "type": "object",
    "properties": {
        "id": {"type": "string"},
        "tier": {"type": "string", "enum": ["auto_fix", "needs_review"]},
        "title": {"type": "string"},
        "file": {"type": "string"},
        "start_line": {"type": "integer"},
        "end_line": {"type": "integer"},
        "issue": {"type": "string"},
        "proposed_solution": {"type": "string"},
        "details": {"type": "string"},
    },
    "required": [
        "id",
        "tier",
        "title",
        "file",
        "start_line",
        "issue",
        "proposed_solution",
        "details",
    ],
}

REVIEW_SCHEMA = {
    "type": "object",
    "properties": {
        "finding_count": {"type": "integer"},
        "worst_issue": {"type": "string"},
        "findings": {"type": "array", "items": FINDING_SCHEMA},
    },
    "required": ["finding_count", "worst_issue", "findings"],
}

SKIPPED_SPEC_REVIEW = {
    "finding_count": 0,
    "worst_issue": "none",
    "findings": [],
    "skipped": True,
}

APPLIED_FIX_SCHEMA = {
    "type": "object",
    "properties": {
        "finding_id": {"type": "string"},
        "summary": {"type": "string"},
        "file": {"type": "string"},
        "start_line": {"type": "integer"},
        "end_line": {"type": "integer"},
        "commit": {"type": "string"},
    },
    "required": ["finding_id", "summary", "file", "start_line", "commit"],
}

FIX_SCHEMA = {
    "type": "object",
    "properties": {
        "head_sha": {"type": "string"},
        "commits": {"type": "array", "items": {"type": "string"}},
        "applied": {"type": "array", "items": APPLIED_FIX_SCHEMA},
        "deferred": {"type": "array", "items": FINDING_SCHEMA},
        "tests_run": {"type": "string"},
    },
    "required": ["head_sha", "commits", "applied", "deferred"],
}

VERIFY_FINDING_SCHEMA = {
    "type": "object",
    "properties": {
        "id": {"type": "string"},
        "axis": {"type": "string", "enum": ["standards", "spec"]},
        "title": {"type": "string"},
        "file": {"type": "string"},
        "start_line": {"type": "integer"},
        "end_line": {"type": "integer"},
        "issue": {"type": "string"},
        "proposed_solution": {"type": "string"},
        "details": {"type": "string"},
    },
    "required": [
        "id",
        "axis",
        "title",
        "file",
        "start_line",
        "issue",
        "proposed_solution",
        "details",
    ],
}

VERIFY_SCHEMA = {
    "type": "object",
    "properties": {
        "verdict": {"type": "string", "enum": ["pass", "issues_found"]},
        "summary": {"type": "string"},
        "verified_fix_ids": {"type": "array", "items": {"type": "string"}},
        "remaining_findings": {"type": "array", "items": VERIFY_FINDING_SCHEMA},
    },
    "required": ["verdict", "summary", "verified_fix_ids", "remaining_findings"],
}


def _require_arg(name):
    value = args.get(name)
    if not isinstance(value, str) or not value.strip():
        raise ValueError(f"Missing or blank required workflow arg: {name!r}")
    return value.strip()


def _short_sha(sha):
    return (sha or "").strip()[:7]


def _split_by_tier(findings):
    auto_fix = []
    needs_review = []
    for finding in findings:
        # Treat anything not explicitly marked auto_fix as needing human review.
        if finding.get("tier") == "auto_fix":
            auto_fix.append(finding)
        else:
            needs_review.append(finding)
    return auto_fix, needs_review


def _format_file_link(workspace_root, rel_path, start_line=0, end_line=0):
    raw = (rel_path or "").strip()
    if not raw:
        return ""
    candidate = Path(raw)
    abs_path = candidate if candidate.is_absolute() else Path(workspace_root) / raw.lstrip("./")
    uri = abs_path.as_uri()
    name = abs_path.name
    start = start_line or 0
    end = end_line or 0
    if start > 0 and end > start:
        return f"[{name}:{start}-{end}]({uri}#L{start}-L{end})"
    if start > 0:
        return f"[{name}:{start}]({uri}#L{start})"
    return f"[{name}]({uri})"


def _format_location_plain(finding):
    rel_path = (finding.get("file") or "").strip()
    if not rel_path:
        return "(file not specified)"
    start = finding.get("start_line") or 0
    end = finding.get("end_line") or 0
    if start > 0 and end > start:
        return f"{rel_path}:{start}-{end}"
    if start > 0:
        return f"{rel_path}:{start}"
    return rel_path


def _format_findings_for_prompt(findings):
    if not findings:
        return "- (none)"
    lines = []
    for finding in findings:
        loc = _format_location_plain(finding)
        lines.append(
            f"- [{finding['id']}] {finding['title']} ({loc})\n"
            f"  - Issue: {finding['issue']}\n"
            f"  - Proposed solution: {finding['proposed_solution']}"
        )
    return "\n".join(lines)


def _format_decision_group(heading, findings, workspace_root):
    lines = [f"### {heading}", ""]
    for finding in findings:
        link = _format_file_link(
            workspace_root,
            finding.get("file"),
            finding.get("start_line"),
            finding.get("end_line"),
        )
        link_suffix = f" ({link})" if link else ""
        lines.append(f"- **[{finding['id']}] {finding['title']}**{link_suffix}")
        lines.append(f"  - **Issue:** {finding['issue']}")
        lines.append(f"  - **Proposed solution:** {finding['proposed_solution']}")
        details = (finding.get("details") or "").strip()
        if details:
            lines.append("  <details>")
            lines.append("  <summary>Details</summary>")
            lines.append("")
            for detail_line in details.splitlines():
                indented = f"  {detail_line}" if detail_line.strip() else ""
                lines.append(indented)
            lines.append("")
            lines.append("  </details>")
    return "\n".join(lines)


def _format_applied_fixes(applied, workspace_root):
    if not applied:
        return "None."
    lines = []
    for item in applied:
        link = _format_file_link(
            workspace_root,
            item.get("file"),
            item.get("start_line"),
            item.get("end_line"),
        )
        commit = _short_sha(item.get("commit"))
        tail_parts = []
        if link:
            tail_parts.append(link)
        if commit:
            tail_parts.append(f"(`{commit}`)")
        tail = " ".join(tail_parts)
        tail_suffix = f" — {tail}" if tail else ""
        lines.append(f"- **[{item['finding_id']}]** {item['summary']}{tail_suffix}")
    return "\n".join(lines)


def _format_usage():
    usage = tokens_used()
    return (
        f"Tokens — input: {usage.get('input_tokens', 0)}, "
        f"output: {usage.get('output_tokens', 0)}, "
        f"cache_read: {usage.get('cache_read_tokens', 0)}, "
        f"total: {usage.get('total_tokens', 0)}"
    )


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
        f"Code review, minor fixes, and independent verification run in separate fresh phases after this one ends."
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
        f"4. Classify every finding in `findings` using IDs `STD-1`, `STD-2`, ...:\n"
        f"   - `tier: \"auto_fix\"`: clear, low-risk documented-standard violation or tiny obvious "
        f"cleanup with one unambiguous fix.\n"
        f"   - `tier: \"needs_review\"`: Fowler smell judgement call, structural/design refactor, "
        f"or trade-off the user should decide on.\n"
        f"   - `file`: workspace-relative path.\n"
        f"   - `start_line` / `end_line`: 1-based line numbers (`0` if file-level).\n"
        f"   - `issue`: 1 concise sentence citing the standard rule or smell name.\n"
        f"   - `proposed_solution`: 1 concise sentence concrete fix.\n"
        f"   - `details`: 2-4 concise sentences explaining why it is a problem (bug/maintenance risk "
        f"or violated invariant) and why it is worth changing (what improves vs. leaving it as-is).\n"
        f"5. Call `finish` with `finding_count`, `worst_issue` (or `\"none\"`), and `findings`."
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
        f"4. Classify every finding in `findings` using IDs `SPEC-1`, `SPEC-2`, ...:\n"
        f"   - `tier: \"auto_fix\"`: small, unambiguous missing detail, clear bug, or low-risk spec "
        f"mismatch with one obvious fix.\n"
        f"   - `tier: \"needs_review\"`: major missing behavior, ambiguous spec interpretation, "
        f"API/contract change, or scope-creep removal the user should decide on.\n"
        f"   - `file`: workspace-relative path.\n"
        f"   - `start_line` / `end_line`: 1-based line numbers (`0` if file-level).\n"
        f"   - `issue`: 1 concise sentence quoting the spec line.\n"
        f"   - `proposed_solution`: 1 concise sentence concrete fix.\n"
        f"   - `details`: 2-4 concise sentences explaining why it is a problem (bug/maintenance risk "
        f"or violated invariant) and why it is worth changing (what improves vs. leaving it as-is).\n"
        f"5. Call `finish` with `finding_count`, `worst_issue` (or `\"none\"`), and `findings`."
    )


def _fix_prompt(branch, base_ref, effective_spec, auto_fix_findings, held_back_findings):
    spec_line = effective_spec if effective_spec else "(no spec available)"
    held_back_lines = []
    for item in held_back_findings:
        held_back_lines.append(f"- [{item['id']}] {item['title']}")
    held_back_block = "\n".join(held_back_lines) if held_back_lines else "- (none)"
    return (
        f"Apply minor auto-fix review findings on branch {branch}\n\n"
        f"## Context\n"
        f"- Branch: `{branch}`\n"
        f"- Base ref: `{base_ref}`\n"
        f"- Spec source: {spec_line}\n\n"
        f"## Auto-Fix Findings (Apply Only These)\n"
        f"{_format_findings_for_prompt(auto_fix_findings)}\n\n"
        f"## Held Back for Human Review (Do Not Touch)\n"
        f"{held_back_block}\n\n"
        f"## Instructions\n"
        f"1. Verify the current git branch is `{branch}` before making edits.\n"
        f"2. Apply ONLY the `auto_fix` findings listed above. If an item turns out non-trivial, "
        f"ambiguous, or risky once inspecting the code, do not force an edit — return it in "
        f"`deferred` with `tier: \"needs_review\"`, a clear `proposed_solution`, and `details` "
        f"explaining why it is a problem and why it was deferred for human judgement.\n"
        f"3. Leave all held-back findings untouched for the human.\n"
        f"4. Read `.agents/skills/tdd/SKILL.md` for any behavior changes. Run typechecking and the "
        f"full test suite before committing.\n"
        f"5. Commit all fixes on top of `{branch}`.\n"
        f"6. Call `finish` with:\n"
        f"   - `head_sha`: current `git rev-parse HEAD`\n"
        f"   - `commits`: oneline commit list of fix commits added in this phase\n"
        f"   - `applied`: list of applied fixes with accurate post-fix `file`, `start_line`, "
        f"`end_line`, and short `commit` SHA\n"
        f"   - `deferred`: list of any auto-fix items deferred to human review\n"
        f"   - `tests_run`: summary of typecheck and test commands executed and their outcome"
    )


def _verify_prompt(base_ref, impl_head, effective_spec, applied_fixes, held_back_findings):
    spec_line = effective_spec if effective_spec else "(no spec available)"
    applied_lines = []
    for item in applied_fixes:
        loc = _format_location_plain(item)
        applied_lines.append(f"- [{item['finding_id']}] {item['summary']} ({loc})")
    applied_block = "\n".join(applied_lines) if applied_lines else "- (none)"
    held_back_lines = []
    for item in held_back_findings:
        held_back_lines.append(f"- [{item['id']}] {item['title']}")
    held_back_block = "\n".join(held_back_lines) if held_back_lines else "- (none)"
    return (
        f"Independently verify post-fix diff for {base_ref}..HEAD\n\n"
        f"## Context\n"
        f"- Base ref: `{base_ref}`\n"
        f"- Pre-fix implementation head: `{impl_head}`\n"
        f"- Spec source: {spec_line}\n\n"
        f"## Applied Auto-Fixes to Verify\n"
        f"{applied_block}\n\n"
        f"## Intentionally Held Back for Human Review (Do Not Re-Report)\n"
        f"{held_back_block}\n\n"
        f"## Instructions\n"
        f"1. Read `.agents/skills/code-review/SKILL.md`.\n"
        f"2. Inspect the fix diff (`git diff {impl_head}..HEAD`), the full branch diff "
        f"(`git diff --merge-base {base_ref}`), untracked files "
        f"(`git ls-files --others --exclude-standard`), and commits (`git log {base_ref}..HEAD --oneline`). "
        f"If a spec source is provided, resolve it too.\n"
        f"3. Verify every applied auto-fix resolved its issue without introducing regressions, "
        f"standard breaches, or spec drift.\n"
        f"4. Do NOT re-report the intentionally held-back findings listed above unless a fix made one worse.\n"
        f"5. Call `finish` with:\n"
        f"   - `verdict`: `\"pass\"` if clean, or `\"issues_found\"` if any unresolved/new issues remain\n"
        f"   - `summary`: concise 1-2 sentence overall verification result\n"
        f"   - `verified_fix_ids`: IDs of applied fixes verified clean\n"
        f"   - `remaining_findings`: any unresolved or newly introduced issues using IDs `VER-1`, "
        f"`VER-2`, ..., tagged with `axis` (`\"standards\"` or `\"spec\"`), workspace-relative `file`, "
        f"1-based `start_line` / `end_line` (`0` if file-level), `issue`, `proposed_solution`, and "
        f"`details` (2-4 concise sentences explaining why it is a problem and why it is worth changing)"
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


def _render_artifact(
    task,
    branch,
    base_ref,
    final_sha,
    impl,
    spec_skipped,
    std_review,
    spec_review,
    fix_result,
    auto_fix_count,
    verify_status,
    verify_result,
    workspace_root,
):
    short_base = _short_sha(base_ref)
    short_final = _short_sha(final_sha)
    tests_summary = ""
    if fix_result and fix_result.get("tests_run"):
        tests_summary = fix_result["tests_run"]
    elif impl.get("tests_run"):
        tests_summary = impl["tests_run"]
    else:
        tests_summary = "(not reported)"

    lines = [
        f"# Review Summary: {task}",
        "",
        f"- **Branch:** `{branch}` (`{short_base}` → `{short_final}`)",
        f"- **Implemented:** {impl['summary']}",
        f"- **Tests:** {tests_summary}",
        f"- **Independent Verification:** {verify_status}",
        "",
        "## Needs Your Decision",
        "",
    ]

    if not std_review and not spec_review:
        lines.append("None — ready to review/merge.")
    else:
        if std_review:
            lines.append(_format_decision_group("Standards", std_review, workspace_root))
            if spec_review:
                lines.append("")
        if spec_review:
            lines.append(_format_decision_group("Spec", spec_review, workspace_root))
    if spec_skipped:
        lines.append("")
        lines.append("_Spec review skipped — no spec available._")

    remaining = verify_result.get("remaining_findings") if verify_result else []
    if remaining:
        ver_std = [item for item in remaining if item.get("axis") != "spec"]
        ver_spec = [item for item in remaining if item.get("axis") == "spec"]
        lines.extend(["", "## Independent Verification Findings", ""])
        if ver_std:
            lines.append(_format_decision_group("Standards", ver_std, workspace_root))
            if ver_spec:
                lines.append("")
        if ver_spec:
            lines.append(_format_decision_group("Spec", ver_spec, workspace_root))

    lines.extend(["", "## Auto-Fixed (Minor)", ""])
    if auto_fix_count == 0:
        lines.append("Skipped — no minor fixes needed.")
    elif fix_result:
        lines.append(_format_applied_fixes(fix_result.get("applied"), workspace_root))
    else:
        lines.append("None.")

    return "\n".join(lines)


async def run_pipeline():
    task = _require_arg("task")
    base_ref = _require_arg("base_ref")
    branch = _require_arg("branch")
    spec_source = (args.get("spec_source") or "").strip()
    workspace_root = str(WORKSPACES[0]) if WORKSPACES else os.getcwd()

    phase("Implement")
    impl = await agent(
        _implement_prompt(task, branch, base_ref, spec_source),
        schema=IMPLEMENT_SCHEMA,
        role="Implementer",
        type_name="self",
        workspace="inherit",
    )

    impl_head = impl["head_sha"].strip()
    # Skip review, fixing, and verification when implementation produced no commits.
    if not impl["commits"] or impl_head == base_ref:
        log("No commits produced in Implement phase; skipping Review, Fix, and Verification phases.")
        log(_format_usage())
        print(
            f"# Review Summary: {task}\n\n"
            f"- **Branch:** `{branch}` (`{_short_sha(base_ref)}` → `{_short_sha(impl_head)}`)\n"
            f"- **Implemented:** {impl['summary']}\n"
            f"- **Tests:** {impl.get('tests_run') or '(not reported)'}\n"
            f"- **Independent Verification:** Skipped — no commits produced.\n\n"
            f"No commits produced in Implement phase; Review, Fix, and Independent Verification were skipped."
        )
        return

    impl_spec = (impl.get("spec_pointer") or "").strip()
    effective_spec = spec_source or impl_spec

    standards, spec = await _run_code_review(base_ref, effective_spec)
    std_auto, std_review = _split_by_tier(standards.get("findings") or [])
    spec_auto, spec_review = _split_by_tier(spec.get("findings") or [])
    auto_fix_findings = std_auto + spec_auto
    held_back_findings = std_review + spec_review

    # Remember each auto-fix item's origin axis in case the fixer defers it back.
    axis_by_id = {}
    for item in std_auto:
        axis_by_id[item["id"]] = "standards"
    for item in spec_auto:
        axis_by_id[item["id"]] = "spec"

    log(
        f"Standards: {standards['finding_count']} finding(s) "
        f"({len(std_auto)} auto-fix, {len(std_review)} needs review), worst: {standards['worst_issue']} | "
        f"Spec: {spec['finding_count']} finding(s) "
        f"({len(spec_auto)} auto-fix, {len(spec_review)} needs review), worst: {spec['worst_issue']}"
    )

    fix_result = None
    # Only spawn the fixer when at least one low-risk auto_fix finding exists.
    if auto_fix_findings:
        phase("Fix Minor Findings")
        fix_result = await agent(
            _fix_prompt(branch, base_ref, effective_spec, auto_fix_findings, held_back_findings),
            schema=FIX_SCHEMA,
            role="Review Fixer",
            type_name="self",
            workspace="inherit",
        )
        for deferred in fix_result.get("deferred") or []:
            item_id = deferred.get("id") or ""
            axis = axis_by_id.get(item_id)
            if axis is None:
                axis = "spec" if item_id.startswith("SPEC-") else "standards"
            if axis == "spec":
                spec_review.append(deferred)
            else:
                std_review.append(deferred)
    else:
        log("No auto_fix findings; skipping Fix Minor Findings and Independent Verification.")

    verify_result = None
    final_sha = impl_head
    verify_status = "Skipped — no auto-fixes applied."

    # Independently verify only when Phase 3 actually added fix commits.
    if fix_result and fix_result.get("commits") and fix_result["head_sha"].strip() != impl_head:
        final_sha = fix_result["head_sha"].strip()
        phase("Independent Verification")
        verify_result = await agent(
            _verify_prompt(
                base_ref,
                impl_head,
                effective_spec,
                fix_result.get("applied") or [],
                std_review + spec_review,
            ),
            schema=VERIFY_SCHEMA,
            role="Independent Verifier",
            type_name="self",
            workspace="inherit",
        )
        verdict = verify_result.get("verdict")
        ver_label = "Pass" if verdict == "pass" else "Issues found"
        verify_status = f"{ver_label} — {verify_result['summary']}"
        log(
            f"Independent Verification: {verdict} "
            f"({len(verify_result.get('remaining_findings') or [])} remaining finding(s))"
        )
    elif fix_result:
        verify_status = "Skipped — all minor findings were deferred."

    log(_format_usage())
    print(
        _render_artifact(
            task=task,
            branch=branch,
            base_ref=base_ref,
            final_sha=final_sha,
            impl=impl,
            spec_skipped=bool(spec.get("skipped")),
            std_review=std_review,
            spec_review=spec_review,
            fix_result=fix_result,
            auto_fix_count=len(auto_fix_findings),
            verify_status=verify_status,
            verify_result=verify_result,
            workspace_root=workspace_root,
        )
    )


await run_pipeline()
