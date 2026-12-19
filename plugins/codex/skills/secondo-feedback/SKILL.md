---
name: secondo-feedback
description: Send feedback about secondo, such as a bug report, a feature request or a comment. Use when the user wants to report a problem with secondo, ask for a secondo feature, or give feedback on it.
---

# secondo feedback

Help the user send feedback about secondo: a bug report, a feature request,
or general feedback.

1. Run `secondo feedback` in the shell. It prints versions, the `secondo
   doctor` report and recent job metadata, with the home directory shown as
   `~`. It holds no prompts, results or account details. If `secondo` is not
   on `PATH`, say so and continue without it.
2. Ask the user what happened or what they want, unless they already said.
   Decide which kind it is: bug, feature or feedback.
3. Draft the issue with a short title and these headings, in this order:
   - Bug: `### What happened`, `### What you expected`,
     `### Steps to reproduce`, `### Environment`
   - Feature: `### Problem`, `### Proposal`, `### Alternatives`,
     `### Environment`
   - Feedback: `### Feedback`, `### Environment`

   Put the `secondo feedback` output under `### Environment`. Leave out
   anything private the user pasted, such as file contents, tokens, names
   or internal hostnames, and point out what you left out.
4. Show the whole draft and ask whether to open it. Change it as the user
   asks. Do nothing more until they say yes.
5. When they say yes: if `gh auth status` succeeds, run
   `gh issue create --repo joshrotenberg/secondo --title ... --body-file ...`
   with the label `bug`, `enhancement` or `feedback`, and give the link.
   Otherwise give a link to
   `https://github.com/joshrotenberg/secondo/issues/new?template=<bug|feature|feedback>.yml&title=<title>`
   with the title URL-encoded, and the body to paste into the form.
