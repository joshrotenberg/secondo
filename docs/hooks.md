# Hooks

`secondo hook --host claude|codex` handles host hook events. The host
plugins register it.

- **Session** (`SessionStart`, `SessionEnd`) records the session. After
  compaction or a resume it lists jobs that are still running.
- **Plugin check** (`SessionStart`, except after compaction). When the
  plugin files the host loaded do not match the `secondo` binary, for
  example after an upgrade of the binary alone, you see one line with the
  fix, such as `secondo plugin install --host claude`, and the agent is told
  to offer to run it and to run nothing without your yes. It runs whatever
  the `[hooks]` settings say, and needs no state directory.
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
  It does not ask for a review of a tree that was already reviewed in the
  session; see "Reviews already done" below.

## Review triggers

`[review] trigger` (user file only) says when reviews start:

- `manual` (the default): only when the user asks, with `/secondo:review` or
  a request.
- `auto` or `both`: the hooks ask the agent for a review at three points.
  The user can still ask at any time.
  - **The end of a turn.** The stop gate is on, as `stop_review = true` is.
    `[hooks] stop_review`, when set, wins.
  - **A commit.** A `Bash` tool call that runs `git commit` adds a request
    to review that commit (`target commit`) to the agent's context when it
    prints HEAD's short ID, as `git commit` does, or, for `git commit -q`,
    when HEAD moved during the call to a commit `git commit` made. The
    `PreToolUse` hook records HEAD before each such call; a plugin installed
    before it was added counts only commits that print their ID. The turn is
    not blocked. Leading `NAME=value` words and `env`, `command`, `exec`,
    `time`, `nice` or `rtk` in front of `git` are skipped. `git -C <dir>
    commit`, `env -C <dir>` and a `GIT_DIR` or `GIT_WORK_TREE` prefix
    (another checkout) are not counted, nor is `env -S`.
  - **A new pull request.** A `Bash` tool call that runs `gh pr create` and
    prints the pull request's URL asks for a review of the branch against
    `origin/<base>`: `--base`, else the branch's `gh-merge-base` setting
    (as `gh` uses it), else `origin/HEAD`. `--web`, `--head`, `--repo` and a
    `GH_REPO` prefix are not counted, since the branch may not be this one.

  A command that commits and opens a pull request is weighed for each. Words
  inside quotes (a commit message, a pull request body) and heredoc bodies
  are not read as commands or options.

Each automatic request needs at least `[review] auto_min_lines` changed lines
(default 20). For the stop gate that counts the uncommitted changes against
HEAD. Untracked binary files add zero lines. Untracked text files up to 1 MiB
count in full, and larger text files count as 1,000 lines. With a positive
threshold, Stop deduplicates edits to skipped regular binaries using their
paths, staging state and file mode. A zero threshold considers their contents
as well. A file is a skipped binary when the file in the working tree is
binary by Git's rules, including a renamed or copied one. A binary in HEAD
that was rewritten as text is treated as text, and a symlink replaced by a
binary file is a skipped binary. A tree whose contents and file modes have
not changed asks for nothing, also after the threshold or Git's binary
settings change. For a commit the threshold counts the commit. For a pull request it
counts the branch since its merge base with that base.

Commits and pull requests each keep their own record, apart from the stop
gate's, so a commit review does not hold back the pull request's. Each has
the stop gate's limits:
- at most one request per `stop_review_interval_seconds`;
- none while a review for that host is running;
- one request per commit (or per head and base for a pull request).

### Reviews already done

No hook asks for a review whose result the session already has. When a
`secondo_review` or `secondo_job_result` call returns a completed review,
the `PostToolUse` hook records for that session what the review covered,
read from secondo's own record of the job:

- for `working_tree`, the repository, HEAD, what is staged, and the paths,
  types, modes and bytes of the changed files, by the code the stop gate
  uses. It is recorded only when the tree is the same before and after the
  review's snapshot is taken and the snapshot holds exactly that tree: the
  same base, the same changed paths, and for each the same type, mode and
  bytes;
- for `commit`, the commit;
- for `branch`, HEAD and its merge base with the base.

The stop gate then skips a tree in that state, the commit trigger skips that
commit, and the pull request trigger skips that head and merge base. When
in doubt nothing is recorded, which costs one more request. Nothing else is
skipped:

- a review that failed, was cancelled, timed out or returned no findings
  list covers nothing;
- neither does a partial one: a diff cut at `max_diff_bytes`, a file left
  out of the diff (binary, symlink, submodule), a reviewer that reports
  `coverage_gaps`, a review given a `focus`, or one of staged changes alone;
- a working tree read in part or out of the ordinary is never recorded: a
  repository with no commit yet, a merge conflict, a submodule, a changed
  path that is a symbolic link or anything but a regular file, a file that
  cannot be read, an unstaged case-only rename, or a path that is not
  valid UTF-8;
- nor is one that git may convert when it stages it: `core.autocrlf` set
  to anything but `false` (the default of Git for Windows is `true`), or a
  changed path with a `text`, `eol`, `filter`, `ident` or
  `working-tree-encoding` attribute. The same files can then stand for
  another diff;
- an edit made while the review ran, or after it, is another tree, and so
  is the same tree after HEAD moved, a file mode changed or the index
  changed;
- another session, and the same session after `/clear`, is asked as before;
- a working-tree review does not stand for the commit made from it, and a
  commit review does not stand for the pull request.

A record is kept for 30 days. The `PostToolUse` hook reads a result only for
those tools, and only when the stop gate, `trigger = "auto"` or the inbox
hook is on.

The commit and pull request triggers read Claude Code's `PreToolUse` and
`PostToolUseFailure` (both for `Bash` only) and `PostToolUse` events. A call
that commits and then fails, such as `git commit -q && git push` with the
push refused, still asks for a review of the commit. Codex support waits on a check that its TUI shows a hook's
`systemMessage` (#390). Each request can start a paid review.

## What the user sees

Hooks also print a line for the user, through the host's `systemMessage`:

- when a hook asks for a review:
  `secondo: asking for a review of 34 changed lines`;
- when a review or challenge finishes, whether announced by the inbox or
  returned by a tool call (`secondo_review`, `secondo_challenge` or
  `secondo_job_result`):
  `secondo: j-7k2q review on codex (cross) completed: 2 findings`.

So the user knows secondo is in the loop even when `report = "silent"`.

`[review] report` and `[challenge] report` set how much the agent says about
findings. Each request a hook makes is worded for the level, and
`secondo_backends` reports it under `reviews`. The skill follows it:

- `silent`: act on the findings and give the review one short line, with its
  job ID and how many findings were fixed. This is a request to the agent,
  and a smaller model may still describe the findings (#431). It does not
  ask for no mention at all: some models take that as being asked to hide
  the review, and decline it (#425);
- `summary` (the default): a sentence or two on what was found and what the
  agent does about it;
- `discuss`: show the findings and ask before acting.

## Status line

`secondo statusline` prints one line about the newest review or challenge in
the current repository, for example
`secondo: review on codex (cross): 2 findings, 5m ago`, or nothing. It reads
Claude Code's status line JSON from stdin, never starts a model, and exits 0.
To show it, set Claude Code's `statusLine` to
`{"type": "command", "command": "secondo statusline"}`. If you already have a
status line script, add the output of `secondo statusline` to it. Codex's
status line takes only built-in items, so there is no Codex segment yet.
