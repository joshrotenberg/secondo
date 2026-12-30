#!/usr/bin/env python3
"""Score benchmark runs: match findings to golden comments and report per setup.

Usage:
  python3 bench/score.py --cases F [--cases F2] --run RUNDIR [--ids-file F]
                         [--out scores.json] [--md leaderboard.md]

Reads the case lists (JSON lines, see bench/README.md) and the results that
run.py wrote to RUNDIR/<single>/<case id>.json. Asks the judges in judge.py
which findings match which golden comments (answers are cached in
RUNDIR/judge/), then writes scores.json and a Markdown leaderboard.

Scoring follows Martian's Code Review Bench
(offline/code_review_benchmark/step3_judge_comments.py):

- A golden comment is caught when at least one finding matches it.
- Recall is golden caught / golden total, summed over cases (micro average).
- Cases with no golden comments are skipped.

Differences from Martian, besides those listed in judge.py:

- Precision here is findings that match a golden comment / findings. Martian
  reports golden caught / (golden caught + findings that match nothing). The
  two differ when two findings match one golden comment or one finding
  matches two. Martian's form is also reported, as `precision_martian` and
  `f1_martian`.
- A match needs both judges by default ("both"). Scores under "either" and
  under each judge alone are reported next to it.
- Unions of two runs and bootstrap intervals are additions.

Standard library only, Python 3.10 or later.
"""

from __future__ import annotations

import argparse
import json
import os
import random
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import judge as judge_mod  # noqa: E402

# name, label, single runs it needs. Order is the README's.
NAMED_SETUPS = [
    ("claude", "Claude alone", ["claude"]),
    ("codex", "Codex alone", ["codex"]),
    ("codex-native", "Codex native review", ["codex-native"]),
    ("claude+codex", "Cross-model", ["claude", "codex"]),
    ("claude+claude2", "Same model twice (Claude)", ["claude", "claude2"]),
    ("codex+codex2", "Same model twice (Codex)", ["codex", "codex2"]),
]

UNION_RULE = (
    "A union's golden comment is caught if either run caught it. Its findings are both runs' "
    "findings with duplicates merged: findings that match the same golden comment count once, "
    "and two findings that match nothing are merged when they come from different runs and name "
    "the same file with overlapping lines. Findings without a line are never merged by place. "
    "Single runs are not merged. Seconds, tokens and cost of a union are the sums of its runs."
)

DEFAULT_SEED = 20261229
DEFAULT_RESAMPLES = 1000


# ---------------------------------------------------------------- input

def load_cases(paths: list[str]) -> dict[str, dict]:
    cases: dict[str, dict] = {}
    for path in paths:
        with open(path, encoding="utf-8") as f:
            for line in f:
                line = line.strip()
                if not line:
                    continue
                case = json.loads(line)
                cases[case["id"]] = case
    return cases


def load_ids(path: str) -> list[str]:
    with open(path, encoding="utf-8") as f:
        return [s.strip() for s in f if s.strip() and not s.lstrip().startswith("#")]


def discover_singles(rundir: Path) -> list[str]:
    """Directories under RUNDIR that hold result files. `judge` is the cache."""
    names = []
    for child in sorted(rundir.iterdir()):
        if child.is_dir() and child.name != "judge" and any(child.glob("*.json")):
            names.append(child.name)
    return names


def load_result(rundir: Path, single: str, case_id: str) -> dict | None:
    """The stored result, None when the file is absent. Unreadable is failed."""
    path = rundir / single / f"{case_id}.json"
    if not path.exists():
        return None
    try:
        with open(path, encoding="utf-8") as f:
            data = json.load(f)
        if not isinstance(data, dict):
            raise ValueError("result is not an object")
        return data
    except (OSError, ValueError) as err:
        return {"ok": False, "error": f"unreadable result file: {err}"}


def list_setups(singles: list[str], extra_unions: list[str] | None = None) -> list[dict]:
    """Named setups whose runs exist, other singles found, then extra unions."""
    have = set(singles)
    setups, seen = [], set()
    for name, label, runs in NAMED_SETUPS:
        if all(r in have for r in runs):
            setups.append({"name": name, "label": label, "runs": runs})
            seen.add(name)
    for single in singles:
        if single not in seen:
            setups.append({"name": single, "label": single, "runs": [single]})
            seen.add(single)
    for union in extra_unions or []:
        runs = union.split("+")
        if union not in seen and all(r in have for r in runs):
            setups.append({"name": union, "label": union, "runs": runs})
            seen.add(union)
    return setups


# ---------------------------------------------------------------- matching

def combine(verdicts: dict[str, dict], rule: str, judge_names: list[str]) -> set:
    """Pairs (golden index, finding index) that match under a rule.

    `verdicts` maps judge name to {(gi, fi): bool}. Rules: "both" (every
    judge says yes), "either" (any judge says yes), or one judge's name.
    """
    if rule in judge_names:
        return {p for p, yes in verdicts.get(rule, {}).items() if yes}
    yes_sets = [{p for p, yes in verdicts.get(name, {}).items() if yes} for name in judge_names]
    if not yes_sets:
        return set()
    if rule == "both":
        return set.intersection(*yes_sets)
    if rule == "either":
        return set.union(*yes_sets)
    raise ValueError(f"unknown rule {rule!r}")


def _lines(finding: dict) -> tuple[int, int] | None:
    start, end = finding.get("line_start"), finding.get("line_end")
    if not isinstance(start, int):
        return None
    if not isinstance(end, int) or end < start:
        end = start
    return start, end


def same_place(a: dict, b: dict) -> bool:
    """Same file and overlapping line ranges."""
    fa = str(a.get("file") or "").strip().removeprefix("./")
    fb = str(b.get("file") or "").strip().removeprefix("./")
    la, lb = _lines(a), _lines(b)
    if not fa or fa != fb or la is None or lb is None:
        return False
    return la[0] <= lb[1] and lb[0] <= la[1]


def merge_findings(units: list[dict]) -> list[dict]:
    """Merge duplicate findings of a union. See UNION_RULE.

    Each unit is {"run", "finding", "golden": set of matched golden indices}.
    Returns groups: {"members": [unit indices], "golden": set}.
    """
    parent = list(range(len(units)))

    def find(i: int) -> int:
        while parent[i] != i:
            parent[i] = parent[parent[i]]
            i = parent[i]
        return i

    def join(i: int, j: int) -> None:
        ri, rj = find(i), find(j)
        if ri != rj:
            parent[max(ri, rj)] = min(ri, rj)

    by_golden: dict[int, int] = {}
    for i, unit in enumerate(units):
        for g in unit["golden"]:
            if g in by_golden:
                join(i, by_golden[g])
            else:
                by_golden[g] = i
    for i, a in enumerate(units):
        for j in range(i + 1, len(units)):
            b = units[j]
            if a["golden"] or b["golden"] or a["run"] == b["run"]:
                continue
            if same_place(a["finding"], b["finding"]):
                join(i, j)
    groups: dict[int, dict] = {}
    for i, unit in enumerate(units):
        group = groups.setdefault(find(i), {"members": [], "golden": set()})
        group["members"].append(i)
        group["golden"] |= unit["golden"]
    return [groups[k] for k in sorted(groups)]


def score_case(case: dict, runs: list[str], results: dict[str, dict],
               matches: dict[str, set]) -> dict:
    """Counts for one case of one setup under one rule.

    `matches[run]` is the set of (golden index, finding index) that match.
    """
    golden = case.get("golden") or []
    units = []
    for run in runs:
        for fi, finding in enumerate(results[run].get("findings") or []):
            hit = {gi for (gi, f) in matches.get(run, set()) if f == fi}
            units.append({"run": run, "index": fi, "finding": finding, "golden": hit})
    if len(runs) > 1:
        groups = merge_findings(units)
    else:
        groups = [{"members": [i], "golden": set(u["golden"])} for i, u in enumerate(units)]
    caught = set()
    for group in groups:
        caught |= group["golden"]
    return {
        "golden_total": len(golden),
        "golden_caught": len(caught),
        "caught": sorted(golden[g].get("id", f"g{g + 1}") for g in caught),
        "missed": sorted(g.get("id", f"g{i + 1}") for i, g in enumerate(golden) if i not in caught),
        "findings_raw": len(units),
        "findings_total": len(groups),
        "findings_matched": sum(1 for g in groups if g["golden"]),
        "caught_idx": caught,
    }


# ---------------------------------------------------------------- arithmetic

def ratio(a: float, b: float) -> float:
    return a / b if b else 0.0


def fbeta(precision: float, recall: float, beta: float = 1.0) -> float:
    """Martian's F-beta (analysis/score_profiles.py)."""
    b2 = beta * beta
    denom = b2 * precision + recall
    return (1 + b2) * precision * recall / denom if denom > 0 else 0.0


def prf(rows: list[dict]) -> dict:
    """Micro-averaged scores over per-case rows."""
    gt = sum(r["golden_total"] for r in rows)
    gc = sum(r["golden_caught"] for r in rows)
    ft = sum(r["findings_total"] for r in rows)
    fm = sum(r["findings_matched"] for r in rows)
    recall, precision = ratio(gc, gt), ratio(fm, ft)
    precision_martian = ratio(gc, gc + (ft - fm))
    return {
        "golden_total": gt, "golden_caught": gc, "recall": recall,
        "findings_total": ft, "findings_matched": fm, "precision": precision,
        "f1": fbeta(precision, recall),
        "unmatched_findings": ft - fm,
        "precision_martian": precision_martian,
        "f1_martian": fbeta(precision_martian, recall),
    }


def bootstrap(rows: list[dict], resamples: int = DEFAULT_RESAMPLES, seed: int = DEFAULT_SEED) -> dict:
    """95% percentile intervals for recall, precision and F1, resampling cases."""
    if not rows:
        return {k: None for k in ("recall", "precision", "f1")}
    rng = random.Random(seed)
    n = len(rows)
    samples: dict[str, list[float]] = {"recall": [], "precision": [], "f1": []}
    for _ in range(resamples):
        scores = prf([rows[rng.randrange(n)] for _ in range(n)])
        for key in samples:
            samples[key].append(scores[key])
    out = {}
    for key, values in samples.items():
        values.sort()
        lo = values[int(0.025 * (len(values) - 1))]
        hi = values[int(round(0.975 * (len(values) - 1)))]
        out[key] = [lo, hi]
    return out


def agreement(pairs: list[tuple[bool, bool]]) -> dict:
    """Agreement of two judges over judged pairs, with Cohen's kappa."""
    n = len(pairs)
    yy = sum(1 for a, b in pairs if a and b)
    nn = sum(1 for a, b in pairs if not a and not b)
    yn = sum(1 for a, b in pairs if a and not b)
    ny = sum(1 for a, b in pairs if b and not a)
    observed = ratio(yy + nn, n)
    expected = ratio(yy + yn, n) * ratio(yy + ny, n) + ratio(nn + ny, n) * ratio(nn + yn, n)
    kappa = (observed - expected) / (1 - expected) if n and expected < 1 else None
    return {"pairs": n, "both_yes": yy, "both_no": nn, "first_only": yn, "second_only": ny,
            "agreement": observed if n else None, "cohen_kappa": kappa}


# ---------------------------------------------------------------- scoring

def judge_runs(cases: dict[str, dict], results: dict[str, dict[str, dict | None]],
               judges: list, cache, mode: str = "batch", workers: int = 4) -> dict:
    """Judge every ok result. Returns verdicts[run][case id][judge name]."""
    tasks = []
    for run, by_case in results.items():
        for case_id, result in by_case.items():
            if not result or not result.get("ok"):
                continue
            golden = [g["comment"] for g in cases[case_id].get("golden") or []]
            texts = [judge_mod.finding_text(f) for f in result.get("findings") or []]
            for j in judges:
                tasks.append((run, case_id, j, golden, texts))

    def work(task):
        run, case_id, j, golden, texts = task
        if not golden or not texts:
            return run, case_id, j.name, {}, True
        got = judge_mod.judge_case(j, cache, golden, texts, mode, {"run": run, "case": case_id})
        return run, case_id, j.name, got, len(got) == len(golden) * len(texts)

    verdicts: dict = {}
    with ThreadPoolExecutor(max_workers=max(1, workers)) as pool:
        for run, case_id, name, got, complete in pool.map(work, tasks):
            slot = verdicts.setdefault(run, {}).setdefault(case_id, {"complete": True, "judges": {}})
            slot["judges"][name] = got
            slot["complete"] = slot["complete"] and complete
    return verdicts


def sum_usage(results: list[dict]) -> dict:
    out = {"input_tokens": 0, "output_tokens": 0, "cached_input_tokens": 0}
    cost, cost_known = 0.0, 0
    for result in results:
        usage = result.get("usage") or {}
        for key in out:
            value = usage.get(key)
            if isinstance(value, (int, float)):
                out[key] += value
        if isinstance(usage.get("cost_usd"), (int, float)):
            cost += usage["cost_usd"]
            cost_known += 1
    out["cost_usd"] = round(cost, 4) if cost_known else None
    out["cost_runs_known"] = cost_known
    out["cost_runs"] = len(results)
    return out


def score(cases: dict[str, dict], rundir: str | os.PathLike, judges: list, cache=None,
          ids: list[str] | None = None, mode: str = "batch", headline: str = "both",
          extra_unions: list[str] | None = None, common_only: bool = False,
          resamples: int = DEFAULT_RESAMPLES, seed: int = DEFAULT_SEED, workers: int = 4) -> dict:
    rundir = Path(rundir)
    cache = cache or judge_mod.Cache(rundir / "judge")
    case_ids = [i for i in (ids if ids is not None else list(cases)) if i in cases]
    unknown_ids = [i for i in (ids or []) if i not in cases]
    singles = discover_singles(rundir)
    setups = list_setups(singles, extra_unions)
    results = {s: {cid: load_result(rundir, s, cid) for cid in case_ids} for s in singles}
    verdicts = judge_runs(cases, results, judges, cache, mode, workers)
    judge_names = [j.name for j in judges]
    rules = ["both", "either"] + judge_names if len(judges) > 1 else list(judge_names)
    if headline not in rules:
        headline = rules[0]

    def state(setup: dict, cid: str) -> str:
        got = [results[run][cid] for run in setup["runs"]]
        if any(r is not None and not r.get("ok") for r in got):
            return "failed"
        if any(r is None for r in got):
            return "missing"
        if not cases[cid].get("golden"):
            return "no_golden"
        if not all(verdicts.get(run, {}).get(cid, {}).get("complete") for run in setup["runs"]):
            return "unjudged"
        return "scored"

    states = {s["name"]: {cid: state(s, cid) for cid in case_ids} for s in setups}
    common = [cid for cid in case_ids if all(states[s["name"]][cid] == "scored" for s in setups)]

    out_setups, out_cases = {}, {}
    for setup in setups:
        name, runs = setup["name"], setup["runs"]
        st = states[name]
        scored = [cid for cid in case_ids if st[cid] == "scored" and (not common_only or cid in common)]
        by_rule, case_detail = {}, {cid: {} for cid in scored}
        for rule in rules:
            rows, severity = [], {}
            for cid in scored:
                matches = {run: combine(verdicts[run][cid]["judges"], rule, judge_names) for run in runs}
                row = score_case(cases[cid], runs, {run: results[run][cid] for run in runs}, matches)
                for gi, g in enumerate(cases[cid]["golden"]):
                    sev = severity.setdefault(str(g.get("severity") or "unknown"), {"total": 0, "caught": 0})
                    sev["total"] += 1
                    sev["caught"] += 1 if gi in row["caught_idx"] else 0
                del row["caught_idx"]
                rows.append(row)
                case_detail[cid][rule] = row
            metrics = prf(rows)
            metrics["interval95"] = bootstrap(rows, resamples, seed)
            for sev in severity.values():
                sev["recall"] = ratio(sev["caught"], sev["total"])
            metrics["recall_by_severity"] = severity
            by_rule[rule] = metrics
        used = [results[run][cid] for cid in scored for run in runs]
        seconds = [sum(float(results[run][cid].get("seconds") or 0) for run in runs) for cid in scored]
        entry = {
            "label": setup["label"], "runs": runs, "rule": headline,
            "cases_scored": len(scored),
            "cases_failed": sum(1 for v in st.values() if v == "failed"),
            "cases_missing": sum(1 for v in st.values() if v == "missing"),
            "cases_unjudged": sum(1 for v in st.values() if v == "unjudged"),
            "cases_no_golden": sum(1 for v in st.values() if v == "no_golden"),
            "failed_ids": [cid for cid in case_ids if st[cid] == "failed"],
        }
        entry.update(by_rule[headline])
        entry["mean_seconds"] = round(sum(seconds) / len(seconds), 1) if seconds else None
        entry["usage"] = sum_usage(used)
        entry["by_rule"] = by_rule
        out_setups[name] = entry
        out_cases[name] = case_detail

    pair_votes = []
    if len(judges) == 2:
        a, b = judge_names
        for run in singles:
            for cid, slot in verdicts.get(run, {}).items():
                for pair, yes in slot["judges"].get(a, {}).items():
                    if pair in slot["judges"].get(b, {}):
                        pair_votes.append((yes, slot["judges"][b][pair]))

    return {
        "generated_by": "bench/score.py",
        "run_dir": str(rundir),
        "cases_listed": len(case_ids),
        "unknown_ids": unknown_ids,
        "judges": [{"name": j.name, "model": j.model} for j in judges],
        "judge_mode": mode,
        "prompt_version": judge_mod.PROMPT_VERSION[mode],
        "headline_rule": headline,
        "rules": rules,
        "union_rule": UNION_RULE,
        "common_only": common_only,
        "cases_scored_in_every_setup": len(common),
        "bootstrap": {"resamples": resamples, "seed": seed, "unit": "case", "interval": "2.5 to 97.5 percentile"},
        "judge_agreement": agreement(pair_votes) if len(judges) == 2 else None,
        "judge_usage": judge_usage(cache),
        "setups": out_setups,
        "cases": out_cases,
    }


def judge_usage(cache) -> dict:
    """Tokens the judges used: calls made by this process, and the whole log."""
    def total(records):
        out: dict[str, dict] = {}
        for r in records:
            slot = out.setdefault(r.get("judge", "?"), {"calls": 0, "errors": 0, "input_tokens": 0,
                                                       "output_tokens": 0, "cached_input_tokens": 0,
                                                       "cost_usd": 0.0, "resolved_models": []})
            slot["calls"] += 1
            slot["errors"] += 1 if r.get("error") else 0
            for key in ("input_tokens", "output_tokens", "cached_input_tokens", "cost_usd"):
                if isinstance(r.get(key), (int, float)):
                    slot[key] += r[key]
            if r.get("resolved_model") and r["resolved_model"] not in slot["resolved_models"]:
                slot["resolved_models"].append(r["resolved_model"])
        for slot in out.values():
            slot["cost_usd"] = round(slot["cost_usd"], 4)
        return out

    logged = []
    try:
        with open(Path(cache.dir) / "calls.jsonl", encoding="utf-8") as f:
            logged = [json.loads(line) for line in f if line.strip()]
    except OSError:
        pass
    return {"this_run": total(cache.new_calls), "log_total": total(logged)}


# ---------------------------------------------------------------- output

def pct(value: float | None) -> str:
    return "n/a" if value is None else f"{value * 100:.1f}%"


def pct_ci(metrics: dict, key: str) -> str:
    ci = (metrics.get("interval95") or {}).get(key)
    text = pct(metrics[key])
    return f"{text} ({ci[0] * 100:.0f} to {ci[1] * 100:.0f})" if ci else text


def leaderboard(scores: dict) -> str:
    setups = scores["setups"]
    order = sorted(setups, key=lambda n: (-setups[n]["f1"], -setups[n]["recall"], n))
    judges = ", ".join(f"{j['name']} ({j['model']})" for j in scores["judges"])
    rule = scores["headline_rule"]
    lines = [
        "# Leaderboard",
        "",
        f"Judges: {judges}. Judge mode: {scores['judge_mode']} (prompt version {scores['prompt_version']}).",
        f"Match rule: {rule}." + (" A finding matches a golden comment only when every judge says so."
                                  if rule == "both" else ""),
        f"Cases listed: {scores['cases_listed']}. n is the number of cases scored for a setup: cases that are "
        "present and ok in every run the setup needs. Setups with different n are not directly comparable"
        + (" (this table uses only cases scored in every setup)." if scores["common_only"] else "."),
        "Intervals are 95% bootstrap intervals over cases "
        f"({scores['bootstrap']['resamples']} resamples, seed {scores['bootstrap']['seed']}).",
        "Unmatched findings are not called false: some are real problems the golden list does not have.",
        "",
        "| Setup | n | Failed | Golden caught | Recall | Findings | Matched | Precision | F1 | Unmatched | Mean s | "
        "Tokens in / out / cached | Cost USD |",
        "|---|---|---|---|---|---|---|---|---|---|---|---|---|",
    ]
    for name in order:
        s = setups[name]
        u = s["usage"]
        cost = "n/a" if u["cost_usd"] is None else f"{u['cost_usd']:.2f}"
        if u["cost_usd"] is not None and u["cost_runs_known"] < u["cost_runs"]:
            cost += f" ({u['cost_runs_known']} of {u['cost_runs']} runs)"
        label = s["label"] if s["label"] == name else f"{s['label']} (`{name}`)"
        lines.append(
            f"| {label} | {s['cases_scored']} | {s['cases_failed']} | {s['golden_caught']} of {s['golden_total']} | "
            f"{pct_ci(s, 'recall')} | {s['findings_total']} | {s['findings_matched']} | {pct_ci(s, 'precision')} | "
            f"{pct_ci(s, 'f1')} | {s['unmatched_findings']} | "
            f"{'n/a' if s['mean_seconds'] is None else s['mean_seconds']} | "
            f"{u['input_tokens']} / {u['output_tokens']} / {u['cached_input_tokens']} | {cost} |"
        )
    severities = sorted({sev for s in setups.values() for sev in s["recall_by_severity"]},
                        key=lambda x: ["critical", "high", "medium", "low"].index(x.lower())
                        if x.lower() in ("critical", "high", "medium", "low") else 9)
    if severities:
        lines += ["", "## Recall by severity of the golden comment", "",
                  "| Setup | " + " | ".join(severities) + " |", "|---|" + "---|" * len(severities)]
        for name in order:
            cells = []
            for sev in severities:
                v = setups[name]["recall_by_severity"].get(sev)
                cells.append(f"{v['caught']} of {v['total']} ({pct(v['recall'])})" if v else "n/a")
            lines.append(f"| {setups[name]['label']} | " + " | ".join(cells) + " |")
    rules = scores["rules"]
    lines += ["", "## By match rule", "",
              "Recall / precision / F1 under each rule. Martian's precision is golden caught / "
              "(golden caught + unmatched findings); F1 (Martian) uses it.", "",
              "| Setup | " + " | ".join(rules) + f" | F1 (Martian), {rule} |", "|---|" + "---|" * (len(rules) + 1)]
    for name in order:
        cells = [f"{pct(m['recall'])} / {pct(m['precision'])} / {pct(m['f1'])}"
                 for m in (setups[name]["by_rule"][r] for r in rules)]
        lines.append(f"| {setups[name]['label']} | " + " | ".join(cells) + f" | {pct(setups[name]['f1_martian'])} |")
    ag = scores.get("judge_agreement")
    if ag and ag["pairs"]:
        a, b = (j["name"] for j in scores["judges"])
        kappa = "n/a" if ag["cohen_kappa"] is None else f"{ag['cohen_kappa']:.2f}"
        lines += ["", "## Judge agreement", "",
                  f"{ag['pairs']} pairs of one golden comment and one finding were judged by both judges. "
                  f"They agree on {pct(ag['agreement'])} (Cohen's kappa {kappa}): both yes {ag['both_yes']}, "
                  f"both no {ag['both_no']}, only {a} yes {ag['first_only']}, only {b} yes {ag['second_only']}."]
    usage = scores["judge_usage"]["log_total"]
    if usage:
        lines += ["", "## Judge cost", "", "| Judge | Calls | Tokens in | Tokens out | Cost USD |", "|---|---|---|---|---|"]
        for name, u in sorted(usage.items()):
            cost = f"{u['cost_usd']:.2f}" if u["cost_usd"] else "n/a"
            lines.append(f"| {name} | {u['calls']} | {u['input_tokens']} | {u['output_tokens']} | {cost} |")
    lines += ["", "## Rules", "", scores["union_rule"], ""]
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="Score benchmark runs against golden comments.")
    ap.add_argument("--cases", action="append", required=True, help="case list (JSON lines); may be repeated")
    ap.add_argument("--run", required=True, help="run directory written by run.py")
    ap.add_argument("--ids-file", help="score only the case ids in this file, one per line")
    ap.add_argument("--out", help="scores file (default RUNDIR/scores.json)")
    ap.add_argument("--md", help="leaderboard file (default RUNDIR/leaderboard.md)")
    ap.add_argument("--judges", default="gpt,claude", help="judges to use: gpt, claude or both (default)")
    ap.add_argument("--rule", default="both", help="headline rule: both, either, gpt or claude")
    ap.add_argument("--judge-mode", default="batch", choices=["batch", "pair"],
                    help="batch: one call per case and judge. pair: one call per pair, as Martian does")
    ap.add_argument("--openai-model", default=judge_mod.DEFAULT_OPENAI_MODEL)
    ap.add_argument("--claude-model", default=None, help="model for the claude CLI (default: the CLI's own)")
    ap.add_argument("--union", action="append", default=[], help="extra union to score, as RUN+RUN")
    ap.add_argument("--common-only", action="store_true", help="score only cases that every setup can score")
    ap.add_argument("--workers", type=int, default=4, help="judge calls in parallel")
    ap.add_argument("--resamples", type=int, default=DEFAULT_RESAMPLES)
    ap.add_argument("--seed", type=int, default=DEFAULT_SEED)
    args = ap.parse_args(argv)

    rundir = Path(args.run)
    judges = []
    for name in [n.strip() for n in args.judges.split(",") if n.strip()]:
        if name == "gpt":
            judges.append(judge_mod.OpenAIJudge(args.openai_model))
        elif name == "claude":
            judges.append(judge_mod.ClaudeCliJudge(args.claude_model))
        else:
            ap.error(f"unknown judge {name!r}")
    scores = score(load_cases(args.cases), rundir, judges,
                   ids=load_ids(args.ids_file) if args.ids_file else None,
                   mode=args.judge_mode, headline=args.rule, extra_unions=args.union,
                   common_only=args.common_only, resamples=args.resamples, seed=args.seed,
                   workers=args.workers)
    scores["case_files"] = args.cases
    out = Path(args.out) if args.out else rundir / "scores.json"
    md = Path(args.md) if args.md else rundir / "leaderboard.md"
    out.write_text(json.dumps(scores, indent=1, ensure_ascii=False) + "\n", encoding="utf-8")
    table = leaderboard(scores)
    md.write_text(table, encoding="utf-8")
    print(table)
    unjudged = sum(s["cases_unjudged"] for s in scores["setups"].values())
    if unjudged:
        print(f"warning: {unjudged} setup cases were left out because a judge failed; rerun to retry them",
              file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
