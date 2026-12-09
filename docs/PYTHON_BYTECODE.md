# Python bytecode in sealed repository trees (P9) — design, not implemented

Status: **analysis only, no option implemented** (branch b98-b99, 2026-12-09).
The lead decides. The corpus finding is in docs/OSS_CORPUS.md ("New bugs
(corpus-rerun4)", P9). Measurements are from the scratch
`/tmp/opencode/w/p9-scratch` on the host.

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

B99 (committed on this branch) is a precondition for any answer that
ships pyc files. Extracted files now carry their archive mtimes as in
genuine (`os.py`: 1704067200 in both tools), so a pyc built against a
source stays valid. The three pyc files the python-build-standalone
archive ships (in `encodings/`) are valid now, where before they were stale.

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
