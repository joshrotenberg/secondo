# Notice for `martian.jsonl`

`martian.jsonl` is derived from the offline set of Martian's Code Review
Bench:

- Repository: https://github.com/withmartian/code-review-benchmark
- Files used: `offline/golden_comments/sentry.json`, `grafana.json`,
  `cal_dot_com.json`, `discourse.json`, `keycloak.json` and
  `offline/results/benchmark_data.json`
- Read at commit `2fe7cc4fb993801774b1d39ab7066be6105692b7` (2026-12-23)
- Licence: MIT, Copyright (c) 2025 Martian (withmartian.com). The full text
  is the `LICENSE` file of that repository.

The MIT licence requires that its copyright notice and permission notice
are included in copies or substantial portions of the work. The copyright
line is above. The permission notice is the standard MIT text
(https://opensource.org/license/mit) as in Martian's `LICENSE` file.

## What was taken

From each of the 50 entries: `pr_title` (as `title`), `url` (as `pr_url`),
`original_url`, `az_comment`, and the golden comments with their `comment`,
`severity` and `category`, unchanged and in the original order.

## What was added

- `id`, and an id `g1..gn` for each golden comment.
- `repo`, `base_sha`, `head_sha`: where the change can be fetched and the
  two commits whose diff is the change. `resolved_by` says how they were
  found for that case.
- `cache_key` on cases whose `repo` is not the upstream repository, so
  `prepare.py` keeps their objects in the upstream's cache repository.
- `diff_bytes` and `files_changed`: size in bytes of
  `git diff --full-index base_sha head_sha` and the number of files it
  touches.

## The code under review

The case list holds no source code. `prepare.py` fetches the two commits of
a case from GitHub when the case is prepared. The commits belong to their
projects and keep their licences:

| project | repository | licence |
|---|---|---|
| Sentry | https://github.com/getsentry/sentry | FSL-1.1-Apache-2.0 |
| Grafana | https://github.com/grafana/grafana | AGPL-3.0 |
| Cal.com | https://github.com/calcom/cal.com | AGPL-3.0, with a commercial licence for `/ee` |
| Discourse | https://github.com/discourse/discourse | GPL-2.0 |
| Keycloak | https://github.com/keycloak/keycloak | Apache-2.0 |

Prepared repositories are build output. Do not commit them.

Five cases are pull requests that exist only in a fork made for an earlier
benchmark (`ai-code-review-evaluation/sentry-greptile` and
`ai-code-review-evaluation/keycloak-greptile`). That organisation does not
answer git requests without credentials. Their commits are fetched from
Martian's public copies of those pull requests in the
`code-review-benchmark` GitHub organisation, named in each case's `repo`.
