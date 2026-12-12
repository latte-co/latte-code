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
done < <(find "${cov_dir}" -type f -name '*.profraw' -print0)

# Remove instrumented test-runner binaries (whether Cargo places them under
# debug/deps/ or Cargo 1.98+ build-dir debug/build/*/out/) so llvm-cov evaluates
# strictly the final latte-code executable against child-only profiles.
if [[ -d "${cov_dir}/debug" ]]; then
  find "${cov_dir}/debug" -type f \
    \( -name 'e2e_portable-*' -o -name 'e2e_unix-*' \) \
    ! -name '*.d' ! -name '*.o' ! -name '*.rmeta' -delete
fi

echo "Final-binary E2E profile isolation: retained ${child_count} latte-code child profiles, excluded ${runner_count} test-runner profiles."
if [[ "${child_count}" -eq 0 ]]; then
  echo "error: no latte-code child coverage profiles were collected" >&2
  exit 1
fi

cargo llvm-cov report --fail-under-lines 90 --show-missing-lines
