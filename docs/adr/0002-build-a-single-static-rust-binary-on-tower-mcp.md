# 2. Build a single static Rust binary on tower-mcp

Date: 2026-12-19

## Status

Accepted

## Context

Secondo has to run next to Claude Code and Codex on macOS, Linux and Windows. The Claude-to-Codex plugin it succeeds (openai/codex-plugin-cc) is a Node script; much of its bug tracker comes from needing an interpreter on PATH, spawning through a shell, and Windows `.cmd` shims. A Python MCP server with similar goals (amicus) needs Python 3.11 and uv and supports macOS and Linux only.

Options considered: Node or Python (familiar MCP SDKs, but a runtime on every machine), Go (static binaries, no MCP stack we maintain), Rust (static binaries; tower-mcp is maintained by the same author as secondo).

## Decision

We will write secondo in Rust and ship one static binary per platform: macOS arm64 and x86_64, Linux x86_64 and arm64 (musl), Windows x86_64. The same binary runs the MCP server (`secondo serve`), the hook handler (`secondo hook`), `secondo doctor` and the CLI verbs. The MCP server is built on tower-mcp (0.30.4 when this was written).

## Consequences

- No runtime is needed beyond git and the backend CLIs.
- Process control (process groups, Job Objects, parent-death signals) is done in one language on every platform.
- secondo depends on tower-mcp for output schemas, resources, prompts, roots and its TestClient. Gaps are fixed in tower-mcp.
- Contributors need a Rust toolchain; MSRV is 1.90.
