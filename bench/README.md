# bench

A benchmark of real shipped bugs for agent code review. It measures what
`secondo_review` catches, what it reports that matches nothing, and what a
review costs, per reviewer setup.

Status: first version. The first baseline is in
`results/2026-12-30-martian-20/`.

Nothing here runs in CI and nothing here is called by the secondo binary.
Every run calls real models through the `claude` and `codex` CLIs and spends
usage. It is opt-in, like the live runs in `docs/live-runs.md`.

## What a case is

A case is one real change that introduced one or more known problems, plus
the list of those problems ("golden comments"). Cases are JSON lines in
`cases/`:

```json
{"id": "martian-grafana-79265", "source": "martian", "repo": "https://github.com/grafana/grafana",
 "pr_url": "https://github.com/grafana/grafana/pull/79265", "title": "Anonymous: Add configurable device limit",
 "base_sha": "...", "head_sha": "...",
 "golden": [{"id": "g1", "comment": "Race condition: ...", "severity": "High", "category": "concurrency"}]}
```

Sources:

- `cases/martian.jsonl`: the offline set of Martian's Code Review Bench
  (https://github.com/withmartian/code-review-benchmark, MIT): 50 pull
  requests from Sentry, Grafana, Cal.com, Discourse and Keycloak with
  human-curated golden comments.
- `cases/secondo.jsonl`: secondo's own history. Each case is a commit that
  introduced a bug that a later `fix` commit repaired. All of it is dated
  after 2026-12-18, later than the training data of the models under test.

## How a case is reviewed

`prepare.py` builds a repository for the case with exactly two commits: the
base tree, and the change. It has no other history, no remotes and no tags,
so the reviewer cannot read the later fix.

`run.py` starts `secondo serve`, calls `secondo_review` with
`target: "commit"` on that repository, and stores the result envelope with
its timing and usage. One run of one case under one setup is a "single
run":

| single run | call |
|---|---|
| `claude`, `claude2` | `backend: "claude"`, two independent runs |
| `codex`, `codex2` | `backend: "codex"`, two independent runs |
| `codex-native` | `backend: "codex"`, `native: true` |

Setups on the leaderboard are single runs or unions of two:

| setup | built from |
|---|---|
| Claude alone | `claude` |
| Codex alone | `codex` |
| Codex native review | `codex-native` |
| Cross-model | `claude` + `codex` |
| Same model twice (Claude) | `claude` + `claude2` |
| Same model twice (Codex) | `codex` + `codex2` |

## How it is scored

`score.py` matches each finding to the golden comments of its case with
model judges, following the judge prompts of Martian's pipeline. A golden
comment is caught when a finding names the same fault in the same place.
It reports, per setup: golden comments caught (recall), findings that match
a golden comment (precision), F1, dollars or tokens, and seconds. Findings
that match nothing are counted, not called false: some are real problems the
golden list does not have.

## Files

| path | what |
|---|---|
| `cases/` | case lists |
| `prepare.py` | builds the two-commit repository for a case |
| `mcp_client.py`, `run.py` | drive `secondo serve` and store results |
| `judge.py`, `score.py` | match findings to golden comments and compute scores |
| `tests/` | unit tests for the parts that call no model (`python3 -m unittest discover bench/tests`) |
| `results/` | committed summaries of runs |
| `runs/` | raw run output, not committed |

Python 3.10 or later, standard library only.
