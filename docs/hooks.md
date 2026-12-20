# Hooks

`secondo hook --host claude|codex` handles host hook events. The host
plugins register it.

- **Session** (`SessionStart`, `SessionEnd`) records the session. After
  compaction or a resume it lists jobs that are still running.
- **Inbox** (`UserPromptSubmit`, `PostToolUse`) adds one line to the agent's
  context for each background job that finished since the agent last
  looked, for example
  `[secondo] j-7k2q review on codex completed: 2 findings (secondo_job_result j-7k2q)`.
  A result the agent already got from a tool is not announced.

A hook finds its server through the host process: both are children of it.
On Linux and Windows the hook also checks the host's start time, so a new
process that reuses the PID of an old host does not get its announcements.
A server that the host restarts cleanly (a reconnect or plugin reload) keeps
its record, so its finished jobs, including jobs cancelled at shutdown, are
still announced to the same host. Without a host start time (macOS) that
holds for 10 minutes after the stop.
When Codex sends its session ID with a tool call, the job records it as
`host_session`.
Hooks never start a model process, never write the host's env file, exit 0
on any error and print nothing when there is nothing to say. They do nothing
when `SECONDO_DEPTH` is 1 or more or `SECONDO_DISABLE=1`. Turn one off in
config with `[hooks] session = false` or `inbox = false`.

- **Stop review gate** (Claude Code, off by default). With
  `[hooks] stop_review = true` in the user config file, when Claude Code ends a turn that left
  uncommitted changes, the Stop hook blocks the stop once and asks the agent
  to call `secondo_review` and deal with the findings. The hook only returns
  that request; the review runs through the MCP server. It never blocks a stop
  that is already the result of a block (`stop_hook_active`), skips the stop
  while a secondo review for that host is running, fires at most once per
  `stop_review_interval_seconds` (default 600) per session, and does not fire
  again for the same uncommitted changes. It compares with the working tree
  the session started with, so uncommitted changes made before the session
  do not count until the session changes the tree. With `stop_review = "note"` the
  stop is not blocked: the next prompt in that session gets one line
  suggesting `secondo_review`, under the same rules, even with the inbox
  hook off. The Codex plugin does not register it.
