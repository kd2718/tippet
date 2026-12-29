## Git workflow

- Always create a feature branch off `main` before making changes, commit work to that branch, and open a pull request for review instead of committing directly to `main`.
- Always open a pull request early (as soon as a branch has an initial commit/push). Mark it as a draft (`--draft`) if the work is still in progress, unfinished, or otherwise not ready for review.
- When creating GitHub PRs with `gh pr create`, always write the PR body to a temp file (e.g., `/tmp/pr-body.md`) and pass `--body-file /tmp/pr-body.md`. Never use `$(cat <<'EOF'...)` command substitution.

## Agent skills

### Issue tracker

Issues and specs are tracked in GitHub Issues (`kd2718/tippet`) via the `gh` CLI. See `docs/agents/issue-tracker.md`.

### Triage labels

Default five-role vocabulary (`needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`). See `docs/agents/triage-labels.md`.

### Domain docs

Single-context layout (`GLOSSARY.md` and `docs/adr/` at the repo root). See `docs/agents/domain.md`.
