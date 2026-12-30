"""Tests for the parts of run.py that call no model.

    python3 -m unittest discover bench/tests

The two envelopes in `data/` are recorded results of `secondo_review` on a
small repository, one per backend, with the workspace path replaced.
"""

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

BENCH = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(BENCH))

import mcp_client  # noqa: E402
import run  # noqa: E402

DATA = Path(__file__).resolve().parent / "data"


def envelope(name: str) -> dict:
    return json.loads((DATA / f"envelope-{name}.json").read_text(encoding="utf-8"))


def result_for(name: str, single: str | None = None, **kwargs) -> dict:
    return run.build_result(
        "case-1",
        single or name,
        envelope(name),
        seconds=kwargs.pop("seconds", 40.0),
        started_at="2026-12-29T23:00:00Z",
        secondo_version="0.4.2",
        **kwargs,
    )


class ResultShape(unittest.TestCase):
    KEYS = {
        "case_id", "single", "ok", "error", "seconds", "backend", "model",
        "cli_version", "secondo_version", "verdict", "findings", "coverage",
        "usage", "warnings", "started_at", "envelope",
    }

    def test_claude_envelope(self):
        source = envelope("claude")
        result = result_for("claude", cli_versions={"claude": "2.1.358"})
        self.assertLessEqual(self.KEYS, set(result))
        self.assertEqual(result["case_id"], "case-1")
        self.assertEqual(result["single"], "claude")
        self.assertTrue(result["ok"])
        self.assertIsNone(result["error"])
        self.assertEqual(result["backend"], "claude")
        self.assertEqual(result["model"], "claude-fable-5-2")
        self.assertEqual(result["secondo_version"], "0.4.2")
        self.assertEqual(result["verdict"], "block")
        # Findings are stored as returned.
        self.assertEqual(result["findings"], source["result"]["findings"])
        self.assertEqual(len(result["findings"]), 3)
        self.assertEqual(result["coverage"], source["result"]["coverage"])
        self.assertEqual(
            result["usage"],
            {
                "input_tokens": 18031,
                "output_tokens": 1074,
                "cached_input_tokens": 8327,
                "cost_usd": 0.1998574,
            },
        )
        self.assertEqual(result["warnings"], [])
        self.assertEqual(result["envelope"], source)
        # The job's own duration wins over the wall clock.
        self.assertEqual(result["seconds"], 11.042)
        self.assertEqual(result["wall_seconds"], 40.0)
        # A Claude review does not carry the CLI version: the probe fills it.
        self.assertEqual(result["cli_version"], "2.1.358")
        self.assertEqual(result["cli_version_source"], "secondo_backends")

    def test_codex_envelope(self):
        result = result_for("codex", cli_versions={"codex": "9.9.9"})
        self.assertTrue(result["ok"])
        self.assertEqual(result["backend"], "codex")
        # Codex does not report its model.
        self.assertIsNone(result["model"])
        self.assertEqual(result["cli_version"], "0.180.0")
        self.assertEqual(result["cli_version_source"], "envelope")
        self.assertEqual(len(result["findings"]), 4)
        self.assertEqual(result["seconds"], 36.178)
        # No cost for Codex: the key is absent, not zero.
        self.assertNotIn("cost_usd", result["usage"])
        self.assertEqual(result["usage"]["input_tokens"], 36515)
        self.assertEqual(result["usage"]["cached_input_tokens"], 23872)
        # The reconnect notice is kept and is not a failure.
        self.assertEqual(len(result["warnings"]), 1)
        self.assertIn("Reconnecting", result["warnings"][0])

    def test_variant_and_native(self):
        result = result_for("codex", single="codex-native", variant="v2")
        self.assertEqual(result["single"], "codex-native")
        self.assertEqual(result["variant"], "v2")
        self.assertTrue(result["native"])

    def test_failed_envelope(self):
        failed = {
            "ok": False,
            "job": {"id": "j-1", "state": "failed", "backend": "codex",
                    "resolved": {"sandbox": "read_only"}, "duration_ms": 1500},
            "error": {"code": "backend_failed", "message": "codex exited with code 3",
                      "retryable": False},
        }
        result = run.build_result(
            "case-1", "codex", failed, seconds=2.0,
            started_at="2026-12-29T23:00:00Z", secondo_version="0.4.2",
        )
        self.assertFalse(result["ok"])
        self.assertEqual(result["error"]["code"], "backend_failed")
        self.assertEqual(result["error"]["message"], "codex exited with code 3")
        self.assertEqual(result["findings"], [])
        self.assertIsNone(result["verdict"])
        self.assertEqual(result["seconds"], 1.5)

    def test_error_without_a_job(self):
        refused = {"ok": False, "error": {"code": "concurrency_limit", "message": "4 jobs",
                                          "retryable": True}}
        result = run.build_result(
            "case-1", "claude", refused, seconds=0.2,
            started_at="2026-12-29T23:00:00Z", secondo_version="0.4.2",
        )
        self.assertFalse(result["ok"])
        self.assertEqual(result["error"]["code"], "concurrency_limit")
        self.assertEqual(result["backend"], "claude")
        self.assertEqual(result["seconds"], 0.2)

    def test_transport_error_has_no_envelope(self):
        result = run.build_result(
            "case-1", "claude", None, seconds=1.0,
            started_at="2026-12-29T23:00:00Z", secondo_version=None,
            error={"code": "transport", "message": "server exited"},
        )
        self.assertFalse(result["ok"])
        self.assertEqual(result["error"]["code"], "transport")
        self.assertIsNone(result["envelope"])
        self.assertIsNone(result["usage"]["input_tokens"])

    def test_unparsed_output_and_running_job_are_failures(self):
        raw = envelope("claude")
        del raw["result"]
        raw["raw"] = "not json"
        self.assertEqual(run.envelope_error(raw)["code"], "unparsed_output")
        running = envelope("claude")
        running["job"]["state"] = "running"
        self.assertEqual(run.envelope_error(running)["code"], "not_completed")
        self.assertIsNone(run.envelope_error(envelope("codex")))


class Arguments(unittest.TestCase):
    def test_review_arguments(self):
        args = run.review_arguments("claude", "/work/repo")
        self.assertEqual(args["workspace"], "/work/repo")
        self.assertEqual(args["target"], "commit")
        self.assertEqual(args["commit"], "HEAD")
        self.assertEqual(args["backend"], "claude")
        self.assertNotIn("native", args)
        self.assertNotIn("model", args)
        self.assertNotIn("context", args)
        # No extra CLI arguments, ever.
        self.assertNotIn("extra_args", args)
        self.assertEqual(args["wait_seconds"], 600)
        self.assertEqual(args["wait_for_slot_seconds"], 600)

    def test_native_model_effort_context(self):
        args = run.review_arguments(
            "codex-native", "/work/repo", model="m", effort="high",
            timeout_seconds=300, context="read the tests",
        )
        self.assertEqual(args["backend"], "codex")
        self.assertIs(args["native"], True)
        self.assertEqual(args["model"], "m")
        self.assertEqual(args["effort"], "high")
        self.assertEqual(args["context"], "read the tests")
        self.assertEqual(args["timeout_seconds"], 300)
        self.assertEqual(args["wait_seconds"], 300)

    def test_second_runs_use_the_same_backend(self):
        for single, backend in (("claude2", "claude"), ("codex2", "codex")):
            self.assertEqual(run.review_arguments(single, "/r")["backend"], backend)

    def test_run_key(self):
        self.assertEqual(run.run_key("claude", None), "claude")
        self.assertEqual(run.run_key("codex", "ctx-1"), "codex@ctx-1")
        with self.assertRaises(ValueError):
            run.run_key("claude", "../up")
        with self.assertRaises(ValueError):
            run.run_key("gemini", None)

    def test_private_secondo_state(self):
        env = run.secondo_env(Path("/run/state"), Path("/run/config.toml"), 3)
        self.assertEqual(env["SECONDO_STATE_DIR"], "/run/state")
        self.assertEqual(env["SECONDO_CONFIG"], "/run/config.toml")
        self.assertEqual(env["SECONDO_MAX_JOBS"], "3")


class Polling(unittest.TestCase):
    class FakeClient:
        def __init__(self, replies):
            self.replies = list(replies)
            self.calls = []

        def call_tool(self, name, arguments, *, timeout):
            self.calls.append((name, arguments))
            return self.replies.pop(0)

    def test_a_running_job_is_collected(self):
        running = {"ok": True, "job": {"id": "j-1", "state": "running"}}
        client = self.FakeClient([running, running, envelope("codex")])
        args = run.review_arguments("codex", "/work/repo")
        out = run.review_once(client, args, 1800)
        self.assertEqual(out["job"]["state"], "completed")
        self.assertEqual(
            [name for name, _ in client.calls],
            ["secondo_review", "secondo_job_result", "secondo_job_result"],
        )
        self.assertEqual(client.calls[1][1]["job_id"], "j-1")

    def test_a_finished_job_needs_one_call(self):
        client = self.FakeClient([envelope("claude")])
        run.review_once(client, run.review_arguments("claude", "/work/repo"), 1800)
        self.assertEqual(len(client.calls), 1)


class Resume(unittest.TestCase):
    def test_skip_only_successful_results(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            path = run.result_path(out, "claude", "case-1")
            self.assertEqual(path, out / "claude" / "case-1.json")
            self.assertTrue(run.should_run(path, force=False))  # no file yet

            run.write_json(path, result_for("claude"))
            self.assertTrue(run.is_done(path))
            self.assertFalse(run.should_run(path, force=False))
            self.assertTrue(run.should_run(path, force=True))

            failed = result_for("claude")
            failed["ok"] = False
            run.write_json(path, failed)
            self.assertTrue(run.should_run(path, force=False))

            path.write_text("{ half a file", encoding="utf-8")
            self.assertTrue(run.should_run(path, force=False))

    def test_retry_once(self):
        ok = result_for("claude")
        self.assertFalse(run.should_retry(ok, 1))
        failed = dict(ok, ok=False, error={"code": "backend_failed", "message": "x"})
        self.assertTrue(run.should_retry(failed, 1))
        self.assertFalse(run.should_retry(failed, 2))
        hopeless = dict(ok, ok=False, error={"code": "nothing_to_review", "message": "x"})
        self.assertFalse(run.should_retry(hopeless, 1))

    def test_cases_and_ids(self):
        with tempfile.TemporaryDirectory() as tmp:
            cases_file = Path(tmp) / "cases.jsonl"
            cases_file.write_text('{"id": "a"}\n\n{"id": "b"}\n{"id": "c"}\n', encoding="utf-8")
            ids_file = Path(tmp) / "ids.txt"
            ids_file.write_text("# dev split\nc\na  # first\n\n", encoding="utf-8")
            cases = run.load_cases(cases_file)
            ids = run.read_ids_file(ids_file)
            self.assertEqual(ids, ["c", "a"])
            self.assertEqual([c["id"] for c in run.select_cases(cases, ids)], ["a", "c"])
            self.assertEqual(len(run.select_cases(cases, None)), 3)
            with self.assertRaises(ValueError):
                run.select_cases(cases, ["zzz"])
            cases_file.write_text('{"id": "../x"}\n', encoding="utf-8")
            with self.assertRaises(ValueError):
                run.load_cases(cases_file)


class Budget(unittest.TestCase):
    def test_totals(self):
        spend: dict = {}
        run.add_to_spend(spend, "claude", result_for("claude"))
        run.add_to_spend(spend, "claude2", result_for("claude", single="claude2"))
        run.add_to_spend(spend, "codex", result_for("codex"))
        claude = spend["singles"]["claude"]
        self.assertEqual(claude["cases"], 1)
        self.assertEqual(claude["attempts"], 1)
        self.assertEqual(claude["input_tokens"], 18031)
        self.assertEqual(claude["output_tokens"], 1074)
        self.assertEqual(claude["cached_input_tokens"], 8327)
        self.assertAlmostEqual(claude["cost_usd"], 0.199857, places=6)
        self.assertEqual(claude["seconds"], 11.042)
        both = spend["backends"]["claude"]
        self.assertEqual(both["cases"], 2)
        self.assertAlmostEqual(both["cost_usd"], 0.399714, places=5)
        codex = spend["backends"]["codex"]
        self.assertEqual(codex["input_tokens"], 36515)
        self.assertEqual(codex["cost_usd"], 0)
        self.assertEqual(codex["cases_with_cost"], 0)

    def test_a_retried_attempt_is_paid_but_is_not_a_case(self):
        spend: dict = {}
        failed = result_for("codex")
        failed["ok"] = False
        run.add_to_spend(spend, "codex", failed, final=False)
        run.add_to_spend(spend, "codex", result_for("codex"))
        entry = spend["singles"]["codex"]
        self.assertEqual((entry["cases"], entry["failed"], entry["attempts"]), (1, 0, 2))
        self.assertEqual(entry["input_tokens"], 2 * 36515)

    def test_native_review_reports_no_usage(self):
        silent = result_for("codex", single="codex-native")
        silent["usage"] = {"input_tokens": 0, "output_tokens": 0, "cached_input_tokens": 0}
        spend = run.add_to_spend({}, "codex-native", silent)
        self.assertEqual(spend["singles"]["codex-native"]["cases_without_usage"], 1)

    def test_limits(self):
        spend: dict = {}
        self.assertIsNone(run.limit_reached(spend, "claude", 0.3, None))
        run.add_to_spend(spend, "claude", result_for("claude"))
        self.assertIsNone(run.limit_reached(spend, "claude", 0.3, None))
        self.assertIsNone(run.limit_reached(spend, "claude", None, None))
        run.add_to_spend(spend, "claude2", result_for("claude", single="claude2"))
        # claude and claude2 share the dollar limit.
        self.assertIn("--max-usd", run.limit_reached(spend, "claude", 0.3, None))
        # Claude spend does not stop a Codex run.
        self.assertIsNone(run.limit_reached(spend, "codex", 0.3, 50000))
        run.add_to_spend(spend, "codex", result_for("codex"))
        self.assertIsNone(run.limit_reached(spend, "codex", None, 50000))
        run.add_to_spend(spend, "codex2", result_for("codex", single="codex2"))
        self.assertIn("--max-input-tokens", run.limit_reached(spend, "codex", None, 50000))

    def test_ledger_file(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            ledger = run.SpendLedger(out)
            self.assertIsNone(ledger.limit_reached("claude", 0.1, None))
            ledger.add("claude", result_for("claude"))
            # A second ledger on the same run directory sees and extends it.
            other = run.SpendLedger(out)
            other.add("claude", result_for("claude"))
            stored = json.loads((out / "spend.json").read_text(encoding="utf-8"))
            self.assertEqual(stored["singles"]["claude"]["cases"], 2)
            self.assertIn("--max-usd", ledger.limit_reached("claude", 0.3, None))


class Prepared(unittest.TestCase):
    @staticmethod
    def make_repo(path: Path, commits: int) -> None:
        path.mkdir(parents=True)
        git = ["git", "-C", str(path), "-c", "user.name=t", "-c", "user.email=t@example.invalid"]
        subprocess.run(["git", "init", "-q", str(path)], check=True)
        for number in range(commits):
            (path / "f.txt").write_text(f"{number}\n", encoding="utf-8")
            subprocess.run(git + ["add", "f.txt"], check=True)
            subprocess.run(git + ["commit", "-q", "-m", f"c{number}"], check=True)

    def test_existing_repository_is_used_without_prepare(self):
        with tempfile.TemporaryDirectory() as tmp:
            prepared = Path(tmp) / "prepared"
            self.make_repo(prepared / "a", 2)
            preparer = run.Preparer(prepared, Path(tmp) / "cache", prepare=None)
            self.assertEqual(preparer.ensure({"id": "a"}), (prepared / "a").resolve())

    def test_missing_repository_calls_prepare(self):
        with tempfile.TemporaryDirectory() as tmp:
            prepared = Path(tmp) / "prepared"
            calls = []

            def prepare(case, dest, cache):
                calls.append((case["id"], dest, cache))
                self.make_repo(dest, 2)
                return dest

            preparer = run.Preparer(prepared, Path(tmp) / "cache", prepare)
            repo = preparer.ensure({"id": "b"})
            self.assertEqual(repo, (prepared / "b").resolve())
            self.assertEqual(calls, [("b", prepared / "b", Path(tmp) / "cache")])
            preparer.ensure({"id": "b"})
            self.assertEqual(len(calls), 1)

    def test_wrong_history_is_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            prepared = Path(tmp) / "prepared"
            self.make_repo(prepared / "c", 3)
            preparer = run.Preparer(prepared, Path(tmp) / "cache", prepare=None)
            with self.assertRaises(RuntimeError):
                preparer.ensure({"id": "c"})
            with self.assertRaises(RuntimeError):
                preparer.ensure({"id": "absent"})


class TestData(unittest.TestCase):
    def test_no_account_details(self):
        for path in DATA.glob("envelope-*.json"):
            text = path.read_text(encoding="utf-8")
            for needle in ("@", "/home/", "/root/", "/Users/", "/tmp/", "sk-", "Bearer"):
                self.assertNotIn(needle, text, f"{path.name} contains {needle!r}")


class Client(unittest.TestCase):
    def test_structured_content(self):
        self.assertEqual(
            mcp_client.structured_content({"structuredContent": {"ok": True}}), {"ok": True}
        )
        text_only = {"content": [{"type": "text", "text": '{"ok": false}'}]}
        self.assertEqual(mcp_client.structured_content(text_only), {"ok": False})
        plain = {"content": [{"type": "text", "text": "hello"}], "isError": True}
        self.assertEqual(
            mcp_client.structured_content(plain), {"text": "hello", "isError": True}
        )

    def test_session_with_a_scripted_server(self):
        server = (
            "import sys, json\n"
            "for line in sys.stdin:\n"
            "    m = json.loads(line)\n"
            "    if 'id' not in m: continue\n"
            "    if m['method'] == 'initialize':\n"
            "        r = {'serverInfo': {'name': 'fake', 'version': '1.2.3'}}\n"
            "    elif m['method'] == 'tools/call':\n"
            "        print(json.dumps({'jsonrpc': '2.0', 'method': 'notifications/message'}),"
            " flush=True)\n"
            "        r = {'structuredContent': {'echo': m['params']['arguments']}}\n"
            "    else:\n"
            "        print(json.dumps({'jsonrpc': '2.0', 'id': m['id'],"
            " 'error': {'code': -32601, 'message': 'no'}}), flush=True)\n"
            "        continue\n"
            "    print(json.dumps({'jsonrpc': '2.0', 'id': m['id'], 'result': r}), flush=True)\n"
        )
        with mcp_client.McpClient([sys.executable, "-c", server]) as client:
            self.assertEqual(client.server_info["version"], "1.2.3")
            out = client.call_tool("anything", {"a": 1}, timeout=10)
            self.assertEqual(out, {"echo": {"a": 1}})
            self.assertEqual(len(client.notifications), 1)
            with self.assertRaises(mcp_client.McpError):
                client.request("nope", timeout=10)

    def test_a_server_that_exits_is_an_error(self):
        with self.assertRaises(mcp_client.McpError):
            mcp_client.McpClient([sys.executable, "-c", "pass"]).start(timeout=10)


if __name__ == "__main__":
    unittest.main()
