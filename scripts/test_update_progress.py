#!/usr/bin/env python3
"""Regression tests for scripts/update-progress.py (#543).

The dashboard must publish only numbers the recorded baselines support:
explicit --nia/--synth values beyond TOL_SCORE are rejected, omitted values
default to the baselines, corpus_count comes from benchmarks/corpus.lock.json,
and --check fails when the progress log head disagrees with a baseline.

Run with: python3 scripts/test_update_progress.py
"""

from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import os
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "update-progress.py")


def _load_module():
    spec = importlib.util.spec_from_file_location("update_progress", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


up = _load_module()

NIA = 88.06
SYNTH = 100.0


def nia_baseline(knav=NIA, strict=86.79):
    return {
        "format_version": 1,
        "report": {
            "modules": 100,
            "files": 1000,
            "binary_classes": 5000,
            "resolution": {
                "score": {"knav_score": knav, "bottleneck": 81.52, "bottleneck_bucket": "members"},
                "strict_knav_score": strict,
                "strict_buckets": {
                    "types": {"pct": 89.66},
                    "calls": {"pct": 88.02},
                    "members": {"pct": 77.48},
                    "named_args": {"pct": 92.01},
                },
            },
            "completion": {"top1_pct": 57.75, "top5_pct": 68.5, "zero_prefix_member_pct": 25.0},
            "invariants": {"invariants": []},
            "warm_index_ms": 203.26,
            "rss_mb": 283.75,
            "definition": {"p95_ms": 1.21},
            "incremental_edit": {"p95_ms": 3.01},
        },
    }


def synth_baseline(knav=SYNTH):
    return {
        "format_version": 1,
        "report": {
            "resolution": {"score": {"knav_score": knav}, "strict_knav_score": knav},
            "completion": {"top1_pct": 68.25, "top5_pct": 71.75},
            "invariants": {"invariants": []},
        },
    }


class ProgressDashboardTest(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.root = self._tmp.name
        self.baselines_dir = os.path.join(self.root, "baseline")
        os.makedirs(self.baselines_dir)
        self.data = os.path.join(self.root, "progress.jsonl")
        self.readme = os.path.join(self.root, "README.md")
        self.svg = os.path.join(self.root, "progress.svg")
        self.corpus_lock = os.path.join(self.root, "corpus.lock.json")
        self.targets = os.path.join(self.root, "targets.json")

        self.write_json(os.path.join(self.baselines_dir, "nowinandroid.json"), nia_baseline())
        self.write_json(os.path.join(self.baselines_dir, "synth250.json"), synth_baseline())
        self.write_json(self.corpus_lock, {"repos": {"alpha": "1", "beta": "2", "gamma": "3"}})
        self.write_json(self.targets, {"repos": {}})
        with open(self.readme, "w", encoding="utf-8") as fh:
            fh.write("# fixture\n\n<!-- progress:start -->\nold\n<!-- progress:end -->\n")
        self.write_entry({"iteration": 1, "date": "2026-01-01", "nia": NIA, "synth250": SYNTH})

    def tearDown(self):
        self._tmp.cleanup()

    # ------------------------------------------------------------------ helpers

    def write_json(self, path, payload):
        with open(path, "w", encoding="utf-8") as fh:
            json.dump(payload, fh)

    def write_entry(self, entry):
        with open(self.data, "w", encoding="utf-8") as fh:
            fh.write(json.dumps(entry) + "\n")

    def entries(self):
        return up.load_entries(self.data)

    def baselines(self):
        return up.load_baselines(self.baselines_dir)

    def corpus_repos(self):
        return up.load_corpus_lock(self.corpus_lock)

    def base_args(self):
        return [
            "--data", self.data,
            "--readme", self.readme,
            "--svg", self.svg,
            "--baselines-dir", self.baselines_dir,
            "--targets", self.targets,
            "--corpus-lock", self.corpus_lock,
        ]

    def run_main(self, *argv):
        out = io.StringIO()
        try:
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
                code = up.main(list(argv))
        except SystemExit as exc:
            if isinstance(exc.code, int):
                code = exc.code
            else:
                out.write("%s\n" % (exc.code or ""))
                code = 1
        return code, out.getvalue()

    def append(self, *extra):
        return self.run_main(*self.base_args(), "--append", *extra)

    def check(self):
        return self.run_main(*self.base_args(), "--check")

    # -------------------------------------------------------------------- tests

    def test_append_rejects_nia_beyond_tolerance(self):
        code, out = self.append("--nia", "%.2f" % (NIA + 1.0))
        self.assertNotEqual(code, 0, out)
        self.assertIn("refusing to append NIA", out)
        self.assertEqual(len(self.entries()), 1, "a rejected value must not be written")

    def test_append_rejects_synth_beyond_tolerance(self):
        code, out = self.append("--synth", "%.2f" % (SYNTH - 1.0))
        self.assertNotEqual(code, 0, out)
        self.assertIn("refusing to append Synth250", out)
        self.assertEqual(len(self.entries()), 1)

    def test_append_accepts_value_within_tolerance(self):
        code, out = self.append("--nia", "%.2f" % (NIA + 0.2))
        self.assertEqual(code, 0, out)
        self.assertAlmostEqual(self.entries()[-1]["nia"], NIA + 0.2, places=2)

    def test_append_defaults_nia_and_synth_from_baselines(self):
        code, out = self.append("--note", "legit")
        self.assertEqual(code, 0, out)
        head = self.entries()[-1]
        self.assertEqual(head["nia"], NIA)
        self.assertEqual(head["synth250"], SYNTH)

    def test_append_omits_synth_when_no_baseline_or_flag(self):
        os.remove(os.path.join(self.baselines_dir, "synth250.json"))
        code, out = self.append()
        self.assertEqual(code, 0, out)
        self.assertNotIn("synth250", self.entries()[-1])

    def test_readme_never_invents_synth(self):
        os.remove(os.path.join(self.baselines_dir, "synth250.json"))
        self.write_entry({"iteration": 1, "date": "2026-01-01", "nia": NIA})
        block = up.render_readme_block(
            self.entries(), baselines=self.baselines(), corpus_repos=self.corpus_repos()
        )
        self.assertNotIn("100.00", block)
        self.assertIn("Synth250: **-**.", block)

    def test_readme_uses_synth_from_baseline(self):
        self.write_entry({"iteration": 1, "date": "2026-01-01", "nia": NIA})
        block = up.render_readme_block(
            self.entries(), baselines=self.baselines(), corpus_repos=self.corpus_repos()
        )
        self.assertIn("Synth250 holds at **100.00**.", block)

    def test_corpus_count_comes_from_lock_not_baselines(self):
        block = up.render_readme_block(
            self.entries(), baselines=self.baselines(), corpus_repos=self.corpus_repos()
        )
        # Only one real baseline exists, but the lock pins three repositories.
        self.assertIn("across 3 real open-source", block)
        self.assertIn("3-App Avg", block)
        self.assertNotIn("12-App Avg", block)

    def test_pick_metric_prefers_baseline_snapshot(self):
        entries = [{"iteration": 1, "date": "2026-01-01", "nia": NIA, "nia_strict": 10.0}]
        self.assertEqual(up._pick_metric(entries, {"nia_strict": 86.79}, "nia_strict"), 86.79)
        self.assertEqual(up._pick_metric(entries, {}, "nia_strict"), 10.0)

    def test_check_passes_after_legitimate_append(self):
        code, out = self.append("--note", "legit")
        self.assertEqual(code, 0, out)
        code, out = self.check()
        self.assertEqual(code, 0, out)

    def test_check_fails_when_head_nia_disagrees(self):
        self.write_entry({"iteration": 1, "date": "2026-01-01", "nia": NIA + 1.0})
        code, out = self.check()
        self.assertEqual(code, 1, out)
        self.assertIn("progress head disagrees with the baselines", out)
        self.assertIn("NIA", out)

    def test_check_fails_when_head_synth_disagrees(self):
        self.write_entry({"iteration": 1, "date": "2026-01-01", "nia": NIA, "synth250": SYNTH - 1.0})
        code, out = self.check()
        self.assertEqual(code, 1, out)
        self.assertIn("Synth250", out)

    def test_check_tolerates_head_within_tolerance(self):
        self.write_entry({"iteration": 1, "date": "2026-01-01", "nia": NIA + 0.2, "synth250": SYNTH})
        code, out = self.run_main(*self.base_args())
        self.assertEqual(code, 0, out)
        code, out = self.check()
        self.assertEqual(code, 0, out)


if __name__ == "__main__":
    unittest.main()
