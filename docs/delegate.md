# Delegate

`secondo_delegate` is experimental and frozen: it keeps working, and it gets
fixes for lost work or a broken invariant, but no new features (ADR 13).
Write-enabled work is planned to move to a separate tool.

It takes a `task` and runs the other agent in a temporary git worktree under
the state directory. The
worktree starts at `HEAD` plus your uncommitted changes and untracked files
(`include_uncommitted`, on by default), or at `base`. Your working tree, index
and branch are not touched.

Writes are limited to the worktree. When `workspace` is a subdirectory of
the repository, the agent runs in the worktree's copy of it and may still
write anywhere in the worktree.

- **Codex** runs with `workspace-write`, with `/tmp` and `$TMPDIR` taken out
  of its writable roots; the job gets its own `TMPDIR` in the job directory,
  removed when the job ends. The job's writable roots are set to the worktree
  and that directory, so `writable_roots` from your own Codex config do not
  apply to it.
- **Claude Code** runs with `acceptEdits` and file edits allowed only under
  the worktree (`Edit(./**)`). Bash runs inside Claude Code's sandbox with
  `failIfUnavailable` (so on Linux without bubblewrap or socat the job fails
  and names them), with unsandboxed commands off and no write access to your
  repository's `.git` at all. Claude Code's sandbox also lets Bash write in
  its own temporary directory, `/tmp/claude-<uid>` (it sets `TMPDIR` there),
  which other Claude Code sessions on the machine share; secondo cannot
  narrow that. On Windows, where that sandbox does not exist, Bash is not
  allowed and the result says so. The job is shown only Read, Grep, Glob,
  Edit, Write, NotebookEdit and Bash: no subagents, no web tools, and none
  of the tools that schedule or start work outside the worktree. Extra
  arguments that set the tools or the permission mode lift that list.

Neither agent can stage or commit in the worktree; secondo commits the
changes to the job branch. `sandbox: "inherit"` leaves sandboxing to the
CLI's own config, and `sandbox: "full"` needs `allow_full_access = true` in
the user config.

The worktree has your tracked files (and, by default, your uncommitted and
untracked ones), but not ignored ones. List those the task needs in
`worktree_copy`, such as `[".env", "node_modules"]`, relative to the
workspace; `[delegate] worktree_copy` in the config adds to it. They are
copied (cloned on APFS and on Linux filesystems with reflinks) before the
backend starts, up to 200,000 files or 120 seconds. A path that leaves the
workspace or names `.git` is refused. A path that the job's base commit does
not ignore, that has tracked files, or whose place in the worktree is taken
is skipped with a warning. Copies never go in the job's commit, even if the
run edits `.gitignore`. Files the run creates or changes under a copied
path are left out too: those that would otherwise have been committed
(the run unignored or force-added them) are named in a warning, and those
that stay ignored are dropped like any ignored file. A file elsewhere that
holds a copied file's content (the run moved or copied it), or, where git
ignores case, a copied path spelled in another case, goes back to its base
version, named in a warning. Content is matched against the copies as they
are in the workspace at collection. A copy under 16 bytes is matched only if
the run moved or changed that copy itself, so short new files such as `1`
are not mistaken for it. Inside a copied
directory only files, directories and, on Unix, symlinks are copied. The
result lists the paths the call asked for as `worktree_copy`, and a
`continue_from` job copies them again (plus any it adds, and the config's
paths as the config reads now), checked against the earlier job's result:
a path that result no longer ignores, or that no longer passes the checks
above, is skipped with a warning.

If the repository root has a `.worktreeinclude` file (`.gitignore` syntax,
the file Claude Code reads for its own worktrees), the untracked files and
directories it matches inside the workspace are copied too, at most 1,000
entries. A wholly matched directory, such as `node_modules/`, is one entry.
Paths `worktree_copy` already names do not count. Past the cap the
shallowest matches are kept, and a warning says how many were left out,
grouped by directory with the smallest groups first: a directory with up to
three left out names them, a larger one gives a count, and past 20
directories the rest are counted. List any you need in `worktree_copy`.
Each match goes through the checks above, and one that fails is skipped
with a warning rather than refusing the job. A match that holds a path
`worktree_copy` names is skipped with a warning, since the named path
takes its place; list the match in `worktree_copy` to copy all of it. `[delegate] worktree_include =
false` turns this off.

When the job ends, secondo collects what is left in the worktree as a commit
in your repository and removes the worktree. Collecting writes nothing you
own: no branch is made, moved or deleted, and the worktree's `HEAD` and index
are only read. The commit is kept by a ref of the job's own,
`refs/secondo/jobs/<job-id>/<nonce>`, which `git branch` does not list. The
result adds `ref`, `commit`, `base`, `changed_files`, `diff_stat`,
`collection` (the attempt's `generation` and `nonce`), `recovery`,
`diff` (the resource URI) and
`take`, the commands to bring the change in: `git cherry-pick` or
`git diff --no-relative ... | git -C "$(git rev-parse --show-toplevel)" apply`,
which applies from the repository root so that a run from a subdirectory does
not skip files outside it. Both commands name the collected commit, not the
ref. `branch` is always null in a new result. If Git confirms that the collected commit is gone,
the retrieved result offers the saved patch when available. For a continuation,
apply that patch to a tree that already contains the earlier job's changes.
`take_uses_saved_patch` identifies these saved-patch commands.
Secondo checks a saved patch against its recorded byte count before serving
it or offering it as a take command. The result reports an unavailable or
incomplete saved patch when the handoff file is missing or has a size mismatch.
If saving the patch fails during collection, the result warns and still
provides the ref, commit, and Git take commands.

Results from earlier versions are on a branch `secondo/<job-id>` (or
`secondo-<job-id>`) and name it in `branch`. They are still read, taken and
continued. Secondo never deletes or moves such a branch; delete it yourself
when you are done with it. An older result recovered from a branch after
its server exited has no recorded commit: it can fall back to its saved
patch if either commit in its Git diff command expires, and it warns if its
commands still follow the branch. The saved patch and the apply
command use Git's standard `a/` and `b/` prefixes and three lines of context,
with terminal color disabled. Take commands for a result whose commit or
branch is gone use the saved patch in the server's current state directory. The commands assume a POSIX
shell or PowerShell. If a saved patch's path needs different quoting in those
shells, `take_note` identifies which form to use.
When changed paths differ only by case, the result warns that Git apply can
reject the patch on a case-insensitive checkout. For a case-only rename, use
the cherry-pick option when listed, or apply the patch in a case-sensitive
checkout with the appropriate base changes.
`take` holds only commands; `take_note`, when set, says what to know before
running them, such as that a job with `include_uncommitted` must be applied to
a tree that still has those changes. A job that changed nothing makes no ref. Work
from a job that failed or timed out is collected the same way.

What the result commit holds is what `git add -A` would stage in the
worktree, less the copied inputs and unsafe links described above, on top of
the commits the backend made itself. Where those commits cannot be kept (one
changes a symlink, the job copied `worktree_copy` paths, or the worktree's
`HEAD` is no longer at or after the commit the job started from), the result
is one commit on the starting commit. Anything the result leaves out is kept
in a second commit, `recovery.source`: the files before anything was left
out, content that was staged and then changed again (as its second parent),
and the commits that were squashed. Files Git ignores are not collected.

`recovery.pack` is a Git pack in the job's directory that holds the result
commit and `recovery.source`. It does not depend on the ref: if the ref and
the commit are gone from the repository, `git unpack-objects <
<recovery.pack>` brings the commits back. The commits are otherwise kept
only as long as the ref and Git's own garbage collection keep them.

The worktree is removed only when all of this holds: the stored result names
the last collection of the job, the ref is at the collected commit, the
recovery pack holds the commits, and the worktree's `HEAD`, index and files
are still exactly what was collected. The last check runs twice, before and
after the worktree is moved out of its path. Otherwise the worktree is kept.
If the changes cannot be collected at all, the `kept_worktree` field holds
its path and a warning gives the reason. A later cleanup collects a kept
worktree again, from what it holds then, as a new collection with a new ref;
the refs of earlier collections are left as they are. A ref in the way of a
result is never moved: the collection takes another name.

Each collection is recorded in the state database, with its generation and
ref name, before the ref is created, so one that stopped at any step is
taken up again where it was, and a ref without a record is never taken for a
result. Collection, continuation and cleanup of one worktree hold the same
lock across servers, and a result is stored only if its collection is still
the job's last.

Limits: a process that keeps a directory inside the worktree open can still
write there after the last check, which secondo cannot see. Deleting a job's
ref and running `git gc` removes the commits from the repository; the
recovery pack and the saved patch remain.

The MCP text result shows the commit and its ref, the diff URI and available
take commands along with any take note. Links in the summary that point into
the removed worktree are shown as repository-relative paths, with the result
ref while its commit is available. Links starting with `$PWD/` or `${PWD}/` use the backend's
working directory inside the worktree, including when the job starts in a
repository subdirectory. The `worktree_subdir` field records that directory
relative to the worktree root. An empty string means the root, and older
results may omit the field.

To build on a delegate job, pass its ID as `continue_from`. secondo
resumes that job's backend session in a fresh worktree at the same path
(Claude Code finds a session by its directory), starting from the earlier
result. The new work is a new commit on top of the earlier one, on a ref of
the new job; the result names `continued_from`. The diff resource starts at that earlier
job. When the collected commit is available, `take` applies the whole
chain. The MCP text labels both scopes.
A continuation that adds no edits can point back to a previous job in
`take_note`. Call `secondo_job_result` for that job to get its current take
instructions, including after its commit is gone.
If a continuation restores the chain's starting tree, the result keeps the
ref and per-job diff. Its `take` is null and `take_note` explains that the
chain has no net changes to apply.
The backend and workspace come from the earlier job, and `base` and
`include_uncommitted` do not apply. Delegate jobs keep their backend session for
this, so they show up in the CLI's own session list.
If a job saved edits before its backend reported a session, the suggested
fresh delegate call starts from its recorded commit when it is still available.
When the recorded result commit expires and its saved patch is available, the
continuation error points to the earlier result for recovery.

A chain is linear: each job can be continued once. A second continuation
while the first is still running is refused; once the first finishes,
continuing the same job again is refused with the ID of the job that
continued it, so continue that one instead. (A continuation that ended
before its backend saved a session does not count.) To try two directions
from one result, start a fresh delegate job for the second with `base` set
to the earlier job's `commit`. It starts a new backend
session, and its `take` covers only its own changes on top of that commit:
take the earlier job's result first, or merge the new job's commit, which
already contains it.

The result also lists the shell commands the backend ran: `commands` (the
first 100, each with `command` cut to 300 characters, `exit_code` and
`status`), `commands_total` and `commands_resource`, which has them all
(up to 2,000, each up to 2,000 characters; a cut one has `truncated`). They
come from the CLI's event log: Claude Code `Bash` tool calls and Codex
`command_execution` items. Claude Code reports an exit code only for a
failed command, read from its "Exit code N" message. `status` is
`completed`, `failed`, `declined` (refused before it ran), `background`
(started in the background; its outcome is not in the log) or `unknown`
(still running when the job stopped).

When a server starts, it removes worktree directories that jobs left behind
(a killed server, say) an hour after the job ended. Before it removes the
worktree of a delegate job, it collects what is there, as a cancel or
timeout would, and `secondo_job_result` then shows the result with a warning
that it was collected late. A delegate worktree that cannot be collected is
kept: one whose job has no collection plan, whose repository is no longer
where the job was made, or whose directory has a plan and no job record.

Cleanup deletes no ref in your repository: not a job's ref, and not a
`secondo/<job-id>` branch from an earlier version. `[delegate]
branch_ttl_days` (default 7, user config only, 0 turns it off) now only sets
when cleanup checks whether such a branch is gone already; if it is, the
stored result stops offering it and its take commands use the saved patch.
To drop the refs of old jobs yourself, delete them with
`git for-each-ref --format='%(refname)' refs/secondo/jobs | xargs -n 1 git update-ref -d`.
