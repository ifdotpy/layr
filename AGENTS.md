# Agent rules for layr

- Do not create Git worktrees for this repository. Create a line with `layr line new <task> main`.
  Save changes with `layr add <files>` and `layr save -m`. Publish with `layr push cloud`.
  Review and queue changes in Layr Cloud. GitHub is a mirror, not the merge target.
  Do not publish unrelated records from shared sessions. In Studio, use the Layr workspace mode.
- Never run layr tests as root, and never in OrbStack or another VM that shares the host home
  folder. Integration test stores live under `$TMPDIR` with their own `LAYR_HOME`.
- For tests and build-cache adapters, follow the directory-hierarchy SSOT documented in
  `crates/layr-cli/tests/it/README.md` and `SUPPORTED_ADAPTERS.md` (run with `cargo nextest`
  and verify `bash tools/checks/v2-guards.sh`).
- Write everything in this repository in English.
- Changes merge by squash. Give each change a Conventional Commit title:
  `<type>(<scope>): <Summary>`, with a type from `feat`, `fix`, `perf`, `revert`, `docs`, `test`,
  `refactor`, `build`, `ci`, `chore` or `style`, and `!` after the scope for a breaking change.
  The title becomes the commit on main; release-please writes CHANGELOG.md and the release notes
  from these commits. CI checks the title.
