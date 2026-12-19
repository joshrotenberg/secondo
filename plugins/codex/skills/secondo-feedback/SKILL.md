---
name: secondo-feedback
description: Send feedback about secondo, such as a bug report, a feature request or a comment. Use when the user wants to report a problem with secondo, ask for a secondo feature, or give feedback on it.
---

# secondo feedback

Help the user send feedback about secondo: a bug report, a feature request,
or general feedback.

1. Run `secondo feedback` in the shell. It prints versions, the `secondo
   doctor` report and recent job metadata, with the home directory shown as
   `~`. If `secondo` is not on `PATH`, say so and continue without it.
2. Ask the user what happened or what they want, unless they already said.
   Decide which kind it is (bug, feature or feedback) and which area:
   `review`, `delegate`, `config`, `cli`, `mcp` or `ci`.
3. Draft the issue. The title is `fix(<area>): `, `feat(<area>): ` or
   `chore(<area>): ` for a bug, feature or feedback, then a short
   description. Use these headings, in this order:
   - Bug: `### What happened`, `### What you expected`,
     `### Steps to reproduce`, `### Environment`
   - Feature: `### Problem`, `### Proposal`, `### Alternatives`,
     `### Environment`
   - Feedback: `### Feedback`, `### Environment`

   Put the `secondo feedback` output under `### Environment`.
4. Check the draft for private details before showing it. The report still
   holds repository and project paths, paths outside the home directory and
   config error text, and anything you took from the session (secondo
   results, diffs, file contents) may be private. List each such item for
   the user and ask whether to keep it; remove it if they say no.
5. Show the whole draft and ask whether to open it. Change it as the user
   asks. Do nothing more until they say yes.
6. When they say yes, if `gh auth status` succeeds, run
   `gh issue create --repo joshrotenberg/secondo --title ... --body-file ... --label area/<area>`,
   adding `--label bug` for a bug (if `gh` refuses a label, run it again
   without the labels), and give the link.
   If `gh auth status` fails, give a link to
   `https://github.com/joshrotenberg/secondo/issues/new?template=<bug|feature|feedback>.yml&title=<title>`
   with the title URL-encoded, and the body to paste into the form.
