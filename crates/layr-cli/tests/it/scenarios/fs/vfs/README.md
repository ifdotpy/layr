# fs / vfs

**Invariant:** LayrFS FUSE/FSKit mounts enforce write policies, survive live daemon restart, and clean up safely on close/crash.

```text
[layr host (gen N)] ──restart──> [layr host (gen N+1)]
    open fds drain                  new mounts route here
```

## Tests

<!-- tests:begin -->
| Module | Test | Description |
|---|---|---|
| `daemon_lifecycle` | `land_respects_exact_write_policy` | land respects exact write policy |
| `daemon_lifecycle` | `live_restart_keeps_open_files_and_routes_new_mounts_to_the_successor` | live restart keeps open files and routes new mounts to the successor |
| `daemon_lifecycle` | `predecessor_recovers_after_successor_crash` | predecessor recovers after successor crash |
| `daemon_lifecycle` | `predecessor_recovers_after_successor_sigterm` | predecessor recovers after successor sigterm |
| `daemon_lifecycle` | `recover_registered_fuse_lines_after_stop_and_crash` | recover registered fuse lines after stop and crash |
| `daemon_lifecycle` | `restart_racing_predecessor_exit_preserves_both_generations` | restart racing predecessor exit preserves both generations |
| `daemon_lifecycle` | `restart_verifies_ownership_and_reports_the_running_version` | restart verifies ownership and reports the running version |
| `daemon_lifecycle` | `stop_refuses_stale_pid_and_exiting_host_preserves_a_replacement_record` | stop refuses stale pid and exiting host preserves a replacement record |
| `fskit_live` | `fskit_flushed_mapped_writes_reach_git_status_and_snap` | fskit flushed mapped writes reach git status and snap |
| `fskit_live` | `fskit_live_lines_list_everything_and_status_reads_only_dirty_files` | fskit live lines list everything and status reads only dirty files |
| `fskit_live` | `fskit_open_close_cost` | fskit open close cost |
| `fsmonitor_offline` | `a_host_without_writable_open_tracking_is_not_trusted` | A host that does not list files open for writing (an older extension) may miss a write |
| `fsmonitor_offline` | `offline_fsmonitor_token_makes_git_recheck_after_the_host_returns` | offline fsmonitor token makes git recheck after the host returns |
| `fuse_close` | `dead_host_force_close_detaches_enotconn_mount_and_core_guard_blocks_raw_delete` | dead host force close detaches enotconn mount and core guard blocks raw delete |
| `fuse_close` | `land_close_preserves_merge_success_on_close_failure_and_close_expect_tip_guards` | land close preserves merge success on close failure and close expect tip guards |
| `fuse_close` | `legacy_null_storage_id_fuse_line_reports_clear_error_and_retires_dirs_on_force` | legacy null storage id fuse line reports clear error and retires dirs on force |
| `live_fuse3` | `cli_live_host_fuse3_mount_checkpoint_fork_overlap_fsmonitor_and_run` | cli live host fuse3 mount checkpoint fork overlap fsmonitor and run |
| `live_fuse3` | `fuse_undo_keeps_untouched_baseline_across_restart` | fuse undo keeps untouched baseline across restart |
| `live_status` | `live_status_reads_written_paths::fuse` | live status reads written paths fuse |
| `real_ctime` | `backdated_header_on_fuse::fuse` | backdated header on fuse fuse |
| `real_ctime` | `backdated_rewrite_on_layrfs::fuse` | backdated rewrite on layrfs fuse |
| `real_ctime` | `foreign_fuse_is_untrusted::fuse` | foreign fuse is untrusted fuse |
<!-- tests:end -->

## Code

- `crates/layr-vfs-core/src/lib.rs`
- `crates/layr-cli/src/host_vfs.rs`
