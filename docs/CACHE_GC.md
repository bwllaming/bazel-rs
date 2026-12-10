# Garbage collection of the native cache

Code: `src/cache_gc.rs` (options, the cache lock, last-use recording, the
end-of-command trigger, `bazel-rs gc`), `src/cache_gc/collect.rs` (scan,
policy, removal, the size index). Hooks: `src/action.rs` (`read_manifest`),
`src/test_runner.rs`, `src/materializer.rs` and `src/repository_ctx.rs`
(download cache hits), `src/observed_fs.rs` and `src/repository_store.rs`
(repository trees used), `src/snapshot/hit.rs` (trees of a snapshot hit),
`src/main.rs` (install, finish, the `gc` command), `src/rc_options.rs`
(options). Tests: unit tests of both modules, `tests/cache_gc.rs` (CLI).

The native cache only grew: action entries, CAS blobs and their distinct
copies, repository trees, downloads, test results, the state of deleted
worktrees and the temporaries of killed processes stayed until the cache
directory was deleted (~/code's `bazel-rs-out` reached 30 GB; private
benchmark caches 60–125 GB).

## Genuine Bazel 9.3

* **Disk cache** (`--disk_cache`): `DiskCacheGarbageCollectorIdleTask` runs
  `DiskCacheGarbageCollector` once the server has been idle for
  `--experimental_disk_cache_gc_idle_delay` (default `5m`), when
  `--experimental_disk_cache_gc_max_size` (bytes, `K`/`M`/`G`/`T`) or
  `--experimental_disk_cache_gc_max_age` (a duration) is set — both default
  to `0`, off (RemoteOptions.java:409-447, RemoteModule.java:511-514). It
  lists every file, sorts by mtime (the cache touches entries it serves),
  deletes the oldest until the size is under the limit and everything older
  than the age, skipping a file whose mtime changed since the scan (a
  concurrent hit), under the exclusive non-blocking lock `gc/lock`
  (DiskCacheGarbageCollector.java:68-116, 184-214, 283-310).
* **Repo contents cache**: entries unused for
  `--repo_contents_cache_gc_max_age` (default `14d`; `0`: only duplicates)
  are removed after `--repo_contents_cache_gc_idle_delay` (`5m`) of
  idleness. Every command holds `gc_lock` shared; the collector takes it
  exclusively without waiting ("someone will come along later"), renames
  garbage into `_trash` and empties the trash after releasing the lock, so
  an interrupted collection is safe (LocalRepoContentsCache.java:62-78,
  187-275; BazelRepositoryModule.java:407, 414-419, 734). A hit touches the
  entry's recorded-inputs file (`CandidateRepo.touch`).
* The repository (download) cache and the output base are never collected.

## Native: one cache, one collector

The native cache is an output base, a disk cache, a repo contents cache and
a repository cache at once, shared by every worktree of a repository
(docs/WORKTREES.md), with no server. So:

* **The lock.** Every command takes a flock of the cache directory itself
  shared as soon as it knows its cache and holds it until it exits
  (`cache_gc::install`; a note is printed only if it waits more than a
  second for a collection). Locking the directory creates nothing: a
  command that fails before it writes leaves no cache (genuine's
  `gc/lock` would). A cache that does not exist yet holds nothing to
  protect and is not locked.
* **When.** At the end of a command (`cache_gc::finish`, after the
  progress display ended, also after a failure; not before `run` execs its
  target), when the last collection (the modification time of `gc/stamp`;
  for a cache never collected, the cache directory's birth time) is at least
  the idle delay old, or the last one left work: the command drops its shared lock, takes the
  exclusive one **without waiting** — only when no other bazel-rs process
  uses the cache; otherwise it collects concurrently where that is safe
  (below, "Busy shared caches") — lowers its priority (`nice` +10) and
  collects in bounded time. The idle delay is `--experimental_disk_cache_gc_idle_delay` or
  `--repo_contents_cache_gc_idle_delay` (the smaller when both are given),
  **default 1 hour** (genuine: 5 minutes of server idleness; a command-end
  collection costs 0.5–1 s on a 26 GB cache, so not after every command).
  `BAZEL_RS_CACHE_GC=off` disables automatic collection.
* **`bazel-rs gc [--dry_run]`** (native-only command) collects now, waits
  for the processes using the cache (note printed), has no time bounds and
  prints what it found and freed per category:

  ```
  Garbage collection of /tmp/opencode/gc-measure/cache:
    actions      27832 of 28526 entries, 8.5 GiB of 8.7 GiB
    cas          0 of 184222 entries, 0 B of 6.7 GiB
    downloads    2960 of 2960 entries, 2.3 GiB of 2.3 GiB
    repositories 4109 of 4600 entries, 2.6 GiB of 5.6 GiB
    size budget  10.0 GiB
  Deleted 34901 of 220308 entries, reclaimed 13.5 GiB of 23.4 GiB in 21.62 s
  ```

  Its policy is the one a `build` there would apply: the garbage collection
  options of the rc files' `build`/`common` lines and of its command line
  (other rc options are ignored; other command-line options are an error).
  `clean` (another series) is left to genuine semantics; it may call
  `cache_gc::collect_now` for a `--gc`-like mode later — the name `gc` was
  chosen so the two never collide.

### Options and defaults

All five genuine options are accepted by every command (rc files included)
and parsed with genuine's converters and errors (`While parsing option
--experimental_disk_cache_gc_max_age=2x: Illegal duration '2x'.`).

| option | applies to | native default | genuine default |
|---|---|---|---|
| `--experimental_disk_cache_gc_max_size` | everything below | automatic budget | `0` (off) |
| `--experimental_disk_cache_gc_max_age` | action entries, test results, downloads, blobs | `60d` | `0` (off) |
| `--repo_contents_cache_gc_max_age` | repository trees | `14d` (as genuine) | `14d` |
| `--experimental_disk_cache_gc_idle_delay`, `--repo_contents_cache_gc_idle_delay` | the least time between automatic collections | `1h` | `5m` |

`0` switches a limit off, as in genuine. The **automatic budget** is 10 % of
what the cache's file system has available plus the cache's own size,
between **10 GiB and 64 GiB** — the snapshot store's formula
(docs/ANALYSIS_SNAPSHOT.md) with bounds for a whole cache: 10 GiB still holds
a full build of a large monorepo's common targets, 64 GiB keeps a big disk
from filling with years of history (the user's constraint: no endless
growth). On the development host (3.1 TB free) it is 64 GiB; a laptop with
200 GB free gets 20 GiB. Native enables limits by default (genuine leaves its
disk cache unbounded) because this cache is the only place native keeps
anything: without defaults it only grows.

The size budget is soft: it never removes what was used within the **recent
window** (a quarter of the shortest age limit, between a minute and a day:
one day by default), which is also the resolution of last-use times. A build
whose working set exceeds the budget keeps its working set.

### Last use

Recorded on hits, at most once per recent window per entry (once per
command while the cache is under pressure, below), never by a write per
file per run. Action and test marks are set at once, before the entry is
relied on (`cache_gc::note_used`, `note_test_used`: the use protocol
below); tree stamps and downloads at the end of the command on up to 8
threads (`note_tree_used`, `note_used_path`):

| entry | last use | recorded by |
|---|---|---|
| action entry `actions/<key>` | atime/mtime of `manifest.json` | every cache check reads the manifest (`read_manifest` has its stat: one comparison); the access time is set when older than the window (`utimensat`, mtime untouched; relatime does the same on a read), at once, under the entry lock held shared |
| test result `tests/<key>` | atime/mtime of `status.json` | a cached result, at once, under the test lock |
| download `repositories/downloads/<alg>/<hex>` | atime/mtime | a cache hit (genuine `DownloadCache.get` touches it) |
| repository tree (direct, registry, Git, builtin) | mtime of `gc/used/<kind>-<identity>` (an empty stamp) and of its manifest | every materialization or reuse (`observed_fs::repository_tree`, links crossing into it, local trees, executions that kept an equal tree) and every tree an analysis-snapshot hit names or replays |
| CAS blob `cas/<sha256>-<mode>[.<n>]` | ctime (and atime/mtime) | staging hardlinks it, which changes its ctime; a blob used by its path (an embedded input, a stored remote output) gets its access time set once per command |
| worktree state | atime of `gc/worktrees/<state name>` | every command of that workspace |

Tree stamps live outside the trees: a tree's root, manifest and directories
are integrity entries of the analysis snapshot (their stat keys include the
ctime), so touching them would make every snapshot verify the tree again.
The collector reads manifests and pointers with `O_NOATIME`.

### What goes, and what keeps it

* **Action entries** — by age, then by the budget (least recently used
  first). The entry is renamed into the trash: one rename, after which the
  key is a miss and the action re-executes. A hit never follows an entry
  that is gone (entries are published by rename and only ever removed).
* **CAS blobs** — a blob an entry, an output tree or a running action links
  (`st_nlink > 1`) is never removed (that frees nothing). An unlinked one (a
  staging copy of a source, a distinct-inode copy `.<n>`, the blob of a
  removed entry) goes by age and budget by its last use. The blobs whose
  last other link was a removed entry's file are found when the trash is
  emptied (`remove_in_place` notes files of two links) and judged by the
  last use the scan saw before; those freed by a trash an earlier collection
  left count as unused.
* **Repository trees** — by `--repo_contents_cache_gc_max_age` and the
  budget, as a unit: the specification pointers naming the tree
  (`direct/specs/<spec>`, `.ws-<hash>`), the ordinary slots linking it
  (`external/<name>`), the marker and mutable slot of a self-referencing
  repository made for it, the manifest, then the tree (renamed into the
  trash) and its stamp — the parts that make it trusted go first. **Kept
  trees keep the trees their bytes name** (the manifest's `refs`: a GOROOT
  in `go.env`, absolute links): the closure is computed before anything is
  removed. A direct tree that no pointer, slot or marker names (a superseded
  publication; genuine removes duplicates) goes once unused for the recent
  window. Readers validate what they find: a missing manifest or tree is
  re-executed (`try_reuse` → `Invalid`), a snapshot naming it misses
  (integrity lstat), a local repository replay verifies its tree.
* **Downloads** — by age and budget, with their canonical-id markers
  (`download_ids/<alg>/<hex>`). Genuine never collects its repository
  cache; native's is in the one cache, so it is bounded like the rest.
* **Test results** — by age and budget; a missing entry is a cache miss.
* **Always** (whatever the limits): temporaries unchanged for **24 hours**
  — execution roots `work/*`, `tests/work/*`, `repositories/modextwd/*`,
  every dot-named entry (`.tmp*`, `.stage-*`, `.trash-*`) of the stores
  (`actions/`, `cas/`, `tests/`, the tree, manifest, specification and slot
  directories, downloads, `gc/`) —; an entry without its manifest or status,
  a manifest without its tree, a pointer or slot link to no tree, a
  sibling name (`<tree store>/<canonical name>`,
  docs/REPOSITORY_SIBLING_NAMES.md) linking no tree (checked again right
  before its removal: a spawn may have bound it since the scan), a
  marker-less slot directory (each a day old: what a killed process or
  collection left); stamps of trees that are gone; and the **state of a
  deleted worktree**: `gc/worktrees/<state name>` records each workspace's
  canonical path (written by the first command of a workspace); when that
  path no longer exists and its parent does (a removed checkout), the state
  directory `worktrees/<name>-<hash>/` and the record go; when the parent is
  gone too (an unmounted disk?), after 60 days. The record is written at the
  end of a command whose state directory is non-empty. **Explicit output
  bases** (startup `--output_base`, docs/WORKTREES.md): one below
  `<cache>/worktrees/` is recorded under its own name and kept while its
  recorded workspace exists; one outside the cache is never scanned. A
  state directory without a record (written by older binaries, or an
  explicit base no command of this version used) is never removed: only a
  recorded workspace that is gone makes a state garbage.

Never removed: lock files (zero bytes: unlinking a lock another process has
open would let two processes hold "the" lock), the per-worktree state of
live worktrees (snapshots have their own budget; the hidden lockfile, the
test index, the output tree), the digest memo (bounded), the legacy
flat-layout directories (older binaries use them), `repositories/git/`
archives, `builtins/locks`.

### Safety

* **Concurrent processes.** A collection removes trees, downloads and
  temporaries only under the exclusive lock: no bazel-rs process of this or
  a later version is using the cache. Action entries, test results, blobs
  and dead worktree state also go concurrently, under the use protocol
  ("Busy shared caches" below).
  Earlier binaries take no such lock: before removing an entry the collector
  tries its own lock without waiting (`locks/<key>.lock`, test locks,
  publication locks `direct/locks/<id>`, `locks/<id>`, `git/locks/<id>`, slot
  writer locks) and keeps a busy one, and checks that its anchor (manifest,
  status, download) still has the inode and mtime it scanned (like genuine's
  mtime check). Do not run older binaries on a collected cache if you can
  avoid it.
* **Crash safety.** Every removal is one rename into `gc/trash/<pid>-<n>` or
  one unlink, ordered so that a killed collection leaves either a complete
  entry or one nothing trusts (above); the next collection empties the trash
  first and removes the orphans. `tests/cache_gc.rs` kills `gc` (SIGKILL via
  the test hook `BAZEL_RS_CACHE_GC_ABORT_AFTER=<n>`) at each of its first
  removal steps and builds after each.
* **Output tree.** `bazel-bin` links regular outputs by hardlink (they
  survive) and tree artifacts, symlink outputs and runfiles trees by symlink:
  after their entry is removed those links dangle until the next build of
  that target republishes the same path (the key is the same).
* **Running programs.** A program started by `run` (the lock is released at
  `exec`) or from `bazel-bin` uses entries the size budget will not take
  within the recent window; an age limit takes only what is that old.

### Size accounting and the index

An entry's size is the blocks of its files divided by their link counts, so
the entries of the cache add up to what it occupies on disk (an output and
its blob each count half; output-tree links of live worktrees are not
counted). Sizes of entries are computed once and kept in `gc/index2`
(binary: `BZRSGCIX`, version 2, the first 8 bytes of the body's blake3, a
postcard list of (kind, name, anchor inode and mtime, size, refs, the
linked part); version 1, `gc/index`, stays the earlier binaries', so that
neither overwrites the other's; also
the identities pointers name), valid while the entry's anchor keeps its
inode and mtime. An automatic collection sizes new entries for at most
1 s (walks relative to their directories' descriptors); the size budget
waits until all are sized; the stamp records `pending`, and the next
command continues. It empties the trash for at most 1 s before and 1 s
after removing. `gc` prints the time of each phase; automatic collections
do under `BAZEL_RS_CACHE_GC_TIMING=1`.

### Costs (measured, release build, shared 64-core host)

Private cache built with `BAZEL_RS_CACHE_GC=off` on ~/code (f28b185):
`build //src/beyondwork.ai/tools/oauth2token/...`, `//src/ts/...`, then
`//src/beyondwork.ai/{prober,pvcautoscaler,decommission}/...`: 26 GB (`du`),
220,274 entries (28,509 actions, 184,205 blobs, 2,960 downloads, 4,600
trees), 23.4 GiB by the collector's accounting.

| | time |
|---|---|
| first collection (sizes every entry; `gc`) | 5.3–6.9 s |
| a collection with nothing to do (index warm; `gc`) | 0.53–0.89 s (scan 0.53–0.56 s) |
| the first automatic collections on that cache, no index (warm no-op `build oauth2token/...` with a snapshot hit, ~0.3 s alone) | +1.5 s, +1.5 s, +1.0 s (sizing done), then +0 until the idle delay passes |
| warm no-op `build oauth2token/...` (692 hits), automatic collection not due, vs `BAZEL_RS_CACHE_GC=off` | 0.289 vs 0.273 s (min of 4) |
| warm no-op `build //src/ts/...` (24,861 hits), same | 1.612 vs 1.624 s (min of 3) |
| the same TS no-op when every manifest's atime is 3 days old (24,848 touches) | 1.609 s |

**Default policy**: on the cache as built nothing is collectable (everything
used today); with every entry's last use set 20 days back
(`--dry_run`), the default policy removes the 4,600 repository trees
(14 days), 5.6 GiB, and keeps the rest (60 days, 64 GiB budget).
**Budget**: with every last use set 3 days back, then a warm
`build oauth2token/...` (692 hits), `gc --experimental_disk_cache_gc_max_size=10G`
removed 34,901 entries in 21.6 s (`du` 26 → 19 GB; the blobs of the removed
actions were linked the same day — ctime cannot be set back — so they wait
for their own last use to age), kept every oauth2token entry and tree: the
next oauth2token build had 692 hits, 0 executed; `//src/ts/...` re-executed
its 24,861 actions with the same outputs.

## Busy shared caches: hard ceiling, collection under contention, reporting

**Report (bwllaming/code CI, 0.5.16).** One self-hosted runner host grew
`/runner/data01/cache/bazel-rs/ci-cache` by ~380 GB in a day, 180 GB of it
`actions/`. CI passes `--cache-dir=$HOME/.cache/bazel-rs/ci-cache`
(`bin/bazel`); runners `ci03-01`..`04` are several runner instances of one
host sharing that directory, their jobs overlap, and `affected` keeps its
worktrees (and their per-worktree state) in the same cache. Three design
causes:

1. The size budget (10–64 GiB) is **soft**: nothing used within the recent
   window (one day) is removed, and a busy runner's one-day working set is
   far above 64 GiB.
2. Automatic collection needs the cache lock **exclusively, without
   waiting** — no other bazel-rs process may be using the cache at the
   moment a command ends. On a host with four overlapping runners that
   moment rarely comes, and at most one attempt per idle delay is made.
3. It prints nothing unless it removed something, so a CI log never shows
   that it was skipped or why the cache is large.

### The hard ceiling

The **hard ceiling** is twice the size budget (`2 × 64 GiB = 128 GiB` on a
big disk, 20 GiB at the 10 GiB floor; with an explicit
`--experimental_disk_cache_gc_max_size=S`, `2S`; `0` switches both off).
When the cache, after the age limits and the soft budget, is still above
the ceiling, the collection removes least recently used entries **inside
the recent window too**, down to the budget, except what a running command
is using (below). Why `2 ×` rather than `budget + N GiB`:

* it scales with the budget, which already scales with the disk: at the
  automatic budget (10 % of free space plus the cache) the ceiling is 20 %,
  leaving 80 % of the disk to everything else;
* it keeps the soft budget's promise for every working set up to twice the
  budget (a monorepo whose daily set is 80 GiB keeps all of it on a big
  disk, as before); only a cache growing far beyond (CI history, many
  branches) is cut;
* a fixed `N` is either negligible at 64 GiB or large at the floor (`N =
  32` makes a 10 GiB budget's ceiling 42 GiB, 40 % of a 100 GB disk).

Trimming to the budget rather than to the ceiling gives hysteresis: a cache
growing 16 GB/h (the report's rate) crosses the ceiling every ~4 hours, not
at every collection. An automatic collection removes for at most a second:
a trim it leaves unfinished is marked in the stamp (`trimming`) and the
next collections go on down to the budget, also once the cache is below
the ceiling (`trimming on from above the hard ceiling of …`). Within the
window the order is least recently used by the marks below, ties broken as
before (actions, tests, downloads, blobs). Removing an entry counts as
freeing its size plus the other half of every output file it shares with
one CAS blob (`st_nlink == 2`: the blob nothing links then, removed after
the trash is emptied; the index records that part), so the budget is not
missed by removing twice as much as needed.
**Repository trees are never taken within the window**: they are the
toolchains and sources of what was just built, which programs and tools
use through `bazel-bin` and `external/` links, and they are few (one per
repository version). The collection at the end of a command keeps what
that command used — the outputs its user reads next: entries it published
or (under pressure) hit have a mark after its start; the keys it hit while
marks are coarse are kept in memory (8 bytes each) for its collection.

**Pressure.** A collection that finds the cache above the budget after the
soft pass (the window holds more than the budget) writes `gc/pressure`;
one whose soft pass reaches the budget removes it. A command that starts
while it exists records its uses at **command resolution** (below), so the
ceiling's least-recently-used order and its protection of running commands
are exact to the command, not to the day.

### What a running command uses

Cache misses are acceptable; a running build that fails is not. What a
command relies on until it ends, per category:

| category | used by a running command | protection |
|---|---|---|
| action entry `actions/<key>` | every entry it hit or published: `ActionResult` names outputs below the entry, consumers stage from there (hardlinks into the CAS, `actions.symlink` chains, tree artifacts and runfiles by path), `bazel-bin` links them | a hit marks the manifest (below) before it validates, under the entry lock shared; a publication's manifest is new; the collector takes the entry lock exclusively, re-reads the mark, renames |
| test result `tests/<key>` | the cached result's logs are read and linked later in the command | the hit holds the test lock (already); it marks `status.json` before it uses the entry |
| CAS blob `cas/<sha>-<mode>` | a staged input is a hardlink of the blob: it survives the blob's unlink; staging between ensuring and linking re-ensures a vanished blob (`link_ensured`); a staged input replaced by the process is re-checked through the blob | only blobs no entry or sandbox links (`st_nlink == 1`) go; their mark is their ctime (every link and unlink moves it), compared with the start of the oldest running command; the paths that validate a blob and use it later ensure it again when it vanished (a tree output's materialized links, distinct copies, a remote output stored again); a blob used by its path (an embedded input such as genrule's setup script) is marked once per command (`note_blob_used`) |
| repository tree | materialized trees and the links into them from running actions' execution roots (removing a tree under a running action breaks it) | **only under the exclusive lock** (no command runs), as before |
| download | read and linked by a running fetch | only under the exclusive lock |
| worktree state of a live worktree | the output base | never collected |
| state of a deleted worktree, orphaned `affected` worktree | nobody — unless a checkout appears again at its path | its own lock is tried without waiting (`<state>/lock`, `<checkout>.lock`) and the workspace is checked to be still gone right before; the lock files themselves stay |
| temporaries, dangling pointers and slots, sibling names | — | only under the exclusive lock, as before |

### The use protocol

* **Live commands.** Every command registers before it takes the cache
  lock: under `gc/admission` shared it creates `gc/live/<pid>-<n>` holding
  `bazel-rs live 1`, its start time and its **resolution**, and keeps that
  file locked exclusively until it exits (the kernel releases the lock of a
  killed process). The resolution is a day (the coarsest recent window) —
  or 0 when `gc/pressure` existed at its start. A registration whose lock
  a collector gets is no live command — its process is gone, or (outside
  the admission lock) it is between creating the file and locking it and
  has used nothing yet — and is removed only under the admission lock held
  exclusively (never one being written; the registrant waits for its own
  lock rather than trying it once). One that cannot be read protects
  everything; one that cannot even be opened (another user's?) refuses
  concurrent collection, and an exclusive collection removes it. A command waits for the admission lock for at most 10 s
  (note after 1 s): a collector stopped while holding it (SIGSTOP) makes it
  run unregistered, which stops every concurrent collection while it runs
  (below). A command that makes the cache itself (it did not exist at
  start) registers and takes the lock the moment it creates it (the
  repository store before a recording window, or the action store:
  `cache_gc::adopt`, under a mutex: another thread of the command that
  needs the cache meanwhile waits until it is registered and locked), so
  another command's collection never takes what it makes.
* **Marks.** A hit marks its entry *before* it relies on it: when the
  manifest's (status's) last use is older than `now − recent` (resolution
  0: older than the command's start), its access time is set at once
  (formerly at the end of the command; the number of writes is the same:
  once per window per entry, or once per command under pressure). So an
  entry a live command `C` used at `t ≥ start(C)` shows a last use
  `≥ t − resolution(C) ≥ start(C) − resolution(C)`.
* **Hits under the entry lock.** The lock-free first cache check of an
  action now holds `locks/<key>.lock` shared (opened read-only, never
  created there; try only: when it is held exclusively or missing, the
  check takes the existing locked path, which creates it). Marking and
  validating are thereby atomic with respect to a collector that holds the
  lock exclusively while it re-reads the mark and renames the entry. Linux
  only (elsewhere there is no concurrent collection).
* **Symlink outputs key their producer.** An `actions.symlink` output's
  link text is its target's absolute path — for a generated target, the
  producer's entry (`actions/<key>/outputs/...`). The symlink action's key
  frames that path (as runfiles transforms key their links' origins), so a
  hit's link names the producer entry the same command checked and marked.
  Before, a producer whose key changed with identical outputs (early
  cutoff) left the symlink entry's key unchanged: its hit resolved into the
  older producer entry, which no command checked or marked, and a
  collection could remove it under a running test or `run` (an
  `sh_binary`'s executable is such a link). Source targets keep their keys.

### Collection while other commands run

At the end of a command whose collection is due, the collector first tries
the cache lock exclusively (unchanged: every category, plus the ceiling).
If that fails it collects **concurrently** when it can prove every user of
the cache takes part in the protocol: it keeps the lock shared, takes
`gc/collector` exclusively (one concurrent collector at a time), and removes
in batches of at most 50 ms, each under `gc/admission` held exclusively (a
command starting meanwhile waits that long before it registers), after

* listing the live commands: an action or test result goes only when its
  mark is older than `min(start − resolution)` of the live commands other
  than itself, a blob only when its ctime is older than `min(start)`, each
  minus 5 minutes of slack (marks carry the file system's clock, starts
  this host's);
* checking the holders of the cache lock in `/proc/locks` by pid: every
  FLOCK holder of the cache directory's inode — on the device of its own
  line there (a btrfs subvolume's `st_dev` differs from the lock table's)
  — must be itself or a live command (a registration's name starts with
  its pid), and every live command's own registration lock must be
  visible. The kernel lists only the locks whose owner translates into
  the PID namespace of the `/proc` mount (fs/locks.c `locks_show` skips
  an owner `locks_translate_pid` maps to 0), with that namespace's pids: a
  command in another container is refused for that reason, not cancelled
  against an unseen holder, as comparing counts would. A holder outside
  the protocol (an earlier binary) stops the collection. No `/proc/locks`
  (macOS), or no line for its own lock, is the same: no concurrent
  collection. Further:
  * the table is read three times and the lines merged: the kernel serves
    it about a page per `read`, each restarting by position in per-CPU
    lists (`locks_start`, `seq_hlist_start_percpu`), so a lock released
    between two reads shifts the lines after it and one can be skipped;
    an extra line can only refuse;
  * the cache lock was busy (the exclusive try failed): when no holder
    but the collector is visible, the others are hidden (another PID
    namespace, another host over NFS, a remote lock's negative pid) —
    refused, at the first check and at every batch;
  * a collector whose `/proc/self/status` `NSpid:` lists more than one pid
    (its `/proc` is an outer namespace's, whose pids are not the ones the
    registrations are named by), or none, is refused.

Concurrent collections remove action entries, test results and unlinked
blobs (the bulk of a CI cache), and the state of deleted worktrees and
orphaned `affected` worktrees under their own locks; trees, downloads and
temporaries wait for an exclusive collection or `bazel-rs gc`. The trash is
emptied too: what it holds no path names any more. Blobs freed by emptying
the trash moved their ctime just now; they are recorded in `gc/orphans`
(device, inode, ctime, the last use the scan saw) and the first collection
after every command live at that moment has ended judges them by that last
use, as an exclusive collection does at once.

### Soundness

Claim: no collection removes an action entry, test result or blob that a
running command of this version relies on.

1. *Exclusive collection.* No command holds the cache lock; a command
   waiting for it has used nothing yet (it registers, then waits). As
   before.
2. *Concurrent collection, action entry `E`, live command `C`.* If `C`
   published `E`, its manifest's mtime is `≥ start(C)`. If `C` hit `E`,
   it marked it under the shared entry lock before validating: either that
   happened before the collector took the lock exclusively (the collector
   re-reads a mark `≥ start(C) − resolution(C)` and keeps `E`), or after the
   rename (the check misses and re-executes: a cache miss). `C` registered
   before it used anything, and cannot register during a batch (admission),
   so the cutoff of a batch covers every command that can have used `E`.
   Entries `C` reaches through others are named by keys: runfiles
   transforms and symlink actions frame the absolute paths their links
   name (the producers' entries), so the entries their hits link are the
   ones `C` checked or executed in its graph.
   The command that collects at its end keeps what it used itself (its
   start, and the keys it hit while marks were coarse).
3. *Test result.* As 2, with the test lock, which hits already hold
   exclusively.
4. *Blob `B`.* A blob any sandbox or entry links has `st_nlink > 1` and is
   never removed (and a link made after the check survives the unlink).
   One `C` linked or unlinked since its start has a ctime `≥ start(C)`.
   One `C` merely validated and is about to link is re-ensured when it
   vanished; one `C` keeps using by its path (an embedded input, a tree
   output's link target) was marked before it was validated, and an
   embedded input's blob is stored again from its bytes if it vanished.
5. *Processes outside the protocol.* The `/proc/locks` check is made at
   every batch: an earlier binary starting during a batch can be missed for
   at most that batch (≤ 50 ms), and it removes nothing it reads before
   being seen, since its first cache check follows its startup by far
   more (analysis). Concurrent collection is off wherever the check cannot
   be made. Not detectable: a process in another PID namespace (another
   container with its own `/proc`) whose lock is not listed while some
   other user of the cache is visible — an earlier binary there, or a
   command of this version whose registration names a pid of its own
   namespace that happens to be a visible pid here. Keep every user of a
   shared cache in one PID namespace (CI runner containers sharing a host
   directory: one container, or `BAZEL_RS_CACHE_GC=off` plus a periodic
   `bazel-rs gc` on the host).

Not protected (as before, now also within the window under the ceiling):
programs started by `run` or from `bazel-bin` after their command ended (a
long-running server whose runfiles link into an entry), and `bazel-bin`'s
symlinked outputs (tree artifacts, runfiles) of a workspace whose entries
went — the next build of those targets republishes them. A cache shared by
several users cannot set marks on the others' files (`utimensat` needs the
owner or write access); it is not supported.

### Reporting

An automatic collection prints one line when it removed something, applied
the ceiling, or could not run although due:

```
bazel-rs: cache garbage collection: deleted 41210 of 98304 entries, reclaimed 71.3 GiB of 139.8 GiB in 2.41 s (budget 64.0 GiB, over the hard ceiling of 128.0 GiB); while 3 other commands used the cache
bazel-rs: cache garbage collection of /c skipped: a bazel-rs process outside the collection protocol (an earlier version?) is using the cache (last measured 139.8 GiB, budget 64.0 GiB)
```

A collection that removed nothing and found nothing wrong stays silent (a
CI log shows the line whenever the cache was trimmed or could not be); one
whose bounded time ran out adds `; stopped: time is up (the next command
continues)`. The skipped line is printed only while the cache is known to
be over its budget (the stamp's `total` against the budget; unknown counts
as over).
`bazel-rs gc` prints the ceiling under the budget. The stamp records the
last measured size and budget (`total`, `budget` lines before `pending`,
which earlier binaries read at the end).

### `affected` worktrees and ephemeral checkouts

`affected` keeps `<cache>/affected-worktrees/<id>/checkout` (and
`checkout-head`), `<id>` a hash of the repository's git directory. A CI
runner whose checkout lives in a fresh directory per job makes a new one
per job, each a full checkout with its own per-worktree state. A checkout
whose `.git` file names a git directory that no longer exists is orphaned:
it goes (under `<checkout>.lock`, tried without waiting), and its state
follows as the state of a deleted worktree (its record names a path that
is gone whose parent is still there). The state of a deleted worktree is
now removed under its output base lock `<state>/lock` (tried without
waiting), all but that lock file, so that a command that opened the lock
of a checkout re-created at the same path meanwhile still shares one lock
inode with the next; the empty directory and its lock go in an exclusive
collection.

### Costs (measured, release build, shared 64-core host)

Synthetic cache (`gc-synth.py`): 150,000 action entries, each one 8 KiB
output hardlinked into the CAS, every manifest last used within the last
20 hours (all inside the window), plus 15,000 unlinked blobs: 3.0 GB
(`du`), 315,000 entries, 2.9 GiB by the collector's accounting.
`--experimental_disk_cache_gc_max_size=1G` (ceiling 2 GiB).

| | time |
|---|---|
| `gc --dry_run`, no index / index warm | 2.44 s / 1.09 s |
| `gc`, full trim to the budget (188,571 entries, 2.4 GiB) | 18.9 s (scan and sizing 2.9 s, remove 5.3 s, trash 10.6 s); the next `gc` 0.48 s |
| automatic, exclusive: a no-op `build` (0.02 s with `BAZEL_RS_CACHE_GC=off`) | 1.8, 1.7 s (sizing, no budget yet), then 3.5, 3.3, 3.6, 3.3, 3.2, 3.0, 1.6 s removing 22–29k entries each (the last three `trimming on`), 0.75 s: at the budget (1.0 GiB) after 8 trimming commands |
| automatic, concurrent (another build registered and running, pressure on) | 1.9, 1.7, 1.8 s (sizing), then 2.4–2.8 s removing 11–16k entries each (an entry lock and a stat per entry, batches under the admission lock); the other build succeeded |

**Hits.** The shared entry lock adds an `openat` (relative to the `locks`
directory), a `flock` and a `close` to every action cache hit (strace of a
4,000-hit no-op build: 128,024 syscalls against 115,859; a hit already
opens ~8 files). A no-op `build //...` of 4,000 genrules (all hits, `--jobs=8`,
release builds, 30 interleaved runs): median 0.133 s against 0.121 s for
0.5.16 (min 0.116 against 0.108), about 3 µs per hit; on ~/code's TS no-op
(24,861 hits, 1.6 s) that would be ~4 %. This is the price of making a
hit's mark atomic with a concurrent removal (without it, a collector
descheduled between re-reading a mark and renaming the entry could remove
one a hit has just validated). Registration costs one file created,
locked and removed per command.

### Until this ships: CI settings

* `--experimental_disk_cache_gc_max_age=1d` (rc file, `common:ci`): age
  limits ignore the window and, more importantly, shrink it (a quarter of
  the shortest age limit: 6 hours), so the soft budget can remove what was
  not used for 6 hours; with several runners, collections still need the
  exclusive moment.
* A periodic `bazel-rs --cache-dir=<cache> gc
  --experimental_disk_cache_gc_max_age=1d` (cron or a scheduled job on each
  host, e.g. hourly): it waits until no command uses the cache (on a host
  that is never idle it can wait long: a waiting exclusive flock does not
  hold back new shared ones), then collects without time bounds.

## Limits

* Earlier binaries ignore the lock (above); concurrent collection stays
  away while one holds it, and is off without `/proc/locks` (macOS).
* Last use has the resolution of the recent window (a day by default),
  that of a command under pressure.
* Concurrent collections remove no trees, downloads or temporaries; a host
  whose cache is never idle relies on `bazel-rs gc` for those (or on the
  ceiling's exclusive moments).
* A mutable slot (gazelle's `go_repository_cache` GOPATH) goes with the tree
  its marker names; another version of that repository that accepts the
  slot makes it again from its own tree.
* An automatic collection that removed much may leave trash for the next
  command (removal and trash bounded at 1 s each per command); the blobs
  freed then count as unused.
* `gc` reports sizes by the collector's accounting, which `du` differs from
  by the uncounted parts (digest memo, snapshots, worktree state, output-tree
  links, lock files).
