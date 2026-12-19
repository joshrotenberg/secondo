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

Delegate is added once its containment fixes land.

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
