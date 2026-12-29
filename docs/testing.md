# Testing

How secondo is tested, and which tests cover each class of bug that the
design set out to prevent. `crates/secondo/tests/coverage.rs` checks this
file: every test named in the table must exist. It also checks that every
error code and every MCP tool has a test.

## Layers

| Layer | Where | What |
|---|---|---|
| Unit | `#[cfg(test)]` modules in each crate | Parsers, argument building, config, git targets, redaction |
| Fake backend | `crates/secondo/tests/jobs.rs` | The real server over stdio, driving `secondo-fake-<name>` scripts that replay recorded CLI output (`crates/secondo/src/fake.rs`) |
| Probes | `crates/secondo-backends/tests/probe_fake.rs` | `--version` and sign-in checks against fake CLIs |
| Plugins and CLI | `crates/secondo/tests/plugins.rs`, `cli.rs` | Plugin manifests, skills, slash commands, `secondo` subcommands |
| Live | `crates/secondo/tests/live.rs` | Opt-in runs against the real CLIs, `SECONDO_LIVE=1` ([live-runs.md](live-runs.md)) |

CI runs every layer but the live one on Linux, macOS and Windows.

## Bug classes

| Bug class | Tests |
|---|---|
| Leaked processes | `cancel_kills_the_process_tree`, `closing_stdin_cancels_running_jobs`, `a_timeout_kills_the_whole_process_tree`, `sigterm_stops_the_server_and_its_jobs`, `a_killed_servers_jobs_stop_and_the_next_server_fails_them` |
| Jobs stuck as running | `orphans_of_stale_servers_are_failed`, `a_killed_servers_jobs_stop_and_the_next_server_fails_them`, `limit_counts_jobs_of_live_servers_only`, `held_call_returns_running_job_then_result_collects_it` |
| A live server's job failed and stopped by another server's sweep | `a_stale_server_that_is_the_same_live_process_keeps_its_jobs`, `a_stale_server_whose_pid_was_reused_is_gone`, `the_sweep_leaves_the_job_of_a_live_server_with_a_stale_heartbeat`, `the_sweep_fails_the_job_of_a_stale_server_whose_pid_was_reused`, `the_sweep_fails_the_job_of_a_stale_server_that_is_a_zombie`, `a_job_started_while_the_sweep_reads_start_times_is_left_for_the_next_sweep` |
| Job result consistency | `wait_deadline_returns_a_terminal_envelope_before_notification`, `a_closed_progress_channel_only_wakes_for_the_result`, `a_panicked_collector_releases_the_job_slot`, `a_panicked_parser_releases_the_job_slot` |
| Hook env-file and stdin failures | `a_bad_hook_invocation_exits_0_with_no_output`, `hooks_exit_zero_and_never_create_state`, `parses_a_recorded_claude_code_event`, `jobs_record_the_host_session_codex_sends` |
| Hangs with no output | `idle_watchdog_stops_a_silent_job`, `hard_timeout_stops_the_job`, `a_git_command_that_runs_too_long_is_stopped`, `hooks_are_fast` |
| Windows spawning and paths | `start_time_is_stable_on_windows`, `cancel_kills_the_process_tree`, `a_timeout_kills_the_whole_process_tree`, `codex_manifest_paths_resolve`, `plugin_install_runs_the_host_cli` |
| Hardcoded sandbox and model rules | `claude_args_are_read_only_and_keep_secondo_out`, `inherit_drops_the_read_only_flags`, `write_modes_open_exactly_the_sandbox_asked_for`, `sandbox_inherit_only_in_a_snapshot_and_no_write_sandboxes`, `user_config_sets_backend_and_model_defaults` |
| Install and auth checks | `claude_fake_signed_in`, `codex_fake_stored_login_rejected`, `missing_override_reports_not_installed`, `a_signed_out_backend_is_backend_signed_out`, `claude_plugin_scope_and_settings_precedence`, `codex_plugin_trust_approval_and_timeout` |
| Commands hidden from the agent | `slash_commands_call_real_tools_and_stay_visible_to_the_agent`, `both_plugins_ship_the_same_skill` |
| Review input crashes | `binary_files_are_skipped_and_large_diffs_cut`, `symlinks_and_submodules_are_skipped`, `root_commit_diffs_against_the_empty_tree`, `findings_citing_lines_past_the_file_lose_their_lines`, `empty_working_tree_is_nothing_to_review` |
| Output and rendering | `claude_garbage_is_returned_raw`, `codex_error_events_before_a_completed_turn_are_a_warning`, `non_utf8_backend_stdout_keeps_later_events_and_the_log`, `findings_text_that_is_not_json_is_raw`, `fenced_json_is_accepted`, `output_is_host_json_and_capped`, `an_oversized_diff_is_an_error_not_a_partial_patch`, `a_non_utf8_diff_reports_where_to_find_the_original_patch`, `a_review_diff_cut_inside_utf8_can_still_be_read`, `approved_reviews_render_nonblocking_findings`, `lists_tools_with_output_schemas` |
| Review input and reviewer-reported coverage | `review_reports_model_coverage_gaps_separately_from_prepared_input`, `reviewer_coverage_distinguishes_unknown_from_no_reported_gaps` |
| Bounded job logs | `job_log_keeps_complete_lines_and_reports_when_none_fit` |
| Malformed structured findings | `malformed_findings_are_raw_without_a_structured_verdict`, `a_stored_result_with_malformed_findings_reads_back_as_unparsed` |
| CI broken by CLI releases | `unreadable_version_is_a_problem_not_a_failure`, `versions_below_the_minimum_are_too_old`, `parses_claude_version`, `parses_codex_version`, `unreadable_output_is_unknown_with_the_cli_message` |
| Recursion | `ask_refuses_inside_a_job`, `ask_refuses_when_an_ancestor_is_a_running_job`, `config_set_refuses_inside_a_job`, `setup_and_argument_failures_have_their_own_codes` |
| Delegate patch portability | `take_apply_from_a_subdirectory_applies_every_file` (POSIX shell), `delegate_take_applies_binary_files` (saved and generated patches), `pruned_take_applies_the_relocated_patch_from_a_subdirectory` (state move and shell quoting) |
| Repository paths with trailing spaces | `delegate_preserves_a_trailing_space_in_the_repository_path`, `stop_gate_preserves_a_trailing_space_in_the_repository_path` (Unix) |
| Stop-review line counts and early threshold check | `stop_gate_counts_root_untracked_files_from_subdirectories`, `stop_gate_counts_the_unterminated_final_line_of_an_untracked_file`, `stop_gate_uses_git_binary_settings_for_untracked_files`, `stop_gate_skips_fingerprinting_below_the_line_threshold` |
| Working-tree fingerprint compatibility and partial reads | `working_tree_fingerprint_matches_the_previous_file_hash`, `working_tree_fingerprint_discards_a_partial_file_hash` |
| Stop review deduplication for skipped binary edits | `stop_stats_keep_binary_modes_and_count_renamed_text`, `stop_gate_ignores_binary_content_edits_only_with_a_positive_threshold`, `stop_gate_classifies_renamed_and_converted_binaries_by_the_file_in_the_tree` (rename destinations and a binary rewritten as text), `stop_gate_asks_nothing_for_an_unchanged_tree_when_the_threshold_changes` (including binary edits after the change), `stop_gate_skips_a_binary_that_replaced_a_symlink` (Unix), `stop_fingerprints_compare_by_threshold_and_survive_reclassification` |
| Session start output and stop baseline with a slow git | `session_start_output_survives_a_slow_stop_baseline`, `the_stop_baseline_is_saved_before_a_diff_that_hangs` (Unix) |
| Delegate take uses the collected commit | `delegate_take_keeps_the_collected_commit_when_the_branch_moves` (a result on a branch from an earlier version, stored steps, and cleanup that deletes nothing), `a_branch_made_before_the_server_died_gets_its_patch_and_result` (an earlier version's recovered result: moved branch and saved-patch fallback after expiry), `delegate_result_offers_the_saved_patch_after_the_collected_commit_expires` (expired commit, including a relocated Git directory) |
| Expired starting snapshot of a recovered delegate | `a_recovered_delegate_offers_its_patch_after_the_starting_snapshot_expires` |
| Recovering an expired continuation | `continuing_a_job_whose_commit_is_gone_says_so` (with and without a saved patch), `continuation_reports_an_expired_commit_after_the_branch_moves` |
| Session IDs read as backend CLI options | `continue_from_refuses_a_session_id_that_could_be_a_flag` (both backends), `continue_from_refuses_a_job_whose_stored_session_could_be_a_flag`, `session_ids_are_limited_to_what_the_clis_emit`, `recorded_session_ids_are_valid` (fixtures), `a_resumed_claude_session_is_one_argument_with_its_flag` |
| Retrying delegate work without a session | `a_retry_without_a_session_starts_from_the_collected_commit` |
| Delegate patch write failure | `delegate_keeps_its_git_handoff_when_the_patch_cannot_be_saved` |
| Delegate collection failure | `delegate_keeps_its_worktree_when_collection_fails` (kept worktree, its path in the result, and the retry at cleanup), `cleanup_keeps_a_worktree_it_cannot_collect` (no plan, or a plan and no job record; Unix), `a_collector_panic_names_the_kept_worktree` |
| Delegate collection writes nothing the user owns (#583) | `a_branch_checked_out_in_a_left_worktree_is_never_moved`, `staged_and_unstaged_work_in_a_left_worktree_are_both_kept`, `cleanup_collects_work_a_branch_made_earlier_never_captured`, `a_branch_the_job_did_not_record_making_is_not_its_result`, `cleanup_does_not_take_an_unrelated_branch_for_a_kept_worktrees_result` (all Unix), `a_branch_named_secondo_is_not_in_the_way_of_a_result`, `create_ref_never_moves_or_follows_a_ref` |
| Delegate collection interrupted at any step (#583) | `a_collection_that_stops_at_any_step_is_finished_by_the_next` (after the capture, the recorded intent, the ref and the saved pack; a ref gone in between is made again), `a_removal_that_stopped_midway_is_taken_up_again` |
| Delegate worktree removed only with its work safe elsewhere (#583) | `a_worktree_edited_after_collection_is_kept_and_collected_again` (files, index only, HEAD only), `a_worktree_stays_without_its_ref_or_its_recovery_pack`, `the_recovery_pack_restores_a_result_whose_ref_is_gone` |
| Delegate collection by more than one server (#583) | `two_servers_cleaning_up_collect_a_worktree_once` (Unix), `a_stale_collection_can_neither_publish_nor_remove` |
| Delegate results from earlier versions (#583) | `a_result_an_earlier_version_left_on_a_branch_still_works` (read, diff, take, continuation, branch never deleted), `cleanup_finds_the_repository_after_its_linked_worktree_is_removed` |
| Cleanup deletes no ref in the caller's repository (#583) | `cleanup_removes_leftover_worktrees_and_deletes_no_ref`, `cleanup_deletes_no_result_ref_whatever_the_saved_patch` |
| Delegate diff during collection | `a_delegate_diff_is_unavailable_until_collection_is_recorded` |
| Incomplete saved diffs | `a_truncated_saved_delegate_diff_is_neither_served_nor_offered_for_take`, `untruncated_review_and_challenge_diffs_must_match_the_recorded_size` |
| Cancellation with a stale delegate handoff | `repeating_a_delegate_cancel_refreshes_its_saved_patch_handoff` |
| Follow-up context with a stale delegate handoff | `from_job_refreshes_a_pruned_delegate_handoff` |
| Prepared input coverage on backend failure | `a_backend_error_keeps_prepared_coverage_without_adding_findings` |
| UTF-8 boundaries and byte budgets for context files | `a_context_file_cut_preserves_utf8_boundaries`, `context_file_limits_include_lossy_decoding` |
| Context file byte-limit notices in the prompt and result | `context_file_budget_omissions_reach_the_prompt` |
| Native reviews with unused context arguments | `native_review_skips_resolving_unused_context` |
| Missing and unreadable config files | `report_distinguishes_missing_and_unreadable_config_files` |
| Reporting layered per-tool backend lists | `user_per_tool_backend_lists_are_reported_as_part_of_layering` |
| Removing an absent config setting | `removing_an_absent_setting_preserves_config_bytes` |
| Removing a misplaced user-only setting | `removing_a_misplaced_user_only_setting_repairs_repository_config` |
| The calling agent turning on `allow_extra_args` or `allow_full_access` | `config_set_refuses_the_keys_only_the_user_turns_on`, `the_keys_only_the_user_turns_on_are_not_assigned`, `extra_args_need_the_user_opt_in` |
| Updating user job limits with an invalid default workspace config | `config_edit_refreshes_user_limits_with_an_invalid_default_workspace` |
| Backend selection with invalid workspace config | `backends_reports_selection_unavailable_with_invalid_config` |
| Default backend explanation for generic clients | `backends_explains_generic_client_defaults_and_fallback` |
| Mode error recovery for generic clients | `generic_client_mode_error_explains_a_working_retry` |
| Working-tree snapshots of unstaged case-only renames | `working_tree_snapshots_keep_unstaged_case_only_renames` |
| Stop review of unstaged case-only renames | `stop_gate_sees_unstaged_case_only_renames` (case-insensitive volumes) |
| Delegate case-only renames | `delegate_collects_case_only_file_and_directory_renames`, `delegate_collects_a_case_rename_with_a_precomposed_index` (case-insensitive volumes), `delegate_warns_about_case_only_paths_in_saved_and_cumulative_patches` (patch guidance) |
| Delegate text after worktree or branch cleanup, including working-directory links | `delegate_text_handoff_survives_worktree_removal`, `delegate_text_resolves_working_directory_links` |
| Delegate continuation result | `delegate_continues_an_earlier_delegate_on_its_branch`, `verification_only_continuations_point_to_the_latest_take_job`, `a_net_empty_delegate_chain_has_no_take_command` |
| Continuing a delegate after its recorded commit expires | `continuing_a_job_whose_commit_is_gone_says_so`, `continuation_reports_an_expired_commit_after_the_branch_moves` |
| Retrying a stale delegate continuation | `retrying_a_stale_delegate_points_to_the_latest_job_in_the_chain` |
| Delegate escaping its worktree | `delegate_commits_to_a_branch_and_leaves_the_caller_alone`, `protected_git_paths_cover_the_whole_common_dir`, `collect_removes_a_planted_submodule_repository`, `delegate_runs_none_of_the_repositorys_hooks`, `delegate_refuses_a_claude_code_too_old_to_require_its_sandbox` |
