#!/usr/bin/env bash
set -euo pipefail

# Benchmark knav across a diverse real-world Android / Kotlin / Compose / KMP corpus:
#   - android/nowinandroid   (Compose + Hilt + Modularized Android app)
#   - slackhq/circuit        (Compose + KMP Presenter/UI framework)
#   - ZacSweers/metro        (Kotlin DI + compiler/Gradle plugin + KMP)
#   - ZacSweers/CatchUp      (Production Android app built on Circuit + Metro + Compose)
#   - coil-kt/coil           (KMP + Android + Compose image loader)
#   - square/okhttp          (Large Kotlin + Java interop multi-module library)
#   - cashapp/sqldelight     (KMP compiler plugin + SQL codegen)
#   - detekt/detekt         (Large multi-module Kotlin static analysis)
#   - arrow-kt/arrow        (Heavy generics / functional Kotlin)
#   - duckduckgo/Android    (Large production Android app, heavy XML resources)
#   - thunderbird/thunderbird-android (Multi-module mail app, huge XML resources)
#   - TeamNewPipe/NewPipe   (Java/Kotlin interop media app)
#
# Usage:
#   ./scripts/bench-corpus.sh              # Build release & benchmark all 12 repos
#   ./scripts/bench-corpus.sh circuit coil # Benchmark specific repos only

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

echo "=== Building release binary ==="
cargo build --release
KNAV="$ROOT_DIR/target/release/knav"
CORPUS_DIR="$ROOT_DIR/.bench/corpus"
mkdir -p "$CORPUS_DIR"

ALL_REPOS=(nowinandroid circuit metro catchup coil okhttp sqldelight detekt arrow duckduckgo thunderbird newpipe)
if [ "$#" -gt 0 ]; then
  TARGETS=("$@")
else
  TARGETS=("${ALL_REPOS[@]}")
fi

repo_url() {
  case "$1" in
    nowinandroid) echo "https://github.com/android/nowinandroid.git" ;;
    circuit)      echo "https://github.com/slackhq/circuit.git" ;;
    metro)        echo "https://github.com/ZacSweers/metro.git" ;;
    catchup)      echo "https://github.com/ZacSweers/CatchUp.git" ;;
    coil)         echo "https://github.com/coil-kt/coil.git" ;;
    okhttp)       echo "https://github.com/square/okhttp.git" ;;
    sqldelight)   echo "https://github.com/cashapp/sqldelight.git" ;;
    detekt)       echo "https://github.com/detekt/detekt.git" ;;
    arrow)        echo "https://github.com/arrow-kt/arrow.git" ;;
    duckduckgo)   echo "https://github.com/duckduckgo/Android.git" ;;
    thunderbird)  echo "https://github.com/thunderbird/thunderbird-android.git" ;;
    newpipe)      echo "https://github.com/TeamNewPipe/NewPipe.git" ;;
    *) echo "Unknown corpus repo: $1 (expected one of: ${ALL_REPOS[*]})" >&2; return 1 ;;
  esac
}

repo_dir() {
  if [ "$1" = "nowinandroid" ]; then
    echo "$ROOT_DIR/.bench/nowinandroid"
  else
    echo "$CORPUS_DIR/$1"
  fi
}

repo_gate() {
  if [ "$1" = "nowinandroid" ]; then
    echo "$ROOT_DIR/benchmarks/nowinandroid_gate.json"
  else
    echo "$ROOT_DIR/benchmarks/corpus/$1_gate.json"
  fi
}

# Ground-truth positions and recorded baselines are only valid for the pinned
# revisions in benchmarks/corpus.lock.json. Check out the pin before benchmarking.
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

for name in "${TARGETS[@]}"; do
  url="$(repo_url "$name")"
  dir="$(repo_dir "$name")"
  gate="$(repo_gate "$name")"

  echo ""
  echo "============================================================"
  echo "=== Corpus: $name ($url) ==="
  if [ ! -d "$dir/.git" ]; then
    echo "Cloning $url into $dir..."
    git clone --depth 1 "$url" "$dir"
  fi
  pin_repo "$name" "$dir"
  if [ -f "$ROOT_DIR/benchmarks/baseline/$name.json" ]; then
    "$KNAV" bench "$dir" --queries 250 --gate "$gate" \
      --ratchet "$ROOT_DIR/benchmarks/baseline/$name.json" \
      --targets "$ROOT_DIR/benchmarks/targets.json" \
      --allow-machine-mismatch
  else
    "$KNAV" bench "$dir" --queries 250 --gate "$gate"
  fi
done

echo ""
echo "ALL REAL-WORLD CORPUS GATES PASSED (${#TARGETS[@]} repos)!"
