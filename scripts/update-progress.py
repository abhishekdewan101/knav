#!/usr/bin/env python3
"""Render the README LSP capability dashboard and performance tables.

The progress log (``docs/progress.jsonl``) and benchmark snapshots
(``benchmarks/baseline/*.json``, ``benchmarks/targets.json``) are the single
source of truth. This script renders:

  * ``docs/assets/knav-progress.svg`` - a 960x560 two-panel capability and
    trend dashboard
  * the block between ``<!-- progress:start -->`` and ``<!-- progress:end -->``
    in ``README.md`` - the dashboard embed, plain-English LSP scorecard, and
    milestone log
  * the block between ``<!-- performance:start -->`` and
    ``<!-- performance:end -->`` in ``README.md`` - live 13-repo benchmark and
    targets tables

Usage:
  python3 scripts/update-progress.py
  python3 scripts/update-progress.py --append --nia 88.10 --synth 100.0 \
      --note "wave 5: ..."
  python3 scripts/update-progress.py --check   # non-zero if files are stale

``--append`` defaults ``--nia`` / ``--synth`` to the recorded baselines. An
explicit value more than ``TOL_SCORE`` (0.25) away from its baseline is rejected
rather than published, and ``--check`` fails when the newest progress entry's
headline values disagree with the baselines beyond the same tolerance.
"""

from __future__ import annotations

import argparse
import datetime as _dt
import glob
import html
import json
import math
import os
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DATA = os.path.join(ROOT, "docs", "progress.jsonl")
README = os.path.join(ROOT, "README.md")
SVG = os.path.join(ROOT, "docs", "assets", "knav-progress.svg")
BASELINES_DIR = os.path.join(ROOT, "benchmarks", "baseline")
TARGETS = os.path.join(ROOT, "benchmarks", "targets.json")
CORPUS_LOCK = os.path.join(ROOT, "benchmarks", "corpus.lock.json")

# Same score tolerance the benchmark ratchet uses (benchmarks/README.md): a
# recorded number may differ from its baseline snapshot by this much and still
# be treated as the same measurement. Anything beyond it is unsupported by the
# baselines and must not be published.
TOL_SCORE = 0.25

START = "<!-- progress:start -->"
END = "<!-- progress:end -->"
PERF_START = "<!-- performance:start -->"
PERF_END = "<!-- performance:end -->"

REPO_META = {
    "synth250": ("**Synth250** (synthetic)", "Synth250", "250-Module Compose + Java Monorepo"),
    "coil": ("**[Coil](https://github.com/coil-kt/coil)**", "Coil", "KMP + Compose + Android"),
    "duckduckgo": ("**[DuckDuckGo](https://github.com/duckduckgo/Android)**", "DuckDuckGo", "Large production Android app"),
    "thunderbird": ("**[Thunderbird](https://github.com/thunderbird/thunderbird-android)**", "Thunderbird", "Multi-module mail app"),
    "nowinandroid": ("**[NowInAndroid](https://github.com/android/nowinandroid)**", "NowInAndroid", "Official Compose + Hilt App"),
    "catchup": ("**[CatchUp](https://github.com/ZacSweers/CatchUp)**", "CatchUp", "Android (Circuit + Metro + Compose)"),
    "circuit": ("**[Circuit](https://github.com/slackhq/circuit)**", "Circuit", "Compose + KMP Presenter/UI"),
    "okhttp": ("**[OkHttp](https://github.com/square/okhttp)**", "OkHttp", "Large Kotlin + Java Interop"),
    "newpipe": ("**[NewPipe](https://github.com/TeamNewPipe/NewPipe)**", "NewPipe", "Java/Kotlin interop media app"),
    "metro": ("**[Metro](https://github.com/ZacSweers/metro)**", "Metro", "Kotlin DI + Compiler Plugin + KMP"),
    "arrow": ("**[Arrow](https://github.com/arrow-kt/arrow)**", "Arrow", "Functional Kotlin, heavy generics"),
    "detekt": ("**[Detekt](https://github.com/detekt/detekt)**", "Detekt", "Large multi-module Kotlin analysis"),
    "sqldelight": ("**[SQLDelight](https://github.com/cashapp/sqldelight)**", "SQLDelight", "KMP compiler plugin + SQL codegen"),
}

SNAPSHOT_KEYS = (
    "nia_strict",
    "nia_types",
    "nia_calls",
    "nia_members",
    "nia_named_args",
    "corpus_avg",
    "corpus_strict_avg",
    "nia_comp_top1",
    "nia_comp_top5",
    "corpus_comp_top1",
    "safety_pct",
    "nia_warm_ms",
    "nia_rss_mb",
)


# --------------------------------------------------------------------------- data


def load_entries(path):
    entries = []
    with open(path, encoding="utf-8") as fh:
        for lineno, raw in enumerate(fh, 1):
            raw = raw.strip()
            if not raw or raw.startswith("#"):
                continue
            try:
                entry = json.loads(raw)
            except json.JSONDecodeError as exc:
                raise SystemExit("%s:%d: invalid JSON: %s" % (path, lineno, exc))
            if "nia" not in entry or "iteration" not in entry:
                raise SystemExit("%s:%d: every entry needs 'iteration' and 'nia'" % (path, lineno))
            entries.append(entry)
    entries.sort(key=lambda e: e["iteration"])
    if not entries:
        raise SystemExit("%s: no entries" % path)
    return entries


def load_baselines(baselines_dir):
    baselines = {}
    if not baselines_dir or not os.path.isdir(baselines_dir):
        return baselines
    for path in sorted(glob.glob(os.path.join(baselines_dir, "*.json"))):
        name = os.path.splitext(os.path.basename(path))[0]
        with open(path, encoding="utf-8") as fh:
            data = json.load(fh)
        report = data.get("report")
        if isinstance(report, dict):
            baselines[name] = report
    return baselines


def load_corpus_lock(lock_path):
    """Return the pinned corpus repository names from benchmarks/corpus.lock.json."""
    if not lock_path or not os.path.isfile(lock_path):
        return []
    with open(lock_path, encoding="utf-8") as fh:
        data = json.load(fh)
    repos = data.get("repos")
    if not isinstance(repos, dict):
        return []
    return sorted(repos)


def baseline_score(baselines, name):
    """The recorded KNAV Score for one baseline, or None when it is absent."""
    report = (baselines or {}).get(name) or {}
    value = report.get("resolution", {}).get("score", {}).get("knav_score")
    if value is None:
        return None
    return round(float(value), 2)


def load_targets(targets_path):
    if not targets_path or not os.path.isfile(targets_path):
        return {}
    with open(targets_path, encoding="utf-8") as fh:
        data = json.load(fh)
    return data.get("repos", {})


def compute_snapshot(baselines, corpus_repos=None):
    """Extract multi-pillar KPI snapshot and details from baseline JSON reports."""
    if not baselines:
        extra = {"corpus_count": len(corpus_repos)} if corpus_repos else {}
        return {}, extra

    snap = {}
    extra = {}
    nia = baselines.get("nowinandroid")
    if nia:
        res = nia.get("resolution", {})
        score = res.get("score", {})
        buckets = res.get("strict_buckets") or res.get("buckets") or {}
        comp = nia.get("completion", {})

        if "strict_knav_score" in res:
            snap["nia_strict"] = round(float(res["strict_knav_score"]), 2)
        elif "knav_score" in score:
            snap["nia_strict"] = round(float(score["knav_score"]), 2)

        for bname, key in (
            ("types", "nia_types"),
            ("calls", "nia_calls"),
            ("members", "nia_members"),
            ("named_args", "nia_named_args"),
        ):
            if bname in buckets and "pct" in buckets[bname]:
                snap[key] = round(float(buckets[bname]["pct"]), 2)

        if "top1_pct" in comp:
            snap["nia_comp_top1"] = round(float(comp["top1_pct"]), 2)
        if "top5_pct" in comp:
            snap["nia_comp_top5"] = round(float(comp["top5_pct"]), 2)
        if "warm_index_ms" in nia:
            snap["nia_warm_ms"] = round(float(nia["warm_index_ms"]), 2)
        if "rss_mb" in nia:
            snap["nia_rss_mb"] = round(float(nia["rss_mb"]), 2)

        if "zero_prefix_member_pct" in comp:
            extra["zero_prefix_member_pct"] = round(float(comp["zero_prefix_member_pct"]), 2)
        if "p95_ms" in nia.get("definition", {}):
            extra["def_p95_ms"] = round(float(nia["definition"]["p95_ms"]), 2)
        if "p95_ms" in nia.get("incremental_edit", {}):
            extra["inc_edit_p95_ms"] = round(float(nia["incremental_edit"]["p95_ms"]), 2)

    synth = baselines.get("synth250")
    if synth:
        synth_score = synth.get("resolution", {}).get("score", {})
        if "knav_score" in synth_score:
            snap["synth250"] = round(float(synth_score["knav_score"]), 2)

    real_repos = [r for k, r in baselines.items() if k != "synth250"]
    if real_repos:
        # The pinned corpus lock is the source of truth for how many real apps
        # the dashboard claims; never invent a count when a baseline is absent.
        extra["corpus_count"] = len(corpus_repos) if corpus_repos else len(real_repos)
        knav_vals = [
            float(r["resolution"]["score"]["knav_score"])
            for r in real_repos
            if "knav_score" in r.get("resolution", {}).get("score", {})
        ]
        if knav_vals:
            snap["corpus_avg"] = round(sum(knav_vals) / len(knav_vals), 2)

        strict_vals = []
        for r in real_repos:
            res = r.get("resolution", {})
            if "strict_knav_score" in res:
                strict_vals.append(float(res["strict_knav_score"]))
            elif "knav_score" in res.get("score", {}):
                strict_vals.append(float(res["score"]["knav_score"]))
        if strict_vals:
            snap["corpus_strict_avg"] = round(sum(strict_vals) / len(strict_vals), 2)

        comp1_vals = [
            float(r["completion"]["top1_pct"])
            for r in real_repos
            if "top1_pct" in r.get("completion", {})
        ]
        if comp1_vals:
            snap["corpus_comp_top1"] = round(sum(comp1_vals) / len(comp1_vals), 2)

    passed_sum = 0
    total_sum = 0
    for r in baselines.values():
        for inv in r.get("invariants", {}).get("invariants", []):
            passed_sum += int(inv.get("passed", 0))
            total_sum += int(inv.get("total", 0))
    if total_sum > 0:
        snap["safety_pct"] = round(passed_sum / float(total_sum) * 100.0, 2)
        extra["safety_passed"] = passed_sum
        extra["safety_total"] = total_sum

    return snap, extra


def _reject_unsupported(label, value, baseline_name, expected):
    raise SystemExit(
        "refusing to append %s %.2f: benchmarks/baseline/%s.json records %.2f "
        "(tolerance %.2f). Re-record the baseline or pass a measured value within tolerance."
        % (label, value, baseline_name, expected, TOL_SCORE)
    )


def append_entry(path, args, baselines):
    entries = load_entries(path) if os.path.exists(path) else []
    last = entries[-1] if entries else None

    baseline_nia = baseline_score(baselines, "nowinandroid")
    nia = args.nia if args.nia is not None else baseline_nia
    if nia is None:
        raise SystemExit("--append needs --nia (benchmarks/baseline/nowinandroid.json is missing)")
    if baseline_nia is not None and abs(nia - baseline_nia) > TOL_SCORE:
        _reject_unsupported("NIA", nia, "nowinandroid", baseline_nia)

    if last is not None and nia < last["nia"] and not args.allow_down:
        raise SystemExit(
            "refusing to append NIA %.2f below the last recorded %.2f "
            "(pass --allow-down with a written reason if this is a real regression)"
            % (nia, last["nia"])
        )
    entry = {
        "iteration": args.iteration if args.iteration is not None else (last["iteration"] + 1 if last else 1),
        "date": args.date or _dt.date.today().isoformat(),
        "nia": round(nia, 2),
    }

    baseline_synth = baseline_score(baselines, "synth250")
    synth = args.synth if args.synth is not None else baseline_synth
    if synth is not None:
        if baseline_synth is not None and abs(synth - baseline_synth) > TOL_SCORE:
            _reject_unsupported("Synth250", synth, "synth250", baseline_synth)
        entry["synth250"] = round(synth, 2)

    snap, _ = compute_snapshot(baselines)
    for k in SNAPSHOT_KEYS:
        if k in snap:
            entry[k] = snap[k]
    if args.note:
        entry["note"] = args.note
    with open(path, "a", encoding="utf-8") as fh:
        fh.write(json.dumps(entry, ensure_ascii=False) + "\n")
    print("appended: %s" % json.dumps(entry, ensure_ascii=False))
    return load_entries(path)


def head_disagreements(entries, baselines, tol=TOL_SCORE):
    """Headline values in the newest progress entry that the baselines do not support.

    Only the user-supplied headline fields (``nia`` / ``synth250``) are checked;
    the remaining snapshot fields are baseline-derived at append time and are
    rendered from the baselines directly, so a re-anchored baseline cannot make
    the dashboard publish a stale entry value.
    """
    if not entries:
        return []
    head = entries[-1]
    problems = []
    for key, baseline_name, label in (
        ("nia", "nowinandroid", "NIA"),
        ("synth250", "synth250", "Synth250"),
    ):
        expected = baseline_score(baselines, baseline_name)
        if expected is None or head.get(key) is None:
            continue
        got = float(head[key])
        if abs(got - expected) > tol:
            problems.append(
                "%s %.2f vs %.2f in benchmarks/baseline/%s.json (tolerance %.2f)"
                % (label, got, expected, baseline_name, tol)
            )
    return problems


# ---------------------------------------------------------------------------- svg

W, H = 960, 560
FONT = "-apple-system, BlinkMacSystemFont, Segoe UI, Helvetica, Arial, sans-serif"


def _esc(text):
    return html.escape(str(text), quote=True)


def _pick_metric(entries, snap, key, default=None):
    # Baselines are the single source of truth: a stale progress entry must
    # never override the recorded snapshot.
    if key in snap:
        return float(snap[key])
    for e in reversed(entries):
        if key in e and e[key] is not None:
            return float(e[key])
    return default


def _resolve_label_ys(target_ys, ymin_px, ymax_px, min_gap=14.0):
    """Adjust label Y positions vertically so adjacent endpoint badges never overlap."""
    if not target_ys:
        return []
    indexed = sorted(enumerate(target_ys), key=lambda pair: pair[1])
    placed = [y for _, y in indexed]
    for i in range(1, len(placed)):
        if placed[i] - placed[i - 1] < min_gap:
            placed[i] = placed[i - 1] + min_gap
    if placed[-1] > ymax_px:
        shift = placed[-1] - ymax_px
        placed = [y - shift for y in placed]
        for i in range(len(placed) - 2, -1, -1):
            if placed[i + 1] - placed[i] < min_gap:
                placed[i] = placed[i + 1] - min_gap
    if placed[0] < ymin_px:
        placed[0] = ymin_px
        for i in range(1, len(placed)):
            if placed[i] - placed[i - 1] < min_gap:
                placed[i] = placed[i - 1] + min_gap
    out = [0.0] * len(target_ys)
    for (orig_idx, _), y in zip(indexed, placed):
        out[orig_idx] = y
    return out


def _draw_kpi_card(a, cx, cy, cw, ch, title, tag, value_str, accent, bar_ratios, subtitle):
    a(
        '<rect x="%.1f" y="%.1f" width="%.1f" height="%.1f" rx="8" '
        'fill="#f6f8fa" stroke="#d0d7de" stroke-width="1"/>' % (cx, cy, cw, ch)
    )
    tx = cx + 12
    a(
        '<text x="%.1f" y="%.1f" font-family="%s" font-size="11.5" '
        'font-weight="700" fill="#1f2328">%s</text>' % (tx, cy + 20, FONT, _esc(title))
    )
    a(
        '<text x="%.1f" y="%.1f" font-family="%s" font-size="10" '
        'fill="#59636e">%s</text>' % (tx, cy + 34, FONT, _esc(tag))
    )
    val_size = 15.0 if len(value_str) >= 14 else (16.5 if len(value_str) > 8 else 22)
    a(
        '<text x="%.1f" y="%.1f" font-family="%s" font-size="%.1f" '
        'font-weight="700" fill="%s">%s</text>' % (tx, cy + 64, FONT, val_size, accent, _esc(value_str))
    )

    bw = cw - 24
    if len(bar_ratios) == 2:
        # Stacked pair of thin progress bars (e.g. Top-1 and Top-5 autocomplete)
        for idx, (ratio, color) in enumerate(bar_ratios):
            by = cy + 75 + idx * 7
            fill_w = max(2.0, min(1.0, ratio) * bw) if ratio > 0 else 0.0
            a('<rect x="%.1f" y="%.1f" width="%.1f" height="4.5" rx="2.2" fill="#eaeef2"/>' % (tx, by, bw))
            if fill_w > 0:
                a('<rect x="%.1f" y="%.1f" width="%.1f" height="4.5" rx="2.2" fill="%s"/>' % (tx, by, fill_w, color))
    else:
        ratio, color = bar_ratios[0]
        by = cy + 78
        fill_w = max(2.0, min(1.0, ratio) * bw) if ratio > 0 else 0.0
        a('<rect x="%.1f" y="%.1f" width="%.1f" height="7" rx="3.5" fill="#eaeef2"/>' % (tx, by, bw))
        if fill_w > 0:
            a('<rect x="%.1f" y="%.1f" width="%.1f" height="7" rx="3.5" fill="%s"/>' % (tx, by, fill_w, color))

    a(
        '<text x="%.1f" y="%.1f" font-family="%s" font-size="10.5" '
        'fill="#59636e">%s</text>' % (tx, cy + 106, FONT, _esc(subtitle))
    )


def _draw_legend(a, x, y, items):
    cur_x = x
    for label, color, dashed in items:
        dash_attr = ' stroke-dasharray="3,2"' if dashed else ""
        a(
            '<line x1="%.1f" y1="%.1f" x2="%.1f" y2="%.1f" stroke="%s" stroke-width="2.5"%s/>'
            % (cur_x, y - 3.5, cur_x + 14, y - 3.5, color, dash_attr)
        )
        a('<circle cx="%.1f" cy="%.1f" r="2.5" fill="%s"/>' % (cur_x + 7, y - 3.5, color))
        a(
            '<text x="%.1f" y="%.1f" font-family="%s" font-size="10.5" '
            'fill="#59636e">%s</text>' % (cur_x + 18, y, FONT, _esc(label))
        )
        cur_x += 26 + len(label) * 6.0


def _draw_series(a, pts, color, dashed=False, fill_grad=None, y_bottom=None, r=3.2):
    if not pts:
        return
    if fill_grad and len(pts) >= 2 and y_bottom is not None:
        a(
            '<path d="M %.1f %.1f %s L %.1f %.1f L %.1f %.1f Z" fill="url(#%s)" stroke="none"/>'
            % (
                pts[0][0],
                pts[0][1],
                " ".join("L %.1f %.1f" % (p[0], p[1]) for p in pts[1:]),
                pts[-1][0],
                y_bottom,
                pts[0][0],
                y_bottom,
                fill_grad,
            )
        )
    if len(pts) >= 2:
        dash_attr = ' stroke-dasharray="5,3"' if dashed else ""
        a(
            '<polyline points="%s" fill="none" stroke="%s" stroke-width="2.3" '
            'stroke-linejoin="round" stroke-linecap="round"%s/>'
            % (" ".join("%.1f,%.1f" % (p[0], p[1]) for p in pts), color, dash_attr)
        )
    for x, y, tip in pts:
        a(
            '<circle cx="%.1f" cy="%.1f" r="%.1f" fill="#ffffff" stroke="%s" stroke-width="2">'
            '<title>%s</title></circle>' % (x, y, r, color, _esc(tip))
        )
    lx, ly, _ = pts[-1]
    a('<circle cx="%.1f" cy="%.1f" r="4.5" fill="%s"/>' % (lx, ly, color))


def render_svg(entries, baselines=None, targets=None, corpus_repos=None):
    del targets  # reserved for future dynamic goal overrides
    snap, extra = compute_snapshot(baselines or {}, corpus_repos=corpus_repos)
    latest = entries[-1]

    nia_score = float(latest["nia"])
    nia_strict = _pick_metric(entries, snap, "nia_strict")
    corpus_avg = _pick_metric(entries, snap, "corpus_avg")
    comp1 = _pick_metric(entries, snap, "nia_comp_top1")
    comp5 = _pick_metric(entries, snap, "nia_comp_top5")
    safety = _pick_metric(entries, snap, "safety_pct")
    warm_ms = _pick_metric(entries, snap, "nia_warm_ms")
    rss_mb = _pick_metric(entries, snap, "nia_rss_mb")
    corpus_n = extra.get("corpus_count")
    if corpus_n is None:
        corpus_n = len([k for k in (baselines or {}) if k != "synth250"])

    parts = []
    a = parts.append

    a(
        '<svg xmlns="http://www.w3.org/2000/svg" width="%d" height="%d" '
        'viewBox="0 0 %d %d" role="img" '
        'aria-label="knav LSP Capability and Progress Dashboard">'
        % (W, H, W, H)
    )
    a("<title>knav LSP Capability &amp; Progress Dashboard</title>")
    a(
        "<desc>Two-panel dashboard showing knav capabilities across %d real Android/KMP "
        "repositories and trend progress through iteration %d (%s).</desc>"
        % (corpus_n, latest["iteration"], _esc(latest["date"]))
    )
    a("<defs>")
    a(
        '<linearGradient id="niaFill" x1="0" y1="0" x2="0" y2="1">'
        '<stop offset="0%" stop-color="#7F52FF" stop-opacity="0.18"/>'
        '<stop offset="100%" stop-color="#7F52FF" stop-opacity="0.01"/></linearGradient>'
    )
    a("</defs>")

    # Outer GitHub light card
    a('<rect x="0.5" y="0.5" width="%d" height="%d" rx="10" fill="#ffffff" stroke="#d0d7de" stroke-width="1"/>' % (W - 1, H - 1))

    # Top panel header (y: 16..62)
    a(
        '<text x="24" y="38" font-family="%s" font-size="18" font-weight="700" fill="#1f2328">'
        "knav &#8212; LSP Capability &amp; Progress Dashboard</text>" % FONT
    )
    sub_text = (
        "Iteration %d (%s) \u00b7 %d real Android/KMP apps + Synth250 \u00b7 "
        "source: benchmarks/baseline & docs/progress.jsonl"
        % (latest["iteration"], latest["date"], corpus_n)
    )
    a(
        '<text x="24" y="56" font-family="%s" font-size="11.5" fill="#59636e">%s</text>'
        % (FONT, _esc(sub_text))
    )

    # 5 KPI cards (y: 70..192)
    card_w, card_h, gap, card_y = 172.0, 122.0, 13.0, 70.0
    x_cards = [24.0 + i * (card_w + gap) for i in range(5)]

    strict_val = nia_strict if nia_strict is not None else nia_score
    _draw_kpi_card(
        a, x_cards[0], card_y, card_w, card_h,
        "Jump to Definition",
        "Strict Verified (Goal 95%)",
        "%.1f%%" % strict_val,
        "#1A7F37",
        [(strict_val / 95.0, "#1A7F37")],
        "Exact target, no guessing",
    )

    corpus_val = corpus_avg if corpus_avg is not None else 0.0
    _draw_kpi_card(
        a, x_cards[1], card_y, card_w, card_h,
        "%d-App Android Avg" % corpus_n,
        "Real Ecosystem (Goal 92%)",
        "%.1f%%" % corpus_val if corpus_avg is not None else "n/a",
        "#0969DA",
        [(corpus_val / 92.0, "#0969DA")],
        "%d OSS Android/KMP apps" % corpus_n,
    )

    c1_val = comp1 if comp1 is not None else 0.0
    c5_val = comp5 if comp5 is not None else 0.0
    comp_str = "%.1f%% / %.1f%%" % (c1_val, c5_val) if comp1 is not None and comp5 is not None else "n/a"
    _draw_kpi_card(
        a, x_cards[2], card_y, card_w, card_h,
        "Live Autocomplete",
        "Top-1 / Top-5 (80% / 95%)",
        comp_str,
        "#D97706",
        [(c1_val / 80.0, "#D97706"), (c5_val / 95.0, "#0969DA")],
        "Mid-typing suggestions",
    )

    safety_val = safety if safety is not None else 0.0
    _draw_kpi_card(
        a, x_cards[3], card_y, card_w, card_h,
        "Safe Rename & Uses",
        "I1\u2013I5 Checks (Goal 100%)",
        "%.1f%%" % safety_val if safety is not None else "n/a",
        "#1A7F37",
        [(safety_val / 100.0, "#1A7F37")],
        "Zero broken code",
    )

    speed_str = "%.0f ms \u00b7 %.0f MB" % (warm_ms, rss_mb) if warm_ms is not None and rss_mb is not None else "n/a"
    speed_ratio = 1.0 if warm_ms is not None and warm_ms <= 500.0 else (500.0 / warm_ms if warm_ms else 0.0)
    _draw_kpi_card(
        a, x_cards[4], card_y, card_w, card_h,
        "Speed & Memory",
        "NowInAndroid (Goal <500 ms)",
        speed_str,
        "#7F52FF",
        [(speed_ratio, "#7F52FF")],
        "Zero-JVM warm start",
    )

    # ------------------------------------------------------------------ Bottom Panel
    # Left Chart Card (x: 24..476, y: 212..542), Plot (x: 64..464)
    a('<rect x="24" y="212" width="452" height="330" rx="8" fill="#ffffff" stroke="#d0d7de" stroke-width="1"/>')
    a(
        '<text x="40" y="234" font-family="%s" font-size="13.5" font-weight="700" fill="#1f2328">'
        "Navigation &amp; Multi-App Accuracy (%%)</text>" % FONT
    )
    _draw_legend(
        a, 40, 253,
        [
            ("NIA Score", "#7F52FF", False),
            ("Strict", "#1A7F37", False),
            ("%d-App Avg" % corpus_n, "#0969DA", True),
        ],
    )

    lx0, lx_end, lx1 = 64.0, 412.0, 464.0
    ly0, ly1 = 278.0, 498.0

    left_vals = [float(e["nia"]) for e in entries]
    for k in ("nia_strict", "corpus_avg"):
        for e in entries:
            if k in e and e[k] is not None:
                left_vals.append(float(e[k]))
    l_lo, l_hi = min(left_vals), max(left_vals)
    ly_min = float(math.floor((l_lo - 1.5) / 2.0) * 2)
    ly_max = float(math.ceil(max(l_hi + 1.5, 92.5) / 2.0) * 2)
    if ly_max - ly_min < 6.0:
        ly_max = ly_min + 6.0

    it_lo = entries[0]["iteration"]
    it_hi = entries[-1]["iteration"]
    if it_hi == it_lo:
        it_hi = it_lo + 1

    def lsx(it):
        return lx0 + (it - it_lo) / float(it_hi - it_lo) * (lx_end - lx0)

    def lsy(v):
        return ly1 - (v - ly_min) / float(ly_max - ly_min) * (ly1 - ly0)

    # Y grid + ticks (2% steps)
    l_step = 2.0 if (ly_max - ly_min) <= 16.0 else 5.0
    tick = ly_min
    while tick <= ly_max + 1e-9:
        y = lsy(tick)
        a('<line x1="%.1f" y1="%.1f" x2="%.1f" y2="%.1f" stroke="#eaeef2" stroke-width="1"/>' % (lx0, y, lx1, y))
        a(
            '<text x="%.1f" y="%.1f" text-anchor="end" font-family="%s" font-size="10.5" fill="#59636e">%.0f%%</text>'
            % (lx0 - 6, y + 3.5, FONT, tick)
        )
        tick += l_step

    # 92% Goal reference line on Left Chart
    if ly_min <= 92.0 <= ly_max:
        gy = lsy(92.0)
        a(
            '<line x1="%.1f" y1="%.1f" x2="%.1f" y2="%.1f" stroke="#7F52FF" stroke-width="1" '
            'stroke-dasharray="4,4" stroke-opacity="0.45"/>' % (lx0, gy, lx_end, gy)
        )
        a(
            '<text x="%.1f" y="%.1f" font-family="%s" font-size="9.5" fill="#7F52FF">Goal 92%%</text>'
            % (lx0 + 4, gy - 4, FONT)
        )

    # X ticks on Left Chart
    xstep = 10 if it_hi - it_lo > 30 else 5
    xt = (it_lo // xstep) * xstep
    while xt <= it_hi:
        if xt >= it_lo:
            x = lsx(xt)
            a('<line x1="%.1f" y1="%.1f" x2="%.1f" y2="%.1f" stroke="#eaeef2" stroke-width="1"/>' % (x, ly0, x, ly1))
            a(
                '<text x="%.1f" y="%.1f" text-anchor="middle" font-family="%s" font-size="10.5" fill="#59636e">%d</text>'
                % (x, ly1 + 16, FONT, xt)
            )
        xt += xstep
    a('<line x1="%.1f" y1="%.1f" x2="%.1f" y2="%.1f" stroke="#d0d7de" stroke-width="1"/>' % (lx0, ly1, lx1, ly1))

    # Plot Left Chart series
    nia_pts = [
        (lsx(e["iteration"]), lsy(float(e["nia"])), "iter %d (%s): NIA %.2f%%" % (e["iteration"], e["date"], e["nia"]))
        for e in entries
    ]
    strict_pts = [
        (
            lsx(e["iteration"]),
            lsy(float(e["nia_strict"])),
            "iter %d (%s): Strict %.2f%%" % (e["iteration"], e["date"], e["nia_strict"]),
        )
        for e in entries
        if e.get("nia_strict") is not None
    ]
    corpus_pts = [
        (
            lsx(e["iteration"]),
            lsy(float(e["corpus_avg"])),
            "iter %d (%s): %d-App Avg %.2f%%" % (e["iteration"], e["date"], corpus_n, e["corpus_avg"]),
        )
        for e in entries
        if e.get("corpus_avg") is not None
    ]

    _draw_series(a, nia_pts, "#7F52FF", dashed=False, fill_grad="niaFill", y_bottom=ly1, r=2.8)
    _draw_series(a, strict_pts, "#1A7F37", dashed=False, r=3.2)
    _draw_series(a, corpus_pts, "#0969DA", dashed=True, r=3.2)

    # Endpoint callouts (Left Chart)
    l_endpoints = []
    if nia_pts:
        l_endpoints.append((nia_pts[-1][1], "%.1f%%" % entries[-1]["nia"], "#7F52FF"))
    if strict_pts:
        last_s = [e["nia_strict"] for e in entries if e.get("nia_strict") is not None][-1]
        l_endpoints.append((strict_pts[-1][1], "%.1f%%" % last_s, "#1A7F37"))
    if corpus_pts:
        last_c = [e["corpus_avg"] for e in entries if e.get("corpus_avg") is not None][-1]
        l_endpoints.append((corpus_pts[-1][1], "%.1f%%" % last_c, "#0969DA"))
    if l_endpoints:
        adj_ys = _resolve_label_ys([p[0] for p in l_endpoints], ly0 + 8, ly1 - 4, min_gap=14.0)
        for (_, text_val, col), label_y in zip(l_endpoints, adj_ys):
            a(
                '<text x="%.1f" y="%.1f" font-family="%s" font-size="11" font-weight="700" fill="%s">%s</text>'
                % (lx_end + 8, label_y + 3.5, FONT, col, _esc(text_val))
            )

    a(
        '<text x="%.1f" y="532" text-anchor="middle" font-family="%s" font-size="10.5" fill="#59636e">'
        "improvement-loop iteration</text>" % ((lx0 + lx1) / 2.0, FONT)
    )

    # Right Chart Card (x: 488..936, y: 212..542), Plot (x: 530..930)
    a('<rect x="488" y="212" width="448" height="330" rx="8" fill="#ffffff" stroke="#d0d7de" stroke-width="1"/>')
    a(
        '<text x="504" y="234" font-family="%s" font-size="13.5" font-weight="700" fill="#1f2328">'
        "Autocomplete &amp; Refactoring Safety (%%)</text>" % FONT
    )
    _draw_legend(
        a, 504, 253,
        [
            ("I1\u2013I5 Safety", "#1A7F37", False),
            ("Top-5 Comp", "#0969DA", False),
            ("Top-1 Comp", "#D97706", False),
        ],
    )

    rx0, rx_end, rx1 = 530.0, 872.0, 924.0
    ry0, ry1 = 278.0, 498.0

    wave_entries = [
        e
        for e in entries
        if any(e.get(k) is not None for k in ("safety_pct", "nia_comp_top5", "nia_comp_top1"))
    ]

    r_vals = []
    for e in wave_entries:
        for k in ("safety_pct", "nia_comp_top5", "nia_comp_top1"):
            if e.get(k) is not None:
                r_vals.append(float(e[k]))
    ry_min = 30.0 if not r_vals or min(r_vals) >= 30.0 else float(math.floor((min(r_vals) - 5.0) / 10.0) * 10)
    ry_max = 100.0

    def rsy(v):
        return ry1 - (v - ry_min) / float(ry_max - ry_min) * (ry1 - ry0)

    # Y grid + ticks (10% steps)
    tick = ry_min
    while tick <= ry_max + 1e-9:
        y = rsy(tick)
        a('<line x1="%.1f" y1="%.1f" x2="%.1f" y2="%.1f" stroke="#eaeef2" stroke-width="1"/>' % (rx0, y, rx1, y))
        a(
            '<text x="%.1f" y="%.1f" text-anchor="end" font-family="%s" font-size="10.5" fill="#59636e">%.0f%%</text>'
            % (rx0 - 6, y + 3.5, FONT, tick)
        )
        tick += 10.0

    # Target dashed lines at 95% and 80%
    for t_val, t_col, t_lbl, dy in (
        (95.0, "#0969DA", "Top-5 goal 95%", 10.5),
        (80.0, "#D97706", "Top-1 goal 80%", -3.5),
    ):
        if ry_min <= t_val <= ry_max:
            ty = rsy(t_val)
            a(
                '<line x1="%.1f" y1="%.1f" x2="%.1f" y2="%.1f" stroke="%s" stroke-width="1" '
                'stroke-dasharray="4,4" stroke-opacity="0.45"/>' % (rx0, ty, rx_end, ty, t_col)
            )
            a(
                '<text x="%.1f" y="%.1f" font-family="%s" font-size="9.5" fill="%s">%s</text>'
                % (rx0 + 4, ty + dy, FONT, t_col, _esc(t_lbl))
            )

    if wave_entries:
        w_lo = wave_entries[0]["iteration"]
        w_hi = wave_entries[-1]["iteration"]
        if w_hi == w_lo:
            w_lo = w_lo - 1
            w_hi = w_hi + 1

        def rsx(it):
            return rx0 + 14.0 + (it - w_lo) / float(w_hi - w_lo) * (rx_end - rx0 - 20.0)

        w_span = w_hi - w_lo
        w_step = 1 if w_span <= 8 else (2 if w_span <= 16 else 5)
        xt = w_lo
        while xt <= w_hi:
            x = rsx(xt)
            a('<line x1="%.1f" y1="%.1f" x2="%.1f" y2="%.1f" stroke="#eaeef2" stroke-width="1"/>' % (x, ry0, x, ry1))
            a(
                '<text x="%.1f" y="%.1f" text-anchor="middle" font-family="%s" font-size="10.5" fill="#59636e">%d</text>'
                % (x, ry1 + 16, FONT, xt)
            )
            xt += w_step

        a('<line x1="%.1f" y1="%.1f" x2="%.1f" y2="%.1f" stroke="#d0d7de" stroke-width="1"/>' % (rx0, ry1, rx1, ry1))

        safety_pts = [
            (
                rsx(e["iteration"]),
                rsy(float(e["safety_pct"])),
                "iter %d (%s): I1-I5 Safety %.2f%%" % (e["iteration"], e["date"], e["safety_pct"]),
            )
            for e in wave_entries
            if e.get("safety_pct") is not None
        ]
        comp5_pts = [
            (
                rsx(e["iteration"]),
                rsy(float(e["nia_comp_top5"])),
                "iter %d (%s): Top-5 Comp %.2f%%" % (e["iteration"], e["date"], e["nia_comp_top5"]),
            )
            for e in wave_entries
            if e.get("nia_comp_top5") is not None
        ]
        comp1_pts = [
            (
                rsx(e["iteration"]),
                rsy(float(e["nia_comp_top1"])),
                "iter %d (%s): Top-1 Comp %.2f%%" % (e["iteration"], e["date"], e["nia_comp_top1"]),
            )
            for e in wave_entries
            if e.get("nia_comp_top1") is not None
        ]

        _draw_series(a, safety_pts, "#1A7F37", dashed=False, r=3.5)
        _draw_series(a, comp5_pts, "#0969DA", dashed=False, r=3.5)
        _draw_series(a, comp1_pts, "#D97706", dashed=False, r=3.5)

        r_endpoints = []
        if safety_pts:
            last_sf = [e["safety_pct"] for e in wave_entries if e.get("safety_pct") is not None][-1]
            r_endpoints.append((safety_pts[-1][1], "%.1f%%" % last_sf, "#1A7F37"))
        if comp5_pts:
            last_c5 = [e["nia_comp_top5"] for e in wave_entries if e.get("nia_comp_top5") is not None][-1]
            r_endpoints.append((comp5_pts[-1][1], "%.1f%%" % last_c5, "#0969DA"))
        if comp1_pts:
            last_c1 = [e["nia_comp_top1"] for e in wave_entries if e.get("nia_comp_top1") is not None][-1]
            r_endpoints.append((comp1_pts[-1][1], "%.1f%%" % last_c1, "#D97706"))
        if r_endpoints:
            adj_ys = _resolve_label_ys([p[0] for p in r_endpoints], ry0 + 8, ry1 - 4, min_gap=14.0)
            for (_, text_val, col), label_y in zip(r_endpoints, adj_ys):
                a(
                    '<text x="%.1f" y="%.1f" font-family="%s" font-size="11" font-weight="700" fill="%s">%s</text>'
                    % (rx_end + 8, label_y + 3.5, FONT, col, _esc(text_val))
                )
    else:
        a('<line x1="%.1f" y1="%.1f" x2="%.1f" y2="%.1f" stroke="#d0d7de" stroke-width="1"/>' % (rx0, ry1, rx1, ry1))
        a(
            '<text x="%.1f" y="%.1f" text-anchor="middle" font-family="%s" font-size="11.5" fill="#59636e">'
            "No Wave 0+ multi-pillar points recorded yet</text>" % ((rx0 + rx1) / 2.0, (ry0 + ry1) / 2.0, FONT)
        )

    a(
        '<text x="%.1f" y="532" text-anchor="middle" font-family="%s" font-size="10.5" fill="#59636e">'
        "iteration (Wave 0+ honest yardstick)</text>" % ((rx0 + rx1) / 2.0, FONT)
    )

    a("</svg>")
    return "\n".join(parts) + "\n"


# ------------------------------------------------------------------------- readme


def _progress_bar(pct):
    filled = max(0, min(10, int(round(pct / 10.0))))
    return "`%s%s` %.1f%%" % ("\u2588" * filled, "\u2591" * (10 - filled), pct)


def render_readme_block(entries, baselines=None, corpus_repos=None):
    snap, extra = compute_snapshot(baselines or {}, corpus_repos=corpus_repos)
    first, last = entries[0], entries[-1]
    delta = last["nia"] - first["nia"]

    nia_strict = _pick_metric(entries, snap, "nia_strict", last["nia"])
    nia_types = _pick_metric(entries, snap, "nia_types")
    nia_calls = _pick_metric(entries, snap, "nia_calls")
    nia_members = _pick_metric(entries, snap, "nia_members")
    nia_named_args = _pick_metric(entries, snap, "nia_named_args")
    comp1 = _pick_metric(entries, snap, "nia_comp_top1")
    comp5 = _pick_metric(entries, snap, "nia_comp_top5")
    dot_pct = extra.get("zero_prefix_member_pct")
    safety = _pick_metric(entries, snap, "safety_pct")
    safety_passed = extra.get("safety_passed")
    safety_total = extra.get("safety_total")
    corpus_avg = _pick_metric(entries, snap, "corpus_avg")
    corpus_strict = _pick_metric(entries, snap, "corpus_strict_avg")
    corpus_n = extra.get("corpus_count")
    if corpus_n is None:
        corpus_n = len([k for k in (baselines or {}) if k != "synth250"])
    synth = _pick_metric(entries, snap, "synth250")
    synth_clause = "Synth250 holds at **%.2f**." % synth if synth is not None else "Synth250: **-**."
    warm_ms = _pick_metric(entries, snap, "nia_warm_ms")
    rss_mb = _pick_metric(entries, snap, "nia_rss_mb")
    def_p95 = extra.get("def_p95_ms")
    inc_p95 = extra.get("inc_edit_p95_ms")

    lines = [
        START,
        "<!-- generated by scripts/update-progress.py from docs/progress.jsonl and benchmarks/baseline/*.json - do not edit by hand -->",
        "",
        "![knav capability and progress dashboard](docs/assets/knav-progress.svg)",
        "",
        "**NowInAndroid KNAV Score: %.2f -> %.2f** (%+.2f) over %d recorded points across %d loop "
        "iterations (start %s, latest %s). %s"
        % (
            first["nia"],
            last["nia"],
            delta,
            len(entries),
            last["iteration"],
            first["date"],
            last["date"],
            synth_clause,
        ),
        "",
        "### LSP Capability Scorecard (What Works & What's Improving)",
        "",
        "| Key LSP Functionality | What It Means in Your Editor | Today | Goal | Progress |",
        "| --- | --- | ---: | ---: | --- |",
    ]

    # 1. Jump to Definition (Strict)
    breakdown = ""
    if all(v is not None for v in (nia_types, nia_calls, nia_members, nia_named_args)):
        breakdown = " *(Types %.1f%%, Calls %.1f%%, Members %.1f%%, Named Args %.1f%%)*" % (
            nia_types, nia_calls, nia_members, nia_named_args
        )
    lines.append(
        "| **Jump to Definition (`Strict`)** | *Cmd-Click a class, function, Compose tag, or XML `R.string` and land on the exact right symbol without guessing*%s | **%.1f%%** | 95.0%% | %s |"
        % (breakdown, nia_strict, _progress_bar(nia_strict))
    )

    # 2. Live Typing Autocomplete (Top-1 / Top-5)
    if comp1 is not None and comp5 is not None:
        comp_today = "**%.1f%%** / %.1f%%" % (comp1, comp5)
        comp_prog = "%s (Top-1)" % _progress_bar(comp1)
    else:
        comp_today = "-"
        comp_prog = "-"
    lines.append(
        "| **Live Typing Autocomplete (Top-1 / Top-5)** | *While typing half a word, the exact symbol you want appears at #1 (or in the Top 5) with no lookahead cheating* | %s | 80%% / 95%% | %s |"
        % (comp_today, comp_prog)
    )

    # 3. Dot-Menu Suggestions (expr.)
    if dot_pct is not None:
        dot_today = "**%.1f%%**" % dot_pct
        dot_prog = _progress_bar(dot_pct)
    else:
        dot_today = "-"
        dot_prog = "-"
    lines.append(
        "| **Dot-Menu Suggestions (`expr.`)** | *Pressing `.` after an object shows the right methods/properties immediately* | %s | 75.0%% | %s |"
        % (dot_today, dot_prog)
    )

    # 4. Find All Uses & Safe Rename
    if safety is not None:
        counts_note = (
            " *(%s / %s `I1`\u2013`I5` checks across %d repos)*"
            % (f"{safety_passed:,}", f"{safety_total:,}", len(baselines))
            if safety_passed is not None and safety_total is not None
            else ""
        )
        safe_today = "**%.1f%%**" % safety
        safe_prog = _progress_bar(safety)
    else:
        counts_note = ""
        safe_today = "-"
        safe_prog = "-"
    lines.append(
        "| **Find All Uses & Safe Rename** | *Renaming a symbol or finding all callers across Kotlin, Java, and Android XML catches every real reference without breaking code*%s | %s | 100.0%% | %s |"
        % (counts_note, safe_today, safe_prog)
    )

    # 5. Multi-App Android Compatibility
    if corpus_avg is not None:
        strict_note = " *(Strict %.1f%%)*" % corpus_strict if corpus_strict is not None else ""
        corp_today = "**%.1f%%**%s" % (corpus_avg, strict_note)
        corp_prog = _progress_bar(corpus_avg)
    else:
        corp_today = "-"
        corp_prog = "-"
    lines.append(
        "| **Multi-App Android Compatibility** | *Out-of-the-box accuracy across %d real open-source Android, Compose, Java-interop, and KMP repositories* | %s | 92.0%% | %s |"
        % (corpus_n, corp_today, corp_prog)
    )

    # 6. Instant Speed & Memory
    if warm_ms is not None and rss_mb is not None:
        lat_bits = []
        if def_p95 is not None:
            lat_bits.append("Def p95 %.1f ms" % def_p95)
        if inc_p95 is not None:
            lat_bits.append("Edit p95 %.1f ms" % inc_p95)
        lat_note = " *(%s)*" % ", ".join(lat_bits) if lat_bits else ""
        spd_today = "**%.0f ms** \u00b7 **%.0f MB**%s" % (warm_ms, rss_mb, lat_note)
        within_budget = warm_ms <= 500.0 and rss_mb <= 400.0
        spd_pct = 100.0 if within_budget else min(100.0, 500.0 / max(warm_ms, 1.0) * 100.0)
        spd_prog = "`%s` %s" % ("\u2588" * 10 if within_budget else "\u2588" * int(round(spd_pct / 10.0)) + "\u2591" * (10 - int(round(spd_pct / 10.0))), "Within budget" if within_budget else "%.0f%%" % spd_pct)
    else:
        spd_today = "-"
        spd_prog = "-"
    lines.append(
        "| **Instant Speed & Memory** | *Zero-JVM warm startup, Go-to-Def p95, live edit p95, and RAM usage on NowInAndroid* | %s | <500 ms \u00b7 <400 MB | %s |"
        % (spd_today, spd_prog)
    )

    lines += [
        "",
        "<details>",
        "<summary>Recorded iteration milestones</summary>",
        "",
        "| Iteration | Date | NowInAndroid | Delta | Strict | %d-App Avg | Comp Top-1 | Note |" % corpus_n,
        "| ---: | --- | ---: | ---: | ---: | ---: | ---: | --- |",
    ]
    prev = None
    for e in entries:
        d = "-" if prev is None else "%+.2f" % (e["nia"] - prev)
        s_str = "**%.2f**" % e["nia_strict"] if e.get("nia_strict") is not None else "-"
        c_str = "**%.2f**" % e["corpus_avg"] if e.get("corpus_avg") is not None else "-"
        c1_str = "%.1f%%" % e["nia_comp_top1"] if e.get("nia_comp_top1") is not None else "-"
        lines.append(
            "| %d | %s | **%.2f** | %s | %s | %s | %s | %s |"
            % (e["iteration"], e["date"], e["nia"], d, s_str, c_str, c1_str, e.get("note", ""))
        )
        prev = e["nia"]
    lines += ["", "</details>", END]
    return "\n".join(lines)


def render_performance_block(baselines, targets):
    if not baselines:
        return None

    def _knav_score(item):
        return float(item[1].get("resolution", {}).get("score", {}).get("knav_score", 0.0))

    sorted_repos = sorted(baselines.items(), key=lambda kv: (-_knav_score(kv), kv[0]))

    lines = [
        PERF_START,
        "<!-- generated by scripts/update-progress.py from benchmarks/baseline/*.json and benchmarks/targets.json - do not edit by hand -->",
        "",
        "Measured on Apple Silicon across twelve real-world Android / Kotlin / Compose / KMP repositories plus a generated 250-module monorepo:",
        "",
        "| Target Workspace | Ecosystem | Modules | Files | Binary Classes | KNAV Score | Completion Top-1 / Top-5 | Warm Startup | RSS | Go-to-Def p95 |",
        "| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]

    for key, r in sorted_repos:
        meta = REPO_META.get(key)
        ws_label = meta[0] if meta else "**%s**" % key.title()
        eco = meta[2] if meta else "Kotlin / Android"
        modules = int(r.get("modules", 0))
        files = int(r.get("files", 0))
        bin_cls = int(r.get("binary_classes", 0))
        knav = float(r.get("resolution", {}).get("score", {}).get("knav_score", 0.0))
        comp = r.get("completion", {})
        c1 = float(comp.get("top1_pct", 0.0))
        c5 = float(comp.get("top5_pct", 0.0))
        warm = float(r.get("warm_index_ms", 0.0))
        rss = float(r.get("rss_mb", 0.0))
        def_p95 = float(r.get("definition", {}).get("p95_ms", 0.0))
        lines.append(
            "| %s | %s | %s | %s | %s | **%.2f** | **%.1f%%** / %.1f%% | **%.0f ms** | %.0f MB | %.2f ms |"
            % (ws_label, eco, f"{modules:,}", f"{files:,}", f"{bin_cls:,}", knav, c1, c5, warm, rss, def_p95)
        )

    lines += [
        "",
        "Reproduce with `./scripts/bench-corpus.sh` and `./scripts/run-regression.sh`.",
        "",
        "### Targets",
        "",
        "The ratchet stops regressions; the ladder points at the next hole. Every benchmark run prints",
        "the same table live (`knav bench <root> --ratchet <baseline> --targets benchmarks/targets.json`).",
        "Sorted by gap to target.",
        "",
        "| Workspace | KNAV Score | Target | Gap | Bottleneck | Completion top-1 | Top-1 target |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]

    target_rows = []
    for key, r in baselines.items():
        meta = REPO_META.get(key)
        plain_name = meta[1] if meta else key.title()
        sc = r.get("resolution", {}).get("score", {})
        knav = float(sc.get("knav_score", 0.0))
        bn_bucket = sc.get("bottleneck_bucket", "-")
        bn_val = float(sc.get("bottleneck", 0.0))
        c1 = float(r.get("completion", {}).get("top1_pct", 0.0))
        t_info = targets.get(key, {})
        t_score = float(t_info.get("score", knav))
        t_c1 = float(t_info.get("completion_top1", c1))
        gap = t_score - knav
        target_rows.append((gap, key, plain_name, knav, t_score, bn_bucket, bn_val, c1, t_c1))

    target_rows.sort(key=lambda row: (-row[0], row[1]))
    for gap, _key, plain_name, knav, t_score, bn_bucket, bn_val, c1, t_c1 in target_rows:
        lines.append(
            "| %s | **%.2f** | %.2f | %+.2f | %s %.1f | %.1f%% | %.1f%% |"
            % (plain_name, knav, t_score, gap, bn_bucket, bn_val, c1, t_c1)
        )

    lines.append(PERF_END)
    return "\n".join(lines)


def replace_block(readme, start_marker, end_marker, block, required=True):
    if start_marker not in readme or end_marker not in readme:
        if required:
            raise SystemExit("README.md is missing the %s / %s markers" % (start_marker, end_marker))
        return readme
    head, rest = readme.split(start_marker, 1)
    _, tail = rest.split(end_marker, 1)
    return head + block + tail


# --------------------------------------------------------------------------- main


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--data", default=DATA)
    p.add_argument("--readme", default=README)
    p.add_argument("--svg", default=SVG)
    p.add_argument("--baselines-dir", default=BASELINES_DIR)
    p.add_argument("--targets", default=TARGETS)
    p.add_argument("--corpus-lock", default=CORPUS_LOCK)
    p.add_argument("--append", action="store_true", help="append a measurement before rendering")
    p.add_argument(
        "--nia",
        type=float,
        help="NowInAndroid KNAV Score for --append (default: benchmarks/baseline/nowinandroid.json)",
    )
    p.add_argument(
        "--synth",
        type=float,
        help="synth250 KNAV Score for --append (default: benchmarks/baseline/synth250.json)",
    )
    p.add_argument("--iteration", type=int, help="iteration number for --append (default: last + 1)")
    p.add_argument("--date", help="ISO date for --append (default: today)")
    p.add_argument("--note", default="", help="one-line note for --append")
    p.add_argument("--allow-down", action="store_true", help="permit appending a lower score")
    p.add_argument("--check", action="store_true", help="exit 1 if rendering would change a file")
    args = p.parse_args(argv)

    baselines = load_baselines(args.baselines_dir)
    targets = load_targets(args.targets)
    corpus_repos = load_corpus_lock(args.corpus_lock)

    if args.append:
        entries = append_entry(args.data, args, baselines)
    else:
        entries = load_entries(args.data)

    if args.check:
        problems = head_disagreements(entries, baselines)
        if problems:
            for problem in problems:
                print("progress head disagrees with the baselines: %s" % problem, file=sys.stderr)
            return 1

    svg = render_svg(entries, baselines=baselines, targets=targets, corpus_repos=corpus_repos)
    with open(args.readme, encoding="utf-8") as fh:
        readme = fh.read()

    new_readme = replace_block(
        readme, START, END, render_readme_block(entries, baselines=baselines, corpus_repos=corpus_repos), required=True
    )
    perf_block = render_performance_block(baselines, targets)
    if perf_block is not None:
        new_readme = replace_block(new_readme, PERF_START, PERF_END, perf_block, required=False)

    old_svg = ""
    if os.path.exists(args.svg):
        with open(args.svg, encoding="utf-8") as fh:
            old_svg = fh.read()

    if args.check:
        stale = []
        if old_svg != svg:
            stale.append(args.svg)
        if new_readme != readme:
            stale.append(args.readme)
        if stale:
            print("stale (run scripts/update-progress.py): %s" % ", ".join(stale))
            return 1
        print("progress graph is up to date")
        return 0

    svg_dir = os.path.dirname(os.path.abspath(args.svg))
    if svg_dir:
        os.makedirs(svg_dir, exist_ok=True)
    with open(args.svg, "w", encoding="utf-8") as fh:
        fh.write(svg)
    if new_readme != readme:
        with open(args.readme, "w", encoding="utf-8") as fh:
            fh.write(new_readme)
    print("rendered %s (%d points) and updated %s" % (args.svg, len(entries), args.readme))
    return 0


if __name__ == "__main__":
    sys.exit(main())
