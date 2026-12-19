# Contributing

The workflow rules (branches, draft PRs, the gate, commit style) are in
[AGENTS.md](AGENTS.md#workflow). This file covers issue titles and labels.

## Issue titles

Issue titles use Conventional Commits with the area as the scope:

```
<type>(<area>): <description>
```

- `type` is one of `feat`, `fix`, `docs`, `test`, `refactor`, `perf`,
  `chore`, `ci`, `build`. A bug report is `fix`.
- `area` is the name of the issue's `area/*` label, without the prefix.
- Leave the scope out when it would repeat the type: `ci: release with release-plz`,
  not `ci(ci): ...`.

Examples:

```
fix(delegate): delegate Bash can create new files in the caller's .git
feat(config): let the agent read and change secondo config
test(review): verify Codex hooks live and add Codex golden events
```

The title carries the type, so there are no type labels. Filter by type with
a title search: `gh issue list --search "fix in:title"`.

## Labels

Labels sit on four axes. Every issue gets exactly one area. Open issues also
get one priority.

### Area

| label | covers |
|---|---|
| `area/review` | the ask, review and challenge verbs, and the stop review gate |
| `area/delegate` | `secondo_delegate`, its worktree and its sandbox |
| `area/config` | config files, precedence and the `secondo_config` tool |
| `area/cli` | CLI commands, `secondo doctor`, `/secondo:setup`, host plugins, the README quick start |
| `area/mcp` | the MCP server: tool arguments, jobs, resources, the backend layer |
| `area/ci` | CI, release, packaging and test infrastructure |

When an issue spans two areas, pick the one where most of the change lands
and name the other in a comment. Six areas is the cap; collapse before adding
a seventh.

### Priority

| label | meaning |
|---|---|
| `p1` | blocking or high impact: failures, sandbox or security holes, broken CI |
| `p2` | the standard queue: improvements, new capability, doc gaps |
| `p3` | nice to have: wording, deferred ideas |

Most issues are `p2`.

### Status

| label | meaning |
|---|---|
| `status/in-progress` | claimed; an open draft PR states the plan |
| `status/blocked` | waiting on another issue or PR, named in a comment |
| `status/needs-review` | a human decides; no auto-merge |

### Size (PRs only)

`size/small` (1 to 3 files), `size/medium` (4 to 10), `size/large` (more than 10).

### Other labels

- `bug` is kept and still applied to bug reports. Other tooling relies on it.
- `field-feedback` marks an issue an agent filed from something it observed
  while running. It is provenance, not type.
- `enhancement` and `documentation` are retired. They stay on closed issues;
  do not add them to new ones.
- `dependencies` and `rust` are applied by Dependabot.
- Do not add `good first issue` or `help wanted`.

## Issue templates

Issue templates, when added, prefill the title as `<type>(<area>): ` and ask
for the area, so a new issue arrives already scoped.
