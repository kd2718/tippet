## Git workflow

- Always create a feature branch off `main` before making changes, commit work to that branch, and open a pull request for review instead of committing directly to `main`.
- Always open a pull request early (as soon as a branch has an initial commit/push). Mark it as a draft (`--draft`) if the work is still in progress, unfinished, or otherwise not ready for review.
- When creating GitHub PRs with `gh pr create`, always write the PR body to a temp file (e.g., `/tmp/pr-body.md`) and pass `--body-file /tmp/pr-body.md`. Never use `$(cat <<'EOF'...)` command substitution.

## Verification

- Run `./scripts/check.sh` before committing or opening a PR (`cargo fmt --check`, `cargo clippy -D warnings` across all crates including `tippet-python`, `cargo test`, `maturin develop`, and `pytest`). Use `./scripts/check.sh --rust-only` for fast Rust-only iteration; always run full `./scripts/check.sh` before finishing.

## Code standards & review

- **Minimal public API:** Do not export public types or methods with zero production callers; keep internal helpers private.
- **Cohesion:** Place conversions and helpers on the data type they read rather than as free functions in a caller module.
- **No unnecessary duplication:** Extract shared internal helpers when non-trivial logic repeats within a change; do not leave copy-pasted blocks across branches, handlers, or tests when a small local helper makes the intent clearer.
- **Exhaustive state & honest naming:** Avoid impossible wildcard `_` fallbacks when types/matches can be tightened; name mutating or validating functions to reflect their side effects.
- **Domain & architecture alignment:** Use exact terminology from `GLOSSARY.md` and respect `docs/adr/` unless explicitly reopened.
- **Fresh-agent review:** When asked to review changes (or before finalizing non-trivial work), review `git diff --merge-base main` (plus untracked files) in a fresh subagent along two separate axes — **Standards** (the rules above plus Fowler code smells, skipping what `./scripts/check.sh` already enforces) and **Spec** (missing requirements, wrong behavior, scope creep) — and report both axes separately without merging them. Scope findings strictly to lines added or modified in the diff and requirements in the ticket/spec; do not hunt for or report pre-existing issues in untouched code or unrelated modules (use `/improve-codebase-architecture` for codebase-wide reviews). Fix internal quality findings directly unless they change a public API, user-visible behavior, or an ADR decision.

## Agent skills

### Issue tracker

Issues and specs are tracked in GitHub Issues (`kd2718/tippet`) via the `gh` CLI. See `docs/agents/issue-tracker.md`.

### Triage labels

Default five-role vocabulary (`needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`). See `docs/agents/triage-labels.md`.

### Domain docs

Single-context layout (`GLOSSARY.md` and `docs/adr/` at the repo root). See `docs/agents/domain.md`.
