# Leaderboard

Judges: gpt (gpt-5.2). Judge mode: batch (prompt version martian-batch-1).
Match rule: gpt.
Cases listed: 18. n is the number of cases scored for a setup: cases that are present and ok in every run the setup needs. Setups with different n are not directly comparable.
Intervals are 95% bootstrap intervals over cases (1000 resamples, seed 20261229).
Unmatched findings are not called false: some are real problems the golden list does not have.

| Setup | n | Failed | Golden caught | Recall | Findings | Matched | Precision | F1 | Unmatched | Mean s | Tokens in / out / cached | Cost USD |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| Claude alone (`claude`) | 18 | 0 | 18 of 59 | 30.5% (17 to 51) | 72 | 17 | 23.6% (12 to 38) | 26.6% (14 to 42) | 55 | 73.5 | 3296740 / 127975 / 2502969 | 18.32 |

## Recall by severity of the golden comment

| Setup | High | Medium | Low |
|---|---|---|---|
| Claude alone | 2 of 6 (33.3%) | 12 of 38 (31.6%) | 4 of 15 (26.7%) |

## By match rule

Recall / precision / F1 under each rule. Martian's precision is golden caught / (golden caught + unmatched findings); F1 (Martian) uses it.

| Setup | gpt | F1 (Martian), gpt |
|---|---|---|
| Claude alone | 30.5% / 23.6% / 26.6% | 27.3% |

## Judge cost

| Judge | Calls | Tokens in | Tokens out | Cost USD |
|---|---|---|---|---|
| gpt | 18 | 22560 | 17741 | n/a |

## Rules

A union's golden comment is caught if either run caught it. Its findings are both runs' findings with duplicates merged: findings that match the same golden comment count once, and two findings that match nothing are merged when they come from different runs and name the same file with overlapping lines. Findings without a line are never merged by place. Single runs are not merged. Seconds, tokens and cost of a union are the sums of its runs.
