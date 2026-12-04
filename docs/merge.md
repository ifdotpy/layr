# The merge engine

This page is part of the [Layr documentation](../README.md#documentation).

## Merge engine

Change lists of both sides come from `btrfs send --no-data` against the common base. A path
changed on one side takes that side (a reflink copy). Tree rules cover moves (inode level),
folder deletes against new files, links, executable bits, file/folder type changes, add/add,
rename/rename and delete/modify. Files changed on both sides use the driver from
`.gitattributes` or `.layrattributes`:

| driver            | behavior                                                                          |
| ----------------- | --------------------------------------------------------------------------------- |
| `text` (default)  | three-way line merge (`git merge-file`)                                           |
| `union`, `ours`, `theirs`, `binary` | as in git                                                       |
| `blocks`          | binary merge by byte ranges from the change lists: allowed when both sides kept the inode and size and the ranges do not overlap; `merge-verify=<name>` runs a check command |
| `<name>`          | `merge.driver.<name>` command with `%O %A %B %P`, run as the caller of the merge     |

### Conflicts and conflict markers

A merge into an unprotected line keeps conflicts in the new state: it holds the conflict markers and lists the conflicted paths.
A protected line refuses conflicted merge inputs and results, including overlays, even without configured checks. Recomputing a merge with `--no-ff`, `--squash` or a divergent target cannot hide an input state's unresolved conflicts.
The refusal leaves records, the head, the working folder and staging unchanged. Merge the target into the source line, resolve and save there, then merge the source again with `--expect <state>`.
This guarantee applies to merge commits: `CleanMerge` certifies their results. It does not change the explicit root and `protect --direct` exceptions for direct operations such as `pick` and `replay`. A failed queued merge may still record its `queue.result` failure bookkeeping; it does not record a merge state, move the target head or change its working folder or staging.
For an unprotected merge, `layr merge` prints each conflicted path and exits with 1. `layr status` shows each open path as `UU`.
A merge, `pick` or `invert` is refused while the head has open conflicts. Resolve the files and run `layr save -m <message>` first.
A new merge would keep the old markers as file content and would list no conflict.

`layr save -m` refuses a changed file that holds a full set of conflict markers (`<<<<<<< `, `>>>>>>> ` at line starts).
Add `--allow-conflict-markers` to save such a file, for example a document about conflicts.
Layers (overlays) are not checked.

### Derived files

Declare outputs in `.layrattributes` or `.gitattributes`:

```text
package-lock.json derive=npm
```

Set commands in the project config, outside the versioned tree:

```sh
layr config derive.command.npm 'npm install --package-lock-only'
layr config derive.inputs.npm 'package.json packages/*/package.json'
```

- Derive runs when a merge makes a new tree, including pick and replay.
- A fast-forward keeps the exact target state, including its derived files.
- A changed input or output on either side starts the rule.
- Inputs use whitespace-separated path patterns with Git ignore syntax.
- Derived outputs bypass the file merge. Literal output paths may be absent before the merge.
- Rules run by name in a stable order. Dependencies run first when their outputs match another rule's inputs.
- Dependency cycles become conflicts. A failed command keeps the ours output and adds a conflict to the state.
- Commands run as the caller in a private copy with a clean environment, as command drivers do.
- Only declared regular output files return to the result. Commands cannot return symbolic links.
- Commands have the caller's network access. Layr does not isolate the network or manage registry caches.
- Pin tool and dependency versions. Use commands that produce the same output from the same inputs.
- Layr does not run commands twice to check determinism.

### Batch lines and hard reset

```sh
layr line new trial head --count 10 --json
layr --project app --line trial-1 reset --hard main
```

The `line new` command creates `trial-1` through `trial-10` after validation of all names.
Each line has one ordinary `line.create` record. Existing log readers need no format change.
If a later line fails, completed lines stay valid. The error names those lines.
The command removes incomplete line folders and temporary snapshots.

On btrfs, batch creation submits standard snapshots with at most eight workers.
The kernel can share transaction commits between concurrent requests.
The supported ioctl API does not guarantee one transaction for all snapshots.

Measured on 2026-10-22 UTC in OrbStack `layr-dev`, Linux `7.2.9-orbstack-00391-g2b298d05fbd4`.
The debug binary runs as root without the service on a fresh btrfs loop filesystem with 100 source files.
The table shows medians of three trials. The order alternates between batch and single commands.

| Lines | Separate `line new` commands | One `line new --count` command | Less time |
| ---: | ---: | ---: | ---: |
| 10 | 1.585 s | 1.192 s | 24.8% |
| 100 | 19.324 s | 6.572 s | 66.0% |

The result supports retaining eight concurrent snapshot workers.
These times include command startup and database writes. They do not isolate the transaction cost.
Individual trials vary. The result does not establish a constant time for any batch size.
Run `sudo env LAYR=$PWD/target/debug/layr bash benchmarks/branch-batch.sh` to repeat the test.
See the [raw trials](../benchmarks/results/cloud-branch-batch.jsonl).

Hard reset can replace an idle btrfs line with a snapshot of the target state.
The copy path preserves local files, caches, overlays, and active process references when a swap is unsafe.
A call from inside the line also uses the copy path to preserve the caller's current directory.
The snapshot path keeps the existing `.git` subvolume. An ordinary `.git` directory uses the copy path.

### Conflict radar

`layr status` lists path overlaps with other live lines of the same project.
`layr status --json` returns an `overlaps` array with `path`, `line`, `owner`, and `changed_at`.
`changed_at` uses Unix milliseconds from the other file, or its state for a deletion.

Use `layr status --no-overlaps` to skip radar entirely when only this line's status is needed.
The long output omits the overlap section; JSON omits the `overlaps` field without comparing other lines.

Our side of the radar is the paths that `status` found changed from the head (staged, unstaged and
untracked). The radar compares only them with the head: the rest of the folder equals the head, so a
status after an edit reads no other file. The compares of the other lines are saved per state pair and
cost only once.

The radar compares fewer lines in these cases:

- A line with no work of its own (a clean folder, and a head that is a state of `main`) shows no overlaps.
  Its overlaps would be the changes of `main` against the other lines.
- A line with no state (named or automatic) in the last `status.overlap_days` days is left out.
  The default is 30. `0` compares every line. An old line has an old merge base, and its compare costs the most.
- `layr config status.overlaps false` turns the radar off for the project, as `--no-overlaps` does for one call.

`layr status --no-ignored` omits the `ignored` JSON field and suppresses ignored paths in text
output, including when `--ignored` is also given. Ignore rules still classify paths during the
shared status scan, so ignored files do not become untracked. This switch skips output collection
and serialization, not that scan. Both switches can be combined, including with `--json`,
short or porcelain output, and path filters. Without them, the existing output is unchanged.

Radar compares paths against each pair's common base with the existing change lists.
Each readable overlay uses its own common base.
This line uses its current content. Other lines use their newest saved state, or their head when newer.
Unsaved changes in other lines appear after `layr save`.
Project read access and overlay reader rules apply. Unreadable private paths stay hidden.
Short and porcelain status output keeps its existing format.
Radar writes no permanent records. A later event API can expose these results.
Its caches under `meta/overlap-compares` and `meta/overlap-live` hold saved compares. The live
compare of a line is reused while the working folder scan is the same. `layr gc` removes stale entries.


### A titled queue entry

`layr queue add <line> -m "<type>(<scope>): <subject>"` gives the entry a Conventional Commit title
(the types of the PR title rule: feat, fix, perf, revert, docs, test, refactor, build, ci, chore,
style). Another title is refused at `queue add`. The queue merges a titled entry as one state on the
target (a squash), with the title as its message and `Layr-Change: <change id>` as a trailer, so
`layr release prepare` sees one titled state per entry. An entry without `-m` merges as before.

`layr queue add --no-run-queue` adds the entry without starting the configured
queue in that command. A separate configured daemon can still run the queue.
Start a worker's daemon with `--manual-queue` to disable its automatic request
and queue passes. The worker can still apply requests and run the queue explicitly.

`layr queue add topic --into main --expect-head <state>` pins the target head as well as the
source. The runner enforces the saved head under the target line lock, including after checks.
If it differs, the entry becomes `failed` and names the expected and observed heads. This is
useful when landing a replayed stack whose delta was prepared for one exact target tree.
Entries without this option keep the existing behavior (see [the queue](review.md#ref-protection-and-the-merge-queue)).

After each merge the queue tries the pending entries into the same line against the new head (a
merge in a temporary folder, no state and no merge commands). An entry that would conflict fails at
once with `queued merge has conflicts: <paths>` and is part of the `queue run` result, so its author
can merge the target into the line while the queue goes on. Before, such an entry failed only when
the queue reached it: 15 of 17 conflicts in three days came 17 to 388 minutes after `queue add`. An
entry whose merge needs a merge command (a driver or a verify command) stays pending until its turn.

### Merge train

A merge train checks several queue entries at once. The merge job of Layr Cloud (infra/aws/ci_job.py
`merge_train`, project setting `merge.train`) stacks the squashes of the first approved, titled
entries on the target's head, one state for each entry, in queue order. Each squash has the entry's
squash message and one more trailer, `Layr-Queued-State: <the entry's state>`. The job queues the
top state as one untitled entry. The runners check only that state, and its checked run moves the
target over every squash at once.

The run of each entry of the train then finds its squash: one of the newest 64 first-parent states of
the target has its squash message and names exactly its queued state. The entry is merged already,
so its run only marks it done, with no candidate and no second set of checks (`squash_landed` in
src/cmd/mergecmd.rs). A later version of the same change names another state, so it merges as usual.
The target's history passed its protection, so a squash there needs no new check.

### Queue probe limits

```sh
layr config queue.probes true
layr queue add topic --into main
layr queue run --into main
layr queue list --into main
```

The queue runs each probe on the target head and the exact merge result before the target moves.
Commands use the existing `try` sandbox. Equal arguments and exact states reuse stored results.
A probe can set `fail_over` in `layr.toml`, for example `fail_over = 0.30` for 30 % growth.
Any metric or output file size above that relative limit fails the entry and leaves the target unchanged.
Without a limit, probe errors never fail the entry.
The queue stores command, sandbox, and output errors for `queue list` and Behavior.
With a limit, these errors fail the entry and name the probe.
Queue records store the outcome and comparison. `queue list` and the change's Behavior section read those results.
Ordinary merges do not run probes. See [probes and behavior differences](review.md#probes-and-behavior-differences).
