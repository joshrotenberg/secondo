# secondo

Ask another coding agent to review your changes, challenge a plan, or take on
a task, from Claude Code, Codex or any MCP client.

> Status: in development. `secondo serve` with the `secondo_backends` tool and
> `secondo doctor` work; the paid tools do not exist yet. This README
> describes the v0.1 target and is written first, so the code can be built to
> it. The tool table says what works today.

secondo is one static binary that runs as an MCP server. It drives the Claude
Code and Codex CLIs you already have installed and signed in to, in either
direction: Codex can review Claude's work, Claude can review Codex's, or
either can review itself in a fresh context.

- **Same tools everywhere.** The tools are MCP, so they work the same in
  Claude Code, in Codex and in any other MCP client.
- **One result shape.** Every review returns the same findings schema, from
  every backend, with a note of what was read and what was skipped.
- **Your tree stays yours.** Write-enabled work runs in a temporary git
  worktree and comes back as a diff and a branch. Nothing is applied.
- **No leftover processes.** Every agent process belongs to a job and dies
  with it.
- **No runtime.** One binary for macOS, Linux and Windows. No Node or Python.

## Install

secondo must be on your `PATH`. Release binaries are not published yet. To
build from source:

```bash
cargo install --git https://github.com/joshrotenberg/secondo secondo
secondo doctor
```

`secondo doctor` reports which backend CLIs are installed, their versions and
whether they are signed in. It runs only each CLI's `--version` and status
command, never a model, and exits 1 when no backend is installed:

```text
claude: 2.1.353 (tested), signed in (claude.ai)
  path: /Users/you/.local/bin/claude
codex: 0.177.4 (tested), signed in (ChatGPT)
  path: /Users/you/.local/bin/codex
```

secondo finds `claude` and `codex` on `PATH`. To use another executable, set
`SECONDO_CLAUDE_BIN` or `SECONDO_CODEX_BIN` to its path.

## Quick start

The server and `secondo_backends` work today; the other tools come with v0.1.

Claude Code:

```bash
claude mcp add secondo -- secondo serve
```

Codex (`~/.codex/config.toml`):

```toml
[mcp_servers.secondo]
command = "secondo"
args = ["serve"]
default_tools_approval_mode = "approve"
```

Then ask your agent for a second opinion, for example "ask Codex to review my
uncommitted changes". It calls `secondo_review`.

| Tool | Does |
|---|---|
| `secondo_backends` | Lists installed backends, versions and sign-in state. Free. Works today |
| `secondo_ask` | Read-only question or second opinion |
| `secondo_review` | Reviews the working tree, staged changes, a branch or a commit |
| `secondo_challenge` | Argues against a plan, a decision, files or a diff |
| `secondo_delegate` | Does a task in a temporary worktree and returns a diff. Comes in v0.1.x |
| `secondo_job_status`, `secondo_job_result`, `secondo_job_cancel` | Follow, collect or stop a background job. Free |

## Documentation

Not written yet. Internal notes live in [docs/](docs/).

## Development

The gate, run before every push and in CI:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
```

[AGENTS.md](AGENTS.md) has the layout, invariants and workflow.

## Prior art

[openai/codex-plugin-cc](https://github.com/openai/codex-plugin-cc) offers
the Claude-to-Codex half of this as a Claude Code plugin.
[amicus](https://github.com/briandconnelly/amicus) is a Python MCP server
with several backends.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT), at your option.
