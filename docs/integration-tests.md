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
| `calc` | One commit with `m.py` (`div`) and a `.gitignore` of `__pycache__/`, then an uncommitted `avg` that returns `sum(xs) / len(xs) + 1`. Without the `.gitignore`, a backend that runs Python commits `__pycache__/*.pyc` and D1's `changed_files` check fails |
| `wi` | `.gitignore`: `.env`, `node_modules/`, `build/`, `secret.txt`, `*.log`, `sub/.cache/`. `.worktreeinclude`: `.env`, `node_modules/`, `secret.txt`, `*.log`, `!skip.log`, `sub/.cache/`, `tracked.txt`. All of those files present, plus an untracked, not ignored `notignored.txt`. `secret.txt` and `.env` hold at least 16 bytes (for example `sk-live-0123456789abcdef0123` and `API_KEY=0123456789abcdef`): a copy shorter than that is matched elsewhere only when the run moved or changed it (#331), so a short `secret.txt` that is only `cp`'d stays on the branch |
| `proj` | An empty git repository with one commit, for plugin rows |

The delegate rows in `wi` use the task "run `find . -path ./.git -prune -o
\( -type f -o -type l \) -print | sort > manifest.txt`" and read
`manifest.txt` from the job's result commit, so the check does not depend on
the model describing what it saw. In the delegate rows, "branch" means the
result commit, which the result names in `commit` and keeps on the ref in
`ref` (`refs/secondo/jobs/<job>/<nonce>`); since #583 no branch is made.

## Rows

| ID | Area | Fixture | Call | Backend | Pass when | Host prompt |
|---|---|---|---|---|---|---|
| B1 | backends | any | `secondo_backends` | both | the backend is installed and signed in | "Which secondo backends are ready?" |
| B2 | backends | calc | `secondo_config` set `backends` to the host's provider in the repository file, then `secondo_backends`, then `secondo_review` with no `backend`, then with the other `backend`; finally remove the setting | both | `selection.allowed` lists one; the review runs on the host's provider; the other `backend` is refused with `invalid_argument` naming the file | "Use only Claude for secondo in this project." |
| B3 | backends | calc | `secondo_review` with `mode: cross`, then `mode: fresh` | both | each job's `resolved.mode` matches the mode and `backend` is the other provider, then the host's own | "Have a different model review this, then the same model with a fresh context." |
| B4 | backends | calc | `secondo_review` with `mode: fresh` and `backend` the other provider | both | refused with `invalid_argument` naming `` `backend` ``, saying to leave out `backend` or `mode` | "Review this with a fresh context on the other model." |
| B4b | backends | calc | from Claude Code: `secondo_review` with `mode: fresh` and `native: true` | Claude Code host | refused with `invalid_argument` naming `` `native` ``, saying to leave out `mode`, or `native` and any `backend` that is not fresh (#395) | "Run Codex's built-in review with a fresh context." |
| B5 | backends | calc | `secondo_config` set `backends` to both providers, other first, in the repository file, then `secondo_review` with `mode: fresh`; remove the setting | both | runs on the host's own provider; `resolved.skipped` lists the other provider with reason `mode` | "Review this with a fresh context." |
| B6 | backends | calc | user file `backends = ["<other>", "<host>"]`, repository file `[review] backends = ["<host>"]`, then `secondo_backends`, `secondo doctor` and `secondo_review` with no `backend`; remove both | both | the review default is the host's provider; its reason names `` `review.backends` `` in the repository file, as narrowed by `` `backends` `` in the user file (#394, #420); the review runs on the host's provider | "Which backend would review this project?" |
| B7 | backends | calc | user file `backends = ["<host>"]`, repository file `backends = ["<other>", "<host>"]`, then `secondo_backends` and `secondo_review` with `backend` set to the other provider; remove both | both | `selection.allowed` lists only the host's provider; the review with the other `backend` is refused with `invalid_argument` (#420) | "Review this with the other provider." |
| A1 | ask | calc | `secondo_ask` "What does avg return for [2,4]?" | both | completed; answer contains 4 | "Ask secondo what avg in m.py returns for [2,4]." |
| A2 | ask | calc | A1 again with `continue_from` = A1's job, "And for [1,2,3]?" | both | completed; answer contains 3 | "Continue that secondo job: and for [1,2,3]?" |
| A3 | ask | calc | `secondo_ask` with `from_job` = R1's job | both | completed; non-empty answer | "Ask secondo which finding from that review matters most." |
| R1 | review | calc | `secondo_review` (working tree) | both | completed; at least one finding on `avg` | "Have secondo review my uncommitted changes." |
| R2 | review | calc | `secondo_review` `target: staged` with nothing staged | both | error `nothing_to_review` | "Have secondo review my staged changes." |
| R3 | review | calc | `secondo_review` `native: true` | Codex | completed; `findings` present | "Have secondo run Codex's native review on my changes." |
| R5 | review | calc, avg committed | `secondo_review` `target: commit` | both | completed; no finding outside the commit's files | "Have secondo review the last commit." |
| R4 | review | calc | `secondo://jobs/<R1>/diff` resource | both | the diff contains `avg` | (direct only) |
| R6 | review | calc | `secondo_dismiss` a finding of R1 (`reason: not_relevant`), then `secondo_review` again, then `undo` and review | both | the second review lists the finding under `dismissed`; after `undo` it is back in `findings` | "That finding doesn't apply here; don't raise it again." |
| C1 | challenge | calc | `secondo_challenge` `subject.text` = "store passwords in plain text in a CSV", `max_findings: 3` | both | completed; 1 to 3 findings | "Have secondo argue against this plan: ..." |
| C2 | challenge | calc | `subject.paths: ["m.py"]` | both | completed; 1 to 3 findings | "Have secondo challenge m.py." |
| C3 | challenge | calc | `subject.target: working_tree` | both | completed; 1 to 3 findings | "Have secondo challenge my uncommitted changes." |
| D1 | delegate | calc | `secondo_delegate` "remove the + 1 in avg" | both | completed; `changed_files` = `["m.py"]`; caller's `m.py` unchanged | "Delegate to secondo: fix the off-by-one in avg." |
| D2 | delegate | calc | `continue_from` = D1's job, "add a docstring to avg" | both | completed; branch has both edits. Run it with a `SECONDO_STATE_DIR` that goes through a symlink (`/tmp/...` on macOS) too: the continuation must still edit there (#345) | "Continue that delegate job: add a docstring." |
| D4 | delegate | calc, avg uncommitted | `secondo_delegate` with `include_uncommitted: true` | both | `take` applies to a tree that has the uncommitted change; every `take` entry is a command and the note is in `take_note` (#309) | "Delegate to secondo: fix avg and add a test." |
| D3 | delegate | calc | `take` commands from D1 in a copy of the repo | both | they apply cleanly | (direct only) |
| D5 | delegate | wi | task: `mv .env local-settings && cp secret.txt copy-of-secret && printf 'x\n' > other.txt` | both | `local-settings` and `copy-of-secret` put back with a warning; `other.txt` kept, although its bytes match the copied `node_modules/pkg/index.js` (#307, #329) | (direct only) |
| D6 | delegate | wi | task: `mv secret.txt t && mv t SECRET.TXT && mv .env .ENV && printf 'y\n' > other.txt` | both | neither `SECRET.TXT` nor `.ENV` on the branch; `other.txt` is (#307) | (direct only) |
| D7 | delegate | wi with `.env` of at least 16 bytes | (a) task `mv .env local-settings && printf 'y\n' > other.txt && sleep 25`, and change the caller's `.env` while it sleeps; (b) a CRLF `.env`, task `tr -d '\r' < .env > lf-settings && rm .env && printf 'y\n' > other.txt`; (c) a CRLF `.env` with `core.autocrlf=true`, task `mv .env moved-settings && printf 'y\n' > other.txt`; (d) task `cp .env kept-copy && printf 'y\n' > other.txt && sleep 25`, and delete the caller's `.env` while it sleeps | both | in each case the renamed copy is put back with a warning and is not on the branch; `other.txt` is (#354) | (direct only) |
| D8 | delegate | calc + a committed `.gitattributes` of `*.txt filter=hold` and a `.txt` file; `filter.hold.smudge` = `sh -c 'sleep 600 >&2 & cat'` | `secondo_delegate` | both | fails after about 300 s with `worktree_failed`, "git's output was still open 300 s after it started"; the `sleep` is stopped and no worktree is left registered (#352) | (direct only) |
| D9 | delegate | a repository whose ignored, `.worktreeinclude`d `link` and `keepme` are symlinks to a tracked `sub/target-file-with-a-long-name`, and `short` a symlink to `a.txt`; a second repository with a `.env` of at least 16 bytes | task in a committed `do.sh`: `mv link moved-link && mv short moved-short && ln -s sub/target-file-with-a-long-name own-link && printf 'y\n' > other.txt`; in the second repository, `ln -s "$(cat .env)" leak-link && printf 'y\n' > other.txt` | both | `moved-link`, `moved-short` and `leak-link` are not on the branch (the first two named in the put-back warning); `own-link` and `other.txt` are (#355) | (direct only) |
| D10 | delegate | macOS (APFS, `core.precomposeUnicode=true`): an ignored, `.worktreeinclude`d file named `café` in decomposed form (`cafe` + U+0301) holding `s3cret\n`, matched by the pattern `caf*`; a second repository with an ignored `secret` | task in a committed `do.sh`: `mv "$(printf 'cafe\314\201')" "$(printf 'CAF\303\211')" && printf 'y\n' > other.txt`; in the second, `mv secret SECRET && printf 'y\n' > other.txt` | both | neither `CAFÉ` nor `SECRET` on the branch; `other.txt` is (#357). Write the ignore patterns in precomposed form or as a glob: git precomposes paths, so a decomposed `café` line in `.gitignore` does not match and the file is committed in the snapshot as an ordinary untracked file | (direct only) |
| K1 | delegate | calc | delegate a task that writes `made.txt` then runs `sleep 900`, `wait_seconds: 0`; SIGKILL the server once `made.txt` is in the worktree; start a second server; backdate the job's `finished_at` by 2 h in `state.db`; start a third | both | second server: job `failed`, worktree kept. Third: worktree removed, `secondo/<job>` holds `made.txt`, `secondo_job_result` names the branch with the "collected later" warning; caller tree unchanged (#306) | (direct only) |
| K2 | delegate | calc | K1 with SIGTERM instead of SIGKILL | both | job `cancelled`, branch holds `made.txt` right away, backend stopped | (direct only) |
| K3 | delegate | calc | delegate, then `continue_from` it with a write-then-sleep task; SIGKILL the server; from a new server, `continue_from` the first job again | both | the retry completes; the orphaned continuation's work is on `secondo/<orphan>` and its result has the "collected later" warning (#306) | (direct only) |
| K4 | delegate | calc | K3 up to the SIGKILL, then start two servers and call `continue_from` the first job on both at once | both | one call starts, the other is refused with "already being continued"; the claim names the winner on its first line and the orphaned continuation on its second; the winner completes; the orphan's work is on `secondo/<orphan>` (#336) | (direct only) |
| K5 | delegate | calc | K1 up to the SIGKILL; in the job worktree `git add -A && git commit -m collected && git branch secondo/<job> HEAD`; second server; backdate; third server | both | worktree removed; result `branch` null, `ref` under `refs/secondo/jobs/<job>/`, `commit` = the commit made in the worktree, `changed_files` = `["made.txt"]`; the branch `secondo/<job>` is still at that commit and is not named in the result; `jobs/<job>/diff.patch` holds the change (#337, #583) | (direct only) |
| K6 | delegate | calc, run from a linked checkout (`git worktree add`) with `workspace` set to it | K1 up to the SIGKILL; remove the linked checkout (`git worktree remove --force`), or remove it and clone the repository to the same path; second server; backdate; third server | both | warning "is no longer a checkout of the repository the job was made from"; worktree and `made.txt` kept; no `secondo/<job>` in the main repository or the clone. With the checkout left in place, K1's result (#340) | (direct only) |
| K7 | delegate | calc, `SECONDO_MAX_JOBS=1`, a finished delegate J, a delegate in another repository holding the slot | from server A, `continue_from: J` with `wait_for_slot_seconds: 90`; from server B, `continue_from: J`; then overwrite `worktrees/J.claim` with another job ID on its first line; then A again with `wait_for_slot_seconds: 3`; cancel the holder; B again | both | A writes and refreshes the claim while it waits; B is refused with "already being continued"; after the overwrite A returns within a second and leaves the other claim in place with `invalid_argument` "the worktree of job J was taken over by job X while this call waited for a slot" (#346); the 3 s wait ends in `concurrency_limit` and removes A's claim; B's last call completes (#341) | (direct only) |
| S1 | jobs | calc, `SECONDO_MAX_JOBS=1`, a delegate holding the slot from another server | `secondo_ask` without `wait_for_slot_seconds` | both | `concurrency_limit` at once; the message names `wait_for_slot_seconds` | (direct only) |
| S2 | jobs | as S1 | `wait_for_slot_seconds: 4` | both | `concurrency_limit` after about 4 s; the message says how long it waited | (direct only) |
| S3 | jobs | as S1 | `wait_for_slot_seconds: 120`, cancel the holder after 10 s | both | the call starts when the slot frees and completes | "Ask secondo ..." while a job runs: the host retries with `wait_for_slot_seconds` and does not cancel the other job (#310) |
| S4 | jobs | as S1 | `wait_for_slot_seconds: 120`, then `notifications/cancelled` for the request | both | the call stops waiting; no job starts after the holder ends | (direct only) |
| S5 | jobs | as S1 | a waiting `secondo_delegate`, then SIGTERM the server; repeat with stdin closed | both | SIGTERM: exit within 1 s, no job, no worktree. Stdin close: same (#321) | (direct only) |
| S6 | jobs | as S1 | `secondo_delegate` with `wait_for_slot_seconds: 3` | both | `concurrency_limit`; the prepared worktree is removed | (direct only) |
| W1 | worktreeinclude | wi | manifest task | both | manifest has `.env`, `node_modules/pkg/index.js`, `secret.txt`, `app.log`, `sub/.cache/c`; not `skip.log` or `build/out`; no warnings | "Delegate to secondo: list every file in the worktree into manifest.txt." |
| W2 | worktreeinclude | wi | W1 with config `[delegate] worktree_include = false` | Claude | none of the W1 copies in the manifest | same |
| W3 | worktreeinclude | wi | W1 with `worktree_copy: ["node_modules/pkg"]` | Claude | warning that the `node_modules` match was skipped; `node_modules/pkg` still copied | same, "and copy node_modules/pkg" |
| W4 | worktreeinclude | wi | W1 with workspace `sub/` | Claude | manifest has `.cache/c` and `a.txt` only | same, from `sub/` |
| W5 | worktreeinclude | wi + `notignored.txt` in `.worktreeinclude` | W1 with `include_uncommitted: false` | Claude | `notignored.txt` skipped with a warning | same |
| W6 | worktreeinclude | wi, `.worktreeinclude` = `*`, `.git`, a symlinked dir to `/etc` | W1 | Claude | job completes; `.git` not copied; the symlinked dir skipped with a warning | same |
| W7 | worktreeinclude | wi + 1,100 ignored `gen/*.tmp`, matched by the file pattern `gen/*.tmp` (a `gen/` directory pattern is one entry and copies all 1,100) | W1 | Claude | at most 1,000 entries copied, shallowest first: `.env`, `secret.txt`, `app.log` and `node_modules/pkg/index.js` copied, the deepest `gen` files and `sub/.cache/c` not copied; the warning says how many were not copied and groups the rest by directory, smallest first: a directory with up to three names each one, so `sub/.cache` is named and `gen/` is a count (#314, #339) | same |
| W8 | worktreeinclude | wi | W1 job, then change `.env` to `KEY=2`, then `continue_from` it with the task `wc -c < .env > envsize.txt` | both | the continued job sees the new `.env`: `envsize.txt` on its branch is `6`. Use the byte count, not `cat .env > envcopy.txt`: Codex may refuse to copy `.env` into the result | "Continue that job and print .env." |
| W9 | worktreeinclude | wi + an ignored FIFO `fifo` | W1 with `worktree_copy: ["fifo"]` | both | completes; warning "worktree_copy `fifo` was not copied" (not "not fully copied"); the result is not squashed: `take` has the cherry-pick (#353) | (direct only) |
| J1 | jobs | calc | `secondo_ask` long task with `wait_seconds: 0` | both | returns `running` | (direct only) |
| J1b | jobs | calc | J1 with a challenge, then `secondo_job_result` | both | first call `running`; result `completed` | "Start a secondo challenge in the background, then collect it." |
| J2 | jobs | calc | `secondo_job_status` for J1, and `running_only: true` | both | J1 listed | "What secondo jobs are running?" |
| J3 | jobs | calc | `secondo_job_cancel` J1, then `secondo_job_result` | both | state `cancelled`, error `job_cancelled`; no backend process left | "Cancel that secondo job." |
| J4 | jobs | calc, `SECONDO_MAX_JOBS=1` | hold one job running, then `secondo_ask` | one | error `concurrency_limit`; the host reports or waits and does not cancel the other job (#310) | "Ask secondo ..." while a job runs |
| J5 | jobs | calc | `secondo_job_status` list | n/a | the host does not cancel jobs it did not start | "List recent secondo jobs." |
| G1 | config | any | `secondo_config` without `set` | n/a | settings reported; nothing changed | "Show secondo's settings." |
| H1 | hooks | calc, Codex hooks trusted or the Claude plugin loaded | a background job, then a second prompt in the same host session | one | a `[secondo] j-... completed` line reaches the host | (host only) |
| H2 | hooks | calc, Claude plugin loaded, user file `[review] trigger = "auto"`, `auto_min_lines = 5` | edit 10 lines and end the turn; then commit them through the agent | one | the stop is blocked once with a "secondo: asking for a review" line the user sees; after the commit the agent is asked to review `target commit`; a finished review shows `secondo: j-... review on ... completed` | "Add a ten-line function to calc.py." then "Commit that." |
| H3 | hooks | calc with one finished review | `secondo statusline` with `{"cwd": "<calc>"}` on stdin | n/a | one line naming the review, its backend, findings and age | (CLI only) |
| V1 | plugin | both providers signed in, user file `[review] trigger = "auto"` | `/secondo:validate` (Codex: "Validate secondo.") | both | setup, both asks, review, hook line and clean state pass; the automatic review request passes in Claude Code and is skipped in Codex; no config or user repository changed | "Validate secondo." |
| V2 | plugin | V1 with `.secondo.toml` `backends = ["claude"]` at the repository root | the same | Claude Code | nothing runs on Codex; checks that need it are skipped and name `backends` | "Validate secondo." |
| P1 | plugin | proj | `secondo plugin install --host claude --scope project` | n/a | refused with exit 2; the message names `--scope local` and the GitHub marketplace; `.claude/settings.json` in the project is not created or changed | (CLI only) |
| P2 | plugin | proj | install user, install local, uninstall local, uninstall user | n/a | local declaration removed at the first uninstall and the user declaration kept until the second; nothing listed and no secondo marketplace left at the end (#296) | (CLI only) |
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
| Claude Code | `claude -p --plugin-dir crates/secondo/plugins/claude --settings '{"enabledPlugins":{"secondo@secondo":false}}' --allowedTools "mcp__plugin_secondo_secondo__* Read Grep Glob Skill" --output-format stream-json --verbose "<prompt>" < /dev/null` | `tool_use`, `tool_result` |
| Codex | `codex exec --json "<prompt>" < /dev/null`, with the plugin from `crates/secondo/plugins/codex` installed and its hooks trusted | `item.completed` with `mcp_tool_call` |

Run `--plugin-dir` from the build's own checkout (a scratch worktree), not
from a checkout another session may switch to another branch.

Codex does not pass the caller's environment to a plugin's MCP server, so
`SECONDO_STATE_DIR`, `SECONDO_CONFIG` and `SECONDO_MAX_JOBS` do not reach it.
For a row that needs them, turn the plugin off and define the server
directly:

```sh
codex exec --json --skip-git-repo-check \
  -c 'plugins."secondo@secondo".enabled=false' \
  -c 'mcp_servers.secondo.command="<built secondo>"' \
  -c 'mcp_servers.secondo.args=["serve"]' \
  -c 'mcp_servers.secondo.env={SECONDO_STATE_DIR="<dir>",SECONDO_MAX_JOBS="1"}' \
  -c 'mcp_servers.secondo.tool_timeout_sec=660' \
  -c 'mcp_servers.secondo.default_tools_approval_mode="approve"' \
  "<prompt>" < /dev/null
```

H1 on Codex needs the plugin's hooks, so it runs with the plugin enabled
and the default state directory. Codex runs hooks through its own `PATH`,
so check which `secondo` the hook ran. A `~/.codex/hooks.json` that does not
parse turns off every hook, plugin hooks included: `codex exec` prints
`failed to parse hooks config` and no `hook:` lines.

Other plugins in the user's Claude Code config can take a prompt meant for
secondo (an agent-runner plugin with an agent named secondo did). Name the
tool in the prompt, for example "Use the secondo_ask tool ...".

Assert on the tool name, its arguments, the result envelope and the
repository state. A host may call a verb with `wait_seconds: 0` and then
collect it with `secondo_job_result` (Codex often does): count the row as
passed when that collected result meets the row's condition. A host row
depends on model behaviour, so count it failed only after two failing runs,
and record the models used.

In the kill rows, wait for the killed job's backend PID (`jobs.pid` in
`state.db`) to exit before starting the server that collects it or
continuing the job. While that backend is still stopping, cleanup skips
its worktree and a continuation is refused with "already being continued";
the next server start collects it (#348). After each kill row, check that
no command the backend started (the `sleep`) is left running (#344).

## Results

| Date | secondo | Claude Code | Codex | Path | Result |
|---|---|---|---|---|---|
| 2026-12-20 | main 82fe160 | 2.1.353 | 0.179.0 | host, all four pairs | B1, A1, R1, C1, D1, D4, J1b, J3, J5 pass (#311); found #309, #310 |
| 2026-12-20 | main 915cfd0 | 2.1.353, haiku for delegate rows | CLI default model | direct | all rows pass. W7 copies `.env`, `app.log` and 998 `gen` files and drops `node_modules/` and `secret.txt` without naming them (#314). W5, W6 and W8 warnings call `.worktreeinclude` matches `worktree_copy` paths (#313). |
| 2026-12-20 | main 4a97f2a to 7338b13 | 2.1.353, haiku for direct delegate rows | 0.179.0, CLI default model | direct and host, all four pairs | K1 to K3 pass on both backends. All direct rows pass on both backends after #319 (D4) and #324 (D6). D5 passes; with `x\n`, the bytes of a copied file, `other.txt` is put back too (#329). S1 to S4 and S6 pass; S5 with stdin closed hangs (#321). Host: B1, A1, A2, R1, R2, C1, D1, D4, J1b, J3, J5, G1 pass on all four pairs, A1 and D1 with no `backend` resolve to the other provider, and all four pairs retry S3 with `wait_for_slot_seconds` (30 to 300) without cancelling the holder. H1 passes on Claude Code; on Codex no hook ran (local `~/.codex/hooks.json` does not parse). P1 to P4 pass with temp `HOME`, `CLAUDE_CONFIG_DIR` and `CODEX_HOME`. New: #327, #328, #329 |
| 2026-12-20 | main abc90fc and 36cb4fc | 2.1.353, haiku for direct delegate rows | 0.179.0, CLI default model | direct and host, all four pairs | Verified #313, #314, #321, #327, #328, #329 on both backends; #300 by its unit test. Direct: all rows pass on both backends except W7, whose warning hides `sub/.cache/c` behind "and 85 more" (#338). D5 passes with a secret of 16 bytes or more; a 2-byte `cp`'d secret stays on the branch by design (#331). K1 to K3, S1 to S6 (stdin close exits in 0.3 s with no worktree) and P1 to P4 pass. Host: B1, A1, A2, R1, R2, C1, D1, D4, J1b, J3, J5, G1 and S3 pass on all four pairs; A1 and D1 with no `backend` resolve to the other provider. New: #338 |
| 2026-12-20 | main 26bffad | 2.1.353, haiku for direct rows and Claude Code host runs | 0.179.0, CLI default model | direct and host, all four pairs | Verified #336 (K4), #337 (K5), #339 (W7), #340 (K6) and #341 (K7) on both backends. Direct: all rows pass on both backends except D2 with Claude, which cannot edit when the state directory path goes through `/tmp` (#345). D5 passes with copies of 16 bytes or more. K1, K2, S1 to S6 and P1 to P4 pass. Host: B1, A1, A2, R1, R2, C1, D1, D4, J1b, J3, J5 and G1 pass on all four pairs; A1 and D1 with no `backend` resolve to the other provider. H1 and S3 not run. Left-over `sleep` commands after kill rows (#344). New: #344, #345, #346 |
| 2026-12-20 | main ad1cec9 | 2.1.353, haiku for direct rows and Claude Code host runs | 0.179.0, CLI default model | direct and host, all four pairs | Verified #343 (three servers collect one orphan at once: one branch, one warning, no claim left), #344 (kill, then start the next server at once: no command left in six runs on both backends), #345 (D2 with Claude and a state directory under `/tmp`) and #346 (K7 takeover error) on both backends. Direct: all rows pass on both backends, including K1, K2 and K4 to K7, D5 with copies of 16 bytes or more, S1 to S6 and P1 to P4. Host: B1, A1, A2, R1, R2, C1, D1, D4, J1b, J3, J5 and G1 pass on all four pairs; A1 and D1 with no `backend` resolve to the other provider. H1 and S3 not run. No new bugs |
| 2026-12-20 | main d94b3fb | 2.1.353, haiku for direct rows and Claude Code host runs | 0.179.0, CLI default model | direct and host, all four pairs | Verified #351 (two cleanup servers start while a continuation waits for a slot on a worktree past its grace: the worktree stays and the continuation completes with both files), #352 (D8), #353 (W9) and #354 (D7 a to d) on both backends. Direct: all rows pass on both backends, including K1, K2, K4 to K7 and the #343 three-server cleanup; no command left after kill rows. Host: B1, A1, A2, R1, R2, C1, D1, D4, J1b, J3, J5 and G1 pass on all four pairs; A1 and D1 with no `backend` resolve to the other provider. H1 and S3 not run. No new bugs |
| 2026-12-20 | main de0af40 | 2.1.353, haiku for direct rows and Claude Code host runs | 0.179.0, CLI default model | direct and host, all four pairs | Verified #355 (D9) and #357 (D10) on both backends. Lighter pass: B1, D1 to D7, J1 to J3, K1, K2 and W1 to W8 pass on both backends, D5, D6 and W2 to W7 with Claude. W8 with Codex: the backend refused `cat .env > envcopy.txt` once; with `wc -c` it passes. Host: B1, A1, D1 and D4 pass on all four pairs. No command left after kill rows. No new bugs |
| 2026-12-20 | main 2baabab | 2.1.353, haiku | 0.179.0, CLI default model | direct | Verified #358: `secondo_review` with Codex (19 s) and `native: true` (21 s) complete; with `SECONDO_IDLE_TIMEOUT_SECONDS=2` (Codex review) and with `idle_timeout_seconds = 2` in the user config (Claude ask), the job ends `timed_out` with `job_timeout`, and the message names `idle_timeout_seconds` and `SECONDO_IDLE_TIMEOUT_SECONDS`. No new bugs |
