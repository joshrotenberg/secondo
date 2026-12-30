# Changelog

All notable changes to this project will be documented in this file.

## [0.5.1] - 2026-12-30

### Documentation

- **mcp:** Add an error-code table and a troubleshooting page



## [0.5.0] - 2026-12-30

### Bug Fixes

- **mcp:** Report a Codex error event as a warning when the turn completes ([#600](https://github.com/joshrotenberg/secondo/pull/600))
- **review:** Flag malformed findings in stored results ([#581](https://github.com/joshrotenberg/secondo/pull/581))
- **review:** Read backend_verdict only on a normalized approval ([#582](https://github.com/joshrotenberg/secondo/pull/582))
- **mcp:** Do not count a zombie backend as running in startup cleanup ([#611](https://github.com/joshrotenberg/secondo/pull/611))
- **config:** Say when a tool's backend is ignored because backends does not allow it ([#580](https://github.com/joshrotenberg/secondo/pull/580))
- **mcp:** Keep the job of a live server whose heartbeat is stale ([#599](https://github.com/joshrotenberg/secondo/pull/599))
- **config:** Refuse to set allow_extra_args and allow_full_access through secondo_config ([#601](https://github.com/joshrotenberg/secondo/pull/601))
- **mcp:** Refuse a continue_from session ID that could be read as a flag ([#603](https://github.com/joshrotenberg/secondo/pull/603))
- **delegate:** Keep the worktree when collection fails ([#608](https://github.com/joshrotenberg/secondo/pull/608))

### Features

- **hooks:** Say at session start when the plugin files do not match the secondo binary ([#578](https://github.com/joshrotenberg/secondo/pull/578))

### Performance

- **review:** Avoid repeat stop requests for edits to a skipped binary ([#503](https://github.com/joshrotenberg/secondo/pull/503))



## [0.4.2] - 2026-12-21

### Features

- **review:** Distinguish input coverage from reviewer-reported gaps ([#558](https://github.com/joshrotenberg/secondo/pull/558))



## [0.4.1] - 2026-12-21

### Features

- **plugins:** /secondo:validate runs small checks based on the user's config ([#565](https://github.com/joshrotenberg/secondo/pull/565))



## [0.4.0] - 2026-12-21

### Bug Fixes

- **review:** Count a commit or pull request behind an env prefix or wrapper ([#416](https://github.com/joshrotenberg/secondo/pull/416))
- **review:** Read commands after a heredoc's terminator ([#417](https://github.com/joshrotenberg/secondo/pull/417))
- **review:** Map a native review's single comment to a finding ([#370](https://github.com/joshrotenberg/secondo/pull/370))
- **core:** Retry state database setup while another process holds it ([#372](https://github.com/joshrotenberg/secondo/pull/372))
- **mcp:** Return terminal results when a job wait expires
- **mcp:** Stop polling closed job progress channels
- **mcp:** Finalize jobs when result collection panics
- **delegate:** Preserve case-only renames during collection
- **review:** Serve a Claude reviewer's file reads from the snapshot only ([#369](https://github.com/joshrotenberg/secondo/pull/369))
- **review:** Match a dismissed finding the reviewer rewords, by its repeat tag ([#373](https://github.com/joshrotenberg/secondo/pull/373))
- **challenge:** Serve a Claude challenge's file reads through secondo and load no repository settings ([#376](https://github.com/joshrotenberg/secondo/pull/376))
- **dismiss:** Tell hosts a dismissal is repository-wide and not for off-topic findings ([#377](https://github.com/joshrotenberg/secondo/pull/377))
- **codex:** Confine Codex reviews and challenges to the repository with a permission profile ([#381](https://github.com/joshrotenberg/secondo/pull/381))
- **config:** A pinned refusal of continue_from no longer tells the caller to leave out backend ([#383](https://github.com/joshrotenberg/secondo/pull/383))
- **config:** Name backends among the settings that take a list ([#386](https://github.com/joshrotenberg/secondo/pull/386))
- **config:** A removal that empties the repository file deletes it ([#387](https://github.com/joshrotenberg/secondo/pull/387))
- **config:** The default's reason names the backends list that decided it ([#396](https://github.com/joshrotenberg/secondo/pull/396))
- **mcp:** A mode conflict names the argument that brought the backend in ([#398](https://github.com/joshrotenberg/secondo/pull/398))
- **review:** Count quiet git commits in the commit trigger ([#403](https://github.com/joshrotenberg/secondo/pull/403))
- **review:** Read a secondo envelope sent as a JSON string in tool_response ([#405](https://github.com/joshrotenberg/secondo/pull/405))
- **review:** Word each hook request for its report level ([#406](https://github.com/joshrotenberg/secondo/pull/406))
- **review:** Show a completion line only for a job secondo recorded ([#411](https://github.com/joshrotenberg/secondo/pull/411))
- **review:** Word report = silent as a config setting the agent can follow ([#415](https://github.com/joshrotenberg/secondo/pull/415))
- **review:** A Bash call that commits and then fails still asks for a commit review ([#423](https://github.com/joshrotenberg/secondo/pull/423))
- **config:** A repository backends list narrows the user's and cannot add to it ([#424](https://github.com/joshrotenberg/secondo/pull/424))
- **review:** Report = "silent" asks for one short line, not for no mention ([#428](https://github.com/joshrotenberg/secondo/pull/428))
- **cli:** The status line finds reviews when cwd goes through a symlink ([#429](https://github.com/joshrotenberg/secondo/pull/429))
- **mcp:** Cancel leaves no command running when a backend is slow to stop ([#432](https://github.com/joshrotenberg/secondo/pull/432))
- **review:** The silent request asks not to describe the findings ([#433](https://github.com/joshrotenberg/secondo/pull/433))
- **config:** An unknown key's error names the running version ([#435](https://github.com/joshrotenberg/secondo/pull/435))
- **mcp:** The slot wait error uses the singular for one job ([#437](https://github.com/joshrotenberg/secondo/pull/437))
- **review:** A run that ends without its closing event is failed, not completed ([#441](https://github.com/joshrotenberg/secondo/pull/441))
- **mcp:** Refuse oversized diff resources ([#447](https://github.com/joshrotenberg/secondo/pull/447))
- **delegate:** Generate portable Git patches
- **mcp:** Reject non-UTF-8 text patches
- **delegate:** Omit take commands when a chain has no net changes
- **delegate:** Show durable handoff details in text results
- **mcp:** Finalize jobs when the output parser panics
- **mcp:** Keep reading backend stdout after invalid UTF-8
- **review:** Preserve case-only renames in working-tree snapshots
- **delegate:** Quote apostrophes in pruned patch paths
- **delegate:** Point no-op continuations to earlier take guidance
- **delegate:** Pin take commands to the collected commit
- **mcp:** Report job logs with no complete retained line
- **delegate:** Offer the saved patch when the collected commit expires
- **delegate:** Resolve pruned take paths from current state
- **delegate:** Preserve trailing spaces in repository paths
- **review:** Preserve trailing spaces in stop hook repository paths
- **review:** Count repository-wide changes for the stop hook
- **review:** Count unterminated lines for the stop review threshold
- **delegate:** Explain case-only patch failures
- **review:** Detect case-only renames in the stop hook
- **review:** Count binary files consistently for stop review
- **delegate:** Render literal working-directory links
- **review:** Skip large untracked binaries at the stop-review threshold
- **delegate:** Distinguish continuation diffs from cumulative take commands
- **delegate:** Clear pruned take commands when the saved patch is missing
- **delegate:** Keep expired result branches when the saved patch is missing
- **mcp:** Reject incomplete saved job diffs
- **mcp:** Refresh delegate handoffs in cancellation responses
- **mcp:** Refresh delegate handoffs in from_job context
- **mcp:** Enforce context file byte limits after decoding
- **mcp:** Disclose context file omissions in backend prompts
- **review:** Skip unused context validation for native Codex reviews
- **config:** Report unreadable configuration files
- **config:** Report layered per-tool backend lists accurately
- **config:** Preserve files when removing an absent setting
- **config:** Allow removing misplaced user-only settings
- **config:** Apply user job limits with an invalid default workspace config
- **mcp:** Report backend selection as blocked by invalid config
- **mcp:** Explain the default backend for an unknown client provider
- **mcp:** Give valid mode recovery instructions for unknown clients
- **delegate:** Describe expired continuation commits accurately
- **delegate:** Point stale continuation retries to the latest job
- **delegate:** Retain result branch metadata when saving the patch fails
- **mcp:** Withhold delegate diffs while collection writes the patch
- **delegate:** Preserve collected edits in retries without a saved session
- **delegate:** Offer the saved patch when a recovered head expires
- **delegate:** Offer the saved patch when a recovered base expires
- **delegate:** Refresh the saved patch fallback after the Git directory moves
- **delegate:** Point expired continuation retries to the saved patch
- **review:** Retain prepared input coverage after backend errors
- **review:** Keep malformed findings replies as raw output

### Documentation

- Add logo to README ([#407](https://github.com/joshrotenberg/secondo/pull/407))

### Features

- **review:** Remember dismissed findings ([#362](https://github.com/joshrotenberg/secondo/pull/362))
- **config:** Pin backends and skip a signed-out default ([#380](https://github.com/joshrotenberg/secondo/pull/380))
- **config:** Backends order as preference, per-call mode, skipped backends ([#391](https://github.com/joshrotenberg/secondo/pull/391))
- **review:** Review trigger, visible lines, status line and report levels ([#393](https://github.com/joshrotenberg/secondo/pull/393))

### Miscellaneous Tasks

- **review:** Keep nonblocking findings visible on approval

### Performance

- **review:** Skip stop fingerprints below the line threshold
- **review:** Bound memory while fingerprinting the working tree

### Testing

- **delegate:** Retry cleanup while another test's fork holds the claim lock ([#414](https://github.com/joshrotenberg/secondo/pull/414))
- **review:** Rename fake backends into place instead of rewriting them ([#427](https://github.com/joshrotenberg/secondo/pull/427))



## [0.3.0] - 2026-12-20

### Bug Fixes

- **mcp:** Classify a Codex token refresh that says to sign in again as backend_signed_out ([#312](https://github.com/joshrotenberg/secondo/pull/312))
- **delegate:** Serialize worktree claim takeover with a file lock ([#336](https://github.com/joshrotenberg/secondo/pull/336))
- **delegate:** Group paths left out past the .worktreeinclude cap by directory, smallest first ([#339](https://github.com/joshrotenberg/secondo/pull/339))
- **mcp:** The orphan sweep stops a group with SIGTERM before SIGKILL ([#348](https://github.com/joshrotenberg/secondo/pull/348))
- **delegate:** Record a worktree_copy path as copied only if something was written ([#353](https://github.com/joshrotenberg/secondo/pull/353))
- **delegate:** Recognize copies under names the filesystem folds ([#357](https://github.com/joshrotenberg/secondo/pull/357))
- **cli:** Remove the uninstalled scope's own Claude Code marketplace declaration ([#304](https://github.com/joshrotenberg/secondo/pull/304))
- **delegate:** Keep worktree_copy paths out of the result branch's history ([#308](https://github.com/joshrotenberg/secondo/pull/308))
- **config:** Pass over an empty .git directory when finding the repository config ([#315](https://github.com/joshrotenberg/secondo/pull/315))
- **delegate:** Keep take to commands and put the note in take_note ([#319](https://github.com/joshrotenberg/secondo/pull/319))
- **delegate:** Keep a worktree_copy file's content out of the result under another name or case ([#324](https://github.com/joshrotenberg/secondo/pull/324))
- **delegate:** Name .worktreeinclude, not worktree_copy, in warnings for its matches ([#326](https://github.com/joshrotenberg/secondo/pull/326))
- **delegate:** Keep the shallowest .worktreeinclude matches past the cap and name the ones left out ([#330](https://github.com/joshrotenberg/secondo/pull/330))
- **delegate:** Match short copies elsewhere only when the run moved or changed the copy ([#331](https://github.com/joshrotenberg/secondo/pull/331))
- **mcp:** Say a job was stopped by server shutdown, not cancelled by a caller ([#332](https://github.com/joshrotenberg/secondo/pull/332))
- **mcp:** Stop a backend's process group when its server is killed ([#333](https://github.com/joshrotenberg/secondo/pull/333))
- **delegate:** Check a worktree_copy source still resolves inside the workspace just before copying ([#334](https://github.com/joshrotenberg/secondo/pull/334))
- **mcp:** Stop slot waiters when stdin closes ([#335](https://github.com/joshrotenberg/secondo/pull/335))
- **delegate:** Build the patch and result from a branch its server made before dying ([#337](https://github.com/joshrotenberg/secondo/pull/337))
- **delegate:** Keep orphaned work when its checkout is no longer the job's repository ([#340](https://github.com/joshrotenberg/secondo/pull/340))
- **delegate:** Release and refresh a worktree claim only for its own job ([#341](https://github.com/joshrotenberg/secondo/pull/341))
- **delegate:** Hold the claim lock through cleanup and through removal on finish ([#343](https://github.com/joshrotenberg/secondo/pull/343))
- **delegate:** Name a continuation's worktree by its resolved path ([#347](https://github.com/joshrotenberg/secondo/pull/347))
- **delegate:** Say a waiting continuation's worktree was taken over, not that the queue was full ([#349](https://github.com/joshrotenberg/secondo/pull/349))
- **delegate:** Hold the claim lock while a continuation waits for a slot ([#351](https://github.com/joshrotenberg/secondo/pull/351))
- **delegate:** End a git call at its deadline when a child holds its output open ([#352](https://github.com/joshrotenberg/secondo/pull/352))
- **delegate:** Fingerprint worktree_copy files when copying ([#354](https://github.com/joshrotenberg/secondo/pull/354))
- **delegate:** Keep moved copied symlinks out of the result ([#355](https://github.com/joshrotenberg/secondo/pull/355))
- **review:** Give quiet backends ten minutes before the idle timeout ([#358](https://github.com/joshrotenberg/secondo/pull/358))

### Documentation

- **mcp:** Explain the workspace argument and point cwd at it ([#295](https://github.com/joshrotenberg/secondo/pull/295))
- **mcp:** Say how wait values above 600 are handled ([#322](https://github.com/joshrotenberg/secondo/pull/322))
- **review:** Explain the review model default and where results show it ([#359](https://github.com/joshrotenberg/secondo/pull/359))

### Features

- **delegate:** Read .worktreeinclude for worktree_copy ([#298](https://github.com/joshrotenberg/secondo/pull/298))
- **delegate:** Collect an orphaned job's partial work before cleanup ([#306](https://github.com/joshrotenberg/secondo/pull/306))
- **mcp:** Let a paid call wait for a free job slot ([#320](https://github.com/joshrotenberg/secondo/pull/320))
- **cli:** Install the host plugin from files embedded in the binary ([#325](https://github.com/joshrotenberg/secondo/pull/325))
- **review:** Allow git reads, mark unconfirmed findings, read changed files first ([#360](https://github.com/joshrotenberg/secondo/pull/360))

### Testing

- **ci:** Count an unreaped zombie as stopped in the process cleanup checks ([#317](https://github.com/joshrotenberg/secondo/pull/317))



## [0.2.0] - 2026-12-20

### Bug Fixes

- **review:** Say a requested command was not run instead of presenting a result as its output ([#292](https://github.com/joshrotenberg/secondo/pull/292))

### Documentation

- Present same-provider reviews as a first-class use ([#291](https://github.com/joshrotenberg/secondo/pull/291))

### Features

- **delegate:** List only the tools a Claude Code write job needs ([#293](https://github.com/joshrotenberg/secondo/pull/293))
- **delegate:** Continue a delegate job from /secondo:delegate and the prompt ([#294](https://github.com/joshrotenberg/secondo/pull/294))

### Performance

- **review:** List only the read-only tools to Claude Code ([#286](https://github.com/joshrotenberg/secondo/pull/286))



## [0.1.0] - 2026-12-20

### Bug Fixes

- Stop backend processes left by a killed server ([#13](https://github.com/joshrotenberg/secondo/pull/13))
- Check finding line numbers against the reviewed files ([#16](https://github.com/joshrotenberg/secondo/pull/16))
- Smooth rough edges from integration testing ([#29](https://github.com/joshrotenberg/secondo/pull/29))
- Reject a relative SECONDO_STATE_DIR ([#38](https://github.com/joshrotenberg/secondo/pull/38))
- Clamp wait_seconds in doctor's tool_timeout_sec check ([#41](https://github.com/joshrotenberg/secondo/pull/41))
- Remove the job directory of a refused review or challenge ([#44](https://github.com/joshrotenberg/secondo/pull/44))
- Print help for secondo hook --help ([#43](https://github.com/joshrotenberg/secondo/pull/43))
- Report an unparseable Codex config.toml in doctor ([#45](https://github.com/joshrotenberg/secondo/pull/45))
- Check Claude plugin scope, project settings and CLAUDE_CONFIG_DIR ([#46](https://github.com/joshrotenberg/secondo/pull/46))
- Fail secondo doctor on a host plugin problem ([#52](https://github.com/joshrotenberg/secondo/pull/52))
- Resolve symlinks in the Claude plugin project scope check ([#53](https://github.com/joshrotenberg/secondo/pull/53))
- Check secondo_review prompt targets and refuse blank prompt arguments ([#54](https://github.com/joshrotenberg/secondo/pull/54))
- Stop advertising resource subscriptions and check job IDs on result ([#55](https://github.com/joshrotenberg/secondo/pull/55))
- Refuse base or commit with a review target that ignores them ([#66](https://github.com/joshrotenberg/secondo/pull/66))
- Return state directory problems as a non-retryable setup_error ([#67](https://github.com/joshrotenberg/secondo/pull/67))
- Name every bad key in config errors from paid calls ([#69](https://github.com/joshrotenberg/secondo/pull/69))
- Include config file problems in the setup report ([#70](https://github.com/joshrotenberg/secondo/pull/70))
- Hash each changed file in the stop gate fingerprint ([#77](https://github.com/joshrotenberg/secondo/pull/77))
- Make the stop gate settings user-only ([#78](https://github.com/joshrotenberg/secondo/pull/78))
- Refuse unknown tool arguments ([#79](https://github.com/joshrotenberg/secondo/pull/79))
- Skip a rename's old path correctly in the stop gate fingerprint ([#84](https://github.com/joshrotenberg/secondo/pull/84))
- Keep the user's stop gate when the repository config has an error ([#85](https://github.com/joshrotenberg/secondo/pull/85))
- Give the challenge subject hint without a subject and name all unknown keys ([#86](https://github.com/joshrotenberg/secondo/pull/86))
- Refuse unknown arguments to secondo_backends ([#88](https://github.com/joshrotenberg/secondo/pull/88))
- Read a tool call with no arguments as an empty object ([#91](https://github.com/joshrotenberg/secondo/pull/91))
- Return argument errors as invalid_argument envelopes ([#94](https://github.com/joshrotenberg/secondo/pull/94))
- Announce a cleanly stopped server's jobs to its host ([#96](https://github.com/joshrotenberg/secondo/pull/96))
- Refuse secondo_config set inside a secondo job ([#103](https://github.com/joshrotenberg/secondo/pull/103))
- Keep comments, remove keys and edit inline tables in config set ([#104](https://github.com/joshrotenberg/secondo/pull/104))
- Write config through symlinks, keep its mode, and lock sets ([#105](https://github.com/joshrotenberg/secondo/pull/105))
- Refuse removing a config table and keep the header comment on top ([#110](https://github.com/joshrotenberg/secondo/pull/110))
- Keep the config header through removals, table comments and CRLF ([#114](https://github.com/joshrotenberg/secondo/pull/114))
- Keep a config file's BOM and do not double the header's blank line ([#117](https://github.com/joshrotenberg/secondo/pull/117))
- Scope Claude delegate file edits to the worktree ([#125](https://github.com/joshrotenberg/secondo/pull/125))
- Make delegate take and saved diff carry binary files ([#126](https://github.com/joshrotenberg/secondo/pull/126))
- Keep delegate Bash out of the caller's .git ([#128](https://github.com/joshrotenberg/secondo/pull/128))
- Run none of the repository's hooks for secondo's git commands ([#129](https://github.com/joshrotenberg/secondo/pull/129))
- Run a delegate from a subdirectory workspace in that subdirectory ([#131](https://github.com/joshrotenberg/secondo/pull/131))
- Drop a stale stop review note and list the allowed stop_review values ([#132](https://github.com/joshrotenberg/secondo/pull/132))
- Keep delegate Bash and collect out of the caller's git data ([#144](https://github.com/joshrotenberg/secondo/pull/144))
- Refuse to run delegate Bash when Claude Code's sandbox is unavailable ([#146](https://github.com/joshrotenberg/secondo/pull/146))
- Use the configured wait_seconds for secondo_delegate ([#148](https://github.com/joshrotenberg/secondo/pull/148))
- Refuse an empty continue_from ([#150](https://github.com/joshrotenberg/secondo/pull/150))
- **review:** Run every git command through one hardened helper ([#158](https://github.com/joshrotenberg/secondo/pull/158))
- **cli:** Say version unknown, not not found, for an installed backend ([#167](https://github.com/joshrotenberg/secondo/pull/167))
- **cli:** Label issues filed through gh from the feedback command ([#168](https://github.com/joshrotenberg/secondo/pull/168))
- **delegate:** Leave symlinks that point outside the repository out of the result ([#172](https://github.com/joshrotenberg/secondo/pull/172))
- **cli:** Stop a timed-out probe's whole process group ([#173](https://github.com/joshrotenberg/secondo/pull/173))
- **delegate:** Treat a pre-release of the minimum Claude Code version as too old ([#178](https://github.com/joshrotenberg/secondo/pull/178))
- **review:** Read Claude's sign-in failure from its result, and drop the placeholder session ([#179](https://github.com/joshrotenberg/secondo/pull/179))
- **review:** Treat a Codex 401 as backend_signed_out ([#180](https://github.com/joshrotenberg/secondo/pull/180))
- **mcp:** Stop the ancestor walk at a reused PID on Windows ([#182](https://github.com/joshrotenberg/secondo/pull/182))
- **delegate:** Leave out link changes that would redirect an existing link ([#193](https://github.com/joshrotenberg/secondo/pull/193))
- **delegate:** Create every worktree_copy entry new instead of following one ([#195](https://github.com/joshrotenberg/secondo/pull/195))
- **delegate:** Prune branches from the repository's git directory ([#196](https://github.com/joshrotenberg/secondo/pull/196))
- **delegate:** Stop offering a pruned branch in the job result ([#197](https://github.com/joshrotenberg/secondo/pull/197))
- **cli:** Finish a probe when it exits, not when its output closes ([#198](https://github.com/joshrotenberg/secondo/pull/198))
- **hooks:** Ask Codex for a 3 second SessionEnd hook ([#200](https://github.com/joshrotenberg/secondo/pull/200))
- **delegate:** Keep Codex delegate writes out of /tmp and $TMPDIR ([#210](https://github.com/joshrotenberg/secondo/pull/210))
- **cli:** Report Codex hooks approved for an earlier plugin version ([#211](https://github.com/joshrotenberg/secondo/pull/211))
- **delegate:** Resolve absolute and above-root link targets as the filesystem does ([#212](https://github.com/joshrotenberg/secondo/pull/212))
- **delegate:** Refuse a worktree_copy into a directory whose name differs in case ([#213](https://github.com/joshrotenberg/secondo/pull/213))
- **delegate:** A continuation that saved no session does not end the chain ([#214](https://github.com/joshrotenberg/secondo/pull/214))
- **delegate:** Say a continued job's result is gone instead of naming a base ([#215](https://github.com/joshrotenberg/secondo/pull/215))
- **delegate:** Name the working directory in the continuation prompt ([#216](https://github.com/joshrotenberg/secondo/pull/216))
- **delegate:** A looping base link no longer leaves out every new link ([#217](https://github.com/joshrotenberg/secondo/pull/217))
- **review:** Keep the index copy's modification time when snapshotting ([#219](https://github.com/joshrotenberg/secondo/pull/219))
- **delegate:** A link loop outside the repository no longer leaves out every new link ([#221](https://github.com/joshrotenberg/secondo/pull/221))
- **ci:** Ship LICENSE-MIT and LICENSE-APACHE in every crate package ([#226](https://github.com/joshrotenberg/secondo/pull/226))
- **ci:** Version the plugins with the release and name delegate in their descriptions ([#238](https://github.com/joshrotenberg/secondo/pull/238))
- **cli:** Doctor fails when no backend can run a job or a backend path is wrong ([#248](https://github.com/joshrotenberg/secondo/pull/248))
- **cli:** Report a Codex hook turned off in /hooks as off, not trusted ([#249](https://github.com/joshrotenberg/secondo/pull/249))
- **config:** A repository top-level setting beats a user per-tool setting ([#250](https://github.com/joshrotenberg/secondo/pull/250))
- **delegate:** Apply take's patch from the repository root ([#251](https://github.com/joshrotenberg/secondo/pull/251))
- **review:** Skip files a cut diff left out as size_limit, not reviewed ([#252](https://github.com/joshrotenberg/secondo/pull/252))
- **review:** Gate stops only on changes the session made ([#253](https://github.com/joshrotenberg/secondo/pull/253))
- **mcp:** Treat a SECONDO_DEPTH that does not parse as nested ([#254](https://github.com/joshrotenberg/secondo/pull/254))
- **mcp:** Describe delegate in the job-diff resource and report a state dir that is a file ([#255](https://github.com/joshrotenberg/secondo/pull/255))
- **cli:** Doctor reports an installed plugin whose version differs from the binary ([#256](https://github.com/joshrotenberg/secondo/pull/256))
- **config:** Let secondo_config set delegate.worktree_copy to a list of strings ([#257](https://github.com/joshrotenberg/secondo/pull/257))
- **config:** Report out-of-range values and verb keys in the wrong table ([#258](https://github.com/joshrotenberg/secondo/pull/258))
- **review:** Tell the backend which changed files were skipped and why ([#259](https://github.com/joshrotenberg/secondo/pull/259))
- **review:** Warn when native review replaces the configured or default backend ([#260](https://github.com/joshrotenberg/secondo/pull/260))
- **review:** Refuse challenge arguments that would be ignored ([#261](https://github.com/joshrotenberg/secondo/pull/261))
- **mcp:** Make every next_step a complete call ([#265](https://github.com/joshrotenberg/secondo/pull/265))
- **delegate:** Copy the earlier job's worktree_copy paths into a continuation ([#269](https://github.com/joshrotenberg/secondo/pull/269))
- **delegate:** Warn about files the run made under a worktree_copy path ([#271](https://github.com/joshrotenberg/secondo/pull/271))
- **review:** Fall back from config native when Codex is not installed ([#272](https://github.com/joshrotenberg/secondo/pull/272))
- **review:** Keep coverage when the backend output does not parse ([#278](https://github.com/joshrotenberg/secondo/pull/278))
- **cli:** Stop doctor and the plugin commands panicking when stdout closes ([#279](https://github.com/joshrotenberg/secondo/pull/279))
- **cli:** Say which host plugin install --host all skipped, and refuse --scope with --host other ([#281](https://github.com/joshrotenberg/secondo/pull/281))
- **cli:** Remove the plugin marketplace only where it is, and from every scope secondo added it to ([#282](https://github.com/joshrotenberg/secondo/pull/282))
- **review:** Tell read-only Claude Code jobs they have no shell ([#284](https://github.com/joshrotenberg/secondo/pull/284))

### Documentation

- Drop the static binary wording ([#7](https://github.com/joshrotenberg/secondo/pull/7))
- Update the README quick start and add resources and prompts ([#56](https://github.com/joshrotenberg/secondo/pull/56))
- Set tool_timeout_sec in the README Codex quick start ([#65](https://github.com/joshrotenberg/secondo/pull/65))
- Describe same-provider review as a supported setup ([#135](https://github.com/joshrotenberg/secondo/pull/135))
- Add a complete, commented sample config ([#136](https://github.com/joshrotenberg/secondo/pull/136))
- Describe 0.1.0 in the README, not a build target ([#247](https://github.com/joshrotenberg/secondo/pull/247))
- **delegate:** List delegate for sandbox inherit, and say a chain continues one job at a time ([#267](https://github.com/joshrotenberg/secondo/pull/267))
- **readme:** Add badges, verify commands and polish for 0.1.0 ([#266](https://github.com/joshrotenberg/secondo/pull/266))
- **readme:** Restructure to the README standard and move reference to docs/ ([#270](https://github.com/joshrotenberg/secondo/pull/270))
- **readme:** Add review and challenge recordings generated from vhs tapes ([#280](https://github.com/joshrotenberg/secondo/pull/280))

### Features

- Secondo_backends tool and secondo serve ([#3](https://github.com/joshrotenberg/secondo/pull/3))
- Job core, job tools and secondo_ask ([#4](https://github.com/joshrotenberg/secondo/pull/4))
- Secondo_review and secondo_challenge ([#5](https://github.com/joshrotenberg/secondo/pull/5))
- Codex native review for secondo_review ([#6](https://github.com/joshrotenberg/secondo/pull/6))
- Add continue_from, from_job and context_paths ([#8](https://github.com/joshrotenberg/secondo/pull/8))
- Config files ([#9](https://github.com/joshrotenberg/secondo/pull/9))
- Session and inbox hooks ([#11](https://github.com/joshrotenberg/secondo/pull/11))
- Host plugins for Claude Code and Codex ([#12](https://github.com/joshrotenberg/secondo/pull/12))
- Parse the CLI with clap ([#28](https://github.com/joshrotenberg/secondo/pull/28))
- Add the sandbox argument ([#30](https://github.com/joshrotenberg/secondo/pull/30))
- Extend secondo doctor with state and host plugin checks ([#31](https://github.com/joshrotenberg/secondo/pull/31))
- Show doctor's host checks in /secondo:setup ([#37](https://github.com/joshrotenberg/secondo/pull/37))
- Expose job resources and one prompt per verb ([#42](https://github.com/joshrotenberg/secondo/pull/42))
- Opt-in review gate when Claude Code stops ([#59](https://github.com/joshrotenberg/secondo/pull/59))
- Skip the stop gate when the changes are the ones already gated ([#71](https://github.com/joshrotenberg/secondo/pull/71))
- Record Codex session IDs on jobs and bind hosts by start time ([#87](https://github.com/joshrotenberg/secondo/pull/87))
- Let the agent read and change secondo config, applied without a restart ([#90](https://github.com/joshrotenberg/secondo/pull/90))
- Refuse jobs started from inside a secondo job by ancestry ([#95](https://github.com/joshrotenberg/secondo/pull/95))
- Add secondo_delegate ([#118](https://github.com/joshrotenberg/secondo/pull/118))
- Add a note mode to the stop review gate ([#124](https://github.com/joshrotenberg/secondo/pull/124))
- Add a feedback command and issue templates ([#149](https://github.com/joshrotenberg/secondo/pull/149))
- **cli:** Check a minimum Claude Code version ([#157](https://github.com/joshrotenberg/secondo/pull/157))
- **delegate:** Clean up old worktrees and branches ([#181](https://github.com/joshrotenberg/secondo/pull/181))
- **delegate:** Copy ignored paths into the worktree ([#185](https://github.com/joshrotenberg/secondo/pull/185))
- **delegate:** Record the commands the backend ran ([#186](https://github.com/joshrotenberg/secondo/pull/186))
- **delegate:** Add /secondo:delegate and a delegate prompt ([#187](https://github.com/joshrotenberg/secondo/pull/187))
- **delegate:** Continue a delegate job on its branch ([#194](https://github.com/joshrotenberg/secondo/pull/194))
- **cli:** Bring secondo plugin install to parity with adrs ([#264](https://github.com/joshrotenberg/secondo/pull/264))

### Miscellaneous Tasks

- Initialize repository
- Scaffold workspace, CI, README and ADRs ([#1](https://github.com/joshrotenberg/secondo/pull/1))
- Build release binaries with cargo-dist ([#143](https://github.com/joshrotenberg/secondo/pull/143))

### Refactor

- Introduce the backend trait ([#115](https://github.com/joshrotenberg/secondo/pull/115))

### Testing

- Add an opt-in live smoke run ([#127](https://github.com/joshrotenberg/secondo/pull/127))
- **mcp:** Cover every tool, error code and bug class ([#166](https://github.com/joshrotenberg/secondo/pull/166))
- **review:** Verify Codex hooks live and add Codex golden events ([#170](https://github.com/joshrotenberg/secondo/pull/170))


