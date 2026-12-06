#!/usr/bin/env bash
set -euo pipefail

# Benchmark knav across a diverse real-world Android / Kotlin / Compose / KMP corpus:
#   - android/nowinandroid   (Compose + Hilt + Modularized Android app)
#   - slackhq/circuit        (Compose + KMP Presenter/UI framework)
#   - ZacSweers/metro        (Kotlin DI + compiler/Gradle plugin + KMP)
#   - ZacSweers/CatchUp      (Production Android app built on Circuit + Metro + Compose)
#   - coil-kt/coil           (KMP + Android + Compose image loader)
#   - square/okhttp          (Large Kotlin + Java interop multi-module library)
#
# Usage:
#   ./scripts/bench-corpus.sh              # Build release & benchmark all 6 repos
#   ./scripts/bench-corpus.sh circuit coil # Benchmark specific repos only

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

echo "=== Building release binary ==="
cargo build --release
KNAV="$ROOT_DIR/target/release/knav"
CORPUS_DIR="$ROOT_DIR/.bench/corpus"
mkdir -p "$CORPUS_DIR"

ALL_REPOS=(nowinandroid circuit metro catchup coil okhttp)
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
  "$KNAV" bench "$dir" --queries 250 --gate "$gate"
done

echo ""
echo "ALL REAL-WORLD CORPUS GATES PASSED (${#TARGETS[@]} repos)!"
