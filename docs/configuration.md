# Configuration

Two optional TOML files hold defaults. The user file is `$SECONDO_CONFIG`, else
`$XDG_CONFIG_HOME/secondo/config.toml` or `~/.config/secondo/config.toml`
(`%APPDATA%\secondo\config.toml` on Windows). A repository can add
`.secondo.toml` at its root. Both are read on every call, so a change needs no
restart, `max_jobs` and `idle_timeout_seconds` included. The agent can show and
change settings with `secondo_config`, except that it cannot turn on
`allow_extra_args` or `allow_full_access`: `secondo_config` reads and removes
those two but refuses to give them a value, in either file, and its refusal
names the user file and the line to add. Only you turn them on, by editing the
user file. A call argument wins
over the repository file, which wins over the user file. Within one file a
per-tool table such as `[ask]` wins over the top-level key, but a top-level
key in the repository file still wins over a per-tool key in the user file.

[secondo.example.toml](../secondo.example.toml) lists every setting with its
default and marks the user-only ones. A short example:

```toml
default_backend = "codex"   # when a call names none
wait_seconds = 120
timeout_seconds = 1800
# User file only:
max_jobs = 4
idle_timeout_seconds = 600
allow_extra_args = false    # accept `extra_args` on calls
allow_full_access = false   # accept full access for delegate

[claude]                    # per backend, since model names differ
model = "opus"
[codex]
model = "gpt-5.6-sol"
effort = "high"

[review]                    # per verb: ask, review, challenge, delegate
native = true               # Codex's built-in reviewer
max_findings = 20
trigger = "manual"          # user file only: "manual", "auto" or "both"
auto_min_lines = 20         # user file only: the fewest lines an automatic review needs
report = "summary"          # "silent", "summary" or "discuss"
[review.codex]              # overrides [codex] for reviews
effort = "xhigh"


[hooks]                     # session and inbox: either file
session = true
inbox = true
stop_review = false         # user file only: the stop review gate (Claude Code): true, "note" or false; unset follows review.trigger
stop_review_interval_seconds = 600  # user file only
```

A repository file cannot set the user-only keys. The stop gate and the
review trigger are user-only because each automatic request can start a
paid review. Unknown keys and bad
values are errors that name the file and key, returned by every paid call.
`secondo doctor` lists the files it found and any problem.

## Environment variables

secondo finds `claude` and `codex` on `PATH`. These environment variables
change its defaults:

| Variable | Default | Meaning |
|---|---|---|
| `SECONDO_CLAUDE_BIN`, `SECONDO_CODEX_BIN` | found on `PATH` | Path of the backend executable |
| `SECONDO_STATE_DIR` | per platform, below | Job database and job logs (absolute path) |
| `SECONDO_MAX_JOBS` | 4, or `max_jobs` in config | Running jobs allowed across every secondo server that shares this state directory |
| `SECONDO_IDLE_TIMEOUT_SECONDS` | 600, or `idle_timeout_seconds` in config | A job that prints nothing for this long is stopped |
| `SECONDO_CONFIG` | per platform, see above | User config file |

State lives in `$XDG_STATE_HOME/secondo` (else `~/.local/state/secondo`) on
Linux, `~/Library/Application Support/secondo` on macOS and
`%LOCALAPPDATA%\secondo` on Windows.

A secondo server started inside a secondo job does not start jobs or change
config (`secondo_config` still reads). It knows
from `SECONDO_DEPTH`, which secondo sets for every backend it runs, and, for a
backend CLI that drops that variable, from its process tree: an ancestor that
is the backend of a running job.
