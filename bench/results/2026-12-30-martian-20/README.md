# Baseline, 20 Martian cases, 2026-12-30

The first run of the benchmark: `secondo_review` at secondo 0.4.2
(`d750b7a`) on 20 of the 50 Martian cases, 4 per upstream repository, 84
golden comments. The case ids are in `case-ids.txt`. The other 30 cases are
held back for one final check after tuning and were not run.

Reviewer models were the CLIs' defaults on that day: `claude-fable-5-2`
(Claude Code 2.1.358) and `gpt-6.3-astra` (Codex 0.180.0). Judges were
`gpt-5.2` and the `claude` CLI.

| Setup | Golden caught | Precision | F1 (both judges) | F1 (gpt judge) |
|---|---|---|---|---|
| Claude alone | 50 of 84 (59.5%) | 44.0% | 50.6% | 54.5% |
| Claude, second run | 50 of 84 (59.5%) | 43.9% | 50.5% | 53.2% |
| Same model twice (Claude) | 53 of 84 (63.1%) | 41.3% | 49.9% | 53.1% |
| Cross-model (Claude and Codex) | 54 of 84 (64.3%) | 38.7% | 48.3% | 53.0% |
| Codex alone | 38 of 84 (45.2%) | 42.7% | 43.9% | 47.5% |
| Codex native review | 30 of 84 (35.7%) | 45.3% | 39.9% | 42.0% |

`leaderboard.md` is the scorer's full output with intervals, recall by
severity, judge agreement and cost.

## What it shows

- The 95% intervals of all setups overlap. 20 cases do not settle the order.
- A second Claude run adds 3 golden comments and a Codex run adds 4. On
  these cases a different model is not better than the same model again.
- With Codex as the model, secondo's review prompt scores above Codex's
  native review (43.9% against 39.9% F1).
- Golden comments rated Low are the gap: 3 of 19 caught by Claude. Most are
  typos, dead code and comments, which the review prompt says to skip.
- In 6 of 20 cases Codex read the diff through `grep` or `head` instead of
  whole, and missed 70% of the golden comments there against 46% elsewhere.

## Limits

- The published results for this benchmark cover all 50 cases with
  Martian's own judge, so they are not directly comparable to these.
- The pull requests are public and older than the reviewer models, which
  may have seen them. `cases/secondo.jsonl` is newer than both models and
  has not been run yet.
- Codex reports no cost and its native review reports no tokens.
