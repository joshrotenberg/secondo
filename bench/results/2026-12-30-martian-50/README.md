# All 50 Martian cases, tuning and the held-out check, 2026-12-30

`secondo_review` at secondo 0.4.2 (`d750b7a`). Reviewer models were the
CLIs' defaults: `claude-fable-5-2` (Claude Code 2.1.358) and
`gpt-6.3-astra` (Codex 0.180.0). Judges were `gpt-5.2` and the `claude`
CLI.

The 50 cases were split before any run: 20 working cases
(`../2026-12-30-martian-20/case-ids.txt`), used for the baseline and for
tuning, and 30 held-out cases (`sealed-case-ids.txt`), run and scored once
after tuning.

## Result: the current review prompt, Claude as reviewer

| Cases | Golden caught | Findings | Precision | F1 (both judges) | F1 (gpt judge) |
|---|---|---|---|---|---|
| 20 working | 50 of 84 (59.5%) | 100 | 44.0% | 50.6% (39 to 61) | 54.5% |
| 30 held out | 61 of 89 (68.5%) | 125 | 45.6% | 54.8% (46 to 63) | 57.6% |
| All 50 | 112 of 173 (64.7%) | 225 | 45.3% | 53.3% (46 to 60) | 55.6% (50 to 62) |

Recall by severity on all 50: Critical 8 of 12, High 46 of 54, Medium 45
of 61, Low 13 of 46. A review took 60 seconds and cost $0.90 on average.

The best published result of a review tool on the same 50 cases that we
found is 51.2% F1. Martian's pipeline uses one judge and an extraction
step, so the gpt judge column is the closer comparison, and neither column
is the same measurement.

Full output: `leaderboard-all-50.md`, `leaderboard-sealed-30.md`.

## Tuning

Three rewrites of the paragraph of the review prompt that says what to
look for (`variants/p1.txt`, `p2.txt`, `p3.txt`), and one second pass
(`verify.py`: Codex scores each finding of `p1`, findings below 0.5 are
dropped). They were run with a build that reads that paragraph from an
environment variable. That build is not part of this change.

gpt judge, 20 working cases (`leaderboard-tuning-20.md`):

| Setup | Golden caught | Findings | Precision | F1 |
|---|---|---|---|---|
| Current prompt, Claude | 53 of 84 (63.1%) | 100 | 48.0% | 54.5% |
| `p1`: small defects, scope limits, read every hunk | 65 of 84 (77.4%) | 163 | 39.9% | 52.6% |
| `p3`: small defects, no scope limits | 66 of 84 (78.6%) | 179 | 38.0% | 51.2% |
| `p2`: scope limits only | 46 of 84 (54.8%) | 91 | 47.3% | 50.7% |
| `p1`, then the Codex second pass | 57 of 84 (67.9%) | 129 | 44.2% | 53.5% |
| Current prompt, Codex | 41 of 84 (48.8%) | 82 | 46.3% | 47.5% |
| `p1`, Codex | 60 of 84 (71.4%) | 214 | 29.0% | 41.2% |

The 30 held-out cases, both judges:

| Setup | Golden caught | Findings | Precision | F1 |
|---|---|---|---|---|
| Current prompt, Claude | 61 of 89 (68.5%) | 125 | 45.6% | 54.8% |
| `p1`, Claude | 64 of 89 (71.9%) | 196 | 33.7% | 45.9% |

## What it shows

- No rewrite raised F1 on the working cases. `p1` caught 12 more golden
  comments there and 3 more on the held-out cases, where it added 71
  findings. It was fitted to the working cases, so the prompt is not
  changed.
- The Codex second pass called 153 of the 163 `p1` findings real, 91 of
  them among the 98 that match no golden comment. A truth check cannot
  raise precision against this golden list, because most unmatched
  findings are problems the list does not have.
- No filter on severity or confidence raised F1 on repositories it was not
  chosen on (leave one repository out).
- Golden comments rated Low stay the largest gap: 13 of 46 on all 50.

## Limits

- The Martian pull requests are public and older than the reviewer
  models, which may have seen them.
- Codex was run only on the 20 working cases. In the cloud session that
  ran this, Codex billed per token to an API key. Run on a machine where
  `codex` is signed in with a ChatGPT plan, the same commands use the plan.
- Codex reports no cost and its native review reports no tokens.
