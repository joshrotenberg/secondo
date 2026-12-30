# Troubleshooting

Start with `secondo doctor` in the affected workspace, or call
`secondo_backends` from the affected host. Both show the backend versions,
sign-in state, config paths and plugin setup without running a model. If you
have a structured error, look it up in the [error reference](reference.md#errors).

## Codex cuts off a call

Check the Codex MCP server's `tool_timeout_sec`. It needs to exceed the sum of
`wait_seconds` and any `wait_for_slot_seconds` you pass. Either raise the MCP
timeout and reopen the Codex session, or lower `wait_seconds` and collect the
result separately. If a call was cut off, check `secondo_job_status` before
starting a new job. See the [Codex setup example](../README.md#without-a-plugin).

## Codex hooks stop firing after a plugin update

Codex associates hook trust with the plugin contents. Even a change to a
skill in the plugin can invalidate that trust. Open `/hooks` in Codex,
inspect the Secondo hooks and approve them. A non-interactive run may show
only `hook: <Event> Failed`. See [Hooks](hooks.md).

## A job is still running when the tool returns

`wait_seconds` limits how long the tool call waits. The job can continue in
the background until it finishes or reaches a job timeout. Use the response's
`next_step` to call `secondo_job_result` with the same job ID, or use
`secondo_job_status` to check its progress. See [Jobs](reference.md#jobs).

## The plugin and binary versions differ

Check which `secondo` the host finds on `PATH`. Once it points to the
intended binary, run `secondo plugin install --host claude` for Claude Code
or `secondo plugin install --host codex` for Codex. Open a new host session
and run `secondo doctor` again. See [Plugins](reference.md#plugins).

## The backend sandbox cannot start on Linux

If the backend reports a `bwrap` error, check that Bubblewrap is available
and can run unprivileged. A restricted container can prevent the Codex
sandbox from starting even for read-only jobs, or keep Claude Code's Bash
sandbox from starting for delegate jobs. Use a Linux host or VM where the
backend's sandbox can run. See the [Claude Code sandbox setup guide](https://code.claude.com/docs/en/sandbox-setup).

## A backend is signed out

Sign in with `claude auth login` for Claude Code or `codex login` for Codex.
Use the same account and CLI config directory that the host uses to launch
the backend. The backend selector caches sign-in checks for up to two
minutes. See [Choosing a backend](reference.md#choosing-a-backend).

## Report a problem

If the problem persists, use `secondo feedback` to gather the details for a
report. See [Feedback](reference.md#feedback).
