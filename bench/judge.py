#!/usr/bin/env python3
"""Model judges that decide whether a finding matches a golden comment.

The method follows step 3 of Martian's Code Review Bench
(https://github.com/withmartian/code-review-benchmark, MIT licence,
`offline/code_review_benchmark/step3_judge_comments.py`). `SYSTEM_PROMPT` and
`JUDGE_PROMPT` are copied from that file without change.

Differences from Martian's pipeline:

- No extraction step. Martian asks a model to split each review comment into
  single issues (`step2_extract_comments.py`). secondo already returns one
  finding per problem, so each finding is one candidate. The candidate text
  is the finding's title, its file and lines, and its body
  (`finding_text`). The recommendation is left out.
- No model dedup step (`step2_5_dedup_candidates.py`). Findings of one run
  are taken as they are. `score.py` merges duplicates only when it builds a
  union of two runs, with a fixed rule and no model.
- Two judges, one from each provider, and a match counts when both say yes.
  Martian runs one judge model at a time and publishes one result set per
  judge (Claude Opus 4.5, Claude Sonnet 4.5, GPT-5.2).
- The Claude judge is the `claude` CLI with no tools, not the API. Its model
  is the CLI default unless `--claude-model` is given; the model that
  answered is stored with every answer.
- Batch mode (the default) sends one call per case and judge that lists all
  golden comments and all findings and asks for the matching pairs. Martian
  sends one call per pair. `BATCH_PROMPT` keeps Martian's instruction lines
  and adds the list format. Pair mode (`mode="pair"`) is Martian's call
  exactly and is used to check that batching does not change answers.
- Martian's dashboard can filter golden comments by category profile. This
  scorer keeps every golden comment and reports recall by severity.

Every answer is cached in `RUNDIR/judge/` as one JSON file per
(judge model, prompt version, golden comment, finding text). Every model call
is logged to `RUNDIR/judge/calls.jsonl` with its token usage.

Standard library only.
"""

from __future__ import annotations

import hashlib
import json
import os
import shutil
import ssl
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path

# Copied from Martian's step3_judge_comments.py (MIT). Do not edit: the cache
# key depends on the prompt version, not on this text.
SYSTEM_PROMPT = "You are a precise code review evaluator. Always respond with valid JSON."

JUDGE_PROMPT = """You are evaluating AI code review tools.
Determine if the candidate issue matches the golden (expected) comment.

Golden Comment (the issue we're looking for):
{golden_comment}

Candidate Issue (from the tool's review):
{candidate}

Instructions:
- Determine if the candidate identifies the SAME underlying issue as the golden comment
- Accept semantic matches - different wording is fine if it's the same problem
- Focus on whether they point to the same bug, concern, or code issue

Respond with ONLY a JSON object:
{{"reasoning": "brief explanation", "match": true/false, "confidence": 0.0-1.0}}"""

# Ours. The three instruction lines in the middle are Martian's.
BATCH_PROMPT = """You are evaluating AI code review tools.
Determine which candidate issues match which golden (expected) comments.

Golden Comments (the issues we're looking for):
{golden_comments}

Candidate Issues (from the tool's review):
{candidates}

Instructions:
- Judge every pair of one golden comment and one candidate on its own, as if it were the only pair you were shown
- Determine if the candidate identifies the SAME underlying issue as the golden comment
- Accept semantic matches - different wording is fine if it's the same problem
- Focus on whether they point to the same bug, concern, or code issue
- One candidate may match several golden comments, and one golden comment may be matched by several candidates

Respond with ONLY a JSON object that has one entry for every pair, {n_pairs} entries in all:
{{"pairs": [{{"golden": "G1", "candidate": "C1", "reasoning": "brief explanation", "match": true/false, "confidence": 0.0-1.0}}]}}"""

PROMPT_VERSION = {"pair": "martian-pair-1", "batch": "martian-batch-1"}

OPENAI_URL = "https://api.openai.com/v1/chat/completions"
# Martian names GPT-5.2 as its OpenAI judge. It is served here.
DEFAULT_OPENAI_MODEL = "gpt-5.2"


def finding_text(finding: dict) -> str:
    """The candidate text shown to a judge for one secondo finding."""
    title = str(finding.get("title") or "").strip()
    body = str(finding.get("body") or "").strip()
    place = str(finding.get("file") or "").strip()
    start, end = finding.get("line_start"), finding.get("line_end")
    if place and start is not None:
        place += f":{start}" if end in (None, start) else f":{start}-{end}"
    parts = [p for p in (title, f"Location: {place}" if place else "", body) if p]
    return "\n".join(parts)


def cache_key(model: str, prompt_version: str, golden_comment: str, finding: str) -> str:
    """Hash of everything that decides a judge answer."""
    blob = json.dumps([model, prompt_version, golden_comment, finding], ensure_ascii=False)
    return hashlib.sha256(blob.encode("utf-8")).hexdigest()


class Cache:
    """One JSON file per judged pair, plus a log of model calls."""

    def __init__(self, directory: str | os.PathLike):
        self.dir = Path(directory)
        self.dir.mkdir(parents=True, exist_ok=True)
        self._lock = threading.Lock()
        self.new_calls: list[dict] = []

    def _path(self, key: str) -> Path:
        return self.dir / f"{key}.json"

    def get(self, key: str) -> dict | None:
        try:
            with open(self._path(key), encoding="utf-8") as f:
                return json.load(f)
        except (OSError, ValueError):
            return None

    def put(self, key: str, value: dict) -> None:
        tmp = self._path(key).with_suffix(f".{os.getpid()}.{threading.get_ident()}.tmp")
        with open(tmp, "w", encoding="utf-8") as f:
            json.dump(value, f, ensure_ascii=False, indent=1)
        os.replace(tmp, self._path(key))

    def log_call(self, record: dict) -> None:
        with self._lock:
            self.new_calls.append(record)
            with open(self.dir / "calls.jsonl", "a", encoding="utf-8") as f:
                f.write(json.dumps(record, ensure_ascii=False) + "\n")


class Judge:
    """A judge answers, for one case, which (golden, candidate) pairs match.

    `name` is the short label used in reports ("gpt", "claude"). `model` is
    part of the cache key. `decide` returns one dict per pair, keyed by
    (golden index, candidate index), with at least `match` (bool); pairs it
    leaves out are treated as failed and are not cached. It also returns a
    list of call records (token usage) for the log.
    """

    name = "judge"
    model = "none"

    def decide(self, golden: list[str], candidates: list[str], mode: str) -> tuple[dict, list[dict]]:
        raise NotImplementedError


def _strip_fence(text: str) -> str:
    text = text.strip()
    if text.startswith("```"):
        parts = text.split("```")
        text = parts[1] if len(parts) > 1 else text
        if text.startswith("json"):
            text = text[4:]
    return text.strip()


def _index(label, prefix: str, count: int) -> int | None:
    digits = "".join(ch for ch in str(label) if ch.isdigit())
    if not digits:
        return None
    i = int(digits) - 1
    return i if 0 <= i < count else None


def parse_batch(text: str, n_golden: int, n_candidates: int) -> dict:
    """Read a batch answer into {(golden index, candidate index): answer}."""
    data = json.loads(_strip_fence(text))
    out = {}
    for item in data.get("pairs", []):
        g = _index(item.get("golden"), "G", n_golden)
        c = _index(item.get("candidate"), "C", n_candidates)
        if g is None or c is None or not isinstance(item.get("match"), bool):
            continue
        out[(g, c)] = {
            "match": item["match"],
            "confidence": item.get("confidence"),
            "reasoning": item.get("reasoning"),
        }
    return out


def parse_pair(text: str) -> dict:
    data = json.loads(_strip_fence(text))
    if not isinstance(data.get("match"), bool):
        raise ValueError("no boolean match in judge answer")
    return {"match": data["match"], "confidence": data.get("confidence"), "reasoning": data.get("reasoning")}


def batch_prompt(golden: list[str], candidates: list[str]) -> str:
    return BATCH_PROMPT.format(
        golden_comments="\n\n".join(f"G{i + 1}: {g}" for i, g in enumerate(golden)),
        candidates="\n\n".join(f"C{i + 1}: {c}" for i, c in enumerate(candidates)),
        n_pairs=len(golden) * len(candidates),
    )


class LLMJudge(Judge):
    """Shared prompt building and parsing. Subclasses implement `complete`."""

    retries = 3

    def complete(self, prompt: str) -> tuple[str, dict]:
        """Send one prompt. Return the answer text and a usage record."""
        raise NotImplementedError

    def _ask(self, prompt: str, parse, calls: list[dict], mode: str):
        last = None
        for attempt in range(self.retries):
            started = time.time()
            try:
                text, usage = self.complete(prompt)
                usage = dict(usage, judge=self.name, model=self.model, mode=mode,
                             seconds=round(time.time() - started, 2))
                calls.append(usage)
                return parse(text)
            except Exception as err:  # noqa: BLE001 - any failure is retried, then reported
                last = err
                time.sleep(2 ** attempt)
        calls.append({"judge": self.name, "model": self.model, "mode": mode, "error": str(last)})
        return None

    def decide(self, golden, candidates, mode="batch"):
        calls: list[dict] = []
        if mode == "pair":
            out = {}
            for gi, g in enumerate(golden):
                for ci, c in enumerate(candidates):
                    answer = self._ask(JUDGE_PROMPT.format(golden_comment=g, candidate=c), parse_pair, calls, mode)
                    if answer is not None:
                        out[(gi, ci)] = answer
            return out, calls
        want = len(golden) * len(candidates)

        def parse(text):
            got = parse_batch(text, len(golden), len(candidates))
            if len(got) != want:
                raise ValueError(f"batch answer has {len(got)} of {want} pairs")
            return got

        out = self._ask(batch_prompt(golden, candidates), parse, calls, mode)
        return out or {}, calls


class OpenAIJudge(LLMJudge):
    """GPT through the OpenAI chat completions API.

    The bearer token is a placeholder: in this environment the network proxy
    adds the real key. Set OPENAI_API_KEY to use a real one elsewhere.
    """

    name = "gpt"

    def __init__(self, model: str = DEFAULT_OPENAI_MODEL, timeout: int = 180):
        self.model = model
        self.timeout = timeout
        cafile = os.environ.get("SSL_CERT_FILE") or None
        self._ctx = ssl.create_default_context(cafile=cafile)

    def complete(self, prompt):
        body = {
            "model": self.model,
            "messages": [
                {"role": "system", "content": SYSTEM_PROMPT},
                {"role": "user", "content": prompt},
            ],
            "response_format": {"type": "json_object"},
        }
        # Where a network proxy adds the key, OPENAI_API_KEY is unset and a
        # placeholder is sent for the proxy to replace.
        key = os.environ.get("OPENAI_API_KEY") or "placeholder"
        req = urllib.request.Request(
            OPENAI_URL,
            data=json.dumps(body).encode("utf-8"),
            headers={"Authorization": f"Bearer {key}", "Content-Type": "application/json"},
        )
        try:
            with urllib.request.urlopen(req, context=self._ctx, timeout=self.timeout) as resp:
                data = json.load(resp)
        except urllib.error.HTTPError as err:
            raise RuntimeError(f"OpenAI HTTP {err.code}: {err.read()[:300]!r}") from err
        usage = data.get("usage") or {}
        details = usage.get("prompt_tokens_details") or {}
        return data["choices"][0]["message"]["content"], {
            "input_tokens": usage.get("prompt_tokens", 0),
            "output_tokens": usage.get("completion_tokens", 0),
            "cached_input_tokens": details.get("cached_tokens", 0),
            "resolved_model": data.get("model"),
        }


class ClaudeCliJudge(LLMJudge):
    """Claude through `claude -p`, with no tools, in an empty directory."""

    name = "claude"

    def __init__(self, model: str | None = None, timeout: int = 300, binary: str = "claude"):
        self.cli_model = model
        self.model = f"claude-cli:{model or 'default'}"
        self.timeout = timeout
        self.binary = binary

    def complete(self, prompt):
        cmd = [self.binary, "-p", "--output-format", "json", "--tools", "",
               "--strict-mcp-config", "--no-session-persistence", "--system-prompt", SYSTEM_PROMPT]
        if self.cli_model:
            cmd += ["--model", self.cli_model]
        workdir = tempfile.mkdtemp(prefix="bench-judge-")
        try:
            env = dict(os.environ, SECONDO_DEPTH="1")
            proc = subprocess.run(cmd, input=prompt, capture_output=True, text=True,
                                  cwd=workdir, timeout=self.timeout, env=env, check=False)
        finally:
            shutil.rmtree(workdir, ignore_errors=True)
        if proc.returncode != 0:
            raise RuntimeError(f"claude exit {proc.returncode}: {proc.stderr[:300]}")
        data = json.loads(proc.stdout)
        if data.get("is_error"):
            raise RuntimeError(f"claude error: {str(data.get('result'))[:300]}")
        usage = data.get("usage") or {}
        cached = usage.get("cache_read_input_tokens", 0)
        return data.get("result") or "", {
            "input_tokens": usage.get("input_tokens", 0) + usage.get("cache_creation_input_tokens", 0) + cached,
            "output_tokens": usage.get("output_tokens", 0),
            "cached_input_tokens": cached,
            "cost_usd": data.get("total_cost_usd"),
            "resolved_model": ",".join(sorted((data.get("modelUsage") or {}).keys())) or None,
        }


def judge_case(judge: Judge, cache: Cache, golden: list[str], candidates: list[str],
               mode: str = "batch", context: dict | None = None) -> dict:
    """Answers for every (golden index, candidate index) pair of one case.

    Reads the cache first. When any pair is missing, the judge is asked about
    the whole case once (so a batch call always shows the same lists) and
    every answer is cached. Returns {(gi, ci): bool}; a pair is absent when
    the judge failed on it.
    """
    version = PROMPT_VERSION[mode]
    keys = {(gi, ci): cache_key(judge.model, version, g, c)
            for gi, g in enumerate(golden) for ci, c in enumerate(candidates)}
    found = {pair: cache.get(key) for pair, key in keys.items()}
    if any(v is None for v in found.values()):
        answers, calls = judge.decide(golden, candidates, mode)
        for record in calls:
            base = {"judge": judge.name, "model": judge.model, "mode": mode}
            cache.log_call(dict(base, **record, **(context or {}), n_golden=len(golden),
                                n_findings=len(candidates)))
        for pair, answer in answers.items():
            if found.get(pair) is None and pair in keys:
                entry = dict(answer, judge=judge.name, model=judge.model, prompt_version=version,
                             golden=golden[pair[0]], finding=candidates[pair[1]])
                cache.put(keys[pair], entry)
                found[pair] = entry
    return {pair: bool(v["match"]) for pair, v in found.items() if v is not None}


def default_judges(openai_model: str = DEFAULT_OPENAI_MODEL, claude_model: str | None = None) -> list[Judge]:
    return [OpenAIJudge(openai_model), ClaudeCliJudge(claude_model)]
