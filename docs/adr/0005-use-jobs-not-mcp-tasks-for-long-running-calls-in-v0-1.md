# 5. Use jobs, not MCP tasks, for long-running calls in v0.1

Date: 2026-12-19

## Status

Proposed

## Context

Reviews and delegated tasks can take minutes. The MCP tasks extension (protocol 2025-11-25) lets a client run a tool call as a task and poll it. On 2026-12-18 we tested both hosts with an MCP server that advertises tasks: Claude Code 2.1.353 (protocol 2025-11-25) and codex-cli 0.177.4 (protocol 2025-06-18) declare no tasks capability, never send a `task` parameter, and call a tool marked `taskSupport: required` as a plain call. Both send a `progressToken`. Codex completed 90 s and 150 s tool calls without a timeout.

## Decision

We will use durable jobs for long-running calls in v0.1. A paid tool holds for `wait_seconds` (default 120), then returns the running job; the host follows up with `secondo_job_result`. Progress goes out as MCP progress notifications. MCP tasks move to v0.3 and are added on top of jobs when hosts negotiate them.

## Consequences

- Every paid tool works as a plain call in every host.
- No tool may require tasks.
- `secondo doctor` warns when a Codex `tool_timeout_sec` for secondo is lower than `wait_seconds`.
- The test is repeated when either host's MCP client changes protocol version.
