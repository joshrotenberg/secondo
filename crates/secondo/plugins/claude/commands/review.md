---
description: Ask another agent to review the current changes
argument-hint: "[staged | branch <base> | commit <sha>] [focus]"
---

Call the `secondo_review` MCP tool to review the changes.

Arguments: $ARGUMENTS

- No arguments: review the working tree (`target: working_tree`).
- `staged`, `branch <base>` or `commit <sha>`: set `target` and `base` or `commit` to match.
- Any other words: pass them as `focus`.

When the result comes back, check each finding against the code before you
report it, starting with any marked `verified: false`, which the reviewer
could not confirm. Tell the user the verdict, the findings you confirmed, and the
ones you rejected and why. End with one line giving the model
(`job.resolved.model`, or "the CLI's default model" when it is absent) and
the tokens (`usage.input_tokens` and `usage.output_tokens`, or "not
reported" when both are zero).
