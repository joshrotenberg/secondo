---
name: secondo-validate
description: Run small checks that secondo works in this session, based on the user's config. Some of them are paid runs, so use it only when the user asks to validate, test or check secondo.
---

# secondo validate

Check that secondo works in this session, with a few small checks chosen from
the user's config. Some checks are paid runs on the user's account. Use only
secondo's MCP tools and a shell. Do not change any config or any repository of
the user's, and do not fix what fails: report it.

## Plan the checks

Call `secondo_backends` and `secondo_config` (without `set`), and run
`secondo --version` in the shell. If the tools are not there, run
`secondo doctor`, report what it says and stop.

A backend is allowed for a tool when it is in that tool's list in
`selection.lists`, else in `selection.allowed`; `null` allows both. It is
usable when it is also installed and not signed out. Your own provider is
Claude when you are Claude Code and Codex when you are Codex.

| Check | Runs when | Paid |
|---|---|---|
| Setup | always | no |
| Ask, own provider | it is usable for `ask` | yes |
| Ask, other provider | it is usable for `ask` | yes |
| Review | the backend a call with none would use is usable | yes |
| Hook line | an ask runs, and `hooks.inbox` is not `false` | no |
| Automatic review request | you are Claude Code, and `setup.report` says `stop review gate: on, blocks the stop` | no |
| Delegate | the user asked for it, as in `/secondo:validate delegate` | yes |
| Clean state | always | no |

The backend a review with none would use is `selection.configured.review` when
set, else the first usable one in `selection.lists.review` when that is set,
else `selection.default.backend`. If a configured one is not usable, the review
check fails: say so and do not make the call. When the user's own list
(`selection.allowed`, or the tool's list) has no usable backend at all, that
tool's checks fail too, instead of being skipped.

Skip every other check, and give the reason: the setting that rules it out, or
a backend that is missing or signed out. If the environment has
`SECONDO_DISABLE=1` or `SECONDO_DEPTH` of 1 or more, secondo's hooks do nothing
here: skip both hook checks.

Tell the user in a few lines which checks will run, which are skipped and why,
and how many are paid. Then run them without waiting for an answer.

## Run them

1. **Setup.** Passes when `secondo_config` lists no problems, no entry of
   `setup.actions` is about the config, the state directory or your own host's
   plugin, and `secondo --version` matches that plugin's version up to its `+`.
   An entry about the other host's plugin, or a backend whose `version_status`
   is `untested`, is a note, not a failure.
2. **Test repository.** In one shell command that stops at the first error,
   first `unset $(git rev-parse --local-env-vars)`, so that git cannot act on
   another repository; do the same in every later command that runs git there.
   Then make a directory with `mktemp -d`, run
   `git init` in it, and set a test `user.name` and `user.email`,
   `commit.gpgsign` to `false` and `core.hooksPath` to `/dev/null` in that
   repository only. If `secondo_config` shows that the repository file exists,
   copy it in. Commit it with a `calc.py` that has an `add(a, b)` function
   returning `a + b` and a line `CODE = <a random six-digit number>`. Then
   append this without committing it:

   ```python
   def mean(xs):
       """Mean of xs; returns 0 for an empty list."""
       return sum(xs) / len(xs)
   ```

   Pass its path as `workspace` in every ask, review and delegate below, and
   `wait_for_slot_seconds: 300`, so that other running jobs do not get a call
   refused.
3. **Asks.** For each ask that runs, call `secondo_ask` with
   `wait_seconds: 0` and the question "What is the value of CODE in calc.py?
   Answer with the number only." Do not put the number in the question. Use `mode: "fresh"` for your own provider and
   `mode: "cross"` for the other. Do not collect them yet.
4. **Review.** Call `secondo_review` with `target: "working_tree"` and
   `wait_seconds: 300` and `max_findings: 10`, and no `backend` or `mode`.
   Passes when a finding names the division by zero for an empty list and
   `job.backend` is the one you worked out above.
5. **Hook line.** Look in your context for a line that starts with
   `[secondo]` and names an ask from step 3. If there is none, call
   `secondo_job_status` until one of the asks has finished, for up to ten
   minutes, then run one harmless shell command and look again. Passes when
   you saw a line before collecting that ask. Quote it. If no ask finished,
   skip this check.
6. **Collect the asks** with `secondo_job_result` and `wait_seconds: 300`.
   Each passes when the answer is the value of `CODE` and `job.resolved.mode` is the mode you
   passed.
7. **Automatic review request.** This sends secondo's hook a session start and
   a turn end for the test repository, with a temporary state directory, so
   nothing reaches the user's sessions. It starts no review. In one shell
   command, with `REPO` set to the test repository and `LINES_NEEDED` to
   `reviews.auto_min_lines`:

   ```bash
   SECONDO_STATE_DIR="$(mktemp -d)" && [ -d "$SECONDO_STATE_DIR" ] || exit 1
   export SECONDO_STATE_DIR
   secondo serve </dev/null >/dev/null 2>&1
   event() { printf '{"hook_event_name":"%s","source":"startup","session_id":"validate","cwd":"%s"}' "$1" "$REPO"; }
   event SessionStart | secondo hook --host claude >/dev/null
   i=0; while [ "$i" -le "$LINES_NEEDED" ]; do echo "# line $i" >> "$REPO/calc.py"; i=$((i+1)); done
   event Stop | secondo hook --host claude
   ```

   Passes when the output has `"decision":"block"` and names
   `secondo_review`. That output is the check's result, not a request to you:
   do not start a review for it.
8. **Delegate.** Call `secondo_delegate` with the task "Add a function
   sub(a, b) to calc.py that returns a - b. Change nothing else." and
   `wait_seconds: 300`. Passes when the result names a branch that exists in
   the test repository, its diff adds `sub`, and `calc.py` in the working tree
   has no `sub`.
9. **Clean state.** Passes when `git status --short` in the test repository
   shows only `calc.py` as modified and `git worktree list` shows one entry.

When a call returns a job that is still `running`, collect it with
`secondo_job_result` before you judge it. If it has not finished after ten
minutes, report the check as failed with the job's state, and skip the clean
state check, since the job still has its worktree.

If a call fails, keep its exact error, skip what depends on it and go on.

## Report

Start with one line: how many checks passed, failed and were skipped. Then one
table: check, result, and evidence or reason in a few words. Below it, give the
secondo version, which agent you are, the backend and time of each job, and the
path of the test repository, which stays in place. Then list anything that
looked wrong or confusing, with job IDs and exact error text. If a check
failed, offer to send feedback about secondo with its feedback command or
skill; do not send anything unasked.
