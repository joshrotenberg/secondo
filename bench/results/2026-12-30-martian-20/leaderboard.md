# Leaderboard

Judges: gpt (gpt-5.2), claude (claude-cli:default). Judge mode: batch (prompt version martian-batch-1).
Match rule: both. A finding matches a golden comment only when every judge says so.
Cases listed: 20. n is the number of cases scored for a setup: cases that are present and ok in every run the setup needs. Setups with different n are not directly comparable.
Intervals are 95% bootstrap intervals over cases (1000 resamples, seed 20261229).
Unmatched findings are not called false: some are real problems the golden list does not have.

| Setup | n | Failed | Golden caught | Recall | Findings | Matched | Precision | F1 | Unmatched | Mean s | Tokens in / out / cached | Cost USD |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| Claude alone (`claude`) | 20 | 0 | 50 of 84 | 59.5% (46 to 74) | 100 | 44 | 44.0% (34 to 54) | 50.6% (39 to 61) | 56 | 61.2 | 3536869 / 123150 / 2749224 | 18.08 |
| claude2 | 20 | 0 | 50 of 84 | 59.5% (45 to 72) | 98 | 43 | 43.9% (34 to 54) | 50.5% (39 to 60) | 55 | 58.4 | 3257020 / 118427 / 2498835 | 17.37 |
| Same model twice (Claude) (`claude+claude2`) | 20 | 0 | 53 of 84 | 63.1% (49 to 75) | 109 | 45 | 41.3% (33 to 50) | 49.9% (40 to 59) | 64 | 119.6 | 6793889 / 241577 / 5248059 | 35.44 |
| Cross-model (`claude+codex`) | 20 | 0 | 54 of 84 | 64.3% (52 to 77) | 124 | 48 | 38.7% (30 to 47) | 48.3% (39 to 57) | 76 | 113.8 | 5773816 / 146768 / 4469379 | 18.08 (20 of 40 runs) |
| Codex alone (`codex`) | 20 | 0 | 38 of 84 | 45.2% (32 to 59) | 82 | 35 | 42.7% (32 to 53) | 43.9% (32 to 55) | 47 | 52.6 | 2236947 / 23618 / 1720155 | n/a |
| Codex native review (`codex-native`) | 20 | 0 | 30 of 84 | 35.7% (23 to 49) | 64 | 29 | 45.3% (33 to 58) | 39.9% (27 to 52) | 35 | 46.3 | 0 / 0 / 0 | n/a |

## Recall by severity of the golden comment

| Setup | Critical | High | Medium | Low |
|---|---|---|---|---|
| Claude alone | 2 of 4 (50.0%) | 25 of 33 (75.8%) | 20 of 28 (71.4%) | 3 of 19 (15.8%) |
| claude2 | 3 of 4 (75.0%) | 25 of 33 (75.8%) | 19 of 28 (67.9%) | 3 of 19 (15.8%) |
| Same model twice (Claude) | 3 of 4 (75.0%) | 26 of 33 (78.8%) | 20 of 28 (71.4%) | 4 of 19 (21.1%) |
| Cross-model | 2 of 4 (50.0%) | 27 of 33 (81.8%) | 20 of 28 (71.4%) | 5 of 19 (26.3%) |
| Codex alone | 1 of 4 (25.0%) | 22 of 33 (66.7%) | 11 of 28 (39.3%) | 4 of 19 (21.1%) |
| Codex native review | 1 of 4 (25.0%) | 18 of 33 (54.5%) | 8 of 28 (28.6%) | 3 of 19 (15.8%) |

## By match rule

Recall / precision / F1 under each rule. Martian's precision is golden caught / (golden caught + unmatched findings); F1 (Martian) uses it.

| Setup | both | either | gpt | claude | F1 (Martian), both |
|---|---|---|---|---|---|
| Claude alone | 59.5% / 44.0% / 50.6% | 63.1% / 48.0% / 54.5% | 63.1% / 48.0% / 54.5% | 59.5% / 44.0% / 50.6% | 52.6% |
| claude2 | 59.5% / 43.9% / 50.5% | 64.3% / 46.9% / 54.3% | 63.1% / 45.9% / 53.2% | 61.9% / 44.9% / 52.0% | 52.9% |
| Same model twice (Claude) | 63.1% / 41.3% / 49.9% | 67.9% / 43.6% / 53.1% | 67.9% / 43.6% / 53.1% | 64.3% / 41.8% / 50.7% | 52.7% |
| Cross-model | 64.3% / 38.7% / 48.3% | 69.0% / 43.0% / 53.0% | 69.0% / 43.0% / 53.0% | 64.3% / 38.7% / 48.3% | 50.5% |
| Codex alone | 45.2% / 42.7% / 43.9% | 48.8% / 46.3% / 47.5% | 48.8% / 46.3% / 47.5% | 45.2% / 42.7% / 43.9% | 45.0% |
| Codex native review | 35.7% / 45.3% / 39.9% | 38.1% / 46.9% / 42.0% | 38.1% / 46.9% / 42.0% | 35.7% / 45.3% / 39.9% | 40.3% |

## Judge agreement

1691 pairs of one golden comment and one finding were judged by both judges. They agree on 99.2% (Cohen's kappa 0.96): both yes 168, both no 1509, only gpt yes 12, only claude yes 2.

## Judge cost

| Judge | Calls | Tokens in | Tokens out | Cost USD |
|---|---|---|---|---|
| claude | 80 | 230192 | 122266 | 8.57 |
| gpt | 80 | 84198 | 88546 | n/a |

## Rules

A union's golden comment is caught if either run caught it. Its findings are both runs' findings with duplicates merged: findings that match the same golden comment count once, and two findings that match nothing are merged when they come from different runs and name the same file with overlapping lines. Findings without a line are never merged by place. Single runs are not merged. Seconds, tokens and cost of a union are the sums of its runs.
