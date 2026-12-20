---
description: Ask another agent to make a change in a temporary worktree
argument-hint: "<task> [from j-<id>] [continue j-<id>]"
---

Call the `secondo_delegate` MCP tool with the task.

Arguments: $ARGUMENTS

- Pass the words as `task`. If they end with `from j-<id>` (a secondo job
  ID), pass that ID as `from_job` and leave it out of `task`, so the agent
  sees that job's result (such as a review whose findings to fix).
- If they end with `continue j-<id>` (an earlier delegate job), pass that ID
  as `continue_from` and leave it out of `task`. The agent resumes that
  job's session and the change builds on its branch. Both may be given, in
  either order.
- No arguments: ask the user what to delegate, and stop.

The change comes back on a branch and as a diff; nothing is applied to the
working tree. When the result comes back:

- Read the diff (`diff` names the resource) and check it before you
  describe it. Say what changed, which commands ran (`commands`) and
  whether any failed.
- If `branch` is null, nothing was changed (or collecting failed: see
  `warnings`). Report the agent's answer and any warnings instead.
- Do not apply it yourself. Show the user the `take` commands and let them
  decide.
- If the job is still running, say so and collect it later with
  `secondo_job_result`.
- Say that a follow-up change can build on this one with
  `/secondo:delegate <task> continue <job id>`.
