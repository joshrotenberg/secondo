# 13. Freeze delegate and plan to move write-enabled work to lavoro

Date: 2026-12-28

## Status

Proposed

## Context

Secondo has four paid verbs. Ask, review and challenge are read-only and
return an opinion. Delegate (ADR 10) is different: the backend writes in a
temporary git worktree and the result is a branch that needs follow-up.

An audit of `main` on 2026-12-28 found that most of the write-path risk sits
in delegate:

- A failed collection deletes the worktree and the backend's work (issue 583).
- The `workspace_write`, `inherit` and `full` sandbox modes, the
  `allow_full_access` setting, `.worktreeinclude`, result branches, claim
  files and the orphan collector exist only for delegate.
- A linked worktree shares the caller's refs, config and object store.

Delegate is about 1,500 lines in `crates/secondo/src/delegate.rs`, plus the
worktree preparation and collection code in `crates/secondo-core/src/git.rs`.

lavoro is a planned tool for delegated coding work: one job per worktree,
returned as a branch. It does not exist yet. insieme coordinates sessions
that are already open and runs no agents.

### Options considered

- **Keep developing delegate in secondo.** The read-only verbs and the write
  path keep competing for the same attention, and the write path carries most
  of the open risk.
- **Remove delegate now.** Nothing replaces it yet. It works today, and
  removing an MCP tool is a breaking change.
- **Freeze delegate and move it later.** Chosen.

## Decision

Delegate is frozen. Secondo's development goes to ask, review and challenge.

- No new delegate features and no further hardening of delegate.
- Fixes for loss of the user's work or for a broken invariant are still made.
  Issue 583 is the first.
- `secondo_delegate` stays in the binary and keeps working. Its arguments and
  result do not change while it is frozen.
- Write-enabled work is planned to move to lavoro. This ADR does not decide
  how lavoro is built or when delegate is removed.

ADR 10 stays in force. Removing `secondo_delegate` needs a new ADR that
supersedes ADR 10.

## Consequences

- Open delegate feature requests wait for lavoro. Issue 58 is one.
- Until lavoro exists there is no path for improving write-enabled work.
- The invariant "write-enabled work runs only in a temporary git worktree"
  stays as it is. After delegate is removed it can become "secondo never
  writes".
- The docs say that delegate is frozen, so users and calling agents know not
  to expect changes.
- Code that lavoro could reuse (the job supervisor, process handling, the
  state database and the backend adapters) is already in `secondo-core` and
  `secondo-backends`. Backend selection, the job tools and the plugin
  installer are in the binary and would need to move before they can be
  shared. That work is not part of this decision.
