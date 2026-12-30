# Leaderboard

Judges: gpt (gpt-5.2). Judge mode: batch (prompt version martian-batch-1).
Match rule: gpt.
Cases listed: 20. n is the number of cases scored for a setup: cases that are present and ok in every run the setup needs. Setups with different n are not directly comparable.
Intervals are 95% bootstrap intervals over cases (1000 resamples, seed 20261229).
Unmatched findings are not called false: some are real problems the golden list does not have.

| Setup | n | Failed | Golden caught | Recall | Findings | Matched | Precision | F1 | Unmatched | Mean s | Tokens in / out / cached | Cost USD |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| Claude alone (`claude`) | 20 | 0 | 53 of 84 | 63.1% (51 to 76) | 100 | 48 | 48.0% (39 to 57) | 54.5% (45 to 65) | 52 | 61.2 | 3536869 / 123150 / 2749224 | 18.08 |
| claude@p1-v05 | 20 | 0 | 57 of 84 | 67.9% (55 to 80) | 129 | 57 | 44.2% (37 to 52) | 53.5% (45 to 62) | 72 | 72.3 | 3722093 / 149132 / 2805673 | 21.19 |
| claude2 | 20 | 0 | 53 of 84 | 63.1% (51 to 74) | 98 | 45 | 45.9% (36 to 55) | 53.2% (43 to 62) | 53 | 58.4 | 3257020 / 118427 / 2498835 | 17.37 |
| Same model twice (Claude) (`claude+claude2`) | 20 | 0 | 57 of 84 | 67.9% (56 to 78) | 110 | 48 | 43.6% (36 to 52) | 53.1% (44 to 61) | 62 | 119.6 | 6793889 / 241577 / 5248059 | 35.44 |
| Cross-model (`claude+codex`) | 20 | 0 | 58 of 84 | 69.0% (59 to 80) | 121 | 52 | 43.0% (37 to 49) | 53.0% (46 to 60) | 69 | 113.8 | 5773816 / 146768 / 4469379 | 18.08 (20 of 40 runs) |
| claude@p1 | 20 | 0 | 65 of 84 | 77.4% (68 to 86) | 163 | 65 | 39.9% (34 to 47) | 52.6% (45 to 59) | 98 | 72.3 | 3722093 / 149132 / 2805673 | 21.19 |
| claude@p3 | 20 | 0 | 66 of 84 | 78.6% (70 to 88) | 179 | 68 | 38.0% (31 to 45) | 51.2% (44 to 59) | 111 | 73.9 | 3858346 / 153872 / 2965974 | 21.02 |
| claude@p2 | 20 | 0 | 46 of 84 | 54.8% (42 to 68) | 91 | 43 | 47.3% (38 to 58) | 50.7% (41 to 61) | 48 | 62.5 | 3702027 / 126049 / 2842421 | 19.36 |
| Codex alone (`codex`) | 20 | 0 | 41 of 84 | 48.8% (36 to 62) | 82 | 38 | 46.3% (38 to 55) | 47.5% (37 to 57) | 44 | 52.6 | 2236947 / 23618 / 1720155 | n/a |
| Codex native review (`codex-native`) | 20 | 0 | 32 of 84 | 38.1% (26 to 52) | 64 | 30 | 46.9% (35 to 58) | 42.0% (30 to 54) | 34 | 46.3 | 0 / 0 / 0 | n/a |
| codex@p1 | 20 | 0 | 60 of 84 | 71.4% (61 to 82) | 214 | 62 | 29.0% (23 to 36) | 41.2% (34 to 49) | 152 | 66.1 | 3488761 / 43052 / 2799872 | n/a |

## Recall by severity of the golden comment

| Setup | Critical | High | Medium | Low |
|---|---|---|---|---|
| Claude alone | 2 of 4 (50.0%) | 26 of 33 (78.8%) | 20 of 28 (71.4%) | 5 of 19 (26.3%) |
| claude@p1-v05 | 2 of 4 (50.0%) | 26 of 33 (78.8%) | 22 of 28 (78.6%) | 7 of 19 (36.8%) |
| claude2 | 3 of 4 (75.0%) | 26 of 33 (78.8%) | 20 of 28 (71.4%) | 4 of 19 (21.1%) |
| Same model twice (Claude) | 3 of 4 (75.0%) | 27 of 33 (81.8%) | 21 of 28 (75.0%) | 6 of 19 (31.6%) |
| Cross-model | 2 of 4 (50.0%) | 28 of 33 (84.8%) | 21 of 28 (75.0%) | 7 of 19 (36.8%) |
| claude@p1 | 3 of 4 (75.0%) | 26 of 33 (78.8%) | 23 of 28 (82.1%) | 13 of 19 (68.4%) |
| claude@p3 | 2 of 4 (50.0%) | 27 of 33 (81.8%) | 23 of 28 (82.1%) | 14 of 19 (73.7%) |
| claude@p2 | 1 of 4 (25.0%) | 21 of 33 (63.6%) | 19 of 28 (67.9%) | 5 of 19 (26.3%) |
| Codex alone | 1 of 4 (25.0%) | 23 of 33 (69.7%) | 13 of 28 (46.4%) | 4 of 19 (21.1%) |
| Codex native review | 1 of 4 (25.0%) | 20 of 33 (60.6%) | 8 of 28 (28.6%) | 3 of 19 (15.8%) |
| codex@p1 | 1 of 4 (25.0%) | 25 of 33 (75.8%) | 21 of 28 (75.0%) | 13 of 19 (68.4%) |

## By match rule

Recall / precision / F1 under each rule. Martian's precision is golden caught / (golden caught + unmatched findings); F1 (Martian) uses it.

| Setup | gpt | F1 (Martian), gpt |
|---|---|---|
| Claude alone | 63.1% / 48.0% / 54.5% | 56.1% |
| claude@p1-v05 | 67.9% / 44.2% / 53.5% | 53.5% |
| claude2 | 63.1% / 45.9% / 53.2% | 55.8% |
| Same model twice (Claude) | 67.9% / 43.6% / 53.1% | 56.2% |
| Cross-model | 69.0% / 43.0% / 53.0% | 55.0% |
| claude@p1 | 77.4% / 39.9% / 52.6% | 52.6% |
| claude@p3 | 78.6% / 38.0% / 51.2% | 50.6% |
| claude@p2 | 54.8% / 47.3% / 50.7% | 51.7% |
| Codex alone | 48.8% / 46.3% / 47.5% | 48.5% |
| Codex native review | 38.1% / 46.9% / 42.0% | 42.7% |
| codex@p1 | 71.4% / 29.0% / 41.2% | 40.5% |

## Judge cost

| Judge | Calls | Tokens in | Tokens out | Cost USD |
|---|---|---|---|---|
| claude | 80 | 230192 | 122266 | 8.57 |
| gpt | 159 | 200486 | 242954 | n/a |

## Rules

A union's golden comment is caught if either run caught it. Its findings are both runs' findings with duplicates merged: findings that match the same golden comment count once, and two findings that match nothing are merged when they come from different runs and name the same file with overlapping lines. Findings without a line are never merged by place. Single runs are not merged. Seconds, tokens and cost of a union are the sums of its runs.
