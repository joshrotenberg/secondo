# Live smoke runs

`crates/secondo/tests/live.rs` runs `secondo serve` against the real Claude
Code and Codex CLIs with short prompts. The tests are ignored and also need
`SECONDO_LIVE=1`, so CI never calls a model.

```bash
SECONDO_LIVE=1 cargo test -p secondo --test live -- --ignored --test-threads 1 --nocapture
```

Each test uses a temp state directory, secondo config and git repository,
and inherits the CLI's own config and sign-in. `SECONDO_LIVE_CLAUDE_MODEL`
(default `haiku`) and `SECONDO_LIVE_CODEX_MODEL` (default: the CLI's own)
pick the models.

Per backend it checks:

- `secondo_backends` finds the CLI installed.
- `secondo_ask` reads a file and answers.
- `continue_from` resumes that ask's session.
- `secondo_review` of an uncommitted off-by-one finds a finding in `calc.py`.
- `secondo_challenge` of a bad plan returns findings.

`live_claude_delegate_continue` runs a delegate job and two `continue_from`
jobs on top of it, and checks that the session is resumed and the branch has
all three edits.

## Results

| Date | OS | secondo | Claude Code | Codex | Result | Durations (ask, continue, review, challenge) |
|---|---|---|---|---|---|---|
| 2026-12-19 | macOS 27.2.1 arm64 | main d4fa2c8 | 2.1.353, haiku | 0.179.0, CLI default model | pass | Claude 3.3, 1.6, 8.2, 14.0 s; Codex 8.4, 5.1, 29.4, 33.3 s |
| 2026-12-19 | Linux 6.12 x86_64 (Fly Sprite) | main ae11ea8 | 2.1.319, haiku | not run | Claude pass | Claude 13.1, 2.1, 6.4, 20.2 s |
| 2026-12-19 | Linux 6.12 x86_64 (Fly Sprite) | main 53bc19d | not run | 0.163.0, CLI default model | Codex fail (environment) | Codex's sandbox cannot start on a Sprite: every command fails with `bwrap: Unexpected capabilities but not setuid`, read-only included. Secondo returned the CLI's answer as given. |

Codex on Linux needs a host where bubblewrap runs unprivileged, such as a
normal VM or a Linux desktop. Claude Code's Bash sandbox also uses
bubblewrap on Linux, so delegate's write limits cannot be checked on a
Sprite either.

## Codex hooks

Checked by hand on 2026-12-19, macOS 27.2.1 arm64, codex-cli 0.179.0, with
the secondo plugin installed and its hooks approved in `/hooks`. A
pass-through script in place of `~/.cargo/bin/secondo` saved each hook's
stdin, output and parent process for one `codex exec` run. The real binary
was put back after the run.

- Codex ran `secondo hook --host codex` for SessionStart, UserPromptSubmit,
  PostToolUse and SessionEnd, each as a direct child of the `codex` process
  (the `exec` in the hook command), with the session's working directory.
  All four exited 0 with no output, and Codex reported them `Completed`.
- The events, with IDs and paths replaced, are the
  `crates/secondo-hooks/fixtures/codex-0.179.0-*.json` fixtures.
  `parses_recorded_codex_events` and
  `codex_hooks_record_the_session_from_recorded_events` replay them.
- A second run had the script answer UserPromptSubmit with
  `{"hookSpecificOutput":{"hookEventName":"UserPromptSubmit","additionalContext":"..."}}`,
  the shape secondo prints. The model quoted the text back, so Codex adds
  `additionalContext` to the turn.
- Codex approves a plugin's hooks against a hash of the whole plugin
  directory. Any change under `crates/secondo/plugins/codex/`, a skill edit included,
  turns the hooks off until they are approved again; `codex exec` then
  prints only `hook: <Event> Failed` (#199).
- Codex clamps a SessionEnd hook to 3 seconds; the plugin asks for 3 (#200).
