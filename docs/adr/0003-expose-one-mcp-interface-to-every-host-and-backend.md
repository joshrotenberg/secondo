# 3. Expose one MCP interface to every host and backend

Date: 2026-12-19

## Status

Accepted

## Context

The upstream plugin works only from Claude Code toward Codex. Users ask for other hosts and providers, and for tools the agent can call directly and in parallel. Upstream's slash commands were hidden from the agent by `disable-model-invocation`.

## Decision

We will expose the same MCP tools, prompts and resources to every host. Claude Code and Codex are both hosts and both backends from v0.1, in either direction. A host may ask its own provider for a review; that run starts a fresh session with secondo's reviewer prompt and no shared context. Host plugins stay thin: an MCP entry, a skill, slash commands and hook registrations. More backends are added behind one backend trait without changing the tools.

## Consequences

- Any MCP client gets the tools; hooks and plugin slash commands exist only in Claude Code and Codex.
- Every backend supports every verb or reports the gap through `secondo_backends`.
- A backend can be the same CLI as the host, so a recursion guard (`SECONDO_DEPTH`) is required.
- Host-only features (Claude Code plan mode, Codex hook trust) live in plugins and hooks, not in the tools.
