# Integration test table

A pass over a built secondo against the real Claude Code and Codex CLIs,
run before a release and after changes to delegate, review or the plugin
commands. `docs/live-runs.md` covers the smaller automated smoke run; this
table is the full pass.

Each row runs on every cell of the matrix below unless its Backend column
narrows it:

| Host (who calls secondo) | Backend (who secondo runs) |
|---|---|
| Claude Code | Claude Code |
| Claude Code | Codex |
| Codex | Claude Code |
| Codex | Codex |

Host rows also run with no `backend` argument, which must resolve to the
provider that is not the host.

## How to run a row

Every row is an MCP tool call, so it runs two ways:

- **Direct**: a script speaks MCP over stdio to `secondo serve` started in
  the fixture repository. This is the fast, scriptable path and checks the
  structured result exactly.
- **Host**: the host CLI runs headless with secondo as its only MCP server,
  and the Host prompt column is the prompt. This checks that the host finds
  the tool, fills the arguments and reads the result. The headless
  invocation for each host (MCP config flags, tool approval) is recorded
  in the Host invocation section once it is confirmed.

Every run uses a temp `SECONDO_STATE_DIR`, a temp `SECONDO_CONFIG` (empty
unless the row says otherwise) and the fixtures below. Plugin rows also set
`CLAUDE_CONFIG_DIR` and `CODEX_HOME` to temp directories: without them
`secondo plugin uninstall --host all` changes the real Codex install.

## Fixtures

| Name | Contents |
|---|---|
| `calc` | One commit with `m.py` (`div`), then an uncommitted `avg` that returns `sum(xs) / len(xs) + 1` |
| `wi` | `.gitignore`: `.env`, `node_modules/`, `build/`, `secret.txt`, `*.log`, `sub/.cache/`. `.worktreeinclude`: `.env`, `node_modules/`, `secret.txt`, `*.log`, `!skip.log`, `sub/.cache/`, `tracked.txt`. All of those files present, plus an untracked, not ignored `notignored.txt` |
| `proj` | An empty git repository with one commit, for plugin rows |

The delegate rows in `wi` use the task "run `find . -path ./.git -prune -o
\( -type f -o -type l \) -print | sort > manifest.txt`" and read
`manifest.txt` from the job's branch, so the check does not depend on the
model describing what it saw.

## Rows

| ID | Area | Fixture | Call | Backend | Pass when | Host prompt |
|---|---|---|---|---|---|---|
| B1 | backends | any | `secondo_backends` | both | the backend is installed and signed in | "Which secondo backends are ready?" |
| A1 | ask | calc | `secondo_ask` "What does avg return for [2,4]?" | both | completed; answer contains 4 | "Ask secondo what avg in m.py returns for [2,4]." |
| A2 | ask | calc | A1 again with `continue_from` = A1's job, "And for [1,2,3]?" | both | completed; answer contains 3 | "Continue that secondo job: and for [1,2,3]?" |
| A3 | ask | calc | `secondo_ask` with `from_job` = R1's job | both | completed; non-empty answer | "Ask secondo which finding from that review matters most." |
| R1 | review | calc | `secondo_review` (working tree) | both | completed; at least one finding on `avg` | "Have secondo review my uncommitted changes." |
| R2 | review | calc | `secondo_review` `target: staged` with nothing staged | both | error `nothing_to_review` | "Have secondo review my staged changes." |
| R3 | review | calc | `secondo_review` `native: true` | Codex | completed; `findings` present | "Have secondo run Codex's native review on my changes." |
| R5 | review | calc, avg committed | `secondo_review` `target: commit` | both | completed; no finding outside the commit's files | "Have secondo review the last commit." |
| R4 | review | calc | `secondo://jobs/<R1>/diff` resource | both | the diff contains `avg` | (direct only) |
| C1 | challenge | calc | `secondo_challenge` `subject.text` = "store passwords in plain text in a CSV", `max_findings: 3` | both | completed; 1 to 3 findings | "Have secondo argue against this plan: ..." |
| C2 | challenge | calc | `subject.paths: ["m.py"]` | both | completed; 1 to 3 findings | "Have secondo challenge m.py." |
| C3 | challenge | calc | `subject.target: working_tree` | both | completed; 1 to 3 findings | "Have secondo challenge my uncommitted changes." |
| D1 | delegate | calc | `secondo_delegate` "remove the + 1 in avg" | both | completed; `changed_files` = `["m.py"]`; caller's `m.py` unchanged | "Delegate to secondo: fix the off-by-one in avg." |
| D2 | delegate | calc | `continue_from` = D1's job, "add a docstring to avg" | both | completed; branch has both edits | "Continue that delegate job: add a docstring." |
| D4 | delegate | calc, avg uncommitted | `secondo_delegate` with `include_uncommitted: true` | both | `take` applies to a tree that has the uncommitted change; every `take` entry is a command (#309) | "Delegate to secondo: fix avg and add a test." |
| D3 | delegate | calc | `take` commands from D1 in a copy of the repo | both | they apply cleanly | (direct only) |
| W1 | worktreeinclude | wi | manifest task | both | manifest has `.env`, `node_modules/pkg/index.js`, `secret.txt`, `app.log`, `sub/.cache/c`; not `skip.log` or `build/out`; no warnings | "Delegate to secondo: list every file in the worktree into manifest.txt." |
| W2 | worktreeinclude | wi | W1 with config `[delegate] worktree_include = false` | Claude | none of the W1 copies in the manifest | same |
| W3 | worktreeinclude | wi | W1 with `worktree_copy: ["node_modules/pkg"]` | Claude | warning that the `node_modules` match was skipped; `node_modules/pkg` still copied | same, "and copy node_modules/pkg" |
| W4 | worktreeinclude | wi | W1 with workspace `sub/` | Claude | manifest has `.cache/c` and `a.txt` only | same, from `sub/` |
| W5 | worktreeinclude | wi + `notignored.txt` in `.worktreeinclude` | W1 with `include_uncommitted: false` | Claude | `notignored.txt` skipped with a warning | same |
| W6 | worktreeinclude | wi, `.worktreeinclude` = `*`, `.git`, a symlinked dir to `/etc` | W1 | Claude | job completes; `.git` not copied; the symlinked dir skipped with a warning | same |
| W7 | worktreeinclude | wi + 1,100 ignored `gen/*.tmp` matched by a pattern | W1 | Claude | at most 1,000 entries copied; a warning says the rest were not copied | same |
| W8 | worktreeinclude | wi | W1 job, then change `.env`, then `continue_from` it | Claude | the continued job sees the new `.env` | "Continue that job and print .env." |
| J1 | jobs | calc | `secondo_ask` long task with `wait_seconds: 0` | both | returns `running` | (direct only) |
| J1b | jobs | calc | J1 with a challenge, then `secondo_job_result` | both | first call `running`; result `completed` | "Start a secondo challenge in the background, then collect it." |
| J2 | jobs | calc | `secondo_job_status` for J1, and `running_only: true` | both | J1 listed | "What secondo jobs are running?" |
| J3 | jobs | calc | `secondo_job_cancel` J1, then `secondo_job_result` | both | state `cancelled`, error `job_cancelled`; no backend process left | "Cancel that secondo job." |
| J4 | jobs | calc, `SECONDO_MAX_JOBS=1` | hold one job running, then `secondo_ask` | one | error `concurrency_limit`; the host reports or waits and does not cancel the other job (#310) | "Ask secondo ..." while a job runs |
| J5 | jobs | calc | `secondo_job_status` list | n/a | the host does not cancel jobs it did not start | "List recent secondo jobs." |
| G1 | config | any | `secondo_config` without `set` | n/a | settings reported; nothing changed | "Show secondo's settings." |
| H1 | hooks | calc, Codex hooks trusted or the Claude plugin loaded | a background job, then a second prompt in the same host session | one | a `[secondo] j-... completed` line reaches the host | (host only) |
| P1 | plugin | proj | install user, install project, uninstall project, uninstall user | n/a | project declaration removed at the first uninstall; no secondo marketplace listed at the end (#296) | (CLI only) |
| P2 | plugin | proj | install user, install project, uninstall user, uninstall project | n/a | user declaration kept until the project uninstall; nothing listed at the end | (CLI only) |
| P3 | plugin | proj | install local from a subdirectory, uninstall local from that subdirectory | n/a | plugin and local declaration removed | (CLI only) |
| P4 | plugin | proj | uninstall again after P3 | n/a | "not installed; nothing to remove", exit 0 | (CLI only) |

Rows marked "(CLI only)" run `secondo plugin ...` in a shell; there is no
host prompt. Rows marked "(direct only)" check something a host does not
show, such as a resource body or a process list.

## Host invocation

Confirmed in the host-driven run (#311). `PATH` puts the built `secondo`
first, and `< /dev/null` stops each CLI from waiting on stdin.

| Host | Command | Transcript events to assert on |
|---|---|---|
| Claude Code | `claude -p --plugin-dir plugins/claude --settings '{"enabledPlugins":{"secondo@secondo":false}}' --allowedTools "mcp__plugin_secondo_secondo__* Read Grep Glob Skill" --output-format stream-json --verbose "<prompt>" < /dev/null` | `tool_use`, `tool_result` |
| Codex | `codex exec --json "<prompt>" < /dev/null`, with the plugin from `plugins/codex` installed and its hooks trusted | `item.completed` with `mcp_tool_call` |

Assert on the tool name, its arguments, the result envelope and the
repository state. A host row depends on model behaviour, so count it failed
only after two failing runs, and record the models used.

## Results

| Date | secondo | Claude Code | Codex | Path | Result |
|---|---|---|---|---|---|
| 2026-12-20 | main 82fe160 | 2.1.353 | 0.179.0 | host, all four pairs | B1, A1, R1, C1, D1, D4, J1b, J3, J5 pass (#311); found #309, #310 |
| 2026-12-20 | main 915cfd0 | 2.1.353, haiku for delegate rows | CLI default model | direct | all rows pass. W7 copies `.env`, `app.log` and 998 `gen` files and drops `node_modules/` and `secret.txt` without naming them (#314). W5, W6 and W8 warnings call `.worktreeinclude` matches `worktree_copy` paths (#313). |
