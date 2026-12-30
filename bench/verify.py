#!/usr/bin/env python3
"""Second pass over a single run: another backend checks each finding.

    python3 bench/verify.py --run RUNDIR --from "claude@p1" --verifier codex \
        --ids-file F --prepared-dir DIR --secondo BIN [--jobs N] [--name v1]

For each case it reads `RUNDIR/<from>/<case id>.json`, calls `secondo_ask`
in the prepared repository of the case with the findings numbered F1..Fn,
and writes `RUNDIR/verify/<from>/<verifier>[-<name>]/<case id>.json`: the
original result with a `verify` object on each finding (`real`,
`introduced`, `score`, `reason`, or null when the verifier gave none) and a
`verifier` object with the usage, seconds, warnings and full envelope of the
ask. A case already verified is skipped, so a stopped run can be started
again.

The annotated files are under `RUNDIR/verify/` because score.py scores every
directory directly under RUNDIR that holds JSON files. `verify/` holds none
itself, so score.py does not see it.

    python3 bench/verify.py filter --run RUNDIR --from "claude@p1" \
        --verifier codex --min-score 0.5 [--require-introduced] \
        [--drop-real-no] --as "claude@p1-v05"

`filter` writes `RUNDIR/<as>/<case id>.json` with only the kept findings.
The text of a finding is not changed, so score.py's judge cache still hits.

Every `secondo_ask` call runs a real model and spends usage. `--max-calls`
is a hard limit on the calls of one output directory, counted over every
invocation in `_calls.json`.

secondo's state and config are private to the run, as in run.py: they are
under `RUNDIR/.secondo/verify-<from>-<verifier>[-<name>]/`.

Standard library only, Python 3.10 or later.
"""

from __future__ import annotations

import argparse
import contextlib
import copy
import json
import re
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))

import run as run_mod  # noqa: E402
from mcp_client import McpClient, McpError  # noqa: E402

PROMPT = """You are checking another reviewer's findings on a change. Your working directory is the repository with the change applied as its last commit; `git show HEAD` is the change. Do not look for new problems. For each finding below, open the code it names and decide:
- real: is the described behaviour actually wrong in the code as changed? yes, no, or unsure.
- introduced: did this change introduce or expose it? true or false.
- score: 0 to 1, how likely it is that a maintainer reviewing this change would want it fixed before merge. Use the whole range: 0.9 for a confirmed defect in changed code, 0.5 for plausible but unconfirmed, 0.2 for a matter of taste or a consequence you could not trace.
Answer with only JSON, one entry per finding: {"findings": [{"id": "F1", "real": "yes", "introduced": true, "score": 0.9, "reason": "one sentence"}]}"""

DEFAULT_TIMEOUT_SECONDS = 1800
RESERVED_NAMES = {"judge", "verify", "prepared"}


# -- the prompt ------------------------------------------------------------


def finding_id(index: int) -> str:
    """The id of the finding at a zero-based index: F1, F2, ..."""
    return f"F{index + 1}"


def lines_text(finding: dict[str, Any]) -> str:
    start, end = finding.get("line_start"), finding.get("line_end")
    if start is None:
        return "not given"
    if end in (None, start):
        return str(start)
    return f"{start}-{end}"


def build_prompt(findings: list[dict[str, Any]]) -> str:
    """The question for `secondo_ask`: the instructions, then the findings."""
    parts = [PROMPT, "", "Findings:"]
    for index, finding in enumerate(findings):
        parts += [
            "",
            f"{finding_id(index)}",
            f"file: {str(finding.get('file') or '').strip() or 'not given'}",
            f"lines: {lines_text(finding)}",
            f"severity: {str(finding.get('severity') or '').strip() or 'not given'}",
            f"title: {str(finding.get('title') or '').strip()}",
            "body:",
            str(finding.get("body") or "").strip(),
        ]
    return "\n".join(parts) + "\n"


# -- the answer ------------------------------------------------------------

_FENCE = re.compile(r"```[A-Za-z0-9_-]*[ \t]*\r?\n(.*?)```", re.DOTALL)
_ID = re.compile(r"^\s*[Ff]?[\s#_-]*0*(\d+)\s*$")


def _entries(value: Any) -> list[Any] | None:
    """The list of verdicts in a decoded JSON value, or None."""
    if isinstance(value, dict) and isinstance(value.get("findings"), list):
        return value["findings"]
    if isinstance(value, list) and value and all(isinstance(item, dict) for item in value):
        if any("id" in item for item in value):
            return value
    return None


def _scan(text: str) -> list[Any] | None:
    """The first JSON value in `text` that holds a list of verdicts."""
    decoder = json.JSONDecoder()
    for position, char in enumerate(text):
        if char not in "{[":
            continue
        try:
            value, _ = decoder.raw_decode(text, position)
        except json.JSONDecodeError:
            continue
        entries = _entries(value)
        if entries is not None:
            return entries
    return None


def extract_entries(text: str) -> list[Any] | None:
    """The verdict list of an answer: plain JSON, fenced, or inside other text."""
    if not isinstance(text, str) or not text.strip():
        return None
    try:
        entries = _entries(json.loads(text))
    except json.JSONDecodeError:
        entries = None
    if entries is not None:
        return entries
    for block in _FENCE.findall(text):
        entries = _scan(block)
        if entries is not None:
            return entries
    return _scan(text)


def normal_id(value: Any) -> str | None:
    """`F1` for "F1", "f1", "F01", "1" or 1. None for anything else."""
    if isinstance(value, bool):
        return None
    if isinstance(value, int):
        return f"F{value}" if value > 0 else None
    if isinstance(value, str):
        match = _ID.match(value)
        if match and int(match.group(1)) > 0:
            return f"F{int(match.group(1))}"
    return None


def normal_real(value: Any) -> str | None:
    if isinstance(value, bool):
        return "yes" if value else "no"
    if isinstance(value, str):
        word = value.strip().lower()
        if word in ("yes", "no", "unsure"):
            return word
        if word == "true":
            return "yes"
        if word == "false":
            return "no"
    return None


def normal_bool(value: Any) -> bool | None:
    if isinstance(value, bool):
        return value
    if isinstance(value, str):
        word = value.strip().lower()
        if word in ("true", "yes"):
            return True
        if word in ("false", "no"):
            return False
    return None


def normal_score(value: Any) -> float | None:
    if isinstance(value, bool):
        return None
    if isinstance(value, str):
        try:
            value = float(value.strip())
        except ValueError:
            return None
    if isinstance(value, (int, float)) and value == value:
        return min(1.0, max(0.0, float(value)))
    return None


def parse_answer(text: str, count: int) -> tuple[list[dict[str, Any] | None], list[str]]:
    """Verdicts for findings F1..F<count>, and what was wrong with the answer.

    The list has one item per finding, in order. An item is None when the
    answer has no usable entry for that finding. The second value lists
    problems: no JSON, ids that are missing, unknown or repeated.
    """
    verdicts: list[dict[str, Any] | None] = [None] * count
    problems: list[str] = []
    entries = extract_entries(text)
    if entries is None:
        return verdicts, ["the answer holds no JSON object with a `findings` list"]
    for entry in entries:
        if not isinstance(entry, dict):
            problems.append("an entry is not an object")
            continue
        key = normal_id(entry.get("id"))
        index = int(key[1:]) - 1 if key else -1
        if not 0 <= index < count:
            problems.append(f"unknown id {entry.get('id')!r}")
            continue
        if verdicts[index] is not None:
            problems.append(f"{key} is answered twice; the first answer is kept")
            continue
        reason = entry.get("reason")
        verdicts[index] = {
            "real": normal_real(entry.get("real")),
            "introduced": normal_bool(entry.get("introduced")),
            "score": normal_score(entry.get("score")),
            "reason": reason.strip() if isinstance(reason, str) else None,
        }
    missing = [finding_id(i) for i, verdict in enumerate(verdicts) if verdict is None]
    if missing:
        problems.append("no answer for " + ", ".join(missing))
    return verdicts, problems


def answer_text(envelope: dict[str, Any] | None) -> str:
    """The verifier's answer: `result.answer`, else the raw backend output."""
    if not isinstance(envelope, dict):
        return ""
    result = envelope.get("result")
    if isinstance(result, dict) and isinstance(result.get("answer"), str):
        return result["answer"]
    if isinstance(result, str):
        return result
    raw = envelope.get("raw")
    if isinstance(raw, str):
        return raw
    return ""


def annotate(result: dict[str, Any], verdicts: list[dict[str, Any] | None]) -> dict[str, Any]:
    """A copy of a result with `verify` set on each finding."""
    out = copy.deepcopy(result)
    for finding, verdict in zip(out.get("findings") or [], verdicts):
        finding["verify"] = verdict
    return out


# -- filtering -------------------------------------------------------------


def keep_finding(
    finding: dict[str, Any],
    *,
    min_score: float | None = None,
    require_introduced: bool = False,
    drop_real_no: bool = False,
) -> bool:
    """True when a finding passes the rule.

    A finding is dropped only on what the verifier said: a score below
    `min_score`, `introduced` false, or `real` "no". A finding without a
    verdict, or without the field a rule reads, is kept.
    """
    verdict = finding.get("verify")
    if not isinstance(verdict, dict):
        return True
    score = verdict.get("score")
    if min_score is not None and isinstance(score, (int, float)) and score < min_score:
        return False
    if require_introduced and verdict.get("introduced") is False:
        return False
    if drop_real_no and verdict.get("real") == "no":
        return False
    return True


def filter_result(
    result: dict[str, Any],
    *,
    min_score: float | None = None,
    require_introduced: bool = False,
    drop_real_no: bool = False,
    source: str | None = None,
) -> dict[str, Any]:
    """A copy of an annotated result with only the kept findings.

    Kept findings are not changed. `filter` records the rule and the counts.
    """
    out = copy.deepcopy(result)
    findings = out.get("findings") or []
    kept = [
        finding
        for finding in findings
        if keep_finding(
            finding,
            min_score=min_score,
            require_introduced=require_introduced,
            drop_real_no=drop_real_no,
        )
    ]
    out["findings"] = kept
    out["filter"] = {
        "from": source,
        "min_score": min_score,
        "require_introduced": require_introduced,
        "drop_real_no": drop_real_no,
        "findings_before": len(findings),
        "findings_kept": len(kept),
        "verified": bool((out.get("verifier") or {}).get("ok")),
    }
    return out


# -- names and paths -------------------------------------------------------


def verifier_key(verifier: str, name: str | None) -> str:
    if name and not run_mod._SAFE_NAME.match(name):
        raise ValueError(f"name {name!r} must be letters, digits, '.', '_' or '-'")
    return f"{verifier}-{name}" if name else verifier


def source_key(source: str) -> str:
    """Checks that `--from` is one directory name: `<single>` or `<single>@<variant>`."""
    if not all(run_mod._SAFE_NAME.match(part) for part in source.split("@")):
        raise ValueError(f"--from {source!r} is not a run directory name")
    return source


def verify_dir(rundir: Path, source: str, verifier: str, name: str | None) -> Path:
    return rundir / "verify" / source_key(source) / verifier_key(verifier, name)


def is_verified(path: Path) -> bool:
    data = run_mod.read_json(path)
    return isinstance(data, dict) and (data.get("verifier") or {}).get("ok") is True


# -- the tool call ---------------------------------------------------------


def ask_arguments(
    verifier: str,
    workspace: Path | str,
    question: str,
    *,
    model: str | None = None,
    effort: str | None = None,
    timeout_seconds: int = DEFAULT_TIMEOUT_SECONDS,
) -> dict[str, Any]:
    arguments: dict[str, Any] = {
        "question": question,
        "workspace": str(workspace),
        "backend": verifier,
        "sandbox": "read_only",
        "wait_seconds": min(run_mod.MAX_WAIT_SECONDS, timeout_seconds),
        "wait_for_slot_seconds": run_mod.MAX_WAIT_SECONDS,
        "timeout_seconds": timeout_seconds,
    }
    if model:
        arguments["model"] = model
    if effort:
        arguments["effort"] = effort
    return arguments


def ask_once(client: McpClient, arguments: dict[str, Any], timeout_seconds: int) -> dict[str, Any]:
    """Call `secondo_ask` and collect the job with `secondo_job_result`."""
    slack = 120
    envelope = client.call_tool(
        "secondo_ask",
        arguments,
        timeout=arguments["wait_seconds"] + arguments["wait_for_slot_seconds"] + slack,
    )
    deadline = time.monotonic() + timeout_seconds + slack
    while run_mod.job_state(envelope) == "running":
        job_id = envelope["job"]["id"]
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            with contextlib.suppress(McpError):
                client.call_tool("secondo_job_cancel", {"job_id": job_id}, timeout=60)
            return {
                "ok": False,
                "job": envelope.get("job"),
                "error": {
                    "code": "client_timeout",
                    "message": f"job {job_id} was still running and was cancelled",
                    "retryable": True,
                },
            }
        wait = int(max(1, min(run_mod.MAX_WAIT_SECONDS, remaining)))
        envelope = client.call_tool(
            "secondo_job_result",
            {"job_id": job_id, "wait_seconds": wait},
            timeout=wait + slack,
        )
    return envelope


def ask_error(envelope: dict[str, Any] | None) -> dict[str, Any] | None:
    """Why an envelope is not a usable answer, or None when it is one."""
    if not isinstance(envelope, dict) or "ok" not in envelope:
        return {"code": "bad_envelope", "message": "the tool returned no result envelope"}
    error = envelope.get("error")
    if not envelope.get("ok") or error:
        error = error if isinstance(error, dict) else {}
        return {
            "code": error.get("code") or "unknown",
            "message": error.get("message") or "the envelope has ok false and no error",
        }
    state = run_mod.job_state(envelope)
    if state != "completed":
        return {"code": "not_completed", "message": f"the job state is {state!r}"}
    return None


def build_verified(
    result: dict[str, Any],
    envelope: dict[str, Any] | None,
    *,
    verifier: str,
    name: str | None,
    seconds: float,
    started_at: str,
    question: str,
    error: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """The annotated result file of one case, from the envelope of the ask."""
    envelope = envelope if isinstance(envelope, dict) else None
    count = len(result.get("findings") or [])
    if error is None:
        error = ask_error(envelope)
    answer = answer_text(envelope)
    verdicts: list[dict[str, Any] | None] = [None] * count
    problems: list[str] = []
    if error is None:
        verdicts, problems = parse_answer(answer, count)
        if count and all(verdict is None for verdict in verdicts):
            error = {"code": "unparsed_answer", "message": "; ".join(problems)}
    out = annotate(result, verdicts)
    job = (envelope or {}).get("job")
    job = job if isinstance(job, dict) else {}
    resolved = job.get("resolved") if isinstance(job.get("resolved"), dict) else {}
    duration_ms = job.get("duration_ms")
    job_seconds = round(duration_ms / 1000, 3) if isinstance(duration_ms, (int, float)) else None
    out["verifier"] = {
        "backend": job.get("backend") or verifier,
        "name": name,
        "ok": error is None,
        "error": error,
        "seconds": job_seconds if job_seconds is not None else round(seconds, 3),
        "wall_seconds": round(seconds, 3),
        "model": resolved.get("model"),
        "effort": resolved.get("effort"),
        "cli_version": resolved.get("cli_version"),
        "job_id": job.get("id"),
        "usage": run_mod.usage_of(envelope),
        "warnings": list((envelope or {}).get("warnings") or []),
        "started_at": started_at,
        "findings": count,
        "answered": sum(1 for verdict in verdicts if verdict is not None),
        "problems": problems,
        "question": question,
        "answer": answer,
        "envelope": envelope,
    }
    return out


# -- running ---------------------------------------------------------------


class CallBudget:
    """`_calls.json` in the output directory: paid calls over every invocation."""

    def __init__(self, directory: Path, limit: int | None) -> None:
        self.path = directory / "_calls.json"
        self.limit = limit
        self._lock = threading.Lock()

    def used(self) -> int:
        data = run_mod.read_json(self.path)
        return int(data.get("calls") or 0) if isinstance(data, dict) else 0

    def take(self, case_id: str) -> bool:
        """Count one call. False, and nothing counted, when the limit is reached."""
        with self._lock:
            data = run_mod.read_json(self.path)
            data = data if isinstance(data, dict) else {"calls": 0, "log": []}
            if self.limit is not None and data["calls"] >= self.limit:
                return False
            data["calls"] += 1
            data.setdefault("log", []).append({"case_id": case_id, "at": run_mod.now_utc()})
            run_mod.write_json(self.path, data)
            return True


class Verifier:
    def __init__(self, args: argparse.Namespace) -> None:
        self.args = args
        self.rundir: Path = args.run.resolve()
        self.source: str = source_key(args.source)
        self.verifier: str = args.verifier
        self.key = verifier_key(args.verifier, args.name)
        self.out = verify_dir(self.rundir, self.source, args.verifier, args.name)
        self.private = self.rundir / ".secondo" / f"verify-{self.source}-{self.key}"
        self.state_dir = self.private / "state"
        self.config_file = self.private / "config.toml"
        self.log_dir = self.private / "logs"
        self.jobs: int = max(1, args.jobs)
        self.env = run_mod.secondo_env(self.state_dir, self.config_file, self.jobs)
        self.budget = CallBudget(self.out, args.max_calls)
        self._print_lock = threading.Lock()

    def say(self, text: str) -> None:
        with self._print_lock:
            print(text, flush=True)

    def setup(self) -> None:
        self.state_dir.mkdir(parents=True, exist_ok=True)
        self.log_dir.mkdir(parents=True, exist_ok=True)
        self.out.mkdir(parents=True, exist_ok=True)
        self.config_file.write_text(f"max_jobs = {self.jobs}\n", encoding="utf-8")

    def run_case(self, case_id: str) -> str:
        """Returns `ok`, `failed`, `skipped` or `budget`."""
        path = self.out / f"{case_id}.json"
        if not self.args.force and is_verified(path):
            return "skipped"
        result = run_mod.read_json(self.rundir / self.source / f"{case_id}.json")
        if not isinstance(result, dict) or result.get("ok") is not True:
            self.say(f"{case_id}: failed: no successful result in {self.source}")
            return "failed"
        findings = result.get("findings") or []
        started_at = run_mod.now_utc()
        question = build_prompt(findings)
        if not findings:
            # Nothing to check: no call is made.
            verified = build_verified(
                result, {"ok": True, "job": {"state": "completed"}, "result": {"answer": "{\"findings\": []}"}},
                verifier=self.verifier, name=self.args.name, seconds=0.0,
                started_at=started_at, question=question,
            )
            verified["verifier"]["envelope"] = None
            run_mod.write_json(path, verified)
            self.say(f"{case_id}: ok, no findings, no call")
            return "ok"
        repo = (self.args.prepared_dir / case_id).resolve()
        if run_mod.commit_count(repo) != 2:
            self.say(f"{case_id}: failed: {repo} is not a prepared two-commit repository")
            return "failed"
        if not self.budget.take(case_id):
            self.say(f"{case_id}: not started, --max-calls {self.args.max_calls} reached")
            return "budget"

        arguments = ask_arguments(
            self.verifier, repo, question,
            model=self.args.model, effort=self.args.effort,
            timeout_seconds=self.args.timeout_seconds,
        )
        envelope: dict[str, Any] | None = None
        error: dict[str, Any] | None = None
        t0 = time.monotonic()
        client = McpClient(
            [str(self.args.secondo), "serve"],
            env=self.env,
            cwd=self.private,
            stderr_path=self.log_dir / f"{case_id}.stderr",
        )
        try:
            client.start()
            envelope = ask_once(client, arguments, self.args.timeout_seconds)
        except McpError as err:
            error = {"code": "transport", "message": str(err)}
        finally:
            client.close()
        verified = build_verified(
            result, envelope,
            verifier=self.verifier, name=self.args.name,
            seconds=time.monotonic() - t0, started_at=started_at,
            question=question, error=error,
        )
        run_mod.write_json(path, verified)
        info = verified["verifier"]
        usage = info["usage"]
        if info["ok"]:
            self.say(
                f"{case_id}: ok {info['seconds']:.0f} s, {info['answered']} of "
                f"{info['findings']} findings answered, in {usage['input_tokens']} "
                f"out {usage['output_tokens']}"
            )
            return "ok"
        self.say(f"{case_id}: failed {info['error']['code']}: {info['error']['message']}")
        return "failed"

    def run_case_safely(self, case_id: str) -> str:
        try:
            return self.run_case(case_id)
        except Exception as err:
            self.say(f"{case_id}: failed runner_error: {type(err).__name__}: {err}")
            return "failed"

    def run(self, ids: list[str]) -> dict[str, int]:
        counts = {"ok": 0, "failed": 0, "skipped": 0, "budget": 0}
        with ThreadPoolExecutor(max_workers=self.jobs) as pool:
            for outcome in pool.map(self.run_case_safely, ids):
                counts[outcome] += 1
        return counts


def case_ids(args: argparse.Namespace, directory: Path) -> list[str]:
    """Ids from `--id` and `--ids-file`, else every result file in `directory`."""
    ids = list(args.id)
    if args.ids_file is not None:
        ids += run_mod.read_ids_file(args.ids_file)
    if not ids:
        ids = sorted(p.stem for p in directory.glob("*.json") if not p.name.startswith(("_", ".")))
    seen: set[str] = set()
    return [i for i in ids if not (i in seen or seen.add(i))]


def _common(parser: argparse.ArgumentParser) -> None:
    parser.add_argument("--run", type=Path, required=True, metavar="RUNDIR")
    parser.add_argument("--from", dest="source", required=True,
                        help="the single run to verify, such as claude@p1")
    parser.add_argument("--verifier", required=True, choices=["claude", "codex"])
    parser.add_argument("--name", help="a label for this verification, added to its directory")
    parser.add_argument("--id", action="append", default=[], help="a case id; may repeat")
    parser.add_argument("--ids-file", type=Path, help="case ids, one per line")


def main_verify(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="Have another backend check each finding of a run.")
    _common(parser)
    parser.add_argument("--prepared-dir", type=Path, required=True,
                        help="prepared repositories, one per case id")
    parser.add_argument("--secondo", type=Path, required=True, help="the secondo binary")
    parser.add_argument("--jobs", type=int, default=1, help="cases verified at once")
    parser.add_argument("--model", help="passed to secondo_ask as given")
    parser.add_argument("--effort", help="passed to secondo_ask as given")
    parser.add_argument("--timeout-seconds", type=int, default=DEFAULT_TIMEOUT_SECONDS)
    parser.add_argument("--max-calls", type=int,
                        help="never make more than this many secondo_ask calls in this "
                        "output directory, counted over every invocation")
    parser.add_argument("--force", action="store_true", help="verify cases already done")
    args = parser.parse_args(argv)
    if args.timeout_seconds <= 0:
        parser.error("--timeout-seconds must be positive")
    try:
        verifier = Verifier(args)
        ids = case_ids(args, verifier.rundir / verifier.source)
    except (OSError, ValueError) as err:
        print(f"error: {err}", file=sys.stderr)
        return 2
    verifier.setup()
    with run_mod.file_lock(verifier.out / ".lock", blocking=False) as held:
        if not held:
            print(f"error: another verify.py is already writing {verifier.out}", file=sys.stderr)
            return 2
        verifier.say(
            f"{verifier.source} checked by {verifier.key}: {len(ids)} cases, "
            f"{verifier.jobs} at once, results in {verifier.out}"
        )
        counts = verifier.run(ids)
    verifier.say(
        f"{counts['ok']} ok, {counts['failed']} failed, {counts['skipped']} already done, "
        f"{counts['budget']} not started (call limit); "
        f"{verifier.budget.used()} secondo_ask calls so far in this directory"
    )
    if counts["budget"]:
        return 3
    return 1 if counts["failed"] else 0


def main_filter(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(
        prog="verify.py filter",
        description="Write a run with only the findings that pass a rule.",
    )
    _common(parser)
    parser.add_argument("--min-score", type=float, help="drop findings scored below this")
    parser.add_argument("--require-introduced", action="store_true",
                        help="drop findings the verifier says the change did not introduce")
    parser.add_argument("--drop-real-no", action="store_true",
                        help="drop findings the verifier says are not real")
    parser.add_argument("--as", dest="target", required=True,
                        help="directory name of the filtered run under RUNDIR")
    args = parser.parse_args(argv)
    try:
        source_dir = verify_dir(args.run, args.source, args.verifier, args.name)
        target = source_key(args.target)
    except ValueError as err:
        print(f"error: {err}", file=sys.stderr)
        return 2
    if target == args.source or target in RESERVED_NAMES:
        print(f"error: --as {target!r} would overwrite or hide other data", file=sys.stderr)
        return 2
    if not source_dir.is_dir():
        print(f"error: {source_dir} does not exist; run the verification first", file=sys.stderr)
        return 2
    ids = case_ids(args, source_dir)
    before = kept = unverified = written = 0
    for case_id in ids:
        result = run_mod.read_json(source_dir / f"{case_id}.json")
        if not isinstance(result, dict):
            print(f"{case_id}: no annotated result, left out", file=sys.stderr)
            continue
        filtered = filter_result(
            result,
            min_score=args.min_score,
            require_introduced=args.require_introduced,
            drop_real_no=args.drop_real_no,
            source=f"verify/{args.source}/{verifier_key(args.verifier, args.name)}",
        )
        run_mod.write_json(args.run / target / f"{case_id}.json", filtered)
        written += 1
        before += filtered["filter"]["findings_before"]
        kept += filtered["filter"]["findings_kept"]
        unverified += 0 if filtered["filter"]["verified"] else 1
    print(f"{target}: {written} cases, {kept} of {before} findings kept, "
          f"{unverified} cases copied without a verification")
    return 0 if written else 1


def main(argv: list[str] | None = None) -> int:
    argv = list(sys.argv[1:] if argv is None else argv)
    if argv and argv[0] == "filter":
        return main_filter(argv[1:])
    return main_verify(argv)


if __name__ == "__main__":
    raise SystemExit(main())
