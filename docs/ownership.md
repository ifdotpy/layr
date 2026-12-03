# Storage ownership

This page is part of the [Layr documentation](../README.md#documentation).

Status: implemented. Accepted 2026-11-01; the owners table came first (#115, shadow mode), and
freeing is the default behavior since 2026-11-02. There is no flag and no mode: the old
retention plan is gone.

## Why

Today layr frees disk space like a tracing garbage collector: states pile up, and `layr gc`
walks the whole project to decide what can go. Space grows between runs, a run takes 15 to 60
minutes on the Studio store, and time rules (`undo.days`, `retention.hours`) act only when gc
runs.

The goal is the Rust model: every state has explicit owners, and a state is freed in the
operation that drops its last owner. No walk decides what lives; `gc` only checks and repairs.

## Words

- **Owner**: a fact in the project database that keeps a state. Each owner is one row in the
  table `owners(state, kind, holder)`.
- **Live**: a state with at least one owner. **Dead**: a state with none.
- **Release**: removing an owner row. A release that leaves a state dead frees it.
- **Free**: mark the state dead in the database and move its storage to the trash. The trash is
  emptied in the background (`layr __empty-trash`), as today.

## Owners

| kind | holder | owns | added | released |
|---|---|---|---|---|
| `head` | line id + machine | the line head on that machine | line create, head move | head move, line delete |
| `parent` | child state id | each parent of a live state | the child becomes live | the child is freed |
| `derived` | derived state id | its `derived_from` state | as `parent` | as `parent` |
| `conflict` | state id | `base`, `ours`, `theirs` of each open conflict | the state is made | the state is freed |
| `ref` | ref name | the target | `ref set` | `ref set` to another target, `ref delete`, expiry |
| `tag` | tag name | the target | `tag` | tag delete |
| `remote-ref` | remote ref name | the imported state | fetch | fetch moves it, remote ref delete |
| `export` | remote + branch | the newest exported state of that branch | push | the next push of that branch |
| `park` | line id | a park entry of an older layr (a parked line is kept by its `head`) | `park` of an older layr | the first `park` command makes it a parked line |
| `auto` | line id | its newest `retention.auto` automatic states (default 10) | a new automatic state | the ring overflows, line delete |
| `undo` | line id | the states that its newest `undo.ops` records name (default 20): before and after heads, working states, states made by the record | a record of the line | the ring overflows |
| `deleted` | project | the final state and staged state of the newest `undo.deleted` deleted lines (default 5) | line delete | the ring overflows (with the `undo` owner of the delete record), `undo` of the delete |
| `overlay` | overlay name + line | a project state that a cache overlay head or record names | overlay save | overlay head moves, overlay line delete |
| `store` | store remote name | a state that a successful push to a store remote sent | push | never while eviction is off (the store keeps every state it receives) |
| `pin` | `<pid>:<process start>` | a state that a command reads outside the store lock (a check or `try` copy) | pin start (only when the state has another owner) | pin end; a dead process is released by the next free step and by `gc --repair` |
| `keep` | line id + `/` + name | the state of `layr save --keep <name>` on this machine | `save --keep` (a new state for the name replaces the old one) | `keep drop`, line delete |
| `queue` | queue entry id | the state of a pending queue entry | `queue add` | the entry is done, failed or removed |

Rules:

1. Owners are counts, never times. The time rules `undo.days` and `retention.hours` are removed;
   `undo.ops`, `undo.deleted` and `retention.auto` replace them. A ring is a queue: adding entry
   N+1 releases entry 1 in the same transaction.
2. `ref` expiry is the only time rule left. An expired ref is released by the next command that
   reads or writes refs, and by `gc --repair`.
3. A newest automatic state of each live line always has an `auto` owner (ring size at least 1).
4. A deleted line keeps no `undo` owner of its earlier operations. The `undo` owner of its delete
   record lives exactly as long as the matching `deleted` owner `{ord}|{line}`: when the ring drops
   the line, both go, and the final state is freed when no other owner holds it. A ring change
   (`resync_rings`), the replay (`layr reindex`, the first open of a database) and a line delete apply
   the same rule (`owners::undo_allowed`). `undo` of the delete works while both owners exist.
5. Pins are owners that no record makes (`owners::LOCAL_OWNERS`): the owners check does not
   compare them, and `gc --repair` keeps the pins of live processes. Keeps come from no record
   either, but from the `keeps` table, which no rebuild drops: every replay (`layr reindex`, a
   schema upgrade, the replay of `layr gc`) gives them their owners again (`restore_keeps`), so
   the check compares them like any owner. A keep never replicates and `layr undo` never reverses
   it: a tool's checkpoints (an agent's turn states) stay on the machine that made them, past the
   `retention.auto` ring.

## When a state is freed

A record that removes the last owner of a state marks the state dead in the same SQLite
transaction that applies the record (`Db::derive`, `owners.rs`): `states.present=0`,
`states.deleted=1`, and a row in `free_queue(state)`. Freeing a state releases its `parent`,
`derived` and `conflict` owners, so a chain that nothing else holds is marked in the same
transaction (a queue, no recursion).

The free step (`free.rs`) runs at the end of every command that opened a project. It takes the
project lock for its check and its move (re-read the queue, skip a state that is owned again, move
the rest to the trash); only the trash emptying runs after the lock. A state that a command names
again before the check is kept (tests/t109-free-recheck.sh). It moves the
storage of each queued state that still has no owner to the trash (`Project::delete_states`),
after the COMMIT and after the store lock is released, then empties the trash in the background.
A crash between the commit and the move leaves the state in `free_queue`. The next command, or
`gc --repair`, finishes it. Moving a state to the trash twice is harmless. `LAYR_TEST_EXIT_AFTER_COMMIT`
(tests only) exits at this point to test the crash case.

A replay (a rebuild of the derived tables, and the owners of `gc` check) runs with freeing off
(`owners::fill_only`). The replay only fills owners.

Automatic and final-deletion saves capture, compare, recover missing local Git inputs, encode
objects and prepare cache parts under the line lock, outside the project lock. Publication validates
the inputs and renames prepared storage. Backend registry contention and stale inputs defer
publication; foreground callers prepare again outside the lock (at most three attempts), and a
periodic skip leaves its check timestamp unchanged. Foreground automatic saves, including saves
before restore, reset, merge and undo, retain an O(source entries) metadata fence under the project
lock. Preparation scans before and after capture; publication scans once more. These scans read
identities, permissions, timestamps and backend storage-root markers, never file content or hashes.
Like source snapshots, ordinary fences stop at nested storage roots: a separately managed cache
contributes its identity and permissions, not its files or changing directory timestamps. Cache
boundary queries are fallible: absent APFS markers mean ordinary source directories; marker
permission, I/O and corruption errors stop the save. OverlayFS reads its registry once per scan
and uses in-memory path lookups. As with OverlayFS snapshots, a registered cache path remains a
boundary after replacement by a plain folder; unregistered siblings remain source content. Cache
writers therefore do not invalidate an otherwise stable source capture or add their files to the
publication scan. Final deletion keeps its full-tree O(entries) fence, including cache contents,
because it removes the working folder. Writers outside the line-lock protocol can still write after
either fence. Disappearance and file-type races consume the same three-attempt budget; permission
and I/O errors propagate. If an automatic save's last copy cannot settle, the third attempt
publishes that capture marked as taken while processes ran, without the content fence. The
remaining publication checks still apply; final deletion always requires its full fence. The
unsettled-copy warning appears once across the attempts. All automatic-save callers use this
prepare/publish protocol.

General crash recovery is another exception: acquiring a project lock on APFS can replay a dead pending commit,
including storage resealing or deletion. The prepare/publish bound applies to a recovered project,
not to that existing crash-recovery path.

An APFS final save prepares a complete tree before publication, including an exact companion view
when an unchanged final retains a thin state's ID. The `deleted` ring keeps that state. A background
process (`layr __keyframe <store> <project> <state> final`) waits `thin.view_seconds`, retires an
existing layer and runs the free step; it defers if the complete view is missing and never constructs
one under the project lock. `gc --repair` still completes legacy thin final states from older saves.

## Storage that a live state needs

On APFS a thin state is a layer over a base state (`src/thin.rs`). A command that moves a line head
to a thin state whose chain is longer than `thin.chain` (32) starts `layr __keyframe` in the
background: it gives that head a complete tree under the project lock and runs the free step, so no
chain grows without end and the bases below can go. The walk is at most `thin.chain` steps for each
moved head; nothing walks the project. A command that opened the layers of that head before reads them
without the lock, so the layer stays `thin.view_seconds` (60 s, as a view in use) after the complete
tree is made, and only then goes.

A view is a complete copy of a thin state that a read made (`thin::complete_tree`). When a command
makes a new view, only the newest `thin.views` (16) stay; the others go to the trash, and the next
read makes them again. A view in use stays: one of a pinned state, or one used in the last
`thin.view_seconds` (60). A dead state whose storage is
the base of a live state's layer keeps its storage until no live layer uses it. The free step
asks the layers on disk (`thin::delete_states`), so a dead base stays queued and goes when its last
dependent layer goes, or when a keyframe (the existing upkeep, `layr gc --repair`) re-bases that
layer. The `bases(state, base)` table records each layer's base. btrfs and OverlayFS states have
no layer bases; the table stays empty there.

## States that a store remote holds

A state that a store remote received (a successful push to a store remote) has a `store` owner.
While eviction is off (`gc.evict`, the default) the owner is strong: the state stays with its
history. With `gc.evict on`, `gc --repair` evicts a state whose only owners are the weak kinds
(`parent`, `derived`, `conflict`, `ref`, `tag`, `remote-ref`, `export`, `store`): the tree goes, the
record stays, and a read fetches it back. Git is never a source.

A copy counts while a store remote of the project names the same store (the same URL, under any
remote name) and this machine has read that store: with its own key, an access epoch of the
gateway, or as a keyless (Private or Public) store. On APFS a state to evict is often the base of a
thin layer that stays (a line head, an `undo` state): `gc --repair` gives each such layer a complete
tree, at most 64 per run, and then the base goes.

A cache state of a cache overlay is evicted by other rules, because a cache is the content of an
overlay and its `head` and `undo` owners (the recent caches of an overlay line) are no reason to keep
a copy on every machine. With `gc.evict on`, `gc --repair` evicts a cache state when a successful
push record of the overlay, of this machine or of the machine that made the state, names it with
the URL, the store recipient and the key epoch that a store remote of the project publishes now (and this
machine has read that store), no key change waits, the records keep it, and the store format can
restore its tree. It keeps the overlay's empty first state, the newest cache of each line whose
working folder is on this machine, and a state with a `pin`, `park`, `keep`, `auto` or `deleted`
owner. The record and the owners stay; a read fetches the tree back (docs/cache-overlays.md,
"Eviction").

## States imported from Git

An imported commit is a state record without a tree. The `import` record holds the exact Git
objects of the commit, and the state keeps the mapped parents. Git is the source of imported
states: the bare Git repository of the project (`<project>/git`) holds the objects of their
commits and blobs. A read never writes Git.

Reads that need only changes or some files take them from Git and build no tree
(`gitbridge::sparse_pair`, `gitbridge::entry`, `gitbridge::regular_files`):

- `log -p`, `log <path>`, `show <rev>` and `diff` between two imported states (or an imported
  state and its parent). Both sides hold only the paths that differ, filled from git objects, so
  the usual comparison runs on them.
- `show <rev>:<path>`, `blame` and `grep <pattern> <rev>` read the entry, the file or the blobs
  from git. `grep` writes only the ignore files of the commit to a temporary folder.

Commands that need a full tree on disk build it (`Repo::check_state` calls `gitbridge::build_tree`):
`line new`, `try`, `bisect run`, `restore --source` and `reset --hard` to an imported state, and
anything else that opens the tree. The build takes the nearest imported ancestor with a tree on
disk (breadth first, first parent first). The tree is that base plus the changed paths: a thin
layer over the base on APFS, a snapshot of the base with the changed paths elsewhere. Without a
base it is the full tree of the commit. The built state is present; the normal rules apply to it.

- `init --from` and `init --git` build the tree of the commit that the new line starts at.
- `layr git fetch` writes records only. Its commits have no tree.
- Git objects come from the local Git store. A store remote keeps them as Git packs
  (`docs/remote-format.md`, "Git packs"): a push sends the objects of the commits the remote lacks,
  and a fetch or clone installs them. A machine with no Git objects and no pack cannot build an
  imported state. Its record stays, and the read names the missing Git pack.
- When the local Git store is damaged, it is moved aside. The project's git remotes and the
  store remotes that hold packs give the objects back, and then the commits are exported again.
- A copy on a store remote with a tree is the fallback when git cannot give the objects.

Owners and freeing:

- Tree owners keep the tree: `head`, `auto`, `undo`, `deleted`, `park`, `overlay`, `pin`, `keep`, `queue`, and
  `conflict` (a conflict needs the trees of its base, ours and theirs). The base of a present
  thin layer keeps its tree too.
- Record owners keep only the record: `parent`, `derived`, `ref`, `tag`, `remote-ref` and
  `export`. Such a state can lose its tree and is built again on the next command that needs it.
- The operation that drops the last tree owner of an imported state frees its tree: the owners
  code queues the state, and the free step at the end of the command moves the tree to the trash
  when git can build it again (`gitbridge::buildable_states`). The record stays. A base of a
  present thin layer stays queued until its layers go. On APFS the states of a line's history are
  thin layers, so an imported state there usually stays as their base.
- The newest `import.trees` (16) trees that git built stay without a tree owner, so a second `try`
  or `bisect` of the same commit reads its tree (`meta/built/<state>`). A new build frees the
  oldest beyond that count that no tree owner keeps and no layer uses as its base.

Costs: a build reads the changed Git trees and writes the changed files. A read from git keeps one
object reader (`cat-file --batch`) for the command and walks the trees of each commit itself, so the
history of a range costs one process, not one per commit. `log` and `show` hold the changed files of
both sides in memory. `diff` between two imported states writes the changed files of both sides to a
temporary folder, which it removes after the diff.

Renames: a read from git shows a moved file as a deletion and an addition, as a built tree does. Git
would show a rename.

## Records from other machines

Peer sync and store fetch import records from other machines. They go through the same
`Db::derive`, so they add and release owners the same way. A record from another machine never
frees a state that a local owner holds: owners are per state, not per machine.

## Pins

A command that reads a saved state while the store lock may be free pins it: a row `pin` with holder
`<pid>:<process start>`, one row per state for the whole process. Guards in the process count their
references to each state, and only the release of the last one removes the row, so dropping a nested
guard keeps the outer reader pinned. `free::pin` takes the pins of a set of states (`Repo::pin`), and
`Repo::hold` keeps them until the command ends (`free::finish`). A pin counts only for a state that
has another owner. A state that no owner names, or that a free step already queued, is refused:
the reader fails with "state X was freed: no line, ref, tag or undo record keeps it", and it never
reads the content of a freed state. A pinned state that loses its other owners stays until the pin
ends; the end of the command marks it dead, and the free step of that command frees it. Pins of dead
processes are released by the next free step and by `gc --repair`. A pinned state also keeps its
ancestors, because its parent rows stay.

A database rebuild preserves process pins and tree removal reservations in the same transaction.
Signed records cannot recreate these local rows.

`gc` removes the trees of some states whose records stay: states with a copy on a store remote
(eviction) and imported states that git builds again. It reserves each tree first: a row `drop`
with its holder, written in one transaction with the check for pins. A pinned state is not reserved.
A pin of a reserved state is refused ("layr gc is removing the tree of state X from this machine;
read it again"). The release marks the state absent and drops the row in one transaction; a reader
after it gets the state back from its remote or from git. A reservation of a dead process is
finished by the next `gc`. The owners check does not compare `drop` rows.

A reader of an UNOWNED state (an old leftover) is not pinned, by design: pinning it would count as an
owner and keep it. Only an explicit `gc --repair` racing such a read can remove it.

Covered (each call site pins its states for the whole command):
- save and every write command (`prepare_save`: the head and the save base), save with caches;
- merge (the source), merge queue entries (the source and the expected head), pick and revert (the
  picked states), replay (the head, the upstream and the onto state), undo (every state the record
  names);
- `line new` (the start state and the source head, with its caches);
- status and the other overlap compares (`overlaps`: every compared head, read before the pins);
- diff, show and log (the revisions they name and the line head);
- `try` and checks (the state under test).

Test: tests/t100-pin-reads.sh. The test hook `LAYR_TEST_SAVE_PIN_BARRIER=<dir>` (test only) holds
a reader after its pins are taken until `<dir>/release` exists, so a second process can drop the
last owner of a state that the reader holds.

## Temporary objects

`gc --repair` checks `meta/scan` and `meta/work` in the parent project and its local, visible
overlays. It removes a copy only when the process ID in its name identifies a process that
has exited. `gc --repair -n` lists these paths without removing them. A live process keeps
its copies, even when their copied modification times are old.

New APFS temporary copies use `.apfs-<uuid>.<pid>`. Older names without a process ID stay
in place and produce a `creator unknown` message. Their age does not prove that they are
unused. This repair does not yet provide the complete temporary-object registry described
below.

A crash must not leave space that nothing owns. Every temporary path that layr makes on the
store's disk has an owner too: the process that made it. Before a command creates a temporary
path it adds a row `temps(path, pid, start, kind)` (one SQLite statement, outside the store lock
is fine); when the path is renamed into place or removed, the row goes. `gc --repair` and the
start of every command remove the paths of rows whose process is gone (pid not alive, or a
different process start time).

This covers, by kind:

| kind | paths |
|---|---|
| `copy` | `.apfs-<uuid>` beside a destination, `meta/work/*`, `meta/scan/*`, prepared saves |
| `receive` | `states/.receive-<uuid>` and its stream spool |
| `snapshot` | a state or cache snapshot made before its record: it becomes owned by the record in the transaction that commits it; a crash before the commit leaves a dead temp row |
| `line` | a line folder published before its `line.create` record, a line folder and stage after its `line.delete` record (the delete moves them to the trash as a temp, then finishes) |
| `try` | `lines/.try-*` (`--keep` turns the row into a normal owner) |
| `file` | `.<name>.tmp-*` of `atomic_write` and `cache_write`, OCI layer archives, `.layr-dedup-*` |
| `remote` | `.put-*` of a `file://` store remote (the remote has its own `temps` file next to its objects) |
| `git` | temporary git index and fetch folders: they move from `$TMPDIR` to `meta/tmp/git` |

Rules: no temporary path is created outside a folder that `gc --repair` walks; a failure path
removes its temporary object at once (a guard), and the `temps` row is only for crashes.

Disk caches outside the project database (the mount cache of `layr mount`, `meta/oci/blobs`)
count their partial files (`.part-*`) in their size budget and remove partial files older than
one hour at open.

## Derived data of a state

Some data exists only because a state exists. It has the state as its owner and goes when the
state is freed:

- the git index `git/layr-index/<state>` and the internal git ref `refs/layr/states/<state>`;
  after a free, layr runs `git gc --prune=now` in the background when more than 1 GiB of loose
  or unreferenced objects collected (`git count-objects`);
- OCI derived refs: a `ref` owner with an expiry (`oci.retention`, default 30 days), not `None`.
  A ref with an expiry (`ref set --ttl`, OCI) ends at the first command after its time: the free
  step at the end of that command writes its `ref.expire` record and frees what only it kept.
  Before, only `gc --repair` expired refs.

The operation that makes such data dead removes it, at the end of the command (`free.rs`): a line
delete removes the saved status and live compare of the line and its overlay bases, and a head
that moves away from a state removes that state's git index unless a line head still names it or
it has a Git commit. Only the named items are looked at.

Quarantine data (`git-damaged-*`) is never freed automatically: it can hold the only copy. `layr gc`
lists it with its size and age, and `layr gc --drop-quarantine <path>` removes one after the owner
looked at it.

Cache swap leftovers (`<cache>.layr-old-<id>`, `<cache>.layr-new-<id>`) are cache data, not quarantine.
`layr gc` lists them with their size; `layr gc --repair` moves them to the trash unless a process can
write into them (its working directory, a file open for writing, a shared writable map) or their swap
is not finished. A process that only reads keeps its open files.

## Trash

The background emptier (`layr __empty-trash`) stops when a full pass deletes nothing, and writes
the paths it could not delete with the error to `trash.errors`; `layr gc` and `layr du --store`
show them.

## gc

`layr gc` is a check. It recomputes the owners from the records, compares them with the table
(pins excluded) and lists the present states that no owner names (leaks). It prints one line with
the leaks and their bytes, and exits 1 when anything differs.

No daemon runs `gc --repair`. `layr daemon` writes a daily report to its log, `layr garbage report
(<project>): ...`, for each project where the check or `fsck --caches` finds something. A report names a
gap in an operation that should have freed the data.

`layr gc --repair` makes the table equal to the replay (pins of live processes kept, pins of dead
ones released), marks the leaked states dead, releases expired refs, removes the old cache
snapshots of states, runs the existing cache and overlay upkeep, runs the free step, and empties
the trash. The replay and the overlay pass (cache overlay lines of deleted lines, states beyond
`history`) are read before the store lock. Under the lock they are used when no record came in
since (the count and the newest row of `records` are the same), and only their difference is
written; else they are read again under the lock. An overlay whose own records changed is read
again under its lock. `layr gc -n --repair` only prints what it would free. `gc --dedup` is unchanged. `layr fsck` runs the same check, and
`fsck --repair` rebuilds the table.

The imported-state free step (section "States imported from Git") is in `gc --repair` before
PR #135. It uses the owners table in shadow mode and does not depend on #135.

The check also reports stale `undo` owners: owners of a deleted line whose delete record is outside
the `deleted` ring (a store written before rule 4, or a leftover). It prints their count and the bytes
of the states that the repair frees. `layr gc -n --repair` lists the states the repair would free.

## Configuration

| key | default | unit | meaning |
|---|---|---|---|
| `retention.auto` | 10 | states per line | automatic states a line keeps |
| `undo.ops` | 20 | records per line | operations of a line that `layr undo` can reverse |
| `undo.deleted` | 5 | lines per project | deleted lines that `layr undo` can bring back |

`undo.days` and `retention.hours` are removed. Ring sizes are counts. The first open of an old database does not free anything:
the replay fills the owners, and `layr gc` reports the states that no owner names.

## Upgrade

- A database that already has the owners table (since #115) keeps working as it is. Freeing starts
  with the next operation that drops an owner.
- A database from before #115 is rebuilt from the records with freeing off (`owners::fill_only`).
  States that the replay leaves unowned stay on disk.
- `layr gc` prints how many states and bytes `layr gc --repair` would free. The first repair
  frees them. No command frees them all at open.

## Tests

- tests/t100-pin-reads.sh: a merge source, a save base and an overlap compare stay on disk while
  their reader runs, and go after it.
- tests/t99-ownership-free.sh: line delete frees its states (on APFS the states under the thin final
  state go with its complete tree; the test makes it with `gc --repair`), the `undo.deleted`
  ring, the auto ring, `undo.ops`, the crash between commit and move, a pinned read, the time keys,
  `gc` check and repair.
- tests/apfs-ownership-bases.sh (APFS only): a dead base of a live thin layer keeps its storage and
  goes with the layer.
- tests/t92-owners-shadow.sh: the owners table equals the replay after each step.
- tests/t120-deleted-line-owners.sh: a deleted line's final state is freed when the `undo.deleted` ring
  drops it; a ring change gives a deleted line no earlier undo; undo inside the ring works; gc reports
  and repairs the stale undo owners of a store made before the rule.
