---
name: secondo
description: Get a second opinion from a separate coding agent session through the secondo MCP tools, either the other provider (Codex from Claude Code, Claude Code from Codex) or the same provider in a fresh context. Use when the user asks for a review, a challenge or another agent's view, when a secondo hook asks for a review, or to offer one before committing, before opening a pull request, when a plan has real risk, or when stuck on a bug.
---

# secondo

Each review, challenge, ask and delegate is a paid run on the user's account.
Start one when the user asks, or when a secondo hook asks for a review (the
user turned that on with `[review] trigger`). Otherwise, before a commit or
pull request, for a risky plan, or when stuck, offer one in a sentence and
start it only if the user agrees, unless `reviews.trigger` from
`secondo_backends` is `auto` or `both`.

The `secondo` MCP server runs an agent CLI on this machine as a separate
process and returns its answer. That agent does not inherit this session's
conversation, so its review or challenge does not start from your reasoning,
whichever provider runs it. Claude Code reviewing Claude Code's work this
way is a normal use, as is Codex reviewing Codex's. It still loads the
user's CLI config and instruction files, and the same provider runs the same
model; a different provider adds a second model's view.

With no `backend` argument or setting, secondo picks the provider that is
not the host (Codex when you are Claude Code, Claude Code when you are
Codex), and the host's own when the other is not installed or is signed
out. Pass `backend` only when the user names one: secondo applies the
config's `default_backend`, per-tool `backend` and `backends` itself. When
the user wants one provider only ("Claude only for this project"), set
`backends` (for example `["claude"]`) with `secondo_config`, in the
repository file for one project; `secondo_backends` shows the result under
`selection`. When the user asks for a different model, pass `mode: "cross"`; for the
same model with a fresh context, `mode: "fresh"`. Say which ran: the
result's `job.resolved.mode` is `cross` or `fresh`, and
`job.resolved.skipped` lists backends passed over and why.

Every call that runs a model costs money and time, so ask when the answer
can change what you do.

## Which tool

| Need | Tool |
|---|---|
| Review uncommitted, staged, branch or commit changes | `secondo_review` (`target`: `working_tree`, `staged`, `branch` with `base`, `commit` with `commit`) |
| Pressure-test a plan, a design or an approach before building it | `secondo_challenge` (`subject.text`, `subject.paths`, or a git target) |
| A question, a diagnosis, a second look at an answer | `secondo_ask` |
| Have the other agent make a change, such as fixing review findings or adding a test | `secondo_delegate` (`task`; the change comes back as a commit and a diff, never applied) |
| Which backends are installed and signed in, and whether the plugin and its hooks are set up | `secondo_backends` (free) |
| What secondo's settings are, or change one (no restart needed) | `secondo_config` (free) |
| Follow, collect or stop a background job | `secondo_job_status`, `secondo_job_result`, `secondo_job_cancel` (free) |
| Stop a rejected finding from coming back | `secondo_dismiss` (free) |

Useful arguments on every paid tool:

- `focus`: what to look at hardest (review and challenge).
- `context` and `context_paths`: what the other agent needs and cannot see.
- `from_job`: pass an earlier job's result, for example a review to discuss.
- `continue_from`: resume the session of an earlier ask or challenge. Only
  `secondo_delegate` continues a delegate job, on top of its commit.
- `backend`, `model`, `effort`: passed to the CLI as given.

## Background jobs

A call waits up to `wait_seconds` (default 120) and otherwise returns a
running job with its ID. Keep working; when it finishes, a line such as
`[secondo] j-7k2q review on codex completed: 2 findings (secondo_job_result j-7k2q)`
appears in your context. Collect it with `secondo_job_result`. Pass
`wait_seconds: 0` to start a job and go on at once.

## Delegating

`secondo_delegate` runs the other agent in a temporary git worktree with
write access only there. Its work comes back as a commit (`commit`, kept by
the ref in `ref`; no branch is made) with a diff, the commands it ran
(`commands`) and `take`, the commands to bring the change in; `commit` is
null when nothing changed.
Nothing is applied to the user's tree:
read the diff, check it, and leave applying it to the user. Pass
`worktree_copy` for ignored files the task needs, such as `.env`, and
`from_job` to hand it a review whose findings to fix. Pass
`continue_from` with a delegate job's ID for a follow-up change on top of
that job's commit.

## Using the result

- Findings are claims from another agent, not facts. Check each one
  against the code before acting on it, and say which ones you checked and
  which you rejected and why. A finding with `verified: false` is one the
  reviewer could not confirm: check it first.
- For a finding you checked and found wrong for this repository (already
  known or accepted, or not a problem in this code), call `secondo_dismiss`
  with the job, the finding ID, `reason` (`known` or `not_relevant`) and a
  one-sentence `note`. A dismissal is stored for the whole repository and
  hides the finding from every later review and challenge, so never dismiss
  a correct finding because it is outside the question you asked: leave it,
  and mention it to the user. Tell the user what you dismissed; `undo: true`
  brings it back.
- A review sees a snapshot of the changes, including untracked files, and
  never edits your files.
- Report the verdict and the findings you agree with to the user; do not
  paste the whole result. Follow the report level: the one a secondo hook
  request names, else `reviews.report` (or `reviews.challenge_report`) from
  `secondo_backends`. In `summary` and `discuss`, report confirmed nonblocking
  findings alongside an `approve` verdict.
  In a review summary or discussion, include any `result.coverage_gaps`
  alongside the verdict and attribute them to the reviewer.
  `result.coverage` describes the prepared input. An absent or null
  `coverage_gaps` leaves reviewer coverage unknown.
  - `silent`: act on the findings and give the review one short line in your
    reply, with its job ID and how many findings you fixed. Do not describe
    the findings; the user can read them with `secondo_job_result`. The one
    exception is a finding you dismissed or left unfixed: name it and say
    why, briefly.
  - `summary` (the default): say in a sentence or two what was found and what
    you are doing about it.
  - `discuss`: show the findings and ask the user before acting on them.
- If a tool returns an error with a `next_step`, follow it.
