# Layr Workspace

Implementation of the Layr v2 architecture ([`docs/adr/0001`–`0009`](adr/README.md)).

## Crates

| Crate | Role |
|---|---|
| `layr-objects` | BLAKE3/SHA-1 content-addressed object pool, XChaCha20-Poly1305 AEAD + X25519 private layer keys, native Git loose and pack codec, reflink helpers, cross-project GC |
| `layr-core` | Per-project SQLite WAL metadata, independent stacked layer DAGs (`main` = Git SHA-1, `private` = encrypted), commit-message leak guard, 3-way merge with first-class conflicts, revsets, atomic `op_log`/`undo`, local lines, O(dirty) overlap radar, native `.git/` interop |
| `layr-vfs-core` | Shared cross-OS LayrFS engine: `Arc`-shared `TreeCache`, generational `InodeSlab` (`nlookup` refcounting), 1-ms stacked `EpochManager`, CRC32 `MetadataJournal`, stable `ReaddirCache` cursors, bounded `FdCache`, deterministic `MtimePolicy`, `OverlapRegistry`, `FsMonitorLog`, `ProjectVfs` |
| `layr-vfs-fskit` | macOS 27 FSKit C ABI staticlib (`liblayr_vfs_fskit.a`) + bridging header (`include/layr_vfs_fskit.h`) + thin Swift shim (`swift/LayrFS2Shim.swift`) |
| `layr-vfs-fuse` | Linux FUSE3 adapter (direct-I/O writable handles, `io_uring` with `/dev/fuse` fallback, `FuseHub`, `ENOSYS` `opendir`, stable `readdir`/`readdirplus`) |
| `layr-cache` | First-class build caches (`inherit-warm`, native reflink + managed symlink, `CargoAdapter`/`NodeAdapter`/`NinjaAdapter`), `layr-cc` C/C++ action cache |
| `layr-net` | Ed25519/X25519 `Peer` identity, 1-command LAN pairing, HTTP/1.1+HTTP/2 `PeerServer`/`PeerClient` (incl. remote `run`), unified `Remote` mesh (`peer://`, `layr://`, `s3://`, `git://`), `ReadThroughCascade` |
| `layr-collab` | Lightweight `Change`, unified signed immutable Ed25519 `Attachment` (`check`/`review`/`artifact`/`screenshot`), merge gate, Atomic Merge-with-Warm-Cache |
| `layr-run` | Unified ephemeral `Workspace::run` (local, `--check`, `--on <peer>`), automated `bisect`, and `drain_merge_queue` |
| `layr-cli` | Single binary `layr2` + `layr-cc` multicall + thin `layr2 host` |
| `layr-testkit` | Dev-only integration harness (`Sandbox`, `Template`, `Backend`/`Caps`, deterministic `Cost` contracts, `TestConfig`) |

## Testing & Adapter Governance

- Scenario hierarchy, living READMEs, and testkit rules: [`crates/layr-cli/tests/it/README.md`](../crates/layr-cli/tests/it/README.md)
- Supported build-cache adapters, version gates, and L0 format corpora (generated): [`SUPPORTED_ADAPTERS.md`](../SUPPORTED_ADAPTERS.md) (`adapters.json`)
- Stateful property models (`proptest`): [`crates/layr-core/tests/it/model_conflict/README.md`](../crates/layr-core/tests/it/model_conflict/README.md), [`crates/layr-core/tests/it/model_repo/README.md`](../crates/layr-core/tests/it/model_repo/README.md), [`crates/layr-vfs-core/tests/it/model_vfs/README.md`](../crates/layr-vfs-core/tests/it/model_vfs/README.md)
- Guards & mutation testing: `bash tools/checks/v2-guards.sh` and `.cargo/mutants.toml`

## Working across lines

- `status` checks the edited paths in sibling workspaces. It labels unsaved edits
  `also dirty in` and committed changes still pending against main `unlanded in`,
  grouping files that share the same sibling set in human output (`--all-overlaps`
  expands every file and sibling name, including lines inactive >7d).
  JSON includes the latter in both `overlaps` and `unlanded_overlaps`, and lists
  workspaces whose working files could not be checked (`Overlaps not checked`)
  in `uncovered_lines`. A lazy clone has no working files yet, so it is not
  listed there. Sibling lines inactive
  for more than 7 days (no commits or dirty edits in 7d) fold into a single
  summary line (`stale_overlap_lines` in JSON); pass `--all-overlaps` (or MCP
  `all_overlaps: true`) to expand them. The `last_dirty` count in `line list` is
  the last observation and can be stale.
- Bare `layr undo` only undoes the latest project operation when it belongs
  exclusively to the active line (its own refs and the stashes it pushed or
  popped itself, without modifying shared layer routing or other lines). It needs
  a line: run it in a line folder or pass `-l <line>`. To confirm a cross-line
  or shared operation, inspect `layr undo --log` and pass `layr undo --op <id>`.
  To remove a created line, use `layr close <name>`. `layr undo --op <id>` also
  takes back the creation of a native line that has no edits; it refuses a line
  with edits and a live LayrFS line.
- `layr sys archive <line>...` parks idle lines. The workspace folder moves with
  one rename to `<project>/archive/`, so uncommitted, untracked and ignored
  files, the line's `.git` index and its commits stay as they were. Archived
  lines leave `line list`, the `status` overlap scan, Git ref mirroring, fork,
  land and sync checks; GC still keeps their commits. `layr sys restore <line>`
  brings a line back byte for byte. `layr sys archive --inactive-days N` lists
  native lines with no commit, changed file or creation in N days and changes
  nothing until you pass `--apply`. `layr sys config set
  lines.archive_after_days N` makes `layr sys sweep` apply that policy
  (`--dry-run` shows it). Archive refuses `main`, the current line, attached
  and LayrFS lines, a pending workspace update, a mount, and any line a process
  uses (current folder or open file, this command included), a line with a
  legacy FSKit view, and a line with linked Git worktrees. The inactivity policy
  also skips a line whose write times cannot be trusted. `layr sys archive
  --list` shows archived lines.
  A Layr binary older than this feature does not know archived lines, and its
  GC sweeps every project in `LAYR_HOME`: `layr sys gc`, and the background GC
  of an older `layr host` or daemon. Either one can delete commits and objects
  that only archived lines hold. Upgrade every Layr binary and running daemon
  on the machine before you archive. From this version on, every sweeper leaves
  a project database written by a newer Layr alone: `layr sys gc` and peer GC
  skip it with a warning, and project commands such as `layr cache gc` and
  `layr cache sweep` refuse.
- `layr cache list` (aliases `cache ls` and `cache status`) lists local cache
  groups and byte sizes read-only alongside active node leases and optional peer
  status. Project-scoped commands auto-detect a custom `LAYR_HOME` when run
  inside an owned `<home>/projects/<project>/...` layout without `--home` or
  `LAYR_HOME` set, while home-wide commands (`new`, `clone`, `daemon`, global
  `trust`, `sys doctor`/`gc`/`update`) stay on the explicit or default home.
- `fork --from-line` isolates managed build directories, including unsaved outputs.
  With `--mount all`, inspect `caches` in JSON for exact or ancestor hits, preserved
  builds, cold starts and missing declarations. A copied build must pass the
  relocation adapter before use. On filesystems without reflinks, isolation
  requires copying the build files, even when no caches are selected for restore.
- Live LayrFS lines (Linux FUSE3 and macOS FSKit) intentionally do not implement
  POSIX hard links (`link(2)` returns `EPERM` on Linux FUSE3 and `ENOTSUP` on
  macOS FSKit). Declare `node_modules` as a managed cache in `layr.toml` (e.g.
  `adapter = "pnpm"`) so it lives on the native filesystem where hard links work
  and `layr fork` materializes it via reflink without copying. For one-off copies
  into a live line, use `cp -rP` (portable) or GNU `cp -a --no-preserve=links`
  (keeps modes and timestamps without calling `link(2)`).
- When exporting a Layr line with `rsync`, omit trailing slashes on exclusions
  (e.g. `--exclude='.git' --exclude='target' --exclude='node_modules'` rather than
  `--exclude='.git/'`): inside Layr lines, `.git` is a gitfile or managed symlink
  and warm build caches are managed symlinks, so directory-only trailing-slash
  patterns do not match them (or use `git archive` for a clean tracked tree export).
- A failed local `run --freeze-on-fail --json` returns the executed workspace's
  `state_id`. Inspect it with `debug restore <state_id> --out <directory>`.
  The snapshot includes recent outputs in managed caches, selected by file
  modification time at command start. GC keeps snapshots while their local
  manifests exist. Checks can keep their own logs longer.
- `snap --amend` (also spelled `commit --amend`) reuses the layer HEAD's full
  commit message and trailers (such as `Co-Authored-By:`) whenever `-m` is
  omitted, including with positional path filters (`layr snap --amend <path>`).
  Passing `-m` replaces the message. It refuses with exit code 2 when
  the head commit is already held elsewhere: by a branch ref other than the
  line's own (for example `refs/heads/main` after `land`), by a `refs/remotes/*`
  or `refs/tags/*` ref, or by the head of another line. The message names the
  commit and the holder. Use `layr snap -m` for a new commit. A commit that only
  this line holds, for example a fresh cherry-pick, can still be amended.
  On a line other than `main`, `refs/remotes/<remote>/<line name>` (the line's
  own pushed branch) does not count, because `push --force` guards it. Layr does
  not record which line pushed a branch, so this is a name match.
- If the `main` line and `refs/heads/main` hold different commits, run
  `layr git rebase refs/heads/main` on the `main` line. A commit whose change is
  already in the target is dropped (`dropped <oid>: its change is already in ...`,
  and `dropped_commits` in `--json`), also when the target edited the same lines
  again later. The rest is replayed on the ref. With `--stop-on-conflicts`, a
  real conflict leaves the line and the ref unchanged.

## Diagnose a working change

```sh
layr run --compare HEAD -- cargo check
layr run --minimize 'test parser::escapes ... FAILED' --check unit
```

These local foreground runs freeze the working files once. Each probe runs in
a fresh work directory at the same HEAD using the same saved `layr.toml`.
Use repeatable commands without external side effects. Git metadata stays at
HEAD even when comparing the contents of another revision. Use `--no-private`
on layered lines. No probe certifies a commit or publishes build caches.
The JSON includes run IDs for both endpoints. Use `run --id ID --cursor 0`
to read a full log. Comparisons accept UTF-8 logs up to 16 MiB per command.

- `--compare REV` runs both sides and returns the working command's exit code.
  It pairs rustc JSON errors by source, code, message, path and columns.
  The adapter requests JSON for direct Cargo check/build/clippy and rustc
  commands. Explicit formats and shell commands are left alone. For shell
  checks use Cargo’s `--message-format=json` or rustc’s `--error-format=json`.
  Syntax spans distinguish identical methods in different impls. A changed
  signature or indentation can make an old error appear new. Unmatched
  errors are shown as new. Old errors absent from the new log
  are marked `not_seen`, since earlier errors can mask later ones.
  Unclassified output warrants inspecting the logs. With `--id`,
  `--compare ID` still compares recorded metrics.
- `--minimize SUBSTR` defaults to `--compare HEAD`. It returns 0 for a
  confirmed result and 2 for an inconclusive experiment.
  Minimization takes up to 64 runs. The base must pass with zero matches and
  the failure must print at least one line containing `SUBSTR` with the same
  nonzero exit code. Choose a substring unique to the failure. A generic
  message can match a different bug.
  Layr first isolates files, then diff hunks, then individual line edits.
  A replacement pairs old and new lines in order. Extra lines are separate
  insertions or deletions. The shared budget includes both endpoints and
  replays. Search also stops after 256 subset attempts, including duplicates
  and invalid combinations. A result is 1-minimal when it reproduces the
  failure and removing any single unit passes on replay. Other, smaller
  solutions may exist.
- `minimization.paths` gives the independently verified whole-file set.
  Finer edits can reproduce the failure with fewer files than that set.
  `diff` is a unified patch against the base with one context line per side
  at the confirmed `granularity` (file, hunk or line). Also take any
  `whole_files` from the frozen work tree. Added, deleted, binary, non-regular,
  mode-changing and oversized files stay indivisible. Text refinement considers
  up to 32,768 lines per side and 2 MiB in total. Patches over 16 KiB set
  `diff_omitted`.
  If finer probes are inconclusive or the budget runs out, `stopped`
  explains why the last confirmed level was retained. `unrelated` counts
  commands with other outcomes, such as a build error during a test search.
  Inconsistent replays invalidate the result.
- `locations` uses 1-based inclusive ranges in the original `base` and
  `work` inputs. These can differ from line numbers in the reduced patch.
  A missing side is null. For saved content, `origins` uses the same
  first-parent history as `layr why --rev REV -L START,END -- PATH`.
  It shows the commit, author, Unix timestamp and UTC time. Use the side's
  `rev` for that query from the line root. As in `why`, history tracks
  line text. It cannot identify who deleted it or changed only its line
  ending. A `merge: true` origin identifies the merge author. With moved or
  repeated text, the endpoint diff can select a line inherited from the
  base. Work spans with the same text and first-parent origin on both
  sides show `ambiguous: true` without an author. This also applies across
  diverged lines. Other spans retain their origins.
  A dirty file has `source: "worktree"` on the work side, even if
  some lines were saved. The base author describes previous
  code and does not identify who made an unsaved change. History lookup
  is best effort, limited to eight locations and four spans per side.

Tool-specific commands, formats and syntax belong in `layr-run-adapters`.
Core provides pinned bytes and paths. The v2 guards restrict adapter imports
with cargo-deny, check direct core dependencies through Cargo metadata and
reject tool-specific identifiers and literals in production core code.

## Moving builds across checkouts

Declare the directory containing the generated graph. The `gn`, `ninja` and
`siso` adapters keep it inside the workspace so relative inputs still resolve.

```toml
[caches.build]
path = "out/Default"
adapter = "gn"
```

A timestamp-based build belongs to one commit. Before saving, run `layr snap -m "<message>"`
and rebuild if you changed the sources. Manual saves require a clean line
or Git checkout, including untracked files outside ignored and cache paths.
Pass the Git root to `--workspace` and declare the output relative to that
root (e.g. `sub/out`). If you move the output, regenerate the graph in a
clean directory. A relative input like `../source` can now mean another file.
Use `run --work` or `fork --from-line` for unsaved work.

Save with `layr cache save build`, then use `layr fork try --mount build`.
Save only after the build has finished and no process still holds a writable
shared mapping (`mmap`) of a file in the cache: a write through a mapping keeps
the file's times, so the save can keep an older copy of that file.
A saved directory records its platform, toolchain, adapter and path and, for
timestamp-based builds, the commit it was built for and any pending input
obligations in `.layr-cache-meta.json`.
When saving a timestamp-based build at HEAD, Layr computes its comparison floor
(the oldest output mtime, symlink target mtime, or `.ninja_log` entry, excluding
Cargo root sentinels) and captures every tracked input on the workspace's filesystem
device whose `mtime >= floor` or whose `ctime >= max(floor, settled_at)` (including
moved/replaced ancestor directories, Git `--assume-unchanged` edits, and inputs
modified during `layr run`; inputs on another device or without `ctime` skip with
`reason: "unknown"`). Clean builds with zero obligations publish under the unprefixed
`<toolchain>` key so 2.15.x peers share them directly; partial builds with pending
obligations publish under `v3/<toolchain>` so older peers never read them. Legacy
2.15.x cache rows continue to warm automatically on upgrade when sound (set
`LAYR_CACHE_LEGACY_ROWS=0` to require v3 sidecar evidence strictly).
A save that cannot prove its build prints `Skipped cache 'build': <reason>`. With `--json`, `skipped` (and
`skipped_caches` of `layr run --json`) gives `requested_commit`,
`origin_commit` (the revision a Layr record names for the outputs, else null) and `reason`: `unknown`,
`pending_inputs`, `unverified`, `changed` or `image`. The next restore at HEAD
inherits the older build and gives the changed sources newer timestamps, so the
build system rebuilds what they affect.
A Node install (adapter `npm`, `pnpm`, `yarn`, `bun` or `node`) is keyed by the
lockfiles from the workspace root down to the cache; only projects without a
lockfile key on `package.json` and `pnpm-workspace.yaml`. The nearest lockfile
names the manager, whatever Node adapter is declared; without a lockfile the
declared adapter names it. Layr never
installs packages or runs the package manager: install
from the lockfile yourself and save with `layr cache save`, or run the install
with `layr run --save-caches -- <install>`. The install, its record, lockfiles
and every cached package tree must stay unchanged until the save ends. With a lockfile, the save publishes
only when the manager's own record in `node_modules` matches it (npm
`.package-lock.json` with the installed versions and link targets, pnpm
`.pnpm/lock.yaml`, Yarn 1 `.yarn-integrity`); otherwise it is `unverified`. In a
workspace the root's record covers the package caches, and the root restores
before its packages. An install without a lockfile, and Bun and Yarn Berry
installs, which keep no comparable record, are saved as they are. A linked
lockfile (or linked manifest in a lockless project), or lockfiles of two managers in one directory, are
refused. npm's record names versions, not contents, and only what the lockfile
names: after `npm install --package-lock-only` swaps a package for another of
the same version or removes one, the record still matches while the old package
stays installed. Run a real install after any lockfile-only change. A lockfile
the package manager refuses is a manual edit and is not validated by Layr. Editing `package.json` (for example scripts or formatting) or
`pnpm-workspace.yaml` layout settings (such as `nodeLinker` or hoisting) without
changing the lockfile keeps the cache warm; if a lifecycle script (`postinstall`),
layout setting, or install profile changes without touching the lockfile,
reinstall and save again. The key likewise does not see `NODE_ENV` or edits
inside `node_modules` after the install. In the run that first installs a pnpm workspace whose
packages are separate caches, the package links resolve from Layr's cache
directory and may not be readable until the next restore.
EROFS images (`cache save --erofs`) are built for plain outputs and clean
zero-obligation builds (order-flattened to one baseline timestamp, so use
`--erofs` only for complete builds; partial builds carrying obligations are
skipped with `reason: "image"`). `layr node mount` attaches an image by cache
name only when it is a raw image from `cache save-ext4` (toolchain `noop`), and
only through a NodeDaemon that advertises `raw_images_by_name`; any other image,
including a `--erofs` build image, attaches explicitly with `--tree-id`.
For a live fork, an unmarked build is copied with an `unverified_toolchain`
warning; an unmarked Node install only when its manager's record matches the
lockfile. The build system must validate it. A known mismatch rejects the
copy and looks for a compatible snapshot. On a cold start regenerate the graph,
for example with `gn gen out/Default`. The source line keeps its outputs.
When no compatible snapshot exists, `cache warm` returns `toolchain_changed`
for a marked, incompatible directory and leaves it untouched. Start a clean
build in a new directory before saving again.

An older build needs changed inputs to have newer timestamps than its outputs.
Direct relative symlinks to tracked regular files bump their target's timestamp;
unbumpable symlinks (directory, chained, dangling, external, or untracked) are
verified against each adapter's dependency graph (`CargoAdapter` checks `.d`,
`RerunIfChanged`, and `.fingerprint/*/dep-*` and surgically invalidates only
referenced units while leaving unrelated symlinks and sibling crates warm;
`NinjaAdapter` checks `.ninja` / `.ninja_deps`). Only when an unbumpable
symlink affects the graph (or a write policy / future-dated output blocks
verification) does `fork` skip the affected cache and report `mtime_unavailable`.
Rebuild it on the new line.
A manual `cache warm` fails and leaves that directory in place. The write
policy stays in force.

A fork can restore several caches from different commits. Each tracked source
file then gets the oldest timestamp that is correct for all of them: older than
the outputs of each cache whose commit has the same file, and newer than the
outputs of each cache whose commit has a different file. When no timestamp meets
both conditions, the file keeps its new timestamp and the affected caches
rebuild. Dirty files and files that differ from the commit keep their new
timestamps.

Probes run from the selected checkout. Graph adapters include all available
C and C++ drivers (`clang`, `clang++`, `cc`, `c++`, `gcc`, `g++`) and Chromium's
Clang and Rust revision files. Updating an unused driver can cause a cold
build. Put the intended tools on `PATH`.
A moved Siso build needs `siso fs relocate`. If this command or a format
check fails, the cache report gives the reason. Layr does not fetch checkout
dependencies or run project hooks.

`layr-cc` accepts simple UTF-8 response files (`@args.rsp`).
It preprocesses each response-file invocation before reusing an
object. For Direct Mode hits, the cache adapter traces the compiler's real
search paths (`-v -dI`) and expanded includes during preprocessing (covering
system headers, `CPATH`, quote vs angle search order, `#include_next`, and
Apple frameworks). On a repeat build, it checks for newly
available headers and framework bundles,
changed symlink targets, directory-vs-file replacements and edits to any
dependency before restoring the
object and its dependency file. Header maps, macro-computed `__has_include`,
`__has_embed`, unsafe token pasting
and incomplete search traces still require preprocessing. Layr hashes the
source and all included headers, since preprocessing can lose column
positions used by the compiler. Layr caches only recognized C/C++ options
that produce one object and an optional dependency file. Other modes such as split DWARF go to the compiler.
The compiler receives the original arguments. Nested files, quoting or escapes
and more than 4 MiB of response text bypass caching.
`-W` warning flags, `--gcc-toolchain=<dir>` (preprocessed hits only, since Clang
selects the highest GCC version under the root dynamically),
`-fno-unique-section-names`, `-faddrsig` and `-Wa,--crel` (plus `--no-crel` and
`--allow-experimental-crel`) are supported; other `-Wa,`, `-Wl,` and `-Wp,`
options are not. Each supported flag is part of the cache key as written. For
`--warning-suppression-mappings=` and `-fsanitize-ignorelist=`, the key holds
the file contents. `-mllvm` is supported only with LLVM options that Layr knows (including
`-pgo-cold-func-opt={default,optnone,optsize,minsize}`). Clang ThinLTO and
whole-program devirtualization flags (`-flto`, `-flto=thin`, `-flto=full`,
`-fno-lto`, `-fsplit-lto-unit`, `-fwhole-program-vtables`,
`-fforce-emit-vtables`, `-fvirtual-function-elimination`, `-funwind-tables`,
`-fno-module-local-hints`) are cached. Distributed ThinLTO backend compiles
(`-fthinlto-index=`) are cached under `tlto:` keys by parsing the index's
`MODULE_STRTAB_BLOCK` directly from the `.thinlto.bc` bitcode (without relying
on `.imports` files), verifying that the primary input spelling is present,
hashing every imported bitcode module in sorted order, rechecking all inputs
and any `-fprofile-*` files (both metadata `FileStatKey` including symlink
ancestors and content digest) before storing, validating object headers on store
and restore, and keying the full expanded argument list plus `cwd` on
COFF/CodeView targets (defaulting to the compiler's `--version` `Target:` line
when no target flag is passed, and failing closed to CodeView when absent;
passing through on malformed indices or incompatible flags).
Projects that need additional deterministic single-token flags may opt them in
under `[action_cache] allow_flags = [...]` in tracked or project-local
`layr.toml` (soundness-hazard flags such as sidecar outputs, config files,
plugins, or coverage options are always rejected). Local action-cache storage
is unlimited by default when global `defaults.cache_limit_gb = 0` (the
default). When a positive `defaults.cache_limit_gb` is set, it falls back to
`4096` MiB unless overridden by `[action_cache] max_mb` (`0` disables) or the
`LAYR_ACTION_CACHE_MAX_BYTES` environment variable, without evicting workspace
build caches.
Objective-C sources (`.m`, `.mm`) are cached with `-fobjc-arc`, `-fno-objc-arc`,
`-fobjc-arc-exceptions`, `-fno-objc-arc-exceptions`, `-fobjc-weak`, `-fblocks`
and `-x objective-c` (also written `-xobjective-c`). `-Xclang` accepts
`-sys-header-deps` (adds system headers to the `-MMD` depfile). Projects that
use built-in Clang AST/diagnostic plugins (compiled into `clang`, without
`-Xclang -load`) may declare their names under `[action_cache] clang_plugins =
[...]` in tracked or project-local `layr.toml`. Opting a plugin in asserts that
it is read-only, deterministic, and depends only on the source/headers, compiler
binary, tracked codegen environment variables, and regular files named directly
by its `-Xclang -plugin-arg-<name>` values (no directory scanning, nested config
includes, extra environment variables, or side-effect outputs). Layr keeps the
exact plugin argument text in the key, content-hashes any regular file named by
the full value or a suffix after `=`, rechecks those observations before storing
a miss, and bypasses caching when a candidate path is a directory, non-regular
file, unreadable, or inaccessible (like source files and headers, plugin input
files are assumed not to be mutated and reverted in place during a single
compilation). Undeclared
plugins, `-Xclang -load`, and other `-Xclang` arguments bypass caching and name
the argument in the passthrough reason. A compiler invocation can bypass the
object cache while the build directory stays warm.

`layr sys stats` (or `layr cache stats`) shows the number of uncached commands, the most frequent
reasons (for example `unsupported flag -fexample`), and the count and concise
most recent reason for attempted remote action-cache RPC failures (peers skipped
during offline backoff do not increment `remote_errors`). Pass `--reset` to zero
the hit/miss/passthrough counters and clear `last_remote_error`. The counts are also in
`action_cache_stats.json` and in `layr sys stats --json`. Set `LAYR_CC_EXPLAIN=1`
to make `layr-cc` print `layr-cc: passthrough: <reason>` on stderr for each
uncached command. `layr-cc --version` prints the Layr version, and
`layr-cc --help` prints the usage.

## Cache limits and cleanup

Without per-cache limits, Layr runs automatic reachability GC for line-owned
caches after saves without limits, during `layr sys gc`, and when the host
reaper runs. Reachability GC keeps entries reachable from open or archived
lines, `main`'s immediate parent commit (1-step rollback), active `_unpacked`
leases, and entries created or used within the grace period (`10 minutes`
default for `layr cache save`, `layr cache gc`, and the host reaper; `1 hour`
default `--grace-secs 3600` for `layr sys gc`). Because `cache_entries` has no
separate external-origin column, reachability GC preserves entries whose commit
OID is absent from Layr's `commits` table (the typical case for external
`--workspace` saves from commits outside Layr), whereas a `--workspace` save
for a commit already present in Layr's `commits` table follows the same
reachability and grace-period rules as line-owned entries. Preserved entries
are removed only by explicit per-cache limits, `--max-gb` / `--max-cache-gb`,
or explicit prune/delete. Set explicit limits
for a cache when you want history or size caps:

```toml
[caches.cargo]
path = "target"
adapter = "cargo"
history = 3     # keep the 3 most recently used entries per platform
limit_gb = 50   # keep this cache's entries under 50 GiB
```

The project-local `<home>/projects/<project>/layr.toml` can set the limits
alone for a cache that the tracked `layr.toml` declares. Such a table without
`path` may contain only `history` and `limit_gb`:

```toml
[caches.cargo]
limit_gb = 50
```

After a successful `layr cache save <name>`, Layr applies the limits of that
cache to its entries. It never evicts the entry just saved or an entry used in
the last 10 minutes (by `last_used_at`, which a restore sets when it starts).
Other caches, the action cache and the live caches of lines are not changed.
Each evicted entry is printed with its reason (`history` or `limit_gb`).
`--json` has the same data in `eviction`. Stored objects are freed by the next
`layr sys gc`.

A restore holds a shared lock on `caches/_unpacked/<tree>.lock` while it reads
the unpacked tree. Eviction, `layr cache gc` and `layr sys gc --max-cache-gb`
skip a tree in use and print `in use, skipped: _unpacked/<tree>`. A later run
removes it.

`layr cache sweep` and `layr sys gc` also remove state that finished runs left
behind: `caches/run-X`, `vfs-state/run-X` and `git/run-X.git`. A directory is
removed only when all of these are true:
- `runs/run-X` does not exist;
- no process holds the run lock `runs/.run-X.lock`;
- the directory is older than the grace period (`--grace-secs`, default 3600);
- no visible process has its current directory, its executable or an open file
  in it (on Linux, also a mapped file).

Each removed or skipped directory is printed with its size or its reason.
`layr cache sweep --dry-run` lists them and removes nothing.

## Rebase conflicts

By default (ADR-0004), `layr git rebase` never stops on a conflict. It records
the conflicted files, with markers, in the rebased commits, moves the line and
exits with code 0. The output says `with conflicts in: <files>`, and `--json`
sets `has_conflicts`.

To stop instead, use `layr git rebase <onto> --stop-on-conflicts`. To make
this the default for a project, set it in `layr.toml`:

```toml
[rebase]
stop_on_conflicts = true
```

With this setting, `layr git rebase` and `layr land --rebase` stop at the first
commit with new conflicts. The command exits with a non-zero code and names the
commit and the files. The line head and its files do not change. Conflicts that
were already in the target or in the rebased commits do not stop the rebase.

`layr git cherry-pick`, `layr git revert` and `layr git stash pop` use the same
setting, and accept `--stop-on-conflicts` too. When they stop, they create no
commit and write no file, and stash pop keeps the stash. With `--json`, a stop
prints an object with `stopped`, `has_conflicts` and `conflicted_paths`, and
the command still exits with a non-zero code.

To keep conflicts for one command while the setting is on, pass
`--no-stop-on-conflicts` to `layr git rebase`, `layr git cherry-pick`,
`layr git revert` or `layr git stash pop`. The command then records the
conflicts with markers and prints `conflicts committed in: <files>` (stash pop:
`conflicts written in: <files>`). With `--json`, the result has
`stopped: false`, `has_conflicts: true` and `conflicted_paths`. The two flags
together are an error. `layr land` has no such flag: it never lands conflicts.

### Union merge for append-only files

A file with `merge=union` in `.gitattributes` merges like Git's union driver,
for pure insertions only. Example:

```gitattributes
docs/decision-log.md merge=union
```

When both sides inserted lines at the same place, the merge keeps the target's
lines first, then the incoming lines, without conflict markers. If both sides
also changed existing lines of the file, the file is a normal conflict. Rebase,
`land`, `land --rebase`, cherry-pick, revert and stash pop print one line per
file, for example `union-merged: docs/decision-log.md (1 region)`. The merge
queue prints the same lines for each merged change. With `--json`, the result
has the same list in `union_merged`. A union-merged file is not a conflict, so
it does not stop a rebase with `stop_on_conflicts`.
Layr reads the `merge` attribute from every `.gitattributes` in the target tree
(rebase, `land`, merge queue), or in the line's own tree (cherry-pick, revert
and stash pop).
Deeper files win over shallower ones, and later lines win over earlier ones.
Other merge drivers and other attributes are not supported.

`close` and `land --close` use the same ignore rules as `status` on native and
FUSE lines. Ignored untracked files, including an ignored `.env`, are discarded
with the line. Unsaved tracked and private changes still prevent closing.

Each project registers its lines under `common.git/worktrees/<storage-id>`.
Git sees the HEAD, index and reflog of each line even while it is archived or
offline. Layr locks each registration to protect it from `git worktree prune`.
Branches, remote refs and stashes are shared. Cache exclusions and fsmonitor
settings belong to each worktree. A native checkout uses a `.git` file.
LayrFS exposes a managed symlink to the registration.

Legacy per-line `.git` mirrors and pre-v23 SQLite schemas are retired: Layr
fails closed with migration instructions rather than silently modifying an
unmigrated project. Use `layr sys doctor` to inspect store and schema status;
to upgrade an unmigrated project without downgrading your installed `layr`, run:

```sh
layr sys update --version v2.23.0 --target /tmp/layr-2.23.0 \
  && /tmp/layr-2.23.0 sys migrate-git --apply \
  && rm /tmp/layr-2.23.0
```

Scripts that
resolve the checkout root should use `git rev-parse --show-toplevel` rather
than taking the parent of `git rev-parse --git-common-dir`.

## Workspaces on macOS

Mount the project with the updated LayrFS extension to create live lines
under `<volume>/lines/` and use write policies. Remount at the same path.
If an older extension is mounted, update it or unmount the project
before creating a line. Without a mount, new lines use native directories.
A fork from a line uses its source's storage type. Attached directories
and retained run inputs stay native. A native line cannot enforce a write
policy.

Older versions could expose a second writable copy of a native line on
the FSKit volume. If Layr reports unsaved FSKit edits, copy the changes
out of the volume before closing the line. Closing with `--force` discards
both copies.

## Continuous sync

The local daemon syncs each project that has a remote with `sync = "continuous"`
and a `peer://` URL. It runs a cycle every `LAYR_SYNC_INTERVAL_SECS` seconds
(default 15), and soon after a write in a mounted line.

A cycle does only the work that changed, per project and remote:

- The pull sends the ETag of the last `/meta` reply. If the peer still has that
  ETag, it answers `304 Not Modified`, and nothing is downloaded or applied.
- The push is skipped while the local push snapshot is the same as at the last
  successful push.
- Every 10 minutes, a pair does a full pull and push again.

A peer older than 2.12 sends no ETag, so the pull runs in full every cycle, as
before. `layr daemon status` and `/_host/health` show the counts of the last
cycle and the totals: pairs, `unchanged`, `pulled`, `pushed` and `failed`. Set
`LAYR_SYNC_DEBUG=1` to print one line per cycle on the daemon's stderr. A peer
counts its 304 replies in `layr_peer_meta_not_modified_total`.

Rules for refs that sync receives (since 2.13):

- A pull moves a branch ref (`refs/heads/*`) only forward.
- A push received from a peer never moves a branch ref back to an older
  commit. A peer that has not pulled yet sends such a ref; it is skipped.
- A push received from a peer does not move a branch ref that a local line
  stands on to a divergent commit, unless the line is already at that commit.
  The receiver keeps its ref and logs
  `layr peer: refused ref from peer <name> (<id>) for '<project>': <ref> diverged: ...`.
  A 2.13 sender reports the refusal as a failed cycle, with the ref and both
  commits. An older sender does not see it.
- Other branch refs (copies of lines from other peers) and `refs/remotes/*`
  still take the received value, also when it is divergent.
- Every ref that sync writes gets one `sync` entry in `layr undo --log`, with
  the source and each ref's old and new commit. `layr undo` does not undo a
  `sync` entry.

These rules run on the receiving side. To protect a peer's refs, update and
restart the daemon on that peer. The peers that push to it can stay older.

## Updating the local daemon

Run `layr daemon restart` with the new binary and inspect `layr daemon status`.
On Linux existing FUSE mounts stay with the previous process until closed.
The successor accepts new mounts immediately. The peer listener, compiler
socket and sync move when the old process exits. During that interval
`draining.mounted_lines` lists the remaining mounts and another restart is
deferred. An explicit `daemon stop` shuts down both processes.

During an upgrade, `layr-cc` accesses the cache directly until a
daemon of the same Layr version takes over the compiler socket. If you still
use a 2.9.2 wrapper with an older daemon, set `LAYR_CC_NO_DAEMON=1` for the
build and rebuild any affected targets.

After a stop or crash, startup recovers registered persistent FUSE lines
with their recorded write policy. A missing policy or occupied mount point
leaves the line offline with a diagnostic. Daemons without handoff support
need a one-time maintenance window. Finish active builds before stopping
them and remount legacy lines with their original permissions.

## Building & Testing

```bash
# All crates (macOS arm64 & Linux x86_64)
cargo test --workspace

# macOS FSKit staticlib + Swift 6 shim verification (isolated DerivedData, never touches /Users/igor/Applications/Layr.app)
./crates/layr-vfs-fskit/swift/build-fskit.sh
```

## Local run inputs

`layr run` checks the selected commit. `layr run --work --check test` freezes
tracked and new non-ignored files before queueing. It leaves the source Git
index and HEAD untouched. It runs the files of one line: outside a line folder,
pass `-l <line>`. Save changes to `layr.toml` and upper layers first.
Work attempts neither certify a commit nor publish its caches. A work run reuses
the previous one's build directories only where Layr can watch its writes: on a
native tmpfs workspace each work run starts cold. The JSON
`run` field identifies the attempt, input tree, layer snapshot and whether
the source still matches at completion (`freshness`). Explicit commit OIDs and
refs (such as `refs/heads/main`) do not track a live line, so they report
`freshness: "unknown"` in JSON and omit `workspace=` from the human receipt. A
checkpoint does not advance HEAD.
A named check uses the selected revision's configuration with the project
overrides. A missing definition fails explicitly.

To recover a retained local work input, use `layr fork trial --from run:<id>`
with the full `run.id`. Two forks of that ID start with the same public files,
base revision and accessible committed layers. Each gets its own writable
workspace. The input expires with the report. Access is checked again.
Use `--from-line` to copy live edits, including private ones.

For result reuse, name both `inputs` and `tools` in the check declaration.
List each required tool separately, for example `tools = ["node", "pnpm"]`.
Use `tools = []` only for checks with no versioned tool dependencies.
Local checks with `tools` omit `LAYR_RUN_ID` and `LAYR_COMMIT`. Changes to
the inherited environment prevent reuse, including per-call IDs set by a
client. A persistent MCP process keeps that environment stable. Layr reserves
`LAYR_LEASE_TICKET` for nested commands. Ordinary commands retain both IDs.
Older checks without this declaration run again. A missing or unknown tool
also forces execution. Compatible build caches remain available in either case.

## Background runs

Use `layr run --bg --work --check test` to get an ID after input capture.
A detached local worker shares the regular FIFO lease. Read a page with
`layr run --id ID --cursor 0` and pass the returned byte cursor back for
the next page. Pages carry UTF-8 `log` or raw `bytes` for binary fragments.
Use `--cancel` to stop the queued attempt or its running process group.

To wait for a background run, block on it instead of polling with `sleep`:

```sh
id=$(layr --json run --bg --work --check test | jq -r .id)
layr run --id "$id" --timeout 300
```

`--wait` blocks until the run ends. `--timeout SECS` does the same but
gives up after `SECS`. Both return within milliseconds of completion,
because the waiter sleeps on the worker's file lock and the kernel wakes
it on release. Both print the final JSON report, including for a run that
had already finished. The exit status is:

| Exit | Meaning |
|---|---|
| `0` | The run passed. |
| command's code | The run failed with this code (`state` is `failed`). |
| `1` | The run was `lost`, `cancelled` or hit an `error`. |
| `124` | `--timeout` expired. The run continues; `timed_out` is `true` and `state` is `queued` or `running`. |

A command can also exit with `124`, so read `timed_out` when that matters.
`--cancel` always waits for cleanup, so it rejects `--timeout`.
Pick a timeout below your tool-call limit and repeat the call after `124`.
The `--bg` reply lists this call in `next`. The MCP `layr_run` fields
have the same names without dashes (`timeout` is a number of seconds). A lost worker reports `lost` until GC
removes its unlocked spool. The last 32 completed local attempts share the log retention window,
including foreground, MCP and preview checks.

## Comparing experiments and previewing a merge

A local check can name public files relative to the workspace. Each attempt
collects them before cleanup, including on failure. Such checks always execute.
Only regular files without symlinks or hard links are eligible. Managed cache
directories and paths present before execution are ineligible. Missing or
ineligible outputs are listed under
`output_errors` without changing the exit status.

```toml
[checks.bench]
command = "./benchmark"
tools = []
artifacts = ["out/report.txt"]
metrics = "out/metrics.json"
```

The metrics file is a JSON object up to 64 KiB, for example
`{"p95":{"value":7.5,"unit":"ms"}}`. Use `layr run --id NEW --compare OLD`
for new minus old. Deltas require matching check fingerprints, lease modes and slot counts,
input kinds, exit codes and units. An unknown environment, missing measurement
or unit change yields a status. Read files with
`layr run --id NEW --artifact out/report.txt --cursor 0`. The MCP parameters
are `compare` and `artifact`. When conditions differ, `comparison.differences`
lists the mismatched fields. A fingerprint covers the check, environment,
declared tools and layer context. The report omits environment values.

Comparison uses the full environment by default. For an importer that only
depends on `BENCH_SEED`, add `compare_env = ["BENCH_SEED"]` to the check.
Use `compare_env = []` if no environment values affect the measurement.
The variable names and their values must match, including unset versus empty.
This affects metric comparison only. Checks still receive the same environment
and the full fingerprint governs result reuse.

Use `layr land --preview --json` on a clean source to build a candidate
against the current target. Local checks come from the target configuration.
The preview publishes no check proofs or caches. An unprotected candidate
returns `unchecked`. The returned `apply` arguments pin the source commit
and guard the target with `--expect`. Use `preview: true` in `layr_land` for
the same report.

Direct `land` skips fully confirmed checks. If any required check is missing,
it runs the whole set in order. Only a successful merge publishes the staged
local caches together with the target update. Remote checks run without
saving caches during this step.
