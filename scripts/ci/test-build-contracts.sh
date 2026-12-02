#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
bin="$(mktemp /tmp/rustos-build-contracts.XXXXXX)"
trap 'rm -f "$bin"' EXIT
rustc --edition=2021 --test tests/host/build_contracts.rs -o "$bin"
"$bin" --test-threads=1
if [[ -n "${RUSTOS_EFI_IMAGE:-}" ]]; then
  "$bin" --ignored --test-threads=1
fi
