# Cache overlays and remotes per layer

## Build location

Portable output can be shared between build locations. A new line, merge, check copy or
restoration can take a compatible cache, and its adapter relocates paths that name the old place
(section 19).
Each cache records where its output was built: live cache folders carry `.layr-cache-location`
metadata, and saved states record it in `cache_key_parts`. Temporary preparation folders are not
build locations: Linux checks record `/work`, while macOS checks record their actual private copy path.

A folder whose output must stay at the place where it was built opts out:

```text
# .layrattributes (the folder must also be ignored)
target regenerable cache-location-bound
```

Or use the project setting `layr config cache.location-bound '["target"]'`. The list contains folder
paths, just like `regenerable`. A location-bound cache is used only at its own location: the destination
of a new line, a move or a merge from another place starts cold, and a merge keeps its own compatible
cache but does not take foreign output. Restoring the same line at the same location stays warm.
An adapter without verified relocation starts cold at another path. For those adapters, including
npm and pnpm, opt in with `cache-portable` or `layr config cache.portable`. Explicit
`cache-location-bound` takes precedence. Untyped folders retain the default portable policy.
Changing explicit location binding requires retiring the existing live cache before rebuilding.

Caches saved by Layr versions without location provenance are rejected, never labelled with the
current location. Private preparation copies reset them. At a live location Layr cannot exclude
concurrent builds on every platform, so it refuses incompatible, missing, or malformed provenance and
leaves the output intact. Stop builds and explicitly discard that cache, then rebuild.

Cargo relocation is best effort: units that read build script output (`OUT_DIR`) build again with their scripts
(except a registry or git dependency whose output holds no byte of the old place, section 18.5),
and `CARGO_BIN_EXE_*` and `CARGO_MANIFEST_DIR` make a unit stale; a proc macro that compiles its working folder in is
not seen. It cannot repair every
path compiled into an artifact: mark such a folder `cache-location-bound`. A relocation that fails or times out, including a selected adapter
or worker that cannot run, rejects the whole incoming cache. Private copies start cold; live
output is preserved and the operation refuses if a safe reset cannot be established.
The same policy applies at the adapter boundary to every regenerable cache, not only Cargo.

Provenance is initialized only when Layr creates a new cold cache folder, before any build. Literal
`regenerable` paths are established during line preparation or when configured; globs discover
existing paths but cannot prove that their contents were built here. A missing marker is never
reconstructed from saved history. Tools that delete the cache root must let Layr establish a new
cold folder before rebuilding. For a wildcard-only declaration, removing the folder and rerunning
is insufficient: an absent folder cannot match the discovery scan. Stop builds, remove the unknown
folder, then add its exact path as a literal `regenerable` rule in `.layrattributes`, or configure
`layr config regenerable '["target"]'` (including any other configured paths). The config command
initializes absent declared paths; with a literal attribute, run `layr save --overlays` to establish
the cold folder before rebuilding. Git import keeps unknown output in the original checkout backup.
Physical line moves validate live cache paths before changing the location and refuse incompatible
live caches; this includes regenerable paths with no saved overlay. Versioned and staged files in
such a folder remain versioned data and are never reset.

The sharing behaviour described below applies to portable caches (the default); location-bound
caches are selected and placed only at their own build location.

Status: design approved by the owner on 2026-10-27. Section 9 says which slice builds which part.
Built: slices a to d (sections 11 to 14).
This file extends [overlays](overlays.md) (the model of layers, section 9 = what is built) and
replaces the cache part of [design](design.md#5-warm-caches) as the slices land.

## 1. Problems

Caches today are nested layers that a state carries (`StateRec.caches`, `save --caches`). Real use
in the Studio project found these problems:

| Problem | Cause |
| --- | --- |
| A new line from a line starts cold after `save --caches` on that line | The caches go to an automatic state; a line name selects the last named state, which has none. |
| A line from a named state starts cold with no warning | The same: caches belong to states, and only some states have them. |
| A line from an automatic state holds ignored files in its index | Lines are started from automatic states only to get their caches. |
| Caches pass between lines only at `line new` | A state is fixed; there is no way to bring a newer cache into an existing line. |
| Caches diverge after a merge and fill the disk; no size view, no limit | Each line has its own copy; nothing removes old output. |
| Every cache snapshot stays for 5 states | `retention.caches` counts states, not lines or bytes. |

## 2. Model

Owner decision 2026-11-11. A cache is an ordinary overlay: an overlay of the model in
[overlays](overlays.md) section 1. No special cache concept remains: no cache flags, no `cache.`
name prefix, no separate code path. Slices 3 and 6 of [overlays](overlays.md) section 1a build most
of it; "Built today" below says how the code still differs.

- A cache is an overlay such as `target.macos-aarch64` with `folder=target`, `quiet`, `history=last`,
  `merge=union-theirs`, `platform=macos-aarch64` and `trust=protected`. Build output of each
  platform is its own overlay. Lines and overlays are independent: a line does not own a cache, and
  a cache does not own lines.
- A line has the same name on every overlay. One state of a line holds its part on each overlay,
  the cache overlay too. A view joins a line and a set of overlays.
- `history=last` on an overlay: older states of a line keep their parts on other overlays; their
  part on this overlay is dropped. A cache overlay also keeps, on this machine, the newest cache of
  each toolchain (the key parts `toolchain` and `toolchain:<program>`, not the other key parts) of a
  live line: a line that goes back to a toolchain (A -> B -> A) finds its output again; the byte
  limit still evicts it (`tests/t364-cargo-toolchain-switch-back.sh`).
- `fetch` takes lines and overlays: for example, a merge runner takes the line `main` with the
  base and the `target.linux-x86_64` overlay.
- Storage: cache overlays go into v2 objects ([objects](objects.md)) like any overlay. A state
  record names one tree and one times table per overlay.
- Space: layered storage and the cleanup of old layers (`history=last`) save space. A single cache
  takes the space that it needs. The setting `gc lru:<size>` and its option `--gc` were removed on
  2026-11-15 (owner decision); the prune adapter (section 18) removes what a build no longer needs.
  Since 2026-11-29 the local copies of all caches of a project share one byte limit,
  `cache.local-limit` (default 50 GiB, section 24): the caches used longest ago go first.

Built today:

- `save -m` saves the part of each build-output overlay that changed, and the state names it
  (`parts`). The first named save of a `regenerable` folder makes the overlay of this platform,
  `<folder>.<platform>`. `line new <state>` takes the part that the state names.
- The cache flags of transfers (`--caches`, `--no-caches`, `--caches-of` on push, fetch, pull,
  sync and clone) are removed: each fails with exit status 2 and names `--line` or `--overlay`.
  `save --caches`, `merge --caches-only` and `fsck --caches` are removed too: they are
  `save --overlays`, `merge --overlays-only` and `fsck --overlays` ([commands](commands.md), `save`).
- A line is the same line on every overlay: the overlay store holds `main` with the id and name of
  `main` ([overlays](overlays.md) section 1a, "Lines on overlays as built"). A `cache.<folder>` overlay
  of an older layr stays the overlay of its folder on every platform, with its old line names
  (`line-<line id>.<os>-<arch>`, section 6) until each line writes it again or `overlay
  migrate-parts` runs. To move a store to one overlay per platform, see [overlays](overlays.md)
  section 1a, "Slice 6 as built".
- No setting marks a build-output overlay: the `cache` flag is gone (2026-11-12). Its rules read
  the properties `platform`, `trust`, `history` and `folder` ([overlays](overlays.md) section 1a).
  `src/cache_overlay.rs` keeps the build-output code: which part a line takes, and the key parts of
  a build.

The properties as built:

- An overlay has **properties**. Each property has a default that keeps the behaviour of section 9
  of [overlays](overlays.md):

  | Property | Values | Default | Meaning |
  | --- | --- | --- | --- |
  | `history` | `all`, `last`, `<N>` | `all` | How many states each overlay line keeps. `last` is `1`. Older states of the line are deleted at the next state of the line and by `gc`. |
  | `quiet` | on or off | off | The overlay files are not in `status`, `diff` and `add`. Their changes go into the overlay without the index (section 4). |
  | `merge` | `three-way`, `union-theirs` | `three-way` | How a merge of a line combines the follow overlay. `union-theirs`: the result has every file of both sides; on the same path the incoming line wins; no conflicts. |
  | `gc` | (removed) | | Removed on 2026-11-15 (owner decision: a cache has no size limit). `overlay create\|set --gc` fails with exit status 2. A value that an older layr stored is not read, and `overlay list` does not show it. |
  | `folder` | a path | none | A **folder overlay**: the overlay is the whole folder at that path (section 3). |
  | `platform` | a platform key (`<os>-<arch>`) or none | none | The overlay of one platform (overlays.md section 1a, slice 3): shown, fetched and pushed only on that platform; a plain fetch or clone takes only its records, and a command that needs a cache fetches it on demand. Each part also records the key of its build (section 6); a line takes a part only when that key fits. |
  | `trust` | `protected`, `readers` | `protected` for a folder overlay | `protected`: a part that another user saved is taken only from a protected line (design.md section 5). `readers`: any part that the user reads. |

- A **cache overlay** is an overlay with `folder=<path>`, `quiet`, `history=last`,
  `merge=union-theirs`, `platform=<key>` and `trust=protected`, in follow mode. A merge of a line does not
  union a cache overlay: each folder takes one whole cache or keeps its own (section 5). The `merge` property
  stays as older records name it; it applies to file overlays. Its readers are its owner and the machines
  that the project trusts (owner decision 2026-10-27), so store copies and peer sync give caches
  only to those machines.
- **`regenerable`** in `.layrattributes` is a short form: the folder that it marks gets the overlay
  of this platform with that folder and the defaults above, the first time a named save (or
  `layr save --overlays`) saves it.
  The project setting `regenerable` (`layr config regenerable '["<path>"]'`) names cache paths for
  every line; a new line gets an empty cache of such a path at once.
- Each line is a line of the overlay too, with its own name. So **a line has caches**, not only a
  state: `line new X <line>` takes the newest cache of that line, the head of the line on the overlay.

## 3. Folder overlays

A folder overlay owns one folder of the tree, all files below it. The folder is the unit, so a
state of the overlay and the copy into a line are one operation each, at any number of files.

| Operation | btrfs | APFS |
| --- | --- | --- |
| the folder in a working folder | a nested subvolume | a nested layer: a folder with the layr tree marker |
| a state of the overlay | a read-only snapshot of the nested subvolume | one clone of the nested layer (`clonefile`); file by file only for hard links or special files |
| a line shows a state | `rmdir` of the placeholder, a writable snapshot of the state at the path | the same with a clone |
| a snapshot of the line | the folder is an empty placeholder, as for caches today | the folder is an empty folder, as for caches today |

So `status`, `diff` and automatic states never see the files of a folder overlay: the scans and
snapshots of the line stop at the nested layer, as they do for caches today. A folder overlay is
quiet by construction. The edges of section 6 of [overlays](overlays.md) apply (`rename()` across
the edge gives EXDEV). For a build output folder that is not a problem: tools write inside it.

A folder overlay is not one of the overlays of the view of a line folder. Its files never enter
the base, the split of a named save or an assembled tree. The state that a line shows is the head
of the line on the overlay.

A folder overlay must be ignored by the ignore rules and must not hold files of the line's head
state, as for caches today (`design.md` section 5). A folder that holds versioned files stays a
plain folder; `save --caches` says so.

A cache overlay applies only in a line where its folder is a cache path: the folder is named by the
machine setting `regenerable`, or a `.layrattributes` file marks it `regenerable` and the ignore
rules ignore it. The folder may be absent. Other lines ignore the overlay:

- `overlay list` shows `not a cache path in this line` for it, with no repair hint.
- `overlay repair` of it exits 0 and prints the same message. It changes nothing.
- A line's `line new`, `merge` and `follow` skip the folder.
- A plain `save` and `save --caches` of another line do not touch it.

The `overlay list` and `overlay repair` rule covers every folder overlay. The skip rule covers
cache overlays only: a folder overlay made with `overlay create --folder` is not skipped.

## 4. Commands

| Command | Effect |
| --- | --- |
| `layr overlay create <name> --folder <path> [--history all\|last\|<N>] [--prune <adapter>] [--platform]` | Makes a cache: always quiet, `merge=union-theirs`, `trust=protected`. Since 2026-11-15 `--quiet`, `--merge`, `--trust` and `--mode` fail with exit status 2 ([overlays](overlays.md) section 1, "Kinds as built"). |
| `layr overlay set <name> [--history ...] [--prune ...] [--platform ...]` | Changes the settings of a cache. The owner only. `--folder` cannot change. On a patches overlay these options fail with exit status 2. |
| `layr overlay list`, `layr overlay show <name> --json` | Also show the properties. |
| `layr save --overlays` | For each cache path of the line (`regenerable`, in `.layrattributes` or the project setting): makes its cache overlay when missing, makes the folder a nested layer when a tool made a plain folder, and saves a new state of the overlay line of this line (one clone). Older states go by `history`. |
| `layr save -m <message>` | Also saves the quiet file overlays of the stack from the working folder (section 4.1). |
| `layr line new <name> <line>` | The new line takes the newest state of each cache overlay of the source line. |
| `layr line new <name> <state>` | The new line takes, for each cache overlay, the newest state saved at that state or at its nearest ancestor (the rule of `warm_cache` today). It prints `no cache for <path>` when there is none. |
| `layr merge <line>` | Merges each follow overlay of the source line, with the overlay's `merge` property. Each cache folder takes the line's cache whole or keeps its own (section 5). |
| `layr overlay repair <overlay>` | In the current line, the folder of that folder overlay: a plain folder becomes a cache again; a cache with versioned files becomes a plain folder. In a line where the folder is no cache path, it prints `not a cache path in this line` and exits 0 (section 3). |
| `layr overlay remove <cache overlay>` | Removes the cache overlay from the project (section 18). Refuses a versioned overlay. |
| `layr overlay list` | Also shows, for each folder overlay in a line, the state of its folder and its saved state; add `--size` to recursively measure its apparent file size (was `layr cache list -v`). |
| `layr cache add\|remove\|list\|repair\|pull` | Removed. Section 15 names the replacements. |
| `layr gc [-n] [--dedup]` | Also applies `history` to overlay lines. With `--dedup`, also shares equal cache content (section 16). |
| `layr overlay remote add <overlay> <remote> <git URL>` | The overlay's history goes to its own git repository (section 7). Refused for a cache overlay. |
| `layr push [--dry-run]` | Pushes every layer to each of its remotes (section 7). `--dry-run` lists layer, remote and size. |

`layr overlay create -q` keeps its meaning (no output). The long form `--quiet` of `overlay create`
was the same flag; it now sets the property. No test or caller used the long form.

### 4.1 Quiet file overlays

A quiet file overlay (no `folder`) holds named files, as other file overlays do. Its files do not
appear in `status`, `diff` or `add`, and `add -A` never stages them. A named save takes the
current content of each of its files from the working folder (not from the index): a change, a
delete, and the paths of `overlay move`. Routing patterns are not built, so a new file goes to a
quiet file overlay only through `overlay move`.

## 5. Merges and history

- A merge with `union-theirs` of a file overlay makes a state of the target's overlay line: a writable snapshot
  of the target's state, reflink copies of every file of the incoming state, read-only. Parents: the target's
  state and the incoming state. No conflicts. A fast-forward stays a fast-forward.
- A cache overlay is never unioned: build output of two lines does not fit together file by file (Cargo names a
  workspace crate's files the same on both sides, and a mix makes a stale unit look fresh). A merge of a line
  (`layr merge <line>`, `merge --overlays-only`, a pick, the follow pass) selects one whole cache per folder
  (owner decision 2026-11-27, `Repo::pull_caches`). It decides from the records and one read of the folder's
  entries, before any file of the incoming cache is read or fetched:
  - A cold folder (absent, or only its `.layr-cache-location` and `.layr-times` files) takes the incoming cache, or
    its own saved cache when that one is newer.
  - A folder whose saved cache already holds the incoming one (the same state or a descendant) and fits the key
    stays as it is.
  - A folder whose saved cache is older than the incoming one (an ancestor), or was made with another key, takes
    the incoming cache when no entry below it changed since that save (`folder_changed_since`, the rule that a
    named save uses to keep an unchanged part, with inode change times too, so an archive unpacked with old times
    counts. A file written or linked again with the saved bytes is no change: a regular file on the folder's device
    with no extended attribute or ACL whose owner, mode, link count, length, inode flags and bytes equal the file at
    its path in the native tree of the saved head, which has none either, and whose modification time is newer or
    the saved one; each name of a file with more links must be a name of the same saved file, and the walk must see
    all its names. A no-op `cargo build` writes `target/<profile>/*.d` again this way, and links a binary that
    `cargo test` built with other features to `target/<profile>/<bin>` again (and back). A folder with a newer time
    is no change by the same rules for owner, mode, flags and modification time when it is the saved folder (inode
    number and birth time, which a snapshot keeps) and each name in it names an entry of the same inode number and
    kind as in the saved folder; the walk checks the entries themselves. A copy is not the saved folder and keeps.
    For example, OverlayFS can copy up a parent directory on the first write to a lower-layer file, changing the
    directory's birth time or link count even when the file's bytes match. A filesystem that cannot report the
    metadata needed for the comparison also keeps the cache.
    Then nothing may be mounted or on another device inside the cache folder. When an entry passed or the folder's
    top is newer, the top must hold the saved names and kinds (the marker left out): the top's own times are Layr's,
    so this is what shows a file deleted there. Without that native tree, any write counts. "since" comes from this
    machine's record that put the head into the folder whole: for a save of this folder (its head records the
    folder's own build location; a check's save-back records the check's), the time its capture began, which the
    record keeps as `captured` (a build can finish a write after the capture and before the record, and a capture
    prepared before the project lock is older still); for `line new`, the time its copy began (`captured` too: its
    source times are set before the record); for a take (record `cache.take`), the record's time. Without such a
    record among the newest ones (a union of an older layr, recorded as `merge`, or a save of an older layr without
    `captured`), the folder is kept; a whole cache folder put back by hand is not seen: save it with
    `layr save --overlays` first) and no process writes to it (the cargo build lock and
    `busy::writer_of`). Both are checked again under the overlay lock just before the switch. The caller holds the
    line lock, so the line's head stays; a folder that became versioned is refused.
  - Otherwise the folder keeps its own cache: it holds output that no save has, or output of a diverged line.
    The next build makes what the incoming line had and this one lacks.
- A taken folder gets one private copy of the incoming state (`fs::cache`) next to it, relocated there when it was
  built at another place (section 19). Before the switch, each tracked file that the copy's `.layr-times` recorded
  with other bytes and whose time is not after that save, or after the capture of the cache state when that is later
  (a capture can hold output built after its receipt), gets the current time (`source_times::admit`,
  section 20):
  when that fails, or the receipt cannot be read, the folder takes nothing (`line new` and check copies: the folder
  starts cold). Its receipt, when it parses, still gives newer times after the takes and turns older ones off: a named
  save of an older layr kept the receipt of the last cache save, so another taken cache may hold a build that only
  this receipt describes. A failure of a later folder then cannot
  leave an installed cache looking current, also after a retry that finds it current. Under the overlay lock the old output moves aside (`.layr-cache-old-<id>` next
  to the folder), the copy moves into place (`fsutil::rename_tree`), and the target's overlay line moves to that
  state; when a step fails before the line moved, both folders move back, and when that fails too the error names
  where the old output is. The old output goes to the trash after. The merge makes no state and saves no cache. A kept folder and its overlay line do not change. The merge prints `Took cache <folder>:
  <state>` or `Kept cache <folder>: it holds output of its own`.
- A plain fetch takes only the records of a cache overlay. A merge fetches the incoming cache from a store remote
  only for a folder that takes it by its record.
- A crash between the two moves leaves the folder absent; the next take fills it. A crash after the copy moved in
  and before the line moved leaves the incoming output under the old head: the next save records it.
- After a take, the tracked files get the times that the taken caches recorded (section 20). A file gets an older
  time only when every cache folder of the line that holds output took a cache, or has a tool that does not compare
  that file's time with its output: the adapter names the files its tool compares (`CacheAdapter::timed`, behind the
  `Timed` gate of section 26),
  as a kept folder may hold a build of other bytes than its receipt says, and those files (by device and inode) only
  get a newer time. A folder without an adapter or a list (Cargo), one that cannot be read, or a named file outside
  the line gives every file only newer times. npm's own `node_modules` next to `package-lock.json` names none: npm
  compares `package.json` and the lockfile by content, and its one time check compares its hidden lockfile with
  folder times, which Layr does not set. pnpm 10 and 11 take a manifest, lockfile, pnpmfile or patch older than
  their workspace state for checked (pnpm 12 a pnpmfile or patch without signature), so a `node_modules` with the
  state `.pnpm-workspace-state-v1.json` names the manifests and lockfiles (`pnpm-lock*.yaml`, in any case) of the
  projects in it and of the workspace, its signed files, `pnpm-workspace.yaml` and the default pnpmfiles. Any file
  counts for a pnpm folder without that state, with the state of pnpm before 10.13 (it names no pnpmfile), with a
  state that names a pnpmfile (a hook can set patches), patches or a project outside the folder's project, with a
  name that is not ASCII in a project folder (a lockfile where the file system folds Unicode), or in a
  workspace whose root manifest (`package.json`, `package.yaml`, `package.json5`), `pnpm-workspace.yaml` or `.npmrc`
  names patches or a lockfile folder (a state need not name them), holds an escape other than `\"` and `\\` or (in
  the last two) a variable `${` (either could spell one) or an `include` of other settings files, or is no regular
  file. Settings given only on pnpm's command line or in the user's configuration (another lockfile folder or
  pnpmfile) are not seen: no folder can tell how pnpm runs next. The answer covers the tool's own output: a
  time-based build of another tool inside a `node_modules` (a Make target in `node_modules/.cache`) is not
  protected, as output outside every cache folder is not.
  A folder without an adapter (`dist/`, `.next/`, `.venv`) or with output that the project knows better declares the
  files instead: `layr config overlay.<name>.timed-files '["package.json", "tsconfig.json"]'` (paths in the line,
  the whole list, `[]`: none; it wins over the adapter's). A value that is no list of such paths counts as any file
  (`layr doctor` names it: `times.declaration-invalid`).
  The cache of an overlay that declares `[]` gives no times at all when taken: its receipt is still checked, but no
  file gets a newer or an older time from it.
  The first folder that keeps every file at newer times is named in the merge's output, with the reason:
  `layr: source times: dist: it kept its output, and its tool may compare any file by time (no overlay setting
  timed-files, and its adapter names no list); files with other bytes than a cache saw keep newer times`.
- After the merge, the merged line frees its own caches when its work is in the target (section 22). A taken state
  stays as the target's cache.
- `history=<N>` keeps the newest N states on the first-parent chain of each overlay line, the
  heads of all overlay lines and the empty first state. It deletes the other states of the
  overlay: their snapshots go, their records stay. A three-way merge needs its base state; when
  `history` deleted the base, the merge refuses and names `--merge union-theirs`.
- Records of the undo window do not keep states of an overlay with a `history` limit. `undo` of a
  save that made such a state still moves the overlay line back while the state exists.
- The native copy of each cache overlay line head stays next to its objects in a project with `objects.enabled`
  ([objects](objects.md)): a take or `line new` copies it with one snapshot (btrfs; a clone on APFS) instead of
  building it from objects. A head that moves on loses its native copy at the next retirement pass.

## 6. Platform key

A cache is build output for one platform. Today a state records `<os>-<arch>`. A cache overlay
with `platform` records a key in each state:

```
<os>-<arch>[-<hash>]
```

`<hash>` is the first 16 hex digits of the SHA-256 of the key parts, each a name and a short hash
of its value (a missing file or an unset variable is `-`):

- `file:<path>`: each file that the setting `overlay.<name>.key-files` lists, from the line's
  working folder (for example `["Cargo.lock", "rust-toolchain.toml"]`).
- `env:<NAME>`: each environment variable that changes a build in the folder. The folder's cache
  adapter names them (cargo: `RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS`, `CARGO_BUILD_RUSTFLAGS`,
  `CARGO_TARGET_<TRIPLE>_RUSTFLAGS`, `RUSTDOCFLAGS`,
  `CARGO_INCREMENTAL`, `CARGO_PROFILE_*_DEBUG`, `CARGO_BUILD_TARGET`, `RUSTC_WRAPPER`,
  `RUSTC_WORKSPACE_WRAPPER`, `MACOSX_DEPLOYMENT_TARGET`, `IPHONEOS_DEPLOYMENT_TARGET`, `CC`, `CXX`,
  `CFLAGS`, `CXXFLAGS`, `LDFLAGS`, `AR`), and the project setting `cache.key-env` (a JSON array)
  adds names. A value that the project pins for its builds wins over the caller's (cargo: the `env`
  table of `[workspace.metadata.layr-retest]`, which retest and the gate apply).
- `toolchain`: the output of the adapter's toolchain command (cargo: `rustc -vV`; pnpm and npm:
  `node --version`), run as the line owner in the project folder. The probe honors directory overrides
  and the caller's `RUSTUP_TOOLCHAIN` when the caller owns the line. A selector or `PATH` that the project pins and
  the caller does not set to the same value leaves the tool unknown: only the configured builds apply the pins.
- `toolchain:<program>`: the output of each other tool that writes the folder (pnpm: `pnpm --version`,
  npm: `npm --version`), probed the same way, so a pnpm that a project pins (`packageManager`)
  counts. A donor written by another version is not taken. Unlike `toolchain`, a tool that one side
  cannot run is a difference. Cargo needs none: rustup selects cargo with rustc. Probes outside the key (cargo:
  `cargo -V`) name tools for the gates only (section 26).

Each cache state records its parts by name (`cache_key_parts`). A line that does not take the cache
of its source line names the parts that differ, for example `target: the cache of line main is not
taken (state 1a2b3c4): the key differs in env:MACOSX_DEPLOYMENT_TARGET`. A cache saved by an older
layr has no parts; its key differs once.

- `line new` and merges take a state only when its key equals the key of the target
  line (computed in that line at that time).
- Before 0.44, a line had one overlay line per platform in a `cache.<folder>` overlay:
  `line-<line id>.<os>-<arch>`. A `save --caches` on
  one platform makes a state of that platform's overlay line, so it does not replace the cache of
  another platform, and `history` applies per platform. `line new`, merges and follow passes read
  the overlay line of their own platform. An overlay line of layr 0.24 and older (`line-<line id>`)
  takes the name of its head's platform at its first write; until then a read takes it when its
  head has this platform.
- Remotes (section 7): a layr remote carries the states of every platform; a receiving machine
  imports only the states of its own `<os>-<arch>`.

`layr fsck` accepts a missing overlay head tree from another platform when its record marks
the tree absent and not deleted. It reports this as data that is not local. A head marked
present still needs its tree. A missing head for the local platform remains an error.

From a line, `layr doctor` checks regenerable declarations, the line filesystem, and the tools'
build and store settings. It reports warnings with exit code 1. Use `layr doctor --json` for finding
IDs and suggested edits. `layr retest doctor` also checks test selection and sweep freshness.

## 7. Remotes per layer

There are two kinds of remote:

- A **layr remote** (a store: `file://`, `s3://`, `layr+https://`; or a peer: `ssh://`) takes the
  whole repository: the shared set and every overlay, each overlay encrypted for its readers, as
  [overlay sync](overlay-sync-design.md) decides. Cache overlays travel too. Caches are the contents of an overlay, and a
  command copies them only when it asks for data of the overlay (owner decision 2026-11-13). A plain
  `layr fetch <remote>`, `pull` or `clone` takes only the records of a cache overlay, no cache state of
  any line, `main` and the save-back lines included. `fetch --overlay <cache>` and `fetch --line <line>`
  (`clone --line`, `clone --overlay`) take cache states, and `line new` and `merge --overlays-only` fetch
  the caches that they take on demand ([remotes](remotes.md)). A receiving machine
  imports a cache state only for its own platform, and only a state that a line here can take
  (`usable_cache`: shared, or of the caller). `layr clone <url> --line <line>[,<line>]` and
  `layr fetch <remote> --line ...` (the old `--caches-of` is removed) restore only the caches that `line new X <line>` takes for
  those lines: the newest cache of the line, and the newest cache of this platform saved with each machine's
  head of it or that head's nearest ancestor (a CI clone for one commit; a runner whose own main is older than the main
  of a server queue). `layr fetch <remote> --overlay main` (the old `--no-caches` is removed) reads no cache overlay at all: a merge
  machine builds nothing, and every new cache of the check runners was gigabytes per fetch. `--heads` restores only the heads of the lines (and what an
  undo of a line delete needs): the other states of the history stay on the remote, the clone names
  them in `states-left` of the remote's local folder, and a command that reads one restores it
  from there. A plain clone restores the whole history of the base and works offline; its caches come on demand. A cache state that a push removes while a fetch runs, and a
  cache overlay that a fetch cannot read, omit; the fetch goes on. A store remote keeps only the cache states that
  the records keep (`src/store_remote/sweep.rs`): the push of a cache overlay deletes the trees of
  the states that its records know and do not keep (beyond `history` on each line and platform, of
  deleted lines), and the data parts that no kept tree links, parts first. A tree stays when its
  state is not known here yet (another machine pushed it), when a kept tree is a delta of it, or
  when it is the nearest pushed ancestor of a kept state whose tree is not there yet (a push in
  flight on another machine reuses its parts). The daemon runs the same pass for each store remote
  of each project every hour, so a remote that nobody pushes to loses its dead caches too (a remote
  that cannot be reached is tried at the next pass). `layr push <name> --no-cache-sweep` defers
  the ordinary cache cleanup to a later push or daemon pass. Key-epoch cleanup still runs. A
  remote can refuse a delete (a Layr Cloud gateway GC token deletes only state data parts): the
  first refusal stops the pass with a warning, the push goes on, and the rest stays for a later pass.
  Eviction: not every machine must store all data, a store remote must (owner decision
  2026-11-13). With the project config `gc.evict on`, `layr gc --repair` removes the local tree of a
  cache state that a store remote holds (`cmd::admin::evict_caches`). A cache state goes when all of
  these are true (`store_remote::cache_store_copies`):
  - A successful push record of the overlay names it, and the record is of this machine or of the
    machine that made the state.
  - The record names the URL of a store remote that the project has now, and this machine has read
    that store with its own key.
  - The record names the store recipient (`store`), and it is the recipient that the project pins
    for that remote (`cloud.remote.<name>.store`). A store made again at the same URL, or a path
    that names another disk on another machine, has another recipient.
  - The record names the key epoch (`epoch`), and it is the epoch that the store publishes now. `gc`
    reads the key listing of each store once, before the lock (`store_remote::cache_stores`): another
    machine can have changed the key and deleted the older epochs since this machine read its
    records. A store that cannot be read counts nothing, with a warning. The epoch must also be
    the newest local `overlay.key` record for that store, with no key change waiting here
    (`overlays::settled_epoch`): a reader removal, a new revocation or a closer access mode makes
    the next push start a new epoch, and that push deletes the trees of the older epochs. A plain
    layer of Layr Cloud has no epochs.
  - The records keep it (`cache_kept`: the newest `history` states of each live line, all of them
    without `history`), so a push or `gc --remote` does not delete it on the remote.
  - The store format can restore its tree exactly.

  These stay: the empty first state; the newest cache of each line whose working folder is on this
  machine (the folder is a clone of it, so its blocks are shared and nothing would be freed); a
  state with a `pin`, `park`, `keep`, `auto` or `deleted` owner. An `undo` owner does not keep a
  cache: the undo ring of an overlay line names its recent caches. The record stays. A command that takes an evicted cache
  (`line new`, `merge`, `merge --overlays-only`, a check copy, `follow`) fetches it back on
  demand; when the remote cannot give it, the folder starts cold with a warning. A cache that gc
  evicts after the command chose it and before its pin is not taken: the folder starts cold.
  Any other read of the tree (`Repo::check_state`) restores it from the layer that a store remote
  of the project publishes (`store_remote::restore_state`). A push that starts a new key epoch
  first restores, from the old epoch and before the overlay lock, every state of the old epoch
  that the records keep and that is not here: the caches that gc evicted here and the caches of
  other machines that this machine never fetched. The new epoch then has them before the push
  deletes the old one. A tree in the old epoch whose record is not here yet stops the push (fetch
  first); a cache that does not come, or that goes again before the lock, stops the push of that
  overlay, and the key stays. `gc --repair` prints the number of evicted cache states and the
  bytes that only their trees held. Test: `tests/t253-evict-cache-states.sh`.
  `layr fsck --caches --remote <name>` lists what
  the pass would delete (exit 1 when there is something); `layr gc --remote <name>` runs it. A
  key change (a reader removal, a closer access mode) starts a new key epoch, and a reader takes
  only the newest published key: once the key of the new epoch is published, the push and the pass
  delete all cache states of the older epochs whose keys were in the same key listing. An epoch
  whose key is not published yet (a key change in flight) stays. Records and slots of an old
  epoch stay; they are small.
- A **git remote** takes one layer. The shared set goes to the project's git remotes (`origin`),
  as today. An overlay goes to its own git repository: `layr overlay remote add <overlay> <url>`
  records `overlay.<name>.git.<remote>` in the overlay's own records, so only its readers see the
  URL. The branch of an overlay line is the name of the line that uses it. A cache overlay never
  goes to git: `overlay remote add` refuses it.
- An overlay remote is a remote plus an optional branch name, so that the follow-up below fits
  without a change of the records.

Planned follow-up (owner, 2026-10-27; not in slices a to d): `layr overlay remote add <overlay>
<remote> [--branch <name>] [--encrypt]`. The remote can be a separate repository (overlay lines map
to its branches) or an orphan branch of the same repository (for example `overlay/notes` in
`origin`) that holds only the overlay files. Git has no read rights per branch, so an overlay whose
readers differ from the readers of the repository needs `--encrypt` (age, for its readers) on a
branch of the same repository; a plain `git clone` also gets that branch unless its refspec leaves
it out. Caches never go to git in either form.

`layr push` without a remote name pushes the current line: the repository to each layr remote,
and each layer to each of its git remotes. `layr push --dry-run` prints one row per layer and
remote:

```
layer      remote   kind  size
shared     origin   git   12 commits, 1.4 MiB
keys       keys-gh  git   2 commits, 3 KiB
target     archive  layr  1 state, 812 MiB (macos-aarch64-...)
```

## 8. Compatibility

- **Stores with old caches.** The old cache snapshots of states (`StateRec.caches`) warm no line,
  travel to no peer and stay out of store pushes. `save --caches` and `gc` move them to the trash;
  the states stay. `retention.caches` is gone.
- **`save --caches`** keeps its name and meaning for the user: it saves the caches of the line.
  It writes cache overlay states and no more `StateRec.caches`. On a protected line with no
  changes it no longer needs to give the caches to the head state: the caches belong to the line.
- **`regenerable`** keeps its meaning. The `cache` commands are removed (section 15). `overlay repair`
  turns a plain folder at a cache path into a nested layer, as `cache repair` did.
- **`sync --caches`** (live move) carries cache overlays as it carries other overlays. The old
  cache snapshots of states do not travel.
- **Older layr binaries** read the overlay records as ordinary overlay records: properties are
  extra fields of `overlay.<name>`. An older binary shows a folder overlay as an overlay with no
  files and does not take its states into new lines.

## 9. Slices

Each slice is one pull request that leaves `main` green.

| Slice | Content | Tests |
| --- | --- | --- |
| a | Properties `history`, `quiet`, `merge`, `gc` (stored and shown); `overlay create` and `overlay set` options; `merge=union-theirs` for follow overlays; `history` applied after each new overlay state and by `gc`; quiet file overlays out of `status`, `diff` and `add`, saved from the working folder. | unit tests; `tests/t58-overlay-properties.sh` (macOS and Linux, one user) |
| b | Folder overlays; `save --caches` writes cache overlay states; `line new` from a line or state takes them; `cache list` with sizes; `cache pull`; `gc lru:<size>`. | `tests/t59-cache-overlays.sh`; `t09-caches`, `t14-warm-caches`, `t15-regenerable` stay green |
| c | `overlay remote add\|list\|remove`; `layr push` to every remote of every layer; `--dry-run`. | `tests/t60-layer-remotes.sh` with local bare git repositories |
| d | Platform key (`key-files`); layr remotes import only the own platform's cache states. | unit tests for the key; store push and fetch between two local stores |

## 10. Open questions

1. **Unreviewed build output in protected lines.** Decided by the owner on 2026-10-27: a merge
   into a protected line carries the source line's caches only when that merge met the line's
   protection: each required check passed on the new head, and the merged state has its
   approvals, the same rule as for the code, with no bypass (root, an up-to-date merge).
   Unprotected lines take the caches of every merge.
2. **Readers of cache overlays.** Decided by the owner on 2026-10-27: the owner and the machines
   the project trusts, not every user. Each `save --caches` adds machines that the project began
   to trust since (on a key manager of the overlay).
3. **Toolchain in the platform key.** layr hashes the files that `key-files` names. A toolchain
   that no file names (a system compiler) is not in the key.
4. **LRU on APFS.** macOS updates access times lazily; `lru` uses the access time and the
   modification time, whichever is newer. Owner decision 2026-11-11: no size cap for caches;
   `history=last` and layered storage save space. The code of `lru` was removed on 2026-11-15.

## 11. Built: slice a

Built on 2026-10-27: the properties `history`, `quiet`, `merge` and `gc` for file overlays. Tests:
`tests/t58-overlay-properties.sh` (one user; macOS and Linux) and the unit tests in
`src/overlay.rs`.

- `overlay create` takes `--history`, `--quiet`, `--merge` and `--gc`; `overlay set <name>`
  changes them (the owner only). Each property is the setting `overlay.<name>.<property>`
  (`history`: a number; `quiet`: true; `merge`: `union-theirs`; `gc`: `lru:<bytes>`). A default
  is no setting. A hidden overlay keeps them in its own records.
- `overlay list` shows the properties that differ from the default; `overlay list --json` and
  `overlay show <name> --json` have a `properties` object.
- `history`: applied after each named save and merge that moves an overlay line, after
  `overlay set --history`, and by `gc`. `overlay log` still lists the deleted states (their
  records stay); `overlay show` of such a state fails.
- `merge=union-theirs`: as section 5. A three-way merge whose base `history` deleted refuses and
  names `overlay set <name> --merge union-theirs`.
- `quiet`: as section 4.1. A pending `overlay move` into a quiet overlay is not in `status`
  either. The summary of `save` still counts the quiet files.
- `gc=lru:<size>` is stored and shown; slice b applies it (it needs folder overlays). Removed on
  2026-11-15: a cache has no size limit.

## 12. Built: slice b

Built on 2026-10-27: folder overlays and caches as cache overlays. Tests:
`tests/t59-cache-overlays.sh` (one user; macOS and Linux) and unit tests in
`src/cache_overlay.rs`. The model is in `src/cache_overlay.rs`.

- `overlay create <name> --folder <path>` makes a folder overlay (follow mode, not hidden; one
  overlay per folder). `overlay list` shows `folder=<path>`. `overlay use` and `overlay move`
  refuse a folder overlay.
- `save --caches` makes the cache overlay `cache.<folder>` (`/` as `.`) of each cache path when it
  is missing: folder overlay, readers: the trusted machines, `history=last`, `quiet`, `merge=union-theirs`, and (before
  0.44) the setting `overlay.<name>.cache = true`. It then saves one snapshot of the folder as a state of the
  line's overlay line. Each state records the user, the platform (`<os>-<arch>`) and whether the
  line is protected, with the rules of `design.md` section 5 for who may take it.
- `line new X <line>` takes the newest cache state of that line (dogfood item 10). When that cache
  was built at an older head of the line and a shared cache was saved with the head itself (by a
  protected line, or by a check of that head: `<line>.checks-<platform>`, docs/checks.md), it takes
  the cache of the head. A user's cache of an unprotected line at the head does not count. A merge of a line takes
  its caches by the same rule.
  `line new X <state>` takes the cache of the state, else of its nearest ancestor that has one
  (item 21). For each state on that walk it takes first the newest cache saved with it
  (`cache_of`; a cache saved with an automatic state counts for its parent, the line head), and
  else the newest cache of the line that made the state. A state imported from Git has no line,
  so without `cache_of` the walk ends at an old state of another line and takes its old cache. A cache overlay goes into a new line only while
  its folder is a cache path there (`regenerable`) and the ignore rules ignore it.
  Without a cache overlay state, the old caches of the state apply as before. With one, the
  cache overlay state replaces an old cache of the state (`states/<id>@<folder>`) or a copy the
  state holds: the new line gets the newest cache overlay state.
- `layr merge <line>` then brings the merged line's caches into the target (section 5): each folder
  takes one whole cache or keeps its own. A failure here is a warning; the merge stays. Into a protected line only when the merge met its protection (each
  required check passed on the new head, the required approvals of the merged state); otherwise
  the merge prints `Caches of '<line>' not merged`.
- Cache overlay readers: the owner and every machine the project trusts (`machine:<UUID>`), not
  `*`. Local users take caches by the rules of `design.md` section 5 (their own, or saved on a
  protected line). A key manager adds a machine trusted since the overlay was made at its next
  `save --caches` or push of the overlay, so a push right after `remote trust` gives the new
  machine the caches that exist.
- `layr cache pull <line or state>` (removed in section 15): the same for one line, without a merge (item 24).
- `layr cache list -v` (removed in section 15) showed the size of each cache folder and the overlay state
  the line saved; `overlay list` shows both.
- `layr fsck --caches` reports the cache data that nothing keeps, by overlay, with its bytes: states
  beyond `history` or of deleted lines, overlay lines of deleted lines, and old cache snapshots of
  states. The operations that make cache data dead delete it, so the report is 0 after
  them; it exits 1 when it finds some. It only reads.
- `save --caches` applied `gc=lru:<size>` to the folders it saved, and `gc` applied it to the folder of each
  line, until 2026-11-15 (the size limit was removed). `gc` deletes the cache states of deleted lines.
- `line delete` also deletes the lines of the line on the overlays (each overlay; before 0.44 only
  the cache overlay lines `line-<id>.<platform>`), and their states at once (the overlay's `history` keeps only the heads of the overlay lines
  that stay and the states that lines show). `undo` of that delete restores the line but not its
  cache overlay lines: the next `save --caches` makes new ones. `gc` and `fsck --repair` remove cache
  overlay lines of deleted lines that older versions left behind.
  `fsck` marks such a problem "(of a deleted line)".
- The secret detector does not read folder overlays: they hold build output.

Limits of slice b:

- `save --caches` still also writes the old caches of a state (`StateRec.caches`), so `try`, the
  live move (`sync --caches`) and older binaries keep working. That is two snapshots per folder.
  Slice d moves the live move to cache overlays; then the old write can go (done: `save --caches`
  writes cache overlays only).
- Only `layr merge <line>` merges caches; the merge queue and `merge <state>` do not.
- Tested with one user on macOS. The Linux root suite (t14, t15 with several users) is not run
  here; their checks of `cache list` output and of old cache records are kept by design.

## 13. Built: slice c

Built on 2026-10-27: git remotes per overlay and `layr push` of every layer. Tests:
`tests/t60-layer-remotes.sh` (one user, local bare repositories). The code is in
`src/cmd/layerpush.rs`.

- `layr overlay remote add <overlay> <remote> <git URL>`, `overlay remote list <overlay>` and
  `overlay remote remove <overlay> <remote>`. The owner adds and removes; readers list. The
  setting `overlay.<name>.git.<remote>` = `{"url": ..., "branch": null}` is in the overlay's own
  records. `branch` is kept for the planned follow-up of section 7 and not used yet. A folder
  overlay is refused.
- `layr push` without a remote name pushes the current line: the repository to each layr remote
  (`layr push <remote>` of each store and peer), the line to each git remote of the project
  (`layr git push <remote> <line>`), and the overlay line of each overlay to each of its git
  remotes, to the branch of the line's name. The overlay gets its own git store
  (`<project>%<overlay>`), its own export records, and commits of its own history.
- `layr push --dry-run` prints `layer remote kind size`: for git the states that the remote does
  not have yet (from the export records) and the size of the layer's tree; for a layr remote one
  row for the repository and one per cache overlay with its size and platform.
- A failed remote is reported and the others still run; the exit code is 1.
- The secret detector does not check an overlay's git push: an overlay is where private files
  belong. Its remote must be as private as its readers.

## 14. Built: slice d

Built on 2026-10-27: the platform key and the platform filter of layr remotes. Tests:
`tests/t61-cache-platform.sh` (one user; a local store and a clone with the paper key) and unit
tests in `src/cache_overlay.rs`.

- `overlay create|set <name> --key-files <a,b>|none` sets `overlay.<name>.key-files`. The project
  setting `cache.key-files` (a JSON array) gives each new cache overlay its key files, for example
  `layr config cache.key-files '["Cargo.lock", "rust-toolchain.toml"]'`. `overlay list` shows them.
- Each cache state records its key; `line new` and `merge` take a state only when its
  key equals the key computed in the target folder at that time. A changed lock file makes the next
  line cold until the next `save --caches`.
- A store fetch or clone does not import a cache overlay state of another `<os>-<arch>`; the report
  names it (`cache state <id>: platform <key>`). The states of the same `<os>-<arch>` with other key
  files are imported; lines just do not take them.

Limits of slice d:

- Peer sync (`ssh://`) has no platform filter. A peer gets an overlay only when the overlay
  permits it (section 10 of [overlays](overlays.md)); the readers of a cache overlay are the
  machines the project trusts, so trusted peers get caches and other peers do not.
- A store encrypts an overlay for its readers: a trusted machine opens a cache overlay with its
  machine slot, which the next push makes; the owner's paper key opens it too.
- The live move (`sync --caches`) carries the cache overlays; the old state caches are gone.

## 15. Command change (owner decision, 2026-10-27)

A cache is an overlay. The `layr cache` command group is removed, with no hint. The replacements:

| Removed form | Replacement |
| --- | --- |
| `layr cache list [-v]` | `layr overlay list` |
| `layr cache add <path>` | `regenerable` in `.layrattributes`, then `layr save --overlays` |
| `layr cache remove <path>` | `-regenerable` in `.layrattributes`, or `layr config regenerable` without the path |
| `layr cache repair` | `layr overlay repair <overlay>` |
| `layr cache pull <line or state>` | `layr line new <name> <line>`, or `layr merge <line>` |

The lines that carry caches are unchanged:
`line new` takes them, and `merge` brings them back.

- `overlay list` does not walk cache contents by default. Add `--size` to measure the apparent size of active cache folders (without following links or entering other layers). Text shows `-` when size is not computed; JSON omits `size` unless measured, and a measured empty cache is `0`. `--json --size` combines both options.
- `overlay list` shows folder overlays only. A regenerable folder with no overlay has no row. It
  has no overlay until its first `save --caches`, and a folder with versioned files never gets one.
  `save --caches` prints why a folder is no cache.
- `overlay repair <overlay>` needs the overlay. It repairs one folder of the current line.
- `cache add` converted the folder at once. With `regenerable`, `save --caches` converts it.
- `overlay move` puts files in a file overlay. It does not make a folder a cache.
- There is no `overlay delete`. The owner has not decided how to remove a cache overlay and its
  history. `-regenerable` stops new saves of the folder; the overlay keeps its states.
- `pull_caches` stays in the library: `merge` calls it.

## 16. Deduplication in `gc`

A clone of a cache folder stops sharing as soon as a build tool writes a whole new file, even when
the new file equals the old one. `layr gc --dedup` shares such content again, on APFS and on btrfs.

- `layr gc --dedup` runs it and prints `remapped <bytes> in <n> cache file(s), <seconds> s`: the bytes that the file
  system now maps onto another file's extents (`FIDEDUPERANGE` progress, or the size of a file replaced by a clone), and
  the wall clock of the pass. Remapped is not freed: an old extent stays allocated while a state or another clone still
  references it. `layr gc -n --dedup` changes nothing and prints `would remap up to <bytes> ...`: equal ranges that do
  not share their extents yet. Plain `layr gc` does not run it and prints no remap line. A folder or file that
  cannot be read, or a range that the kernel refuses with an error (not "the bytes differ"), is a dedup error: they are
  counted, the first is printed, and gc exits 1. A file system without `FIDEDUPERANGE` stops the pass with a warning.
  The walk starts from the descriptor of each cache root and never follows a link (`layr_fs_unix::DirectoryTree`), so
  a folder that a build replaces during the pass cannot lead it into another tree.
- Scope: one cache overlay at a time (`target` and `.layr-retest` never share with each other, and projects never do). In an overlay: the files in the folders of folder overlays in the working folders of the lines of the
  project (for a fast line, the cache tree behind its link, `Repo::cache_dir`). Their content is matched with the
  files of cache states (`states/<id>@<path>`) and of cache overlay states of the project. Those states are
  read-only, so they are sources only, and they are read first: a block that a state holds is the one a line's copy
  takes, so the line's own copy can go. gc changes only files in the working folders of lines. Nothing outside these folders is read or
  changed. Symbolic links are not followed. A file with more than one hard link, and a file under
  4 KiB, is skipped.
- Locks: the pass runs after `gc` has released the project lock, as `save --caches` copies caches
  before its lock. A save or a build in a line can run at the same time.
- APFS: whole files only. Files of equal size are hashed (SHA-256) and compared byte by byte. The
  duplicate is replaced by a `clonefile` of one copy, made under a temporary name in the same
  folder and moved over the duplicate with an atomic rename. The new file takes mode, owner,
  extended attributes and mtime of the duplicate (cargo reads mtimes). Before the rename gc checks
  that inode, size and mtime of the duplicate and of the source are as at the scan, and skips the
  file when they changed. A file that already shares its extents with the source is skipped.
  APFS has no block-level API, so partial matches stay.
- btrfs: blocks, like `duperemove`, with `FIDEDUPERANGE` (in `sys.rs`). Each file is cut into
  128 KiB blocks, which are hashed. Equal blocks of two files, at any offset, become one range
  when they follow each other, and the kernel shares the range only if the bytes are equal, so a
  write during the call cannot lose data. 128 KiB is the largest uncompressed extent: 4 KiB blocks
  find more matches but split extents into many small ones. Ranges whose first byte already has the
  same device offset (`FIEMAP`) are skipped, so a second run shares nothing new.
- Cost: gc reads the cache files once to hash them. On APFS, files that already share all their
  extents count as one file, so only distinct content is read; equal hashes are compared byte by
  byte. A build right after gc is not slower: a clone costs nothing until cargo writes, and cargo
  writes new files. `OverlayFS` stores have no extents to share: the pass does nothing there.
  Measured on a cargo target of 190 MB per line in 5 lines (release build): 4.5 s.
- The block pass is plain code with tests on every platform. The ioctl runs on btrfs only: its
  test is `tests/t72-gc-dedup.sh` in the Linux job. On a file system without `FIDEDUPERANGE` the
  pass ends without a change.

## 17. `merge <line> --caches-only`

Built today. Owner decision 2026-11-11: the flag goes away; a merge takes the cache overlay like any
other overlay (section 2).

`layr merge <line> --caches-only` brings the caches of a line into the current line. It runs only
the cache step of `merge`: no file changes, no merge commit, and the head does not move. The
taken states are written as overlay line records, so their owners follow the overlay lines.

- `StateRec.cache_of` (new) names the project state whose working folder a cache snapshot was
  taken with. `save --caches` sets it. It creates no owner. A cache without it (an older save, or
  a union state of an older layr) cannot pass a protected target.
- Each folder takes the line's cache whole or keeps its own, as a merge does (section 5).
- A protected target takes the caches only when its rule allows (checks and approvals of the
  head, as for a merge) and the squash-safe check passes: for each cache of the source, the
  changes from the merge base of the saved state and the target head to the saved state must
  hold the same content in the target head. Ignored paths and `skip_path` paths are not compared.
  A refusal names the first path that differs.
- An unprotected target takes the caches without the check.
- Test: `tests/t101-merge-caches-only.sh` (macOS and Linux CI, OverlayFS on ext4 and XFS).

## 18. Removing a cache overlay

`layr overlay remove <name>` removes a cache overlay from the project. The owner runs it. A
versioned overlay is refused: its files are history.

- The record is a `config` record. It clears the overlay's settings and keeps its empty first
  state id in `overlay.<name>.removed`. Other machines and `layr undo` see it.
- The overlay leaves the stack of every line, and pending moves into it are cancelled.
- The cache folder of each line on this machine becomes a plain folder with its files. A line
  that the caller may not save keeps its nested cache, and the command warns.
- A new `save --caches` of the folder makes a new overlay of that name.
- The states of the removed overlay are freed by the next `layr gc --repair`, as the states of a deleted
  line are. No line keeps them, so gc deletes all of them except the empty first state. Until gc runs, `layr undo` can restore the overlay.
  A plain `layr gc` names each removed overlay that still holds states, with the bytes that
  `gc --repair` frees, and exits 1, as for other leaks.
- A plain folder that stays `regenerable` in a line becomes a cache again at the line's next
  snapshot, as any regenerable folder does. To keep it plain, remove `regenerable` from
  `.layrattributes` or from the machine setting first.
- Test: `tests/t110-overlay-remove.sh`.

## 19. Pruning cache folders

A cache folder of a line (`target`, `node_modules`) keeps the build output of old dependencies. A
cache adapter removes that output and keeps the live set: the entries that the project's standard
commands still need. Core stores the overlay property `prune` and runs the adapter; adapters are
separate crates (issue #167).

Crates:

- `crates/layr-adapter`: the interface (`CacheAdapter`, `Host`). Core depends on it.
- `crates/layr-cache`: the cargo and pnpm adapters, and `adapters()`. Core does not depend on it.
- The binary (`src/main.rs`) registers `layr_cache::adapters()` at startup with `cache_hook::register`.

### 18.1 Adapters

Owner decision 2026-11-27: a folder is pruned only by a build that succeeded, never at a save or a merge. The
follow pass runs each adapter's build (`warm`, docs/follow.md); `layr retest prune` runs the same build by hand.
A save captures the folder as it is.

| Name | Folder | Project file next to it | Live set | Work |
| --- | --- | --- | --- | --- |
| `cargo` | `target` | `Cargo.toml` | the outputs that cargo's JSON messages of the `sweep` list of `[workspace.metadata.layr-retest]` name | builds each `sweep` command with `--message-format=json-render-diagnostics`, then removes the other entries of the profile folders those messages name |
| `pnpm` | `node_modules` | `pnpm-lock.yaml` | the packages of the lockfile | `pnpm install --frozen-lockfile` (with `pnpm_config_modules_dir=node_modules` and `pnpm_config_enable_modules_dir=true` in its environment, which win over the project's settings: the declared node_modules is written; the repair too), then `pnpm prune --ignore-scripts` |
| `npm` | `node_modules` | `package-lock.json` | the packages of the lockfile | `npm ci --prefix=. --usage=false --dry-run --ignore-scripts` (npm must accept the lockfile with package.json; nothing changes before it does), then `npm install --prefix=. --package-lock=true --package-lock-only=false --dry-run=false --usage=false` (`--prefix=.`: the folder itself, never a workspace root above it; `--usage=false`: the command runs, a `usage` setting never makes it print its usage and exit 0) (the checked lockfile is installed whatever the project's settings say; the repair `npm ci --offline` gets the same flags) |

Rules of the cargo adapter:

- It removes nothing unless every `sweep` command succeeded and wrote cargo's messages, and every line of them is
  a known, complete message of a build that succeeded. An output whose unit cannot be found removes nothing
  either. A folder at the top of a profile folder stays (cargo's own, or the target folder of another command). A
  command that writes none (`nextest list`), a command's own `--message-format` whose output is not those messages,
  an unknown message, or a failed build leaves the folder as the build left it.
- One message is one unit: its hash is in the name or the folder of a file it names. A message that names only
  files without a hash (an uplifted bin) names the unit whose hashed output is the same file (cargo uplifts with a
  hard link); without one, every unit of that target stays.
- Object files go with their unit, and an incremental folder (`incremental/<crate>-<id>`) stays whole while a
  message names a target of its crate: its sessions name no unit. No size, time or session matching (removed
  2026-11-27).
- A busy cargo build lock skips its profile folder. The other profile folders are swept.
- With a complete live set, a top-level folder of `target` that no `sweep` command makes goes when no build wrote
  into it for a week (issue #195).

### 18.2 Choosing an adapter

Without a setting, the adapter whose `detects` accepts the folder runs: `target` with `Cargo.toml`
next to it (cargo), or `node_modules` with `pnpm-lock.yaml` next to it (pnpm). The parent folder of
the cache folder is the project folder.

### 18.3 Command by hand

`layr retest prune <folder> [--adapter cargo|pnpm|npm|none]` runs an adapter's build (`warm`) on a folder in the
caller's process, as the follow pass does: the cargo adapter compiles what is not fresh, runs build scripts and may
fetch crates; the node adapters install online with the lifecycle scripts (before 2026-11-28 a prune of pnpm or npm
ran offline and without scripts).

What it prints and its exit status follow the outcome (`layr_adapter::Outcome`, round 064):

| Outcome | Line | Exit |
| --- | --- | --- |
| done (a sweep that removed 0 bytes too) | `<folder>: pruned with <adapter>, freed <N> MB` | 0 |
| disabled (`none`, no adapter detects the folder) | `<folder>: skipped: ...` | 0 |
| built, sweep skipped (a command without build messages, unknown messages, no plan) | `<folder>: built with <adapter>; sweep skipped, nothing removed: <why>` | 1 |
| built, swept in part (busy profile folders, removals that failed) | `<folder>: built with <adapter>; swept in part, freed <N> MB: <why>` | 1 |
| failed (a failed build, a refused lockfile, a time limit) | `<folder>: not built with <adapter>: <why>; nothing to put back` (or `the folder is put back`, `the folder may be changed and is not put back`) | 1 |

An unknown adapter name is an error. A follow pass counts done, skipped and partial as built (the folder holds a
consistent build) and saves it; a partial sweep then fails the pass and keeps its retry mark, so the next pass builds
and sweeps again. A failed build fails the pass too. The journal (section 25) records why.

### 18.4 Overlay property `prune`

- Values: an adapter name, `none` (no hook), or `auto` (unset, the default). `overlay list` shows
  `prune=<name>`.
- Setting: `overlay.<name>.prune`. Owner only: `layr overlay set <name> --prune <name|none|auto>`.
- Core checks the form (lowercase letters, digits and `-`). It has no list of adapter names: an
  unknown name is logged when the hook runs, and the folder is not pruned.

### 18.5 The hook in core

Core runs the adapter's build in `Repo::warm_cache_folder` (the follow pass, docs/follow.md). A folder that an
interrupted build left damaged is repaired first, by `save --overlays` and by the follow build
(`Repo::repair_cache_folder`, the spec's recipe repair in core's transaction); it stays marked, and saves skip it, until a repair succeeds.
The follow build marks the folder damaged before its worker starts (not when none will: the hook off, root, no
adapter), and the mark goes only when the outcome says the folder is consistent (a build that ran,
`Restore::Confirmed` or `NotNeeded`): a build stopped in the middle (a daemon restart) leaves the mark, and no save,
named or not, takes output of a marked folder. Only a repair that ran clears a mark: a repair that changed nothing
(the hook off, no adapter for it, a refusal before any change: `Restore::NotNeeded`) keeps the mark and the
provenance, so the next repair can run. A build never clears a mark it did not make: a folder marked meanwhile (by
another pass) fails the build until the next repair.

The worker reports one result per mode (`cache_hook::Payload`: the warm `Outcome`, the repair, the recovery's
`Restore`, the relocation counts). A worker that was stopped at the hard limit or ended without a report may have
changed the folder: the recovery (`transaction::recover`, for an adapter with a recipe) runs, and what it returns
decides. It returns `Uncertain` after a recovery: the interrupted step may have written package.json or the lockfile, which the copy does not match, so a
repair installs again.

Core runs a recipe's warm step and repair in one transaction (`layr_adapter::transaction`; a recipe that protects no
file runs its commands at the folder's final path without a copy): read package.json and the lockfile (an existing one
that cannot be read refuses the step), run the check (npm; `npm ci --dry-run` changes nothing, so a refusal leaves the
folder as it is and only puts the files back), copy the folder, run the steps, compare the two files (their mode too;
package.json byte for byte; the lockfile byte for byte or, for npm's own format, the same JSON value), put the files
back while the copy can still go back (the entry as it was: its link target, or its original inode, a name that a step
hard-linked to another file being written anew, and nothing written through a link unless it still names the original
file (another file or none: the put-back fails); then the bytes, owner-readable and -writable for that; then time and
mode), and only then retire the copy (a copy that cannot be removed makes the outcome partial, `sweep.remove-failed`).
Every tool run is followed by the put-back; a file that was not there is removed, and an entry that a step replaced
goes back as it was (a regular file, or a link to its own target) before its bytes. On a failure the folder and both
files are put back, each attempted; the folder counts as put back only when all of them were and both files then read
as before. npm refuses a project with `npm-shrinkwrap.json` before any change: npm would check and install that file,
not the lockfile kept (pnpm runs; npm still detects the folder, so its toolchain keys the cache). An entry that cannot
be removed stops the put-back: nothing is written through a link a step made.

Process model:

- The adapter runs in a worker process: the layr binary started with `__cache-hook`, as the line
  owner (`privs::command_as`). The worker is its own process group. The adapter's processes (cargo,
  pnpm) stay in that group.
- Soft limit: `cache_hook::WARM_LIMIT` (120 min) for a build, `HOOK_LIMIT` (120 s) for a repair. It is the
  adapter's own deadline. The adapter stops its processes at it and reports. This is the normal path.
- Hard limit: the soft limit plus 10 s. At the hard limit the parent kills the worker's whole process
  group. Then a recovery worker (30 s) runs on the folder: the transaction's copy goes back.
  The cargo adapter has nothing to restore: cargo writes each output whole, and its sweep runs after the build.
- If recovery fails or times out, core marks the folder damaged. A save skips a damaged folder with a
  line that says so, and fails when it names that folder (`--folder`). The mark file is `meta/line-locks/<line id>.damaged`.
- Root owner: never built.
- Environment of the worker: the owner's home, and `PATH` of the owner's tool folders. A build or repair
  that the owner asked for also gets the owner's tool selection (section 26): the request's `PATH` first, and each
  selector variable of the adapter's probes (cargo: `RUSTUP_TOOLCHAIN`) that the request sets, then the ones that
  the project pins (the configured commands apply them; the probes do not). A relocation or recovery runs no tool.

Locks:

- The hook holds the line lock (`meta/line-locks/<line id>`, flock, `Project::line_lock`) while it
  runs. Hooks of one line run one at a time. The line lock is reentrant in one process. No other file
  under `meta/line-locks/` is flocked; `<line id>.damaged` is a plain file written atomically.
- The hook never holds the project (store) lock. A cache overlay's own lock is taken only by the copy steps,
  never during a hook.

The caches that a line takes (`line new`, `merge`, `merge --overlays-only`, a follow pass) are what their line
saved. A merge keeps or replaces whole folders (section 5), so it leaves nothing to prune. A line that nobody
follows keeps its old units until `layr retest prune`, a merge into a followed line, or the free of a merged
line (section 22).

Relocation is a second hook, `CacheAdapter::relocate(permit, folder, at)` (only behind the `Relocate` gate of
section 26; an adapter without relocation rows takes an explicitly portable copy as it is). It runs where a line
takes a cache that
was built at another path, and `at` is the path where the folder is used from now on:

| Command | When |
| --- | --- |
| `layr line new` | after the project lock, when the line folder is in place (the owner cannot enter the store's work folder) |
| `layr merge`, `merge --caches-only`, a follow pass | in `pull_caches`, on the private copy before it moves into place (section 5) |
| an automatic check (docs/checks.md) | on its copy, for the place where the check sees it |

Registry sources are another kind of path that best-effort portable relocation cannot repair. Cargo keeps the absolute path of each
registry source (`<CARGO_HOME>/registry/src/...`) in the unit's fingerprint, so a cache built with another
CARGO_HOME builds every registry crate again; only the workspace crates stay warm. Use one absolute CARGO_HOME on
every machine that shares caches (the laptop shell, check runners, CI), outside any user home, for example
`/usr/local/share/layr-checks/<project>/cargo`. A check can read it read-only: an offline build writes nothing
there. When a cache came from a registry folder that this machine does not have, the relocation prints
`built with the cargo registry at <path>, which this machine does not have` (`Relocated::note`).

The worker runs it as the owner, root too, also with `prune=none`, with a 60 s limit. It runs no process
and a failure or timeout starts the cache cold. The cargo adapter reads the dep-info files (`<profile>/deps/*.d`, and the unit folders). The first
rule of each names the place of its build. A unit built at another place goes stale when its dep-info
names a path of that place that rustc compiled in, or that cargo compares by its absolute path:

- `env-dep:CARGO_BIN_EXE_<bin>` of the old place, or out of the target folder of the build (a test runs the binary
  of another line);
- another `env-dep` with a path of the old place (`CARGO_MANIFEST_DIR`, a path that a build script exports, also
  inside a longer value such as a `file://` URL);
- a source that rustc names by an absolute path of the old place (`include_str!("/abs/x")`, also the workspace
  manifest that clippy names so, or a path through a link into the old place);
- a source or `env-dep` in the output folder of a build script run of the old place (`OUT_DIR`, or a file there by
  another variable): what the run made can name the old place (its working folder, a path). The run and its package
  build again: the adapter removes the fingerprints of every unit of the run's package and of the unit's package, in
  every profile, and the run's `OUT_DIR`, so the script runs again at the new place (one that writes only missing
  files too); cargo builds what depends on them. Output with no byte of the old place is no exception for a package of
  the line: a script can write what depends on its place in other bytes (the name of its working folder), and a
  reader can open `env!("OUT_DIR")` at run time (t362). One exception (owner decision): a registry or git dependency
  (every source of its unit leads, through links, into a package folder of Cargo Home, `registry/src/<index>/<package>`
  or `git/checkouts/<repository>/<revision>`, out of the old line) runs its build script in that folder, the same for
  every line, so its own run's output that holds no link and no byte of the old place (the path where the two places
  differ, `/lines/a` of `/lines/a/target`) stays, with the units of the package that read it by their sources and
  `OUT_DIR` (t363; a path dependency builds again; a variable other than `OUT_DIR` that names a file of the output
  makes the unit build again, also one that the unit includes, `include!(env!("MIME_TYPES_GENERATED_PATH"))` of mime_guess: the variable
  can name the donor's file, which cargo does not watch here). Accepted limit: a script that writes only a part of its `OUT_DIR`
  path. Accepted limits (owner decision 2026-12-01): a crate of such a package that compiles its `OUT_DIR` path in
  (`env!("OUT_DIR")` opened at run time, `file!()` or panic locations of code included from `OUT_DIR`) keeps the old
  path; a package of the line whose `[[bin]] path` or `build` points into a Cargo Home checkout is treated as such a
  dependency. A path there that names no build script run of the copy refuses the whole target
  (`cargo.foreign-generated-output` in `layr doctor`); `layr doctor` names `env!("OUT_DIR")` (`cargo.compiled-path`);
- a source as written (relative to the workspace) that leads, through links in the new workspace, to another file
  than cargo watched when it built the unit (cargo watches where a link led: `left.txt` for `active.txt`), counted
  with multiplicity, or two sources that pass links (nothing tells which led where). This holds for receipts of any
  layr, as it reads cargo's own records;
- a source that only cargo names by its absolute path (`include_str!` of a file out of the package) that is out of
  the old workspace (the folder of the target folder), that the new workspace does not have with the same bytes, or
  whose old file is newer than the unit's binary dep-info; such a unit also stays stale when a source of it is
  absolute, or when one of its sources as written has other bytes in the new workspace;
- a dep-info whose first rule does not name it by an absolute path, a unit with a binary dep-info
  (`.fingerprint/<unit>/dep-*`) but no text one, a unit hash in both cargo layouts, or a binary dep-info that is not
  in cargo's format 1 or cannot be read. A linked `deps`, `examples`, `build` or fingerprint folder, or a linked
  unit `out` folder, fails the relocation: the line starts cold.

The adapter removes the fingerprint folder of such a unit, so the next build makes it again. A unit whose only old
paths are such sources that the new workspace has with the same bytes moves: the adapter rewrites those file paths
in its binary dep-info and the targets of its text dep-info to the new place and keeps the file times (and any
checksum), so cargo checks the new files and still builds again when one is newer or missing. Layr prints
`<target>: units rewritten <N>, stale <M>` (a unit without its dep-info is stale too); cargo also builds the
dependents of a stale unit again. The incremental sessions (`<profile>/incremental`) stay, but rustc does not reuse one after the move. An edit to a
crate of 6,000 functions built 8.7 s at the new place against 1.1 s at the old one, and 8.7 s with the sessions
removed; the next edit 1.1 s in each. No stable rustc option moves a session (`--remap-path-prefix` is a flag of the unit hash). A proc macro that
compiles its own working folder in, with no build script output to show it, is not seen, nor is a build script that
puts what it makes where no source, `env!` value or cargo record names it (a path computed at run time): mark such a
folder `cache-location-bound`. On the target folder of Studio (1,845 units) the pass takes
0.18 s.

### 18.6 Build env, profiles and the live set

The live set is the set of outputs that the `sweep` commands of `[workspace.metadata.layr-retest]` name when they
build with the project env (`env`). `layr retest init` writes `env = { CARGO_INCREMENTAL = "1", RUSTC_WRAPPER = "" }`
into the manifest. A manifest without `env` builds with the default env of cargo: a build in the shell with another
env (for example `CARGO_INCREMENTAL=1` in release, where it is off by default) makes units with other hashes, and
those are not kept. A profile folder that no message names is not touched.

The no-compile listing (a `RUSTC_WRAPPER` that refuses every compile, on a private copy of `target`) is no longer
part of cache maintenance. `layr retest cover`, `layr retest sweep` and `layr retest doctor` still use it: they
must not build. `layr retest doctor` names each profile that is skipped: `prune skipped for <profile>: unit <unit>
is not fresh for the standard commands; build with `cargo <args>` or add it to [workspace.metadata.layr-retest]
sweep`.

### 18.7 Tests

- `src/cache_hook.rs` unit tests: a named adapter builds in the worker; `none` keeps the folder; an unknown
  name is logged; a slow adapter is cut off at the limit and writes nothing after it; a hard kill restores the
  folder or reports it damaged; a repair clears the damage only when it repaired the folder; the root owner is
  never built.
- `crates/layr-cache/tests/`: `cargo_prune.rs` (a warm that succeeds removes the units its build does not name and
  the next build compiles nothing; a failed warm removes nothing; the no-compile listing of `layr retest`),
  `pnpm_prune.rs`, `npm_prune.rs`, `dispatch.rs`.
- `crates/layr-retest/tests/e2e.rs`: `layr retest prune target` runs the cargo adapter.
- `tests/t117-prune-hook.sh`: `line new`, `merge --overlays-only` and `save --overlays` prune nothing; `prune=none`;
  an unknown adapter name. Through the binary.

## 20. Source file times

Build tools compare file times: cargo builds a crate again when a source file is newer than its
build output. A line from a state, a merge and a follow pass write source files with the time of
the write (as `git checkout` does), so a warm cache looked stale and one or more crates compiled.

- A cache save (`save --caches`, the follow pass, the save-back of a passing check and
  `save --overlays --save-back`), and a named or automatic save that captures a cache folder, writes `.layr-times`
  into each cache folder that it captures, before the snapshot: path, time, size and content hash (git blob id) of
  each tracked file of the working copy (the ignore rules keep it). One hash pass serves all those folders; a save
  that captures none hashes nothing. It runs before the project lock (a stacked named save, with an overlay in its
  view, records them under it). A named save chooses its folders once, when it records: a folder that changes later
  keeps the part it had, which its receipt describes. No save keeps a capture that holds output and no receipt (a
  first build that ran during the save). A populated read-only cache keeps its local output and is skipped during
  capture. Layr's cache links of a fast line are excluded from the receipt. The receipt describes the sources at that time: as the build tool itself does, it takes a source changed
  after a build to have a later time than that build's output.
- The file goes with the cache: snapshots, copies and overlay layers carry it, and it goes away
  with the cache state. No other record holds it. In a working folder it belongs to the line
  owner, including when the root service records it; it is not private service metadata.
- Entries are workspace-relative paths only. Every read and time update opens the file below the working folder
  without following a link, and sets the time only on the same version of the file (inode, size, times); an older
  time only on a file with one link, since another name may be outside the line. So an entry or a link in the cache
  cannot change a file outside the line, and a hard link in the line gets only a newer time (as before). A take refuses a cache whose
  receipt does not parse (a row too), names a path that is no regular file of the line now (a link, a folder, a file
  reached through a linked folder), or
  whose newer times cannot be set after its save (another owner, a clock behind the receipt), and the times after
  the merge come from the receipts that its takes checked, not from the folders then. On macOS, a changed source
  gets a time in a later whole second than the save to support the system Make. For `line new`, a receipt that
  cannot be read gives no older time to any file. Neither does a folder with output and no receipt (an older layr),
  a recorded path that is no regular file now (a link to another source), nor two entries that name one file (another
  spelling on a case-insensitive file system).
- Two limits are accepted (lead decision 2026-11-28; a fix needs a take in two phases, admit every folder and then
  install only the covered ones):
  - A newer time on a source that is hard-linked to a file of another project reaches that file too. When that
    name is a generated output there (a header that its Make builds from a template), its Make can see it as newer
    than the template and skip the rebuild.
  - A refused cache whose receipt names a file reached through a linked folder still asks for a newer time of that
    file, and the rooted update cannot set it. In a merge that takes another folder's cache, the merge only warns
    (`source file times of the caches not set`), and the taken output can look current for a source with other
    bytes. Touch the source, or build that folder again.
- A line that takes caches (`line new`, `merge`, the follow pass, `merge --caches-only`) gives each
  tracked file whose size and content hash equal the recorded ones the recorded time back. A file
  with other bytes must look newer than the build output, so the tool builds it again: it keeps
  its time when that time is after the save of the cache (the time of `.layr-times`), and gets the
  current time otherwise. A line's files can carry an old time, because a clone keeps the time of
  the first write; a cache built later from other bytes then looked current, and cargo linked a
  stale crate.
- This is safe by content: the build output is current for the bytes it was built from, whatever
  the time. With equal bytes in two caches, the file gets the older time.
- Tracked links. A build tool reads through a link (Make stats `active`, which leads to `left`). The save records each
  tracked link as a row of its own: its own time (`lstat`) and the tracked path that it leads to, or a digest of a
  path out of the line or ignored (never the path itself), or none. A receipt with link rows is format 2
  (`layr-times 2`, rows `L <sec> <nsec> <length> <end> <path>`); a capture without tracked links keeps format 1,
  byte for byte. Layr 0.60.0 reads format 2 as a receipt without rows: it gives no file an older time from it. The
  save changes no time in the line. When a line takes the cache:
  - a link that leads to the same end: each tracked file at the end (also through links below a folder end) looks at
    least as new as the link: a file older than the link gets the link's time (a link switched back after a build
    is newer than that build's output, so the tool builds again; in the normal case the link is older than the
    output and the cache stays warm), and the link gets its recorded time back (set as the line's owner, not through
    the link), so the next save sees the same link;
  - a link that leads elsewhere now (another end, or a file or folder in its place): each tracked file at the new end
    counts as other bytes for this cache (a time after its save), also files that the cache did not see. The former
    end keeps its own row and gets no time from the link;
  - a new end out of the line or ignored, or a link that leads nowhere (it may lead into the incoming cache once
    installed): the folder does not take the cache (`take.link-outside` in `layr doctor`);
  - a link that is gone changes nothing.
  Not covered: a link put back by `mv` keeps its time (as a file does); a cache taken again in its own line after a
  link edit; a Make wildcard over a folder whose members changed; a prerequisite that climbs out of a folder end
  again (`active/../input`: the files of the end do not include `input`); an ignored file at a new folder end (as any
  ignored file, it has no row); a tracked link that leads through a link inside a cache folder (installing that
  folder can change where it leads after the check); a file out of the line behind an unchanged
  link (no row and no time of layr describe it, so a link switched back after a build is not seen there). Cargo checks its own records instead
  (section 18).
- Two caches can record other bytes for one file: a line saves only `target` after a change, and
  its `node_modules` keeps an older save. A line from it takes both. The file gets the time that
  the caches with its bytes recorded, when that time is after the save of each cache with other
  bytes: those see a newer file and build again, and the others stay warm. Otherwise the file
  counts as other bytes.
- Cost: one walk and one hash of the tracked files per save (Studio, about 4,100 files and 118 MB:
  measured in the PR). Each taken folder checks its receipt first (`admit`): the metadata of each
  recorded file below the working folder, and a hash of each file of the recorded size whose time
  is not after that save. The times after all folders chose then read the files of the
  recorded size whose time differs, and the files that two caches recorded with other bytes: a
  file can be read once per taken folder and once more there.

## 21. Measurement 2026-11-11: a cache overlay in v2 objects

The question: what does a cache overlay cost in v2 objects ([objects](objects.md))? Tool: the
example `objects-bench` of `crates/layr-objects`, a release build, an Apple Silicon Mac (Lumina),
real `target` cache states of this repository.

| State | Previous state | Files | Logical size | Step | Time | Result |
| --- | --- | ---: | ---: | --- | ---: | ---: |
| `01a1b99e` | none | 25,828 (1,763 folders) | 11.33 GB | cold import, zstd level 3, all files | 9.2 s | 2.55 GB of loose objects |
| `01a1b99e` | none | 25,828 | 11.33 GB | repack, zstd level 19, blocks of 4 MiB | 99 s | 1.86 GB of packs |
| `01a1b9a8` (the same build) | `01a1b99e` | | | import | 1.06 s | 88 new objects, 86 KB |
| `01a1b9a9` (the same build) | `01a1b9a8` | | | import | 1.0 s | 3 new objects, 1.9 KB |
| `01a1ca61` (after a real rebuild) | `01a1b8bd` | 35,096 | 19.4 GB | import | 15.2 s | 84,390 new objects, 2.34 GB |

- Hot import (clones) failed in `objects-bench` only. The state files carry the immutable flag
  (`uchg`), and a clone keeps it. layr itself clears it: the project object store sets
  `clone_hook` (`sys::apfs_unseal_fd`, src/objstore.rs). The example tool sets no hook.
- Today each cache state is a full native folder. `du` reports about 15 GB for each; APFS clones
  share blocks, so `du` overstates the real use.

Result: one cache state with a new build costs about 2.3 to 2.6 GB compressed (1.9 GB packed). A
state with the same build costs kilobytes.

## 22. Free the caches of a merged line

A merged line keeps no caches (owner requirement 2026-11-14). Before, a merge copied the caches of the line into
the target, and the line kept its cache folder and its cache state. Lines of agents that were merged or left
filled the disk of a Mac (about 220 GB of `target` folders).

When the work of a line is in its target, its caches move: the target takes them, then the line frees its own
(`Repo::free_merged_caches`, src/cache_overlay.rs). The line frees them also when the target refused them (a
protected target whose rule does not allow them, section 10) or took none (the queue takes no caches): the work is
merged, and a build makes the caches again. Three points run it, after the cache step of the merge:

- `layr merge <line>`: for the merged line. It prints `Freed the caches of merged line '<line>'`.
- A follow pass that merged a remote state (docs/follow.md): for every line of this machine. This covers a merge
  queue on another machine and a squash of a pull request. The pass result names the freed lines.
- A queue entry that this machine merged: for the line of the merged state.

A line is freed only when all of these are true:

- The target is the target of the line: `line.<name>.upstream`, else `main` (docs/review.md). A merge of `main`
  into a work line frees nothing.
- The line has a working folder on this machine, is not virtual, is not protected and follows no remote branch.
- The line has at least one save of its own. A new line can build in its folder before its first save.
- The target head holds the work of the line: the line head is an ancestor of it, or the line changed at least one
  path since the common state and each such path holds the same content (a squash). A line whose saves add up to
  no change is not merged work.
- The line has no unsaved changes: no staged, changed or new file (`line delete` uses the same rule).
- No build runs in the cache folder: no process holds a cargo build lock (`<folder>/<profile>/.cargo-lock`), and no
  command holds the line lock. A build that starts later in a freed line starts cold.

Then, for each cache overlay (an overlay with `platform`) whose folder is a cache path of the line:

- The cache folder of the working folder goes to the trash first. When a later step fails, the saved state stays,
  and the next merge tries again.
- Then the line on the overlay is deleted. A live line whose line on a cache overlay was deleted keeps no part on that
  overlay (`history_kept`), so `history` deletes the cache state of the line at once. The target keeps the states
  that the merge took.

Only build output goes, and a build makes it again. The line keeps its files, its states and its history.
`line new X <line>` from a freed line starts cold. A later `save --overlays` in the line saves a new cache.

Limits:

- A squash check compares the paths with the target head. When a later state of the target changed a path that the
  line changed too, the line is not freed.
- A line that was never merged keeps its caches. `line delete` frees it.

A follow pass with 80 lines on this machine took under 1 s when it freed nothing, and 4 s when it freed 40 lines
(macOS, debug build, 2026-11-14).

Tests: `tests/t256-free-merged-caches.sh` (local merge, squash, no net change, unsaved changes, a line with no save,
main into a work line), and step 4 of `tests/t105-follow.sh` (a squash merge on a remote, a line with work that the remote does
not hold).

## 23. One copy on disk

Measured on Lumina (macOS, APFS) on 2026-11-29. `du` counts each APFS clone in full, so it tells nothing about
sharing. `tools/apfs-usage.c` (`cc -O2 -o apfs-usage tools/apfs-usage.c`, then `apfs-usage <name>=<folder> ...`)
reads `ATTR_CMNEXT_PRIVATESIZE` (the bytes of a file that no other file shares) and `ATTR_CMNEXT_CLONEID` of each
file. "Per clone" counts a group of whole-file clones once. A file written a moment ago can show 0 private bytes
until APFS allocates it.

| Part | Files | Apparent | Allocated | Per clone | Private |
| --- | ---: | ---: | ---: | ---: | ---: |
| `meta/overlays/target.macos-aarch64/meta/objects/blobs` (the cache of `main`, hot blobs) | 11,951 | 6.76 GB | 6.79 GB | 6.79 GB | 6.79 GB |
| `lines/main/target` | 18,962 | 8.44 GB | 8.48 GB | 6.80 GB | 8.12 GB |
| `lines/cache-storage/target` (`line new` from `main`) | 18,952 | 8.44 GB | 8.48 GB | 6.98 GB | 4.27 GB |

No file of the blobs shared a clone id with a file of either line. The `line new` took 10 GB of free space
(319 GiB to 309 GiB). Earlier, deleting the overlay folder of `target.macos-aarch64` (snapshots of states and 157 GB
of objects by `du`) freed about 178 GB.

Cause: a hot blob is a whole file (a clone of the saved file, section 9 of [objects](objects.md)), but a tree that
layr built from the objects (`objstore::build_state`, the cache folder of `line new`, the tree that a push reads)
went through `TreeRead::open_file`, which reads the bytes. Each such tree was a new copy of the cache.

Fix (`TreeRead::file_clone`, `EntryData::Clone`):

- An object tree gives the hot blob of a file as a clone source (`object_tree.rs`). The copy of a tree
  (`layr_fs_common::copy_tree`, `copy_selected`, `copy_file`) asks the source for it first.
- The writer (`layr_fs_unix::DirectoryTree`) makes the new file with `clonefile` (APFS) or a new file and `FICLONE`
  (btrfs, XFS), under a temporary name. It hashes the new file and compares the hash with the blob id before the
  rename: a blob whose bytes changed fails as a read fails, and leaves no file. Where the file system cannot clone
  (OverlayFS on ext4), it copies the bytes, as before.
- A cold blob (a pack, a delta, chunks) has no file to clone: its bytes are decoded as before.
- The save of a cache goes the other way (round 064): the btrfs and APFS state readers give the state's own file
  (`file_clone`), and the new hot blob is a clone of it (`fsx::clone_or_copy_from`; APFS `fclonefileat`). A clone of a
  sealed APFS state's file carries the seal: the store's hook (`sys::apfs_unseal_fd`) clears it on the new clone first,
  and so does the directory writer (`FileClone::prepare`, on the clone opened read-only, before it is opened for
  writing). Only an unsupported file system or another volume copies; the journal keeps each reason of a save
  (section 25). The APFS path is checked by `tests/t305-cache-one-copy.sh` on macOS only (not run in round 064).

So the cache of a line is on disk once: the blobs of the overlay's object store, and clones of them in the states
and in the cache folders of lines. A build in a line writes new files for its changes only; the rest stays shared.
A push that builds a cache state from the objects (a key change, section 7) takes almost no space for hot blobs.
`tests/t305-cache-one-copy.sh` checks it with the private size: 0 bytes for the large file of the new line and for
its blob.

### Staging folders of stopped commands

The APFS and btrfs drivers build a tree in a staging folder next to its destination and move it out when it is
complete. A command that a full disk or a signal stopped left that folder with the partial tree (40 GiB once,
2026-11-28). Now:

- The folder is `.layr-apfs-held-<id>` (APFS) or `.layr-fs-held-<id>` (btrfs). The command holds an exclusive
  `flock` on it while it uses it (`stages::hold`).
- `gc` removes each such folder whose lock nobody holds and that is at least 10 minutes old, in the states, layers
  and work folders of the project and of each overlay, and in the working folder of each line. It prints
  `removed <n> staging folder(s) of stopped commands`; `gc -n` prints `would remove`. A store push removes them too,
  before it pushes the overlays.
- A folder of an older layr (`.layr-apfs-<id>`, `.layr-fs-<id>`, no lock) goes after 24 hours.

### A push reads the objects

A push of a state that is here only as objects (no state folder: gc retired it, or `layr migrate`) reads its files
from the object store as it sends them (`sync_local::Local::open`, `store_remote::writer::Root::Objects`). It builds
no tree on disk. Before, it built the state folder first (`objstore::build_state`): a clone of each hot blob, but a
full copy of each cold one (a pack, a delta, chunks). A push of three states of `target.macos-aarch64` from Lumina
took 28 GiB of disk on 2026-11-29, and a key change of one state more than 40 GiB.

- The walk reads each file with `ObjectTree::read` (the blob id is checked), its mode and its time from the tree and
  the times table. A blob goes to chunks or frames as a file of a folder does, and a file whose content a pushed tree
  already has is not read again for chunks.
- A state whose base is also here as objects goes up as its changes on the base: the two trees compare by their
  folder ids (`changes::file_changes_and_touched` of two object trees), and only the files that changed are read. Two
  btrfs snapshots compare as before. Other pairs walk the whole tree.
- The store handle holds its shared prune lease while the push reads: object maintenance does not prune under it.
- A key change (section 7) carries the kept caches that are here as objects too (`overlays::kept_here`), and the
  push of the new epoch reads them the same way.

Measured on Lumina (debug build, `/Volumes/LayrRunner`, a cold cache state with one file of 1 GB in packs, a push to
a `file://` store remote, the lowest free space of the volume during the push, sampled every 0.1 s):

| Version | Push time | Disk taken during the push |
| --- | ---: | ---: |
| 0.58.4 | 167 s | 957 MB (the size of the state) |
| this change | 160 s | 2 MB |

Tests: `tests/t310-cache-push-stream.sh` (a cold cache state and its children go up with no state folder and no
build from the objects, another machine reads the bytes, the link and the mode back, a key change keeps the state),
and the unit test `a_state_here_only_as_objects_goes_up_without_a_folder` in `src/store_remote/writer.rs`.

## 24. Byte limit of cache storage

`history` bounds the number of cache states of a line, and a prune adapter (section 19) bounds a cache folder. Until
this change nothing bounded the bytes of the cache storage on one machine: the object store of each cache overlay
held every cache that the records keep, and `gc.evict` (section 7) only removed state folders. A full disk followed
(157 GB of objects of `target.macos-aarch64` on Lumina before 2026-11-29).

Setting: project config `cache.local-limit`, a size (`50G`, `800M`, `1T`, a number of bytes; binary units) or
`off`. Default: 50 GiB. `layr config cache.local-limit 20G` sets it; a value that is no size is refused.

What counts (the footprint): the disk bytes of the object stores (`meta/objects`: hot blobs, loose objects, packs) and
the state folders (`states`, `deltas`) of every cache overlay of the project that has a project here, each extent once
(`cache_limit::measure`, one scan with the accounting of `layr du --store`). A state folder and the hot blobs cloned from
it, two overlays, or a state and a live line that share an extent count it once, and it counts even when a live line
shares it: deleting the cache need not free it. A folder of the cache storage that cannot be read
leaves the footprint unknown (nothing is dropped, gc says why). With the bulk btrfs scan the count is exact (each allocation at its
disk length). The FIEMAP walk (no privilege) unites the address ranges of each file system, so a clone of part of an
extent counts once; a compressed extent has no disk length there and counts at its file length, so the footprint is
then only an upper bound. APFS counts a clone family once at its shared size and private bytes alone.

When a measured footprint is over the limit, `layr gc` (and the service, at most once an hour for each project, without
waiting for a lock) drops the local copy of cache states, the cache used longest ago first, until it fits. When only an
upper bound is over the limit, or the scan of a folder failed, nothing is dropped and gc (and the service log) says
`the limit ... may be crossed: no cache state dropped on an estimate`:

- Last use: the newest of the save of the state and the last take of it (`line new`, `merge`, a follow pass, a check
  copy; the note `meta/cache-used/<state>` of the overlay).
- Order and estimate: in the order of last use, a state frees the sizes of the blobs that no other kept state of its
  overlay names (file bytes, an estimate: a hot blob that shares its blocks with a kept state frees none). A state
  whose blobs all stay and that has no folder frees nothing and stays. A state whose blobs all stay but that has a
  folder may free nothing either (its extents may be shared): it goes alone, and the footprint is measured again
  before the next. Two states that share a blob both go when the blob must. After each batch the footprint is
  measured again; a pass that leaves it over the limit runs again, up to 4 passes.
- These stay: the empty first state of an overlay; the newest cache of each line whose working folder is here; a
  state that a running command pinned (a push, a take); a state with an `auto`, `park` or `keep` owner. The final
  cache of a deleted line may go: an undelete starts that folder cold.
- A state goes (`cache_limit::drop_caches`): it is reserved (`Db::reserve_trees`: a pinned state stays, and a reader
  that pins it later is refused until it is gone), its folder goes, then, with the exclusive prune lease of the
  object store, its state record in the store and every object that no kept state reaches. Packs are written again
  without those objects (`Store::compact_packs`), group by group: a group of 512 MiB of live objects is in new packs
  on disk before the old packs that held it go, so a compaction needs that much free space at most.
- The record of the state stays. A command that takes the cache later fetches it from a store remote of the project
  (`fetch_caches_on_demand`), or the folder starts cold with a warning. A push does not send it (it is not here). A
  key change leaves it out (`kept cache state(s) are not on this machine`).
- `gc -n` prints what would go and changes nothing (one batch). `gc` prints `cache storage <footprint> here, over the
  limit <size> (cache.local-limit): dropped <n> cache state(s) used longest ago (their own files <estimate>), now
  <footprint>`: the footprint before, the planner's estimate in file bytes, and the footprint measured after, three
  separate numbers. An overlay that a command uses (its lock, or a reader of its object store) is named, and waits
  for the next run.

Measured in `tests/t311-cache-limit.sh` (four caches with a file of 10 MB each in packs, limit 32 MiB): the cache
storage went from 39,184 KB to 29,400 KB, and the packs from 39,116 KB to 29,340 KB.

Tests: `tests/t311-cache-limit.sh` (the cache used longest ago goes and a cache used again stays; a pinned cache
stays; the newest cache of main stays; the packs lose the objects; a new line from a dropped cache starts cold, one
from a kept cold cache gets it; `gc -n`; `off`; a bad value; fsck), the unit tests
`compaction_drops_the_packed_objects_of_a_state_that_went` and `compaction_in_groups_keeps_every_live_object` in
`crates/layr-objects/src/store/maintenance.rs`, and `a_limit_is_a_size_or_off` in `src/cache_limit.rs`.

## 25. Decision journal

A cache decision that fell short of the warm, complete result is kept, so that `layr doctor` can say it after the
command ended (round 063 synthesis #4). Core writes it (`src/cache_journal.rs`), once per affected folder and
operation; adapters only return typed results (`layr_adapter::{Outcome, Cause, Restore}`). A routine take or build
writes nothing.

- Entry: time, line, folder (line-relative), the overlay of the folder (whose readers may see it) and its root state,
  operation (`warm`, `repair`, `take`, `relocate`, `save`, `source-times`), adapter, action (`built`,
  `not-built`, `marked-damaged`, `repaired`, `started-cold`, `not-saved`, `newer-times`, `times-not-set`),
  restore state, a stable reason code (`Cause::code`, such as `npm.check-refused`, `cargo.sweep-no-messages`,
  `take.no-donor`) and how often the same decision came. No tool output, no environment.
- Recorded: follow builds that fell short and repairs; a line new that starts a folder cold (no saved cache, a key
  that differs, an overlay not on this machine, a cache that gc removed, a receipt that cannot be checked); a
  relocation that failed or output of another place; output written after the receipts of a save; source times that
  keep newer times or could not be set (in part, perhaps); a gate that refused (section 26), with the pair it saw. A
  decision is recorded after its action. A merge records a candidate's relocation that failed or was refused
  (`kept-live`, or `started-cold` for an empty folder); a key that differs or a receipt that cannot be checked is that
  candidate's, and a follow pass tries the next; the terminal says it.
- Store: `<project>/meta/cache-journal.json`, rewritten whole with `fsutil::atomic_write` under the flock of
  `meta/cache-journal.lock`. A decision equal to a kept one (all but its time and count) adds its count and becomes
  the newest.
- Bound: the newest 200 decisions of the project (`cache_journal::KEPT`): the window that doctor shows, a product rule
  that does not depend on the machine; the oldest go first.
- Failure: a write that fails prints `layr: cache decision not recorded (...)` with the decision; the decision stands.
  An unreadable journal is a doctor warning (`core.history-unreadable`); the next write moves a journal that cannot be
  parsed to `cache-journal.json.bad`.
- Scope: on a line in a view, that view's cache overlay (where its saves go, `Repo::fact_scope`); else the overlay
  that supplied the folder. A build or repair takes the scope (overlay name and root) when it begins. A decision whose scope cannot be established (a view's first build, a line being made, an
  overlay removed meanwhile) is not kept; stderr says so. No decision is kept without an overlay.
- Doctor (`layr doctor`, text and `--json`) shows the decisions of the current line, newest first, when the caller
  reads the project and the overlay of the decision, and that overlay still has the root it had (an overlay removed
  and made again under the same name is another overlay): as information (`warn: false`, `ok: [history ...]`) with the
  reason code as id; they do not change the exit status.
- The cache storage (no line, no folder; one row for each cache overlay, for its readers): a save whose new blobs are
  byte copies, each reason once (`storage.clone-unsupported`, `storage.cross-device`, `storage.streamed`: a reader
  without a file; on the line and folder of the save, action `copied`); a cache limit over by an upper estimate or an
  unknown measure, so that no cache went (`limit.upper-estimate`, `limit.unreadable`, op `limit`, action `withheld`; gc
  and the hourly pass); `gc --dedup` that cannot share ranges or failed for some files (`dedup.unsupported`,
  `dedup.failed`). Doctor shows these rows with the line's own.
- Not recorded: a prune by hand (`layr retest prune` runs in the caller's process and prints its outcome),
  `layr retest`'s own sweeps (they print the gate's refusal), the cache limit's evictions that went as planned.

Tests: `tests/t302-npm-lock-preflight.sh` (round 063 red team #1), `tests/t302-prune-outcome.sh` (red team #2, the
sweep that did not run, no write on a routine take), `tests/t120-retest-init.sh` (a failed follow build in doctor),
the unit tests of
`src/cache_journal.rs`, `crates/layr-adapter/src/outcome.rs`, `src/cache_hook.rs` and the npm tests in
`crates/layr-cache/src/node/npm_tests.rs`.

## 26. Adapters as data, and version gates (round 064 g2)

An adapter is a `Spec` (`crates/layr-adapter/src/spec.rs`) and at most five hooks. Core reads the spec: the folder
and the file next to it (detection; npm: not next to `pnpm-lock.yaml`), the file that makes Git import treat the
folder as a cache, the owner's tool folders, the lock files that a build holds (busy: in the folder and two levels
below), whether output relocates by default, the key variables, the probes, the gate rows and the recipe (check,
warm and repair commands, protected files, environment). Hooks: `spec` (required), `pins`, `warm` (default: the
recipe in core's transaction), `relocate` and `timed` (each takes a `Permit`), `inspect` (doctor findings and the
tool's store). A command-only tool (a `tsc -b` project) is a spec with a recipe and no code
(`crates/layr-cache/tests/conformance.rs`).

A private format (cargo's dep-info and profile layout, pnpm's workspace state) is read by a hook that checks its bytes
and refuses what it does not know; that is what admits an output. A tool version only denies: each gate row names an
operation (`relocate`, `timed`, `sweep`, `check`), a program and its tested range: `from` (the oldest release that
the canary runs), `until` (the first release found to differ; none so far) and `except` (single releases found to
differ). A pre-release (`1.101.0-beta.4`, a nightly) is in no range. The writer's and the reader's version must both
be in one row's range (`gate`, the only maker of a `Permit`); a second row of an operation exists only where the hook
logic differs, and a pair across two rows is refused. A new release is admitted on the day it ships, and the hook's
checks of its bytes decide per unit; the weekly canary (`.github/workflows/canary.yml`) runs the floor, the latest
and the next releases (beta, nightly), and a red run is fixed by one `until` or `except` entry. Accepted residual: a
release that changes a meaning without changing the bytes that a hook checks is caught by that process (cargo's
release train puts every change on nightly and beta weeks earlier; for pnpm the invariant below), not by
construction.

| Adapter | Operation | Range |
| --- | --- | --- |
| cargo | relocate, sweep | from 1.100.0 (dep-info kinds 0, 1 and 2, the last relative to the workspace root, are checked per unit whoever wrote them; cargo itself takes only units of its own rustc, and the key part `toolchain` selects by it) |
| pnpm | timed | from 12.15.0 (the reader; the writer's evidence is the state's bytes: a state without `validation` is of pnpm before 12.15 and refused) |
| npm | timed | from 9.2.0 (no pnpm state in the folder, npm's hidden lockfile compares folder times only) |
| npm | check | from 10.5.1 (earlier releases, including 9.2.0 and 9.9.4, can empty the folder during `npm ci --dry-run`) |

- Writer: the tools that the probes of the saving line named, kept with the cache state (`StateRec.cache_tools`, not
  part of the key). A state of an older layr has none: unknown. Relocation uses the state being taken (or placed
  in a new line or a check's copy). The timed reader has no recorded writer: a local install since the save may be of
  another version, and pnpm rewrites the state in its own shape whatever wrote the tree, so the state's bytes are the
  evidence, and the reader's version is checked on both sides.
- Reader: the probes of the line now (memoised per command), or for worker operations the probes that the worker
  runs through its host. A sweep's reader and writer are the cargo whose build listed the live set: the sweep keeps
  only what that build names. A sweep plans every profile folder and the old unlisted folders before it removes
  anything; a folder or a unit marker that cannot be read, a unit folder of an unknown shape (it also refuses a
  relocation), a line of the build's output that is no JSON message, or a build script without its output folder
  removes nothing (`cargo.sweep-no-messages`).
- The pnpm timed list (invariant): it holds the conventional input names in every project folder of the state
  (manifests, `pnpm-lock.yaml` and the branch lockfiles, `pnpm-workspace.yaml`, `.pnpmfile.cjs`, `.pnpmfile.mjs`) and
  every path that a string under `validation` names (any record, so a new record can only add files). pnpm compares no
  file by time that it has no name for. Patches, a pnpmfile and settings that can name any file keep every file from
  older times, as does a new top-level field of the state.
- Refusal: relocation starts the folder cold (a merge keeps the live output); the timed reader gives every file only
  newer times; the sweep is skipped (`Outcome::Skipped`, nothing removed); the npm check refuses the warm before it
  runs. Each is journaled (section 25) with the cause (`gate.writer-unknown`, `gate.reader-unknown`,
  `gate.unqualified-pair`) and the pair it saw, which doctor shows; the command's message also names the rule that
  denied it (below the tested floor, a release found to differ, a pre-release, not in one tested range).


A merge, a pull or a follow pass that lands changes keeps some folders' own output (no cache was taken for them). When
the changes that the merge and the rebase of the view's patches applied (both names of a rename) hold a file that a
recipe of the folder's name protects or reads (`Recipe::protect` and `inputs`, of every adapter with that folder name,
so that a removed or switched lockfile counts too), the install in the folder may not fit: the merge prints `<folder>:
install required: <file> changed, and the folder kept its own output`, and the journal keeps `recipe.install-required`
(op `merge`, action `kept-live`). Nothing is installed. Not covered: a file that an install reads only indirectly (a
helper that a pnpmfile imports).
