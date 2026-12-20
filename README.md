# secondo

[![crates.io](https://img.shields.io/crates/v/secondo.svg)](https://crates.io/crates/secondo)
[![CI](https://github.com/joshrotenberg/secondo/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/joshrotenberg/secondo/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/crates/l/secondo.svg)](#license)
[![MSRV 1.90](https://img.shields.io/badge/MSRV-1.90-blue.svg)](Cargo.toml)
[![GitHub release](https://img.shields.io/github/v/release/joshrotenberg/secondo)](https://github.com/joshrotenberg/secondo/releases)

Ask another coding agent to review your changes, challenge a plan, or take on
a task, from Claude Code, Codex or any MCP client.

secondo runs as an MCP server. It drives the Claude Code and Codex CLIs you
already have installed and signed in to, in either direction: Codex can review
Claude's work, Claude can review Codex's, or either can review itself in a
fresh context.

- The tools are MCP, so they work the same in Claude Code, Codex and any
  other MCP client.
- Every review returns the same findings schema from every backend, with a
  list of what was read and what was skipped.
- Write-enabled work runs in a temporary git worktree and comes back as a
  diff and a branch. Nothing is applied to your tree.
- Every agent process belongs to a job and is killed with it.
- One binary for macOS, Linux and Windows. No Node or Python.

`secondo_delegate` is experimental in 0.1: its arguments and result may
change in a 0.1.x release.

Contents: [Install](#install), [Usage](#usage), [Delegate](#delegate),
[Hooks](#hooks), [Configuration](#configuration),
[Development](#development), [Feedback](#feedback).

## Install

secondo must be on your `PATH`. Each release has binaries for macOS (Apple
silicon and Intel), Linux (x86_64 and arm64) and Windows (x86_64) on the
[releases page](https://github.com/joshrotenberg/secondo/releases), with
installers that put `secondo` in `$CARGO_HOME/bin` (`~/.cargo/bin`):

```bash
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/joshrotenberg/secondo/releases/latest/download/secondo-installer.sh | sh
```

```powershell
powershell -ExecutionPolicy Bypass -c "irm https://github.com/joshrotenberg/secondo/releases/latest/download/secondo-installer.ps1 | iex"
```

Or from crates.io, or from source:

```bash
cargo install secondo
cargo install --git https://github.com/joshrotenberg/secondo secondo
```

Then check the setup:

```bash
secondo doctor
```

`secondo doctor` reports which backend CLIs are installed, their versions and
whether they are signed in, then checks the config files, the state directory
and the host plugins. It runs only each CLI's `--version` and status command,
never a model. The report starts like this:

```text
claude: 2.1.353 (tested), signed in (claude.ai)
  path: /Users/you/.local/bin/claude
codex: 0.177.4 (tested), signed in (ChatGPT)
  path: /Users/you/.local/bin/codex
config:
  user: /Users/you/.config/secondo/config.toml (none)
  ...
```

It exits 1 when:

- no installed backend can run a job (none is installed, or every installed
  one reports it is signed out);
- `SECONDO_CLAUDE_BIN` or `SECONDO_CODEX_BIN` points at a missing file;
- on macOS and Linux, Claude Code is older than 2.1.83 (the first release
  that refuses to run Bash when its sandbox cannot start) or its version
  cannot be read or compared; `secondo_delegate` refuses sandboxed work on
  such a Claude Code;
- a setup check prints a `problem:` line.

### Host plugins

The plugins add the MCP server, the hooks, a skill and (in Claude Code) slash
commands. Both run the `secondo` on your `PATH`.

Claude Code:

```bash
claude plugin marketplace add joshrotenberg/secondo
claude plugin install secondo@secondo
```

Or in a session: `/plugin marketplace add joshrotenberg/secondo`, then
`/plugin install secondo@secondo`. Slash commands: `/secondo:review`,
`/secondo:challenge`, `/secondo:ask`, `/secondo:delegate`, `/secondo:jobs`,
`/secondo:setup`, `/secondo:feedback`.

Codex:

```bash
codex plugin marketplace add joshrotenberg/secondo
codex plugin add secondo@secondo
```

Codex runs plugin hooks only after you trust them in `/hooks`. The plugin's
MCP entry sets `default_tools_approval_mode = "approve"` and a tool timeout
above the longest wait.

`secondo plugin install --host claude|codex|all` runs the same two commands
(`--dry-run` prints them; `all` means every host found on `PATH`). Running it
again is safe. `--scope user|project|local` picks Claude Code's settings
scope. `secondo plugin uninstall --host claude|codex|all` removes the plugin
and its marketplace, and `secondo doctor` shows what is installed. Any other
MCP client: `secondo plugin install --host other` prints the server entry to
add.

### Without a plugin

The server alone, with no hooks or slash commands:

Claude Code:

```bash
claude mcp add secondo -- secondo serve
```

Codex (`~/.codex/config.toml`):

```toml
[mcp_servers.secondo]
command = "secondo"
args = ["serve"]
default_tools_approval_mode = "approve"
# Above the longest wait (wait_seconds is capped at 600 s), so Codex does
# not cut off a call that is still waiting for its job.
tool_timeout_sec = 660
```

### Environment

secondo finds `claude` and `codex` on `PATH`. These environment variables
change its defaults:

| Variable | Default | Meaning |
|---|---|---|
| `SECONDO_CLAUDE_BIN`, `SECONDO_CODEX_BIN` | found on `PATH` | Path of the backend executable |
| `SECONDO_STATE_DIR` | per platform, below | Job database and job logs (absolute path) |
| `SECONDO_MAX_JOBS` | 4, or `max_jobs` in config | Running jobs allowed across every secondo server that shares this state directory |
| `SECONDO_IDLE_TIMEOUT_SECONDS` | 300, or `idle_timeout_seconds` in config | A job that prints nothing for this long is stopped |
| `SECONDO_CONFIG` | per platform, see Configuration | User config file |

State lives in `$XDG_STATE_HOME/secondo` (else `~/.local/state/secondo`) on
Linux, `~/Library/Application Support/secondo` on macOS and
`%LOCALAPPDATA%\secondo` on Windows.

A secondo server started inside a secondo job does not start jobs or change
config (`secondo_config` still reads). It knows
from `SECONDO_DEPTH`, which secondo sets for every backend it runs, and, for a
backend CLI that drops that variable, from its process tree: an ancestor that
is the backend of a running job.

## Usage

Ask your agent for a second opinion, for example "ask Codex whether this
retry loop can spin forever". It calls `secondo_ask`. "Ask Codex to review my
uncommitted changes" calls `secondo_review`, and "have Claude poke holes in
this plan" calls `secondo_challenge`.

| Tool | Does |
|---|---|
| `secondo_backends` | Lists installed backends, versions and sign-in state, and the `secondo doctor` setup report (config files, state directory, host plugins). Free. |
| `secondo_config` | Shows the config files, each setting with the file it comes from, and problems. With `set`, changes one setting, keeping the file's comments and refusing a change that would make it invalid. Free. |
| `secondo_ask` | Read-only question or second opinion. |
| `secondo_review` | Reviews the working tree, staged changes, a branch or a commit. Returns findings and coverage. |
| `secondo_challenge` | Argues against a plan, a decision, files or a diff. Returns a verdict, findings and the assumptions tested. |
| `secondo_delegate` | Experimental. Does a task in a temporary worktree and returns the change as a branch and a diff, never applied to your tree. See [Delegate](#delegate). |
| `secondo_job_status`, `secondo_job_result`, `secondo_job_cancel` | Follow, collect or stop a background job. Free. |

### Choosing a backend

Without a `backend` argument, secondo picks the provider that is not the host:
Codex from Claude Code, Claude Code from Codex. If that one is not installed,
it uses the host's own provider; `secondo_backends` shows which are
installed. The same provider is a supported setup in its own right: Claude
Code reviewing Claude Code's work gets an independent view, because the
backend is a new process with none of the session's context. To choose it,
pass `backend`, or set `default_backend` in the config (or `backend` under a
verb table such as `[review]` for that tool only), for example with
`secondo_config`.

### Jobs

A call holds for up to `wait_seconds` (default 120, at most 600). If the job
is still running then, the result names it, and `secondo_job_result`
collects it later. Every job runs in its own process group (a Job Object on
Windows), and cancel, timeout, an inactivity watchdog and server exit kill
the whole tree.

### Reviews

A review reads a snapshot, not the live tree. Secondo records the changes as a
commit built from a copy of the index (untracked files included, your index and
tree untouched), checks it out in a detached worktree under the state
directory, and removes the worktree when the job ends. The diff goes to a file
in the job directory; past `max_diff_bytes` (default 1 MiB) it is cut and
`coverage.truncated` is set. Binary files, symlinks and submodules are listed
in `coverage.files_skipped` with the reason. Both backends return the same
findings schema: `verdict`, `summary`, and findings with `severity`
(`critical`, `high`, `medium`, `low`), `confidence`, `file`, lines, `body` and
`recommendation`, each with an `id` and a `fingerprint` that secondo adds.

`native: true` runs Codex's built-in reviewer (`codex exec review`) on the
same snapshot and maps its findings into the same schema. It always runs on
Codex: when the configured or default backend is Claude Code, the review moves
to Codex and the result warns; an explicit `backend: "claude"` with
`native: true` is refused. `native = true` in config applies only to reviews
whose named, configured or default backend is Codex, and in 0.1.0 it needs
Codex installed: without it the review fails with `backend_missing`
([#268](https://github.com/joshrotenberg/secondo/issues/268)). Codex's reviewer reports no confidence or
recommendation field, and it takes no instructions together with a commit or
base, so `focus`, `context`, `context_paths` and `from_job` are dropped with a
warning.

### Context and sessions

Every paid tool takes `context` (text), `context_paths` (files packed into
the prompt, each cut at 256 KiB and 1 MiB in all) and `from_job` (a finished
job whose result is added to the prompt, for example a review to discuss).
`continue_from` resumes a backend session instead of starting fresh: give a
secondo job ID, or a Claude Code session ID or Codex thread ID with
`backend`. Asks, and challenges of text or files, keep their sessions;
reviews do not, so they cannot be continued. An unknown session is
`session_not_found`; secondo never silently starts over.

### Resources and prompts

For clients that read MCP resources, each job's files are available by URI:

| Resource | Contents |
|---|---|
| `secondo://jobs/{id}/result` | The result envelope as JSON: final once the job has finished, its current state while it runs |
| `secondo://jobs/{id}/log` | The backend's raw output, one JSON event per line; the last 1 MiB |
| `secondo://jobs/{id}/diff` | The diff a review (or a challenge of git changes) read, or the change a delegate job made |
| `secondo://jobs/{id}/commands` | The shell commands a delegate job's backend ran, as JSON |

Resources are read on demand; secondo does not offer resource subscriptions.

For hosts without the plugin's slash commands, the server also offers one MCP
prompt per verb. Each returns an instruction to call the matching tool:

| Prompt | Arguments |
|---|---|
| `secondo_ask` | `question` (required) |
| `secondo_review` | `target` (`working_tree`, `staged`, `branch` or `commit`), `base` (needed for `branch`), `commit`, `focus` |
| `secondo_challenge` | `subject` (required, text), `focus` |
| `secondo_delegate` | `task` (required), `from_job` |

## Delegate

`secondo_delegate` is experimental in 0.1. It takes a `task` and runs the
other agent in a temporary git worktree under the state directory. The
worktree starts at `HEAD` plus your uncommitted changes and untracked files
(`include_uncommitted`, on by default), or at `base`. Your working tree, index
and branch are not touched.

Writes are limited to the worktree. When `workspace` is a subdirectory of
the repository, the agent runs in the worktree's copy of it and may still
write anywhere in the worktree.

- **Codex** runs with `workspace-write`, with `/tmp` and `$TMPDIR` taken out
  of its writable roots; the job gets its own `TMPDIR` in the job directory,
  removed when the job ends. The job's writable roots are set to the worktree
  and that directory, so `writable_roots` from your own Codex config do not
  apply to it.
- **Claude Code** runs with `acceptEdits` and file edits allowed only under
  the worktree (`Edit(./**)`). Bash runs inside Claude Code's sandbox with
  `failIfUnavailable` (so on Linux without bubblewrap or socat the job fails
  and names them), with unsandboxed commands off and no write access to your
  repository's `.git` at all. Claude Code's sandbox also lets Bash write in
  its own temporary directory, `/tmp/claude-<uid>` (it sets `TMPDIR` there),
  which other Claude Code sessions on the machine share; secondo cannot
  narrow that. On Windows, where that sandbox does not exist, Bash is not
  allowed and the result says so.

Neither agent can stage or commit in the worktree; secondo commits the
changes to the job branch. `sandbox: "inherit"` leaves sandboxing to the
CLI's own config, and `sandbox: "full"` needs `allow_full_access = true` in
the user config.

The worktree has your tracked files (and, by default, your uncommitted and
untracked ones), but not ignored ones. List those the task needs in
`worktree_copy`, such as `[".env", "node_modules"]`, relative to the
workspace; `[delegate] worktree_copy` in the config adds to it. They are
copied (cloned on APFS and on Linux filesystems with reflinks) before the
backend starts, up to 200,000 files or 120 seconds. A path that leaves the
workspace or names `.git` is refused. A path that the job's base commit does
not ignore, that has tracked files, or whose place in the worktree is taken
is skipped with a warning. Copies never go in the job's commit, even if the
run edits `.gitignore`. Files the run creates or changes under a copied
path are left out too: those that would otherwise have been committed
(the run unignored or force-added them) are named in a warning, and those
that stay ignored are dropped like any ignored file. Inside a copied
directory only files, directories and, on Unix, symlinks are copied. The
result lists the paths the call asked for as `worktree_copy`, and a
`continue_from` job copies them again (plus any it adds, and the config's
paths as the config reads now), checked against the earlier job's result:
a path that result no longer ignores, or that no longer passes the checks
above, is skipped with a warning.

When the job ends, secondo commits what is left in the worktree to the branch
`secondo/<job-id>`, removes the worktree and keeps the branch. The result adds
`branch`, `commit` (the branch tip), `base`, `changed_files`, `diff_stat`,
`diff` (the resource URI) and
`take`, the commands to bring the change in: `git cherry-pick` or
`git diff --no-relative ... | git -C "$(git rev-parse --show-toplevel)" apply`,
which applies from the repository root so that a run from a subdirectory does
not skip files outside it. The commands assume a POSIX shell or PowerShell. A job that changed nothing makes no branch. Work
from a job that failed or timed out is collected the same way.

To build on a delegate job, pass its ID as `continue_from`. secondo
resumes that job's backend session in a fresh worktree at the same path
(Claude Code finds a session by its directory), starting from the earlier
result. The new work goes on a new branch on top of the earlier one; the
result names `continued_from`, and its `take` brings in the whole chain.
The backend and workspace come from the earlier job, and `base` and
`include_uncommitted` do not apply. A chain is linear: a job can be
continued once, so continue the latest job in the chain, one at a time. A
second `continue_from` on the same job is refused and names the job to
continue instead, and one started while another is still running is
refused until that one ends. Delegate jobs keep their backend session for
this, so they show up in the CLI's own session list.

A chain is linear: each job can be continued once. A second continuation
while the first is still running is refused; once the first finishes,
continuing the same job again is refused with the ID of the job that
continued it, so continue that one instead. (A continuation that ended
before its backend saved a session does not count.) To try two directions
from one result, start a fresh delegate job for the second with `base` set
to the earlier job's branch (`secondo/<job-id>`). It starts a new backend
session, and its `take` covers only its own changes on top of that branch:
take the earlier job's result first, or merge the new branch, which
already contains it.

The result also lists the shell commands the backend ran: `commands` (the
first 100, each with `command` cut to 300 characters, `exit_code` and
`status`), `commands_total` and `commands_resource`, which has them all
(up to 2,000, each up to 2,000 characters; a cut one has `truncated`). They
come from the CLI's event log: Claude Code `Bash` tool calls and Codex
`command_execution` items. Claude Code reports an exit code only for a
failed command, read from its "Exit code N" message. `status` is
`completed`, `failed`, `declined` (refused before it ran), `background`
(started in the background; its outcome is not in the log) or `unknown`
(still running when the job stopped).

When a server starts, it removes worktree directories that jobs left behind
(a killed server, say) an hour after the job ended, and deletes the `secondo/<job-id>` branches of
delegate jobs that finished more than `[delegate] branch_ttl_days` ago
(default 7, user config only, 0 keeps them). A branch that moved past the
commit secondo made, or that is checked out, rebased or bisected, is kept. A
user config that fails to load deletes no branches.

## Hooks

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

## Configuration

Two optional TOML files hold defaults. The user file is `$SECONDO_CONFIG`, else
`$XDG_CONFIG_HOME/secondo/config.toml` or `~/.config/secondo/config.toml`
(`%APPDATA%\secondo\config.toml` on Windows). A repository can add
`.secondo.toml` at its root. Both are read on every call, so a change needs no
restart, `max_jobs` and `idle_timeout_seconds` included. The agent can show and
change settings with `secondo_config`. A call argument wins
over the repository file, which wins over the user file. Within one file a
per-tool table such as `[ask]` wins over the top-level key, but a top-level
key in the repository file still wins over a per-tool key in the user file.

[secondo.example.toml](secondo.example.toml) lists every setting with its
default and marks the user-only ones. A short example:

```toml
default_backend = "codex"   # when a call names none
wait_seconds = 120
timeout_seconds = 1800

[claude]                    # per backend, since model names differ
model = "opus"
[codex]
model = "gpt-5.6-sol"
effort = "high"

[review]                    # per verb: ask, review, challenge, delegate
native = true               # Codex's built-in reviewer
max_findings = 20
[review.codex]              # overrides [codex] for reviews
effort = "xhigh"

# User file only:
max_jobs = 4
idle_timeout_seconds = 300
allow_extra_args = false    # accept `extra_args` on calls
allow_full_access = false   # accept full access for delegate

[hooks]                     # session and inbox: either file
session = true
inbox = true
stop_review = false         # user file only: the stop review gate (Claude Code): true, "note" or false
stop_review_interval_seconds = 600  # user file only
```

A repository file cannot set the user-only keys. The stop gate is user-only
because each gate asks for a paid review. Unknown keys and bad
values are errors that name the file and key, returned by every paid call.
`secondo doctor` lists the files it found and any problem.

## Documentation

This README is the reference. Design notes and the architecture decision
records are in [docs/](docs/).

## Development

The gate, run before every push and in CI:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
```

CI also runs `cargo doc`, an MSRV check on Rust 1.90 and `cargo package`.
[AGENTS.md](AGENTS.md) has the layout, invariants and workflow;
[CONTRIBUTING.md](CONTRIBUTING.md) covers issue titles and labels.

## Prior art

[openai/codex-plugin-cc](https://github.com/openai/codex-plugin-cc) offers
the Claude-to-Codex half of this as a Claude Code plugin.
[amicus](https://github.com/briandconnelly/amicus) is a Python MCP server
with several backends.

## Feedback

In Claude Code, `/secondo:feedback` drafts a bug report, feature request or
comment, shows it to you, and opens the issue only after you say so. In
Codex, ask for secondo feedback and the `secondo-feedback` skill does the
same. Without a host, open an
[issue](https://github.com/joshrotenberg/secondo/issues/new/choose) and paste
the output of:

```bash
secondo feedback
```

It prints the secondo and backend versions, the OS, the `secondo doctor`
report and the last 10 jobs (ID, kind, backend, state, duration, error code,
sandbox), with your home directory shown as `~`. It holds no prompts,
results or job error messages. Read it before you post it: the doctor report
names your config and repository paths and quotes config file errors.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT), at your option.
