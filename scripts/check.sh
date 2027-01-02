#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

RUST_ONLY=0
for arg in "$@"; do
    case "$arg" in
        --rust-only) RUST_ONLY=1 ;;
        -h|--help)
            echo "Usage: ./scripts/check.sh [--rust-only]"
            exit 0
            ;;
        *)
            echo "error: unknown option '$arg'" >&2
            echo "Usage: ./scripts/check.sh [--rust-only]" >&2
            exit 2
            ;;
    esac
done

find_venv() {
    if [[ -n "${VIRTUAL_ENV:-}" && -x "$VIRTUAL_ENV/bin/python" ]]; then
        printf '%s\n' "$VIRTUAL_ENV"
        return 0
    fi
    local dir="$ROOT_DIR"
    while true; do
        if [[ -x "$dir/.venv/bin/python" ]]; then
            printf '%s\n' "$dir/.venv"
            return 0
        fi
        local parent
        parent="$(dirname "$dir")"
        [[ "$parent" == "$dir" ]] && return 1
        dir="$parent"
    done
}

VENV_DIR="$(find_venv || true)"
if [[ -z "$VENV_DIR" ]]; then
    echo "error: could not locate .venv with python/maturin/pytest (run 'uv sync --group dev')" >&2
    exit 1
fi

echo "==> cargo fmt --all -- --check"
cargo fmt --all -- --check

echo "==> cargo clippy (workspace)"
cargo clippy --workspace --exclude tippet-python --all-targets -- -D warnings

echo "==> cargo clippy (tippet-python)"
PYO3_PYTHON="$VENV_DIR/bin/python" cargo clippy -p tippet-python --all-targets -- -D warnings

echo "==> cargo test (workspace)"
cargo test --workspace --exclude tippet-python

if [[ "$RUST_ONLY" -eq 0 ]]; then
    echo "==> maturin develop"
    VIRTUAL_ENV="$VENV_DIR" UV_CONFIG_FILE=/dev/null "$VENV_DIR/bin/maturin" develop

    echo "==> pytest"
    "$VENV_DIR/bin/pytest" tests/python
fi
