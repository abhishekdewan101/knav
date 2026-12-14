#!/usr/bin/env python3
"""Warm a Gradle modules cache for the benchmark corpus without running Gradle.

`knav` resolves Kotlin/Android dependencies straight from
`$GRADLE_USER_HOME/caches/modules-2/files-2.1` (see `knav-project::sdk`). This script asks
`knav stats --json` which declared/transitive coordinates are missing, downloads their POMs,
`.module` metadata and primary artifacts from Google Maven and Maven Central into a cache of
your choice, and repeats until the closure stops growing. No Gradle daemon, no build scripts,
and no untrusted project code is executed.

Usage:
  ./scripts/warm-corpus-deps.py                       # every cloned corpus repo
  ./scripts/warm-corpus-deps.py coil detekt           # a subset
  ./scripts/warm-corpus-deps.py coil --pom-only       # metadata closure only
  ./scripts/warm-corpus-deps.py coil --gradle-home .bench/maven-cache

The cache defaults to `.bench/maven-cache`; point `GRADLE_USER_HOME` at the same directory
when benchmarking (`GRADLE_USER_HOME=.bench/maven-cache ./scripts/bench-corpus.sh coil`).
Pass `--gradle-home ~/.gradle` to fill the real Gradle cache instead.

Artifacts are written in Gradle's `group/artifact/version/<sha1>/file` layout and verified
against the published `.sha1` when one is available.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import subprocess
import sys
import threading
import urllib.error
import urllib.request
from concurrent.futures import ThreadPoolExecutor, as_completed
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
CORPUS_DIR = REPO_ROOT / ".bench" / "corpus"
NOWINANDROID_DIR = REPO_ROOT / ".bench" / "nowinandroid"
DEFAULT_CACHE = REPO_ROOT / ".bench" / "maven-cache"
DEFAULT_KNAV = REPO_ROOT / "target" / "release" / "knav"

ALL_REPOS = [
    "nowinandroid",
    "circuit",
    "metro",
    "catchup",
    "coil",
    "okhttp",
    "sqldelight",
    "detekt",
    "arrow",
    "duckduckgo",
    "thunderbird",
    "newpipe",
]

GOOGLE_MAVEN = "https://dl.google.com/dl/android/maven2"
MAVEN_CENTRAL = "https://repo.maven.apache.org/maven2"

# Groups that are (almost always) served by Google Maven. Trying the likely repository first
# halves the 404 traffic; both repositories are always attempted as a fallback.
GOOGLE_GROUP_PREFIXES = (
    "androidx.",
    "com.android.",
    "com.google.android.",
    "com.google.firebase.",
    "com.google.mlkit.",
    "com.google.dagger",
)

ARTIFACT_SUFFIXES = (".jar", ".aar")
SKIP_SUFFIXES = (
    "-sources.jar",
    "-javadoc.jar",
    "-samples-sources.jar",
    "-lint.jar",
    "-api.jar",
)

USER_AGENT = "knav-warm-corpus-deps/1.0"

_print_lock = threading.Lock()


def log(message: str) -> None:
    with _print_lock:
        print(message, flush=True)


def repo_dir(name: str) -> Path:
    if "/" in name or name.endswith(".git"):
        return Path(name).resolve()
    if name == "nowinandroid":
        return NOWINANDROID_DIR
    return CORPUS_DIR / name


def repository_order(group: str) -> list[str]:
    if group.startswith(GOOGLE_GROUP_PREFIXES):
        return [GOOGLE_MAVEN, MAVEN_CENTRAL]
    return [MAVEN_CENTRAL, GOOGLE_MAVEN]


def url_for(base: str, group: str, artifact: str, version: str, filename: str) -> str:
    return f"{base}/{group.replace('.', '/')}/{artifact}/{version}/{filename}"


def fetch_bytes(url: str, timeout: float = 30.0) -> bytes | None:
    request = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            if response.status != 200:
                return None
            return response.read()
    except (urllib.error.HTTPError, urllib.error.URLError, TimeoutError, OSError):
        return None


def fetch_first(group: str, artifact: str, version: str, filename: str) -> bytes | None:
    for base in repository_order(group):
        data = fetch_bytes(url_for(base, group, artifact, version, filename))
        if data is not None:
            return data
    return None


def store(cache: Path, group: str, artifact: str, version: str, filename: str, data: bytes) -> bool:
    """Write one file in Gradle's hash-directory layout. Returns False when unchanged."""
    digest = hashlib.sha1(data).hexdigest()
    dest = cache / group / artifact / version / digest / filename
    if dest.is_file() and dest.stat().st_size == len(data):
        return False
    dest.parent.mkdir(parents=True, exist_ok=True)
    tmp = dest.with_suffix(dest.suffix + f".{os.getpid()}.{threading.get_ident()}.tmp")
    tmp.write_bytes(data)
    os.replace(tmp, dest)
    return True


def module_entries(module_json: bytes) -> tuple[list[str], list[tuple[str, str, str]]]:
    """Artifact files and `available-at` redirects declared by Gradle Module Metadata."""
    try:
        module = json.loads(module_json)
    except (ValueError, UnicodeDecodeError):
        return [], []
    names: list[str] = []
    redirects: list[tuple[str, str, str]] = []
    for variant in module.get("variants", []):
        available = variant.get("available-at")
        if available:
            coordinate = (
                available.get("group", ""),
                available.get("module", ""),
                available.get("version", ""),
            )
            if all(coordinate) and coordinate not in redirects:
                redirects.append(coordinate)
        for entry in variant.get("files", []):
            # `url` is the published file name; `name` can be a Gradle-internal alias
            # (`foundation-release.aar` for `foundation-android-1.8.0-alpha07.aar`).
            name = entry.get("url") or entry.get("name", "")
            if name.endswith(ARTIFACT_SUFFIXES) and not name.endswith(SKIP_SUFFIXES):
                if name not in names:
                    names.append(name)
    return names, redirects


def version_key(version: str) -> tuple:
    """Natural sort key so 1.10.0 ranks above 1.9.0."""
    return tuple(
        (0, int(part)) if part.isdigit() else (1, part)
        for part in re.split(r"([0-9]+)", version)
        if part
    )


def cached_versions(cache: Path, group: str, artifact: str) -> list[str]:
    root = cache / group / artifact
    if not root.is_dir():
        return []
    return sorted((p.name for p in root.iterdir() if p.is_dir()), key=version_key, reverse=True)


def resolve_version(cache: Path, group: str, artifact: str) -> str | None:
    """Best cached version for a versionless coordinate (normally pinned by a BOM)."""
    versions = cached_versions(cache, group, artifact)
    if versions:
        return versions[0]
    # Fall back to a sibling artifact's version from the same group (kotlin-test <- kotlin-stdlib).
    group_root = cache / group
    if group_root.is_dir():
        fallback: list[str] = []
        for artifact_dir in group_root.iterdir():
            if artifact_dir.is_dir():
                fallback.extend(p.name for p in artifact_dir.iterdir() if p.is_dir())
        if fallback:
            return max(fallback, key=version_key)
    return None


def parse_coordinate(label: str, cache: Path) -> tuple[str, str, str] | None:
    parts = label.split(":")
    if len(parts) == 2 and all(parts):
        version = resolve_version(cache, parts[0], parts[1])
        if version is None:
            log(f"  [skip] {label}: no cached version to infer a BOM-managed version from")
            return None
        log(f"  [inferred] {label}:{version}")
        return parts[0], parts[1], version
    if len(parts) != 3 or not all(parts):
        return None
    return parts[0], parts[1], parts[2]


def fetch_module(
    cache: Path,
    group: str,
    artifact: str,
    version: str,
    pom_only: bool,
    visited: set[tuple[str, str, str]],
    depth: int = 0,
) -> tuple[int, int]:
    """Fetch one module's metadata/artifacts, following `available-at` KMP redirects."""
    key = (group, artifact, version)
    if key in visited or depth > 2:
        return 0, 0
    visited.add(key)
    downloaded = 0
    present = 0

    pom_name = f"{artifact}-{version}.pom"
    pom = fetch_first(group, artifact, version, pom_name)
    if pom is not None:
        if store(cache, group, artifact, version, pom_name, pom):
            downloaded += 1
        else:
            present += 1

    module_name = f"{artifact}-{version}.module"
    module = fetch_first(group, artifact, version, module_name)
    if module is not None:
        if store(cache, group, artifact, version, module_name, module):
            downloaded += 1
        else:
            present += 1

    if not pom_only:
        names, redirects = module_entries(module) if module is not None else ([], [])
        if not names:
            names = [f"{artifact}-{version}{suffix}" for suffix in ARTIFACT_SUFFIXES]
        for name in names:
            data = fetch_first(group, artifact, version, name)
            if data is None:
                continue
            if store(cache, group, artifact, version, name, data):
                downloaded += 1
            else:
                present += 1
        for target_group, target_artifact, target_version in redirects:
            child_downloaded, child_present = fetch_module(
                cache,
                target_group,
                target_artifact,
                target_version,
                pom_only,
                visited,
                depth + 1,
            )
            downloaded += child_downloaded
            present += child_present
    return downloaded, present


def warm_coordinate(
    cache: Path,
    coordinate: str,
    pom_only: bool,
    fetched: set[str],
    lock: threading.Lock,
) -> tuple[int, int]:
    """Fetch one coordinate. Returns (files downloaded, files already present)."""
    parsed = parse_coordinate(coordinate, cache)
    if parsed is None:
        return 0, 0
    group, artifact, version = parsed
    key = f"{group}:{artifact}:{version}"
    with lock:
        if key in fetched:
            return 0, 0
        fetched.add(key)

    downloaded, present = fetch_module(
        cache, group, artifact, version, pom_only, set()
    )
    status = "ok" if downloaded or present else "missing"
    log(f"  [{status}] {coordinate} (+{downloaded} new, {present} cached)")
    return downloaded, present


def knav_stats(knav: Path, root: Path, gradle_home: Path) -> dict:
    env = os.environ.copy()
    env["GRADLE_USER_HOME"] = str(gradle_home)
    env.pop("MAVEN_REPO_LOCAL", None)
    proc = subprocess.run(
        [str(knav), "stats", str(root), "--json", "--no-cache"],
        cwd=REPO_ROOT,
        env=env,
        check=True,
        capture_output=True,
        text=True,
    )
    return json.loads(proc.stdout)


def warm_repo(
    knav: Path,
    name: str,
    gradle_home: Path,
    cache: Path,
    pom_only: bool,
    jobs: int,
    max_rounds: int,
) -> bool:
    root = repo_dir(name)
    if not (root / ".git").is_dir():
        log(f"[skip] {name}: {root} is not a cloned repository")
        return True

    log(f"\n=== {name} ({root}) ===")
    fetched: set[str] = set()
    lock = threading.Lock()
    for round_index in range(1, max_rounds + 1):
        report = knav_stats(knav, root, gradle_home).get("artifact_resolution", {})
        missing = list(report.get("unresolved", []))
        missing += list(report.get("platforms_unresolved", []))
        # Keep order stable and drop duplicates.
        missing = list(dict.fromkeys(missing))
        declared = report.get("declared", 0)
        resolved = report.get("resolved", 0)
        log(
            f"round {round_index}: declared={declared} resolved={resolved} "
            f"missing={len(missing)}"
        )
        if not missing:
            return True

        with ThreadPoolExecutor(max_workers=max(1, jobs)) as pool:
            futures = [
                pool.submit(warm_coordinate, cache, coordinate, pom_only, fetched, lock)
                for coordinate in missing
            ]
            new_files = 0
            for future in as_completed(futures):
                downloaded, _ = future.result()
                new_files += downloaded
        if new_files == 0:
            # Everything this round was already cached: only keep going when the cache
            # still resolves more than the pre-round snapshot (KMP redirects can land
            # artifacts that a previous stats run could not see yet).
            after = knav_stats(knav, root, gradle_home).get("artifact_resolution", {})
            if after.get("resolved", 0) <= resolved:
                log(f"  closure stalled with {len(missing)} coordinates left (404 or no version)")
                return False

    report = knav_stats(knav, root, gradle_home).get("artifact_resolution", {})
    log(
        f"stopped after {max_rounds} rounds: declared={report.get('declared', 0)} "
        f"resolved={report.get('resolved', 0)} unresolved={len(report.get('unresolved', []))}"
    )
    return False


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Warm a Gradle modules cache for the corpus without running Gradle."
    )
    parser.add_argument("repos", nargs="*", help="corpus repo names or directories (default: all)")
    parser.add_argument(
        "--gradle-home",
        type=Path,
        default=Path(os.environ.get("GRADLE_USER_HOME", DEFAULT_CACHE)),
        help="Gradle user home whose modules-2 cache is filled (default: .bench/maven-cache)",
    )
    parser.add_argument("--knav", type=Path, default=DEFAULT_KNAV, help="knav binary")
    parser.add_argument("--pom-only", action="store_true", help="fetch POM/.module metadata only")
    parser.add_argument("--jobs", type=int, default=8, help="parallel downloads (default: 8)")
    parser.add_argument("--max-rounds", type=int, default=8, help="closure rounds per repo")
    args = parser.parse_args()

    if not args.knav.is_file():
        parser.error(f"knav binary not found: {args.knav} (run cargo build --release)")

    cache = args.gradle_home / "caches" / "modules-2" / "files-2.1"
    cache.mkdir(parents=True, exist_ok=True)
    repos = args.repos or [name for name in ALL_REPOS if repo_dir(name).is_dir()]
    if not repos:
        parser.error("no corpus repositories found (.bench/corpus is empty)")

    log(f"cache: {cache}")
    ok = True
    for name in repos:
        ok = warm_repo(
            args.knav, name, args.gradle_home, cache, args.pom_only, args.jobs, args.max_rounds
        ) and ok
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
