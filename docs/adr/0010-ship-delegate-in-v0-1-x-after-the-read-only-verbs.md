# 10. Ship delegate in v0.1.x, after the read-only verbs

Date: 2026-12-19

## Status

Proposed

## Context

The first plan put ask, review, challenge and delegate in v0.1. A design review on 2026-12-18 found that most of the open risk sits in delegate alone: snapshotting the caller's changes (untracked files included), setting up a worktree that has no ignored files, sandboxing Claude Code's Bash so writes stay in the worktree, and cleaning up branches. Ask, review and challenge are read-only and share none of that.

## Decision

We will ship ask, review, challenge and jobs as v0.1, with seven tools, and add `secondo_delegate` in v0.1.x. v0.1 is done when ask, review and challenge run end to end with both backends on macOS, Linux and Windows and every upstream bug class has a test. v0.1.x is done when delegate meets the same bar.

## Consequences

- v0.1 reaches users sooner, and its tests cover the process, job and spawning work without the worktree risks.
- Reviews still read a snapshot in a detached worktree, so the snapshot code lands in v0.1; write access, `worktree_copy`, the Claude Bash sandbox and branch cleanup move to v0.1.x.
- Users who want delegation wait for v0.1.x.
