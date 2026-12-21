# 12. Choose backends in layers: installed, signed in, allowed, then a strategy

Date: 2026-12-20

## Status

Proposed

## Context

Secondo runs one of two agent CLIs, Claude Code and Codex. Secondo serves two
uses:

- A review by a different model.
- A review by the same model in a fresh context, with none of the session's
  history.

Both are first-class. A different model adds a second view, and a fresh
context of the same model has proved useful on its own.

Before issue 361, a call that named no backend picked the provider that is not
the host, then whichever was installed. That rule has three problems:

- It picked a backend that is installed but signed out.
- It could not limit secondo to one provider, for example Claude only for a
  project while Codex usage is low.
- It does not extend to more backends or to sending one call to several
  (issue 379).

### Options considered

- **Keep the host-relative rule and add a setting for each case.** Every new
  case becomes another special rule.
- **One ordered list with no layers.** It mixes what is available with what
  the user prefers, and it cannot express fan-out.
- **Layers, with an ordered list as the policy and a mode per call.** Chosen.

## Decision

A call that needs a backend narrows the candidates in four layers:

1. **Available.** The CLI is found on PATH, or through its `SECONDO_*_BIN`
   override.
2. **Usable.** The CLI does not report that it is signed out. A check that
   cannot tell counts as usable. The result is reused for a short time.
3. **Allowed.** `backends`, in the user config or the repository's
   `.secondo.toml`, is an ordered list of the backends secondo may use.
   When both set one, the repository's list keeps only the backends the
   user's also allows, in its own order: a repository can narrow or reorder
   the user's list but not add to it, so it cannot re-enable a provider the
   user left out, for example after running out of usage on it (#420). If
   nothing is left, the user's list applies.
   - A call or continuation that names a backend that is not in the list is
     refused, and the message names the file.
   - A configured backend or option that needs a backend outside the list is
     skipped.
4. **Strategy.** This picks from the candidates that are left.
   - The order of the list is the preference. When `backends` is unset, the
     default order is the other provider first and the host's own second. So
     a call gets a different model when one is available, and a fresh
     context of the same model otherwise. There is no rule against using the
     host's provider.
   - A per-call `mode` narrows the choice:
     - `cross`: a provider other than the host's.
     - `fresh`: the host's own provider, in a new process.
     - `any` (the default): the first candidate in order.

     A mode that no candidate meets is refused with the reason.
   - Every result records which backend ran and whether the run was `cross`
     or `fresh`.
   - One reviewer per call for now. Fan-out, where one call goes to several
     backends, is designed but not built. The first case is a panel of
     `cross` plus `fresh` on the same diff. Results are combined by command:
     - **review and challenge:** merge findings, de-duplicate them, and mark
       which backends raised each one (an "ultra review").
     - **ask:** each answer with its backend, plus a merged answer or a
       comparison.
     - **delegate:** one branch per backend, to pick from or merge.

`secondo_backends` and `secondo doctor` report each layer and the backend the
default picks, with the reason.

### Skipped backends, per-command lists and backend options

- A result lists the backends that were skipped and why (missing, signed
  out, out of usage). No backend is skipped silently.
- A per-command list (`[review] backends`, `[delegate] backends`) overrides
  the global `backends` list for that command.
- Options that belong to one backend go in that backend's table, `[claude]`
  or `[codex]` (and `[<tool>.claude]`, `[<tool>.codex]`). They are checked
  when the config loads, and an unknown key is an error. A `[backends.<name>]`
  table was considered, but TOML cannot hold both it and the `backends` list
  in one file. A new backend gets its own table by name.

### What is built

Issue 361 (PR 380) built layers 1 to 3 and the reporting in
`secondo_backends` and `secondo doctor`. PR 391 built list order as the
preference, per-command lists, `mode`, and the `cross`/`fresh` and
skipped-backend record. A configured `default_backend` or per-tool `backend`
comes before the list order, and gives way to `mode`. Fan-out is not built
(issue 379).

## Consequences

- A user who wants a different model, a fresh context, or one provider only
  sets a list or a mode, not a special case.
- A new backend only joins layers 1 and 2, plus the list.
- A user can see which backend ran, why, and whether it was a different model
  or a fresh context.
- Choosing a default costs a cached sign-in check for each backend.
- Fan-out multiplies cost by the number of backends, so it is asked for
  explicitly and is never the default.
