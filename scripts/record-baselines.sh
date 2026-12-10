#!/usr/bin/env bash
set -euo pipefail

# Record (or refresh) the benchmark baseline for every corpus repo.
# The baseline is the ratchet's memory: `knav bench --ratchet <baseline>` fails on any
# metric regression, and `--update` refuses to lower a number without --force.
#
# Usage:
#   ./scripts/record-baselines.sh              # all repos + synth250
#   ./scripts/record-baselines.sh circuit coil # a subset
#   ./scripts/record-baselines.sh --force      # allow lowering a baseline

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

FORCE=""
if [ "${1:-}" = "--force" ]; then
  FORCE="--force"
  shift
fi

cargo build --release
KNAV="$ROOT_DIR/target/release/knav"
BASE_DIR="$ROOT_DIR/benchmarks/baseline"
mkdir -p "$BASE_DIR"

ALL_REPOS=(nowinandroid synth250 circuit metro catchup coil okhttp sqldelight detekt arrow duckduckgo thunderbird newpipe)
if [ "$#" -gt 0 ]; then
  TARGETS=("$@")
else
  TARGETS=("${ALL_REPOS[@]}")
fi

repo_dir() {
  case "$1" in
    nowinandroid) echo "$ROOT_DIR/.bench/nowinandroid" ;;
    synth250)     echo "$ROOT_DIR/.bench/synth250" ;;
    *)            echo "$ROOT_DIR/.bench/corpus/$1" ;;
  esac
}

for name in "${TARGETS[@]}"; do
  dir="$(repo_dir "$name")"
  if [ ! -d "$dir" ]; then
    echo "[skip] $name: $dir not found (run bench-corpus.sh to clone, or gen-synth)"
    continue
  fi
  echo ""
  echo "=== Recording baseline: $name ==="
  "$KNAV" bench "$dir" --queries 250 \
    --ratchet "$BASE_DIR/$name.json" --update $FORCE
done

echo ""
echo "Baselines recorded in $BASE_DIR"
