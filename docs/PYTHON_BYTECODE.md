# Python bytecode in sealed repository trees (P9)

Status: **option (a2) implemented** (branch p9-pyc, 2026-12-09):
`src/python_bytecode.rs` and the derived manifest entries of
`src/repository_store.rs`. See "Implementation (a2)" at the end; the
analysis of the options below is the one the decision was made on
(branch b98-b99). The corpus finding is in docs/OSS_CORPUS.md ("New bugs
(corpus-rerun4)", P9).

## The problem

CPython caches bytecode next to each source file
(`<dir>/__pycache__/<name>.cpython-3NN.pyc`, PEP 3147). Each pyc is checked
against the source's mtime and size; when the directory is not writable,
CPython compiles the module in memory and carries on (the
`importlib._bootstrap_external._write_atomic` error is ignored).

- **Genuine 9.3.1** fetches a hermetic rules_python interpreter into
  `<output_base>/external/<repo>`, a link into the repository contents
  cache, and leaves it writable. The first Python process that imports a
  module writes its pyc into the tree, and later processes load it. With
  processwrapper-sandbox (what this host has, without user namespaces),
  `standalone` or `no-sandbox`, those writes go through. Under linux-sandbox
  the whole file system is mounted read-only apart from the sandbox's
  writable paths, so genuine compiles every module in every process there
  too. That is expected from the sandbox's design; it was not measured
  here, because this host has no user namespaces.
- **bazel-rs** publishes every repository tree sealed (no write bits:
  docs/REPOSITORY_SLOTS.md "Sealed trees"; `repository_store::sealed_view`).
  So every Python process compiles every stdlib module it imports, whatever
  the sandbox.

Measured on rules_python 1.9.0 with Python 3.13 (the P9 repro: a `py_test`
that starts `python -c "import json, email.message, http.client, asyncio"`
20 times):

| setup | 20 startups | `-X importtime` of `import asyncio` |
|---|---|---|
| genuine 9.3.1, processwrapper-sandbox (corpus-rerun4) | 1.51 s | 158 ms |
| bazel-rs b98-b99 (sealed tree; B99 sets the archive's mtimes) | 6.01 s | 1,030 ms |
| bazel-rs + `--test_env=PYTHONPYCACHEPREFIX=<dir under /tmp>` (prototype c) | 1.45–1.48 s | 158–167 ms |
| the interpreter tree outside Bazel, sealed, no pyc | 6.01–6.04 s | |
| the same tree with all of `lib/python3.13` compiled in, then sealed (prototype a) | 1.27–1.37 s | |

rules_py's `unpack_test` shows the same effect: 15.8 s against 4.5 s.
That test starts about 40 Python processes.

B99 (committed on b98-b99) is a precondition for any answer that
ships pyc files. Extracted files now carry their archive mtimes as in
genuine (`os.py`: 1704067200 in both tools), so a pyc built against a
source stays valid. The three pyc files the python-build-standalone
archive ships (in `encodings/`) stay stale in both tools: they record the
build time (1765307613), the archive gives their sources 1704067200.
Genuine overwrites them on first use; in a sealed tree they are content
and stay as shipped (an earlier version of this note said they were
valid now, which was wrong).

## What the trees and the rules expect

- rules_python 1.9.0 `python_repository` excludes
  `**/__pycache__/*.pyc*` and `**/__pycache__/*.pyo*` from the
  toolchain's `files` glob (python_repository.bzl:150-157). The comment
  says the files "are created on first use", and the glob would otherwise
  change between the first and second use of the toolchain
  (rules_python#1008). hermetic_runtime_repo_setup.bzl:82-83 also excludes
  the `*.pyc.NNN` temporary files. Older rules_python versions made `lib/`
  read-only (`chmod -R ugo-w`, the `ignore_root_user_error` attribute,
  which 1.9.0 marks "Noop"). Some versions also linked `__pycache__` to
  `/tmp/rules_python_pycache` (docs/ANALYSIS_SNAPSHOT_RECORDING.md). So no
  rules_python version puts pyc files into action inputs.
- The interpreter finds its stdlib through the realpath of its
  executable, so it reads `lib/` from the store tree itself (both tools
  resolve into the real tree). Runfiles links do not help.
- Sealing was introduced because `pip` subprocesses (whl_library sdist
  builds on ~/code) imported `pip` from rules_python's `pypi__pip` tree and
  wrote `pip/__pycache__` into it (docs/AFFECTED_TARGETS.md §8.10). The
  store's verification then found the tree changed and re-executed the
  repository, and the next command analyzed in full. Sealing makes trees
  immutable and content-addressed for real: any process, sandboxed or not,
  in any workspace that shares the cache.
- The store's identity is the content view of the manifest (modes, sizes,
  hashes, link targets, no stat data). Warm verification walks the tree:
  any extra entry is a mismatch.

## Options

### (a) Compile the bytecode when the tree is published

Detect a CPython installation in a tree that a repository rule left: a
`bin/python3.N` the host can run, plus `lib/python3.N/os.py`. Before
sealing, run that interpreter: `python3 -m compileall -q -j0
--invalidation-mode timestamp -s <tree> -p / lib/python3.N`, with a clean
environment and `PYTHONHASHSEED=0`. Then seal the tree as usual.

- Speed: 1.3 s against 6.0 s for the 20 startups. It helps in every
  sandbox mode, the namespace sandbox included, where genuine with
  linux-sandbox is slow too. Every process benefits from its first import.
- Cost: compiling all 1,030 modules takes 0.4 s with `-j0` and 1.7 s
  serially, once per published tree. Disk use grows by about 17 MB, from
  375 to 392 MB (apparent size), over 100 new `__pycache__` directories.
- Reproducibility: the bytecode is **not** reproducible. Two compiles of
  the same tree with the same interpreter and `PYTHONHASHSEED=0` differ in
  41 of 1,030 files with `-j1` and in 79 with `-j0`, each by one byte
  (marshal's `FLAG_REF`, which depends on reference counts). Paths are made
  equal with `-s/-p`; CPython also rewrites `co_filename` on import. So if
  the pyc files entered the identity, every re-execution would get a new
  identity, and so would every machine. Sharing trees through the remote
  repository contents cache would miss, and its uploads would carry the
  files.
- Variant **a2**, which keeps the identity: record the compiled files in
  the manifest as *derived* entries, outside `content_view`, like the stat
  fingerprints and the `unsealed` modes. Warm verification still hashes
  them, so tampering is caught. They are left out of remote cache uploads.
  A tree republished under the same identity compiles its own files:
  different bytes with the same meaning. This is sound: the tree stays
  immutable, and the files are checked like any others.
- Parity: the published tree holds pyc files that genuine's tree only gets
  at run time, and then only for the modules that were imported. Every
  rules_python glob excludes them (see above), so action inputs and keys
  do not change. A glob over an interpreter tree without that exclude
  would differ from genuine's first build, though genuine's own later
  builds differ from its first build in the same way. So would a
  repository rule that lists another repository's tree. Both could be
  hidden: the glob and readdir layer would skip derived entries, since the
  manifest names them.
- Risks: bazel-rs would run a downloaded binary outside any repository
  rule (it is the same interpreter the build runs anyway). The detection
  is a heuristic. A cross-platform interpreter tree that the host cannot
  run, or a failed compile, publishes the tree without bytecode, as today.
  Trees of pip-installed wheels (`whl_library`) are not covered unless they
  are compiled with the matching interpreter (a second phase).

### (b) Allow writes to `__pycache__` only

At sealing, create an empty, writable `__pycache__` directory next to the
sources (CPython cannot create one in a sealed parent). Exclude their
contents from the manifest and from verification.

- Parity: the closest to genuine with processwrapper-sandbox. Only
  imported modules get pyc files, and they are written at run time.
- Soundness: each tree gains a mutable area, and any process can put any
  file there, not only bytecode. A glob that does not exclude
  `__pycache__` changes between commands, as in genuine. The snapshot
  records that listing, so this costs only snapshot misses. The store can
  no longer vouch for those files. The `pip` case that sealing fixed would
  stop causing re-executions, but only because those writes go unchecked.
- Sandboxes: the namespace sandbox mounts the store read-only, so it would
  need a writable bind for every `__pycache__` (hundreds per interpreter).
  The Landlock sandbox would need a rule for each. Without them, sandboxed
  tests get no benefit, and the corpus case runs sandboxed.
- Cost: the empty directories enter the identity (globs skip directories
  by default). The store would need special cases in the walk, the
  verification, the cleanup and the copies.

### (c) `PYTHONPYCACHEPREFIX` / `sys.pycache_prefix`

Point a spawn's bytecode cache at a writable directory per cache.

- Speed: the prototype matches genuine (1.45 s).
- Parity: it changes the action environment. Set openly, it changes
  action keys, `aquery` and the dumps. Injected so the keys cannot see it,
  it is still visible to the process (`os.environ`, `sys.pycache_prefix`).
  It also moves the bytecode of **workspace** sources away from their
  directories. The genuine receipt `tests/fixtures/test_source_writes`
  shows genuine writing `__pycache__` next to sources under
  processwrapper-sandbox, so that receipt would diverge. Genuine never sets
  the variable.
- Sandboxes: the namespace sandbox gives each action its own `/tmp`, so
  the directory needs a writable bind; Landlock needs a grant. The
  directory is shared and writable by every action, the same kind of
  channel between actions as genuine's writable toolchain directory.
- Repository rules' `rctx.execute` would need it too, or stay slow.

### (d) A writable bytecode directory outside the tree, linked in

Make each `__pycache__` of a tree a symbolic link to
`<cache>/pycache/<key>/<relative dir>`, a writable per-cache directory.
Old rules_python versions did this with `/tmp/rules_python_pycache`.

- Speed: like (b) or (c) once the directory is writable in the sandbox.
- Parity: the tree gains links that genuine does not have (`find -type
  l`). Bazel globs follow links to directories, so pyc files written there
  appear to globs without the exclude.
- Identity: the link target is part of the content. A target under the
  cache location makes the identity depend on where the cache lives. A
  relative target needs a key that is known before the identity, for
  example the canonical repository name.
- Sandboxes: the same writable grants as (c). It is also a mutable area
  shared across trees and workspaces. CPython validates by mtime and size,
  so a pyc that some process plants there runs without any check.

## Assessment

| | speed (sandboxed) | parity | soundness / store | cost |
|---|---|---|---|---|
| (a) compile at publication, in the identity | full, every sandbox | trees hold pyc (excluded by rules_python globs) | identity drifts (pyc not reproducible) | small |
| **(a2) compile at publication, derived entries outside the identity** | full, every sandbox | as (a); can be hidden from globs | immutable and verified | medium (manifest kind, detection, upload filter) |
| (b) writable `__pycache__` | only with sandbox grants | closest to processwrapper | unverified mutable area | medium–large |
| (c) `PYTHONPYCACHEPREFIX` | with grants | env visible; workspace pyc move | shared writable area | small–medium |
| (d) linked `__pycache__` | with grants | links visible | shared writable area, identity keying | medium |

**Recommendation: (a2).** It is the only option that keeps the trees
immutable and verified, needs no writable path in any sandbox, and leaves
action keys alone for rules_python's globs. It is also faster than genuine
under linux-sandbox. Its visible difference, pyc files that already exist
in the published interpreter tree, is the state genuine's tree reaches
after one test run. Rough steps:

1. In `repository_store`, a manifest entry kind `derived` (path, size,
   hash, sealed mode): not in `content_view`, hashed by warm verification,
   and left out of the remote repository contents cache upload.
2. Before a direct tree is sealed, detect an interpreter the host can run
   and compile its `lib/python3.N` into `__pycache__`, then record the
   derived entries. The compile runs in a clean environment, without the
   network and under a time limit; any failure skips it.
3. Optionally hide derived entries from glob, readdir and `rctx` listings,
   for full first-build parity.
4. Tests: a fixture interpreter tree (a small stand-in executable that
   writes known pyc files, so no real Python is needed in CI). Check that
   the identity is the same with and without compiling, that tampering
   with a derived pyc is caught, and that the upload leaves them out. Run
   the P9 repro and rules_py's `unpack_test`.

The cheapest stopgap that matches genuine's numbers (under the Landlock
sandbox on this host) is (c). It changes what a process sees, and the
test_source_writes receipt would diverge, so it is not recommended.

## Implementation (a2)

### What happens

`repository_store::materialize_inner`, for a non-local execution whose
slot is ordinary (it becomes the tree), after the tree's snapshot and
identity and only when the tree is about to be published (no equal
publication exists yet):

1. **Detection** (`python_bytecode::detect`, from the snapshot, before
   anything runs): exactly one `lib/python3.N/` with an `os.py` (N
   digits; free-threaded `python3.Nt` layouts are skipped), a regular,
   executable `bin/python3.N` (not a link), whose first bytes are an
   executable of this host: ELF64 little-endian with this architecture's
   `e_machine` (x86_64, aarch64) on Linux, a thin Mach-O 64 of this
   architecture on macOS; nothing elsewhere. The sources are the regular
   `*.py` files below `lib/python3.N` without a cache file in the tree
   and whose `__pycache__`, if the tree has one, is a real directory
   (never a link: nothing is written outside the tree).
   rules_python's `python_repository` (python-build-standalone) matches;
   a cross-platform toolchain the host cannot run does not.
2. **Compile** (`python_bytecode::compile`): up to 8 interpreter
   processes (64 sources each at least), each given its share of the
   sources on stdin, run `-I -S -B -X utf8 -c <script>` in the tree with
   an empty environment (no `PYTHON*`, no `SOURCE_DATE_EPOCH`, no proxy, no
   `PATH`; isolated mode also keeps the working directory — the tree —
   out of `sys.path`, so nothing in it shadows the standard library), each
   leading its own process group,
   and on Linux in new user and network namespaces when the kernel allows
   it (`unshare(CLONE_NEWUSER|CLONE_NEWNET)` in the child, best effort:
   no network; the unmapped user does not show in the files written,
   they get the caller's owner; on a kernel without unprivileged user
   namespaces the child runs as it is). The script compiles each source
   with `py_compile` where the import system caches it
   (`importlib.util.cache_from_source`), with the interpreter's default
   invalidation mode — timestamp-based, since `SOURCE_DATE_EPOCH` is not
   set — and the relative source path as the code's file name (the import
   system substitutes the real one). It never overwrites a file; a source
   that does not compile or cannot be written (`OSError`) is skipped.
   Wall-clock limit 60 s for the whole compile. The interpreters are
   watched without being reaped (`waitid(WNOWAIT)`); when the compile ends
   — finished, failed or timed out — every process group is killed
   (`SIGKILL` to the group, whose leader still holds its ID), then the
   leaders are reaped and unregistered from the memory watchdog. Nothing
   an interpreter started can write after the check; the stdin/stderr
   threads get a 1 s grace and are left detached if a process that left
   its group still holds a pipe.
3. **Check**: the tree is walked before and after (lstat, no hashing).
   Every entry that existed is looked at again by itself and must be
   unchanged (files and links: device, inode, mode, size, mtime, ctime;
   directories: device, inode, mode). Every new entry must be a
   `__pycache__` directory below `lib/python3.N` or exactly
   `<dir>/__pycache__/<stem>.cpython-3N.pyc` — a regular file, not a FIFO,
   socket or device — of a source given to the interpreter, without
   special mode bits; a new entry the walk cannot read (a directory without
   permissions, a name that is not UTF-8) is unexpected too. New files are
   hashed (opened without following links and without blocking).
4. **Record**: the new entries join the manifest with `derived: true`,
   sealed like everything else (`0444`/`0555`, `unsealed` 0644/0755).
   Then the slot is sealed and published as before.

Failures: an interpreter that does not start, exits non-zero, times out,
or writes anything unexpected → everything new (names that are not UTF-8
included) is removed and the tree is
published without bytecode, as before (`BAZEL_RS_DEBUG_PYC=log` says why
on stderr). The only error is an entry of the repository's that changed or
vanished during the compile: the identity was computed from it, so the
fetch fails (the next command executes the rule again).

`BAZEL_RS_DEBUG_PYC=off` disables it; `scripts` also accepts a `#!` script
as the interpreter (the tests' stand-in). Like every `BAZEL_RS_DEBUG_*`
variable these keep the process from saving an analysis snapshot.

### Measured (P9 repro, rules_python 1.9.0 / Python 3.13)

The runtime takes the compiled files: `python -v` loads every stdlib
module of the repro from `__pycache__` ("matches"), except the archive's
three stale `encodings/` files (see above). Compiling the 1,027 missing
files takes 0.78 s (8 processes; 1.7 s with one). Release builds, main
5af1a9a6 against p9-pyc, sources under `/home/coder` (cold = fresh cache
with the downloads seeded, then two warm runs with
`--nocache_test_results`):

| | main | p9-pyc | genuine (corpus-rerun4) |
|---|---|---|---|
| repro: 20 startups | 6.32 / 6.25 / 6.09 s | 1.19 / 1.34 / 1.40 s | 1.51 s |
| repro: `-X importtime` asyncio | 1,028–1,102 ms | 145–211 ms | 158 ms |
| repro: command wall, cold / warm | 12.4 / 7.7 / 6.9 s | 7.2 / 2.5 / 1.9 s | |
| rules_py `unpack_test` | 15.2 / 15.4 / 15.4 s | 4.6–4.7 s | 4.5 s |

rules_python 2.x (~/code's 2.4.4) is not affected: its
`python_repository` replaces every `__pycache__` by a link to
`/tmp/rules_python_pycache/<hash>/<repo>/...` (or `$XDG_CACHE_HOME`,
`$TMP`; `/dev/null` when it cannot create one), which Python writes at run
time. Detection skips every source whose `__pycache__` is a link (a first
version compiled through them, writing outside the tree), so such a tree
gets no compile and costs nothing: ~/code's cold `build --nobuild` of a
Python tree is unchanged (see the p9-pyc report).

### Design and soundness notes

- **Identity**: `content_view` (the identity's bytes, the receipt's
  `semantic_digest` core, every "same content" comparison) drops derived
  entries, so a tree has the same identity with or without bytecode, on
  every machine, whatever the compile produced (bytecode is not
  reproducible byte for byte). A republication of the same identity
  compiles its own files: different bytes, same meaning.
- **Verification**: derived entries are ordinary entries of `files` for
  every check of the tree — the warm stat/hash verification
  (`verify_snapshot`, `tree_view` in the full mode), the published-tree
  checks (`check_published_tree`, `manifest_inventory`), the fingerprint
  refresh. A tampered, removed or extra pyc is a mismatch exactly like a
  changed source: the repository executes again and the tree is replaced.
  The existing-tree check of a re-execution verifies the published tree
  against our content plus its manifest's derived entries and keeps it.
- **Semantic digest** (selection receipts): unchanged for manifests
  without derived entries; with them, the derived view is framed in too,
  so a receipt names the listing analysis could see.
- **Remote repository contents cache**: `upload_publication` drops
  derived entries; a hit is published like an execution and compiles its
  own bytecode (if the host can run the interpreter).
- **Analysis snapshot**: a tree's REPO record keys every entry below its
  root by lstat (derived ones included) and its manifest; a republished
  tree has new inodes and a new manifest, so a snapshot of the old one
  misses. The store's own taint/re-probe logic is unchanged.
- **GC**: trees are collected as wholes; derived files are inside them.
- **Older binaries** (manifest format unchanged): they ignore the unknown
  `derived` field and treat the entries as content. They verify them like
  any other entry (all bytes on disk stay checked), their identity
  comparison sees "different content" and republishes the tree without
  bytecode once. No binary trusts more than what is on disk.
- **Mutable copies** (`restore_mutable`): derived files are copied with
  their unsealed modes like any file.
- **Local repository rules** (replayed, compared by their snapshot
  digest) and self-referencing slots are never compiled.

Executing a downloaded interpreter during the fetch: it is the binary the
build runs anyway (every `py_test` and `py_binary` of the toolchain,
unsandboxed under `standalone` or processwrapper-sandbox; rules_python's
pip rules such as `whl_library` run it through `rctx.execute`), so this
adds no new trust. The run is still
narrowed: empty environment, isolated mode, no network where namespaces
exist, a time limit, its own process group (killed as a whole at the end),
the tree as working directory; it can write
wherever the user can (no file-system sandbox), so the before/after walk
only guards against accidents, not against a hostile binary (which could
equally act during any test). A hang costs at most 60 s once per
publication; memory is that of up to 8 small Python processes.

### Visible differences (documented, not hidden)

- The published tree holds `__pycache__/*.cpython-3N.pyc` for every stdlib
  module from the first build on; genuine's tree gets them for the
  imported modules once a process ran (109 after the repro's test), and
  stays without them under linux-sandbox. rules_python's globs exclude
  `**/__pycache__/*.pyc*` (python_repository.bzl:150-157), so action
  inputs and keys do not change. A glob over the tree without that
  exclude (`glob(["lib/**"])`), a `repository_ctx` listing of another
  repository's tree (`rctx.path(...).readdir()`) or `find` in an action
  sees the files on the first build, where genuine sees them only after
  a first use (and its later builds then differ from its first one the
  same way). tests/python_bytecode.rs pins this.
- An older rules_python whose toolchain `files` glob lacks the
  `__pycache__` exclude, with a writable `lib/` in genuine, already makes
  genuine's action inputs depend on which modules ran before; here such a
  glob takes the compiled files into the inputs of every action using the
  toolchain, from the first build on. They are derived, not reproducible
  byte for byte, so those action keys differ between machines (and after a
  republication) and the remote/disk action cache misses across them:
  performance only, the outputs are the same. rules_python 1.9 excludes
  them (python_repository.bzl:150-157); 2.x links `__pycache__` out of
  the tree and is not compiled at all; a version or a custom toolchain
  without the exclude would show this.
- Hiding derived entries from globs and listings was not implemented:
  the glob layer would need each tree's manifest, and the files are on
  disk for actions and tools anyway, so a hidden view would disagree with
  what processes see. It can be added if a project depends on it.
- Not covered: pip-installed wheel trees (`whl_library`; a second phase
  would compile them with the matching interpreter), interpreters in
  other layouts (system Pythons, `python3.Nt`), the archive's own stale
  pycs.
