# 18 cases from secondo's own history, 2026-12-30

`secondo_review` at secondo 0.4.2 (`d750b7a`), Claude as reviewer
(`claude-fable-5-2`), current prompt, on 18 cases of `cases/secondo.jsonl`
(`case-ids.txt`). The run was capped by cost and stopped after 18 of the 30
cases chosen. Judge: `gpt-5.2` alone.

Each case is a commit on `main` that introduced one or more bugs that a
later `fix` commit repaired. All commits are dated after 2026-12-18, later
than the reviewer model's training data.

| Golden caught | Findings | Precision | F1 |
|---|---|---|---|
| 18 of 59 (30.5%, 17 to 51) | 72 | 23.6% | 26.6% (14 to 42) |

By severity: High 2 of 6, Medium 12 of 38, Low 4 of 15.

## How to read it

This set is harder than the Martian set and its golden list is rougher, so
the two scores are not comparable.

- These are bugs that reached `main`. 6 of the 18 introducing pull
  requests record a secondo review before merge, so part of what a review
  catches had already been fixed before the commit existed.
- 27 of the 59 golden comments were found by an integration pass and 11 by
  field feedback, which is running the code, not reading it.
- The introducing commit is chosen by blame, which is not proof, and the
  golden comment is the fix issue's title and first paragraph, often
  worded as the fix and not as the fault. Both lower the match rate.
- 18 cases is a small sample.
