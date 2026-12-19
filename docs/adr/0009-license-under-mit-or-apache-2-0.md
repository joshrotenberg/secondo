# 9. License under MIT OR Apache-2.0

Date: 2026-12-19

## Status

Proposed

## Context

secondo needs a license before its first public commit. The name `secondo` is unused on crates.io (checked 2026-12-18). An academic database kernel called SECONDO exists on GitHub.

## Decision

We will license secondo under MIT OR Apache-2.0, at the user's option, the usual choice for Rust crates. `secondo` is the code name for the binary, crates and repository; the public name is confirmed before v1.0.

## Consequences

- `LICENSE-MIT` and `LICENSE-APACHE` sit at the root and `license = "MIT OR Apache-2.0"` is in every crate.
- A rename before v1.0 touches the binary, crate and plugin names and the `secondo_` tool prefix.
