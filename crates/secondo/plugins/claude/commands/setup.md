---
description: Check that secondo and its backends are ready
---

Call the `secondo_backends` MCP tool and report, for each backend, whether
it is installed, its version, and whether it is signed in. Then report its
`setup` section: the state directory, the Claude Code and Codex plugins,
Codex hook trust and the tool timeout. List every entry of `setup.actions`
as something to do; if it is empty, say the setup needs nothing.

Then report `selection`: which backends are allowed (`allowed`, `null` for
all, and `allowed_by`, the file that limits them), any backend configured per
tool, and `default.reason`, the backend a call with none would use and why.
To use one provider only in this project, set `backends` (for example
`["claude"]`) in the repository file with `secondo_config`.

If the user asks to change a setting, such as turning on the stop review
gate (`hooks.stop_review`: `true` blocks the stop and asks for a review,
`"note"` only suggests one on the next prompt), call `secondo_config` with
`{"set": {"key": ..., "value": ...}}` and report the file it changed. The
change applies to the next call without a restart.

If a tool call fails because the `secondo` server is not running, tell the
user that the `secondo` binary must be on `PATH` and that `secondo doctor`
checks the setup.
