#!/usr/bin/env bash
# Run the repo's lint checks: the same ones CI runs.
#
#   scripts/lint.sh         check only; exit non-zero if anything fails
#   scripts/lint.sh --fix   let cargo sort and cargo fmt rewrite files first
#
# Needs cargo, cargo-sort, cargo-deny, helm, hadolint and actionlint on PATH (the
# devcontainer installs them all; see .devcontainer/install-tools.sh).
set -uo pipefail

cd "$(git rev-parse --show-toplevel)"

fix=false
case "${1:-}" in
  --fix) fix=true ;;
  "") ;;
  *) echo "usage: $0 [--fix]" >&2; exit 2 ;;
esac

failed=()

run() {
  local name=$1; shift
  printf '\n==> %s\n' "$name"
  if ! command -v "$1" >/dev/null; then
    echo "$1 not found on PATH"
    failed+=("$name")
  elif ! "$@"; then
    failed+=("$name")
  fi
}

if $fix; then
  run "cargo sort" cargo sort
  run "cargo fmt" cargo fmt --all
else
  run "cargo sort" cargo sort --check
  run "cargo fmt" cargo fmt --all --check
fi
run "cargo clippy" cargo clippy --all-targets --locked -- -D warnings
run "cargo deny" cargo deny check advisories
run "helm lint" helm lint charts/callmemaybe

mapfile -t dockerfiles < <(git ls-files '*Dockerfile*')
if ((${#dockerfiles[@]})); then
  run "hadolint" hadolint "${dockerfiles[@]}"
fi

run "actionlint" actionlint

echo
if ((${#failed[@]})); then
  echo "FAILED: ${failed[*]}"
  exit 1
fi
echo "All checks passed."
