# 4. Build secondo rather than contribute to amicus

Date: 2026-12-19

## Status

Accepted

## Context

amicus (briandconnelly/amicus, v0.21.0 in December 2026) already offers a multi-provider MCP server with Codex, Claude and Pi backends and about 20 tools. It is Python, supports macOS and Linux, has no Claude delegate and ships no slash commands. Contributing there was the alternative to building secondo.

## Decision

We will build secondo for now and see how it goes. The differences are architectural rather than incremental: one static binary, Windows support, hooks and a stop gate, delegate on every backend, and a smaller tool set.

## Consequences

- secondo credits amicus and may borrow ideas from its MIT-licensed ADRs.
- We revisit this if secondo stalls or amicus closes the gaps.
