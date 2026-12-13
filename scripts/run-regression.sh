#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

echo "=== [1/5] Running unit & E2E LSP tests ==="
cargo test --workspace

echo ""
echo "=== [2/5] Building release binary ==="
cargo build --release
KNAV="$ROOT_DIR/target/release/knav"

echo ""
echo "=== [3/5] Verifying NowInAndroid ground-truth navigation & performance gate ==="
NIA_DIR="$ROOT_DIR/.bench/nowinandroid"
if [ ! -d "$NIA_DIR/.git" ]; then
  echo "Cloning android/nowinandroid into $NIA_DIR..."
  mkdir -p "$ROOT_DIR/.bench"
  git clone --depth 1 https://github.com/android/nowinandroid.git "$NIA_DIR"
fi
# The ground-truth line numbers and the recorded baseline are only valid at the pinned
# revision: never verify whatever floating HEAD the clone happens to be on.
pin_repo() {
  local name="$1" dir="$2"
  local want
  want=$(python3 - "$ROOT_DIR/benchmarks/corpus.lock.json" "$name" <<'PY'
import json,sys
try:
    d=json.load(open(sys.argv[1]))
    print(d.get("repos",{}).get(sys.argv[2],""))
except Exception:
    print("")
PY
)
  if [ -z "$want" ]; then
    echo "[warn] no pin recorded for $name; using whatever is checked out"
    return 0
  fi
  local have
  have=$(git -C "$dir" rev-parse HEAD 2>/dev/null || true)
  if [ "$have" != "$want" ]; then
    echo "Pinning $name to $want (was ${have:-none})..."
    git -C "$dir" fetch --depth 1 origin "$want" >/dev/null 2>&1 || true
    git -C "$dir" checkout -q "$want" 2>/dev/null || git -C "$dir" checkout -q FETCH_HEAD
  fi
}
pin_repo nowinandroid "$NIA_DIR"
"$KNAV" verify "$NIA_DIR" "$ROOT_DIR/benchmarks/nowinandroid_ground_truth.json"
if [ -f "$ROOT_DIR/benchmarks/baseline/nowinandroid.json" ]; then
  "$KNAV" bench "$NIA_DIR" --queries 250 --gate "$ROOT_DIR/benchmarks/nowinandroid_gate.json" \
    --ratchet "$ROOT_DIR/benchmarks/baseline/nowinandroid.json" \
    --perf-ratchet \
    --targets "$ROOT_DIR/benchmarks/targets.json"
else
  "$KNAV" bench "$NIA_DIR" --queries 250 --gate "$ROOT_DIR/benchmarks/nowinandroid_gate.json"
fi

echo ""
echo "=== [4/5] Generating 250-module Compose/Java/Android synthetic monorepo ==="
SYNTH_DIR="$ROOT_DIR/.bench/synth250"
"$KNAV" gen-synth "$SYNTH_DIR" --modules 250 --extra-files-per-module 6

echo ""
echo "=== [5/5] Verifying 250-module scale ground-truth & performance gate ==="
"$KNAV" verify "$SYNTH_DIR" "$SYNTH_DIR/ground_truth.json"
if [ -f "$ROOT_DIR/benchmarks/baseline/synth250.json" ]; then
  "$KNAV" bench "$SYNTH_DIR" --queries 250 --gate "$ROOT_DIR/benchmarks/synth250_gate.json" \
    --ratchet "$ROOT_DIR/benchmarks/baseline/synth250.json" \
    --perf-ratchet \
    --targets "$ROOT_DIR/benchmarks/targets.json"
else
  "$KNAV" bench "$SYNTH_DIR" --queries 250 --gate "$ROOT_DIR/benchmarks/synth250_gate.json"
fi

echo ""
echo "ALL REGRESSION CHECKS PASSED!"
