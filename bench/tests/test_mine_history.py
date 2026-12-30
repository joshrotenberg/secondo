"""Tests for mine_history.py on a tiny git repository. No model, no network."""

import json
import os
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))

import mine_history  # noqa: E402

GOOD = """pub fn add(a: i64, b: i64) -> i64 {
    a + b
}
"""

# Lines 5 to 13 are the change that introduces the bug. Line 10 is the bug.
BUGGY = GOOD + """
pub fn clamp(value: i64, max: i64) -> i64 {
    if value < 0 {
        return 0;
    }
    if value > max {
        return value;
    }
    value
}
"""

UNRELATED = BUGGY + """
pub fn double(a: i64) -> i64 {
    a * 2
}
"""

FIXED = UNRELATED.replace("        return value;", "        return max;")

TEST_FILE = """use calc::clamp;

#[test]
fn clamp_caps_at_max() {
    assert_eq!(clamp(9, 5), 5);
}

fn helper_without_attribute() {}
"""

INLINE_TEST = """
#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn double_doubles() {
        assert_eq!(double(2), 4);
    }
}
"""


class Repo:
    def __init__(self, path):
        self.path = path
        self.clock = 1_800_000_000
        os.makedirs(path)
        self.git("init", "-q", "-b", "main")

    def git(self, *args):
        env = dict(
            os.environ,
            GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@example.com",
            GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@example.com",
            GIT_AUTHOR_DATE=f"{self.clock} +0000", GIT_COMMITTER_DATE=f"{self.clock} +0000",
            GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_SYSTEM=os.devnull,
        )
        out = subprocess.run(["git", "-C", self.path, *args], env=env, check=True, capture_output=True)
        return out.stdout.decode().strip()

    def commit(self, subject, files, hours=24):
        self.clock += hours * 3600
        for name, text in files.items():
            full = os.path.join(self.path, name)
            os.makedirs(os.path.dirname(full), exist_ok=True)
            with open(full, "w", encoding="utf-8") as fh:
                fh.write(text)
        self.git("add", "-A")
        self.git("commit", "-q", "-m", subject)
        return self.git("rev-parse", "HEAD")


def issue(number, title, body, labels=(), pr=False):
    item = {"number": number, "title": title, "body": body,
            "labels": [{"name": name} for name in labels]}
    if pr:
        item["pull_request"] = {"merged_at": "2027-01-01T00:00:00Z"}
    return item


class MineHistoryTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        repo = Repo(os.path.join(self.tmp.name, "repo"))
        self.repo = repo
        self.root = repo.commit("chore: scaffold (#1)", {"src/calc.rs": GOOD, "README.md": "calc\n"})
        self.intro = repo.commit("feat: add clamp (#2)", {"src/calc.rs": BUGGY})
        self.other = repo.commit("feat: add double (#3)", {"src/calc.rs": UNRELATED})
        self.fix = repo.commit(
            "fix(calc): clamp returns max above the limit (#5)",
            {"src/calc.rs": FIXED + INLINE_TEST, "tests/clamp.rs": TEST_FILE, "README.md": "calc 2\n"},
        )
        self.omission = repo.commit(
            "fix: add triple (#6)",
            {"src/calc.rs": FIXED + "\npub fn triple(a: i64) -> i64 {\n    a * 3\n}\n" + INLINE_TEST},
        )
        self.issues = mine_history.Issues([
            issue(4, "fix(calc): clamp returns the value above the limit",
                  "Found in the integration pass on main abc1234 (after #3).\n\n## Bug\n\n"
                  "`clamp(9, 5)` returns 9. The upper branch returns `value` instead of `max`.\n\n"
                  "```text\nclamp(9, 5) -> 9\n```\n",
                  labels=("bug", "p1", "area/cli")),
            issue(5, "fix(calc): clamp returns max above the limit",
                  "<!-- attribution -->\n_Requested by someone_\n\nCloses #4.\n\n## Review\n\njob j-0123abcd\n",
                  labels=("bug",), pr=True),
            issue(2, "feat: add clamp", "Adds clamp.", pr=True),
        ])

    def mine(self):
        return mine_history.mine(self.repo.path, "main", self.issues, "https://example.com/r")

    def test_finds_the_introducing_commit_lines_and_test(self):
        cases, skipped = self.mine()
        self.assertEqual(len(cases), 1)
        case = cases[0]
        self.assertEqual(case["introducing_sha"], self.intro)
        self.assertEqual(case["head_sha"], self.intro)
        self.assertEqual(case["base_sha"], self.root)
        self.assertEqual(case["introducing_subject"], "feat: add clamp (#2)")
        self.assertEqual(case["title"], "feat: add clamp")
        self.assertEqual(case["pr_url"], "https://example.com/r/pull/2")
        self.assertEqual(case["source"], "secondo")
        self.assertGreater(case["diff_bytes"], 0)
        self.assertEqual(case["tier"], "A")
        self.assertEqual(len(case["golden"]), 1)
        g = case["golden"][0]
        self.assertEqual(g["id"], "g1")
        self.assertEqual(g["fix_sha"], self.fix)
        self.assertEqual(g["fix_pr"], 5)
        self.assertEqual(g["fix_issue"], 4)
        self.assertEqual(g["blame_share"], 1.0)
        self.assertIsNone(g["runner_up"])
        self.assertEqual(g["files"], ["src/calc.rs"])
        self.assertEqual(g["lines"], [{"file": "src/calc.rs", "start": 10, "end": 10}])
        self.assertEqual(g["test_names"], ["double_doubles", "clamp_caps_at_max"])
        self.assertEqual(g["test_files"], ["src/calc.rs", "tests/clamp.rs"])
        self.assertTrue(g["fix_adds_test"])
        self.assertEqual(g["severity"], "High")
        self.assertEqual(g["category"], "cli")
        self.assertEqual(g["found_by"], "integration_pass")
        self.assertFalse(g["seen_by_reviewer_before"])
        self.assertEqual(g["days_to_fix"], 2.0)
        self.assertEqual(g["tier"], "A")
        self.assertIsNone(g["confirmed_by_test"])
        self.assertEqual(
            g["comment"],
            "Clamp returns the value above the limit. `clamp(9, 5)` returns 9. "
            "The upper branch returns `value` instead of `max`.",
        )
        self.assertEqual([s["reason"] for s in skipped], ["omission"])
        self.assertEqual(skipped[0]["fix_sha"], self.omission)

    def test_blamed_line_holds_the_fault_in_the_introducing_commit(self):
        cases, _ = self.mine()
        where = cases[0]["golden"][0]["lines"][0]
        text = self.repo.git("show", f"{cases[0]['head_sha']}:{where['file']}").split("\n")
        self.assertEqual(text[where["start"] - 1].strip(), "return value;")

    def test_review_of_the_introducing_pr_is_flagged(self):
        self.issues.by_number[4]["body"] = "Found by a Codex review of PR 2 (job j-0123abcd).\n\nclamp is wrong above max."
        cases, _ = self.mine()
        g = cases[0]["golden"][0]
        self.assertEqual(g["found_by"], "secondo_review")
        self.assertTrue(g["seen_by_reviewer_before"])
        self.assertTrue(cases[0]["seen_by_reviewer_before"])

    def test_a_fix_pr_review_table_is_not_how_the_bug_was_found(self):
        del self.issues.by_number[4]
        self.issues.by_title.clear()
        cases, _ = self.mine()
        g = cases[0]["golden"][0]
        self.assertIsNone(g["fix_issue"])
        self.assertEqual(g["found_by"], "unknown")
        self.assertEqual(g["severity"], "Medium")
        self.assertFalse(g["severity_from_label"])
        self.assertEqual(g["category"], "calc")

    def test_an_omission_fix_is_kept_when_the_issue_names_the_introducing_pr(self):
        self.issues.by_number[6] = issue(6, "fix: add triple", "triple is missing. Regressed in #3.", pr=True)
        cases, skipped = self.mine()
        self.assertEqual(skipped, [])
        by_head = {case["head_sha"]: case for case in cases}
        g = by_head[self.other]["golden"][0]
        self.assertEqual(g["mapping"], "named_in_issue")
        self.assertIsNone(g["blame_share"])
        self.assertEqual(g["tier"], "B")

    def test_main_writes_cases_and_skipped_and_keeps_confirmations(self):
        issues_path = os.path.join(self.tmp.name, "issues.json")
        with open(issues_path, "w", encoding="utf-8") as fh:
            json.dump(list(self.issues.by_number.values()), fh)
        out = os.path.join(self.tmp.name, "cases", "x.jsonl")
        argv = ["--repo", self.repo.path, "--rev", "main", "--issues", issues_path, "--out", out]
        with open(os.devnull, "w") as devnull:
            stdout, sys.stdout = sys.stdout, devnull
            try:
                self.assertEqual(mine_history.main(argv), 0)
                cases = mine_history.read_jsonl(out)
                cases[0]["golden"][0]["confirmed_by_test"] = True
                mine_history.write_jsonl(out, cases)
                self.assertEqual(mine_history.main(argv), 0)
            finally:
                sys.stdout = stdout
        self.assertTrue(mine_history.read_jsonl(out)[0]["golden"][0]["confirmed_by_test"])
        skipped = mine_history.read_jsonl(os.path.join(self.tmp.name, "cases", "x-skipped.jsonl"))
        self.assertEqual(len(skipped), 1)


class HelpersTest(unittest.TestCase):
    def test_paths(self):
        self.assertTrue(mine_history.is_source_path("crates/secondo/src/hook.rs"))
        self.assertTrue(mine_history.is_source_path("crates/secondo/plugins/claude/commands/review.md"))
        self.assertFalse(mine_history.is_source_path("crates/secondo/tests/jobs.rs"))
        self.assertFalse(mine_history.is_source_path("docs/testing.md"))
        self.assertFalse(mine_history.is_source_path("crates/secondo-backends/fixtures/claude.jsonl"))

    def test_inline_test_module_is_not_source(self):
        text = "fn a() {}\n#[cfg(test)]\nfn only_in_tests() {}\n\n#[cfg(test)]\nmod tests {\n}\n"
        self.assertEqual(mine_history.test_region_start(text, "src/a.rs"), 5)
        self.assertIsNone(mine_history.test_region_start(text, "src/a.py"))

    def test_first_paragraph_prefers_the_bug_heading(self):
        body = "Seen on main abc, macOS.\n\nSetup text that is long enough to count as a paragraph here.\n\n### What happened\n\nThe gate blocks twice for one tree.\nIt should block once.\n"
        self.assertEqual(
            mine_history.first_paragraph(body),
            "The gate blocks twice for one tree. It should block once.",
        )

    def test_ranges(self):
        self.assertEqual(mine_history.ranges([3, 1, 2, 7, 9, 8]), [[1, 3], [7, 9]])


if __name__ == "__main__":
    unittest.main()
