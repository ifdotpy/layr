# surface / cli

**Invariant:** CLI surface preserves legacy aliases, handles broken pipes (`SIGPIPE`) cleanly, and protects cutover invariants.

```text
[argv] ──normalize──> [clap Cmd] ──> [text / strict JSON / clean SIGPIPE exit]
```

## Tests

<!-- tests:begin -->
| Module | Test | Description |
|---|---|---|
| `closed_stdout` | `closed_stdout_is_normal_for_text_and_json` | closed stdout is normal for text and json |
| `cutover_regressions` | `cli_regression_attar_164_cutover_defects` | cli regression attar 164 cutover defects |
| `guided_errors` | `attach_onto_an_existing_checkout_points_to_the_git_import` | `--attach` onto a folder with files names `layr new --from-git`, which imports an existing checkout. |
| `guided_errors` | `fork_refuses_list_words_and_options_without_a_name` | `layr fork ls` and `layr line new ls` point to `layr ls`. Fork options without a name or next to `--list` are refused instead of ignored. None creates a line. |
| `guided_errors` | `help_accepts_legacy_aliases` | `layr help <alias>` and `<group> help <alias>` show the help of the command that the alias runs. |
| `guided_errors` | `no_project_error_names_projects_and_version_needs_none` | Outside every project the error names the projects of the home, and `layr sys version` answers without one, with a link to its release notes. |
| `guided_errors` | `run_work_needs_a_line` | `layr run --work` and `--compare REV` outside a line refuse instead of running the files of `main`; `-l` names the line, in the foreground and with `--bg`, and must exist. |
| `json_contracts` | `canonical_dirty_private_and_overlap_status_json_match_insta_contracts` | Dirty `status --json` (added, modified, deleted, ignored, private layer) and `status <path> --json` |
| `json_contracts` | `canonical_fork_snap_diff_merge_and_close_json_match_insta_contracts` | `fork --json`, `line list --json`, `snap --json`, `diff --json`, `merge --json`, and `close --json` |
| `json_contracts` | `canonical_status_and_log_json_match_insta_contracts` | Canonical `layr status --json` and `layr log --json` shapes remain backward-compatible. |
| `testkit_contracts` | `clean_status_strict_json_contract::apfs` | clean status strict json contract apfs |
| `testkit_contracts` | `clean_status_strict_json_contract::btrfs` | clean status strict json contract btrfs |
| `testkit_contracts` | `clean_status_strict_json_contract::fuse` | clean status strict json contract fuse |
| `testkit_contracts` | `clean_status_strict_json_contract::overlayfs` | clean status strict json contract overlayfs |
| `testkit_contracts` | `clean_status_strict_json_contract::plain` | clean status strict json contract plain |
| `unified_aliases` | `e2e_v23_unified_cli_surface_and_legacy_aliases` | e2e v23 unified cli surface and legacy aliases |
| `unified_aliases` | `json_flag_never_emits_non_json_across_cli_surface` | json flag never emits non json across cli surface |
| `unified_aliases` | `ls_lines_aliases_and_snap_prints_line_name` | ls lines aliases and snap prints line name |
| `unified_aliases` | `stress_remediation_cli_contracts` | stress remediation cli contracts |
<!-- tests:end -->

## Code

- `crates/layr-cli/src/main.rs`
- `crates/layr-cli/src/cmd_surface.rs`
