#!/usr/bin/env python3
"""Mine a repository's fix commits into review benchmark cases.

For every `fix` commit on the main line this finds the commit that wrote the
source lines the fix deleted or changed (git blame at the fix's parent), and
writes one case per introducing commit. The golden comments of a case are the
bugs later fixed in it, described with the title and first paragraph of the
fix's issue. No model is called.

    python3 bench/mine_history.py --repo PATH --issues all.json \
        --out bench/cases/secondo.jsonl

`--issues` is a JSON list of GitHub REST issue objects (issues and pull
requests, as returned by `repos/OWNER/REPO/issues?state=all`).

A second mode runs the tests a fix added on the code before and after the fix,
for a seeded sample of tier A golden comments, and records the outcome in the
case file:

    python3 bench/mine_history.py --repo PATH --confirm 12 \
        --out bench/cases/secondo.jsonl --worktree DIR --target-dir DIR

Standard library only.
"""

from __future__ import annotations

import argparse
import collections
import json
import os
import random
import re
import subprocess
import sys
import time

REPO_URL = "https://github.com/joshrotenberg/secondo"
FIX_RE = re.compile(r"^fix(\([^)]*\))?!?:")
SUBJECT_RE = re.compile(r"^(?P<type>[a-z]+)(\((?P<scope>[^)]*)\))?!?:\s*(?P<rest>.*)$")
PR_SUFFIX_RE = re.compile(r"\s*\(#(\d+)\)$")
CLOSES_RE = re.compile(r"(?i)\b(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?)\s+#(\d+)")
NAMED_INTRODUCER_RE = re.compile(
    r"(?i)\b(?:introduced|added|regress\w*|broke\w*|broken|caused|since)\s+"
    r"(?:in|by|from|with)?\s*(?:PR\s*)?#(\d+)"
)
LATER_RULE_RE = re.compile(r"(?m)(?:^|[.:]\s+)(?:After|Since)\s+(?:PR\s*)?#(\d+)")
JOB_ID_RE = re.compile(r"\bj-[0-9a-f]{8}\b")
REVIEW_FOUND_RE = re.compile(
    r"(?im)^[\s>*-]{0,4}(?:found|follow-up|surfaced)\b[^\n]{0,60}"
    r"(?:\bsecondo_review\b|\breviews?\s+(?:of|on|\(job)|\bin\s+(?:a\s+|the\s+)?review\b)[^\n]*"
)
REVIEW_HEADING_RE = re.compile(r"(?im)^#+\s*(?:secondo[ _])?review\b.*$")
AUDIT_RE = re.compile(r"(?im)^.*\b(?:found in an? audit|audit of)\b.*$")
INTEGRATION_RE = re.compile(r"(?im)^.*\b(?:integration pass|bug bash|integration-tests\.md)\b.*$")
TEST_ATTR_RE = re.compile(r"^\s*#\[(?:tokio::)?test\b")
OTHER_ATTR_RE = re.compile(r"^\s*(?:#\[.*\]|//.*)?\s*$")
FN_RE = re.compile(r"^\s*(?:pub(?:\([a-z]+\))?\s+)?(?:async\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)")
PY_TEST_RE = re.compile(r"^\s*(?:async\s+)?def\s+(test_[A-Za-z0-9_]*)")
SEVERITY = {"p1": "High", "p2": "Medium", "p3": "Low"}

TIER_A_MIN_SHARE = 0.6
TIER_A_MAX_DIFF_BYTES = 200_000
MOSTLY_MOVES = 0.5
QUICK_REFIX_MINUTES = 60


def git(repo: str, *args: str, check: bool = True) -> str:
    """Run git in `repo` and return stdout as text."""
    proc = subprocess.run(
        ["git", "-C", repo, *args], capture_output=True, check=False
    )
    if check and proc.returncode != 0:
        raise RuntimeError(
            f"git {' '.join(args)} failed: {proc.stderr.decode(errors='replace')}"
        )
    return proc.stdout.decode(errors="replace")


# ---------------------------------------------------------------- paths


def is_test_path(path: str) -> bool:
    parts = path.split("/")
    name = parts[-1]
    if any(p in ("tests", "test", "fixtures", "benches", "testdata") for p in parts[:-1]):
        return True
    return bool(re.match(r"(test_.*\.py|.*_test\.[a-z]+|.*\.snap)$", name))


def is_doc_path(path: str) -> bool:
    parts = path.split("/")
    name = parts[-1]
    if "plugins" in parts[:-1]:
        # Plugin prompts and manifests are shipped behaviour, not documentation.
        return False
    if parts[0] in ("docs", "doc", "assets"):
        return True
    if name.lower().endswith((".md", ".txt", ".tape", ".gif", ".png", ".svg")):
        return True
    return name.startswith(("CHANGELOG", "LICENSE")) or name.endswith(".lock")


def is_source_path(path: str) -> bool:
    return not is_test_path(path) and not is_doc_path(path)


def test_region_start(text: str, path: str) -> int | None:
    """1-based line where an inline Rust test module starts, or None."""
    if not path.endswith(".rs"):
        return None
    lines = text.split("\n")
    for i, line in enumerate(lines):
        if re.match(r"\s*#\[cfg\(test\)\]", line):
            for nxt in lines[i + 1 : i + 4]:
                if re.match(r"\s*(?:pub\s+)?mod\s+\w+", nxt):
                    return i + 1
                if not re.match(r"\s*#\[", nxt):
                    break
    return None


def is_noise_line(text: str, path: str) -> bool:
    """Blank lines, comments and lone brackets carry no blame signal."""
    s = text.strip()
    if not s or re.fullmatch(r"[\[\]{}(),;]+", s):
        return True
    if path.endswith(".rs"):
        return s.startswith("//")
    if path.endswith((".py", ".sh", ".toml", ".yml", ".yaml")):
        return s.startswith("#")
    return False


# ---------------------------------------------------------------- diffs


def parse_diff(diff: str):
    """Yield (old_path, new_path, hunks) per file of a unified diff.

    A hunk is (old_start, new_start, lines); `lines` keep their prefix."""
    files = []
    old = new = None
    hunks: list = []
    cur = None
    for line in diff.split("\n"):
        if line.startswith("diff --git "):
            if old is not None or new is not None:
                files.append((old, new, hunks))
            old = new = None
            hunks = []
            cur = None
        elif cur is None and line.startswith("--- "):
            old = None if line[4:] == "/dev/null" else line[6:].rstrip("\t")
        elif cur is None and line.startswith("+++ "):
            new = None if line[4:] == "/dev/null" else line[6:].rstrip("\t")
        elif line.startswith("@@"):
            m = re.match(r"@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@", line)
            if m:
                cur = (int(m.group(1)), int(m.group(2)), [])
                hunks.append(cur)
        elif cur is not None and line[:1] in ("+", "-", " "):
            cur[2].append(line)
    if old is not None or new is not None:
        files.append((old, new, hunks))
    return files


def deleted_source_lines(repo: str, fix: str) -> dict[str, list[int]]:
    """Old-side line numbers of the source lines a fix deleted or changed."""
    out: dict[str, list[int]] = {}
    diff = git(repo, "diff", "-U0", "-M", "--no-color", f"{fix}^", fix)
    for old, _new, hunks in parse_diff(diff):
        if old is None or not is_source_path(old):
            continue
        text = git(repo, "show", f"{fix}^:{old}", check=False)
        tests_from = test_region_start(text, old)
        for old_start, _new_start, lines in hunks:
            n = old_start
            for line in lines:
                if not line.startswith("-"):
                    continue
                if (tests_from is None or n < tests_from) and not is_noise_line(line[1:], old):
                    out.setdefault(old, []).append(n)
                n += 1
    return out


def source_lines_added(repo: str, fix: str) -> int:
    diff = git(repo, "diff", "-U0", "-M", "--no-color", f"{fix}^", fix)
    count = 0
    for _old, new, hunks in parse_diff(diff):
        if new is None or not is_source_path(new):
            continue
        text = git(repo, "show", f"{fix}:{new}", check=False)
        tests_from = test_region_start(text, new)
        for _old_start, new_start, lines in hunks:
            n = new_start
            for line in lines:
                if line.startswith("+"):
                    if (tests_from is None or n < tests_from) and not is_noise_line(line[1:], new):
                        count += 1
                    n += 1
    return count


def ranges(numbers: list[int]) -> list[list[int]]:
    out: list[list[int]] = []
    for n in sorted(set(numbers)):
        if out and n == out[-1][1] + 1:
            out[-1][1] = n
        else:
            out.append([n, n])
    return out


def blame(repo: str, rev: str, path: str, numbers: list[int]):
    """Blame lines of `path` at `rev`. Returns [(sha, orig_path, orig_line)].

    `-w -M -C` follows whitespace changes and moves, in a file or between
    files changed in one commit, back to the commit that wrote the line."""
    args = ["blame", "--line-porcelain", "-w", "-M", "-C"]
    for start, end in ranges(numbers):
        args += ["-L", f"{start},{end}"]
    out = git(repo, *args, rev, "--", path, check=False)
    rows = []
    sha = orig = fname = None
    for line in out.split("\n"):
        m = re.match(r"^([0-9a-f]{40}) (\d+) (\d+)", line)
        if m:
            sha, orig = m.group(1), int(m.group(2))
        elif line.startswith("filename "):
            fname = line[len("filename ") :]
        elif line.startswith("\t") and sha:
            rows.append((sha, fname, orig))
            sha = None
    return rows


def added_tests(repo: str, fix: str):
    """Test functions a fix adds: (names, {path: [names]})."""
    diff = git(repo, "diff", "-U3", "-M", "--no-color", f"{fix}^", fix)
    by_file: dict[str, list[str]] = {}
    for _old, new, hunks in parse_diff(diff):
        if new is None:
            continue
        for _os, _ns, lines in hunks:
            pending = False
            for line in lines:
                body = line[1:]
                if line.startswith("-"):
                    continue
                if TEST_ATTR_RE.match(body):
                    pending = True
                    continue
                m = FN_RE.match(body)
                if m and pending and line.startswith("+"):
                    by_file.setdefault(new, []).append(m.group(1))
                py = PY_TEST_RE.match(body)
                if py and line.startswith("+") and new.endswith(".py"):
                    by_file.setdefault(new, []).append(py.group(1))
                if not OTHER_ATTR_RE.match(body):
                    pending = False
    names: list[str] = []
    for found in by_file.values():
        for name in found:
            if name not in names:
                names.append(name)
    return names, by_file


def move_ratio(repo: str, base: str, head: str) -> float:
    """Share of a commit's added lines that it also deleted elsewhere."""
    diff = git(repo, "diff", "-U0", "-M", "--no-color", base, head)
    added: collections.Counter = collections.Counter()
    deleted: collections.Counter = collections.Counter()
    for _old, _new, hunks in parse_diff(diff):
        for _os, _ns, lines in hunks:
            for line in lines:
                s = line[1:].strip()
                if len(s) < 8:
                    continue
                (added if line[0] == "+" else deleted)[s] += 1
    total = sum(added.values())
    if total == 0:
        return 1.0
    moved = sum(min(n, deleted[s]) for s, n in added.items())
    return round(moved / total, 3)


# ---------------------------------------------------------------- issues


class Issues:
    def __init__(self, items: list[dict]):
        self.by_number = {i["number"]: i for i in items}
        self.by_title: dict[str, dict] = {}
        self.pr_by_title: dict[str, dict] = {}
        for i in items:
            if "pull_request" not in i:
                self.by_title.setdefault(norm_title(i["title"]), i)
            elif (i.get("pull_request") or {}).get("merged_at"):
                self.pr_by_title.setdefault(norm_title(i["title"]), i)

    def get(self, number: int | None) -> dict | None:
        return self.by_number.get(number) if number else None

    def is_issue(self, number: int) -> bool:
        item = self.by_number.get(number)
        return item is not None and "pull_request" not in item

    def linked_issues(self, pr: dict | None, subject: str) -> list[dict]:
        found: list[dict] = []
        if pr:
            for m in CLOSES_RE.finditer(pr.get("body") or ""):
                n = int(m.group(1))
                if self.is_issue(n) and self.by_number[n] not in found:
                    found.append(self.by_number[n])
        if not found:
            title = pr["title"] if pr else PR_SUFFIX_RE.sub("", subject)
            same = self.by_title.get(norm_title(title))
            if same:
                found.append(same)
        return found


def norm_title(title: str) -> str:
    return re.sub(r"\s+", " ", title).strip().lower()


def labels(item: dict | None) -> list[str]:
    return [label["name"] for label in (item or {}).get("labels", [])]


def strip_markup(body: str) -> str:
    body = re.sub(r"<!--.*?-->", "", body or "", flags=re.S).replace("\r", "")
    return re.sub(r"```.*?```", "", body, flags=re.S)


PREFERRED_HEADING_RE = re.compile(r"(?i)^#+\s*(what happened|bug|problem|actual|summary)\b")
SKIP_BLOCK_RE = re.compile(r"(?i)^(_requested by|closes #|part of #|fixes #|refs? #|\|)")
PROVENANCE_SENTENCE_RE = re.compile(
    r"(?is)^(?:found|seen|reported|reproduced|follow-up)\b.*?(?:[.:](?=\s|$)|$)\s*"
    r"(?:this predates\b.*?(?:[.:](?=\s|$)|$)\s*)?"
)


def first_paragraph(body: str, limit: int = 600) -> str:
    """The first prose paragraph of an issue body.

    Skips headings, attribution lines, tables and the sentence that says how
    the bug was found. A paragraph under a "Bug", "Problem" or "What happened"
    heading wins over an earlier one."""
    blocks = [b.strip() for b in re.split(r"\n\s*\n", strip_markup(body))]
    first = preferred = fallback = None
    want = False
    for block in blocks:
        lines = block.split("\n")
        while lines and lines[0].lstrip().startswith("#"):
            want = want or bool(PREFERRED_HEADING_RE.match(lines[0].strip()))
            lines = lines[1:]
        text = " ".join(line.strip() for line in lines).strip()
        if not text or SKIP_BLOCK_RE.match(text):
            continue
        text = PROVENANCE_SENTENCE_RE.sub("", text, count=1).strip()
        if not text:
            continue
        # A short lead-in to a code block or list says little by itself.
        weak = (
            len(text) < 40
            or (text.endswith(":") and len(text) < 80)
            or text.endswith("No model ran.")  # the setup line of a field report
        )
        if weak:
            fallback = fallback or text
            continue
        if first is None:
            first = text
        if want:
            preferred = text
            break
    text = preferred or first or fallback or ""
    text = re.sub(r"\s+", " ", text)
    if len(text) > limit:
        cut = text[:limit]
        end = max(cut.rfind(". "), cut.rfind(".) "))
        text = cut[: end + 1] if end > limit // 3 else cut.rstrip() + "..."
    return text


def clean_title(title: str) -> str:
    m = SUBJECT_RE.match(title)
    rest = (m.group("rest") if m else title).strip()
    rest = PR_SUFFIX_RE.sub("", rest)
    first = rest.split(" ", 1)[0]
    # Identifiers such as `secondo_backends` keep their case.
    return rest[:1].upper() + rest[1:] if first.isalpha() and first.islower() else rest


def golden_comment(source: dict | None, subject: str) -> str:
    title = clean_title(source["title"] if source else subject)
    para = first_paragraph(source.get("body") or "") if source else ""
    if not para:
        return title if title.endswith(".") else title + "."
    return f"{title.rstrip('.')}. {para}"


def found_by(issue: dict | None, pr: dict | None):
    """(found_by, evidence line). A fix PR's own review table reviews the
    fix, so only the issue body counts for job ids and review headings."""
    issue_body = strip_markup((issue or {}).get("body") or "")
    pr_body = strip_markup((pr or {}).get("body") or "")
    for body in (issue_body, pr_body):
        m = REVIEW_FOUND_RE.search(body)
        if m:
            return "secondo_review", m.group(0).strip()[:240]
    m = REVIEW_HEADING_RE.search(issue_body)
    if m:
        return "secondo_review", m.group(0).strip()[:240]
    for name, rx in (("audit", AUDIT_RE), ("integration_pass", INTEGRATION_RE)):
        for body in (issue_body, pr_body if not issue else ""):
            m = rx.search(body)
            if m:
                return name, m.group(0).strip()[:240]
    if "field-feedback" in labels(issue):
        return "field_feedback", "label field-feedback"
    return "unknown", ""


def has_review_record(item: dict | None) -> bool:
    body = (item or {}).get("body") or ""
    return bool(JOB_ID_RE.search(body) or REVIEW_HEADING_RE.search(body))


# ---------------------------------------------------------------- mining


def list_commits(repo: str, rev: str) -> list[dict]:
    out = git(repo, "log", "--first-parent", "--reverse", "--format=%H%x1f%P%x1f%ct%x1f%s", rev)
    commits = []
    for line in out.split("\n"):
        if not line:
            continue
        sha, parents, ts, subject = line.split("\x1f", 3)
        m = PR_SUFFIX_RE.search(subject)
        commits.append(
            {
                "sha": sha,
                "parents": parents.split(),
                "time": int(ts),
                "subject": subject,
                "pr": int(m.group(1)) if m else None,
            }
        )
    return commits


def mine(repo: str, rev: str, issues: Issues, repo_url: str = REPO_URL):
    """Return (cases, skipped)."""
    commits = list_commits(repo, rev)
    for c in commits:
        if c["pr"] is None:
            # A merge whose subject lost its "(#N)": find the PR by its title.
            same = issues.pr_by_title.get(norm_title(c["subject"]))
            c["pr"] = same["number"] if same else None
    by_sha = {c["sha"]: c for c in commits}
    by_pr = {c["pr"]: c for c in commits if c["pr"]}
    # Issue or PR number -> the commit that landed it.
    landed = dict(by_pr)
    for c in commits:
        for m in CLOSES_RE.finditer((issues.get(c["pr"]) or {}).get("body") or ""):
            landed.setdefault(int(m.group(1)), c)
    intro_cache: dict[str, dict] = {}
    grouped: dict[str, list[dict]] = {}
    skipped: list[dict] = []

    def skip(c: dict, reason: str, **extra):
        skipped.append(
            {"fix_sha": c["sha"], "fix_pr": c["pr"], "subject": c["subject"], "reason": reason, **extra}
        )

    for c in commits:
        if not FIX_RE.match(c["subject"]) or not c["parents"]:
            continue
        pr = issues.get(c["pr"])
        linked = issues.linked_issues(pr, c["subject"])
        issue = linked[0] if linked else None
        source = issue or pr
        deleted = deleted_source_lines(repo, c["sha"])
        rows = []
        for path, numbers in deleted.items():
            rows += blame(repo, c["sha"] + "^", path, numbers)
        rows = [r for r in rows if r[0] in by_sha or git(repo, "cat-file", "-t", r[0], check=False)]
        mapping = "blame"
        share = runner_up = None
        if rows:
            counts = collections.Counter(r[0] for r in rows)
            ranked = sorted(counts.items(), key=lambda kv: (-kv[1], -by_sha.get(kv[0], {"time": 0})["time"]))
            intro_sha, top = ranked[0]
            share = round(top / len(rows), 3)
            if len(ranked) > 1:
                runner_up = {"sha": ranked[1][0], "share": round(ranked[1][1] / len(rows), 3)}
        else:
            named = None
            for item in (issue, pr):
                for m in NAMED_INTRODUCER_RE.finditer(strip_markup((item or {}).get("body") or "")):
                    hit = by_pr.get(int(m.group(1)))
                    if hit and hit["time"] < c["time"]:
                        named = hit
                        break
                if named:
                    break
            if not named:
                added = source_lines_added(repo, c["sha"])
                skip(
                    c,
                    "omission" if added else "no_source_change",
                    detail=(
                        "the fix only adds source lines and no issue or PR body names the introducing PR"
                        if added
                        else "the fix changes no source line outside tests and docs"
                    ),
                    fix_issue=issue["number"] if issue else None,
                )
                continue
            intro_sha, mapping = named["sha"], "named_in_issue"

        intro = by_sha.get(intro_sha)
        if intro is None:
            line = git(repo, "log", "-1", "--format=%H%x1f%P%x1f%ct%x1f%s", intro_sha).strip()
            sha, parents, ts, subject = line.split("\x1f", 3)
            m = PR_SUFFIX_RE.search(subject)
            intro = {"sha": sha, "parents": parents.split(), "time": int(ts), "subject": subject,
                     "pr": int(m.group(1)) if m else None}
            by_sha[sha] = intro
        if not intro["parents"]:
            skip(c, "introducer_has_no_parent", introducing_sha=intro_sha,
                 detail="blame points at the root commit, which has no base tree")
            continue

        if intro_sha not in intro_cache:
            base = intro["parents"][0]
            raw = subprocess.run(["git", "-C", repo, "diff", base, intro_sha], capture_output=True).stdout
            intro_cache[intro_sha] = {
                "diff_bytes": len(raw),
                "move_ratio": move_ratio(repo, base, intro_sha),
            }
        info = intro_cache[intro_sha]

        located: dict[str, list[int]] = {}
        for sha, path, line in rows:
            if sha == intro_sha:
                located.setdefault(path, []).append(line)
        lines = [
            {"file": path, "start": start, "end": end}
            for path in sorted(located)
            for start, end in ranges(located[path])
        ]

        tests, tests_by_file = added_tests(repo, c["sha"])
        how, evidence = found_by(issue, pr)
        intro_pr = issues.get(intro["pr"])
        seen, seen_reason = False, ""
        if how == "secondo_review" and intro["pr"]:
            # "the #N fix" names the issue; the introducing PR may be the one that closed it.
            names = {intro["pr"]} | {
                int(m.group(1)) for m in CLOSES_RE.finditer((intro_pr or {}).get("body") or "")
            }
            cited = {int(n) for n in re.findall(r"(?:#|\bPR\s*)(\d+)\b", evidence)}
            if names & cited:
                seen, seen_reason = True, "the issue says a review of the introducing PR found it"
        if not seen and intro_pr and has_review_record(intro_pr):
            body = intro_pr.get("body") or ""
            later = [n for n in ([issue["number"]] if issue else []) + ([c["pr"]] if c["pr"] else [])
                     if n > intro["pr"]]
            if any(re.search(rf"#{n}\b", body) for n in later):
                seen, seen_reason = True, "the introducing PR body records a review and names the fix"

        minutes = round((c["time"] - intro["time"]) / 60, 1)
        intro_is_fix = bool(FIX_RE.match(intro["subject"]))
        reasons = []
        if share is None or share < TIER_A_MIN_SHARE:
            reasons.append("blame_share below 0.6" if share is not None else "no blamed lines")
        if info["move_ratio"] > MOSTLY_MOVES:
            reasons.append("introducing diff is mostly moved lines")
        if intro_is_fix and minutes < QUICK_REFIX_MINUTES:
            reasons.append("introducing commit is a fix that was fixed again within an hour")
        if info["diff_bytes"] >= TIER_A_MAX_DIFF_BYTES:
            reasons.append("introducing diff is 200 KB or more")
        if not tests:
            reasons.append("fix adds no named test")
        # "After #76 every tool refuses ...": the code became wrong when a later
        # change moved the rule, so the introducing commit was right when written.
        later_rule = [
            int(n) for n in LATER_RULE_RE.findall(strip_markup((source or {}).get("body") or ""))
            if int(n) in landed and landed[int(n)]["time"] > intro["time"]
        ]
        if later_rule:
            reasons.append("issue says the fault appeared after a later PR")
        cites = (f"#{intro['pr']}" if intro["pr"] else "\x00", f"PR {intro['pr']}", intro_sha[:7])
        corroborated = any(re.search(rf"{re.escape(c_)}\b", evidence) for c_ in cites)

        label_names = labels(issue) or labels(pr)
        severity = next((SEVERITY[n] for n in label_names if n in SEVERITY), None)
        area = next((n[5:] for n in label_names + labels(pr) if n.startswith("area/")), None)
        if area is None:
            m = SUBJECT_RE.match(c["subject"])
            area = (m.group("scope") if m and m.group("scope") else "unknown")
        golden = {
            "id": "",
            "comment": golden_comment(source, c["subject"]),
            "severity": severity or "Medium",
            "severity_from_label": severity is not None,
            "category": area,
            "files": sorted(located),
            "lines": lines,
            "fix_sha": c["sha"],
            "fix_pr": c["pr"],
            "fix_issue": issue["number"] if issue else None,
            "other_fix_issues": [i["number"] for i in linked[1:]],
            "fix_subject": c["subject"],
            "mapping": mapping,
            "blame_share": share,
            "blamed_lines": len(rows),
            "runner_up": runner_up,
            "fix_adds_test": bool(tests),
            "test_names": tests,
            "test_files": sorted(tests_by_file),
            "found_by": how,
            "found_by_evidence": evidence,
            "evidence_cites_introducer": corroborated,
            "fault_after_later_pr": later_rule,
            "seen_by_reviewer_before": seen,
            "seen_reason": seen_reason,
            "days_to_fix": round((c["time"] - intro["time"]) / 86400, 2),
            "minutes_to_fix": minutes,
            "tier": "B" if reasons else "A",
            "tier_b_reasons": reasons,
            "confirmed_by_test": None,
        }
        grouped.setdefault(intro_sha, []).append(golden)

    cases = []
    for intro_sha, goldens in grouped.items():
        intro = by_sha[intro_sha]
        info = intro_cache[intro_sha]
        for n, g in enumerate(goldens, 1):
            g["id"] = f"g{n}"
        hows = sorted({g["found_by"] for g in goldens})
        cases.append(
            {
                "id": f"secondo-{intro_sha[:8]}",
                "source": "secondo",
                "repo": repo_url,
                "pr_url": (f"{repo_url}/pull/{intro['pr']}" if intro["pr"] else f"{repo_url}/commit/{intro_sha}"),
                "title": PR_SUFFIX_RE.sub("", intro["subject"]),
                "base_sha": intro["parents"][0],
                "head_sha": intro_sha,
                "golden": goldens,
                "introducing_sha": intro_sha,
                "introducing_subject": intro["subject"],
                "introducing_pr": intro["pr"],
                "introducing_pr_reviewed": has_review_record(issues.get(intro["pr"])),
                "introducing_is_fix": bool(FIX_RE.match(intro["subject"])),
                "committed_at": intro["time"],
                "diff_bytes": info["diff_bytes"],
                "move_ratio": info["move_ratio"],
                "tier": "A" if any(g["tier"] == "A" for g in goldens) else "B",
                "fix_sha": [g["fix_sha"] for g in goldens],
                "fix_pr": [g["fix_pr"] for g in goldens],
                "fix_issue": [g["fix_issue"] for g in goldens],
                "blame_share": max((g["blame_share"] or 0) for g in goldens),
                "fix_adds_test": any(g["fix_adds_test"] for g in goldens),
                "test_names": [t for g in goldens for t in g["test_names"]],
                "found_by": hows[0] if len(hows) == 1 else "mixed",
                "seen_by_reviewer_before": any(g["seen_by_reviewer_before"] for g in goldens),
                "days_to_fix": min(g["days_to_fix"] for g in goldens),
            }
        )
    cases.sort(key=lambda case: (case["committed_at"], case["id"]))
    return cases, skipped


# ---------------------------------------------------------------- files


def read_jsonl(path: str) -> list[dict]:
    if not os.path.exists(path):
        return []
    with open(path, encoding="utf-8") as fh:
        return [json.loads(line) for line in fh if line.strip()]


def write_jsonl(path: str, rows: list[dict]) -> None:
    os.makedirs(os.path.dirname(os.path.abspath(path)), exist_ok=True)
    with open(path, "w", encoding="utf-8") as fh:
        for row in rows:
            fh.write(json.dumps(row, ensure_ascii=False) + "\n")


def carry_confirmations(cases: list[dict], old: list[dict]) -> None:
    """Keep `confirmed_by_test` results of an earlier run of the same list."""
    known = {}
    for case in old:
        for g in case.get("golden", []):
            if g.get("confirmed_by_test") is not None:
                known[(case.get("head_sha"), g.get("fix_sha"))] = (
                    g["confirmed_by_test"], g.get("confirmation"))
    for case in cases:
        for g in case["golden"]:
            hit = known.get((case["head_sha"], g["fix_sha"]))
            if hit:
                g["confirmed_by_test"], g["confirmation"] = hit


def summary(cases: list[dict], skipped: list[dict]) -> dict:
    goldens = [g for case in cases for g in case["golden"]]
    sizes = sorted(case["diff_bytes"] for case in cases)

    def pct(p: float) -> int:
        return sizes[min(len(sizes) - 1, int(p * len(sizes)))] if sizes else 0

    return {
        "cases": len(cases),
        "golden_comments": len(goldens),
        "case_tiers": dict(collections.Counter(case["tier"] for case in cases)),
        "golden_tiers": dict(collections.Counter(g["tier"] for g in goldens)),
        "found_by": dict(collections.Counter(g["found_by"] for g in goldens)),
        "seen_by_reviewer_before": sum(1 for g in goldens if g["seen_by_reviewer_before"]),
        "evidence_cites_introducer": sum(1 for g in goldens if g["evidence_cites_introducer"]),
        "cases_whose_introducing_pr_records_a_review": sum(
            1 for case in cases if case["introducing_pr_reviewed"]),
        "goldens_with_test": sum(1 for g in goldens if g["fix_adds_test"]),
        "diff_bytes": {"min": pct(0), "p25": pct(0.25), "median": pct(0.5), "p75": pct(0.75),
                       "p90": pct(0.9), "max": sizes[-1] if sizes else 0},
        "confirmed_by_test": dict(collections.Counter(
            str(g["confirmed_by_test"]) for g in goldens if g["confirmed_by_test"] is not None)),
        "skipped": dict(collections.Counter(s["reason"] for s in skipped)),
    }


# ---------------------------------------------------------------- confirm


def crate_of(path: str) -> str | None:
    parts = path.split("/")
    return parts[1] if len(parts) > 2 and parts[0] == "crates" else None


def apply_test_changes(repo_wt: str, fix: str, onto: str | None = None) -> list[str]:
    """In a worktree at the fix's parent, apply the fix's test changes only.

    With `onto`, the worktree is at another commit (the introducing one): test
    files are taken whole from the fix and inline hunks are applied with a
    three-way merge, so either can fail to build or apply on older code."""
    notes = []
    diff = git(repo_wt, "diff", "-U3", "-M", "--no-color", f"{fix}^", fix)
    for old, new, hunks in parse_diff(diff):
        path = new or old
        if is_test_path(path):
            if new is None:
                os.remove(os.path.join(repo_wt, old))
            else:
                git(repo_wt, "checkout", fix, "--", new)
            continue
        if old is None or new is None or not path.endswith(".rs"):
            continue
        start = test_region_start(git(repo_wt, "show", f"{fix}^:{old}", check=False), old)
        if start is None:
            continue
        kept = [h for h in hunks if h[0] >= start]
        if not kept:
            continue
        patch = [f"--- a/{old}", f"+++ b/{old}"]
        for old_start, new_start, lines in kept:
            n_old = sum(1 for line in lines if line[0] in " -")
            n_new = sum(1 for line in lines if line[0] in " +")
            patch.append(f"@@ -{old_start},{n_old} +{new_start},{n_new} @@")
            patch += lines
        proc = subprocess.run(
            ["git", "-C", repo_wt, "apply", "--recount", *(["--3way"] if onto else []), "-"],
            input=("\n".join(patch) + "\n").encode(), capture_output=True)
        if proc.returncode != 0:
            notes.append(f"inline test hunks of {old} did not apply")
    return notes


def run_tests(repo_wt: str, golden: dict, target_dir: str, timeout: int):
    """Run the added tests. Returns (state, detail): pass, fail, compile_error,
    no_tests or timeout."""
    env = dict(os.environ, CARGO_TARGET_DIR=target_dir, CARGO_TERM_COLOR="never")
    passed = failed = 0
    groups: dict[tuple, list[str]] = {}
    _names, by_file = added_tests(repo_wt, golden["fix_sha"])
    for path, names in by_file.items():
        crate = crate_of(path)
        if not crate:
            continue
        if is_test_path(path) and path.endswith(".rs"):
            selector = ("--test", os.path.splitext(os.path.basename(path))[0])
        elif os.path.exists(os.path.join(repo_wt, "crates", crate, "src", "lib.rs")):
            selector = ("--lib",)
        else:
            selector = ("--bins",)
        groups.setdefault((crate, selector), []).extend(names)
    if not groups:
        return "no_tests", "no cargo test target for the added tests"
    for (crate, selector), names in groups.items():
        cmd = ["cargo", "test", "-q", "-p", crate, *selector, "--", *sorted(set(names))]
        try:
            proc = subprocess.run(cmd, cwd=repo_wt, env=env, capture_output=True, timeout=timeout)
        except subprocess.TimeoutExpired:
            return "timeout", " ".join(cmd)
        out = (proc.stdout + proc.stderr).decode(errors="replace")
        results = re.findall(r"test result: \w+\. (\d+) passed; (\d+) failed", out)
        if not results:
            if "could not compile" in out or "error[" in out or "error:" in out:
                first = next((line for line in out.split("\n") if line.startswith("error")), "")
                return "compile_error", first[:200]
            return "no_tests", out[-200:]
        passed += sum(int(p) for p, _f in results)
        failed += sum(int(f) for _p, f in results)
    if failed:
        return "fail", f"{failed} failed, {passed} passed"
    if passed == 0:
        return "no_tests", "0 tests matched"
    return "pass", f"{passed} passed"


def confirm(args) -> int:
    cases = read_jsonl(args.out)
    pool = sorted((case["id"], g["id"]) for case in cases for g in case["golden"] if g["tier"] == "A")
    sample = random.Random(args.seed).sample(pool, min(args.confirm, len(pool)))
    index = {(case["id"], g["id"]): g for case in cases for g in case["golden"]}
    heads = {case["id"]: case["head_sha"] for case in cases}
    wt = args.worktree
    if not os.path.isdir(wt):
        git(args.repo, "worktree", "add", "--detach", wt, cases[0]["head_sha"])
    started = time.time()
    done = 0
    for key in sample:
        g = index[key]
        if time.time() - started > args.budget_seconds:
            break
        if g.get("confirmed_by_test") is not None:
            done += 1
            if args.at_introducer and "at_introducer" not in g.get("confirmation", {}):
                head = heads[key[0]]
                git(wt, "checkout", "-q", "-f", "--detach", head)
                git(wt, "clean", "-fdq")
                notes = apply_test_changes(wt, g["fix_sha"], onto=head)
                state, detail = run_tests(wt, g, args.target_dir, args.test_timeout)
                g.setdefault("confirmation", {}).update(
                    {"at_introducer": state, "at_introducer_detail": detail, "at_introducer_notes": notes})
                write_jsonl(args.out, cases)
                print(f"{key[0]} {key[1]} at introducer {head[:8]}: {state}", file=sys.stderr, flush=True)
            continue
        fix = g["fix_sha"]
        git(wt, "checkout", "-q", "-f", "--detach", fix + "^")
        git(wt, "clean", "-fdq")
        notes = apply_test_changes(wt, fix)
        before, before_detail = run_tests(wt, g, args.target_dir, args.test_timeout)
        git(wt, "checkout", "-q", "-f", "--detach", fix)
        git(wt, "clean", "-fdq")
        after, after_detail = run_tests(wt, g, args.target_dir, args.test_timeout)
        if after == "pass" and before == "fail":
            verdict: object = True
        elif after == "pass" and before == "compile_error":
            verdict = "compile_error"
        else:
            verdict = False
        g["confirmed_by_test"] = verdict
        g["confirmation"] = {
            "before_fix": before, "before_detail": before_detail,
            "at_fix": after, "at_fix_detail": after_detail, "notes": notes,
        }
        done += 1
        write_jsonl(args.out, cases)
        print(f"{key[0]} {key[1]} fix {fix[:8]}: before={before} at_fix={after} -> {verdict}",
              file=sys.stderr, flush=True)
    print(json.dumps({"sample": [list(k) for k in sample], "finished": done,
                      "seconds": round(time.time() - started)}))
    return 0


# ---------------------------------------------------------------- main


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--repo", required=True, help="git repository with full history")
    ap.add_argument("--rev", default="origin/main", help="main line to mine (default origin/main)")
    ap.add_argument("--issues", help="JSON list of GitHub issues and pull requests")
    ap.add_argument("--out", required=True, help="case list to write (JSON lines)")
    ap.add_argument("--skipped", help="where to write skipped fixes (default: next to --out)")
    ap.add_argument("--repo-url", default=REPO_URL)
    ap.add_argument("--confirmations", help="case list whose confirmed_by_test results are kept "
                    "(default: the existing --out file)")
    ap.add_argument("--confirm", type=int, default=0, help="run the added tests of N tier A golden comments")
    ap.add_argument("--seed", type=int, default=20261229)
    ap.add_argument("--at-introducer", action="store_true",
                    help="with --confirm: also run the added tests on the introducing commit")
    ap.add_argument("--worktree", help="scratch worktree for --confirm")
    ap.add_argument("--target-dir", help="CARGO_TARGET_DIR for --confirm")
    ap.add_argument("--budget-seconds", type=int, default=720)
    ap.add_argument("--test-timeout", type=int, default=420)
    args = ap.parse_args(argv)

    if args.confirm:
        if not (args.worktree and args.target_dir):
            ap.error("--confirm needs --worktree and --target-dir")
        return confirm(args)

    items = []
    if args.issues:
        with open(args.issues, encoding="utf-8") as fh:
            items = json.load(fh)
    cases, skipped = mine(args.repo, args.rev, Issues(items), args.repo_url)
    carry_confirmations(cases, read_jsonl(args.confirmations or args.out))
    write_jsonl(args.out, cases)
    skipped_path = args.skipped or re.sub(r"(\.jsonl)?$", "-skipped.jsonl", args.out, count=1)
    write_jsonl(skipped_path, skipped)
    print(json.dumps(summary(cases, skipped), indent=1))
    return 0


if __name__ == "__main__":
    sys.exit(main())
