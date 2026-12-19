# 8. Borrow hook discipline from seguimi without merging it

Date: 2026-12-19

## Status

Proposed

## Context

Hooks run on every prompt, tool call and stop, so they must be fast and harmless. The upstream plugin's hooks grew the host's env file on every start, looped on the stop gate, gave users no way out of it, and cost time even when turned off. seguimi, an existing hook-driven follower for coding sessions, already handles these problems.

## Decision

We will take seguimi's hook discipline (one short process, one database transaction, exit 0 on any error, never call a model), its recursion guard, its rate-limited delivery channels, its gate rules and its findings lifecycle (fixed, wrong, not_now, stale). We will not merge seguimi into secondo, and we leave out several followers per session, focus presets, staggering and transcript reading.

## Consequences

- Shared code, if any, moves into crates both projects use.
- secondo's hooks get their own golden and latency tests.
- Whether seguimi becomes secondo's Watch mode is decided after v0.2.
