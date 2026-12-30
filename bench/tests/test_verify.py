"""Tests for the parts of verify.py that call no model.

    python3 -m unittest discover bench/tests
"""

import json
import sys
import tempfile
import unittest
from pathlib import Path

BENCH = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(BENCH))

import judge  # noqa: E402
import score  # noqa: E402
import verify  # noqa: E402


def finding(n: int, **extra) -> dict:
    base = {
        "severity": "high",
        "confidence": 0.8,
        "file": f"src/file{n}.py",
        "line_start": 10 * n,
        "line_end": 10 * n + 2,
        "title": f"Title {n}",
        "body": f"Body of finding {n}.\nSecond line.",
    }
    base.update(extra)
    return base


def result(count: int = 3) -> dict:
    return {
        "case_id": "case-a",
        "single": "claude",
        "variant": "p1",
        "ok": True,
        "seconds": 10.0,
        "usage": {"input_tokens": 100, "output_tokens": 10, "cached_input_tokens": 0},
        "warnings": [],
        "findings": [finding(n) for n in range(1, count + 1)],
        "envelope": {"ok": True},
    }


def ask_envelope(answer: str) -> dict:
    return {
        "ok": True,
        "job": {"id": "j-1", "state": "completed", "backend": "codex", "duration_ms": 42500,
                "resolved": {"model": "m", "effort": "high"}},
        "result": {"answer": answer, "references": []},
        "usage": {"input_tokens": 5000, "output_tokens": 300, "cached_input_tokens": 4000},
        "warnings": ["websocket refused, fell back"],
    }


ANSWER = {
    "findings": [
        {"id": "F1", "real": "yes", "introduced": True, "score": 0.9, "reason": "Confirmed."},
        {"id": "F2", "real": "no", "introduced": False, "score": 0.1, "reason": "Guarded."},
        {"id": "F3", "real": "unsure", "introduced": True, "score": 0.5, "reason": "Plausible."},
    ]
}


class PromptTest(unittest.TestCase):
    def test_prompt_starts_with_the_instructions_and_numbers_the_findings(self):
        findings = [finding(1), finding(2, line_end=20), finding(3, line_start=None, line_end=None)]
        prompt = verify.build_prompt(findings)
        self.assertTrue(prompt.startswith(verify.PROMPT))
        self.assertIn("\nF1\nfile: src/file1.py\nlines: 10-12\nseverity: high\ntitle: Title 1\nbody:\nBody of finding 1.\nSecond line.\n", prompt)
        self.assertIn("\nF2\nfile: src/file2.py\nlines: 20\n", prompt)
        self.assertIn("\nF3\nfile: src/file3.py\nlines: not given\n", prompt)
        self.assertLess(prompt.index("\nF1\n"), prompt.index("\nF2\n"))
        self.assertNotIn("F4", prompt)

    def test_prompt_leaves_out_the_reviewer_confidence(self):
        prompt = verify.build_prompt([finding(1, confidence=0.123, recommendation="Do X.")])
        self.assertNotIn("0.123", prompt)
        self.assertNotIn("Do X.", prompt)

    def test_missing_fields_do_not_break_the_prompt(self):
        prompt = verify.build_prompt([{"title": "Only a title"}])
        self.assertIn("file: not given", prompt)
        self.assertIn("severity: not given", prompt)
        self.assertIn("title: Only a title", prompt)

    def test_ask_arguments_are_read_only_in_the_prepared_repository(self):
        args = verify.ask_arguments("codex", "/repo", "q", timeout_seconds=1800)
        self.assertEqual(args["backend"], "codex")
        self.assertEqual(args["workspace"], "/repo")
        self.assertEqual(args["sandbox"], "read_only")
        self.assertEqual(args["wait_seconds"], 600)
        self.assertNotIn("model", args)


class ParseTest(unittest.TestCase):
    def test_plain_json(self):
        verdicts, problems = verify.parse_answer(json.dumps(ANSWER), 3)
        self.assertEqual(problems, [])
        self.assertEqual(verdicts[0], {"real": "yes", "introduced": True, "score": 0.9, "reason": "Confirmed."})
        self.assertEqual(verdicts[1]["real"], "no")
        self.assertIs(verdicts[1]["introduced"], False)

    def test_json_in_a_code_fence(self):
        text = "Here is the result.\n\n```json\n" + json.dumps(ANSWER, indent=2) + "\n```\n"
        verdicts, problems = verify.parse_answer(text, 3)
        self.assertEqual(problems, [])
        self.assertEqual([v["score"] for v in verdicts], [0.9, 0.1, 0.5])

    def test_json_with_text_around_it_and_braces_in_the_text(self):
        text = ("I read `fn() { return {} }` first.\n" + json.dumps(ANSWER)
                + "\nNote: {not json} follows.")
        verdicts, problems = verify.parse_answer(text, 3)
        self.assertEqual(problems, [])
        self.assertEqual(verdicts[2]["real"], "unsure")

    def test_a_bare_list_is_accepted(self):
        verdicts, problems = verify.parse_answer(json.dumps(ANSWER["findings"]), 3)
        self.assertEqual(problems, [])
        self.assertEqual(verdicts[0]["real"], "yes")

    def test_missing_ids_give_none_and_a_problem(self):
        answer = {"findings": [ANSWER["findings"][0], ANSWER["findings"][2]]}
        verdicts, problems = verify.parse_answer(json.dumps(answer), 4)
        self.assertIsNotNone(verdicts[0])
        self.assertIsNone(verdicts[1])
        self.assertIsNotNone(verdicts[2])
        self.assertIsNone(verdicts[3])
        self.assertEqual(problems, ["no answer for F2, F4"])

    def test_unknown_and_repeated_ids(self):
        answer = {"findings": [
            {"id": "F1", "real": "yes", "introduced": True, "score": 0.9},
            {"id": "F1", "real": "no", "introduced": False, "score": 0.0},
            {"id": "F9", "real": "yes", "introduced": True, "score": 0.9},
            {"id": "G", "real": "yes"},
        ]}
        verdicts, problems = verify.parse_answer(json.dumps(answer), 1)
        self.assertEqual(verdicts[0]["real"], "yes")
        self.assertIsNone(verdicts[0]["reason"])
        self.assertEqual(len(problems), 3)

    def test_loose_ids_and_values_are_normalised(self):
        answer = {"findings": [
            {"id": "f1", "real": "Yes", "introduced": "true", "score": "0.7", "reason": " ok "},
            {"id": 2, "real": False, "introduced": "no", "score": 1.7},
            {"id": "F03", "real": "maybe", "introduced": None, "score": "high"},
        ]}
        verdicts, problems = verify.parse_answer(json.dumps(answer), 3)
        self.assertEqual(problems, [])
        self.assertEqual(verdicts[0], {"real": "yes", "introduced": True, "score": 0.7, "reason": "ok"})
        self.assertEqual(verdicts[1], {"real": "no", "introduced": False, "score": 1.0, "reason": None})
        self.assertEqual(verdicts[2], {"real": None, "introduced": None, "score": None, "reason": None})

    def test_no_json_at_all(self):
        for text in ("", "I could not open the files.", "{broken", None):
            verdicts, problems = verify.parse_answer(text, 2)
            self.assertEqual(verdicts, [None, None])
            self.assertEqual(len(problems), 1)

    def test_answer_text_reads_the_answer_or_the_raw_output(self):
        self.assertEqual(verify.answer_text(ask_envelope("x")), "x")
        self.assertEqual(verify.answer_text({"ok": True, "raw": "raw text"}), "raw text")
        self.assertEqual(verify.answer_text(None), "")


class BuildTest(unittest.TestCase):
    def test_verified_result_keeps_the_original_and_adds_the_verifier(self):
        original = result(3)
        out = verify.build_verified(
            original, ask_envelope(json.dumps(ANSWER)),
            verifier="codex", name="v1", seconds=50.0, started_at="t", question="q",
        )
        self.assertNotIn("verify", original["findings"][0])
        self.assertEqual(out["usage"], original["usage"])
        self.assertEqual(out["seconds"], 10.0)
        self.assertEqual([f["verify"]["real"] for f in out["findings"]], ["yes", "no", "unsure"])
        info = out["verifier"]
        self.assertTrue(info["ok"])
        self.assertEqual(info["seconds"], 42.5)
        self.assertEqual(info["usage"]["cached_input_tokens"], 4000)
        self.assertEqual(info["warnings"], ["websocket refused, fell back"])
        self.assertEqual(info["answered"], 3)
        self.assertEqual(info["envelope"]["result"]["answer"], json.dumps(ANSWER))

    def test_a_partial_answer_is_ok_with_null_verdicts(self):
        answer = {"findings": ANSWER["findings"][:1]}
        out = verify.build_verified(
            result(3), ask_envelope(json.dumps(answer)),
            verifier="codex", name=None, seconds=1.0, started_at="t", question="q",
        )
        self.assertTrue(out["verifier"]["ok"])
        self.assertIsNone(out["findings"][1]["verify"])
        self.assertEqual(out["verifier"]["problems"], ["no answer for F2, F3"])

    def test_an_unparsed_answer_and_a_failed_ask_are_not_ok(self):
        out = verify.build_verified(
            result(2), ask_envelope("no json here"),
            verifier="codex", name=None, seconds=1.0, started_at="t", question="q",
        )
        self.assertFalse(out["verifier"]["ok"])
        self.assertEqual(out["verifier"]["error"]["code"], "unparsed_answer")
        self.assertEqual(out["verifier"]["answer"], "no json here")
        failed = {"ok": False, "job": {"state": "failed"},
                  "error": {"code": "backend_failed", "message": "boom"}}
        out = verify.build_verified(
            result(2), failed, verifier="codex", name=None, seconds=1.0, started_at="t", question="q",
        )
        self.assertEqual(out["verifier"]["error"]["code"], "backend_failed")
        self.assertEqual([f["verify"] for f in out["findings"]], [None, None])


class FilterTest(unittest.TestCase):
    def annotated(self) -> dict:
        return verify.build_verified(
            result(3), ask_envelope(json.dumps(ANSWER)),
            verifier="codex", name=None, seconds=1.0, started_at="t", question="q",
        )

    def titles(self, **rule) -> list[str]:
        return [f["title"] for f in verify.filter_result(self.annotated(), **rule)["findings"]]

    def test_min_score_keeps_the_threshold_itself(self):
        self.assertEqual(self.titles(min_score=0.5), ["Title 1", "Title 3"])
        self.assertEqual(self.titles(min_score=0.6), ["Title 1"])
        self.assertEqual(self.titles(min_score=0.0), ["Title 1", "Title 2", "Title 3"])

    def test_require_introduced_and_drop_real_no(self):
        self.assertEqual(self.titles(require_introduced=True), ["Title 1", "Title 3"])
        self.assertEqual(self.titles(drop_real_no=True), ["Title 1", "Title 3"])
        self.assertEqual(self.titles(), ["Title 1", "Title 2", "Title 3"])

    def test_findings_without_a_verdict_are_kept(self):
        data = self.annotated()
        data["findings"][1]["verify"] = None
        data["findings"][2]["verify"] = {"real": None, "introduced": None, "score": None, "reason": None}
        out = verify.filter_result(data, min_score=0.95, require_introduced=True, drop_real_no=True)
        self.assertEqual([f["title"] for f in out["findings"]], ["Title 2", "Title 3"])
        self.assertEqual(out["filter"]["findings_before"], 3)
        self.assertEqual(out["filter"]["findings_kept"], 2)

    def test_kept_findings_keep_their_judge_text(self):
        data = self.annotated()
        before = {judge.finding_text(f) for f in result(3)["findings"]}
        out = verify.filter_result(data, min_score=0.5)
        for kept in out["findings"]:
            self.assertIn(judge.finding_text(kept), before)

    def test_filter_command_writes_a_run_that_score_py_finds(self):
        with tempfile.TemporaryDirectory() as tmp:
            rundir = Path(tmp)
            source = verify.verify_dir(rundir, "claude@p1", "codex", None)
            source.mkdir(parents=True)
            (source / "case-a.json").write_text(json.dumps(self.annotated()), encoding="utf-8")
            (source / "_calls.json").write_text('{"calls": 1}', encoding="utf-8")
            (rundir / "claude@p1").mkdir()
            (rundir / "claude@p1" / "case-a.json").write_text(json.dumps(result(3)), encoding="utf-8")
            # The annotated files are not a setup for score.py.
            self.assertEqual(score.discover_singles(rundir), ["claude@p1"])
            code = verify.main([
                "filter", "--run", str(rundir), "--from", "claude@p1", "--verifier", "codex",
                "--min-score", "0.5", "--drop-real-no", "--as", "claude@p1-v05",
            ])
            self.assertEqual(code, 0)
            self.assertEqual(score.discover_singles(rundir), ["claude@p1", "claude@p1-v05"])
            written = json.loads((rundir / "claude@p1-v05" / "case-a.json").read_text(encoding="utf-8"))
            self.assertEqual([f["title"] for f in written["findings"]], ["Title 1", "Title 3"])
            self.assertTrue(written["ok"])
            self.assertFalse((rundir / "claude@p1-v05" / "_calls.json").exists())

    def test_filter_refuses_to_overwrite_the_source_run(self):
        with tempfile.TemporaryDirectory() as tmp:
            code = verify.main([
                "filter", "--run", tmp, "--from", "claude@p1", "--verifier", "codex",
                "--min-score", "0.5", "--as", "claude@p1",
            ])
            self.assertEqual(code, 2)


class NamesTest(unittest.TestCase):
    def test_directories(self):
        base = Path("/r")
        self.assertEqual(verify.verify_dir(base, "claude@p1", "codex", None),
                         base / "verify" / "claude@p1" / "codex")
        self.assertEqual(verify.verify_dir(base, "claude", "codex", "v1"),
                         base / "verify" / "claude" / "codex-v1")
        with self.assertRaises(ValueError):
            verify.verify_dir(base, "../x", "codex", None)
        with self.assertRaises(ValueError):
            verify.verify_dir(base, "claude", "codex", "a/b")

    def test_call_budget_stops_at_the_limit(self):
        with tempfile.TemporaryDirectory() as tmp:
            budget = verify.CallBudget(Path(tmp), 2)
            self.assertTrue(budget.take("a"))
            self.assertTrue(budget.take("b"))
            self.assertFalse(budget.take("c"))
            self.assertEqual(verify.CallBudget(Path(tmp), 5).used(), 2)


if __name__ == "__main__":
    unittest.main()
