#!/usr/bin/env python3
"""Run one single run of the benchmark: review every case with one setup.

    python3 bench/run.py --cases bench/cases/martian.jsonl --single claude \
        --out bench/runs/first --jobs 3 --max-usd 20

For each case it makes sure the two-commit repository exists, starts
`secondo serve`, calls `secondo_review` with `target: "commit"` and writes
`RUNDIR/<single>/<case id>.json`. A case that already has a result with
`ok: true` is skipped, so a stopped run can be started again.

Every review calls a real model and spends usage. `RUNDIR/spend.json` keeps
the running total, and `--max-usd` and `--max-input-tokens` stop the run
from starting new cases once the total reaches the limit.

secondo's own state and config are private to the run: the job database is
under `RUNDIR/.secondo/<single>/state` and the user config file is
`RUNDIR/.secondo/<single>/config.toml`. The owner's secondo state and config
are not read or written. The `claude` and `codex` CLIs keep their own
config and sign-in.

Standard library only, Python 3.10 or later.
"""

from __future__ import annotations

import argparse
import contextlib
import datetime
import json
import os
import re
import subprocess
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any, Callable, Iterator

sys.path.insert(0, str(Path(__file__).resolve().parent))

from mcp_client import McpClient, McpError  # noqa: E402

try:
    import fcntl
except ImportError:  # Windows
    fcntl = None  # type: ignore[assignment]

# single run -> the backend and whether Codex's built-in reviewer runs.
SINGLES: dict[str, dict[str, Any]] = {
    "claude": {"backend": "claude", "native": False},
    "claude2": {"backend": "claude", "native": False},
    "codex": {"backend": "codex", "native": False},
    "codex2": {"backend": "codex", "native": False},
    "codex-native": {"backend": "codex", "native": True},
}

# secondo caps `wait_seconds` and `wait_for_slot_seconds` at 600.
MAX_WAIT_SECONDS = 600
DEFAULT_TIMEOUT_SECONDS = 1800
MAX_ATTEMPTS = 2

# Errors that the same call cannot get past, so a second attempt is skipped.
NO_RETRY_CODES = {
    "backend_missing",
    "backend_signed_out",
    "invalid_argument",
    "not_a_repository",
    "nothing_to_review",
    "prepare_failed",
    "recursion_refused",
    "setup_error",
    "workspace_unresolved",
}

_SAFE_NAME = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]*$")


# -- cases -----------------------------------------------------------------


def load_cases(path: Path) -> list[dict[str, Any]]:
    """Read a case list: one JSON object per line, blank lines ignored."""
    cases = []
    with open(path, encoding="utf-8") as handle:
        for number, line in enumerate(handle, 1):
            line = line.strip()
            if not line:
                continue
            case = json.loads(line)
            if not isinstance(case, dict) or not isinstance(case.get("id"), str):
                raise ValueError(f"{path}:{number}: a case needs a string `id`")
            if not _SAFE_NAME.match(case["id"]):
                raise ValueError(f"{path}:{number}: case id {case['id']!r} is not a file name")
            cases.append(case)
    return cases


def read_ids_file(path: Path) -> list[str]:
    """Case ids, one per line. Blank lines and `#` comments are ignored."""
    ids = []
    for line in path.read_text(encoding="utf-8").splitlines():
        line = line.split("#", 1)[0].strip()
        if line:
            ids.append(line)
    return ids


def select_cases(cases: list[dict[str, Any]], ids: list[str] | None) -> list[dict[str, Any]]:
    """The cases to run, in the order of the case list. Unknown ids are an error."""
    if not ids:
        return list(cases)
    known = {case["id"] for case in cases}
    missing = [case_id for case_id in ids if case_id not in known]
    if missing:
        raise ValueError("case ids not in the case list: " + ", ".join(missing))
    wanted = set(ids)
    return [case for case in cases if case["id"] in wanted]


# -- names and paths -------------------------------------------------------


def run_key(single: str, variant: str | None) -> str:
    """The directory name of a single run: `<single>` or `<single>@<variant>`."""
    if single not in SINGLES:
        raise ValueError(f"unknown single run {single!r}")
    if not variant:
        return single
    if not _SAFE_NAME.match(variant):
        raise ValueError(f"variant {variant!r} must be letters, digits, '.', '_' or '-'")
    return f"{single}@{variant}"


def result_path(out: Path, key: str, case_id: str) -> Path:
    return out / key / f"{case_id}.json"


def write_json(path: Path, data: Any) -> None:
    """Write through a temporary file, so a reader never sees half a file."""
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(f".{path.name}.{os.getpid()}.{threading.get_ident()}.tmp")
    tmp.write_text(json.dumps(data, indent=1, ensure_ascii=False) + "\n", encoding="utf-8")
    os.replace(tmp, path)


def read_json(path: Path) -> Any:
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None


def is_done(path: Path) -> bool:
    """True when the result file exists and records a successful review."""
    data = read_json(path)
    return isinstance(data, dict) and data.get("ok") is True


def should_run(path: Path, force: bool) -> bool:
    return force or not is_done(path)


# -- the tool call ---------------------------------------------------------


def review_arguments(
    single: str,
    workspace: Path | str,
    *,
    model: str | None = None,
    effort: str | None = None,
    timeout_seconds: int = DEFAULT_TIMEOUT_SECONDS,
    context: str | None = None,
) -> dict[str, Any]:
    """Arguments of `secondo_review` for one case under one single run."""
    spec = SINGLES[single]
    arguments: dict[str, Any] = {
        "workspace": str(workspace),
        "target": "commit",
        "commit": "HEAD",
        "backend": spec["backend"],
        "wait_seconds": min(MAX_WAIT_SECONDS, timeout_seconds),
        "wait_for_slot_seconds": MAX_WAIT_SECONDS,
        "timeout_seconds": timeout_seconds,
    }
    if spec["native"]:
        arguments["native"] = True
    if model:
        arguments["model"] = model
    if effort:
        arguments["effort"] = effort
    if context:
        arguments["context"] = context
    return arguments


def job_state(envelope: dict[str, Any]) -> str | None:
    job = envelope.get("job")
    return job.get("state") if isinstance(job, dict) else None


def review_once(
    client: McpClient, arguments: dict[str, Any], timeout_seconds: int
) -> dict[str, Any]:
    """Call `secondo_review` and wait until the job is no longer running.

    The first call holds for at most 600 s. A job still running then is
    collected with `secondo_job_result`, again 600 s at a time.
    """
    slack = 120
    envelope = client.call_tool(
        "secondo_review",
        arguments,
        timeout=arguments["wait_seconds"] + arguments["wait_for_slot_seconds"] + slack,
    )
    deadline = time.monotonic() + timeout_seconds + slack
    while job_state(envelope) == "running":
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
                    "message": f"job {job_id} was still running {timeout_seconds + slack} s "
                    "after the review call returned, and was cancelled",
                    "retryable": True,
                },
            }
        wait = int(max(1, min(MAX_WAIT_SECONDS, remaining)))
        envelope = client.call_tool(
            "secondo_job_result",
            {"job_id": job_id, "wait_seconds": wait},
            timeout=wait + slack,
        )
    return envelope


# -- the result file -------------------------------------------------------


def usage_of(envelope: dict[str, Any] | None) -> dict[str, Any]:
    """Token counts of an envelope. `cost_usd` is present only when reported."""
    usage = (envelope or {}).get("usage")
    if not isinstance(usage, dict):
        return {"input_tokens": None, "output_tokens": None, "cached_input_tokens": None}
    out: dict[str, Any] = {
        "input_tokens": usage.get("input_tokens"),
        "output_tokens": usage.get("output_tokens"),
        "cached_input_tokens": usage.get("cached_input_tokens"),
    }
    if usage.get("cost_usd") is not None:
        out["cost_usd"] = usage["cost_usd"]
    return out


def envelope_error(envelope: dict[str, Any]) -> dict[str, Any] | None:
    """Why an envelope is not a usable review, or None when it is one."""
    if not isinstance(envelope, dict) or "ok" not in envelope:
        return {"code": "bad_envelope", "message": "the tool returned no result envelope"}
    error = envelope.get("error")
    if not envelope.get("ok") or error:
        error = error if isinstance(error, dict) else {}
        out = {
            "code": error.get("code") or "unknown",
            "message": error.get("message") or "the envelope has ok false and no error",
        }
        if "retryable" in error:
            out["retryable"] = error["retryable"]
        return out
    state = job_state(envelope)
    if state != "completed":
        return {"code": "not_completed", "message": f"the job state is {state!r}"}
    result = envelope.get("result")
    if not isinstance(result, dict) or not isinstance(result.get("findings"), list):
        message = "the envelope has no findings list"
        if envelope.get("raw") is not None:
            message += ": the backend output could not be parsed and is in `envelope.raw`"
        return {"code": "unparsed_output", "message": message}
    return None


def build_result(
    case_id: str,
    single: str,
    envelope: dict[str, Any] | None,
    *,
    seconds: float,
    started_at: str,
    secondo_version: str | None,
    variant: str | None = None,
    error: dict[str, Any] | None = None,
    cli_versions: dict[str, str] | None = None,
    requested: dict[str, Any] | None = None,
    attempts: list[dict[str, Any]] | None = None,
) -> dict[str, Any]:
    """The result file of one case, from the envelope of its last attempt.

    `error` is a failure outside the envelope (prepare, transport). Without
    it the envelope decides. `seconds` is the wall clock of the attempt. The
    file's `seconds` is the job's own duration when the envelope reports one.
    """
    envelope = envelope if isinstance(envelope, dict) else None
    if error is None:
        error = envelope_error(envelope) if envelope is not None else {
            "code": "no_envelope",
            "message": "the review returned nothing",
        }
    job = (envelope or {}).get("job")
    job = job if isinstance(job, dict) else {}
    resolved = job.get("resolved") if isinstance(job.get("resolved"), dict) else {}
    result = (envelope or {}).get("result")
    result = result if isinstance(result, dict) else {}
    backend = job.get("backend") or SINGLES[single]["backend"]

    cli_version = resolved.get("cli_version")
    cli_version_source = "envelope" if cli_version else None
    if not cli_version and cli_versions and cli_versions.get(backend):
        # Only Codex reviews carry the CLI version in the envelope.
        cli_version = cli_versions[backend]
        cli_version_source = "secondo_backends"

    duration_ms = job.get("duration_ms")
    job_seconds = round(duration_ms / 1000, 3) if isinstance(duration_ms, (int, float)) else None

    return {
        "case_id": case_id,
        "single": single,
        "variant": variant,
        "ok": error is None,
        "error": error,
        "seconds": job_seconds if job_seconds is not None else round(seconds, 3),
        "wall_seconds": round(seconds, 3),
        "backend": backend,
        "native": bool(SINGLES[single]["native"]),
        "model": resolved.get("model"),
        "effort": resolved.get("effort"),
        "cli_version": cli_version,
        "cli_version_source": cli_version_source,
        "secondo_version": secondo_version,
        "requested": requested or {},
        "job_id": job.get("id"),
        "verdict": result.get("verdict"),
        "summary": result.get("summary"),
        "findings": result.get("findings") if isinstance(result.get("findings"), list) else [],
        "coverage": result.get("coverage"),
        "coverage_gaps": result.get("coverage_gaps"),
        "usage": usage_of(envelope),
        "warnings": list((envelope or {}).get("warnings") or []),
        "started_at": started_at,
        "attempts": attempts or [],
        "envelope": envelope,
    }


def attempt_summary(result: dict[str, Any]) -> dict[str, Any]:
    """What is kept of an attempt in the `attempts` list of the result file."""
    return {
        "ok": result["ok"],
        "error": result["error"],
        "seconds": result["seconds"],
        "started_at": result["started_at"],
        "job_id": result["job_id"],
        "usage": result["usage"],
    }


def should_retry(result: dict[str, Any], attempt: int) -> bool:
    """A failed case is tried once more, unless the error cannot change."""
    if result["ok"] or attempt >= MAX_ATTEMPTS:
        return False
    return (result.get("error") or {}).get("code") not in NO_RETRY_CODES


# -- spend -----------------------------------------------------------------

_COUNTERS = ("cases", "failed", "attempts", "seconds", "input_tokens", "output_tokens",
             "cached_input_tokens", "cost_usd", "cases_with_cost", "cases_without_usage")


def _empty_counters() -> dict[str, Any]:
    counters: dict[str, Any] = {name: 0 for name in _COUNTERS}
    counters["seconds"] = 0.0
    counters["cost_usd"] = 0.0
    return counters


def add_to_spend(
    spend: dict[str, Any], key: str, result: dict[str, Any], final: bool = True
) -> dict[str, Any]:
    """Add one attempt to the totals. Failed attempts count: they were paid for.

    `spend` has `singles` (one entry per single run directory) and `backends`
    (the same counters summed per backend). `final` is false for an attempt
    that is tried again: it adds to `attempts`, seconds and tokens, and not
    to `cases` or `failed`. Returns `spend`.
    """
    usage = result.get("usage") or {}
    backend = result.get("backend") or "unknown"
    singles = spend.setdefault("singles", {})
    backends = spend.setdefault("backends", {})
    for entry in (
        singles.setdefault(key, {"backend": backend, **_empty_counters()}),
        backends.setdefault(backend, _empty_counters()),
    ):
        entry["attempts"] += 1
        if final:
            entry["cases"] += 1
            if not result.get("ok"):
                entry["failed"] += 1
        entry["seconds"] = round(entry["seconds"] + (result.get("seconds") or 0), 3)
        for name in ("input_tokens", "output_tokens", "cached_input_tokens"):
            entry[name] += usage.get(name) or 0
        if usage.get("cost_usd") is not None:
            entry["cost_usd"] = round(entry["cost_usd"] + usage["cost_usd"], 6)
            entry["cases_with_cost"] += 1
        if not usage.get("input_tokens") and not usage.get("output_tokens"):
            # Codex's native reviewer reports no token counts.
            entry["cases_without_usage"] += 1
    spend["updated_at"] = now_utc()
    return spend


def limit_reached(
    spend: dict[str, Any],
    backend: str,
    max_usd: float | None,
    max_input_tokens: int | None,
) -> str | None:
    """Why no new case may start, or None.

    Both limits apply to the totals of this single run's backend in the run
    directory, over every single run and every earlier invocation. `claude`
    and `claude2` share the dollar limit. `codex`, `codex2` and
    `codex-native` share the token limit.
    """
    totals = (spend.get("backends") or {}).get(backend) or {}
    cost = totals.get("cost_usd") or 0
    if max_usd is not None and cost >= max_usd:
        return f"--max-usd {max_usd:g} reached: {backend} cost in this run directory is ${cost:.4f}"
    tokens = totals.get("input_tokens") or 0
    if max_input_tokens is not None and tokens >= max_input_tokens:
        return (
            f"--max-input-tokens {max_input_tokens} reached: {backend} input tokens "
            f"in this run directory are {tokens}"
        )
    return None


@contextlib.contextmanager
def file_lock(path: Path, blocking: bool = True) -> Iterator[bool]:
    """An exclusive lock on a lock file. Yields False when it is held elsewhere."""
    path.parent.mkdir(parents=True, exist_ok=True)
    with open(path, "a+") as handle:
        held = True
        if fcntl is not None:
            try:
                fcntl.flock(handle, fcntl.LOCK_EX | (0 if blocking else fcntl.LOCK_NB))
            except OSError:
                held = False
        try:
            yield held
        finally:
            if held and fcntl is not None:
                fcntl.flock(handle, fcntl.LOCK_UN)


class SpendLedger:
    """`RUNDIR/spend.json`, shared by every run.py that uses the run directory."""

    def __init__(self, out: Path) -> None:
        self.path = out / "spend.json"
        self._lock_path = out / ".spend.lock"
        self._thread_lock = threading.Lock()

    def read(self) -> dict[str, Any]:
        data = read_json(self.path)
        return data if isinstance(data, dict) else {}

    def add(self, key: str, result: dict[str, Any], final: bool = True) -> dict[str, Any]:
        with self._thread_lock, file_lock(self._lock_path):
            spend = add_to_spend(self.read(), key, result, final)
            write_json(self.path, spend)
            return spend

    def limit_reached(
        self, backend: str, max_usd: float | None, max_input_tokens: int | None
    ) -> str | None:
        if max_usd is None and max_input_tokens is None:
            return None
        return limit_reached(self.read(), backend, max_usd, max_input_tokens)


# -- prepared repositories -------------------------------------------------


def load_prepare() -> Callable[..., Any] | None:
    """`prepare(case, dest, cache, *, force=False) -> Path` from `bench/prepare.py`."""
    try:
        import prepare as prepare_module  # type: ignore[import-not-found]
    except ImportError:
        return None
    function = getattr(prepare_module, "prepare", None)
    return function if callable(function) else None


def commit_count(repo: Path) -> int | None:
    """Commits reachable from HEAD, or None when `repo` is not a repository."""
    if not (repo / ".git").exists():
        return None
    try:
        done = subprocess.run(
            ["git", "-C", str(repo), "rev-list", "--count", "HEAD"],
            capture_output=True,
            text=True,
            timeout=120,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        return None
    if done.returncode != 0:
        return None
    try:
        return int(done.stdout.strip())
    except ValueError:
        return None


class Preparer:
    """Finds or builds the two-commit repository of a case."""

    def __init__(
        self,
        prepared_dir: Path,
        cache_dir: Path,
        prepare: Callable[..., Any] | None,
    ) -> None:
        self.prepared_dir = prepared_dir
        self.cache_dir = cache_dir
        self.prepare = prepare
        self._locks: dict[str, threading.Lock] = {}
        self._guard = threading.Lock()

    def _lock_for(self, case: dict[str, Any]) -> threading.Lock:
        # Cases of one upstream repository share a clone in the cache.
        name = str(case.get("repo") or case["id"])
        with self._guard:
            return self._locks.setdefault(name, threading.Lock())

    def ensure(self, case: dict[str, Any]) -> Path:
        """The path of the prepared repository. Raises RuntimeError if there is none."""
        dest = self.prepared_dir / case["id"]
        with self._lock_for(case):
            repo = dest
            if commit_count(dest) is None:
                if self.prepare is None:
                    raise RuntimeError(
                        f"{dest} is not a prepared repository and bench/prepare.py "
                        "could not be imported"
                    )
                self.cache_dir.mkdir(parents=True, exist_ok=True)
                self.prepared_dir.mkdir(parents=True, exist_ok=True)
                if dest.exists() and any(dest.iterdir()):
                    # Left by a prepare that was stopped half way: build it again.
                    made = self.prepare(case, dest, self.cache_dir, force=True)
                else:
                    made = self.prepare(case, dest, self.cache_dir)
                repo = Path(made) if made else dest
            count = commit_count(repo)
        if count != 2:
            raise RuntimeError(
                f"{repo} must be a git repository with exactly two commits, found {count}"
            )
        return repo.resolve()


# -- running ---------------------------------------------------------------


def now_utc() -> str:
    return datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def secondo_env(state_dir: Path, config_file: Path, jobs: int) -> dict[str, str]:
    """The server's environment: the caller's, with private secondo state."""
    env = dict(os.environ)
    env["SECONDO_STATE_DIR"] = str(state_dir)
    env["SECONDO_CONFIG"] = str(config_file)
    env["SECONDO_MAX_JOBS"] = str(jobs)
    return env


class Runner:
    def __init__(self, args: argparse.Namespace) -> None:
        self.args = args
        self.single: str = args.single
        self.backend: str = SINGLES[self.single]["backend"]
        self.key = run_key(self.single, args.variant)
        self.out: Path = args.out.resolve()
        self.private = self.out / ".secondo" / self.key
        self.state_dir = self.private / "state"
        self.config_file = self.private / "config.toml"
        self.log_dir = self.private / "logs"
        self.jobs: int = max(1, args.jobs)
        self.env = secondo_env(self.state_dir, self.config_file, self.jobs)
        self.ledger = SpendLedger(self.out)
        self.preparer = Preparer(args.prepared_dir.resolve(), args.cache.resolve(), load_prepare())
        self.context: str | None = None
        if args.context_file is not None:
            self.context = args.context_file.read_text(encoding="utf-8")
        self.requested = {
            "model": args.model,
            "effort": args.effort,
            "timeout_seconds": args.timeout_seconds,
            "context_file": str(args.context_file) if args.context_file else None,
        }
        self.secondo_version: str | None = None
        self.cli_versions: dict[str, str] = {}
        self.stop_reason: str | None = None
        self._stop = threading.Event()
        self._print_lock = threading.Lock()
        self._clients: set[McpClient] = set()
        self._clients_lock = threading.Lock()

    def say(self, text: str) -> None:
        with self._print_lock:
            print(text, flush=True)

    def client(self, log_name: str) -> McpClient:
        return McpClient(
            [str(self.args.secondo), "serve"],
            env=self.env,
            cwd=self.private,
            stderr_path=self.log_dir / f"{log_name}.stderr",
        )

    def setup(self) -> None:
        """Private state, private config, and one free call for the versions."""
        self.state_dir.mkdir(parents=True, exist_ok=True)
        self.log_dir.mkdir(parents=True, exist_ok=True)
        # `max_jobs` is a user-file setting. SECONDO_MAX_JOBS says the same.
        self.config_file.write_text(f"max_jobs = {self.jobs}\n", encoding="utf-8")
        with self.client("_setup") as client:
            self.secondo_version = client.server_info.get("version")
            report = client.call_tool("secondo_backends", {}, timeout=120)
        backends = []
        for entry in report.get("backends") or []:
            if not isinstance(entry, dict):
                continue
            auth = entry.get("auth") if isinstance(entry.get("auth"), dict) else {}
            backends.append(
                {
                    "backend": entry.get("backend"),
                    "installed": entry.get("installed"),
                    "version": entry.get("version"),
                    "auth_state": auth.get("state"),
                }
            )
            if entry.get("backend") and entry.get("version"):
                self.cli_versions[entry["backend"]] = entry["version"]
        write_json(
            self.out / self.key / "_run.json",
            {
                "single": self.single,
                "variant": self.args.variant,
                "started_at": now_utc(),
                "cases_file": str(self.args.cases),
                "jobs": self.jobs,
                "requested": self.requested,
                "context": self.context,
                "secondo_version": self.secondo_version,
                "secondo_bin": str(self.args.secondo),
                "backends": backends,
            },
        )

    def attempt(self, case: dict[str, Any], repo: Path, attempt: int) -> dict[str, Any]:
        """One review of one case. Never raises: a failure is a failed result."""
        started_at = now_utc()
        t0 = time.monotonic()
        envelope: dict[str, Any] | None = None
        error: dict[str, Any] | None = None
        arguments = review_arguments(
            self.single,
            repo,
            model=self.args.model,
            effort=self.args.effort,
            timeout_seconds=self.args.timeout_seconds,
            context=self.context,
        )
        client = self.client(f"{case['id']}.{attempt}")
        with self._clients_lock:
            self._clients.add(client)
        try:
            client.start()
            envelope = review_once(client, arguments, self.args.timeout_seconds)
        except McpError as err:
            error = {"code": "transport", "message": str(err)}
        finally:
            with self._clients_lock:
                self._clients.discard(client)
            client.close()
        return build_result(
            case["id"],
            self.single,
            envelope,
            seconds=time.monotonic() - t0,
            started_at=started_at,
            secondo_version=self.secondo_version,
            variant=self.args.variant,
            error=error,
            cli_versions=self.cli_versions,
            requested=self.requested,
        )

    def budget_stop(self) -> str | None:
        reason = self.ledger.limit_reached(
            self.backend, self.args.max_usd, self.args.max_input_tokens
        )
        if reason and self.stop_reason is None:
            self.stop_reason = reason
            self.say(f"budget: {reason}. No new case is started.")
        return reason

    def run_case(self, case: dict[str, Any]) -> str:
        """Returns `ok`, `failed`, `skipped`, `budget` or `stopped`."""
        case_id = case["id"]
        path = result_path(self.out, self.key, case_id)
        if not should_run(path, self.args.force):
            return "skipped"
        if self._stop.is_set():
            return "stopped"
        if self.budget_stop():
            return "budget"

        attempts: list[dict[str, Any]] = []
        try:
            repo = self.preparer.ensure(case)
        except Exception as err:  # prepare.py is another module: report, do not die
            result = build_result(
                case_id,
                self.single,
                None,
                seconds=0.0,
                started_at=now_utc(),
                secondo_version=self.secondo_version,
                variant=self.args.variant,
                error={"code": "prepare_failed", "message": f"{type(err).__name__}: {err}"},
                cli_versions=self.cli_versions,
                requested=self.requested,
            )
            result["attempts"] = [attempt_summary(result)]
            write_json(path, result)
            self.say(f"{self.key} {case_id}: failed prepare_failed: {err}")
            return "failed"

        attempt = 0
        while True:
            attempt += 1
            result = self.attempt(case, repo, attempt)
            attempts.append(attempt_summary(result))
            again = (
                should_retry(result, attempt)
                and not self._stop.is_set()
                and not self.budget_stop()
            )
            self.ledger.add(self.key, result, final=not again)
            if not again:
                break
            self.say(
                f"{self.key} {case_id}: attempt {attempt} failed "
                f"({result['error']['code']}), trying once more"
            )
        result["attempts"] = attempts
        write_json(path, result)
        usage = result["usage"]
        cost = f" ${usage['cost_usd']:.4f}" if usage.get("cost_usd") is not None else ""
        if result["ok"]:
            self.say(
                f"{self.key} {case_id}: ok {result['seconds']:.0f} s, "
                f"{len(result['findings'])} findings, verdict {result['verdict']}, "
                f"in {usage['input_tokens']} out {usage['output_tokens']}{cost}"
            )
            return "ok"
        self.say(
            f"{self.key} {case_id}: failed {result['error']['code']}: "
            f"{result['error']['message']}"
        )
        return "failed"

    def run_case_safely(self, case: dict[str, Any]) -> str:
        """`run_case`, with a bug in this script reported as one failed case."""
        try:
            return self.run_case(case)
        except Exception as err:
            self.say(f"{self.key} {case['id']}: failed runner_error: {type(err).__name__}: {err}")
            return "failed"

    def stop(self) -> None:
        """Stop starting cases and close every server, which stops its jobs."""
        self._stop.set()
        with self._clients_lock:
            clients = list(self._clients)
        for client in clients:
            with contextlib.suppress(Exception):
                client.close(timeout=20)

    def run(self, cases: list[dict[str, Any]]) -> dict[str, int]:
        counts = {"ok": 0, "failed": 0, "skipped": 0, "budget": 0, "stopped": 0}
        pool = ThreadPoolExecutor(max_workers=self.jobs)
        futures = [pool.submit(self.run_case_safely, case) for case in cases]
        try:
            for future in futures:
                counts[future.result()] += 1
        except KeyboardInterrupt:
            self.say("interrupted: stopping running reviews")
            self.stop()
            for future in futures:
                future.cancel()
            pool.shutdown(wait=True)
            raise
        pool.shutdown(wait=True)
        return counts


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    here = Path(__file__).resolve().parent
    parser = argparse.ArgumentParser(
        description="Review benchmark cases with one single run and store the results.",
    )
    parser.add_argument("--cases", type=Path, required=True, help="case list (JSON lines)")
    parser.add_argument("--single", required=True, choices=sorted(SINGLES))
    parser.add_argument("--id", action="append", default=[], help="a case id; may repeat")
    parser.add_argument("--ids-file", type=Path, help="case ids, one per line")
    parser.add_argument("--out", type=Path, required=True, metavar="RUNDIR")
    parser.add_argument("--jobs", type=int, default=1, help="cases reviewed at once")
    parser.add_argument("--max-usd", type=float, help="stop once the backend's cost reaches this")
    parser.add_argument(
        "--max-input-tokens", type=int, help="stop once the backend's input tokens reach this"
    )
    parser.add_argument("--model", help="passed to secondo_review as given")
    parser.add_argument("--effort", help="passed to secondo_review as given")
    parser.add_argument("--timeout-seconds", type=int, default=DEFAULT_TIMEOUT_SECONDS)
    parser.add_argument("--variant", help="results go to RUNDIR/<single>@<variant>/; names a different binary or context")
    parser.add_argument("--context-file", type=Path, help="text passed as the `context` argument")
    parser.add_argument("--force", action="store_true", help="run cases that already succeeded")
    parser.add_argument(
        "--secondo",
        type=Path,
        default=os.environ.get("SECONDO_BIN") or "secondo",
        help="the secondo binary (default: $SECONDO_BIN, else `secondo` on PATH)",
    )
    parser.add_argument(
        "--prepared-dir",
        type=Path,
        help="prepared repositories, one per case id (default: RUNDIR/prepared)",
    )
    parser.add_argument(
        "--cache", type=Path, default=here / "runs" / "cache", help="clone cache of prepare.py"
    )
    args = parser.parse_args(argv)
    if args.timeout_seconds <= 0:
        parser.error("--timeout-seconds must be positive")
    if args.context_file and not args.variant:
        parser.error("--context-file needs --variant")
    try:
        run_key(args.single, args.variant)
    except ValueError as err:
        parser.error(str(err))
    if args.prepared_dir is None:
        args.prepared_dir = args.out / "prepared"
    return args


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    try:
        ids = list(args.id)
        if args.ids_file is not None:
            ids += read_ids_file(args.ids_file)
        cases = select_cases(load_cases(args.cases), ids)
    except (OSError, ValueError) as err:
        print(f"error: {err}", file=sys.stderr)
        return 2

    runner = Runner(args)
    with file_lock(runner.out / runner.key / ".lock", blocking=False) as held:
        if not held:
            print(
                f"error: another run.py is already running {runner.key} in {runner.out}",
                file=sys.stderr,
            )
            return 2
        try:
            runner.setup()
        except (McpError, OSError) as err:
            print(f"error: cannot start secondo: {err}", file=sys.stderr)
            return 2
        runner.say(
            f"{runner.key}: {len(cases)} cases, {runner.jobs} at once, "
            f"secondo {runner.secondo_version}, results in {runner.out / runner.key}"
        )
        try:
            counts = runner.run(cases)
        except KeyboardInterrupt:
            return 130

    totals = (runner.ledger.read().get("singles") or {}).get(runner.key) or {}
    runner.say(
        f"{runner.key}: {counts['ok']} ok, {counts['failed']} failed, "
        f"{counts['skipped']} already done, {counts['budget']} not started (budget)"
    )
    if totals:
        runner.say(
            f"{runner.key} total so far: {totals['cases']} cases, {totals['attempts']} reviews, "
            f"{totals['seconds']:.0f} s, "
            f"input {totals['input_tokens']}, output {totals['output_tokens']}, "
            f"cached {totals['cached_input_tokens']}, ${totals['cost_usd']:.4f} "
            f"({totals['cases_with_cost']} with a cost)"
        )
    if runner.stop_reason:
        runner.say(f"stopped by the budget guard: {runner.stop_reason}")
        return 3
    return 1 if counts["failed"] else 0


if __name__ == "__main__":
    raise SystemExit(main())
