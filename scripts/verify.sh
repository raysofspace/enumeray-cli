#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

usage() {
  echo "Usage: scripts/verify.sh [plan --area] {full|rust|spec|examples|validate}" >&2
  echo "       scripts/verify.sh spec-freeze --base APPROVED_REF" >&2
  exit 2
}

if [[ $# -gt 0 && $1 == spec-freeze ]]; then
  [[ $# == 3 && $2 == --base && -n $3 ]] || usage
  exec python3 scripts/check-spec.py --spec-freeze-base "$3"
fi

plan=false
if [[ ${1:-} == plan ]]; then
  [[ $# == 3 && $2 == --area ]] || usage
  plan=true
  shift 2
fi
[[ $# == 1 ]] || usage
case "$1" in
  full) checks=(spec rust examples) ;;
  validate|spec) checks=(spec) ;;
  rust|examples) checks=("$1") ;;
  *) usage ;;
esac
for check in "${checks[@]}"; do
  echo "Checking $check"
  if $plan; then continue; fi
  case "$check" in
    spec)
      python3 scripts/check-spec.py
      python3 scripts/test-spec-freeze.py
      ;;
    examples) python3 scripts/check-examples.py ;;
    rust)
      cargo fmt --all -- --check
      cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
      cargo build --locked --workspace
      cargo test --locked --workspace --all-features
      ;;
  esac
done
