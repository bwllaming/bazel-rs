# Standalone spawns in the persistent execution root (B103)

Code: `src/execroot.rs` (planting, temporaries, `local-spawn-runner.*`),
`src/action/local_execroot.rs` (placing inputs, outputs, verification
records), `crate::action::execute_with_remote_inner` (the standalone branch),
`crate::output_tree` (record v3), `crate::worktree::{workspace,
state_identity}`. Tests: `tests/local_execroot.rs` against the genuine
capture `tests/fixtures/local_execroot` (`capture.py`,
`reference_receipt.json`), `tests/input_modes.rs` (standalone row),
`tests/distinct_inodes.rs`, `tests/hardlink_staging.rs`,
`tests/source_directories.rs`, unit tests in `src/execroot.rs`. Bug row:
docs/OSS_CORPUS.md B103.

## The bug

Genuine Bazel 9.3.1 runs a spawn of the `standalone`/`local` strategy —
`local = True` genrules, the `local`, `no-sandbox` and `nosandbox` tags,
`--spawn_strategy=local|standalone`, `--strategy=M=local`, the fallback when
no sandbox works, `--remote_local_fallback` — in its one execution root
`<output_base>/execroot/_main` (LocalSpawnRunner.java:360-369: the working
directory is the execution root). That root is a symlink forest of the
workspace's top-level entries (SymlinkForest), `external/<repo>` links and
the real `bazel-out/` output tree. bazel-rs ran such a spawn in a fresh
per-action work directory (`<cache>/work/<key>-<pid>-<n>/execroot`) holding
only its staged inputs. bwllaming/code's `src/docker/docker.bzl` genrules
(`local = True`) showed three symptoms:

1. BuildKit's `-f` rejects a Dockerfile that is itself a symlink (a staged
   live source link); genuine's `docker/Dockerfile` is a regular file
   reached through the forest's `docker` directory link.
2. `$PWD` and `realpath` of inputs baked into outputs named the deleted work
   directory.
3. Undeclared reads (`ruff check src/python`) saw only the staged inputs.

## What genuine does (capture)

`tests/fixtures/local_execroot` (genuine 9.3.1, `--batch`, this host; probes
`local = True`, `tags = ["no-sandbox"]` and a plain genrule under
`--spawn_strategy=local`, all three alike):

| question | genuine 9.3.1 |
|---|---|
| `build --nobuild` | plants nothing: the execution root is an empty directory |
| the forest | one link per workspace entry, dotfiles and `.git` included (`.bazelignore`, `MODULE.bazel.lock`, ...); not `bazel-*`, `external`, nor a directory ignored by `.bazelignore` or REPO.bazel `ignore_directories()` |
| `external/` | a real directory of links to the repositories with a package in the closure (here `bazel_tools`, a generated and a local repository; not the unused ones, not `platforms` although it was fetched) |
| local repository | `external/<repo>` → `<output_base>/external/<repo>` → the directory (`rctx.symlink(path, ".")`) |
| generated inputs | regular files at their `bazel-out/` paths, mode 0555, `nlink` 1, distinct inodes for distinct artifacts with one content; `realpath` stays in the execution root |
| tree artifacts | real directories |
| a tool's runfiles | a real `<tool>.runfiles` directory of symlinks: generated files and tree artifacts (one link per tree) to `<execroot>/<exec path>`, sources to the workspace, repository files to `<output_base>/external/<repo>/...`; `MANIFEST` and `_repo_mapping` links to `<tool>.runfiles_manifest` / `<tool>.repo_mapping` beside the tool |
| while a spawn runs | `local-spawn-runner.<random>/work` in the execution root (createActionTemp); concurrent spawns see each other's |
| outputs | removed before the spawn; their directories real |
| `$PWD` | `pwd -P` = the execution root, still there after the build |
| undeclared reads | the workspace through the forest |

## Design (phase 1)

X = `<state>/execroot/_main` (docs/INFO.md, the native output tree).

**Planting** (`execroot::plant`, at `execute.start` of every executing
`build`, `test`, `run`; ExecutionTool.prepareForExecution →
SymlinkForest.eagerlyPlantSymlinkForestSinglePackagePath). Every entry of X
not prefixed `bazel-` that is not the wanted link goes, never following a
link (SymlinkForest.deleteTreesBelowNotPrefixed, :112-120); each top-level
workspace entry is linked (SymlinkForest.symlinkShouldBePlanted, :431-443;
the ignored directories from `.bazelignore` and REPO.bazel, read outside any
recording because a snapshot hit has no repository set). Links already in
place stay: planting is by difference. `external/` goes as a whole and is
planted again as spawns need it (genuine plants the closure's repositories
lazily, IncrementalPackageRoots.plantSingleSymlinkForPackage, and creates
`external/` with the first link). Planting writes
`<state>/execroot/DO_NOT_BUILD_HERE` (the workspace's path), as genuine
writes it into `<output_base>/execroot`; package discovery (`//...`) never
descends into an `execroot` directory holding it, since a native cache may
lie inside the workspace (an earlier `--cache-dir`, another worktree's) and
its forest links the workspace's BUILD files (genuine's output base is never
below the workspace). Temporaries live in
`<state>/execroot/.tmp-<pid>/` (outside X, on its file system); planting
sweeps those of dead processes, `execroot::finish` removes the own one after
the output tree's publication. X on another file system than the cache (an
`--output_base` elsewhere) keeps per-action work directories, as does
`BAZEL_RS_LOCAL_EXECROOT=0`. A planting failure is a warning and keeps them
too (genuine fails the build).

Planting is guarded (review S3, S6):

* only the command holding the output base lock exclusively plants and uses
  X. A command that started before its cache existed took no lock (a
  command failing early creates nothing, docs/COMMANDS.md); it takes it
  when execution starts, without waiting (`output_base::try_exclusive`).
  When the lock file is unusable (a read-only cache, which a command
  started on an existing cache runs unlocked on too), standalone spawns run
  in per-action work directories and the output tree is published as
  before. When another command holds it, that command's standalone spawns
  may be running in X, so this one leaves X alone: no forest, standalone
  spawns in per-action directories, and no output tree publication
  (`output_tree::publish` writes nothing: a link or a store file's hardlink
  dropped at a path such a spawn has just cleared would take its
  `open(O_TRUNC)` writes, through a store inode as root). Two warnings say
  so: `the output base lock is not held (another command holds it):
  standalone spawns run in per-action directories` and `the output tree
  below execroot/ is not updated: another command holds the output base
  lock`. The outputs stay in the cache: `build` succeeds (its `bazel-bin`
  paths show the holder's tree), and `run` runs the program from its
  published cache path, as it always does (the executable and runfiles
  directory of the runfiles tree's cache entry; X never enters its command
  line). Still written, as before: the convenience links' directories
  (`bazel-out/<cfg>/{bin,testlogs}`, made before execution, as genuine's
  OutputDirectoryLinksUtils.createLink makes them; `mkdir` only),
  `<state>/execroot/DO_NOT_BUILD_HERE` (outside X), and `test`'s testlogs
  links and `coverage`'s combined report (`bazel-out/<cfg>/testlogs`,
  `bazel-out/_coverage`: test actions never run in X and no action output
  lies there, so no standalone spawn writes those paths; the combined
  report reads the coverage files through the testlogs links);
* `<state>/execroot` and X must be real directories (`lstat`), created
  when missing, never through a link, and X must canonicalize to itself;
* nothing of the workspace may lie at or below X, and X may lie inside the
  workspace only inside the cache (`bazel-rs-out`, a `--cache-dir` there) —
  an `--output_base` inside or equal to the workspace keeps per-action
  directories, with a warning.

The prefix of the entries planting keeps is `bazel-` whatever
`--symlink_prefix` says, as genuine's (`getProductName() + "-"`,
ExecutionTool.java:272-277): a custom prefix's convenience links are
planted like any workspace entry.

A command run inside X (`cd bazel-<workspace>`: the forest links the
workspace's MODULE.bazel, so X is found as the workspace) is refused as
genuine refuses it (BlazeOptionHandler.checkCwdInWorkspace, :173-181,
IN_OUTPUT_DIRECTORY, exit 2): `ERROR: bazel should not be called from a
bazel output directory. The pertinent workspace directory is: '<workspace>'`
— the workspace's parent holds DO_NOT_BUILD_HERE (review S5; genuine receipt
`tests/fixtures/local_execroot/in_output_directory.json`).

**Which spawns.** The generic process spawns of `execute_with_remote_inner`
whose strategy resolves to `standalone` (any of the triggers above), not
path-mapped (those cannot run standalone), not workers or Java spawns.

**Placing inputs** (`local_execroot::materialize_inputs`). Sources need
nothing: the forest reaches them. For the rest, each X path is placed once
per command (a per-command done-set; striped per-path locks; what a runfiles
directory or an alias names is placed first, so no lock is held while taking
another):

* a generated file: a hardlink of its store file (a temporary renamed into
  place; an existing X file is never opened for writing). Distinct artifacts
  with one content get distinct inodes: the first artifact of a content
  placed by the command gets the blob `cas/<digest>-<mode>`, the `n`th
  further one the distinct copy `cas/<digest>-<mode>.<n>` (ordinals per
  command, as staging's "Distinct artifacts, distinct inodes",
  docs/HARDLINK_STAGING.md). A path already holding the chosen inode is kept;
* an `actions.symlink` alias: a link to its target's X path (or to the
  source/tree file it names), as genuine's SymlinkAction links the target's
  execution root path;
* a tree artifact: a REAL directory of its files' store inodes, sealed
  (0555) once in place like the published tree (B102: `find` does not
  descend a starting-point symlink); kept when it holds exactly those inodes;
* a tool's runfiles (`ActionExtra::runfiles_roots`, the shared input groups
  that are runfiles trees, set by the scheduler): a real directory of links,
  generated entries to `X/<exec path>` (the artifact placed there first),
  sources to the workspace, repository files into the repository's directory
  — at their own runfiles path, so a repository's relative link stays a link
  in the chain — and empty files; kept when it holds exactly these entries;
* `external/<repo>`: a link to the directory the spawn's inputs come from:
  the published tree in use (`<cache>/repositories/direct/trees/<identity>`,
  not the slot, which another worktree may re-point), a mutable slot
  (self-referencing and written-into repositories), the embedded tools'
  tree for `bazel_tools` (genrule's compiled-in setup script).

* producer siblings (B51): every other output of the actions that
  produced the spawn's generated inputs, at its exec path (a file as the
  published inode, a tree as a real directory, a symlink with its text),
  unless this command placed something there — genuine's execution root
  holds every output of every action that ran, and a tool may read a
  sibling it was not given. Undeclared: never keyed or verified.

A placement recorded earlier in the command is taken again only while X
still shows it (review S2): a file the same device, inode and state, a link
the same text, a runfiles directory the same device and, for every
directory of it (the placement and each subdirectory), the same inode and
modification time. A tree artifact is taken again by its directories alone
(the same device, inode, modification and change time for each, never
opened through a link) once it is settled: its files are not read again
before the spawn, but each is checked after it, against its state at
placement (below). The change time catches a file replaced or removed
and the directory's modification time put back (`cp -a`, `rsync -a`,
`tar x`: no process can set a change time; review NIT 3). A
spawn may replace its own input in X (`sed -i`, `mv` over it) or add a file
anywhere in a placed tree or runfiles directory: its directory's time moves,
the check after that spawn finds the store files unchanged, and the next
spawn needing the input gets it placed again instead of the replacement or
the addition. A tree file changed in place (`chmod` and a write: no
directory moves) is caught by the check after every spawn that reads the
tree — the spawn that changed it when it declares the tree, otherwise the
next one reading it (`input dependency <path> was modified during
execution.`, the damaged store file removed): no spawn succeeds on a tree
file whose state (inode, size, mode, modification time) changed since it
was placed. Such a placement is marked damaged: every spawn that took it
reports the file too — its own check may no longer see the change once the
store file was removed and made again as another inode by a later
placement (review NIT 4) — and it is never taken again.

*Settled* (racy git): a change within the timestamp granularity of a
directory's recorded times need not move them. Until a check finds every
directory's modification and change time at least the racy margin old
(2 s, `crate::digest_memo::RACY_MARGIN`, on a filesystem stamped by this
host's clock) and the whole placement unchanged — directories and every
file's state — each check reads the files too; from then on a change of
any entry stamps later times than the recorded ones. A tree placed by this
command (its directories just made, moved and sealed) settles at the first
check 2 s after; one kept from an earlier command can be settled at once.

A re-placed directory is swapped in in one step (`renameat2`
RENAME_EXCHANGE, macOS RENAME_SWAP; moved aside where the filesystem cannot
swap): a spawn reading it meanwhile finds the old placement or the new one.
The old one stays in this process's temporaries (`<state>/execroot/.tmp-<pid>`),
so a spawn whose working directory or open directory is in it keeps its
entries (review SHOULD-FIX 2): only a spawn that started before the swap
can be in it (any later lookup finds the new one), and only while it runs.
Spawns in X and swaps share one generation counter
(`local_execroot::Generations`): when a path is placed again, its earlier
leftovers retired before every running spawn started are removed — the
newest is always kept — so a tool that dirties its own runfiles directory
on every run (Python's `__pycache__`) leaves only what running spawns may
use (P11 NIT). The rest goes with the temporaries at the end of the
execution phase (`execroot::finish`; swept by the next command after a
kill). A leftover's files are links of store files, which the collection
keeps while they have other links. A process a spawn leaves running after
its action ended is not counted: a later placement of the path may remove
its working directory.

An input X cannot present (none known) falls back to a per-action work
directory for that spawn (`PERF-STAGE local-execroot ... fallbacks=<n>`;
`BAZEL_RS_DEBUG_LOCAL_EXECROOT=1` names the place).

**Verification without staging**, with the existing messages (`input '<path>'
changed while it was being staged`, `input dependency <path> was modified
during execution.`): a source is checked like a live source link
(docs/INPUT_MODES.md) without the link — the keyed size, mode and content at
placement, the same inode and state after the process; one modified in the
last 2 s (or on a filesystem stamped by another host's clock) is hashed
again after the process instead; a repository file like a tree link; a
generated file by its X inode (the store file is removed when it changed); a
file X presents elsewhere than the key read it (the embedded tools' copy of a
compiled-in input, a repository link) by its content where X presents it.
Source directories are read again after the process. Undeclared reads are
not keyed, as in genuine.

**Concurrent changes of sources** (review S1, S4). X can only present the
live source, so a source that is not the keyed file when the spawn is placed
— or after it ran — does not fail the action: like genuine (which runs the
spawn with the live file and, under the default
`--guard_against_concurrent_changes=lite`, RemoteOptions.java:463-476, only
skips the upload of a result whose main-repository source changed), the
spawn runs and its result is used by the command, but never persisted: the
entry gets the transient manifest format (not reused by later commands) and
is not written to the disk or remote cache. When such a write was due,
genuine's warning is printed (RemoteExecutionService.uploadOutputs,
:1772-1785): `WARNING: <label>: Skipping uploading outputs because of
concurrent modifications with --guard_against_concurrent_changes enabled:
<execution root>/<path> was modified during execution`. This covers
live sources (and files of local repositories outside the cache): their
keyed size, mode and content at placement and their state after the process
(an unsettled one hashed again). A source the spawn reaches through a link
— of the workspace (`src/link -> real.txt`) or a directory link
(`third_party -> vendor/v1`) — must also resolve (`canonicalize` of its X
path) to the file the key read, at placement and after the process; only
link-reached sources pay for it. Generated and store inputs keep failing the
action when damaged (`input dependency <path> was modified during
execution.`, the store file removed).

**Outputs** (`prepare_outputs`, `relink_published`). Before the spawn every
declared output is removed from X (AbstractAction.deleteOutputs,
:438-470) — an earlier build's output there is a hardlink of a store blob,
which a rerun as root (Docker) would otherwise write through — its
directories are made real, replacing a symlinked ancestor such as an earlier
output tree's tree or runfiles link (ActionOutputDirectoryHelper
.forceCreateDirectoryAndParents, :147-229), tree outputs are created, and
parameter files are written atomically (VirtualActionInput
.atomicallyWriteRelativeTo). After success the outputs are published from X
as before (`publish_file`/`publish_tree`), then put back in X: a file as the
published inode, a tree as a real directory of the published inodes, a
symlink with its text. A tree the spawn left read-only (`chmod 555 "$1"`,
a `cp -R` of a read-only tree without files) is made writable for its owner
by the walk before it moves out of X, then sealed in the cache and again in
X (B112, docs/HARDLINK_STAGING.md "Read-only output directories"); an
output or placement replaced or removed later is made writable first, never
through a link. A failed spawn leaves X as the process left it (a read-only
tree included: the next run's `prepare_outputs` removes it). X is never
stashed for reuse (`reusable = false`); `--sandbox_debug` does not apply.

**Keys.** A `local`/`no-cache` action (`!may_be_cached`: it never reaches a
shared cache), and one tagged `no-sandbox`/`nosandbox` (its own property
runs it standalone), frames the workspace's state directory
(`local-execroot-v1`): its outputs may hold X's path, and the native cache is
shared by every worktree, where genuine's action cache is per output base.
Other keys, the REAPI key and aquery's are unchanged; the strategy never
enters a key, so an action run standalone by `--spawn_strategy=local`,
`--strategy=M=local` or the sandbox fallback is shared across worktrees:
worktree B may get outputs naming worktree A's X — as genuine shares such
results through `--disk_cache` (declared below).

**The output tree** (docs/INFO.md "The output tree"). Record version 3 adds
`EntryKind::Tree`: a real directory a standalone spawn placed (a tree
artifact, a tool's runfiles directory) is kept by the publication after the
graph, and so is a distinct-inode copy of a file. A recorded tree is never
kept by its record alone (review S7: its source path does not tell a tree
republished under the same key, nor files added to the directory): the next
build's publication links it anew unless that build placed it. Anything
this command did not place is linked as before (and a real directory there
replaced). `replace_entry` removes a directory without following links,
read-only directories made writable first.

**Concurrency.** The exclusive output base lock (docs/COMMANDS.md, 0.5.26)
gives one command per workspace in X (a command that started before its
cache existed and finds the lock held leaves X alone: Planting, above);
within it the done-set and striped locks
serialize the placement of each path. A program started by `run` that runs
bazel in its workspace (the lock is released at exec) re-plants by
difference.

## Walkers never follow X's links

X links into the workspace and the repository store, so everything that
walks `<state>` or X must not follow links: the cache's collection (sizing
by `DirEntry::metadata`, removal by `remove_in_place`, both `lstat`-based),
`clean`/`--expunge`/`--async` (`output_base::remove_tree`), the output tree
(`dir_stamps` opens with `O_NOFOLLOW`; `replace_entry` now uses
`remove_tree`), the deleted-worktree sweep (the collection's trash), the
digest memos (X is `Area::Transient`: nothing below it is recorded), the
analysis snapshot and `affected` (they never read X), globs (they skip
`bazel-rs-out` and the convenience links; X has no `bazel-*` link, so the
default cache inside the workspace forms no cycle), package discovery
(skips a marked `execroot`, above; `tests/loading.rs`'s two caches inside one
workspace found the forest's root as a package before the marker). Test
`clean_and_gc_never_follow_the_execution_root_s_links`: a deleted
workspace's state whose `external/bazel_tools` links the embedded tools'
70 MiB tree is sized under 1 MiB and swept without touching the tree, and
`clean` in all three forms keeps the workspace's files. The collection never
removes `cas/` blobs X hardlinks while their inode lives (X keeps the
inode); a tree an `external/` link names is used by the command that planted
it, and a link that dangles after a later collection is planted again by the
next spawn that needs it.

## Differences that remain (declared)

* `external/<repo>` and repository runfiles link into the native repository
  store (`<cache>/repositories/...`, docs/REPOSITORY_SLOTS.md), not
  `<output_base>/external/<repo>`; a `local_repository` is a published tree
  natively, so `realpath` of its files is the tree's, not the directory's.
* `external/` holds the repositories of this command's standalone spawns'
  inputs (genuine: every repository with a package in the closure).
* Generated inputs share their store inode (`nlink` > 1, distinct copies for
  distinct artifacts); X's files are read-only store inodes.
* A tool's runfiles directory has no `MANIFEST` (native tools have no
  runfiles manifest); the runfiles links of an alias chain name the final
  artifact's X path.
* `build --nobuild` leaves no execution root (genuine: an empty one).
* `local-spawn-runner.<n>` uses a process-unique number (genuine: random).
* Cacheable standalone spawns (`--spawn_strategy=local`, `--strategy=M=local`,
  the sandbox fallback) are shared across worktrees by their key: worktree B
  can get outputs naming worktree A's X, as with genuine's `--disk_cache`.
  `local`, `no-cache`, `no-sandbox` and `nosandbox` actions are per worktree.
* A process running as root that writes into an undeclared X entry (a
  generated file another spawn placed, a published output) or into
  `external/<repo>` writes into a shared store inode (a blob, a sealed tree
  file); the damage is caught the next time the file is used (the store's
  checks). `external/<repo>` is read-only for other users (sealed trees),
  where genuine's is writable.
* An older binary sharing the state reads record v3 as no record (one full
  publication) and, removing a sealed (0555) tree directory with
  `fs::remove_dir_all`, warns `the output tree below execroot/ is
  incomplete` until a new binary runs.
* On macOS every source takes the unsettled path (the local-clock check is
  Linux-only), so it is hashed again after each standalone spawn (a cost,
  not a difference).

## Phase 2 (not done)

Tests under `--spawn_strategy=local` (their working directory is the test's
runfiles tree in X: needs real runfiles directories in X, together with
B101's redo), persistent workers and Java spawns keep today's per-action
work directories (a worker's own working directory, docs/PERSISTENT_WORKERS.md).
Sandboxed spawns are unchanged here (the staging cost of large sandboxed
actions, item 8 of the design: P12, docs/HARDLINK_STAGING.md "Staging at
scale (P12)").

## Cost

A `local = True` genrule reading 9,000 sources and 1,000 generated files
(fast release build, `--jobs=8`; before = `BAZEL_RS_LOCAL_EXECROOT=0`):

| case | input staging | build wall |
|---|---|---|
| per-action work directory (9,000 live links, 1,001 blobs) | 0.20–0.24 s | 745–879 ms |
| X after `clean` (1,000 files placed) | 0.073–0.074 s | 530–551 ms |
| X warm (1,000 files kept) | 0.049–0.053 s | 427–515 ms |

`PERF-STAGE local-execroot <s> spawns=<n> files=<n> kept=<n> links=<n>
trees=<n> runfiles=<n> fallbacks=<n>` under `BAZEL_RS_TIMING`.
`PERF-STAGE local-execroot-parts` breaks it down (cumulative seconds and
calls per part: `tree_lock` waiting for a tree's stripe, `tree_check_settled`
/ `tree_check_unsettled`, `ensure_blob` / `ensure_copy`, `lock_wait` over
every stripe, ...; the copies created and the records' estimated bytes).

### Placement at scale (P11)

bwllaming/code's `//src/python/... //src/ts/...` cold under
`--spawn_strategy=local --jobs=8` (25,260 actions, 13,507 standalone spawns;
fast release builds; alternated runs, fresh caches; placement = the
cumulative `PERF-STAGE local-execroot` over the 8 job threads; the host's
other load varies between runs):

| | main | P11 |
|---|---|---|
| placement | 365.5 / 398.9 / 537.8 s | 130.0 / 133.4 s |
| wall | 383.4 / 406.7 / 428.8 s | 347.0 / 349.0 s |
| waiting for placing stripes | 207 / 226 / 320 s | 41 / 43 s |
| tree consumers' checks | 80 / 82 / 128 s (1.67 M file stats) | 34 / 34 s: 0.5 s for ~15,500 settled checks (directories only), 0.95 s for ~4,550 checks within the racy margin of a placement (files too), the rest waiting for a tree another spawn places |
| distinct-inode copies (260,312) | 112 / 120 / 164 s | 58 / 59 s |
| per-command records | ~0.18 GB (a path per placed file and per ordinal) | 0.07 GB |

Where main's time went: a placed tree's every file was stat'ed for every
spawn reading it (by its whole path: path walks serialize across threads
on an overlay filesystem); every tree file of a duplicated content got a
distinct-inode copy — all of them 0555, so copied twice, the second time
under the exclusive spawn lock, with a fresh zeroed MiB per copy; the
placing stripes (64) were held across those copies; each repository input
re-checked its `external/<repo>` link; every output's every ancestor was
inspected; two `canonicalize` per repository runfile; ordinals scanned a
list per content.

What P11 changed (the checks of reviews S1, S2, S4 kept):

* A placed tree is a compact record (`local_execroot::PlacedTree`: a names
  arena, each directory's inode, modification and change time, each
  file's store file and state) and is taken again by its directories alone
  once settled (above: directories' times at least the racy margin old).
  Its files are checked
  after each process, each against its state at placement
  (`check_staging`, the blob rule of `check_staged`, through each
  directory opened once): S2's in-place change is still found — after the
  reading spawn instead of before it, failing it instead of placing the
  tree again; a replacement or an addition still moves a directory. Each
  spawn checks a tree once.
* Copies: one verified copy, sealed under the exclusive spawn lock only
  when a process start overlapped its write (`spawn_lock::seal_if_spawned`,
  as downloads and extractions do); a per-thread buffer.
* Ordinals O(1), keyed by 128 bits of the artifact path's SHA-256.
* 1,024 stripes; a repository's link checked once per spawn; a directory
  made real once per placement, preparation or relinking; producer
  siblings under one lock; a runfile that is the keyed file itself is not
  resolved again.

The same subset under the default strategy (one run each, fresh caches):
wall 374.5 s (main) / 356.5 s (P11), sandbox staging 105.5 / 90.4 s (the
copies' change), the placement of its 5,957 standalone spawns 29.1 /
11.0 s; both builds succeed. Warm (the second build of each cache: 7
spawns, the subset's known local-strategy failures, place 907–1,300
trees): placement 20.4 → 10.4–14.8 s, wall 42.4 → 39.4–41.4 s.

What remains is mostly the cold cache's 260,312 distinct-inode copies
(`cas/<digest>-<mode>.<n>`, ~250 µs each: one directory, contended) and
waiting for them: X needs one inode per distinct artifact, and
rules_js's package trees repeat their files across configurations and
packages. They persist in the cache: a cold X on a warm cache creates none.

Peak RSS: the largest process of these builds is either bazel-rs during
loading (3.8–4.1 GiB, before any spawn) or the `src/ts/neui` client build
tool (a node process, 3.4–4.9 GiB from run to run, both binaries); the
canary's "+0.7 GB" (RUSAGE_CHILDREN's maximum) was that tool, not
placement.
