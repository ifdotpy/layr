# Agent rules for layr

- Work in a Layr line, not a Git worktree. From the `main` line:
  1. `layr fork <task> --from main`, then work in the folder it prints.
  2. Commit with `layr snap -m "<title>"`. Layr tracks edits itself; there is no add step.
  3. Before you open a pull request: `layr pull origin --fetch-only`, then
     `layr git rebase origin/main`.
  4. Publish with `layr push origin --branch <task>`, then open a pull request against `main`
     with `gh pr create`. GitHub is where changes are reviewed and merged.
  5. After the merge: `layr pull origin` in the `main` line, then `layr close <task>`.
- Never run layr tests as root, and never in OrbStack or another VM that shares the host home
  folder. Integration test stores live under `$TMPDIR` with their own `LAYR_HOME`. Use a
  scratch `LAYR_HOME` for manual experiments too.
- For tests and build-cache adapters, follow the directory-hierarchy SSOT documented in
  `crates/layr-cli/tests/it/README.md` and `SUPPORTED_ADAPTERS.md` (run with `cargo nextest`
  and verify `bash tools/checks/v2-guards.sh`).
- To wait for a background run, use `layr run --id ID --timeout SECS` (exit 124 on timeout, then
  repeat). Do not poll `layr` with `sleep` loops. See "Background runs" in `docs/workspace.md`.
- Write everything in this repository in English.
- Pull requests merge by squash. Give each pull request a Conventional Commit title:
  `<type>(<scope>): <Summary>`, with a type from `feat`, `fix`, `perf`, `revert`, `docs`, `test`,
  `refactor`, `build`, `ci`, `chore` or `style`, and `!` after the scope for a breaking change.
  The PR title becomes the commit on main; release-please writes CHANGELOG.md and the release
  notes from these commits. CI checks the title.
