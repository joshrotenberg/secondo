---
description: List secondo jobs, or show one
argument-hint: "[job-id]"
---

Arguments: $ARGUMENTS

If a job ID was given, call `secondo_job_result` with that ID and
`wait_seconds: 0` to show its result or state. Otherwise call
`secondo_job_status` and list recent jobs: ID, kind, backend, state and age.
