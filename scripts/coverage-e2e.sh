#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

export CARGO_INCREMENTAL=0

cargo llvm-cov clean --workspace
cargo llvm-cov --no-report --workspace --all-features \
  --test e2e_portable --test e2e_unix --locked "$@"

cov_dir="${CARGO_TARGET_DIR:-target}/llvm-cov-target"
runner_count=0
child_count=0
while IFS= read -r -d '' profraw; do
  case "${profraw}" in
    *-child-*.profraw)
      child_count=$((child_count + 1))
      ;;
    *)
      rm -f "${profraw}"
      runner_count=$((runner_count + 1))
      ;;
  esac
done < <(find "${cov_dir}" -maxdepth 1 -type f -name '*.profraw' -print0)

# Remove instrumented test-runner binaries so llvm-cov evaluates strictly the
# final latte-code executable against child-only profiles.
find "${cov_dir}/debug/deps" -maxdepth 1 -type f \
  \( -name 'e2e_portable-*' -o -name 'e2e_unix-*' \) -delete

echo "Final-binary E2E profile isolation: retained ${child_count} latte-code child profiles, excluded ${runner_count} test-runner profiles."
if [[ "${child_count}" -eq 0 ]]; then
  echo "error: no latte-code child coverage profiles were collected" >&2
  exit 1
fi

cargo llvm-cov report --fail-under-lines 90
