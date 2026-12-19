---
description: List secondo jobs, or show one
argument-hint: "[job-id]"
---

With a job ID ($ARGUMENTS), call `secondo_job_result` with `wait_seconds: 0`
to show its result or state. With no arguments, call `secondo_job_status`
and list recent jobs: ID, kind, backend, state and age.
