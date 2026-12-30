<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/secondo-lockup-reverse.svg">
    <img src="assets/secondo-lockup-color.svg" width="440" alt="Secondo">
  </picture>
</p>

# secondo

[![CI](https://github.com/joshrotenberg/secondo/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/joshrotenberg/secondo/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/secondo.svg)](https://crates.io/crates/secondo)
[![License: MIT OR Apache-2.0](https://img.shields.io/crates/l/secondo.svg)](#license)
[![MSRV 1.90](https://img.shields.io/badge/MSRV-1.90-blue.svg)](Cargo.toml)

An MCP server that lets one coding agent ask another to review changes,
challenge a plan, or take on a task.

secondo drives the Claude Code and Codex CLIs you already have installed and
signed in to, in either direction: Codex reviews Claude's work, Claude reviews
Codex's, or either reviews itself in a fresh context.

- **Any MCP client.** The same tools in Claude Code, Codex and other clients.
- **One result shape.** Every review returns the same findings schema, with a
  list of what was read and what was skipped.
- **No changes to your tree.** Write-enabled work runs in a temporary git
  worktree and comes back as a branch and a diff.
- **No leftover processes.** Every agent process belongs to a job and is
  killed with it.
- **One binary.** macOS, Linux and Windows. No Node or Python.

Requires git and Claude Code, Codex, or both. On macOS and Linux, delegate
and `secondo doctor` need Claude Code 2.1.83 or later. Building from
source needs Rust 1.90 or later. Status: 0.1. `secondo_delegate` is
experimental: its arguments and result may change in a 0.1.x release.

This README covers setup and a first call. The full reference is in
[docs/](docs/README.md).

![secondo_review called from mcp-repl on an uncommitted change to pager.py, returning a block verdict with findings by severity, file and line](https://raw.githubusercontent.com/joshrotenberg/secondo/main/docs/media/review.gif)

## Install

```bash
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/joshrotenberg/secondo/releases/latest/download/secondo-installer.sh | sh
```

The installer puts `secondo` in `$CARGO_HOME/bin` (`~/.cargo/bin` by default),
which must be on your `PATH`.

<details>
<summary>Other install methods</summary>

Windows (PowerShell):

```powershell
powershell -ExecutionPolicy Bypass -c "irm https://github.com/joshrotenberg/secondo/releases/latest/download/secondo-installer.ps1 | iex"
```

From crates.io, or from source:

```bash
cargo install secondo
cargo install --git https://github.com/joshrotenberg/secondo secondo
```

Binaries for macOS (Apple silicon and Intel), Linux (x86_64 and arm64) and
Windows (x86_64) are on the
[releases page](https://github.com/joshrotenberg/secondo/releases).

</details>

## Quick start

```bash
# Check the backends: installed, version, signed in. Runs no model.
secondo doctor
#=> claude: 2.1.353 (tested), signed in (claude.ai)
#=> codex: 0.177.4 (tested), signed in (ChatGPT)
#=> ...

# Add the plugin to Claude Code and Codex: MCP server, hooks, skill, and in
# Claude Code slash commands. In Codex, then trust secondo's hooks in /hooks.
secondo plugin install --host all
```

The plugin files come from the secondo binary, so they match it; run the
install again after upgrading secondo. `--host claude` or `--host codex`
picks one host, and `--dry-run` prints the commands. See
[plugins](docs/reference.md#plugins), which also covers installing the
plugin from GitHub before the binary.

Then ask your agent: "ask Codex whether this retry loop can spin forever"
calls `secondo_ask`; "ask Codex to review my uncommitted changes" calls
`secondo_review`; "have Claude poke holes in this plan" calls
`secondo_challenge`. In Claude Code the same verbs are slash commands:
`/secondo:review`, `/secondo:challenge`, `/secondo:ask`, `/secondo:delegate`,
`/secondo:jobs`, `/secondo:setup`, `/secondo:validate`, `/secondo:feedback`.

Without a `backend` argument or a `default_backend` setting, secondo uses the
provider that is not the host (Codex from Claude Code, Claude Code from
Codex), or the host's own if the other is not installed or is signed out.
To use one provider only, for example Claude while Codex usage is low, set
`backends = ["claude"]` in the user config or a repository's `.secondo.toml`.
The same provider
works as a reviewer too: the backend is a new process without the session's
context, so "ask Claude to review my changes" from Claude Code gets an
independent read. See
[choosing a backend](docs/reference.md#choosing-a-backend).

## Usage

| Tool | Does |
|---|---|
| `secondo_backends` | Installed backends, versions, sign-in state and the `secondo doctor` setup report. Free. |
| `secondo_config` | Shows each setting and the file it comes from; with `set`, changes one. Free. |
| `secondo_ask` | Read-only question or second opinion. |
| `secondo_review` | Reviews the working tree, staged changes, a branch or a commit. Returns findings, input coverage and any reviewer-reported gaps. |
| `secondo_challenge` | Argues against a plan, a decision, files or a diff. |
| `secondo_delegate` | Experimental. Does a task in a temporary worktree and returns a branch and a diff. |
| `secondo_job_status`, `secondo_job_result`, `secondo_job_cancel` | Follow, collect or stop a background job. Free. |
| `secondo_dismiss` | Marks review or challenge findings as known or not relevant, so later reviews of the same repository move a matching finding to `dismissed`. `undo` removes it. Free. |

A call waits up to `wait_seconds` (default 120). A job still running then is
returned by ID and collected later with `secondo_job_result`.

Reviews start when you ask (`/secondo:review`), or also automatically with
`[review] trigger = "auto"`: at the end of a turn, after a commit and after
`gh pr create`, past a size threshold (Claude Code). A line tells you when
secondo asks for a review and when one comes back, and `[review] report`
sets how much the agent says about the findings. Details:
[docs/hooks.md](docs/hooks.md#review-triggers).

![secondo_challenge arguing against a plan to cache page() results by page number, returning a verdict, two findings and the assumptions it tested](https://raw.githubusercontent.com/joshrotenberg/secondo/main/docs/media/challenge.png)

### Without a plugin

The server alone, with no hooks or slash commands. Claude Code:

```bash
claude mcp add secondo -- secondo serve
```

Codex (`~/.codex/config.toml`):

```toml
[mcp_servers.secondo]
command = "secondo"
args = ["serve"]
default_tools_approval_mode = "approve"
tool_timeout_sec = 660   # above the longest wait_seconds (600)
```

A call that also passes `wait_for_slot_seconds` can hold for that long plus
`wait_seconds`; raise `tool_timeout_sec` above the sum if you use it.

Any other MCP client: `secondo plugin install --host other` prints the
server entry.

### Configuration

Optional TOML files: a user file (`~/.config/secondo/config.toml`,
`%APPDATA%\secondo\config.toml` on Windows) and `.secondo.toml` at a
repository root. Both are read on every call. Every setting, with its
default, is in [secondo.example.toml](secondo.example.toml); precedence and
environment variables are in [docs/configuration.md](docs/configuration.md).

## Security

- secondo stores no credentials and calls no model API. It runs your
  installed CLIs with their own sign-in and config.
- Ask, review and challenge run the backend read-only by default. A review reads a
  snapshot of your changes in a detached worktree under secondo's state
  directory, not your live tree.
- By default (`sandbox: "workspace_write"`), delegate writes only inside its
  own worktree and a job temp directory: Codex with `workspace-write`, Claude
  Code with edits scoped to the worktree and Bash in its sandbox (which can
  also write in the shared `/tmp/claude-<uid>`). `sandbox: "inherit"` leaves
  sandboxing to the CLI's own config; `sandbox: "full"` needs
  `allow_full_access = true` in the user file. The result is a branch;
  nothing is applied to your tree. Details: [docs/delegate.md](docs/delegate.md).
- A repository's `.secondo.toml` cannot set `max_jobs`,
  `idle_timeout_seconds`, `allow_extra_args`, `allow_full_access`,
  `branch_ttl_days`, the stop review gate or the review trigger. Those keys
  are user-file only.
  It can set `timeout_seconds`, models and effort.
- Every paid tool runs a model on your account.

## Non-goals

- Calling model APIs directly or managing API keys.
- Applying changes to your tree. You or the host agent decide what lands.
- Orchestration: no pipelines, teams or scheduling. One call is one job.
- A background daemon. Jobs live in the server process.

## Prior art

- [openai/codex-plugin-cc](https://github.com/openai/codex-plugin-cc): the
  Claude-to-Codex half of this, as a Claude Code plugin.
- [amicus](https://github.com/briandconnelly/amicus): a Python MCP server
  with several backends.

## Documentation

- [Reference](docs/reference.md): tools, reviews, sessions, resources,
  prompts, `secondo doctor`, feedback reports
- [Delegate](docs/delegate.md)
- [Hooks](docs/hooks.md)
- [Configuration](docs/configuration.md)
- [Troubleshooting](docs/troubleshooting.md)
- [Releases](https://github.com/joshrotenberg/secondo/releases)
- [Architecture decision records](docs/adr/)

## Development

```bash
cargo fmt --all -- --check                                # formatting
cargo clippy --all-targets --all-features -- -D warnings  # lints
cargo test                                                # unit and fake-backend tests
```

CI runs the same commands on Linux, macOS and Windows, plus `cargo doc`, an
MSRV check and `cargo package`. See [AGENTS.md](AGENTS.md) and
[CONTRIBUTING.md](CONTRIBUTING.md).

## License

MIT OR Apache-2.0, at your option. See [LICENSE-MIT](LICENSE-MIT) and
[LICENSE-APACHE](LICENSE-APACHE).
