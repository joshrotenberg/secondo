# Reference

Tools, jobs, reviews, sessions, resources and `secondo doctor`. Setup is in the
[README](../README.md); delegate, hooks and configuration have their own pages.

## Tools

| Tool | Does |
|---|---|
| `secondo_backends` | Lists installed backends, versions and sign-in state, and the `secondo doctor` setup report (config files, state directory, host plugins). Free. |
| `secondo_config` | Shows the config files, each setting with the file it comes from, and problems. With `set`, changes one setting, keeping the file's comments and refusing a change that would make it invalid. It does not give `allow_extra_args` or `allow_full_access` a value: the user adds those to the user file by hand. Free. |
| `secondo_ask` | Read-only question or second opinion. |
| `secondo_review` | Reviews the working tree, staged changes, a branch or a commit. Returns findings and coverage. |
| `secondo_challenge` | Argues against a plan, a decision, files or a diff. Returns a verdict, findings and the assumptions tested. |
| `secondo_delegate` | Experimental. Does a task in a temporary worktree and returns the change as a branch and a diff, never applied to your tree. See [delegate.md](delegate.md). |
| `secondo_job_status`, `secondo_job_result`, `secondo_job_cancel` | Follow, collect or stop a background job. Free. |
| `secondo_dismiss` | Marks review or challenge findings as known or not relevant, so later reviews of the same repository move a matching finding to `dismissed`. `undo` removes it. Free. |

## Plugins

The plugins add the MCP server, the hooks, a skill and (in Claude Code) slash
commands. Both run the `secondo` on your `PATH`.

`secondo plugin install --host claude|codex|all` writes the plugin files
compiled into the binary to `plugin/` under secondo's state directory, then
uses the host's own CLI to add that directory as the `secondo` marketplace
and install `secondo@secondo` from it (ADR 11). It needs no network, and
the plugin matches the binary. The plugin version is the secondo version
plus a hash of the plugin files, such as `0.2.1+3f9c0a1b2d4e`.

- Run it again after upgrading secondo to refresh the plugin. A new
  session says when the plugin it loaded differs from the binary, and so
  does `secondo doctor`.
- `--dry-run` prints the commands and writes nothing. `all` means every host
  found on `PATH`. `--scope user|local` picks Claude Code's settings scope.
  `--scope project` is refused: it would put a path on this machine in the
  project's shared settings. A project that wants the plugin for everyone
  adds the GitHub marketplace instead.
- A `secondo` marketplace added from GitHub is replaced: Claude Code repoints
  it, and Codex has it removed first.
- If Codex cannot add the local marketplace after the GitHub one was
  removed, the GitHub one is added back.
- `secondo plugin uninstall --host claude|codex|all` removes the plugin and
  its marketplace, then the plugin files once no host registers them and
  Claude Code has no install of secondo left in any project.
- Any other MCP client: `secondo plugin install --host other` prints the
  server entry to add.

To install the plugin before the binary, add the GitHub marketplace, which
serves the plugin files on `main`: in Claude Code, `/plugin marketplace add
joshrotenberg/secondo` then `/plugin install secondo@secondo`; in Codex,
`codex plugin marketplace add joshrotenberg/secondo` then `codex plugin add
secondo@secondo`.

Codex runs plugin hooks only after you trust them in `/hooks`. The Codex
plugin's MCP entry sets `default_tools_approval_mode = "approve"` and a tool
timeout above the longest wait.

## secondo doctor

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

## Choosing a backend

Secondo narrows the backends in layers ([ADR 12](adr/0012-choose-backends-in-layers-installed-signed-in-allowed-then-a-strategy.md)):

1. **Installed:** the CLI is on PATH, or set with `SECONDO_CLAUDE_BIN` or
   `SECONDO_CODEX_BIN`.
2. **Signed in:** a CLI that reports it is signed out is skipped when the
   backend comes from the strategy (checked at most every two minutes). A
   backend named in the call or configured with `default_backend` or a
   per-tool `backend` is used as chosen, and a signed-out one reports the
   sign-in error.
3. **Allowed:** `backends` in the user config or the repository's
   `.secondo.toml` lists the backends secondo may use, in order of
   preference. A tool's table can set its own list (`[review] backends`),
   which wins over the top-level one. When both files set a list, the
   repository's keeps only the backends the user's also lists, in the
   repository's order: a repository can narrow or reorder the user's list
   but cannot turn back on a backend the user left out. If the two have
   nothing in common, the user's list applies. For Claude only in one project, set
   `backends = ["claude"]` in its `.secondo.toml` (or ask the agent to,
   through `secondo_config`). A call or `continue_from` that names another
   backend is refused, and a configured `default_backend`, per-tool
   `backend` or `[review] native = true` that needs another is skipped.
   `secondo doctor`, `secondo_backends` (`selection.ignored`) and
   `secondo_config` (`ignored`) name a skipped `default_backend` or per-tool
   `backend` and the list that rules it out.
4. **Strategy:** a backend named in the call wins, then a configured
   `default_backend` or per-tool `backend`, then the `backends` list in its
   order. With no list, the provider that is not the host comes first (Codex
   from Claude Code, Claude Code from Codex), then the host's own. For a
   client with an unknown provider, Secondo tries Codex before Claude Code.
   If every allowed backend that is installed is signed out, the first is
   used and the job reports the sign-in error.

The per-call `mode` says which kind of second opinion to get: `cross` for a
provider other than the host's (a different model), `fresh` for the host's
own provider in a new process (the same model without the session's
context), or `any`, the default. Both are supported setups: a fresh context
gives an independent view, and a different provider adds a second model. A
configured `default_backend` or per-tool `backend` that does not fit the
`mode` gives way to it. Secondo refuses `mode` if no allowed backend fits,
or if its only match is signed out and another backend can run. It also
refuses a `backend` that contradicts `mode`, `mode` with `continue_from`,
and `cross` or `fresh` from a client with an unknown provider. Those
clients can omit `mode` and choose a provider with `backend`.

Every job records how it was chosen in `job.resolved`: `mode` is `cross` or
`fresh` (absent when the host is not known, and for a `continue_from` of
the host's own provider, which keeps its context), and `skipped` lists the
backends passed over, each with a reason: `not_installed`, `signed_out`,
`not_allowed` or `mode`.

`secondo_backends` reports each layer: installed and sign-in state per
backend, and under `selection` the top-level list, each tool's own list, any
configured backends, the strategy, and the review default with its reason.
`secondo doctor` prints the same. Both report selection as unavailable when
the configuration cannot be loaded. `native` is Codex's built-in reviewer
and applies only to Codex.

## Jobs

Every paid tool, and `secondo_config`, takes `workspace`: the absolute path
of the repository or directory to work in. Without it, a new job uses the
directory the host started `secondo serve` in, usually the session's
directory. A call with `continue_from` uses the earlier job's workspace
(delegate requires it). A client that works across several repositories
passes `workspace` on each call, or runs one `secondo serve` per
repository. A job's result reports the workspace it used as
`job.workspace`.

A call holds for up to `wait_seconds` (default 120, at most 600; a larger
value in a call is capped at 600, while a config file refuses one). If the job
is still running then, the result names it, and `secondo_job_result`
collects it later. Every job runs in its own process group (a Job Object on
Windows), and cancel, timeout, an inactivity watchdog and server exit kill
the whole tree. That includes a server killed with SIGKILL: on Unix a small
`/bin/sh` guard beside each backend stops its group when the server's pipe
to it closes, and on Windows the Job Object closes with the server. Both
the guard and the next server's orphan sweep send SIGTERM first and SIGKILL
only to a group still there 5 s later, so a backend can stop the commands it
started in their own process groups. Cancel and the timeouts wait as long,
then also kill the groups of the commands a backend has not stopped. The
sweep first waits 5 s, so it does
not cut short a guard already stopping the group, and a continuation cannot
take a failed job's worktree while its backend is still running.

Every server sweeps for the running jobs of servers that are gone and marks
them `failed`. A server is gone when its process has exited, or when it has
sent no heartbeat for 90 s. On Unix a server with no heartbeat for 90 s is
not gone while its PID still belongs to the process that registered (the
same start time), so a machine that slept or a server that was stopped for
a while keeps its jobs. On Windows the heartbeat alone decides.

A backend run whose output stops before its closing event, as when the
machine slept through it, is `failed` with a `backend_failed` error, even if
the CLI exited with 0. If it had begun to answer, the error is retryable and
the partial text is returned; a review then also has its `coverage`, which
lists what the backend was given, not what it finished.

Codex prints an `error` event for a notice it recovers from, such as a
reconnect attempt. When the turn completes after it, the job succeeds and
the notice is a warning in the result. A `turn.failed` event, or an `error`
event with no completed turn after it, is an error: `backend_failed`, unless
it is classified as a sign-in problem (`backend_signed_out`) or a missing
session (`session_not_found`).

At most `max_jobs` jobs (default 4) run at once across every secondo
server that shares the state directory. A paid call beyond that fails with
`concurrency_limit` at once, unless it passes `wait_for_slot_seconds` (at
most 600): then it waits that long for a running job to end, starts as
soon as one does, and fails only if none ends in time. The two waits add
up: a call can hold for `wait_for_slot_seconds` and then `wait_seconds`.
A call cancelled by the client, or a server that is shutting down, stops
waiting and starts nothing.

Each result reports the model in `job.resolved.model` and the tokens in
`usage` (`input_tokens`, `output_tokens`, `cached_input_tokens`, and
`cost_usd` when the CLI reports it). Secondo sets no default model: with no
`model` argument or setting, the CLI's own default runs. Claude Code reports
the model it runs, so `job.resolved.model` names it. Codex does not report
its model, so for Codex `job.resolved.model` is only the model you passed or
configured in secondo (`[review.codex] model`, say). Codex's native reviewer
reports no token counts; its `usage` is zero.

## Errors

A failed job call returns `ok: false` and an `error` with a `code`, a
`message` and a `retryable` flag. Use the returned flag to decide whether the
same call may succeed on retry. The table gives the default by code. For
example, `backend_failed` can be retryable if the backend's output stopped
after it began answering.

`error.next_step`, when present, gives the next tool and its `arguments` or a
shell `command` to run. It can suggest changing arguments or using a
different tool even when `retryable` is false. A job that's still running
returns a top-level `next_step` with a `secondo_job_result` call to collect it.

| Code | Meaning | Retryable by default | What to do |
|---|---|---|---|
| `backend_missing` | Secondo cannot find the selected CLI. | No | Run `secondo doctor` to check `PATH` and the backend override. Install the CLI or select an installed backend. |
| `backend_signed_out` | The selected CLI needs to sign in. | No | Sign in to that CLI or choose a signed-in backend. |
| `backend_failed` | The CLI failed or ended without a complete result. | No | Read the message and inspect the job log if a job ID was returned. Check the returned `retryable` flag. |
| `workspace_unresolved` | Secondo cannot resolve the requested workspace. | No | Pass the absolute path of an existing directory accessible to `secondo serve`. |
| `not_a_repository` | The requested operation needs a Git repository. | No | Pass a workspace inside the repository you want to use. |
| `nothing_to_review` | The selected target contains no changes to review. | No | Check which changes are staged and select the appropriate review target. |
| `worktree_failed` | Git could not create the job's temporary worktree. | No | Read the Git error in the message. Check the ref or path it names before retrying. |
| `session_not_found` | The requested session or job has no resumable backend session. | No | Check the ID, workspace and backend, or start a new call without `continue_from`. |
| `job_timeout` | The job hit its hard time limit or its inactivity limit. | Yes | Check the log and the applicable `timeout_seconds` or `idle_timeout_seconds`. |
| `job_cancelled` | The job was cancelled. | No | Start a new job if you still want the operation to run. |
| `concurrency_limit` | All job slots are busy. | Yes | Use `secondo_job_status` to see current jobs, or pass `wait_for_slot_seconds` on the next call. |
| `job_not_found` | The server cannot find the supplied job ID. | No | Verify the ID with `secondo_job_status` and check that the instance uses the same state directory. |
| `job_not_owned` | A running job belongs to another session's secondo server. | No | Cancel it from the session that started it. |
| `recursion_refused` | The call is disallowed inside another Secondo job. | No | Run the call from the host session. |
| `invalid_argument` | An argument or combination of arguments is invalid. | No | Correct the input named in the error message. |
| `setup_error` | A setup problem prevents the operation from running. | No | Run `secondo doctor` or `secondo_backends` and address the reported problem. |
| `internal` | A Secondo operation such as reading a file, updating state or spawning a process failed. | Yes | Check the message. If the error persists, gather a feedback report. |

For setup and common job symptoms, see [Troubleshooting](troubleshooting.md).

## Reviews

`[review] trigger` (`manual`, `auto` or `both`), `auto_min_lines` and
`report`, and `[challenge] report`, set when reviews start and how much the
agent says about findings. [hooks.md](hooks.md#review-triggers) describes
them. `secondo_backends` reports them under `reviews`.

A review reads a snapshot, not the live tree. Secondo records the changes as a
commit built from a copy of the index (untracked files included, your index and
tree untouched), checks it out in a detached worktree under the state
directory, and removes the worktree when the job ends. The diff goes to a file
in the job directory; past `max_diff_bytes` (default 1 MiB) it is cut and
`coverage.truncated` is set. Binary files, symlinks and submodules are listed
in `coverage.files_skipped` with the reason. `coverage.files_reviewed` lists
files represented in the prepared diff, including a file represented by a
partial hunk when the diff was cut.

A structured review can report its own coverage gaps in `coverage_gaps`.
Each entry gives a repository-relative `path`, a `status` of `partial` or
`unexamined`, and a short `reason`. An empty array means the reviewer
reported no gaps. An absent or null report leaves reviewer coverage unknown,
including results from the native reviewer.

Both backends return the same
findings schema: `verdict`, `summary`, and findings with `severity`
(`critical`, `high`, `medium`, `low`), `confidence`, `verified`, `file`, lines,
`body` and `recommendation`, each with an `id` and a `fingerprint` that secondo
adds. `verified` is false for a problem the reviewer reports but could not
confirm from the code or its history, so the asking agent checks it. An
`approve` verdict can include nonblocking findings. The MCP result retains
them, and the host includes confirmed findings in `summary` and `discuss`
reports.

`secondo_dismiss` records findings the agent checked and found wrong for the
repository, as `known` (already known or accepted) or `not_relevant` (not a
problem in this code), with an optional `note`, for the repository the job
ran in (every worktree of a repository shares them). A correct finding that
is only outside the question asked is not a reason to dismiss it: the
dismissal would hide it from every later review. A later review or challenge of
that repository moves a matching finding to `result.dismissed`, with
`dismissed_as` and `dismissal_note`, IDs `d-1` onward, and a warning with the
count. A finding matches when it names the same file and has the same
fingerprint, the same title (case and spacing ignored), or the same lines and
a title that shares at least two thirds of its words; another problem at the same
lines stays in `findings`. A review also lists the earlier dismissals in the
files under review in its prompt, with their fingerprints as IDs, and a
finding the reviewer tags as a repeat of one (`repeats`) matches it however
the title is worded. A native review (`native: true`) has no such list. Only findings that name a file can be dismissed.
Dismissed findings do not count toward `max_findings`, and when every finding
is dismissed the verdict is `approve`, with the backend's in
`backend_verdict`. `undo: true` with a finding ID from `findings` or
`dismissed` removes that one dismissal. A call from inside a secondo job is
refused.

The reviewer reads the diff, then the changed files, and other files only to
check a problem it found. It may run `git log`, `git show`, `git blame` and
`git diff`, and nothing else: no tests or builds. Claude Code has no shell
in a review: secondo serves those four commands to it as MCP tools
(`secondo git-reads`) and runs git itself. The tools take typed fields, not
git arguments: revisions, paths inside the repository, a line range, and
switches such as `stat`. Each revision is resolved to a commit first, so they
read committed objects only, never the working tree or the index. External
diff and text conversion helpers, signature checks, fsmonitor, the pager and
fetches are off, paths are literal, output is cut at 256 KiB, and each
command stops after 30 s.
Claude Code also reads files through the same server, not its built-in Read,
Grep and Glob tools, which read any file the user can: the review gets no
built-in tools, and those three are denied outright, which allow rules in
the user's settings cannot undo. The server's `read` opens files in the
snapshot (after symlinks are resolved) and the review's diff, and refuses
anything else; `grep` and `glob` search and list the snapshot's files
through git. The repository's own Claude Code settings, hooks included, are
not loaded (`--setting-sources user`).
A Claude Code challenge reads the same way: a challenge of git changes reads
its snapshot and diff, and a challenge of text or `paths` reads the
workspace and the paths it names (`glob` lists a named directory outside the
workspace by full path). Outside git, `grep` and `glob` search the
directory's files directly, without following symlinks. The history
tools read the committed history of the repository the workspace is in,
which for a challenge of a subdirectory is wider than the workspace. With
`sandbox: inherit` none of this applies: Claude Code's own settings decide.
Codex runs git itself and is told to run only those commands. A Codex review
or challenge, native reviews included, runs under a Codex permission profile
instead of the read-only sandbox, which can read the whole disk. The profile
allows reads of:

- the working directory (the snapshot, or the workspace for a challenge of
  text or `paths`), by its path, so a resumed session does not bring back
  the roots of an earlier one;
- the review's diff, the paths a challenge names, and the repository's git
  directory and any object stores it borrows from;
- what commands need: Codex's `:minimal` set, the Command Line Tools,
  `/opt/homebrew`, `/usr/local`, `/nix`, and the directories of the Codex
  binary and the links to it (never your home directory itself or `/`).

Commands Codex runs in its sandbox can read nothing else, including the
rest of your home directory, `/tmp` and `/var/tmp`, and can write nothing.
The profile does not cover MCP servers configured in Codex or commands an
`allow` rule in your Codex config lets run outside the sandbox. git in the job reads no user config or
global ignore file. A path whose name Codex would read as a pattern (`[`,
`*` and the like) cannot be granted, and the result warns about it.

The job keeps the read-only sandbox, with a warning, on Windows, with
`profile` (a config profile can set its own `sandbox_mode`, which turns
permission profiles off), with a Codex older than 0.179.0 or whose version
cannot be read, and when Codex requirements are managed in
`/etc/codex/requirements.toml`, `/etc/codex/managed_config.toml` or macOS
managed preferences, since those can replace the profile. Requirements
managed from the cloud cannot be seen, so check them if your organization
uses them. `sandbox: inherit` keeps Codex's own config, and
`secondo_ask` keeps the read-only sandbox.

`native: true` runs Codex's built-in reviewer (`codex exec review`) on the
same snapshot and maps its findings into the same schema. It always runs on
Codex: when the configured or default backend is Claude Code, the review moves
to Codex and the result warns; an explicit `backend: "claude"` with
`native: true` is refused. `native = true` in config applies only to reviews
that would run on Codex anyway: the named or configured backend, or the
default choice among the installed backends. Without Codex installed, the
review runs on Claude Code without `native`. Codex's reviewer reports no confidence,
verification or recommendation field (`confidence` and `verified` are null), and it takes no instructions together with a commit or
base, so `focus`, `context`, `context_paths` and `from_job` are dropped with a
warning. Secondo reads context files and looks up earlier jobs only for
prompt-based reviews.

## Context and sessions

Every paid tool takes `context` (text), `context_paths` (files packed into
the prompt, each cut at 256 KiB and 1 MiB in all) and `from_job` (a finished
job whose result is added to the prompt, for example a review to discuss).
The prompt and result both identify context files cut or left out because of
these byte limits.
`continue_from` resumes a backend session instead of starting fresh: give a
secondo job ID, or a Claude Code session ID or Codex thread ID with
`backend`. Asks, and challenges of text or files, keep their sessions;
reviews do not, so they cannot be continued. An unknown session is
`session_not_found`; secondo never silently starts over.
A session or thread ID holds only ASCII letters, digits, `-` and `_`, starts
with a letter or digit, and is at most 128 characters long. Anything else,
including whitespace around the ID, is `invalid_argument`, so the ID can never
be read by the backend CLI as an option.

## Resources and prompts

For clients that read MCP resources, each job's files are available by URI:

| Resource | Contents |
|---|---|
| `secondo://jobs/{id}/result` | The result envelope as JSON: final once the job has finished, its current state while it runs |
| `secondo://jobs/{id}/log` | Backend stdout, with the last 1 MiB rendered as text starting at a line boundary |
| `secondo://jobs/{id}/diff` | The saved diff for a review, challenge of git changes, or delegate job, as UTF-8 text up to 1 MiB |
| `secondo://jobs/{id}/commands` | The shell commands a delegate job's backend ran, as JSON |

Resources are read on demand; secondo does not offer resource subscriptions.
Repeated `secondo_job_cancel` calls for a finished delegate return the same
current handoff details as `secondo_job_result`.

The saved job log retains the original bytes of non-UTF-8 stdout lines. The log
resource displays replacement characters for those bytes. Secondo skips the
undecodable lines when parsing backend events, continues reading stdout, and
reports the number of skipped lines in the result warnings.
If the cutoff falls inside a line and discarding it leaves no text, the
resource returns an error with the path to the complete saved log on the
machine running secondo.

The diff resource returns the entire saved patch when it fits in 1 MiB and
contains valid UTF-8. Oversized and non-UTF-8 patches return an error with the
path to `jobs/<id>/diff.patch` on the machine running secondo. A delegate diff
or uncapped review or challenge diff must match its recorded byte count when
known. The error for a mismatch gives the expected and actual sizes.
A delegate diff is available after the job records its collected result.
For reviews and challenges of git changes, `coverage.truncated` indicates
whether `max_diff_bytes` limited the saved patch before the model read it.

For hosts without the plugin's slash commands, the server also offers one MCP
prompt per verb. Each returns an instruction to call the matching tool:

| Prompt | Arguments |
|---|---|
| `secondo_ask` | `question` (required) |
| `secondo_review` | `target` (`working_tree`, `staged`, `branch` or `commit`), `base` (needed for `branch`), `commit`, `focus` |
| `secondo_challenge` | `subject` (required, text), `focus` |
| `secondo_delegate` | `task` (required), `from_job`, `continue_from` |

## Checking an install

`secondo doctor` and `/secondo:setup` check the setup without running a
model. `/secondo:validate` in Claude Code, or the `secondo-validate` skill in
Codex (ask it to validate secondo), then runs small checks in a throwaway
repository, chosen from your config: an ask on each usable provider, a review
of a planted bug, the hook line for a finished job, the automatic review
request when `[review] trigger` turns it on (Claude Code), and clean state.
It says how many are paid before it starts: three with both providers. Add
`delegate` to check `secondo_delegate` too. A check that your config rules
out is reported as skipped. It changes no config.

## Feedback

In Claude Code, `/secondo:feedback` drafts a bug report, feature request or
comment, shows it to you, and opens the issue only after you say so. In
Codex, ask for secondo feedback and the `secondo-feedback` skill does the
same. Without a host, open an
[issue](https://github.com/joshrotenberg/secondo/issues/new/choose) and paste
the output of `secondo feedback`.

It prints the secondo and backend versions, the OS, the `secondo doctor`
report and the last 10 jobs (ID, kind, backend, state, duration, error code,
sandbox), with your home directory shown as `~`. It holds no prompts,
results or job error messages. Read it before you post it: the doctor report
names your config and repository paths and quotes config file errors.
