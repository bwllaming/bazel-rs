# Sibling repositories by canonical name next to the trees (B78)

Status: implemented (design written first; after the oracle review policy
(c) for concurrent conflicting commands: "Concurrent commands"). Code:
`src/action/sibling_names.rs` (called at the end of
`action::stage_inputs_untimed`, so actions, tests' runfiles, Java and worker
spawns and reused execution roots are covered; `run`: `main.rs` before the
target executes), `src/action.rs` (`Staging`, the transient manifest
format, `LiveInput`), `src/action/java.rs`, `src/cache_gc/collect.rs`
(dangling names). Tests: `tests/tree_executables.rs`
(`repository_scripts_find_siblings_through_their_resolved_path` against the
genuine capture `tests/fixtures/realpath_siblings`,
`sibling_names_follow_the_staged_trees_across_workspaces`,
`results_of_spawns_whose_sibling_names_were_rebound_are_not_persisted`,
`run_binds_the_sibling_names_of_its_runfiles`), unit tests of both
modules.

## The case

aspect-bazel-examples (docs/OSS_CORPUS.md, B78) builds Go with cgo through
toolchains_llvm 1.8.0. Its `cc_wrapper.sh` (`toolchain/cc_wrapper.sh.tpl`,
written by a repository rule into `@@toolchains_llvm++llvm+llvm_toolchain`)
finds clang in a sibling repository:

```bash
if [[ "${BASH_SOURCE[0]}" == "/"* ]]; then
  bash_source_abs="$(realpath "${BASH_SOURCE[0]}")"
  pwd_abs="$(realpath ".")"
  bash_source_rel=${bash_source_abs#"${pwd_abs}/"}
else
  bash_source_rel="${BASH_SOURCE[0]}"
fi
script_dir=$(dirname_shim "${bash_source_rel}")
toolchain_path_prefix="%{toolchain_path_prefix}"   # external/<llvm repo>/
toolchain_path_prefix="$(dirname_shim "$(dirname_shim "${script_dir}")")/${toolchain_path_prefix#external/}"
[[ -f ${toolchain_path_prefix}bin/clang ]] || { echo "ERROR: could not find clang ..."; exit 5; }
```

* Run at its relative execution path (a C++ compile:
  `external/<wrapper repo>/bin/cc_wrapper.sh`) it uses that path:
  `external/<llvm repo>/bin/clang`, the staged input. Works natively.
* Run at an absolute path (rules_go's GoStdlib runs `go build` with
  `CC=<execroot>/external/<wrapper repo>/bin/cc_wrapper.sh` from a cgo
  package directory below `bazel-out/`), it resolves its own path with
  `realpath`, keeps it absolute (the working directory is not a prefix),
  goes up two directories from `bin/` — the PARENT OF THE REPOSITORY'S REAL
  DIRECTORY — and enters `<llvm repo canonical name>/bin/clang` there.

Genuine 9.3.1 (capture `tests/fixtures/realpath_siblings`, standalone and
processwrapper-sandbox, input at its relative and absolute path, from a
subdirectory, as a tool's runfile and as a test's runfile): the realpath is
`<output_base>/external/<wrapper repo>/bin/wrapper` in every case — the
execroot's `external/<repo>`, a runfiles symlink and a sandbox symlink all
end in `<output_base>/external/<repo>` — and `<output_base>/external` holds
every fetched repository by canonical name, so the sibling is found.

Natively every repository file is staged as an absolute symlink to its
published tree's file (docs/HARDLINK_STAGING.md "Repository files"), so the
realpath is `<cache>/repositories/direct/trees/<identity>/bin/wrapper` and
the sibling lookup is `<cache>/repositories/direct/trees/<canonical name>/`,
which does not exist: `could not find clang` (5 GoStdlib actions, 2,584 Go
outputs and 5 tests of aspect-bazel-examples).

## What any fix must provide

`realpath` resolves every symlink, so its result is the file's PHYSICAL
location, and the lookup is `physical parent of the repository's tree` +
`/<canonical name>`. A tree is shared by every worktree, command and
configuration using that content (content-addressed); a directory has one
parent. So the physical parent of a tree is one cache-wide directory — the
tree store's directory — and the name lookup can only be served

1. by entries named by canonical name IN the tree store's directory
   (cache-wide: one binding per name for every user of the cache), or
2. by giving the file another physical location per user: a copy or a
   hardlink of the file in a per-worktree (or per-action) directory, or a
   bind mount.

Option 2, considered and rejected:

* Per-worktree `external/` of real directories with hardlinked files (the
  "per-worktree mirror"): the direct store keeps one link per tree file and
  rejects a hard-linked one when it verifies a tree (docs/HARDLINK_STAGING.md),
  and a link changes the file's ctime, which keys the persistent digest memo
  of tree files (docs/DIGEST_MEMO.md): every mirror would re-hash and
  republish. Copies cost the repositories' size per worktree (GBs on
  ~/code: node_modules, SDKs). Reflinks are not available on ext4/overlay.
  A symlink mirror is useless (realpath resolves it into the store).
* Staging repository files as blobs (realpath inside the execution root,
  where the staged `external/<sibling>` is): that is what bazel-rs did
  before "Repository files: links into their tree", and it broke programs
  that find their own repository's UNDECLARED files from their resolved
  path (rules_nodejs's `bin/node`, CPython's `getpath`); the two
  requirements conflict for one file, and no rule tells the kinds apart.
* Bind mounts / a mount namespace per action: needs unprivileged user
  namespaces, which this host and Docker CI runners block
  (docs/SANDBOX.md: processwrapper-sandbox + Landlock there), and does
  nothing for `standalone`.
* `/proc/self/fd/<n>` magic links per name (a per-process binding through
  inherited directory descriptors): exact per process, but needs a
  cache-wide fd number per name, thousands of inherited descriptors, and
  breaks under any `close_fds` (Python's subprocess default).

So the mechanism is option 1. The repository slots
(`<cache>/repositories/external/<name>`, docs/REPOSITORY_SLOTS.md) are
already such a cache-wide name binding, but only for direct repositories,
maintained by the repository-rule protocol (writer locks that make binders
skip a busy slot, mutable self-referencing directories) and bound on
repository reuse only — not on an analysis snapshot hit, so after a build
in another worktree a slot may name that worktree's version. They are not
used.

## Design: name links bound by the executor

* **Where**: each tree store directory a staged file lives in
  (`repositories/{trees,direct/trees,git/trees,builtins/trees}`, the
  `REPOSITORY_TREE_STORES` of crate::action) gets entries
  `<store>/<canonical name>` — a relative symlink to that repository's
  tree (`<identity>` in the same store, `../direct/trees/<identity>` etc.
  across stores). Canonical names never collide with identities (64
  lowercase hex digits; Bazel 9 canonical names contain `+` except
  `bazel_tools`, `_main` and the like); a name that could (64 hex digits,
  `<hex>.json`, a leading `.`, `/`, longer than 255 bytes) is never bound.
* **When / by whom**: by the executor, for every action and test it stages
  locally, right after staging and before the process starts: for every
  repository whose files the spawn stages as tree links, each name is bound
  to the tree staged for it, in each store directory the spawn's tree files
  live in. A link that already names that tree is left alone; a missing or
  different one is replaced by renaming a new link over it (atomic); a real
  entry is never touched. `run` binds the repositories of the published
  runfiles tree it executes from (one link into a tree per repository
  directory is enough to know its tree; at most 256 entries are inspected
  per repository).
* **Which name a staged file gives** (the alias rule): the destination
  component before the file's tree-relative path, only where it is the
  repository's own name:
  * `external/<name>/<path>` at the TOP of the execution root — a source
    artifact's execution path (no output can lie there): strong evidence;
  * `<x>.runfiles/<name>/<path>` and `<x>.runfiles/_main/external/<name>/<path>`
    — runfiles paths, which `root_symlinks`/`symlinks` can also spell for
    another tree: weak evidence.

  `actions.symlink` aliases (`bazel-out/<cfg>/bin/external/<R>/<path>`), an
  `external/` deeper in the execution root and tree-artifact files name
  nothing. Within a spawn an execution path wins over a runfiles path; two
  trees with equally strong evidence leave the name unbound. Within a
  command (one process) the first tree bound under a name stays bound: a
  later spawn naming another tree under it is skipped, unless it is an
  execution path correcting a runfiles path. So one command never rebinds a
  name back and forth.
* **What it resolves**: the declared sibling the spawn staged — exactly the
  tree whose files are its keyed inputs — at the path genuine's
  `<output_base>/external/<name>` has, relative to the realpath of any
  repository file of the spawn.

## Soundness

* **Keys, snapshots, incremental builds**: unchanged. Name links are
  never read by analysis, never recorded by the analysis snapshot, never an
  action input or part of a key; the action key already covers the
  sibling's staged files. A previously failing action now succeeds; failed
  actions were never cached.
* **One command at a time (or concurrent commands agreeing on the
  repositories' versions)**: exact. Before the process starts every name
  the spawn stages names exactly the staged tree; trees are immutable and
  sealed; nothing in this command binds a name differently (one canonical
  name is one repository in one command).
* **Sequential commands in different worktrees** (different versions under
  one canonical name): exact — each spawn re-binds the names it stages
  before it runs (no per-process memo that another worktree could
  invalidate).
* **Concurrent commands sharing the cache that need different trees under
  one canonical name** (two worktrees on branches with different versions
  of `gazelle++go_deps+com_github_x`, building at the same time): a spawn
  of one may rebind a name while a spawn of the other runs, and a spawn
  that then resolves that sibling through its realpath may see the other
  version. Exact or not persisted (policy (c), "Concurrent commands"
  below).
* **Undeclared siblings** (a name the spawn does not stage): resolved
  through whatever the last spawn staging that name bound — genuine resolves
  them through `<output_base>/external`, i.e. whatever was fetched. Not
  covered by the argument above (non-hermetic in genuine too).
* **Remote execution**: the input root holds real files, the realpath stays
  inside it and finds the staged sibling — nothing to bind. A local result
  and a remote result of one key are the same.
* **GC** (docs/CACHE_GC.md): the collector lists tree store directories and
  takes only 64-hex directories as trees; name links are ignored by the
  accounting and swept when dangling (their tree removed) and stale. A
  name link keeps nothing alive. Right before removing one the collector
  checks again that it is still a dangling, stale link (a spawn may have
  bound it again since the scan); the window left between that check and
  the removal can only make a spawn's lookup fail and its result not
  persisted, never wrong. Temporary links are `.name-*` (swept as dotted
  temporaries).
* **The stores' own readers**: `action::repository_tree_rest` (staging,
  the digest memo, the directory memo) takes only 64-hex identities as
  trees, so a path through a name link is never a store file.
* **Other readers of the tree store directories**: the store-path scan
  (`repository_slots::EmbeddedPaths`) records `<store>/<64 hex>` only, so
  a repository rule that embeds a path through a name link records no
  reference (as before: it named a non-existing path then). Store
  directory listings in tests filter dotted entries; they now must also
  skip links.

### Concurrent commands

The lead chose (c). After binding, each bound link's identity (inode and
change time; read `lstat`, `readlink`, `lstat`, so the identity is that of
the link whose text was checked) and each store directory's stamp
(modification and change time) are kept with the staged files
(`action::Staging`, a test's `LiveInput`). After the process:

* a store directory whose stamp was settled (its change time more than 2 s
  older than the moment it was read, so a later rename must move it past
  the file system's coarse clock) and is unchanged: nothing in it was
  renamed (one `stat`);
* otherwise each bound name is `lstat`ed: another inode or change time is a
  rebind (also a rebind back to the same text: a new link).

A rebind — or a name found bound elsewhere right after binding it — makes
the result transient: the command uses its outputs, a warning names the
repositories, and nothing is persisted:

* the action cache entry is published with the manifest format
  `native-action-v9 transient <pid>-<start>`, valid only in this process
  (every later command, and older binaries, see another format and execute
  the action again);
* no disk or remote cache upload (also for a Java attempt's spawn-cache
  store and a local fallback of remote execution);
* a test's result is neither stored in the spawn cache nor cached locally
  (its sibling names are one of the test's live inputs).

Not detected: a rebind and a rebind back that reuse the first link's inode
number within one tick of the change-time clock (both renames in another
command within milliseconds, and the inode number reused); undeclared
siblings (not bound by the spawn).

Also treated as contested: a name that vanishes right after this process
bound it or saw it bound (the cache's collection removed it in that
instant), so a program whose sibling lookup then fell back to something
else is not persisted either. Within one spawn, two runfiles paths naming
two trees are a conflict that only the spawn's own execution path
(`external/<name>/…`, staged after `bazel-out/…`) resolves; without one the
name is not bound for that spawn.

Agreeing binds do not look like rebinds: within a process, binds that
must create or change a name are serialized per name and read the link
again under the lock; a missing name is created in place (`symlink`, so a
process creating it at the same moment fails with EEXIST and takes the
other's link when it names the same tree). Only two processes replacing a
stale link with the same new text at the same moment can still make one of
them see a new link and not persist that spawn's result (found on the
review branch: parallel compiles of one command binding
`local_config_cc` for the first time reported a rebind).

Residuals beyond these:

* **Persistent workers** keep state across requests: a worker that
  resolved a sibling through a name in an earlier request and caches what
  it found is outside the per-request window.
* **Shared caches on network file systems** (NFS): clock skew and cached
  attributes can make a changed store directory look settled, so a rebind
  there may go undetected. Keep the cache on a local file system.

### Policy options considered

* (a) Nothing: the residual above.
* (b) Leases: spawns hold a shared `flock` per staged name while they run,
  a binder needing another tree waits (gate, all-or-nothing in name order,
  nothing held while waiting — the slot reader protocol). Exact; costs
  ~3 syscalls per (spawn, staged repository) and serializes the spawns of
  two concurrent conflicting commands that stage the conflicting name.
* (c) Detected after the process: keep the result for this command but
  never persist it (a transient action-cache entry, no remote upload).
  Exact-or-not-persisted. **Implemented** ("Concurrent commands").
* (d) Detected after the process: fail the spawn like a modified input
  (genuine's `input dependency ... was modified during execution`). Exact,
  but fails innocent spawns of concurrent conflicting commands (on ~/code:
  two agents' worktrees with different `go_deps`/`pip` versions).

## Cost

* Per staged spawn: `readlink` plus two `lstat`s per (staged repository,
  store directory of its tree files) — typically 1-2 store directories —,
  one `stat` per store directory after binding and after the process, and
  one `lstat` per name after the process when a directory's stamp is not
  settled or changed (a cold build binding names); a ~/code Next.js
  action stages ~2,000 npm repositories, i.e. a few milliseconds beside
  the tens of thousands of links its staging creates. Warm builds (cache
  hits) stage nothing.
* Disk: one symlink per canonical name per store directory (thousands on
  ~/code: a few hundred KB of directory entries).

## Implementation

* `sibling_names::bind_staged(root, staged)` runs after staging (also for a
  reused execution root, whose kept tree links are in `staged` too) and
  before the process: for each staged file that is a tree link, the store,
  identity and tree-relative path of its target and the name before that
  path in its destination (`external/<name>/...`, `<x>.runfiles/<name>/...`,
  also `<x>.runfiles/_main/external/<name>/...`); aliases below `bazel-out`
  and tree-artifact files name no repository.
* Bind: `readlink`; equal: done; missing or different: `symlink` to
  `.name-<pid>-<n>` in the store directory, `rename` over the name (never
  replaces a directory); any error leaves the name as it was.
* Then the per-command record (`command_names`, by cache root), the
  binding with its confirmation, the directory stamps.
* After the process: `Staging::names_unchanged` (actions, Java attempts,
  workers), `LiveInput::unchanged` (tests).
* `PERF-STAGE parts ... names=<s> (bound <n>)` under `BAZEL_RS_TIMING`.
* GC: a link in a tree store directory that is not a 64-hex tree, not
  dotted, dangling and older than the collection's staleness window is
  swept (`sibling_names_stay_while_their_tree_exists`), after the same
  check right before its removal.
