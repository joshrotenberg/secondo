"""Tests for bench/prepare.py. They use a small local repository and no network."""

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import prepare  # noqa: E402


def git(cwd: Path, *args: str, check: bool = True) -> str:
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(
        GIT_CONFIG_GLOBAL=os.devnull,
        GIT_CONFIG_SYSTEM=os.devnull,
        GIT_AUTHOR_NAME="Upstream Author",
        GIT_AUTHOR_EMAIL="upstream@example.invalid",
        GIT_COMMITTER_NAME="Upstream Author",
        GIT_COMMITTER_EMAIL="upstream@example.invalid",
    )
    proc = subprocess.run(
        ["git", *args], cwd=str(cwd), env=env, capture_output=True, text=True, check=False
    )
    if check and proc.returncode != 0:
        raise AssertionError(f"git {' '.join(args)}: {proc.stderr}")
    return proc.stdout


class PrepareTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        root = Path(self.tmp.name)
        self.upstream = root / "upstream"
        self.cache = root / "cache"
        self.dest = root / "prepared"
        self.upstream.mkdir()
        up = self.upstream
        git(up, "init", "-q", "-b", "main")

        (up / "src").mkdir()
        (up / "src" / "a.txt").write_text("one\ntwo\nthree\n")
        (up / "README").write_text("readme\n")
        git(up, "add", "-A")
        git(up, "commit", "-q", "-m", "first")
        self.first = git(up, "rev-parse", "HEAD").strip()

        (up / "old.txt").write_text("will be removed\n")
        git(up, "add", "-A")
        git(up, "commit", "-q", "-m", "second, the base")
        self.base = git(up, "rev-parse", "HEAD").strip()

        # The change: edit, add, delete, an executable file and a symlink.
        (up / "src" / "a.txt").write_text("one\nTWO\nthree\nfour\n")
        (up / "src" / "new.sh").write_text("#!/bin/sh\necho bug\n")
        os.chmod(up / "src" / "new.sh", 0o755)
        os.symlink("a.txt", up / "src" / "link")
        (up / "old.txt").unlink()
        git(up, "add", "-A")
        git(up, "commit", "-q", "-m", "third, the change")
        self.head = git(up, "rev-parse", "HEAD").strip()

        (up / "src" / "a.txt").write_text("one\ntwo\nthree\nfour\n")
        (up / "FIX_SECRET").write_text("the later fix\n")
        git(up, "add", "-A")
        git(up, "commit", "-q", "-m", "fix: the later fix")
        self.later = git(up, "rev-parse", "HEAD").strip()
        self.later_blob = git(up, "rev-parse", "HEAD:FIX_SECRET").strip()
        git(up, "tag", "v1")

        self.case = {
            "id": "local-1",
            "source": "test",
            "repo": str(up),
            "base_sha": self.base,
            "head_sha": self.head,
            "golden": [],
        }

    def test_two_commits_with_the_original_diff(self) -> None:
        out = prepare.prepare(self.case, self.dest, self.cache)
        self.assertEqual(out, self.dest)

        # Git versions differ in how they spell UTC in ISO 8601 output.
        log = git(self.dest, "log", "--all", "--format=%s|%an|%ae|%cn|%ce|%at|%ct").splitlines()
        ident = "secondo bench|bench@example.invalid"
        date = "946684800"  # 2000-01-01 00:00:00 UTC
        self.assertEqual(
            log,
            [f"change|{ident}|{ident}|{date}|{date}", f"base|{ident}|{ident}|{date}|{date}"],
        )
        self.assertEqual(git(self.dest, "rev-list", "--all", "--count").strip(), "2")

        # The trees are the trees of the source commits.
        for ours, theirs in (("HEAD~1", self.base), ("HEAD", self.head)):
            self.assertEqual(
                git(self.dest, "rev-parse", f"{ours}^{{tree}}"),
                git(self.upstream, "rev-parse", f"{theirs}^{{tree}}"),
            )
        # So the diff is the original diff, byte for byte.
        flags = ["diff", "--no-color", "--full-index", "--binary"]
        self.assertEqual(
            git(self.dest, *flags, "HEAD~1", "HEAD"),
            git(self.upstream, *flags, self.base, self.head),
        )
        self.assertIn("TWO", git(self.dest, "diff", "HEAD~1", "HEAD"))

        # The working tree is the head tree.
        self.assertEqual(git(self.dest, "status", "--porcelain"), "")
        self.assertEqual((self.dest / "src" / "a.txt").read_text(), "one\nTWO\nthree\nfour\n")
        self.assertFalse((self.dest / "old.txt").exists())
        if os.name != "nt":
            self.assertTrue(os.access(self.dest / "src" / "new.sh", os.X_OK))
            self.assertTrue((self.dest / "src" / "link").is_symlink())

    def test_nothing_else_is_reachable(self) -> None:
        prepare.prepare(self.case, self.dest, self.cache)
        self.assertEqual(prepare.verify(self.dest), [])

        self.assertEqual(
            git(self.dest, "for-each-ref", "--format=%(refname)").split(), ["refs/heads/main"]
        )
        self.assertEqual(git(self.dest, "remote"), "")
        self.assertEqual(git(self.dest, "tag"), "")
        self.assertEqual(git(self.dest, "reflog", "--all"), "")
        self.assertFalse((self.dest / ".git" / "objects" / "info" / "alternates").exists())
        self.assertFalse((self.dest / ".git" / "logs").exists())

        # Later commits, earlier commits, the source commits themselves and
        # the blobs of the later fix are all absent.
        for sha in (self.later, self.later_blob, self.first, self.base, self.head):
            proc = subprocess.run(
                ["git", "cat-file", "-e", sha], cwd=str(self.dest), capture_output=True, check=False
            )
            self.assertNotEqual(proc.returncode, 0, sha)
        self.assertFalse((self.dest / "FIX_SECRET").exists())

        # No loose or packed object beyond the two commits and their trees.
        stored = set(
            git(self.dest, "cat-file", "--batch-all-objects", "--batch-check=%(objectname)").split()
        )
        reachable = {
            line.split(" ", 1)[0]
            for line in git(self.dest, "rev-list", "--objects", "--all").splitlines()
        }
        self.assertEqual(stored, reachable)
        counts = dict(
            line.split(": ") for line in git(self.dest, "count-objects", "-v").splitlines()
        )
        self.assertEqual(counts["count"], "2")  # the two commits, loose
        self.assertEqual(counts["packs"], "1")  # the trees and blobs
        self.assertEqual(counts["in-pack"], str(len(stored) - 2))
        self.assertEqual(counts["garbage"], "0")

        # Nothing in the prepared repository names the source repository.
        config = (self.dest / ".git" / "config").read_text()
        self.assertNotIn(str(self.upstream), config)
        self.assertNotIn("url", config)

    def test_reproducible(self) -> None:
        other = Path(self.tmp.name) / "again"
        prepare.prepare(self.case, self.dest, self.cache)
        prepare.prepare(self.case, other, self.cache)
        self.assertEqual(git(self.dest, "rev-parse", "HEAD"), git(other, "rev-parse", "HEAD"))
        self.assertEqual(
            git(self.dest, "rev-parse", "HEAD~1"), git(other, "rev-parse", "HEAD~1")
        )

    def test_fetch_through_the_cache(self) -> None:
        # A file:// URL is not a local path, so it goes through the cache
        # repository with shallow fetches, as a remote does.
        git(self.upstream, "config", "uploadpack.allowAnySHA1InWant", "true")
        case = dict(self.case, id="url-1", repo=self.upstream.as_uri())
        prepare.prepare(case, self.dest, self.cache)
        self.assertEqual(prepare.verify(self.dest), [])
        cached = list(self.cache.glob("*.git"))
        self.assertEqual(len(cached), 1)
        self.assertEqual(
            git(self.dest, "rev-parse", "HEAD^{tree}"),
            git(self.upstream, "rev-parse", f"{self.head}^{{tree}}"),
        )
        proc = subprocess.run(
            ["git", "cat-file", "-e", self.later], cwd=str(self.dest), capture_output=True,
            check=False,
        )
        self.assertNotEqual(proc.returncode, 0)
        # A second case from the same repository uses the same cache repository.
        other = Path(self.tmp.name) / "again"
        prepare.prepare(dict(case, id="url-2"), other, self.cache)
        self.assertEqual(len(list(self.cache.glob("*.git"))), 1)

    def test_refuses_a_non_empty_dest(self) -> None:
        self.dest.mkdir()
        (self.dest / "keep").write_text("x")
        with self.assertRaises(prepare.PrepareError):
            prepare.prepare(self.case, self.dest, self.cache)
        prepare.prepare(self.case, self.dest, self.cache, force=True)
        self.assertFalse((self.dest / "keep").exists())

    def test_unknown_commit(self) -> None:
        case = dict(self.case, head_sha="0" * 40)
        with self.assertRaises(prepare.PrepareError):
            prepare.prepare(case, self.dest, self.cache)

    def test_cli(self) -> None:
        cases = Path(self.tmp.name) / "cases.jsonl"
        cases.write_text(json.dumps(self.case) + "\n")
        script = Path(prepare.__file__)
        proc = subprocess.run(
            [sys.executable, str(script), "--cases", str(cases), "--id", "local-1",
             "--dest", str(self.dest), "--cache", str(self.cache)],
            capture_output=True, text=True, check=False,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        line = json.loads(proc.stdout.strip().splitlines()[-1])
        self.assertTrue(line["ok"])
        self.assertEqual(prepare.verify(self.dest), [])
        missing = subprocess.run(
            [sys.executable, str(script), "--cases", str(cases), "--id", "nope",
             "--dest", str(self.dest), "--cache", str(self.cache)],
            capture_output=True, text=True, check=False,
        )
        self.assertEqual(missing.returncode, 2)


if __name__ == "__main__":
    unittest.main()
