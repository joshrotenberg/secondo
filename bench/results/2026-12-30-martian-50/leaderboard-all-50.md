# Leaderboard

Judges: gpt (gpt-5.2), claude (claude-cli:default). Judge mode: batch (prompt version martian-batch-1).
Match rule: both. A finding matches a golden comment only when every judge says so.
Cases listed: 50. n is the number of cases scored for a setup: cases that are present and ok in every run the setup needs. Setups with different n are not directly comparable.
Intervals are 95% bootstrap intervals over cases (1000 resamples, seed 20261229).
Unmatched findings are not called false: some are real problems the golden list does not have.

| Setup | n | Failed | Golden caught | Recall | Findings | Matched | Precision | F1 | Unmatched | Mean s | Tokens in / out / cached | Cost USD |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| Claude alone (`claude`) | 50 | 0 | 112 of 173 | 64.7% (57 to 73) | 225 | 102 | 45.3% (39 to 52) | 53.3% (46 to 60) | 123 | 59.8 | 9185489 / 302777 / 7148899 | 46.12 |

## Recall by severity of the golden comment

| Setup | Critical | High | Medium | Low |
|---|---|---|---|---|
| Claude alone | 8 of 12 (66.7%) | 46 of 54 (85.2%) | 45 of 61 (73.8%) | 13 of 46 (28.3%) |

## By match rule

Recall / precision / F1 under each rule. Martian's precision is golden caught / (golden caught + unmatched findings); F1 (Martian) uses it.

| Setup | both | either | gpt | claude | F1 (Martian), both |
|---|---|---|---|---|---|
| Claude alone | 64.7% / 45.3% / 53.3% | 68.8% / 48.0% / 56.5% | 67.1% / 47.6% / 55.6% | 66.5% / 45.8% / 54.2% | 54.9% |

## Judge agreement

912 pairs of one golden comment and one finding were judged by both judges. They agree on 99.1% (Cohen's kappa 0.96): both yes 113, both no 791, only gpt yes 5, only claude yes 3.

## Judge cost

| Judge | Calls | Tokens in | Tokens out | Cost USD |
|---|---|---|---|---|
| claude | 80 | 258226 | 116969 | 8.81 |
| gpt | 100 | 135634 | 122566 | n/a |

## Rules

A union's golden comment is caught if either run caught it. Its findings are both runs' findings with duplicates merged: findings that match the same golden comment count once, and two findings that match nothing are merged when they come from different runs and name the same file with overlapping lines. Findings without a line are never merged by place. Single runs are not merged. Seconds, tokens and cost of a union are the sums of its runs.
