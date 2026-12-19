---
description: Check that secondo and its backends are ready
---

Call the `secondo_backends` MCP tool and report, for each backend, whether
it is installed, its version, and whether it is signed in. If a tool call
fails because the `secondo` server is not running, tell the user that the
`secondo` binary must be on `PATH` and that `secondo doctor` checks the
setup.
