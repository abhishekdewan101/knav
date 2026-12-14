#!/usr/bin/env bash
set -euo pipefail

# Publish all 8 workspace crates to crates.io in topological dependency order.
# Already-published versions are skipped automatically so this script is safe to
# re-run if crates.io rate-limits initial new-crate creation.
#
# Usage:
#   ./scripts/publish-crates.sh              # live publish (requires cargo login or CARGO_REGISTRY_TOKEN)
#   ./scripts/publish-crates.sh --dry-run    # verify packaging of every crate without uploading

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

DRY_RUN=false
if [[ "${1:-}" == "--dry-run" ]]; then
  DRY_RUN=true
fi

# Strict topological order matching the 8-crate DAG.
CRATES=(
  knav-project
  knav-android
  knav-binary
  knav-syntax
  knav-index
  knav-resolve
  knav-lsp
  knav
)

VERSION="$(awk -F'"' '/^version *= *"/ { print $2; exit }' Cargo.toml)"
if [[ -z "$VERSION" ]]; then
  echo "error: failed to read workspace version from Cargo.toml" >&2
  exit 1
fi

echo "Workspace version: $VERSION (dry-run: $DRY_RUN)"

if [[ "$DRY_RUN" == "true" ]]; then
  # `cargo publish --workspace --dry-run` validates the whole workspace DAG together
  # (including inter-crate path+version dependencies before they exist on crates.io).
  cargo publish --workspace --dry-run --allow-dirty
  exit 0
fi

is_published() {
  local crate="$1"
  local ver="$2"
  local code
  code="$(curl -s -o /dev/null -w "%{http_code}" -A "knav-release-script" \
    "https://crates.io/api/v1/crates/${crate}/${ver}")"
  [[ "$code" == "200" ]]
}

wait_until_indexed() {
  local crate="$1"
  local ver="$2"
  for _ in $(seq 1 30); do
    if is_published "$crate" "$ver"; then
      return 0
    fi
    sleep 5
  done
  echo "warning: timed out waiting for ${crate}@${ver} to appear on crates.io API" >&2
}

for crate in "${CRATES[@]}"; do
  if is_published "$crate" "$VERSION"; then
    echo "=== Skipping ${crate} ${VERSION} (already published) ==="
    continue
  fi
  echo "=== Publishing ${crate} ${VERSION} ==="
  cargo publish -p "$crate" --locked
  wait_until_indexed "$crate" "$VERSION"
  # Give the sparse index CDN a brief moment to propagate before dependent crates build.
  sleep 10
done

echo "All crates published for version ${VERSION}!"
