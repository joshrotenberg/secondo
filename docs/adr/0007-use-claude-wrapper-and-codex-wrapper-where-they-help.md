# 7. Use claude-wrapper and codex-wrapper where they help

Date: 2026-12-19

## Status

Proposed

## Context

claude-wrapper and codex-wrapper are Rust crates for driving the two CLIs. A check on 2026-12-18 found that claude-wrapper 0.14.18 and codex-wrapper 0.5.6 cover every flag and event secondo's design uses: print and exec mode, JSON event streams, output schemas, session IDs, resume, native review, process groups. Gaps: neither creates a Windows Job Object (both expose an `on_spawn` hook), claude-wrapper models effort as a fixed enum, and both are tested against CLI releases older than the current ones.

## Decision

We will use the wrappers behind the backend trait where they help. They are not a requirement: a project-local adapter replaces a wrapper wherever it gets in the way.

## Consequences

- General fixes go upstream into the wrapper crates; secondo-specific workarounds stay in secondo.
- The backend trait hides which path a backend uses, so switching later does not touch the tools.
- Contract tests on recorded CLI output catch a wrapper or CLI change before users do.
