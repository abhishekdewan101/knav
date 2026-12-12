#!/usr/bin/env python3
"""Render the README progress graph from docs/progress.jsonl.

The progress log is the single source of truth: one JSON object per recorded
measurement (``iteration``, ``date``, ``nia`` KNAV Score, optional ``synth250``
and ``note``). This script renders it into

  * ``docs/assets/knav-progress.svg`` - the line chart shown in the README
  * the block between ``<!-- progress:start -->`` and ``<!-- progress:end -->``
    in ``README.md`` - the chart embed plus the milestone table

Usage:
  python3 scripts/update-progress.py
  python3 scripts/update-progress.py --append --nia 87.90 --synth 100.0 \
      --note "wave 53: ..."
  python3 scripts/update-progress.py --check   # non-zero if files are stale

The loop protocol (docs/IMPROVEMENT_LOOP.md, docs/HANDOFF_LOOP.md) asks for an
``--append`` plus a render after every iteration, so the README stays current.
Appending a lower score is refused unless ``--allow-down`` is given: like the
benchmark ratchet, the recorded progress should only move up on purpose.
"""

from __future__ import annotations

import argparse
import datetime as _dt
import html
import json
import os
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DATA = os.path.join(ROOT, "docs", "progress.jsonl")
README = os.path.join(ROOT, "README.md")
SVG = os.path.join(ROOT, "docs", "assets", "knav-progress.svg")

START = "<!-- progress:start -->"
END = "<!-- progress:end -->"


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


def append_entry(path, args):
    entries = load_entries(path) if os.path.exists(path) else []
    last = entries[-1] if entries else None
    nia = args.nia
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
    if args.synth is not None:
        entry["synth250"] = round(args.synth, 2)
    if args.note:
        entry["note"] = args.note
    with open(path, "a", encoding="utf-8") as fh:
        fh.write(json.dumps(entry, ensure_ascii=False) + "\n")
    print("appended: %s" % json.dumps(entry, ensure_ascii=False))
    return load_entries(path)


# ---------------------------------------------------------------------------- svg

W, H = 960, 420
X0, X1, Y0, Y1 = 76, 920, 88, 348


def _esc(text):
    return html.escape(str(text), quote=True)


def render_svg(entries):
    values = [e["nia"] for e in entries]
    lo, hi = min(values), max(values)
    pad = max(0.1, (hi - lo) * 0.18)
    ymin = (int((lo - pad) * 10)) / 10.0  # one decimal, rounded down
    ymax = (int((hi + pad) * 10) + 1) / 10.0
    it_lo = min(e["iteration"] for e in entries)
    it_hi = max(e["iteration"] for e in entries)
    if it_hi == it_lo:
        it_hi = it_lo + 1

    def sx(it):
        return X0 + (it - it_lo) / float(it_hi - it_lo) * (X1 - X0)

    def sy(v):
        return Y1 - (v - ymin) / float(ymax - ymin) * (Y1 - Y0)

    span = ymax - ymin
    step = 0.2 if span <= 2.0 else 0.5
    tick = (int(ymin / step) + 1) * step
    yticks = []
    while tick <= ymax + 1e-9:
        yticks.append(round(tick, 10))
        tick += step

    parts = []
    a = parts.append
    a(
        '<svg xmlns="http://www.w3.org/2000/svg" width="%d" height="%d" '
        'viewBox="0 0 %d %d" role="img" '
        'aria-label="knav NowInAndroid KNAV Score over improvement-loop iterations">'
        % (W, H, W, H)
    )
    a("<title>knav progress: NowInAndroid KNAV Score</title>")
    a("<desc>Line chart of the recorded NowInAndroid KNAV Score across improvement-loop iterations, "
      "from %.2f at loop start to %.2f at iteration %d.</desc>"
      % (values[0], values[-1], entries[-1]["iteration"]))
    a("<defs>")
    a('<linearGradient id="fill" x1="0" y1="0" x2="0" y2="1">'
      '<stop offset="0%" stop-color="#7F52FF" stop-opacity="0.28"/>'
      '<stop offset="100%" stop-color="#7F52FF" stop-opacity="0.02"/></linearGradient>')
    a("</defs>")
    a('<rect width="%d" height="%d" fill="#ffffff"/>' % (W, H))
    a('<text x="%d" y="38" font-family="Inter, Segoe UI, Helvetica, Arial, sans-serif" '
      'font-size="20" font-weight="700" fill="#1f2328">knav progress</text>' % X0)
    a('<text x="%d" y="60" font-family="Inter, Segoe UI, Helvetica, Arial, sans-serif" '
      'font-size="13" fill="#59636e">NowInAndroid KNAV Score, recorded across improvement-loop iterations'
      ' &#183; source: docs/progress.jsonl</text>' % X0)

    # grid + y axis
    for v in yticks:
        y = sy(v)
        a('<line x1="%d" y1="%.1f" x2="%d" y2="%.1f" stroke="#eaeef2" stroke-width="1"/>' % (X0, y, X1, y))
        a('<text x="%d" y="%.1f" text-anchor="end" font-family="Inter, Segoe UI, Helvetica, Arial, sans-serif" '
          'font-size="12" fill="#59636e">%.1f</text>' % (X0 - 10, y + 4, v))

    # x axis
    xstep = 5 if it_hi - it_lo <= 60 else 10
    t = (int(it_lo / xstep)) * xstep
    while t <= it_hi:
        if t >= it_lo:
            x = sx(t)
            a('<line x1="%.1f" y1="%d" x2="%.1f" y2="%d" stroke="#eaeef2" stroke-width="1"/>' % (x, Y0, x, Y1))
            a('<text x="%.1f" y="%d" text-anchor="middle" font-family="Inter, Segoe UI, Helvetica, Arial, sans-serif" '
              'font-size="12" fill="#59636e">%d</text>' % (x, Y1 + 22, t))
        t += xstep

    a('<line x1="%d" y1="%d" x2="%d" y2="%d" stroke="#d0d7de" stroke-width="1"/>' % (X0, Y1, X1, Y1))

    pts = [(sx(e["iteration"]), sy(e["nia"])) for e in entries]
    a('<path d="M %.1f %.1f %s L %.1f %d L %.1f %d Z" fill="url(#fill)" stroke="none"/>'
      % (pts[0][0], pts[0][1], " ".join("L %.1f %.1f" % p for p in pts[1:]), pts[-1][0], Y1, pts[0][0], Y1))
    a('<polyline points="%s" fill="none" stroke="#7F52FF" stroke-width="2.5" '
      'stroke-linejoin="round" stroke-linecap="round"/>'
      % " ".join("%.1f,%.1f" % p for p in pts))
    for (x, y), e in zip(pts, entries):
        a('<circle cx="%.1f" cy="%.1f" r="3.6" fill="#ffffff" stroke="#7F52FF" stroke-width="2">'
          '<title>iteration %d (%s): %.2f</title></circle>' % (x, y, e["iteration"], e["date"], e["nia"]))

    # end-point callout
    lx, ly = pts[-1]
    a('<circle cx="%.1f" cy="%.1f" r="5" fill="#7F52FF"/>' % (lx, ly))
    a('<text x="%.1f" y="%.1f" text-anchor="end" font-family="Inter, Segoe UI, Helvetica, Arial, sans-serif" '
      'font-size="13" font-weight="700" fill="#7F52FF">%.2f</text>' % (lx - 10, ly - 10, values[-1]))
    a('<text x="%.1f" y="%.1f" font-family="Inter, Segoe UI, Helvetica, Arial, sans-serif" '
      'font-size="13" font-weight="700" fill="#1f2328">%.2f</text>' % (pts[0][0] + 8, pts[0][1] - 10, values[0]))

    a('<text x="%.1f" y="%d" text-anchor="middle" font-family="Inter, Segoe UI, Helvetica, Arial, sans-serif" '
      'font-size="12" fill="#59636e">improvement-loop iteration</text>' % ((X0 + X1) / 2.0, H - 14))
    a('<text x="18" y="%.1f" text-anchor="middle" transform="rotate(-90 18 %.1f)" '
      'font-family="Inter, Segoe UI, Helvetica, Arial, sans-serif" font-size="12" fill="#59636e">'
      'KNAV Score (NowInAndroid)</text>' % ((Y0 + Y1) / 2.0, (Y0 + Y1) / 2.0))
    a("</svg>")
    return "\n".join(parts) + "\n"


# ------------------------------------------------------------------------- readme


def render_readme_block(entries):
    first, last = entries[0], entries[-1]
    delta = last["nia"] - first["nia"]
    lines = [
        START,
        "<!-- generated by scripts/update-progress.py from docs/progress.jsonl - do not edit by hand -->",
        "",
        "![knav progress: NowInAndroid KNAV Score over improvement-loop iterations](docs/assets/knav-progress.svg)",
        "",
        "**NowInAndroid KNAV Score: %.2f -> %.2f** (%+.2f) over %d recorded points across %d loop "
        "iterations (start %s, latest %s). synth250 holds at **%.2f**."
        % (first["nia"], last["nia"], delta, len(entries), last["iteration"],
           first["date"], last["date"], last.get("synth250", 100.0)),
        "",
        "<details>",
        "<summary>Recorded milestones</summary>",
        "",
        "| Iteration | Date | NowInAndroid | Delta | Note |",
        "| ---: | --- | ---: | ---: | --- |",
    ]
    prev = None
    for e in entries:
        d = "-" if prev is None else "%+.2f" % (e["nia"] - prev)
        lines.append("| %d | %s | **%.2f** | %s | %s |"
                     % (e["iteration"], e["date"], e["nia"], d, e.get("note", "")))
        prev = e["nia"]
    lines += ["", "</details>", END]
    return "\n".join(lines)


def replace_block(readme, block):
    if START not in readme or END not in readme:
        raise SystemExit("README.md is missing the %s / %s markers" % (START, END))
    head, rest = readme.split(START, 1)
    _, tail = rest.split(END, 1)
    return head + block + tail


# --------------------------------------------------------------------------- main


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--data", default=DATA)
    p.add_argument("--readme", default=README)
    p.add_argument("--svg", default=SVG)
    p.add_argument("--append", action="store_true", help="append a measurement before rendering")
    p.add_argument("--nia", type=float, help="NowInAndroid KNAV Score for --append")
    p.add_argument("--synth", type=float, help="synth250 KNAV Score for --append")
    p.add_argument("--iteration", type=int, help="iteration number for --append (default: last + 1)")
    p.add_argument("--date", help="ISO date for --append (default: today)")
    p.add_argument("--note", default="", help="one-line note for --append")
    p.add_argument("--allow-down", action="store_true", help="permit appending a lower score")
    p.add_argument("--check", action="store_true", help="exit 1 if rendering would change a file")
    args = p.parse_args(argv)

    if args.append:
        if args.nia is None:
            p.error("--append needs --nia")
        entries = append_entry(args.data, args)
    else:
        entries = load_entries(args.data)

    svg = render_svg(entries)
    with open(args.readme, encoding="utf-8") as fh:
        readme = fh.read()
    new_readme = replace_block(readme, render_readme_block(entries))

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

    os.makedirs(os.path.dirname(args.svg), exist_ok=True)
    with open(args.svg, "w", encoding="utf-8") as fh:
        fh.write(svg)
    if new_readme != readme:
        with open(args.readme, "w", encoding="utf-8") as fh:
            fh.write(new_readme)
    print("rendered %s (%d points) and updated %s" % (args.svg, len(entries), args.readme))
    return 0


if __name__ == "__main__":
    sys.exit(main())
