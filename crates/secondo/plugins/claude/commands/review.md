---
description: Ask another agent to review the current changes
argument-hint: "[staged | branch <base> | commit <sha>] [focus]"
---

Call the `secondo_review` MCP tool to review the changes.

Arguments: $ARGUMENTS

- No arguments: review the working tree (`target: working_tree`).
- `staged`, `branch <base>` or `commit <sha>`: set `target` and `base` or `commit` to match.
- Any other words: pass them as `focus`.

When the result comes back, check each finding against the code before you
report it, starting with any marked `verified: false`, which the reviewer
could not confirm. Include confirmed nonblocking findings even when the
verdict is `approve` in `summary` and `discuss` reports. In those reports,
include any `result.coverage_gaps` alongside the verdict and attribute them
to the reviewer. `result.coverage` describes the prepared input. Use the level
`reviews.report` from `secondo_backends` (`summary` when you cannot tell):
- `silent`: fix the findings you confirmed and give only the last line below.
- `summary`: the verdict, and in a sentence or two the findings you confirmed,
  the ones you rejected and what you are doing about them.
- `discuss`: the verdict, the findings you confirmed and the ones you rejected
  and why, then ask before acting on them. End with one line giving the backend and
whether it was a different model or a fresh context (`job.backend` and
`job.resolved.mode`, plus any `job.resolved.skipped` with its reason), the
model (`job.resolved.model`, or "the CLI's default model" when it is absent) and
the tokens (`usage.input_tokens` and `usage.output_tokens`, or "not
reported" when both are zero).

For a finding you checked and found wrong for this repository (already
known or accepted, or not a problem in this code), call `secondo_dismiss`
with the job ID, the finding ID, `reason` and a short `note`, and say so,
so later reviews do not raise it again. A dismissal hides the finding from
every later review of the repository: never dismiss a correct finding
because it is off-topic. Findings under
`result.dismissed` matched an earlier dismissal; mention how many.
