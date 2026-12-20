# 11. Install the host plugin from files embedded in the binary

Date: 2026-12-20

## Status

Proposed

Relates to [6. Require the secondo binary on PATH for v0.1](0006-require-the-secondo-binary-on-path-for-v0-1.md)

## Context

`secondo plugin install` adds the `joshrotenberg/secondo` GitHub marketplace. The hosts then fetch the plugin files (commands, skills, hooks, `.mcp.json`) from whatever `main` holds at install time, not from the release the installed binary was built from. The version numbers match the release (#224) and `secondo doctor` flags a mismatch (#256), but the files can still expect tools, arguments or `secondo hook` behavior that the binary lacks. Installing also needs network access to GitHub. See #263.

Options considered:

| Option | Cost |
|---|---|
| Keep the GitHub marketplace | Plugin files drift from the binary; needs network |
| Embed the plugin files; install them into a local marketplace directory | Install code (marker, lock, host registration); the plugin files move into the crate so the published crate holds them |
| As above, and copy the binary into the plugin (as delega does) | The plugin runs a copy that a package-manager upgrade of `secondo` does not reach; conflicts with ADR 6 |
| The plugin launcher ADR 6 defers to v0.3 | Download, checksum and update logic in each plugin |

Testing Claude Code 2.1 and Codex 0.179 with isolated config showed that both accept a local directory marketplace. Claude Code repoints an existing marketplace of the same name to the new directory and loads the plugin from it in place. Codex refuses a second source under the same name until the first is removed, and copies the plugin into its cache per version.

## Decision

We will compile the plugin files into the binary and have `secondo plugin install` install them from a local marketplace directory.

- The plugin files move from `plugins/` to `crates/secondo/plugins/`, so `cargo package` includes them. The repository's marketplace files point there.
- `secondo plugin install` writes the files to `<state dir>/plugin`. An ownership marker lists the files it wrote; it is written first, naming every file the run may leave, so an interrupted install can be retried or removed. A lock file beside the directory serializes installs and uninstalls, from the first write to the last host command. Writes and deletions do not follow a symlink inside the directory. It refuses a non-empty directory without the marker. A later install removes the files the marker lists that the new payload no longer has.
- It registers that directory as the `secondo` marketplace with each host's own CLI and installs `secondo@secondo` from it. It never edits host config files. An existing `secondo` marketplace from GitHub is replaced: Claude Code repoints it, and for Codex it is removed first and added back if the local one cannot be added. Claude Code's project scope is refused, since it would write this machine's path into the project's shared settings.
- The plugin version is the crate version with the first 12 hex digits of a SHA-256 of the payload as semver build metadata, for example `0.2.1+3f9c0a1b2d4e`. A host that caches by version then never serves an older copy of changed files.
- The plugin still runs `secondo` from PATH. ADR 6 stands.
- `secondo plugin uninstall` removes the registrations, then the managed files once neither host registers the directory and Claude Code records no install of secondo in any project.
- The GitHub marketplace stays for people who install the plugin before the binary. The docs list it second.

## Consequences

- Install works offline, and the plugin always matches the binary that installed it. After upgrading secondo, running `secondo plugin install` again refreshes the plugin; `secondo doctor` says so when they differ.
- A refresh rewrites the directory Claude Code loads in place. An interrupted or failed refresh can leave files from two builds there until install is run again.
- A change to the plugin files changes the version, so Codex asks for hook approval again, as it already does on each release.
- A project that wants the plugin for everyone uses the GitHub marketplace in its shared settings.
- Uninstall keeps the files while Claude Code records any install of secondo, even one from GitHub, since a local-scope declaration in another checkout is not visible from here. It sees only the host config of its own environment: a Claude Code or Codex setup under another `CLAUDE_CONFIG_DIR` or `CODEX_HOME` that shares the state directory can be left pointing at removed files. Running install again fixes it.
- Contributors edit the plugin under `crates/secondo/plugins/`.
- A plugin launcher (ADR 6, v0.3) is still open; this decision does not need one.
