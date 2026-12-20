# 12. Choose backends in layers: installed, signed in, allowed, then a strategy

Date: 2026-12-20

## Status

Proposed

## Context

Secondo runs one of two agent CLIs, Claude Code and Codex. When a call names
no backend, it picks the provider that is not the host, falling back to
whichever is installed. That rule has three gaps:

- A backend that is installed but signed out is still picked, and the job
  fails.
- A user cannot limit secondo to one provider, for example Claude only for a
  project while Codex usage is low (issue 361).
- "The other provider" means nothing with more than two backends (issue 379),
  and it cannot express sending one call to several providers, such as an
  "ultra review" run across more than one provider.

Same-provider use is a first-class setup: the backend is a new process without
the session's context.

### Options considered

- Keep the host-relative rule and add a setting for each case. Simple now, but
  every new case becomes another special rule.
- One ordered preference list. It covers pinning and order, but it mixes what
  the user allows with how a backend is chosen, and it cannot express fan-out.
- Layers, with the strategy last. Chosen.

## Decision

A call that needs a backend narrows the candidates in four layers:

1. **Available.** The CLI is found on PATH or through its `SECONDO_*_BIN`
   override.
2. **Usable.** The CLI does not report that it is signed out. A check that
   cannot tell counts as usable, so the job reports the real error. The result
   is reused for a short time.
3. **Allowed.** `backends` in the user config or the repository's
   `.secondo.toml` lists the backends secondo may use; unset allows every one,
   and the repository file wins over the user file. A call or continuation
   that names a backend not allowed is refused, naming the file. A configured
   `default_backend`, per-tool `backend` or `[review] native = true` that needs
   one not allowed is skipped. Pinning one provider for a project is
   `backends = ["claude"]`.
4. **Strategy.** Picks from what is left.
   - `cross_provider`, the default: the provider that is not the host, then
     the host's own. A configured `default_backend` or per-tool `backend`
     comes before the strategy. When no candidate is usable, the first
     available allowed one is used.
   - `fixed`: always the configured backend, which is what `default_backend`
     does today.
   - `fan_out`, designed but not built: one call goes to every allowed and
     usable backend, or N of them, and the results are combined per command:
     - review and challenge: merge findings, de-duplicate by fingerprint and
       location, and mark which providers raised each one (an "ultra review");
     - ask: return each answer with its provider, plus a merged answer or a
       comparison;
     - delegate: each provider works in its own worktree and branch, and the
       result lists them so the host or the user can pick one or merge them.
   - Further strategies, such as round-robin or a preference order, fit here
     without changing the first three layers.

`secondo_backends` and `secondo doctor` report each layer: installed and
sign-in state per backend, the allowed list and the file that sets it, any
backend configured per tool, the strategy, and the default it picks with the
reason.

Issue 361 builds layers 1 to 3 and `cross_provider`. A setting to choose the
strategy, and `fan_out`, come with issue 379.

## Consequences

- Pinning, sign-in fallback and more backends each change one layer. A new
  backend only joins layers 1 and 2.
- A user can see why a backend was picked, or why a call was refused.
- Choosing a default costs a sign-in check per backend. It is cached for two
  minutes and runs only when a call names no backend.
- `fan_out` multiplies cost by the number of providers, so it is asked for
  explicitly, per call or by setting the strategy, and is never the default.
  It needs a result shape that holds several results per job, designed with
  issue 379.
- A backend-specific option such as `native` must say which backends it
  applies to, so the allowed layer can skip or refuse it.
