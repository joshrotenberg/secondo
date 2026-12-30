#!/usr/bin/env python3
"""Build the two-commit repository for a benchmark case.

A case names a repository, a base commit and a head commit. `prepare` builds
a new git repository at `dest` with exactly two commits:

1. "base": the full tree at `base_sha`
2. "change": the full tree at `head_sha`

The new repository holds only the trees and blobs of those two commits. It
has no remotes, no tags, no other refs, no reflog and no alternates, so a
reviewer working in it cannot read any later commit. Author, committer and
dates are fixed, so the same case always gives the same two commit ids.

Objects are copied as git objects (pack-objects into index-pack), not through
a checkout, so the two trees are byte for byte the trees of the source
commits and `git diff HEAD~1 HEAD` is the diff of the source commits.

For a remote `repo` the needed commits are fetched with `--depth 1` into a
bare cache repository, one per `cache_key` (default: one per `repo` URL), so
many cases from one upstream fetch it once. A `repo` that is a local path is
read in place and needs no cache.

Usage:
    python3 bench/prepare.py --cases bench/cases/martian.jsonl --id <id> \
        --dest <dir> --cache <dir>
    python3 bench/prepare.py --cases bench/cases/martian.jsonl --all \
        --dest <parent dir> --cache <dir>

Python 3.10 or later, standard library only. Needs git 2.28 or later.
"""

from __future__ import annotations

import argparse
import contextlib
import json
import os
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path

try:
    import fcntl
except ImportError:  # Windows: no cache lock.
    fcntl = None

IDENT_NAME = "secondo bench"
IDENT_EMAIL = "bench@example.invalid"
IDENT_DATE = "2000-01-01T00:00:00+00:00"
BRANCH = "main"
BASE_MESSAGE = "base"
CHANGE_MESSAGE = "change"

_SHA = re.compile(r"^[0-9a-f]{40}([0-9a-f]{24})?$")


class PrepareError(Exception):
    """A case could not be prepared."""


def _isolated_env() -> dict[str, str]:
    """Environment for git in the new repository: no user or system config."""
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(
        GIT_CONFIG_GLOBAL=os.devnull,
        GIT_CONFIG_SYSTEM=os.devnull,
        GIT_CONFIG_NOSYSTEM="1",
        GIT_TERMINAL_PROMPT="0",
        GIT_AUTHOR_NAME=IDENT_NAME,
        GIT_AUTHOR_EMAIL=IDENT_EMAIL,
        GIT_AUTHOR_DATE=IDENT_DATE,
        GIT_COMMITTER_NAME=IDENT_NAME,
        GIT_COMMITTER_EMAIL=IDENT_EMAIL,
        GIT_COMMITTER_DATE=IDENT_DATE,
    )
    return env


def _fetch_env() -> dict[str, str]:
    """Environment for git in the cache: the user's config (proxy, CA) applies."""
    env = dict(os.environ)
    env["GIT_TERMINAL_PROMPT"] = "0"
    return env


def _git(args: list[str], *, cwd: Path | None = None, env: dict[str, str] | None = None,
         stdin: bytes | None = None) -> str:
    proc = subprocess.run(
        ["git", *args],
        cwd=str(cwd) if cwd else None,
        env=env,
        input=stdin,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=False,
    )
    if proc.returncode != 0:
        raise PrepareError(
            f"git {' '.join(args)} failed ({proc.returncode}): "
            f"{proc.stderr.decode('utf-8', 'replace').strip()}"
        )
    return proc.stdout.decode("utf-8", "replace").strip()


def _has_commit(git_dir: Path, sha: str, env: dict[str, str]) -> bool:
    proc = subprocess.run(
        ["git", "cat-file", "-e", f"{sha}^{{tree}}"],
        cwd=str(git_dir), env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        check=False,
    )
    return proc.returncode == 0


def cache_key(case: dict) -> str:
    """Name of the cache repository for a case."""
    key = case.get("cache_key") or case["repo"]
    key = re.sub(r"^[a-z+]+://", "", key)
    key = re.sub(r"\.git$", "", key.rstrip("/"))
    return re.sub(r"[^A-Za-z0-9._-]+", "_", key).strip("_") or "repo"


@contextlib.contextmanager
def _locked(path: Path):
    """Hold an exclusive lock so parallel runs do not fetch into one cache at once."""
    if fcntl is None:
        yield
        return
    with open(path, "w", encoding="utf-8") as handle:
        fcntl.flock(handle, fcntl.LOCK_EX)
        try:
            yield
        finally:
            fcntl.flock(handle, fcntl.LOCK_UN)


def ensure_cached(case: dict, cache: Path) -> Path:
    """Make sure both commits of a case are in its cache repository.

    Returns the git directory to read the objects from. For a local `repo`
    that is the repository itself and nothing is fetched.
    """
    repo = case["repo"]
    shas = [case["base_sha"], case["head_sha"]]
    for sha in shas:
        if not _SHA.match(sha):
            raise PrepareError(f"{case.get('id')}: not a full commit id: {sha!r}")

    if os.path.isdir(repo):
        source = Path(repo).resolve()
        env = _fetch_env()
        for sha in shas:
            if not _has_commit(source, sha, env):
                raise PrepareError(f"{case.get('id')}: {sha} is not in {repo}")
        return source

    cache.mkdir(parents=True, exist_ok=True)
    git_dir = cache / f"{cache_key(case)}.git"
    env = _fetch_env()
    with _locked(cache / f"{cache_key(case)}.lock"):
        if not (git_dir / "HEAD").exists():
            _git(["init", "-q", "--bare", str(git_dir)], env=env)
        missing = [sha for sha in shas if not _has_commit(git_dir, sha, env)]
        if missing:
            # One shallow fetch for all missing commits. Each gets a ref so
            # later fetches can use it as a "have" and it is never pruned.
            refspecs = [f"+{sha}:refs/bench/{sha}" for sha in dict.fromkeys(missing)]
            _git(["fetch", "-q", "--depth", "1", "--no-tags", repo, *refspecs],
                 cwd=git_dir, env=env)
        for sha in shas:
            if not _has_commit(git_dir, sha, env):
                raise PrepareError(f"{case.get('id')}: {sha} was not fetched from {repo}")
    return git_dir


def _tree_of(git_dir: Path, sha: str, env: dict[str, str]) -> str:
    return _git(["rev-parse", "--verify", f"{sha}^{{tree}}"], cwd=git_dir, env=env)


def prepare(case: dict, dest: Path, cache: Path, *, force: bool = False) -> Path:
    """Build the two-commit repository for `case` at `dest` and return `dest`."""
    dest = Path(dest)
    cache = Path(cache)
    if dest.exists() and any(dest.iterdir()):
        if not force:
            raise PrepareError(f"{dest} exists and is not empty")
        shutil.rmtree(dest)
    source = ensure_cached(case, cache)
    fetch_env = _fetch_env()
    base_tree = _tree_of(source, case["base_sha"], fetch_env)
    head_tree = _tree_of(source, case["head_sha"], fetch_env)

    dest.mkdir(parents=True, exist_ok=True)
    env = _isolated_env()
    _git(["init", "-q", "--template=", "-b", BRANCH, str(dest)], env=env)

    # Copy the trees and blobs of the two commits, and nothing else.
    pack = subprocess.Popen(
        ["git", "pack-objects", "--revs", "--stdout", "-q"],
        cwd=str(source), env=fetch_env,
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    )
    index = subprocess.Popen(
        ["git", "index-pack", "--stdin"],
        cwd=str(dest), env=env,
        stdin=pack.stdout, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
    )
    assert pack.stdin is not None and pack.stdout is not None
    pack.stdout.close()
    pack.stdin.write(f"{base_tree}\n{head_tree}\n".encode())
    pack.stdin.close()
    assert pack.stderr is not None and index.stderr is not None
    index_err = index.stderr.read()
    pack_err = pack.stderr.read()
    index.stderr.close()
    pack.stderr.close()
    pack_code = pack.wait()
    index_code = index.wait()
    if pack_code != 0 or index_code != 0:
        raise PrepareError(
            "copying objects failed: "
            + (pack_err + index_err).decode("utf-8", "replace").strip()
        )

    base_commit = _git(["commit-tree", base_tree, "-m", BASE_MESSAGE], cwd=dest, env=env)
    change_commit = _git(
        ["commit-tree", head_tree, "-p", base_commit, "-m", CHANGE_MESSAGE], cwd=dest, env=env
    )
    _git(["update-ref", f"refs/heads/{BRANCH}", change_commit], cwd=dest, env=env)
    _git(["read-tree", "--reset", "-u", "HEAD"], cwd=dest, env=env)
    shutil.rmtree(dest / ".git" / "logs", ignore_errors=True)

    problems = verify(dest)
    if problems:
        raise PrepareError(f"{dest}: " + "; ".join(problems))
    return dest


def verify(dest: Path) -> list[str]:
    """Check that `dest` is a two-commit repository with nothing else in it.

    Returns a list of problems, empty when the repository is as specified.
    """
    dest = Path(dest)
    env = _isolated_env()
    problems: list[str] = []
    git_dir = dest / ".git"

    refs = _git(["for-each-ref", "--format=%(refname)"], cwd=dest, env=env).split()
    if refs != [f"refs/heads/{BRANCH}"]:
        problems.append(f"unexpected refs: {refs}")
    log = _git(["log", "--all", "--format=%s"], cwd=dest, env=env).splitlines()
    if log != [CHANGE_MESSAGE, BASE_MESSAGE]:
        problems.append(f"unexpected commits: {log}")
    if _git(["remote"], cwd=dest, env=env):
        problems.append("has remotes")
    for name in ("objects/info/alternates", "objects/info/http-alternates", "shallow",
                 "logs", "FETCH_HEAD", "ORIG_HEAD", "packed-refs"):
        if (git_dir / name).exists():
            problems.append(f".git/{name} exists")

    # Every object in the object store must be reachable from the two commits.
    stored = set()
    for line in _git(
        ["cat-file", "--batch-all-objects", "--batch-check=%(objectname)"], cwd=dest, env=env
    ).splitlines():
        stored.add(line.strip())
    reachable = set()
    for line in _git(["rev-list", "--objects", "--all"], cwd=dest, env=env).splitlines():
        reachable.add(line.split(" ", 1)[0])
    extra = stored - reachable
    if extra:
        problems.append(f"{len(extra)} objects are not reachable from the two commits")
    commits = [
        line for line in _git(
            ["cat-file", "--batch-all-objects", "--batch-check=%(objecttype)"], cwd=dest, env=env
        ).splitlines() if line.strip() in ("commit", "tag")
    ]
    if len(commits) != 2:
        problems.append(f"{len(commits)} commit or tag objects, expected 2")
    if _git(["status", "--porcelain"], cwd=dest, env=env):
        problems.append("working tree is not clean")
    return problems


def load_cases(path: Path) -> list[dict]:
    cases = []
    with open(path, encoding="utf-8") as handle:
        for line in handle:
            line = line.strip()
            if line:
                cases.append(json.loads(line))
    return cases


def _dir_bytes(path: Path) -> int:
    total = 0
    for root, _dirs, files in os.walk(path):
        for name in files:
            with contextlib.suppress(OSError):
                total += os.lstat(os.path.join(root, name)).st_size
    return total


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--cases", required=True, type=Path, help="case list (JSON lines)")
    which = parser.add_mutually_exclusive_group(required=True)
    which.add_argument("--id", help="id of the case to prepare")
    which.add_argument("--all", action="store_true",
                       help="prepare every case, each into <dest>/<id>")
    parser.add_argument("--dest", required=True, type=Path,
                        help="directory to build (with --all: its parent)")
    parser.add_argument("--cache", required=True, type=Path,
                        help="directory for the bare cache repositories")
    parser.add_argument("--force", action="store_true", help="replace an existing dest")
    args = parser.parse_args(argv)

    cases = load_cases(args.cases)
    if args.id:
        chosen = [c for c in cases if c["id"] == args.id]
        if not chosen:
            print(f"no case with id {args.id} in {args.cases}", file=sys.stderr)
            return 2
        targets = [(chosen[0], args.dest)]
    else:
        targets = [(c, args.dest / c["id"]) for c in cases]

    failed = 0
    for case, dest in targets:
        started = time.monotonic()
        try:
            prepare(case, dest, args.cache, force=args.force)
        except PrepareError as err:
            failed += 1
            print(json.dumps({"id": case["id"], "ok": False, "error": str(err)}), flush=True)
            continue
        print(json.dumps({
            "id": case["id"], "ok": True, "dest": str(dest),
            "seconds": round(time.monotonic() - started, 2),
            "bytes": _dir_bytes(dest),
        }), flush=True)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
