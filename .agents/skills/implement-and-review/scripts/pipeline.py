"""Diff-scoped implement -> fresh review -> auto-fix -> warm verify workflow.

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

FINDING_PROPERTIES = {
    "id": {"type": "string"},
    "title": {"type": "string"},
    "file": {"type": "string"},
    "start_line": {"type": "integer"},
    "end_line": {"type": "integer"},
    "issue": {"type": "string"},
    "proposed_solution": {"type": "string"},
    "details": {"type": "string"},
}

FINDING_REQUIRED = [
    "id",
    "title",
    "file",
    "start_line",
    "issue",
    "proposed_solution",
    "details",
]

FINDING_SCHEMA = {
    "type": "object",
    "properties": {
        **FINDING_PROPERTIES,
        "tier": {"type": "string", "enum": ["auto_fix", "needs_review"]},
    },
    "required": [*FINDING_REQUIRED, "tier"],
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

FIX_SCHEMA = {
    "type": "object",
    "properties": {
        "head_sha": {"type": "string"},
        "commits": {"type": "array", "items": {"type": "string"}},
        "applied": {
            "type": "array",
            "items": {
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
            },
        },
        "deferred": {"type": "array", "items": FINDING_SCHEMA},
        "tests_run": {"type": "string"},
    },
    "required": ["head_sha", "commits", "applied", "deferred"],
}

VERIFY_SCHEMA = {
    "type": "object",
    "properties": {
        "verdict": {"type": "string", "enum": ["pass", "issues_found"]},
        "summary": {"type": "string"},
        "verified_fix_ids": {"type": "array", "items": {"type": "string"}},
        "remaining_findings": {
            "type": "array",
            "items": {
                "type": "object",
                "properties": FINDING_PROPERTIES,
                "required": FINDING_REQUIRED,
            },
        },
    },
    "required": ["verdict", "summary", "verified_fix_ids", "remaining_findings"],
}

SKIPPED_SPEC_REVIEW = {"finding_count": 0, "worst_issue": "none", "findings": [], "skipped": True}


def _require_arg(name):
    value = args.get(name)
    if not isinstance(value, str) or not value.strip():
        raise ValueError(f"Missing or blank required workflow arg: {name!r}")
    return value.strip()


def _short_sha(sha):
    return (sha or "").strip()[:7]


def _location_text(item):
    rel = (item.get("file") or "").strip()
    if not rel:
        return "(file not specified)"
    start, end = item.get("start_line") or 0, item.get("end_line") or 0
    if start > 0 and end > start:
        return f"{rel}:{start}-{end}"
    return f"{rel}:{start}" if start > 0 else rel


def _file_link(workspace_root, rel_path, start_line=0, end_line=0):
    raw = (rel_path or "").strip()
    if not raw:
        return ""
    abs_path = Path(workspace_root) / Path(raw)
    uri, name = abs_path.as_uri(), abs_path.name
    start, end = start_line or 0, end_line or 0
    if start > 0 and end > start:
        return f"[{name}:{start}-{end}]({uri}#L{start}-L{end})"
    return f"[{name}:{start}]({uri}#L{start})" if start > 0 else f"[{name}]({uri})"


def _format_bullets(items, include_solution=False):
    if not items:
        return "- (none)"
    lines = []
    for item in items:
        if include_solution:
            lines.append(
                f"- [{item['id']}] {item['title']} ({_location_text(item)})\n"
                f"  - Issue: {item['issue']}\n"
                f"  - Proposed solution: {item['proposed_solution']}"
            )
        elif "finding_id" in item:
            lines.append(f"- [{item['finding_id']}] {item['summary']} ({_location_text(item)})")
        else:
            lines.append(f"- [{item['id']}] {item['title']}")
    return "\n".join(lines)


def _format_usage():
    usage = tokens_used()
    return (
        f"Tokens — input: {usage.get('input_tokens', 0)}, "
        f"output: {usage.get('output_tokens', 0)}, "
        f"cache_read: {usage.get('cache_read_tokens', 0)}, "
        f"total: {usage.get('total_tokens', 0)}"
    )


def _implement_prompt(workspace_root, task, branch, base_ref, spec_source):
    spec_line = spec_source or "(none provided; check the ticket or repo docs)"
    return (
        f"Implement task on branch {branch}\n\n"
        f"- Working directory: `{workspace_root}`\n"
        f"- Task: {task}\n"
        f"- Branch: `{branch}`\n"
        f"- Base ref: `{base_ref}`\n"
        f"- Spec source: {spec_line}\n\n"
        f"1. Verify the current git branch is `{branch}` before editing.\n"
        f"2. Read `AGENTS.md`, `GLOSSARY.md` (if present), and relevant `docs/adr/` files. "
        f"If a GitHub issue is referenced, fetch it via `gh issue view` following `docs/agents/issue-tracker.md`.\n"
        f"3. Implement in vertical red->green TDD slices: write a failing behavioral test, make it pass, "
        f"then refactor to eliminate unnecessary duplication within your change. "
        f"Choose clean public seams autonomously without prompting.\n"
        f"4. Use `./scripts/check.sh --rust-only` for fast Rust iteration, and run full `./scripts/check.sh` "
        f"cleanly before committing.\n"
        f"5. Commit all changes to `{branch}` and call `finish` with `head_sha`, `commits` "
        f"(`git log {base_ref}..HEAD --oneline`), `summary`, `spec_pointer`, and `tests_run`."
    )


def _standards_standing_prompt(workspace_root):
    return (
        f"You are the **Standards** reviewer for this branch (working directory: `{workspace_root}`).\n"
        f"Read `AGENTS.md`, `GLOSSARY.md` (if present), and relevant `docs/adr/` files.\n\n"
        f"Rules:\n"
        f"- **Strict diff-only scope lock:** Report ONLY issues introduced or directly worsened by lines "
        f"added or modified in the target diff (or untracked files). Read surrounding lines only for context. "
        f"NEVER report pre-existing issues in untouched lines, untouched files, or unrelated modules.\n"
        f"- Skip anything `./scripts/check.sh` (`cargo fmt`, `cargo clippy -D warnings`, `cargo test`, "
        f"`pytest`) already enforces.\n"
        f"- Base findings on `AGENTS.md` (minimal public API, cohesion, no unnecessary duplication, "
        f"exhaustive state & honest naming, domain/ADR alignment) plus Fowler code smells.\n"
        f"- `tier: \"auto_fix\"` (default for internal quality): duplicated code or repeated logic introduced "
        f"in the diff (extract a shared internal helper), unused/over-broad `pub` exports with zero production "
        f"callers, cohesion moves, exhaustive matches / removing impossible `_` fallbacks / honest naming, "
        f"small local refactors, and missing edge-case tests. If fixing it does NOT change a public API/contract, "
        f"user-visible behavior, or an ADR decision, mark it `auto_fix`.\n"
        f"- `tier: \"needs_review\"` (strictly human decisions): public API or CLI/Python signature changes, "
        f"architectural trade-offs or reopening a `docs/adr/` decision, or high-risk structural refactors "
        f"with multiple valid designs."
    )


def _standards_turn_prompt(base_ref):
    return (
        f"Review Standards axis for `{base_ref}..HEAD`.\n"
        f"Inspect `git diff --merge-base {base_ref}`, `git ls-files --others --exclude-standard`, "
        f"and `git log {base_ref}..HEAD --oneline`.\n"
        f"Use IDs `STD-1`, `STD-2`, ..., workspace-relative `file`, 1-based `start_line`/`end_line` (`0` if file-level), "
        f"concise 1-sentence `issue` and `proposed_solution`, and 2-4 sentence `details`.\n"
        f"Call `finish` with `finding_count`, `worst_issue` (or `\"none\"`), and `findings`."
    )


def _spec_standing_prompt(workspace_root, effective_spec):
    return (
        f"You are the **Spec** reviewer for this branch (working directory: `{workspace_root}`).\n"
        f"Spec source: {effective_spec}\n"
        f"Resolve the spec up front (`gh issue view` per `docs/agents/issue-tracker.md` for an issue ref, "
        f"read the file for a path, or use inline text).\n\n"
        f"Rules:\n"
        f"- **Strict diff-only scope lock:** Report ONLY missing requirements, wrong behavior, or scope creep "
        f"relative to the ticket/spec and this branch's diff. Do NOT flag unrelated codebase issues.\n"
        f"- `tier: \"auto_fix\"`: small unambiguous bug, missing spec-required edge-case test, or minor behavior "
        f"mismatch with one clear fix.\n"
        f"- `tier: \"needs_review\"`: major missing feature, ambiguous spec requirement needing clarification, "
        f"public API/contract discrepancy, or scope-creep removal the user should approve."
    )


def _spec_turn_prompt(base_ref):
    return (
        f"Review Spec axis for `{base_ref}..HEAD`.\n"
        f"Inspect `git diff --merge-base {base_ref}`, `git ls-files --others --exclude-standard`, "
        f"and `git log {base_ref}..HEAD --oneline`.\n"
        f"Use IDs `SPEC-1`, `SPEC-2`, ..., workspace-relative `file`, 1-based `start_line`/`end_line` (`0` if file-level), "
        f"concise 1-sentence `issue` (quoting the spec line) and `proposed_solution`, and 2-4 sentence `details`.\n"
        f"Call `finish` with `finding_count`, `worst_issue` (or `\"none\"`), and `findings`."
    )


def _fix_prompt(workspace_root, branch, base_ref, auto_fix_findings, held_back_findings):
    return (
        f"Apply auto-fix review findings on branch {branch}\n\n"
        f"- Working directory: `{workspace_root}`\n"
        f"- Branch: `{branch}`\n"
        f"- Base ref: `{base_ref}`\n\n"
        f"## Auto-Fix Findings (Apply All)\n{_format_bullets(auto_fix_findings, include_solution=True)}\n\n"
        f"## Held Back for Human Review (Do Not Touch)\n{_format_bullets(held_back_findings)}\n\n"
        f"1. Verify the current git branch is `{branch}` before editing.\n"
        f"2. Follow `AGENTS.md` and apply ALL `auto_fix` findings above (including deduplication, "
        f"internal helper extraction, visibility tightening, cohesion moves, and edge-case tests).\n"
        f"3. Defer an item in `deferred` (with `tier: \"needs_review\"`, `proposed_solution`, and `details`) "
        f"ONLY if inspecting the code reveals it requires a public API change, ADR trade-off, or ambiguous spec choice.\n"
        f"4. Leave held-back findings untouched.\n"
        f"5. Run full `./scripts/check.sh` cleanly before committing fixes on `{branch}`.\n"
        f"6. Call `finish` with `head_sha`, `commits` (new fix commits only), `applied` (accurate post-fix lines "
        f"and short `commit` SHA), `deferred`, and `tests_run`."
    )


def _verify_turn_prompt(axis_label, impl_head, applied_fixes, held_back_findings):
    id_prefix = "VER-SPEC" if axis_label == "Spec" else "VER-STD"
    return (
        f"Warm-verify your {axis_label} fixes in `{impl_head}..HEAD`.\n\n"
        f"## Applied Fixes to Check\n{_format_bullets(applied_fixes)}\n\n"
        f"## Intentionally Held Back (Do Not Re-Report)\n{_format_bullets(held_back_findings)}\n\n"
        f"Inspect ONLY `git diff {impl_head}..HEAD`. Confirm the applied fixes resolved their issues "
        f"and introduced no new {axis_label.lower()} problems. Do NOT re-report held-back items and "
        f"do NOT hunt for issues outside the fix diff.\n"
        f"Call `finish` with `verdict` (`\"pass\"` or `\"issues_found\"`), 1-2 sentence `summary`, "
        f"`verified_fix_ids`, and `remaining_findings` (IDs `{id_prefix}-1`, ...)."
    )


def _finding_axis(finding_id, axis_by_id):
    return axis_by_id.get(finding_id) or ("spec" if (finding_id or "").startswith("SPEC-") else "standards")


def _format_decision_group(heading, findings, workspace_root):
    lines = [f"### {heading}", ""]
    for item in findings:
        link = _file_link(workspace_root, item.get("file"), item.get("start_line"), item.get("end_line"))
        lines.append(f"- **[{item['id']}] {item['title']}**{f' ({link})' if link else ''}")
        lines.append(f"  - **Issue:** {item['issue']}")
        lines.append(f"  - **Proposed solution:** {item['proposed_solution']}")
        details = (item.get("details") or "").strip()
        if details:
            lines.extend(["  <details>", "  <summary>Details</summary>", ""])
            lines.extend(f"  {line}" if line.strip() else "" for line in details.splitlines())
            lines.extend(["", "  </details>"])
    return "\n".join(lines)


def _render_axis_sections(std_items, spec_items, workspace_root):
    parts = []
    if std_items:
        parts.append(_format_decision_group("Standards", std_items, workspace_root))
    if spec_items:
        parts.append(_format_decision_group("Spec", spec_items, workspace_root))
    return "\n\n".join(parts)


def _render_header(task, branch, base_ref, final_sha, summary, checks, verify_status):
    return [
        f"# Review Summary: {task}",
        "",
        f"- **Branch:** `{branch}` (`{_short_sha(base_ref)}` → `{_short_sha(final_sha)}`)",
        f"- **Implemented:** {summary}",
        f"- **Checks:** {checks}",
        f"- **Verification:** {verify_status}",
    ]


def _render_artifact(
    task, branch, base_ref, final_sha, impl, spec_skipped, std_review, spec_review,
    fix_result, auto_fix_count, verify_status, ver_std, ver_spec, workspace_root,
):
    checks = (fix_result or {}).get("tests_run") or impl.get("tests_run") or "(not reported)"
    lines = _render_header(task, branch, base_ref, final_sha, impl["summary"], checks, verify_status) + [
        "",
        "## Needs Your Decision",
        "",
        _render_axis_sections(std_review, spec_review, workspace_root) or "None — ready to review/merge.",
    ]
    if spec_skipped:
        lines.extend(["", "_Spec review skipped — no spec available._"])
    if ver_std or ver_spec:
        lines.extend(["", "## Verification Findings", "", _render_axis_sections(ver_std, ver_spec, workspace_root)])
    lines.extend(["", "## Auto-Fixed", ""])
    applied = (fix_result or {}).get("applied") or []
    if auto_fix_count == 0:
        lines.append("Skipped — no auto-fixes needed.")
    elif applied:
        for item in applied:
            link = _file_link(workspace_root, item.get("file"), item.get("start_line"), item.get("end_line"))
            sha = _short_sha(item.get("commit"))
            tail = " ".join(part for part in (link, f"(`{sha}`)" if sha else "") if part)
            lines.append(f"- **[{item['finding_id']}]** {item['summary']}{f' — {tail}' if tail else ''}")
    else:
        lines.append("None.")
    return "\n".join(lines)


async def _run_phases():
    task = _require_arg("task")
    base_ref = _require_arg("base_ref")
    branch = _require_arg("branch")
    spec_source = (args.get("spec_source") or "").strip()
    workspace_root = str(Path((args.get("workdir") or "").strip() or os.getcwd()).resolve())

    phase("Implement")
    impl = await agent(
        _implement_prompt(workspace_root, task, branch, base_ref, spec_source),
        schema=IMPLEMENT_SCHEMA,
        role="Implementer",
        type_name="self",
        workspace="inherit",
    )

    impl_head = impl["head_sha"].strip()
    if not impl["commits"] or impl_head == base_ref:
        log("No commits produced in Implement phase; skipping Review, Auto-Fix, and Verification.")
        log(_format_usage())
        header = _render_header(
            task,
            branch,
            base_ref,
            impl_head,
            impl["summary"],
            impl.get("tests_run") or "(not reported)",
            "Skipped — no commits produced.",
        )
        print(
            "\n".join(header)
            + "\n\nNo commits produced in Implement phase; Review, Auto-Fix, and Verification were skipped."
        )
        return

    effective_spec = spec_source or (impl.get("spec_pointer") or "").strip()
    standards_reviewer = None
    spec_reviewer = None
    jobs = None
    try:
        phase("Code Review")
        standards_reviewer = agent(
            _standards_standing_prompt(workspace_root),
            role="Review: Standards",
            type_name="self",
            workspace="inherit",
        )
        if effective_spec:
            spec_reviewer = agent(
                _spec_standing_prompt(workspace_root, effective_spec),
                role="Review: Spec",
                type_name="self",
                workspace="inherit",
            )
            standards, spec = await parallel(
                [
                    (standards_reviewer, _standards_turn_prompt(base_ref)),
                    (spec_reviewer, _spec_turn_prompt(base_ref)),
                ],
                lambda job: job[0](job[1], REVIEW_SCHEMA),
            )
        else:
            standards = await standards_reviewer(_standards_turn_prompt(base_ref), REVIEW_SCHEMA)
            spec = SKIPPED_SPEC_REVIEW

        std_auto = [f for f in (standards.get("findings") or []) if f.get("tier") == "auto_fix"]
        std_review = [f for f in (standards.get("findings") or []) if f.get("tier") != "auto_fix"]
        spec_auto = [f for f in (spec.get("findings") or []) if f.get("tier") == "auto_fix"]
        spec_review = [f for f in (spec.get("findings") or []) if f.get("tier") != "auto_fix"]
        auto_fix_findings = std_auto + spec_auto
        axis_by_id = {
            **{f["id"]: "standards" for f in std_auto},
            **{f["id"]: "spec" for f in spec_auto},
        }

        log(
            f"Standards: {standards['finding_count']} ({len(std_auto)} auto-fix, {len(std_review)} needs review), "
            f"worst: {standards['worst_issue']} | "
            f"Spec: {spec['finding_count']} ({len(spec_auto)} auto-fix, {len(spec_review)} needs review), "
            f"worst: {spec['worst_issue']}"
        )

        fix_result = None
        if auto_fix_findings:
            phase("Auto-Fix")
            fix_result = await agent(
                _fix_prompt(workspace_root, branch, base_ref, auto_fix_findings, std_review + spec_review),
                schema=FIX_SCHEMA,
                role="Review Fixer",
                type_name="self",
                workspace="inherit",
            )
            for deferred in fix_result.get("deferred") or []:
                target = spec_review if _finding_axis(deferred.get("id"), axis_by_id) == "spec" else std_review
                target.append(deferred)
        else:
            log("No auto_fix findings; skipping Auto-Fix and Verify Fixes.")

        final_sha = impl_head
        ver_std, ver_spec = [], []
        verify_status = "Skipped — no auto-fixes applied."
        if fix_result and fix_result.get("commits") and fix_result["head_sha"].strip() != impl_head:
            final_sha = fix_result["head_sha"].strip()
            applied = fix_result.get("applied") or []
            applied_std = [a for a in applied if _finding_axis(a.get("finding_id"), axis_by_id) == "standards"]
            applied_spec = [a for a in applied if _finding_axis(a.get("finding_id"), axis_by_id) == "spec"]

            phase("Verify Fixes")
            jobs = [(standards_reviewer, "Standards", applied_std, std_review)]
            if spec_reviewer is not None and applied_spec:
                jobs.append((spec_reviewer, "Spec", applied_spec, spec_review))
            results = await parallel(
                jobs,
                lambda job: job[0](_verify_turn_prompt(job[1], impl_head, job[2], job[3]), VERIFY_SCHEMA),
            )
            summaries = []
            passed = True
            for (_, axis_label, _, _), res in zip(jobs, results):
                if res.get("verdict") != "pass":
                    passed = False
                summaries.append(f"{axis_label}: {res['summary']}")
                target = ver_spec if axis_label == "Spec" else ver_std
                target.extend(res.get("remaining_findings") or [])
            verify_status = f"{'Pass' if passed else 'Issues found'} — {' | '.join(summaries)}"
            log(f"Verify Fixes: {'pass' if passed else 'issues_found'} ({len(ver_std) + len(ver_spec)} remaining)")
        elif fix_result:
            if fix_result.get("deferred") and not fix_result.get("applied"):
                verify_status = "Skipped — all auto-fix findings were deferred."
            else:
                verify_status = "Skipped — no fix commits produced."

        log(_format_usage())
        print(
            _render_artifact(
                task, branch, base_ref, final_sha, impl, bool(spec.get("skipped")),
                std_review, spec_review, fix_result, len(auto_fix_findings),
                verify_status, ver_std, ver_spec, workspace_root,
            )
        )
    finally:
        if jobs is not None:
            jobs.clear()
            del jobs
        if standards_reviewer is not None:
            del standards_reviewer
        if spec_reviewer is not None:
            del spec_reviewer


try:
    await with_budget(_run_phases, max_agents=4, max_seconds=2400)
except BudgetExceeded:
    log(_format_usage())
    raise
