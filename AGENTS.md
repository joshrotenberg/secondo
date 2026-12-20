# AGENTS.md

The operating manual for coding agents working on secondo. People can use it
as a quick reference.

secondo is written in Rust. `secondo serve` is an MCP server that lets
Claude Code, Codex or any MCP client ask another agent CLI (Claude Code or
Codex, the other provider or the same one in a fresh context) to review changes, challenge a plan, or do a task in a
temporary git worktree. `secondo hook` handles host hook events.

## Commands

All three must pass before every push. CI runs the same commands on Linux,
macOS and Windows.

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
```

- A bug fix comes with a test that fails before the fix.
- Tests never touch the real user setup: use temp dirs, a temp state
  directory and private sockets.
- Tests never call a real model. Backend tests replay recorded CLI output
  (`crates/secondo-backends/fixtures/`, account details removed) through a
  fake backend: the secondo binary copied as `secondo-fake-<name>`, which
  plays `secondo-fake-<name>.script` (see `crates/secondo/src/fake.rs`).
  Live runs are a separate, opt-in job.
- A new error code or MCP tool needs a test that asserts it, and
  `docs/testing.md` maps each bug class to its tests;
  `crates/secondo/tests/coverage.rs` fails when either falls behind.

## Architecture

| Path | What |
|---|---|
| `crates/secondo/` | The binary: `serve`, `hook`, `doctor`, `plugin install`, CLI verbs |
| `crates/secondo/plugins/` | The Claude Code and Codex plugins, compiled into the binary (ADR 11) |
| `crates/secondo-core/` | Job supervisor, state database, git targets and worktrees, result envelope |
| `crates/secondo-backends/` | Backend trait; Claude Code and Codex adapters |
| `crates/secondo-hooks/` | Host hook event types, delivery rules, gate and plan-review logic |
| `docs/adr/` | Architecture decision records, managed with `adrs` |
| `docs/` | User reference (linked from the README), testing and live-run notes |

## Decisions

Significant decisions are ADRs in `docs/adr/`, managed with the `adrs` tool
(`adrs new --no-edit`, `adrs list`, `adrs doctor`). Search them before
changing architecture. New ADRs start as `proposed`; only Josh marks one
`accepted`. A changed decision gets a new ADR that supersedes the old one.

## Invariants

Never break these:

- No agent process outlives the job that started it. Cancel, timeout and
  server exit kill the whole process tree.
- Write-enabled work runs only in a temporary git worktree. Secondo never
  edits or applies anything in the caller's working tree.
- Hooks never start a model process, exit 0 on any error, and do nothing
  when `SECONDO_DEPTH` is 1 or more.
- Backend processes are spawned without a shell, with arguments as a vector.
- The user's CLI config is inherited unless a call overrides it. Model,
  effort and profile are passed through as given, with no allowlist.
- Every paid tool returns the same result envelope. Unparseable backend
  output is returned raw with a warning, never dropped.
- Secondo stores no credentials and calls no model API directly.
- The library crates never print. Only the binary writes to stdout or stderr.

<!-- workflow:begin (copied from Josh's standards; do not edit inside the markers) -->
## Workflow

- Never commit to `main`. Branch from current `main` as `<type>/<slug>`, using a Conventional Commits type.
- Before starting on an issue, check for an open PR that references it or an assignee. If either exists, the issue is taken: do not start.
- Claim an issue by pushing the branch and opening a draft PR at once, before implementing. The body says `Closes #N` and states the plan. The open draft PR is the claim.
- Work without an issue also opens a draft PR early, with the plan in the body.
- To give up a claim, close the draft PR with a one-line reason. A draft PR with no commits or comments for 14 days may be taken over after a comment on it.
- Run the gate before every push. Push only when it passes.
- Mark the PR ready when the work is complete and CI is green. Keep the PR body current with what was actually done.
- One subject per PR. Unrelated fixes get their own issue or PR.
- Conventional Commits for commit subjects and PR titles. Breaking changes use `!` or a `BREAKING CHANGE:` footer.
- Never change the git author or committer. No `Co-Authored-By` or other author trailers, and no AI attribution lines in commits, PRs or issues.
- A new or changed config setting updates `secondo.example.toml`; a test checks it against the config types.
- Never force-push `main` or a branch someone else is working on.
- Commits, PRs, issues and docs: plain factual sentences, no em dashes, no marketing tone.
<!-- workflow:end -->

Issue titles and labels: see [CONTRIBUTING.md](CONTRIBUTING.md).

## Releasing

`.github/workflows/release-plz.yml` keeps a release PR open on `main`: it
bumps the shared version of all four crates from the Conventional Commits and
updates `CHANGELOG.md` (from `cliff.toml`). Only Josh merges it. Merging it
publishes the crates to crates.io in dependency order and pushes the
`v<version>` tag, then starts cargo-dist's `release.yml` for that tag, which
builds the binaries and installers and creates the GitHub release. Publishing needs the `CARGO_REGISTRY_TOKEN` repository
secret. Trusted publishing cannot create a crate, so after 0.1.0 is on
crates.io, move to trusted publishing and delete the token.

If publishing succeeded but the binary release did not start, start it by
hand: `gh workflow run release.yml --ref v<version> -f tag=v<version>`. A
re-run of the release job will not, since every crate is already published.

The release PR is opened with `GITHUB_TOKEN`, so CI does not run on it by
itself; push an empty commit to it, or close and reopen it, to get CI.
