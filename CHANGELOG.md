# Changelog

All notable changes to this project will be documented in this file.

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


