#!/usr/bin/env bash
# Shared corpus pinning helper (#542 / #544).
#
# Ground-truth line numbers, gates and recorded baselines are only valid for the exact
# revisions recorded in benchmarks/corpus.lock.json, so every script that verifies or
# records them must check out that revision first - and must fail loudly when it cannot
# (#544: a swallowed `fetch` error used to fall back to a stale FETCH_HEAD and silently
# verify a different revision).
#
# Sourced by bench-corpus.sh, run-regression.sh and record-baselines.sh. The caller must
# define ROOT_DIR (the repository root) and run under `set -euo pipefail`.

# pinned_revision <name>: print the pinned sha from benchmarks/corpus.lock.json ("" if none).
pinned_revision() {
  local name="$1"
  python3 - "$ROOT_DIR/benchmarks/corpus.lock.json" "$name" <<'PY'
import json,sys
path,name=sys.argv[1],sys.argv[2]
try:
    with open(path, encoding="utf-8") as fh:
        d=json.load(fh)
except FileNotFoundError:
    print("")
    sys.exit(0)
except Exception as exc:
    print(f"[error] cannot read corpus lock {path}: {exc}", file=sys.stderr)
    sys.exit(2)
repos=d.get("repos")
if not isinstance(repos, dict):
    print(f"[error] corpus lock {path} has no repos object", file=sys.stderr)
    sys.exit(2)
print(repos.get(name,""))
PY
}

# pin_repo <name> <git-dir>: check out the pinned revision of <name>, or fail loudly.
#
# - No pin recorded: warn and leave the checkout alone (new repo onboarding).
# - Already at the pin: no fetch, no checkout.
# - Otherwise: fetch only when the pinned commit is not available locally, check it out,
#   then assert HEAD really is the pin. Returns non-zero on any failure; callers run
#   under `set -e`, so that aborts the script instead of benchmarking the wrong tree.
pin_repo() {
  local name="$1" dir="$2"
  local want have
  want=$(pinned_revision "$name")
  if [ -z "$want" ]; then
    echo "[warn] no pin recorded for $name; using whatever is checked out"
    return 0
  fi
  have=$(git -C "$dir" rev-parse HEAD 2>/dev/null || true)
  if [ "$have" = "$want" ]; then
    return 0
  fi
  echo "Pinning $name to $want (was ${have:-none})..."
  # Fetch only when the pinned commit is not already present: an offline run against a
  # full clone can still pin correctly, but a missing commit must never be guessed.
  if ! git -C "$dir" rev-parse --verify --quiet "${want}^{commit}" >/dev/null; then
    if ! git -C "$dir" fetch --depth 1 origin "$want" >/dev/null 2>&1; then
      echo "[error] cannot fetch pinned revision $want for $name." >&2
      echo "        Network unavailable or the sha is not on origin; refusing to" >&2
      echo "        verify/benchmark whatever happens to be checked out in $dir." >&2
      return 1
    fi
  fi
  git -C "$dir" checkout -q "$want" 2>/dev/null \
    || git -C "$dir" checkout -q FETCH_HEAD 2>/dev/null \
    || true
  have=$(git -C "$dir" rev-parse HEAD 2>/dev/null || true)
  if [ "$have" != "$want" ]; then
    echo "[error] $name is at ${have:-none} after pinning, expected $want." >&2
    echo "        Refusing to verify/benchmark a different revision." >&2
    return 1
  fi
}
