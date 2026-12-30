# Leaderboard

Judges: gpt (gpt-5.2), claude (claude-cli:default). Judge mode: batch (prompt version martian-batch-1).
Match rule: both. A finding matches a golden comment only when every judge says so.
Cases listed: 30. n is the number of cases scored for a setup: cases that are present and ok in every run the setup needs. Setups with different n are not directly comparable.
Intervals are 95% bootstrap intervals over cases (1000 resamples, seed 20261229).
Unmatched findings are not called false: some are real problems the golden list does not have.

| Setup | n | Failed | Golden caught | Recall | Findings | Matched | Precision | F1 | Unmatched | Mean s | Tokens in / out / cached | Cost USD |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| Claude alone (`claude`) | 30 | 0 | 61 of 89 | 68.5% (59 to 77) | 125 | 57 | 45.6% (37 to 54) | 54.8% (46 to 63) | 68 | 59.0 | 5648620 / 179627 / 4399675 | 28.05 |
| claude@p1 | 30 | 0 | 64 of 89 | 71.9% (62 to 81) | 196 | 66 | 33.7% (27 to 40) | 45.9% (39 to 52) | 130 | 69.3 | 7149662 / 215678 / 5771385 | 31.83 |

## Recall by severity of the golden comment

| Setup | Critical | High | Medium | Low |
|---|---|---|---|---|
| Claude alone | 6 of 8 (75.0%) | 20 of 21 (95.2%) | 25 of 33 (75.8%) | 10 of 27 (37.0%) |
| claude@p1 | 6 of 8 (75.0%) | 21 of 21 (100.0%) | 23 of 33 (69.7%) | 14 of 27 (51.9%) |

## By match rule

Recall / precision / F1 under each rule. Martian's precision is golden caught / (golden caught + unmatched findings); F1 (Martian) uses it.

| Setup | both | either | gpt | claude | F1 (Martian), both |
|---|---|---|---|---|---|
| Claude alone | 68.5% / 45.6% / 54.8% | 74.2% / 48.0% / 58.3% | 71.9% / 48.0% / 57.6% | 70.8% / 45.6% / 55.5% | 56.0% |
| claude@p1 | 71.9% / 33.7% / 45.9% | 78.7% / 36.2% / 49.6% | 76.4% / 36.2% / 49.1% | 74.2% / 33.7% / 46.3% | 45.2% |

## Judge agreement

1129 pairs of one golden comment and one finding were judged by both judges. They agree on 98.8% (Cohen's kappa 0.94): both yes 132, both no 983, only gpt yes 10, only claude yes 4.

## Judge cost

| Judge | Calls | Tokens in | Tokens out | Cost USD |
|---|---|---|---|---|
| claude | 60 | 192196 | 82352 | 6.37 |
| gpt | 60 | 76475 | 59967 | n/a |

## Rules

A union's golden comment is caught if either run caught it. Its findings are both runs' findings with duplicates merged: findings that match the same golden comment count once, and two findings that match nothing are merged when they come from different runs and name the same file with overlapping lines. Findings without a line are never merged by place. Single runs are not merged. Seconds, tokens and cost of a union are the sums of its runs.
