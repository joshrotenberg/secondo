# 6. Require the secondo binary on PATH for v0.1

Date: 2026-12-19

## Status

Accepted

Relates to [11. Install the host plugin from files embedded in the binary](0011-install-the-host-plugin-from-files-embedded-in-the-binary.md)

## Context

The Claude Code and Codex plugins start `secondo serve` and `secondo hook`, so they need to find the binary. Options considered:

| Option | Cost |
|---|---|
| Binary on PATH; `secondo doctor` explains how to install it | One extra install step |
| Plugin launcher that downloads a checksummed binary on first run | Network on first use, checksum and update logic, a script per platform |
| Binaries bundled in the plugin | Five binaries in every plugin release |
| A package runner (npx, uvx) | Brings back a runtime dependency |

## Decision

We will require `secondo` on PATH in v0.1. `secondo doctor` reports what is missing and how to install it. A plugin launcher is evaluated for v0.3.

## Consequences

- Install docs cover release binaries, Homebrew, `cargo binstall` and install scripts before the plugin step.
- A plugin whose binary is missing fails with a message that names `secondo doctor`.
