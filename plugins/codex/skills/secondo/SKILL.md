---
name: secondo
description: Get a second opinion from another coding agent (Codex from Claude Code, Claude Code from Codex) through the secondo MCP tools. Use before committing or opening a pull request, when a plan or design has real risk, when stuck on a bug, or when the user asks for a review, a challenge or another agent's view.
---

# secondo

The `secondo` MCP server runs another agent CLI on this machine and returns
its answer. By default the other agent is the one that is not the host:
Codex when you are Claude Code, Claude Code when you are Codex. The same
provider is fine too: the backend is a fresh process without this
session's context. Pass `backend` only when the user names one: secondo
applies the config's `default_backend` and per-tool `backend` itself.
Every call
that runs a model costs money and time, so ask when the answer can change
what you do.

## Which tool

| Need | Tool |
|---|---|
| Review uncommitted, staged, branch or commit changes | `secondo_review` (`target`: `working_tree`, `staged`, `branch` with `base`, `commit` with `commit`) |
| Pressure-test a plan, a design or an approach before building it | `secondo_challenge` (`subject.text`, `subject.paths`, or a git target) |
| A question, a diagnosis, a second look at an answer | `secondo_ask` |
| Have the other agent make a change, such as fixing review findings or adding a test | `secondo_delegate` (`task`; the change comes back as a branch and a diff, never applied) |
| Which backends are installed and signed in, and whether the plugin and its hooks are set up | `secondo_backends` (free) |
| What secondo's settings are, or change one (no restart needed) | `secondo_config` (free) |
| Follow, collect or stop a background job | `secondo_job_status`, `secondo_job_result`, `secondo_job_cancel` (free) |

Useful arguments on every paid tool:

- `focus`: what to look at hardest (review and challenge).
- `context` and `context_paths`: what the other agent needs and cannot see.
- `from_job`: pass an earlier job's result, for example a review to discuss.
- `continue_from`: resume the session of an earlier ask or challenge. Only
  `secondo_delegate` continues a delegate job, on top of its branch.
- `backend`, `model`, `effort`: passed to the CLI as given.

## Background jobs

A call waits up to `wait_seconds` (default 120) and otherwise returns a
running job with its ID. Keep working; when it finishes, a line such as
`[secondo] j-7k2q review on codex completed: 2 findings (secondo_job_result j-7k2q)`
appears in your context. Collect it with `secondo_job_result`. Pass
`wait_seconds: 0` to start a job and go on at once.

## Delegating

`secondo_delegate` runs the other agent in a temporary git worktree with
write access only there. Its work comes back on the branch
`secondo/<job-id>` with a diff, the commands it ran (`commands`) and `take`,
the commands to bring the change in; `branch` is null when nothing changed.
Nothing is applied to the user's tree:
read the diff, check it, and leave applying it to the user. Pass
`worktree_copy` for ignored files the task needs, such as `.env`, and
`from_job` to hand it a review whose findings to fix.

## Using the result

- Findings are claims from another model, not facts. Check each one
  against the code before acting on it, and say which ones you checked and
  which you rejected and why.
- A review sees a snapshot of the changes, including untracked files, and
  never edits your files.
- Report the verdict and the findings you agree with to the user; do not
  paste the whole result.
- If a tool returns an error with a `next_step`, follow it.
