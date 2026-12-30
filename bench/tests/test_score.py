"""Tests for judge.py and score.py that call no model.

Run: python3 -m unittest discover bench/tests
"""

import json
import os
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))
import judge  # noqa: E402
import score  # noqa: E402


class FakeJudge(judge.Judge):
    """Says yes when the finding text contains a marker listed for the golden comment.

    `table` maps a golden comment to the markers that match it.
    """

    def __init__(self, name, table, model="fake-1", fail_on=()):
        self.name = name
        self.model = model
        self.table = table
        self.fail_on = set(fail_on)
        self.calls = 0

    def decide(self, golden, candidates, mode="batch"):
        self.calls += 1
        out = {}
        for gi, g in enumerate(golden):
            for ci, c in enumerate(candidates):
                if any(marker in c for marker in self.fail_on):
                    continue
                out[(gi, ci)] = {"match": any(m in c for m in self.table.get(g, ())), "confidence": 1.0}
        return out, [{"input_tokens": 10, "output_tokens": 2}]


def finding(title, file="a.py", start=1, end=None):
    return {"title": title, "file": file, "line_start": start, "line_end": end or start,
            "body": "body of " + title, "severity": "high"}


def write_result(rundir, single, case_id, findings=None, ok=True, **extra):
    path = Path(rundir) / single
    path.mkdir(parents=True, exist_ok=True)
    data = {"ok": ok, "findings": findings or [], "seconds": 10.0, "verdict": "block",
            "usage": {"input_tokens": 100, "output_tokens": 10, "cached_input_tokens": 50}}
    data.update(extra)
    (path / f"{case_id}.json").write_text(json.dumps(data))


CASES = {
    "c1": {"id": "c1", "golden": [
        {"id": "g1", "comment": "GOLD-ONE", "severity": "High", "category": "bug"},
        {"id": "g2", "comment": "GOLD-TWO", "severity": "Low", "category": "perf"},
    ]},
    "c2": {"id": "c2", "golden": [
        {"id": "g1", "comment": "GOLD-THREE", "severity": "High", "category": "bug"},
    ]},
}
TABLE = {"GOLD-ONE": ["one"], "GOLD-TWO": ["two"], "GOLD-THREE": ["three"]}


class RunDirTest(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.rundir = Path(self._tmp.name)
        self.addCleanup(self._tmp.cleanup)

    def run_score(self, judges=None, **kw):
        judges = judges or [FakeJudge("gpt", TABLE), FakeJudge("claude", TABLE, model="fake-2")]
        return score.score(CASES, self.rundir, judges, resamples=50, **kw)


class Arithmetic(RunDirTest):
    def test_precision_recall_f1(self):
        # c1: two findings, one matches g1. c2: one finding, matches nothing.
        write_result(self.rundir, "claude", "c1", [finding("fault one"), finding("noise", start=50)])
        write_result(self.rundir, "claude", "c2", [finding("other", file="b.py")])
        s = self.run_score()["setups"]["claude"]
        self.assertEqual((s["cases_scored"], s["cases_failed"]), (2, 0))
        self.assertEqual((s["golden_total"], s["golden_caught"]), (3, 1))
        self.assertEqual((s["findings_total"], s["findings_matched"], s["unmatched_findings"]), (3, 1, 2))
        self.assertAlmostEqual(s["recall"], 1 / 3)
        self.assertAlmostEqual(s["precision"], 1 / 3)
        self.assertAlmostEqual(s["f1"], 1 / 3)
        self.assertEqual(s["recall_by_severity"]["High"], {"total": 2, "caught": 1, "recall": 0.5})
        self.assertEqual(s["recall_by_severity"]["Low"], {"total": 1, "caught": 0, "recall": 0.0})
        self.assertEqual(s["mean_seconds"], 10.0)
        self.assertEqual(s["usage"]["input_tokens"], 200)
        self.assertIsNone(s["usage"]["cost_usd"])
        lo, hi = s["interval95"]["recall"]
        self.assertTrue(0.0 <= lo <= hi <= 1.0)

    def test_two_findings_on_one_golden_in_a_single_run(self):
        # Both findings count as matched; the golden comment is caught once.
        write_result(self.rundir, "claude", "c2", [finding("three a"), finding("three b", start=9)])
        s = self.run_score(ids=["c2"])["setups"]["claude"]
        self.assertEqual((s["golden_caught"], s["findings_total"], s["findings_matched"]), (1, 2, 2))
        self.assertEqual(s["precision"], 1.0)
        # Martian's form: golden caught / (golden caught + unmatched findings).
        self.assertEqual(s["precision_martian"], 1.0)

    def test_fbeta(self):
        self.assertAlmostEqual(score.fbeta(0.5, 1.0), 2 / 3)
        self.assertAlmostEqual(score.fbeta(0.5, 1.0, beta=2.0), 5 * 0.5 / (4 * 0.5 + 1.0))
        self.assertEqual(score.fbeta(0.0, 0.0), 0.0)

    def test_bootstrap_is_reproducible(self):
        rows = [{"golden_total": 2, "golden_caught": i % 2, "findings_total": 3, "findings_matched": i % 2}
                for i in range(10)]
        self.assertEqual(score.bootstrap(rows, 200, 7), score.bootstrap(rows, 200, 7))

    def test_cost_is_summed_where_known(self):
        write_result(self.rundir, "claude", "c1", [finding("one")],
                     usage={"input_tokens": 5, "output_tokens": 1, "cached_input_tokens": 0, "cost_usd": 0.25})
        write_result(self.rundir, "codex", "c1", [finding("one")])
        u = self.run_score(ids=["c1"])["setups"]["claude+codex"]["usage"]
        self.assertEqual((u["cost_usd"], u["cost_runs_known"], u["cost_runs"]), (0.25, 1, 2))
        self.assertEqual(u["input_tokens"], 105)


class Rules(RunDirTest):
    def test_both_either_and_per_judge(self):
        write_result(self.rundir, "claude", "c1", [finding("one"), finding("two", start=30)])
        strict = FakeJudge("gpt", {"GOLD-ONE": ["one"]})
        lenient = FakeJudge("claude", TABLE, model="fake-2")
        out = self.run_score([strict, lenient], ids=["c1"])
        by_rule = out["setups"]["claude"]["by_rule"]
        self.assertEqual(by_rule["both"]["golden_caught"], 1)
        self.assertEqual(by_rule["either"]["golden_caught"], 2)
        self.assertEqual(by_rule["gpt"]["golden_caught"], 1)
        self.assertEqual(by_rule["claude"]["golden_caught"], 2)
        self.assertEqual(out["setups"]["claude"]["golden_caught"], 1)  # headline is "both"
        ag = out["judge_agreement"]
        self.assertEqual((ag["pairs"], ag["both_yes"], ag["both_no"], ag["first_only"], ag["second_only"]),
                         (4, 1, 2, 0, 1))
        self.assertAlmostEqual(ag["agreement"], 0.75)


class Unions(RunDirTest):
    def test_union_catches_what_either_run_caught(self):
        write_result(self.rundir, "claude", "c1", [finding("one")])
        write_result(self.rundir, "codex", "c1", [finding("two", start=40)])
        setups = self.run_score(ids=["c1"])["setups"]
        self.assertEqual(setups["claude"]["golden_caught"], 1)
        self.assertEqual(setups["codex"]["golden_caught"], 1)
        u = setups["claude+codex"]
        self.assertEqual(u["label"], "Cross-model")
        self.assertEqual((u["golden_caught"], u["findings_total"], u["findings_matched"]), (2, 2, 2))
        self.assertEqual(u["mean_seconds"], 20.0)
        self.assertEqual(u["usage"]["input_tokens"], 200)

    def test_findings_on_the_same_golden_count_once(self):
        write_result(self.rundir, "claude", "c1", [finding("one", file="a.py", start=3)])
        write_result(self.rundir, "codex", "c1", [finding("one again", file="z.py", start=99)])
        u = self.run_score(ids=["c1"])["setups"]["claude+codex"]
        self.assertEqual((u["golden_caught"], u["findings_total"], u["findings_matched"]), (1, 1, 1))

    def test_unmatched_findings_merge_on_same_file_and_overlapping_lines(self):
        write_result(self.rundir, "claude", "c1", [
            finding("x", file="a.py", start=10, end=20),
            finding("y", file="b.py", start=10, end=20),
            finding("w", file="a.py", start=20, end=22),  # same run as x: joined only through x2
        ])
        write_result(self.rundir, "codex", "c1", [
            finding("x2", file="./a.py", start=20, end=25),  # overlaps x at line 20
            finding("y2", file="b.py", start=21, end=30),    # no overlap with y
            finding("z", file="c.py", start=10, end=20),     # other file
        ])
        u = self.run_score(ids=["c1"])["setups"]["claude+codex"]
        # x, x2 and w form one group (w overlaps x2 across runs); y, y2 and z stay apart.
        self.assertEqual((u["findings_total"], u["findings_matched"], u["unmatched_findings"]), (4, 0, 4))

    def test_merge_rule_details(self):
        def unit(run, golden, file="a.py", start=1, end=1):
            return {"run": run, "golden": set(golden), "finding": {"file": file, "line_start": start, "line_end": end}}
        # A matched and an unmatched finding at the same place are not merged.
        self.assertEqual(len(score.merge_findings([unit("a", [0]), unit("b", [])])), 2)
        # Findings without a line are not merged by place.
        self.assertEqual(len(score.merge_findings([unit("a", [], start=None), unit("b", [], start=None)])), 2)
        # A finding that matches two golden comments ties their groups together.
        groups = score.merge_findings([unit("a", [0]), unit("b", [1], file="b.py"), unit("b", [0, 1], file="c.py")])
        self.assertEqual(len(groups), 1)
        self.assertEqual(groups[0]["golden"], {0, 1})

    def test_only_found_unions_and_variants_are_listed(self):
        write_result(self.rundir, "claude", "c1", [finding("one")])
        write_result(self.rundir, "claude2", "c1", [finding("two")])
        write_result(self.rundir, "claude@opus", "c1", [])
        setups = self.run_score(ids=["c1"])["setups"]
        self.assertEqual(sorted(setups), ["claude", "claude+claude2", "claude2", "claude@opus"])
        self.assertEqual(setups["claude+claude2"]["golden_caught"], 2)
        self.assertEqual(setups["claude@opus"]["golden_caught"], 0)
        self.assertEqual(setups["claude@opus"]["cases_scored"], 1)


class FailedCases(RunDirTest):
    def test_failed_and_missing_cases_are_left_out(self):
        write_result(self.rundir, "claude", "c1", [finding("one")])
        write_result(self.rundir, "claude", "c2", [finding("three")])
        write_result(self.rundir, "codex", "c1", ok=False)
        # codex has no file for c2.
        out = self.run_score()
        setups = out["setups"]
        self.assertEqual((setups["claude"]["cases_scored"], setups["claude"]["cases_failed"]), (2, 0))
        self.assertEqual((setups["codex"]["cases_scored"], setups["codex"]["cases_failed"],
                          setups["codex"]["cases_missing"]), (0, 1, 1))
        self.assertEqual(setups["codex"]["failed_ids"], ["c1"])
        union = setups["claude+codex"]
        self.assertEqual((union["cases_scored"], union["cases_failed"], union["cases_missing"]), (0, 1, 1))
        self.assertEqual((union["recall"], union["precision"], union["f1"]), (0.0, 0.0, 0.0))
        self.assertIn("| 0 |", score.leaderboard(out))

    def test_unreadable_result_is_failed(self):
        (self.rundir / "claude").mkdir()
        (self.rundir / "claude" / "c1.json").write_text("{not json")
        s = self.run_score(ids=["c1"])["setups"]["claude"]
        self.assertEqual((s["cases_scored"], s["cases_failed"]), (0, 1))

    def test_judge_failure_leaves_the_case_unjudged(self):
        write_result(self.rundir, "claude", "c1", [finding("one"), finding("BROKEN")])
        bad = FakeJudge("claude", TABLE, model="fake-2", fail_on=["BROKEN"])
        s = self.run_score([FakeJudge("gpt", TABLE), bad], ids=["c1"])["setups"]["claude"]
        self.assertEqual((s["cases_scored"], s["cases_unjudged"]), (0, 1))

    def test_common_only(self):
        write_result(self.rundir, "claude", "c1", [finding("one")])
        write_result(self.rundir, "claude", "c2", [finding("three")])
        write_result(self.rundir, "codex", "c1", [finding("one")])
        out = self.run_score(common_only=True)
        self.assertEqual(out["setups"]["claude"]["cases_scored"], 1)
        self.assertEqual(out["cases_scored_in_every_setup"], 1)

    def test_ids_file_and_cli(self):
        write_result(self.rundir, "claude", "c1", [finding("one")])
        write_result(self.rundir, "claude", "c2", [finding("three")])
        ids = self.rundir / "ids.txt"
        ids.write_text("# comment\nc2\n\n")
        self.assertEqual(score.load_ids(str(ids)), ["c2"])
        cases = self.rundir / "cases.jsonl"
        cases.write_text("".join(json.dumps(c) + "\n" for c in CASES.values()))
        self.assertEqual(sorted(score.load_cases([str(cases)])), ["c1", "c2"])
        out = self.run_score(ids=["c2", "nope"])
        self.assertEqual(out["cases_listed"], 1)
        self.assertEqual(out["unknown_ids"], ["nope"])


class CacheAndKeys(RunDirTest):
    def test_cache_key_depends_on_every_part(self):
        base = judge.cache_key("m", "v1", "golden", "finding")
        self.assertEqual(base, judge.cache_key("m", "v1", "golden", "finding"))
        self.assertEqual(len(base), 64)
        others = {
            judge.cache_key("m2", "v1", "golden", "finding"),
            judge.cache_key("m", "v2", "golden", "finding"),
            judge.cache_key("m", "v1", "golden2", "finding"),
            judge.cache_key("m", "v1", "golden", "finding2"),
            judge.cache_key("m", "v1", "goldenf", "inding"),
        }
        self.assertEqual(len(others), 5)
        self.assertNotIn(base, others)

    def test_rerun_uses_the_cache(self):
        write_result(self.rundir, "claude", "c1", [finding("one"), finding("noise", start=9)])
        first = [FakeJudge("gpt", TABLE), FakeJudge("claude", TABLE, model="fake-2")]
        a = self.run_score(first, ids=["c1"])
        self.assertEqual([j.calls for j in first], [1, 1])
        self.assertEqual(a["judge_usage"]["this_run"]["gpt"]["calls"], 1)
        files = [p for p in (self.rundir / "judge").glob("*.json")]
        self.assertEqual(len(files), 2 * 2 * 2)  # judges x golden x findings
        entry = json.loads(files[0].read_text())
        self.assertEqual(entry["prompt_version"], judge.PROMPT_VERSION["batch"])
        self.assertIn(entry["golden"], ("GOLD-ONE", "GOLD-TWO"))

        # Same models, different answers: the cached answers win and no call is made.
        second = [FakeJudge("gpt", {}), FakeJudge("claude", {}, model="fake-2")]
        b = self.run_score(second, ids=["c1"])
        self.assertEqual([j.calls for j in second], [0, 0])
        self.assertEqual(b["setups"]["claude"]["golden_caught"], a["setups"]["claude"]["golden_caught"])
        self.assertEqual(b["judge_usage"]["this_run"], {})
        self.assertEqual(b["judge_usage"]["log_total"]["gpt"]["calls"], 1)

        # Another model, or another prompt version, is judged again.
        third = [FakeJudge("gpt", TABLE, model="fake-9"), FakeJudge("claude", TABLE, model="fake-2")]
        self.run_score(third, ids=["c1"])
        self.assertEqual([j.calls for j in third], [1, 0])
        fourth = [FakeJudge("gpt", TABLE), FakeJudge("claude", TABLE, model="fake-2")]
        self.run_score(fourth, ids=["c1"], mode="pair")
        self.assertEqual([j.calls for j in fourth], [1, 1])

    def test_no_findings_needs_no_judge(self):
        write_result(self.rundir, "claude", "c1", [])
        judges = [FakeJudge("gpt", TABLE), FakeJudge("claude", TABLE, model="fake-2")]
        s = self.run_score(judges, ids=["c1"])["setups"]["claude"]
        self.assertEqual([j.calls for j in judges], [0, 0])
        self.assertEqual((s["cases_scored"], s["golden_caught"], s["findings_total"]), (1, 0, 0))


class Prompts(unittest.TestCase):
    def test_finding_text(self):
        text = judge.finding_text({"title": "T", "file": "a.py", "line_start": 3, "line_end": 5, "body": "B",
                                   "recommendation": "R"})
        self.assertEqual(text, "T\nLocation: a.py:3-5\nB")
        self.assertEqual(judge.finding_text({"title": "T", "file": "a.py", "line_start": 3, "line_end": 3}),
                         "T\nLocation: a.py:3")
        self.assertEqual(judge.finding_text({"title": "T", "body": "B"}), "T\nB")

    def test_pair_prompt_is_martians(self):
        prompt = judge.JUDGE_PROMPT.format(golden_comment="G", candidate="C")
        self.assertIn("Determine if the candidate identifies the SAME underlying issue as the golden comment", prompt)
        self.assertTrue(prompt.endswith('{"reasoning": "brief explanation", "match": true/false, "confidence": 0.0-1.0}'))

    def test_parse_batch_and_pair(self):
        text = '```json\n{"pairs": [{"golden": "G1", "candidate": "C2", "match": true, "confidence": 0.9},' \
               ' {"golden": "G2", "candidate": "C1", "match": false}, {"golden": "G9", "candidate": "C1", "match": true}]}\n```'
        got = judge.parse_batch(text, 2, 2)
        self.assertEqual(sorted(got), [(0, 1), (1, 0)])
        self.assertTrue(got[(0, 1)]["match"])
        self.assertFalse(judge.parse_pair('{"reasoning": "r", "match": false, "confidence": 0.2}')["match"])
        with self.assertRaises(ValueError):
            judge.parse_pair('{"match": "maybe"}')

    def test_llm_judge_retries_an_incomplete_batch(self):
        class Scripted(judge.LLMJudge):
            name, model, retries = "s", "s-1", 2

            def __init__(self, answers):
                self.answers = list(answers)

            def complete(self, prompt):
                return self.answers.pop(0), {"input_tokens": 1, "output_tokens": 1}

        full = '{"pairs": [{"golden": "G1", "candidate": "C1", "match": true}]}'
        j = Scripted(['{"pairs": []}', full])
        real_sleep, judge.time.sleep = judge.time.sleep, lambda _s: None
        try:
            out, calls = j.decide(["g"], ["c"], "batch")
        finally:
            judge.time.sleep = real_sleep
        self.assertEqual(out[(0, 0)]["match"], True)
        self.assertEqual(len(calls), 2)


if __name__ == "__main__":
    unittest.main()
