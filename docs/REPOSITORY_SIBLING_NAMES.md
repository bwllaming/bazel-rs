# Sibling repositories by canonical name next to the trees (B78)

Status: implemented (design written first, commit acf4a926; policy (a) for
concurrent conflicting commands, see "Policy options"). Code:
`src/action/sibling_names.rs` (called at the end of
`action::stage_inputs_untimed`, so actions, tests' runfiles, Java and worker
spawns and reused execution roots are covered), `src/cache_gc/collect.rs`
(dangling names). Tests: `tests/tree_executables.rs`
(`repository_scripts_find_siblings_through_their_resolved_path` against the
genuine capture `tests/fixtures/realpath_siblings`,
`sibling_names_follow_the_staged_trees_across_workspaces`), unit tests of
both modules.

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
  repository whose files the spawn stages as tree links (its inputs at
  `external/<name>/<path>`, its tools' and its own runfiles at
  `<x>.runfiles/<name>/<path>`; the name is the destination component
  before the tree-relative path, under `external` or a `*.runfiles`
  directory), each name is bound to the tree staged for it, in each store
  directory the spawn's tree files live in. A link that already names that
  tree is left alone (one `readlink`); a missing or different one is
  replaced by renaming a new link over it (atomic); a real entry is never
  touched. A name staged from two trees in one spawn is not bound.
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
  of one may rebind a name while a spawn of the other runs. A spawn that
  then resolves that sibling through its realpath may see the other
  version. This is the residual: it needs a realpath-relative sibling
  lookup (toolchains_llvm's absolute-path wrapper; nothing on ~/code,
  which uses hermetic_cc_toolchain) AND a concurrent conflicting command.
  Detecting it exactly (an `lstat` of each bound name after the process)
  is possible; what to do then is a policy question (below). Repository
  rules' relative `../<name>` paths through slots accept the same "last
  binder wins" for concurrent worktrees (docs/REPOSITORY_SLOTS.md).
* **Undeclared siblings** (a name the spawn does not stage): resolved
  through whatever the last spawn staging that name bound — genuine resolves
  them through `<output_base>/external`, i.e. whatever was fetched. Not
  covered by the argument above (non-hermetic in genuine too).
* **Remote execution**: the input root holds real files, the realpath stays
  inside it and finds the staged sibling — nothing to bind. A local result
  and a remote result of one key are the same.
* **GC** (docs/CACHE_GC.md): the collector lists tree store directories and
  takes only 64-hex directories as trees; name links are ignored by the
  accounting and swept when dangling (their tree removed). A name link
  keeps nothing alive. Temporary links are `.name-*` (swept as dotted
  temporaries).
* **Other readers of the tree store directories**: the store-path scan
  (`repository_slots::EmbeddedPaths`) records `<store>/<64 hex>` only, so
  a repository rule that embeds a path through a name link records no
  reference (as before: it named a non-existing path then). Store
  directory listings in tests filter dotted entries; they now must also
  skip links.

### Policy options for a detected concurrent rebind (not decided)

* (a) Nothing (implemented): the residual above. A warning after the
  process (an `lstat` of each name bound before it, compared by inode and
  change time) would need the bindings carried to `check_staged`.
* (b) Leases: spawns hold a shared `flock` per staged name while they run,
  a binder needing another tree waits (gate, all-or-nothing in name order,
  nothing held while waiting — the slot reader protocol). Exact; costs
  ~3 syscalls per (spawn, staged repository) and serializes the spawns of
  two concurrent conflicting commands that stage the conflicting name.
* (c) Detected after the process: keep the result for this command but
  never persist it (a transient action-cache entry, no remote upload).
  Exact-or-not-persisted; needs a manifest flag and plumbing through the
  executor, the test runner and the remote cache.
* (d) Detected after the process: fail the spawn like a modified input
  (genuine's `input dependency ... was modified during execution`). Exact,
  but fails innocent spawns of concurrent conflicting commands (on ~/code:
  two agents' worktrees with different `go_deps`/`pip` versions).

## Cost

* Per staged spawn: one `readlink` per (staged repository, store directory
  of its tree files) — typically 1-2 store directories; a ~/code Next.js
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
* `PERF-STAGE parts ... names=<s> (bound <n>)` under `BAZEL_RS_TIMING`.
* GC: a link in a tree store directory that is not a 64-hex tree, not
  dotted, dangling and older than the collection's staleness window is
  swept (`sibling_names_stay_while_their_tree_exists`).
