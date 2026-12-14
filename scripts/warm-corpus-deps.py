#!/usr/bin/env python3
"""Warm a Gradle modules cache for the benchmark corpus without running Gradle.

`knav` resolves Kotlin/Android dependencies straight from
`$GRADLE_USER_HOME/caches/modules-2/files-2.1` (see `knav-project::sdk`). This script asks
`knav stats --json` which declared coordinates are missing, then walks the real Maven
dependency graph itself: declared `platform(...)` BOMs pin versionless dependencies, POM
`<dependencyManagement>`/`<dependencies>` and Gradle `.module` metadata supply the
transitive closure, and KMP `available-at` redirects point at the actual `-jvm.jar` /
`-android.aar` artifacts. Everything is downloaded from Google Maven, Maven Central and the
Gradle Plugin Portal into a cache of your choice. No Gradle daemon, no build scripts, and no
untrusted project code is executed.

Usage:
  ./scripts/warm-corpus-deps.py                       # every cloned corpus repo
  ./scripts/warm-corpus-deps.py coil detekt           # a subset
  ./scripts/warm-corpus-deps.py coil --pom-only       # metadata closure only
  ./scripts/warm-corpus-deps.py coil --gradle-home .bench/maven-cache

The cache defaults to `.bench/maven-cache`; point `GRADLE_USER_HOME` at the same directory
when benchmarking (`GRADLE_USER_HOME=.bench/maven-cache ./scripts/bench-corpus.sh coil`).
Pass `--gradle-home ~/.gradle` to fill the real Gradle cache instead.

Artifacts are written in Gradle's `group/artifact/version/<sha1>/file` layout.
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
import xml.etree.ElementTree as ET
from collections import deque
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
GRADLE_PLUGIN_PORTAL = "https://plugins.gradle.org/m2"

# Groups that are (almost always) served by Google Maven. Trying the likely repository first
# halves the 404 traffic; every repository is still attempted as a fallback.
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

USER_AGENT = "knav-warm-corpus-deps/1.1"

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
        return [GOOGLE_MAVEN, MAVEN_CENTRAL, GRADLE_PLUGIN_PORTAL]
    return [MAVEN_CENTRAL, GOOGLE_MAVEN, GRADLE_PLUGIN_PORTAL]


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


def cached_versions(cache: Path, group: str, artifact: str) -> list[str]:
    root = cache / group / artifact
    if not root.is_dir():
        return []
    return sorted((p.name for p in root.iterdir() if p.is_dir()), key=version_key, reverse=True)


def version_key(version: str) -> tuple:
    """Natural sort key so 1.10.0 ranks above 1.9.0."""
    return tuple(
        (0, int(part)) if part.isdigit() else (1, part)
        for part in re.split(r"([0-9]+)", version)
        if part
    )


def parse_coordinate(label: str) -> tuple[str, str, str] | None:
    parts = label.split(":")
    if len(parts) != 3 or not all(parts):
        return None
    return parts[0], parts[1], parts[2]


# ---------------------------------------------------------------------------------------------
# Metadata parsing
# ---------------------------------------------------------------------------------------------

def dependency_version(dep: dict) -> str | None:
    version = dep.get("version")
    if isinstance(version, str):
        return version
    if isinstance(version, dict):
        for key in ("requires", "strictly", "prefers"):
            value = version.get(key)
            if value:
                return value
    return None


def variant_is_relevant(attributes: dict) -> bool:
    platform = attributes.get("org.jetbrains.kotlin.platform.type")
    environment = attributes.get("org.gradle.jvm.environment")
    usage = attributes.get("org.gradle.usage", "")
    if platform and platform not in ("jvm", "androidJvm"):
        return False
    if environment and environment not in ("standard-jvm", "android"):
        return False
    if "sources" in usage:
        return False
    return True


def module_info(module_json: bytes) -> tuple[list[str], list[tuple[str, str, str]], list]:
    """Files, `available-at` redirects and dependencies declared by relevant variants."""
    try:
        module = json.loads(module_json)
    except (ValueError, UnicodeDecodeError):
        return [], [], []
    names: list[str] = []
    redirects: list[tuple[str, str, str]] = []
    dependencies: list[tuple[str, str, str | None]] = []
    for variant in module.get("variants", []):
        if not variant_is_relevant(variant.get("attributes", {})):
            continue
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
        for dep in variant.get("dependencies", []):
            if dep.get("group") and dep.get("module"):
                dependencies.append((dep["group"], dep["module"], dependency_version(dep)))
    return names, redirects, dependencies


def local_name(element: ET.Element) -> str:
    return element.tag.rsplit("}", 1)[-1]


def child_text(element: ET.Element, name: str) -> str | None:
    for child in element:
        if local_name(child) == name:
            return (child.text or "").strip()
    return None


def find_children(element: ET.Element, name: str) -> list[ET.Element]:
    return [c for c in element if local_name(c) == name]


def parse_pom(text: str) -> dict:
    """Minimal POM reader: coordinates, parent, properties and dependency lists."""
    root = ET.fromstring(text)
    out = {
        "group": child_text(root, "groupId"),
        "artifact": child_text(root, "artifactId"),
        "version": child_text(root, "version"),
        "packaging": child_text(root, "packaging"),
        "parent": None,
        "properties": {},
        "managed": [],
        "dependencies": [],
    }
    for parent in find_children(root, "parent"):
        out["parent"] = (
            child_text(parent, "groupId"),
            child_text(parent, "artifactId"),
            child_text(parent, "version"),
        )
    for props in find_children(root, "properties"):
        for prop in props:
            out["properties"][local_name(prop)] = (prop.text or "").strip()
    if out["group"]:
        out["properties"].setdefault("project.groupId", out["group"])
    if out["artifact"]:
        out["properties"].setdefault("project.artifactId", out["artifact"])
    if out["version"]:
        out["properties"].setdefault("project.version", out["version"])

    def read_dependency(node: ET.Element) -> tuple:
        return (
            child_text(node, "groupId") or "",
            child_text(node, "artifactId") or "",
            child_text(node, "version"),
            child_text(node, "scope"),
            child_text(node, "type"),
        )

    for mgmt in find_children(root, "dependencyManagement"):
        for deps in find_children(mgmt, "dependencies"):
            for dep in find_children(deps, "dependency"):
                out["managed"].append(read_dependency(dep))
    for deps in find_children(root, "dependencies"):
        for dep in find_children(deps, "dependency"):
            out["dependencies"].append(read_dependency(dep))
    return out


_PROPERTY = re.compile(r"\$\{([^}]+)\}")


def substitute(value: str | None, properties: dict[str, str], depth: int = 0) -> str | None:
    if value is None or depth > 8:
        return value
    changed = False

    def replace(match: re.Match) -> str:
        nonlocal changed
        key = match.group(1)
        if key in properties:
            changed = True
            return properties[key]
        return match.group(0)

    out = _PROPERTY.sub(replace, value)
    return substitute(out, properties, depth + 1) if changed else out


# ---------------------------------------------------------------------------------------------
# Graph walking
# ---------------------------------------------------------------------------------------------

class Warmer:
    def __init__(self, cache: Path, pom_only: bool, jobs: int):
        self.cache = cache
        self.pom_only = pom_only
        self.jobs = jobs
        self.lock = threading.Lock()
        self.visited: set[tuple[str, str, str]] = set()
        self.managed: dict[tuple[str, str], str] = {}
        self.seen_boms: set[tuple[str, str, str]] = set()
        self.discovered: set[tuple[str, str, str | None]] = set()
        self.downloaded = 0
        self.present = 0

    # -- artifact storage ------------------------------------------------------------------
    def fetch_module_files(
        self, group: str, artifact: str, version: str
    ) -> tuple[bytes | None, bytes | None]:
        pom_name = f"{artifact}-{version}.pom"
        module_name = f"{artifact}-{version}.module"
        pom = fetch_first(group, artifact, version, pom_name)
        if pom is not None:
            if store(self.cache, group, artifact, version, pom_name, pom):
                self.downloaded += 1
            else:
                self.present += 1
        module = fetch_first(group, artifact, version, module_name)
        if module is not None:
            if store(self.cache, group, artifact, version, module_name, module):
                self.downloaded += 1
            else:
                self.present += 1
        return pom, module

    def fetch_artifacts(self, group: str, artifact: str, version: str, names: list[str]) -> None:
        for name in names:
            data = fetch_first(group, artifact, version, name)
            if data is None:
                continue
            if store(self.cache, group, artifact, version, name, data):
                self.downloaded += 1
            else:
                self.present += 1

    # -- BOM management -------------------------------------------------------------------
    def pom_properties(self, pom: dict, depth: int = 0) -> dict[str, str]:
        properties = dict(pom["properties"])
        parent = pom.get("parent")
        if parent and all(parent) and depth < 2:
            group, artifact, version = parent
            pom_bytes, _ = self.fetch_module_files(group, artifact, version)
            if pom_bytes is not None:
                try:
                    parent_pom = parse_pom(pom_bytes.decode("utf-8", "replace"))
                except ET.ParseError:
                    return properties
                parent_props = self.pom_properties(parent_pom, depth + 1)
                parent_props.update(properties)
                properties = parent_props
        for key, value in list(properties.items()):
            properties[key] = substitute(value, properties) or value
        return properties

    def load_bom(self, group: str, artifact: str, version: str, depth: int = 0) -> None:
        key = (group, artifact, version)
        with self.lock:
            if key in self.seen_boms or depth > 3:
                return
            self.seen_boms.add(key)
        pom_bytes, _ = self.fetch_module_files(group, artifact, version)
        if pom_bytes is None:
            return
        try:
            pom = parse_pom(pom_bytes.decode("utf-8", "replace"))
        except ET.ParseError:
            return
        properties = self.pom_properties(pom)
        for dep_group, dep_artifact, dep_version, scope, dep_type in pom["managed"]:
            dep_version = substitute(dep_version, properties)
            if not dep_group or not dep_artifact or not dep_version:
                continue
            if scope == "import" and dep_type in (None, "pom"):
                self.load_bom(dep_group, dep_artifact, dep_version, depth + 1)
            else:
                with self.lock:
                    self.managed.setdefault((dep_group, dep_artifact), dep_version)

    def managed_version(self, group: str, artifact: str) -> str | None:
        with self.lock:
            managed = self.managed.get((group, artifact))
        if managed:
            return managed
        # Last resort for a cache that already holds a sibling: never invent a version from an
        # unrelated group, but a same-module cached version is better than dropping the edge.
        versions = cached_versions(self.cache, group, artifact)
        return versions[0] if versions else None

    # -- module processing ----------------------------------------------------------------
    def process(
        self, group: str, artifact: str, version: str, depth: int = 0
    ) -> list[tuple[str, str, str | None]]:
        key = (group, artifact, version)
        with self.lock:
            if key in self.visited or depth > 6:
                return []
            self.visited.add(key)

        pom_bytes, module_bytes = self.fetch_module_files(group, artifact, version)
        names: list[str] = []
        redirects: list[tuple[str, str, str]] = []
        dependencies: list[tuple[str, str, str | None]] = []
        if module_bytes is not None:
            module_names, redirects, module_deps = module_info(module_bytes)
            names.extend(module_names)
            dependencies.extend(module_deps)

        properties: dict[str, str] = {}
        if pom_bytes is not None:
            try:
                pom = parse_pom(pom_bytes.decode("utf-8", "replace"))
            except ET.ParseError:
                pom = None
            if pom is not None:
                properties = self.pom_properties(pom)
                local_managed = dict(self.managed)
                for dep_group, dep_artifact, dep_version, scope, dep_type in pom["managed"]:
                    dep_version = substitute(dep_version, properties)
                    if not dep_group or not dep_artifact or not dep_version:
                        continue
                    if scope == "import" and dep_type in (None, "pom"):
                        self.load_bom(dep_group, dep_artifact, dep_version)
                    else:
                        local_managed.setdefault((dep_group, dep_artifact), dep_version)
                for dep_group, dep_artifact, dep_version, scope, _ in pom["dependencies"]:
                    if scope in ("test", "provided", "system"):
                        continue
                    dep_version = substitute(dep_version, properties) or local_managed.get(
                        (dep_group, dep_artifact)
                    )
                    if dep_group and dep_artifact:
                        dependencies.append((dep_group, dep_artifact, dep_version))
        if not names:
            names = [f"{artifact}-{version}{suffix}" for suffix in ARTIFACT_SUFFIXES]
        if not self.pom_only:
            self.fetch_artifacts(group, artifact, version, names)
        for target in redirects:
            dependencies.extend(self.process(*target, depth + 1))
        return dependencies


def enqueue(
    warmer: Warmer,
    queue: deque,
    seen: set,
    group: str,
    artifact: str,
    version: str | None,
) -> None:
    if not version:
        version = warmer.managed_version(group, artifact)
    key = (group, artifact, version)
    if key in seen:
        return
    seen.add(key)
    queue.append(key)


def warm_repo(knav: Path, name: str, gradle_home: Path, cache: Path, pom_only: bool, jobs: int) -> bool:
    root = repo_dir(name)
    if not (root / ".git").is_dir():
        log(f"[skip] {name}: {root} is not a cloned repository")
        return True

    log(f"\n=== {name} ({root}) ===")
    report = knav_stats(knav, root, gradle_home).get("artifact_resolution", {})
    warmer = Warmer(cache, pom_only, jobs)

    for platform in report.get("platform_coordinates", []):
        parsed = parse_coordinate(platform)
        if parsed:
            warmer.load_bom(*parsed)
            warmer.process(*parsed)

    queue: deque = deque()
    seen: set = set()
    for label in list(report.get("unresolved", [])) + list(report.get("platforms_unresolved", [])):
        parts = label.split(":")
        if len(parts) == 3 and all(parts):
            enqueue(warmer, queue, seen, *parts)
        elif len(parts) == 2 and all(parts):
            enqueue(warmer, queue, seen, parts[0], parts[1], None)

    while queue:
        batch = list(queue)
        queue.clear()
        with ThreadPoolExecutor(max_workers=max(1, jobs)) as pool:
            futures = [pool.submit(warmer.process, g, a, v) for g, a, v in batch]
            for future in as_completed(futures):
                for dep_group, dep_artifact, dep_version in future.result():
                    enqueue(warmer, queue, seen, dep_group, dep_artifact, dep_version)
        log(f"  graph: {len(warmer.visited)} modules visited, {len(queue)} queued")

    after = knav_stats(knav, root, gradle_home).get("artifact_resolution", {})
    log(
        f"  files: +{warmer.downloaded} downloaded, {warmer.present} already cached | "
        f"artifacts {after.get('resolved', 0)}/{after.get('declared', 0)} resolved, "
        f"{len(after.get('unresolved', []))} missing"
    )
    return True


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
        ok = warm_repo(args.knav, name, args.gradle_home, cache, args.pom_only, args.jobs) and ok
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
