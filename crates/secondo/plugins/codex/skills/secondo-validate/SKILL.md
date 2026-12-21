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
| Review | a backend is usable for `review` | yes |
| Hook line | an ask runs, and `hooks.inbox` is not `false` | no |
| Automatic review request | you are Claude Code, `reviews.trigger` is `auto` or `both`, and `hooks.stop_review` is not set to `false` or `"note"` | no |
| Delegate | the user asked for it, as in `/secondo:validate delegate` | yes |
| Clean state | always | no |

Skip every other check, and give the reason: the setting that rules it out, or
a backend that is missing or signed out. When the user's `backends` list names
a backend that is not usable, that check fails instead.

Tell the user in a few lines which checks will run, which are skipped and why,
and how many are paid. Then run them without waiting for an answer.

## Run them

1. **Setup.** Passes when `setup.actions` is empty, `secondo_config` lists no
   problems, and `secondo --version` matches the installed plugin's version up
   to its `+`. A backend whose `version_status` is `untested` is a note, not a
   failure.
2. **Test repository.** Make one with `mktemp -d` and `git init`, and set a
   test `user.name` and `user.email` in it only. If `secondo_config` shows
   that the repository file exists, copy it in. Commit it with a `calc.py`
   that has an `add(a, b)` function returning `a + b`. Then append this
   without committing it:

   ```python
   def mean(xs):
       """Mean of xs; returns 0 for an empty list."""
       return sum(xs) / len(xs)
   ```

   Pass its path as `workspace` in every ask, review and delegate below, and
   `wait_for_slot_seconds: 300`, so that other running jobs do not get a call
   refused.
3. **Asks.** For each ask that runs, call `secondo_ask` with
   `wait_seconds: 0` and the question "What does add(2, 3) in calc.py return?
   Answer with the number only." Use `mode: "fresh"` for your own provider and
   `mode: "cross"` for the other. Do not collect them yet.
4. **Review.** Call `secondo_review` with `target: "working_tree"` and
   `wait_seconds: 300`, and no `backend` or `mode`. Passes when a finding
   names the division by zero for an empty list and `job.backend` is the one
   the config leads to: a configured one, else the first usable one in the
   list for `review`, else the other provider when it is usable.
5. **Hook line.** Look in your context for a line that starts with
   `[secondo]` and names an ask from step 3. If there is none, run one
   harmless shell command and look again, up to three times. Passes when you
   saw a line before collecting that ask. Quote it.
6. **Collect the asks** with `secondo_job_result` and `wait_seconds: 300`.
   Each passes when the answer is 5 and `job.resolved.mode` is the mode you
   passed.
7. **Automatic review request.** This sends secondo's hook a session start and
   a turn end for the test repository, with a temporary state directory, so
   nothing reaches the user's sessions. It starts no review. In one shell
   command, with `REPO` set to the test repository and `LINES_NEEDED` to
   `reviews.auto_min_lines`:

   ```bash
   export SECONDO_STATE_DIR="$(mktemp -d)"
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

If a call fails, keep its exact error, skip what depends on it and go on.

## Report

Start with one line: how many checks passed, failed and were skipped. Then one
table: check, result, and evidence or reason in a few words. Below it, give the
secondo version, which agent you are, the backend and time of each job, and the
path of the test repository, which stays in place. Then list anything that
looked wrong or confusing, with job IDs and exact error text. If a check
failed, offer to send feedback about secondo with its feedback command or
skill; do not send anything unasked.
