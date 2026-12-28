# Action input staging and output publication without copies (N36)

Native actions run in a fresh per-action execution root
(`<cache>/work/<key>-<pid>-<n>/execroot`, `src/action.rs`) — except, since
B103, standalone spawns, which run in the workspace's persistent execution
root `<state>/execroot/_main` (docs/LOCAL_EXECROOT.md): there sources are
reached through the symlink forest and only generated inputs are placed, as
the same store hardlinks with the same distinct-inode copies, verified the
same way. Until N36 every
input was read into memory and written again as a copy into that root, every
output was read and written again into the completed cache entry, and
`actions.symlink` outputs were copies. Large shared inputs (SDKs, toolchains,
`node_modules`) were copied once per action, and one source reachable at two
input paths (rules_cc `_virtual_includes`, `actions.symlink`) became two
inodes, unlike Bazel, where both resolve to one file (clang's `#pragma once`
keys on file identity).

## Design

**Content-addressed store.** `<cache>/cas/<sha256>-<mode>` holds one inode per
content and executable bits. Blob modes are read-only: `0444` plus the keyed
executable bits of the input (`0555` for generated outputs, which Bazel makes
`0555`, `OutputPermissions.READONLY`). A blob is valid when it is a regular
file with that mode, the expected size and the digest in its name; an invalid
blob is removed and recreated.

**Input staging = hardlinks.** A process action's input files are hardlinked
from their blobs into the execution root; tree inputs become real (writable)
directories of hardlinked files. A sandboxed spawn's tree input (the
`sandboxed` and `processwrapper-sandbox` strategies; B105) is presented as
genuine's sandboxes present it: only the tree's files and the directories
above them (0755 under the umask, as SandboxHelpers.createDirectories makes
them; no empty subdirectory, since SpawnInputExpander expands a tree into
its files and TreeArtifactValue holds no directories), and a tree without
files — empty, or holding only empty directories — as a private copy of its
directories with the published tree's mode 0555 (genuine: a symlink to the
published tree, read-only), so that writes into it fail like genuine's.
The copy, not a link: a spawn running as root ignores the modes, and a link
would let it write into the cache's published tree, which other actions and
workspaces reuse and nothing checks after the spawn (`stage_sandboxed_tree`;
docs/TREE_SYMLINKS.md; genuine capture tests/fixtures/sandboxed_tree_inputs).
A test's tree runfile without files is the same read-only copy at the tree's
execution-root path, under every strategy (`stage_fileless_tree`). Unsandboxed
spawns see the published tree (docs/LOCAL_EXECROOT.md); sandboxed persistent
workers and Java compilations keep the unsandboxed staging. This is
Bazel's hermetic linux-sandbox
(`--experimental_use_hermetic_linux_sandbox`,
`sandbox/LinuxSandboxedSpawnRunner.java:351-366` selects
`HardlinkedSandboxedSpawn`), which hardlinks inputs and falls back to a copy
when the hardlink fails (`sandbox/HardlinkedSandboxedSpawn.java:75-102`;
`AbstractContainerizingSandboxedSpawn.createInputs`, `:157-180`). Bazel's
default sandboxes stage symlinks instead
(`sandbox/SymlinkedSandboxedSpawn.java:128-129`), and local execution runs in
the execroot symlink forest (`buildtool/SymlinkForest.java:145-161`). Native
chooses hardlinks because:

* they keep native's snapshot guarantee: the action sees exactly the keyed
  bytes even if a source changes during the build (a symlink to the source
  tree would expose the live file);
* the store's inodes give one identity for a file reachable at several
  input paths (`stat -L` equality, as Bazel's symlinks give), and distinct
  artifacts with one content distinct identities ("Distinct artifacts,
  distinct inodes" below);
* no input byte is copied after the first time its content is seen.

**Since B34 (docs/INPUT_MODES.md) a settled source file is staged as a link
to the live file instead**, as genuine stages it, so a process sees the
source's own mode, modification time and link; the snapshot guarantee is
kept by verifying the file at staging and checking it after the process
(a change, or another inode at its path, fails the action). Blob staging
stays for generated files, for sources modified less than 2 s before
staging, for sources on filesystems stamped by another host's clock, and
under the `sandboxed` strategy for sources below a root the sandbox lets
the spawn write, such as `/tmp` (`BAZEL_RS_LIVE_SOURCES=0`: every source,
as before). What follows describes blob staging.

Bytes from outside the cache (sources, external repositories) are copied into
the store **once** (a streamed, digest-verified copy; the user's files are
never linked, chmod'ed or otherwise touched). Files the cache already owns
with the blob's mode (published outputs) are linked into the store, not
copied — but never a file of the repository store (`repositories/`), even a
read-only one with the blob's mode (rules_python makes its interpreter's
`lib/` 0444): the direct repository store keeps one link per tree file and
rejects a hard-linked one when it verifies the tree, so such a link made the
repository re-execute on the next command and be republished over its
read-only tree (test
`read_only_repository_files_are_copied_into_the_store_never_linked`). Native
writes and transforms (symlink, template) spawn no process and stage nothing.

**Read-only inputs and verification.** Because staged inputs share the
store's inode, a process writing an input in place would corrupt the store.
Blobs are therefore read-only (an ordinary write fails with `EACCES`), and
after every process the executor re-checks each staged inode's size, mtime
and mode (through its execroot path, or the store path when the process
replaced the execroot entry). A change fails the action like
`LinuxSandboxedSpawnRunner.checkForConcurrentModifications`
(`:478-521`; message `input dependency <path> was modified during
execution.`) and the damaged blob is removed before any other action can
stage it. Ctime is not compared (Bazel's `FileContentsProxy` does): hardlinking
a blob updates its ctime, so concurrent staging would be mistaken for writes.

**Output publication = rename/hardlink.** A completed output file is
normalized to `0555` in the execution root, hashed, linked into the store and
the store inode is linked into `completed/outputs/<name>`; identical outputs
therefore share one inode. When a hardlink fails the file is renamed into place
(Bazel moves sandbox outputs by rename, falling back to a copy,
`sandbox/SandboxHelpers.java:178-236`), and only then copied. Tree outputs are
renamed as a whole, each file is replaced by its store inode, then directories
become `0555` deepest first. An output file sharing its inode with another
file (`nlink > 1`: a tool hardlinked an input into its output, as bazel_lib's
`copy_to_directory` does) is first replaced by a private copy, so neither the
mode change nor the store link reaches the other file — a repository tree
file staged as a link (OpenROAD's libcxx `copy_file` + `copy_to_directory`)
was made `0555` and hard-linked into the store, failing every later action
that staged it (`changed while it was being staged`) and republishing the
repository. Genuine chmods the shared inode and never re-checks it. The completed directory is renamed into
`actions/<key>` as before.

**Read-only output directories (B112).** An action may leave directories of
its tree output read-only or unreadable: `chmod 555 "$1"`, `chmod -R 555`,
`chmod 000` of a subdirectory, or bazel-skylib's `copy_directory` of an
`empty_directory` (`rm -rf "$2" && cp -fR "$1/" "$2"`: a spawn sees a tree
without files read-only, as genuine's does, so the copy is read-only too).
rename(2) of a directory without write permission to another parent fails
(`EACCES`: its `..` entry must be rewritten), and nothing can be linked,
replaced or removed in it, so publication failed with `cannot publish tree
…: Permission denied`. Genuine renames a sandboxed tree out of its sandbox
or copies it when the rename fails (SandboxHelpers.moveOutputs) and makes
every entry `0555` before it lists a directory (TreeArtifactValue.visitTree,
ActionOutputMetadataStore's `setPathPermissions`). Natively the tree's walk
(`walk_tree`, an output tree) gives every directory no link led to its
owner's `rwx` where it lacks a bit, before listing it — the root, a nested
read-only directory holding a file publication replaces by its store inode
or unshares (`nlink > 1`; an unreadable shared file is made readable for
its owner first, as genuine chmods it), an unreadable directory — never
through a link (`owner_writable_directory`: an `O_NOFOLLOW` descriptor and
`fchmod`; one its owner cannot open through an `O_PATH | O_NOFOLLOW`
descriptor and `/proc/self/fd/N` on Linux, `fchmodat(AT_SYMLINK_NOFOLLOW)`
on macOS: `chmod_unopenable`); the rename and each replacement retry once
after making their directory writable again should anything have changed
it since. An output whose parent the action left read-only (`chmod -R 555
$(RULEDIR)`: a tree, a file's rename fallback, an unresolved symlink
output) is moved the same way: on `EACCES` its parent (in the execution
root) is made writable too and the rename retried (`rename_output`;
genuine copies a sandboxed spawn's outputs when the rename fails and leaves
a standalone spawn's in place). Publication then
seals the tree as always (directories `0555` deepest first, the root
`TREE_ROOT_MODE`), whatever modes the action left. The same rule holds
wherever a directory an action may have left read-only is renamed or
emptied: the trash's renames of a reused root's subtrees (B105's read-only
trees without files go in the background again instead of at once), the
standalone execution root's replacements and output removals
(docs/LOCAL_EXECROOT.md), the removal of work directories (also those
`--sandbox_debug` keeps, swept once their command ended), the cache's
collection and `clean`. An output that still cannot be published is a
failed action on the action-failure console, never native's fatal report:
a sandboxed spawn's as genuine's `Could not copy outputs from sandbox: …`
(an EnvironmentalExecException, exit code 36). What checkOutputs rejects —
a missing output, a tree whose walk failed (`error while validating output
tree artifact …`), an unresolved symlink output that is no symlink, a file
output that is a link that does not resolve once the sandbox is gone
(`output 'P' is a dangling symbolic link`, a genrule's `declared output
'P' …`; an absolute link into the action's sandbox or temporary directory
too), a file output that is or resolves to a directory (`output 'P' of L
is a directory but was not declared as such`, only the first such output,
as checkForUnsoundDirectoryOutput returns there), a FIFO or other special
file (genuine blocks reading a FIFO; natively `expected regular file`) —
is reported per output in output order, then `… failed: not all outputs
were created or valid`, exit 1. A file output that is a link to a regular
file (another output, a host file) is genuine's output too (its metadata
read through the link): natively the link is replaced by a copy of that
file before anything is published, then published like any output (0555,
its store inode), as a tree's links are (docs/TREE_SYMLINKS.md; `lstat`
and `readlink` differ, and a link to a host file shows 0555 instead of the
host file's mode). The publication failure that remains is reported with
BuildFinished's `sandbox { code: COPY_OUTPUTS_IO_EXCEPTION }` for a
sandboxed spawn. Genuine capture:
tests/fixtures/readonly_tree_outputs (tests/readonly_tree_outputs.rs:
sandboxed, `local` and `standalone`, published trees and a consumer's view
equal to genuine's; the read-only rule output directories, the link
outputs and the failing file outputs of `bad/`, sandboxed and local).

**`actions.symlink` outputs are real symlinks.** Like
`SymlinkAction.execute` (`analysis/actions/SymlinkAction.java:218-238`:
`outputPath.createSymbolicLink(targetPath)` with the input's absolute path,
after deleting the pre-created tree directory, `:232-236`), the published
output is a symlink to the target's absolute input path: the workspace source
file, or the producer's published output (a symlink of a symlink is a chain).
`lstat` sees a symlink; `stat` sees the target's bytes, mode and inode. Tree
targets give a symlink to the target tree. When a symlink output is an input,
the executor follows such published links (only symlinks below
`<cache>/actions/`; any other symlink input is still rejected) and stages the
target's blob, so the header and its alias are one inode inside the
consumer. A cache hit requires the symlink to still name the recorded target
with the recorded digest and mode.

**Digests.** Inputs are hashed by streaming (the previous executor held every
input in memory). A process-wide memo keyed like Bazel's
`DigestUtils.CacheKey` (`vfs/DigestUtils.java:36-60`: device, inode, size,
mtime, ctime) avoids re-hashing a shared input for every action. A state read
is remembered only when it was settled: its timestamps at least 2 s older
than the start of hashing ("racy git"), so neither a same-size rewrite nor a
new file that reuses the inode number can show it again. Files the cache owns
are keyed without ctime (every link() moves it) and with their birth time
instead, which must be settled as well; what the executor itself produces
(blobs, published outputs) it remembers in a racy state only by path
("Per-process memos" below). Since L2-W2 the digests also persist across
commands, there keyed with the ctime of repository tree files
(docs/DIGEST_MEMO.md).

## Per-process memos (L2-W1)

Within one command (one process) the executor inspects what the cache owns
once, like Bazel's per-build file metadata, instead of once per action:

* a published tree artifact (`actions/<key>/outputs/...`) is read once and
  shared (`Arc<Tree>`) by every consumer; its producer seeds the entry when its
  cache entry validates or when it publishes the tree, and drops or replaces
  it whenever it publishes again;
* a file of the content-addressed stores is read once, by path: the blobs
  `cas/<blob>` and the files of the repository tree stores
  `repositories/{trees,direct/trees,git/trees,builtins/trees}/<identity>/...`
  (registry modules, repository-rule results, Git sources, the embedded
  `bazel_tools`). Nothing else below `repositories/`: module extensions and
  repository rules run arbitrary code in `modextwd/` and the repository
  directories `external/<name>` (a link to a tree, or mutable), and
  downloads, locks and manifests are no trees;
* the directories of `actions/`, `cas/` and those tree stores are lstat'ed
  once to establish that they are real directories;
* many inputs (an SDK) or tree files are hashed on helper threads taken from
  one process-wide budget of as many threads as cores; a call that finds it
  exhausted hashes on its own thread, so execution never runs more than
  `--jobs` workers plus that many helpers (and the process's few other
  threads).

Since perf-cache-hits (a warm no-op build of ~/code's `//src/ts/...`
checks 24,608 cached actions; see "Cache checks of published trees" below
for the measurements):

* every other published output — a file, an `actions.symlink` output and
  what it resolves to when that is a published output or a file of the
  immutable stores, an unresolved symlink's link text — is read once per
  process too: its producer's valid cache entry seeds the **output memo**
  (`action::OutputMemo`) with exactly what a consumer's read would return,
  and drops it before it publishes the entry again (`forget_outputs`, also
  for the symlinks of other entries that resolve into it). Consumers used
  to inspect each such input again (a TypeScript build: ~300k inputs, most
  of them `node_modules` links and published files);
* the directories of paths outside the cache (the workspace's sources,
  local repositories) are lstat'ed once per process to establish that they
  are real directories (`source_directories`), like Bazel's per-build file
  system values, instead of once per input (~90k lstats of ten ancestors on
  a TypeScript no-op); the input itself is still inspected (lstat and
  digest) on every use, and a path through a symlink still fails exactly as
  before;
* a cache-owned directory is verified by opening the chain below its
  deepest verified ancestor one component at a time (`O_PATH | O_NOFOLLOW
  | O_DIRECTORY`, relative to the parent's descriptor) instead of one
  absolute-path lstat per directory (`verify_directories`): on overlay
  filesystems absolute-path lookups serialize across threads
  (crate::dir_stamps). `openat2(RESOLVE_NO_SYMLINKS)` was measured and is
  ~70x slower here;
* the file, output and verified-directory memos are sharded by path (64
  shards): a warm build's workers look them up ~1M times at once;
* a store file being read is read by one action at a time (single flight:
  the others take the result from the file memo), and each action reads its
  memo misses from its own starting point, so the actions that start
  together (all reading one toolchain) do not queue behind each other;
* the cache's `actions/`, `locks/`, `work/` and `cas/` directories are
  created (and the cache root canonicalized) once per process instead of
  per action (5 `mkdir` and two `canonicalize` — a `readlink` per path
  component — per action before); a test that removes a cache meanwhile is
  served by creating them again when an action's lock is missing;
* a valid cache entry is accepted without taking its lock: entries are
  published by an atomic rename and only ever removed, so a check that finds
  every output valid found one complete entry, and a check racing a removal
  fails and takes the lock. The lock serializes checking and executing one
  key across processes; it never protected an entry after its check. Tree
  stamps (below) are written under it.

The memos are bounded (256 Ki entries each, the tree memo 1 Mi entries — a
TypeScript build's `node_modules` package trees hold ~430k, and a smaller
memo started over during a warm build so that consumers walked the trees
again; a few hundred MB at most in all; a memo that would exceed its cap
starts over).

**Trust.** These areas are written only by bazel-rs: published outputs and
blobs are read-only and replaced only by republication, and repository
trees are only ever replaced as a whole; the trees a command materializes
are verified before any action runs. Not every tree file an action reads is
in such a tree: a cached `actions.symlink` output can point into an older
identity of a repository that no command materializes or verifies any more.
An edit under `<cache>/{actions,cas,repositories/<tree stores>}` made while
a command runs, after its memos took their first look, is not re-detected by
that command; the next command starts with empty per-process memos,
verifies the trees it materializes again, and takes a repository tree
file's digest from the persistent digest memo only for the file's exact
change time, so it also re-reads an edited file of an old identity
(docs/DIGEST_MEMO.md, "Trust"). Staging still verifies
what it links: an existing blob by mode, size and digest, a new blob by a
digest-checked copy (a file the cache owns that already has the blob's mode
is hardlinked instead and its digest checked after linking), a repository
tree file that an executable is linked to (below) by mode, size and digest,
all through the stat-keyed digest memo (the tree file by its change time);
a copy or tree file whose bytes no longer match fails the action
(`input ... changed while it was being staged`), and every staged inode is
re-checked after its process ran. Execution roots (`work/`) and the
working areas of repository rules and module extensions keep the full
checks on every use; paths outside the cache keep them for the file itself
(its directories once per process, above).

**The digest memo answers only for a file state it observed**
(fix-digest-memo, `action::DigestMemo`). A file deleted and replaced by one
of the same size inside one timestamp tick usually passes its inode number
on at once, with identical modification, change and birth times (always on
overlayfs). The memo used to answer by that stat key alone, for any path, and
it remembered an output it had just hashed for publication unconditionally
(and any owned file whose modification time was old): an output in an
execution root whose content's blob already existed is not linked into the
store and goes away with the execution root, so a new output of the same size
created in the same tick by another action got its digest, and the old
content's blob was published as that action's output — in about one of four
cold builds of 4,000 equal-size write actions, and every later build took
the wrong output from the action cache. Now:

* a state read when it was settled (modification and change time, for a
  cache-owned file modification and birth time, at least 2 s older than the
  read) answers for every path of its inode: no file created or changed after
  the read can show it again;
* a racy state answers only at the path where this process established the
  content: a blob it validated or created (its name is its content) and a
  published output linked to such a blob. Every removal or replacement of
  such a path by the process forgets it: an invalid blob removed by
  `blob_valid` or `check_staged`, a store candidate renamed over a blob, an
  action entry removed to be published again (`forget_published`);
* an output being published is hashed without being remembered by its path
  (the execution root goes away); its state is handed to the blob it is
  linked into (`ensure_blob_hashed`), so it is still read once.

The persistent memo receives trusted records only from such knowledge (a
settled state, or content established on that path), never from a stat key
alone; see docs/DIGEST_MEMO.md, "What is recorded". Unit tests
`a_new_file_never_inherits_a_deleted_files_digest`,
`outputs_of_one_size_are_published_with_their_own_content`,
`stale_states_never_reach_the_persistent_table`; CLI test
`outputs_of_one_size_keep_their_own_bytes` (tests/digest_memo.rs).

## Cache checks of published trees (perf-cache-hits)

A cache check used to walk every published tree artifact of the entry and
every published runfiles tree (list each directory, lstat every entry, look
every file's digest up, `readlink` every runfiles link) on every command: a
warm no-op `build //src/ts/...` on ~/code made ~2.1M `statx` (1.65M on
stored npm package trees), 518k `readlink` and 124k `mkdir`, created 8,183
threads and spent ~150 s of kernel time in 6.5 s of wall time. Source:
`src/action/tree_stamps.rs`, `src/dir_stamps.rs`.

**Directory stamps.** Once a full check found a published tree valid, the
entry keeps, next to its manifest, the stamp of each of the tree's
directories (`actions/<key>/tree-stamps`): device, inode, mode, modification
and change time. A directory's change time moves with every entry added,
removed or renamed in it and with every change of its own mode or times, so
while every directory still shows its stamp the tree still has exactly the
names, and each name exactly the inode, that the full check found. The next
check opens each directory relative to its parent's descriptor (`O_PATH`,
never through a symlink) and compares the stamps, then takes the files from
the manifest (digests, modes) and the stamp (sizes) without inspecting them,
like the per-process memos take a published output's metadata once per
command. A runfiles tree is stamped the same way (its `dir` entries), its
listing (links and empty files) then not read again; its executable sibling
is still checked.

* **Trust.** The tree's files are store inodes, read-only like every
  published output, and follow their trust (docs/DIGEST_MEMO.md, "Trust"):
  an in-place edit of a file's bytes (after a `chmod`) is not re-detected by
  a cache check — before, one that kept size, modification time and mode
  was not; now none is, as long as no directory of the tree changes. Any
  change of the tree's structure is (an added, removed, renamed or replaced
  entry, at any depth), and so is a directory replaced or moved (its inode
  or change time), or a symlink in its place. Staging still verifies every
  blob it links by mode, size and digest (above), so an executed consumer
  never runs on bytes other than the keyed ones.
* **Settled only.** A stamp is recorded only for directories whose
  modification and change times were at least
  crate::digest_memo::RACY_MARGIN (2 s) older than the start of the check
  and that the full check left unchanged, so no later change can show the
  stamped state again (a change inside the same timestamp tick as the
  stamp would). A tree published just now is therefore walked once more by
  the next check, which stamps it.
* **Format.** `BZRSTSTP`, format version 1 (u32), the first 8 bytes of the
  body's blake3 hash, then a postcard body: the blake3 of the manifest's
  bytes (stamps of another manifest never count) and, per stamped output
  (index, tree or runfiles), the directory stamps (root first, then the
  manifest's directories in order) and the file sizes. A missing, foreign,
  corrupt or non-matching stamp file means the full check, which writes a
  new one (atomically, under the entry's lock). Stamps are written only when
  they change: a no-op build writes nothing. Entries published again lose
  their stamps with the entry; binaries without stamps ignore the file
  (their manifests and keys are unchanged), so caches stay shared both ways
  (a cache of the master binary gives 100% hits to this one and vice versa).
* **Switch.** `BAZEL_RS_VERIFY_OUTPUTS=full` never trusts a stamp: every
  check walks the trees (and records stamps).
* `PERF-STAGE cache-check setup=<s> prepare=<s> lock=<s> validate=<s>
  hits=<n> misses=<n> trees: stamped=<n> walked=<n> stamps_written=<n>`
  (under `BAZEL_RS_TIMING`) sums the cache checks' phases over all workers.

**Measurements** (~/code 31caa52, private cache, release builds, warm no-op
`build` with an analysis snapshot hit, interleaved, shared 64-core machine;
wall / user / sys of the whole command):

| target set | actions | master 00e6d59 | perf-cache-hits |
|---|---|---|---|
| `//src/ts/...` | 24,608 | 6.53–6.77 s / 20 s / 151 s | 1.50–1.56 s / 13 s / 7–9 s |
| `//src/beyondwork.ai/bworker/...`¹ | 9,853 | 3.17–3.48 s / 11 s / 68–75 s | 1.36–1.47 s / 8 s / 4–5 s |
| `//src/beyondwork.ai/tools/oauth2token/...` | 692 | 0.33 s / 0.6 s / 1.3–1.5 s | 0.30–0.31 s / 0.55 s / 0.7 s |

¹ without `//src/beyondwork.ai/bworker/docsfilter:docsfilter_test`, whose
dependency `//src/python:docstar` fails to execute (also with master).
Peak RSS of the TS no-op 1.32–1.36 GB → 1.45–1.48 GB (the larger tree memo
and the output memo). The microbenchmark behind the descriptor-relative
lookups (this host, overlayfs): an absolute-path `lstat` of a deep cache path
costs ~2.5–3 µs whatever the number of threads (it does not scale), a
one-component `fstatat` from the parent's descriptor ~1 µs on one thread and
~0.3 µs per call with 64 threads.

## Cache keys

The action key is unchanged (`native-action-v5`, including the symlink
action's framing of the target's mode); `tests/configured_target_keys.rs`
pins pass unchanged. Manifests record symlink outputs and are
`native-action-v7`; pre-v7 entries (v5 from main, v6) rebuild once. (N42 later
moved the key identity to `native-action-v6` for exact action environments,
docs/ACTION_ENV.md; the N41 x N42 merge moved key and manifests together to
`native-action-v8`, docs/REMOTE_CACHE.md: pre-v8 entries rebuild once. The
manifest schema is unchanged. N41's compiled-in genrule-setup.sh is stored as
an executable `cas/` blob and staged like every input; remote cache hits are
written into the execution root and published through this store.
fix-digest-memo moved the manifests alone to `native-action-v9`: entries of
the binaries whose digest memo could publish another action's output are
never trusted, so every cache executes its actions once more; the keys stay
`native-action-v8`, docs/DIGEST_MEMO.md "Upgrade note".)

## Trade-offs and limits

* Staged blobs are `0444`/`0555`, not the source's mode: a source `0644`
  header staged as a blob reads as `0444` inside the action (Bazel: `0644`,
  writable under local execution and processwrapper-sandbox, read-only
  mount under linux-sandbox). Since B34 settled sources are live links and
  show their own modes (docs/INPUT_MODES.md); blobs remain for generated
  files (Bazel: `0555` too) and for just-modified sources. Executable bits are unchanged and keyed. Actions that write
  their inputs in place fail (Bazel's sandboxes also forbid or discard this);
  so do metadata changes of a staged input (`touch`, `chmod`), which Bazel's
  hermetic sandbox also reports, while its symlinking sandboxes pass them on
  to the source file.
* Distinct artifacts with identical contents are distinct inodes inside an
  action, as in Bazel ("Distinct artifacts, distinct inodes"); the further
  ones cost a persistent copy each.
* Published outputs share inodes with the store and with each other (so do
  their links in the output tree, `bazel-bin`; Bazel: separate files, see
  "Distinct artifacts, distinct inodes"); editing one in place (after `chmod u+w`) edits all and is detected (digest
  mismatch) on next use. A process that forges size, mtime and mode after an
  in-place write is not detected (execution is sandboxed by default since
  N59, but the Landlock sandbox leaves metadata operations unrestricted and
  denies nothing for `standalone`/`no-sandbox` actions or a store below a
  sandbox-writable root such as `/tmp`; docs/SANDBOX.md).
* Once the action's process exits, every process it left — its process group
  and the descendants that left the group (`setsid`, a daemon) — is killed and
  reaped by the action's supervisor before its staged inputs are re-checked and
  its outputs hashed (docs/PROCESS_WRAPPER.md; Bazel's process-wrapper is a
  child subreaper that does the same, `process-wrapper-legacy.cc`
  `WaitForChild` and `TerminateAndWaitForAll`, and its linux-sandbox ends a PID
  namespace), so a background process the action started cannot change a
  published output whose digest this command and, through the persistent
  digest memo, later commands trust.
* Inside the action every input staged as a blob is a regular file (settled
  sources are links to the live file since B34); Bazel's sandboxes show
  symlinks (a test's runfiles are symlinks since B15, to their staged exec
  paths and to live sources, docs/RUNFILES_TREES.md "Test runfiles") (a source directory's dangling symlinks stay symlinks,
  docs/SOURCE_DIRECTORIES.md). `readlink` of a published symlink output names a native path
  (workspace source or cache entry), like Bazel's absolute execroot path.
  One exception (below): an executable aliasing a repository file.
* The store persists one copy of each distinct input/output content until
  the cache's garbage collection removes blobs no entry links and abandoned
  `.tmp-*` files (docs/CACHE_GC.md).
* Cross-device or link-limited filesystems (`EXDEV`, `EMLINK`, ...) fall back
  to copies for staging and to rename/copy for publication (unit tests
  `failed_hardlinks_fall_back_to_copies`, `emlink_hardlink_failures_fall_back_to_copies`).
* A blob removed between its validity check and the link (a concurrent
  damaged-blob removal) is ensured once more and linked again.
* The digest memo keys a cache-owned file (blob, published output) without
  its ctime, since every link() to it bumps that (keyed by inode, size, mtime
  and birth time; settled by mtime and birth time): an in-place edit that
  restores size and mtime is not seen, as for the staged-inode check above.
  Since L2-W2 such digests also persist across commands; repository tree
  files persist only with their ctime, because a
  command verifies only the trees it materializes (docs/DIGEST_MEMO.md,
  "Trust").

## Distinct artifacts, distinct inodes

The store keeps one blob per content and mode, and staging used to hardlink
every input file to its blob: two distinct artifacts with identical bytes
(two sources, two generated files, a copy of a source, a tree artifact's
file) were one inode inside the action. Bazel shows them as distinct files —
its sandboxes link every input to its own execroot file or source, its
runfiles trees link to those, and its outputs are separate files — so tools
that detect hard links by inode (`tar`, `bsdtar` with an mtree spec, `cp
-a`, `rsync -H`) recorded links between files that are unrelated in Bazel.
On ~/code, rules_js's `js_image_layer` stored
`.../main.runfiles/_main/src/website3/package.json` (a copy to bin of the
source) as a tar hard link to the identical
`.../main/standalone/src/website3/package.json` of the Next.js standalone
tree; `//src/website3:image_structure_test` extracts a subset of the layer
that holds the former but not the link's target and failed with
`package.json missing`.

Now staging gives every distinct artifact of one execution root (an
action's, a test's runfiles, crate::test_runner) its own inode
(`DistinctInodes` in `stage_inputs`): the first artifact of a content and
mode is staged from the blob `cas/<digest>-<mode>` as before, the `n`th
further distinct artifact from the blob's `n`th distinct copy
`cas/<digest>-<mode>.<n>` (`ensure_copy`: a verified copy of the blob,
created on first use, then kept, validated, remembered and, when damaged,
removed exactly like a blob). An artifact is identified by its resolved
path (the workspace source, the published output; `actions.symlink` aliases
resolve to the artifact they name), so one artifact keeps one inode at all
its paths — its execution path, runfiles, aliases — as `stat -L` shows it
through Bazel's symlinks. Files of repository trees are links to their own
tree files already ("Repository files" below). The key, the manifests and
the published outputs are unchanged; only which store inode a staged path
links to changes.

The genuine capture `tests/fixtures/distinct_inodes` (capture.py,
reference_receipt.json; test
`distinct_artifacts_with_one_content_are_distinct_inodes`, unit test
`distinct_artifacts_with_one_content_are_staged_as_distinct_inodes`) pins the
inode partition of two sources, two genrule outputs, a copy of a source, a
tree file (all `same\n`) and an `actions.symlink` alias of a source, as an
action's inputs, a tool's runfiles and a test's runfiles, standalone and
sandboxed: genuine and native both show six distinct inodes and the alias on
its source's. (Native shows regular files where genuine shows symlinks, the
difference declared since N36.)

**Disk and time** (~/code, private caches, same binary but this change,
repositories fetched first; the machine was shared, timings indicative):

| | cold `build //src/beyondwork.ai/tools/oauth2token/...` (692 actions) | then cold `test //src/website3/...` (13,172 actions) |
|---|---|---|
| before | 34.8-47.8 s, `actions/`+`cas/` 545 MB | 350-351 s, 8.09 GB, image_structure_test FAILED (9/10) |
| distinct copies (this change) | 33.6-44.5 s, 545 MB | 359 s (paired with 351 s), 10/10, 9.64 GB (+1.55 GB: 25,864 copies, 1.39 GB of them a first copy of ~17,500 contents) |
| also separate published outputs (rejected) | 38.2 s, 787 MB (+44%) | 361 s, 10/10, 14.24 GB (+6.15 GB) |

The copies are what one execution root needs at most: on ~/code mostly the
Next.js standalone tree's copies of `node_modules` files (prebuilt native
binaries of ~100 MB among them) beside the package store in the image layer
and test runfiles; the oauth2token build needs none. Publishing every output
as a file of its own (renamed into place instead of linked to an existing
blob), which would also give the output tree Bazel's separate files, was
measured and rejected: it stores every duplicate output again (rules_go
builds the standard library in the exec and target configurations with
identical results: +242 MB on oauth2token; +4.5 GB more on website3) and
fixes nothing a process of the build sees. So published outputs with one
content still share their blob's inode, also in `bazel-bin` (declared
difference; the capture's `output_tree_*` lines). Without reflinks on ext4,
there is no cheaper way to give hardlink-staged artifacts distinct inodes.

## Repository files: links into their tree

Every input file of a process that is — or resolves through published
symlink outputs to — a file of a published repository tree is staged as an
absolute symlink to that tree file instead of a hardlinked blob
(`stage_tree_link`, `stage_input_file`): at its own execution path
(`external/<repo>/...`), as an `actions.symlink` alias below `bazel-out/`, as
a tool's runfile (`<tool>.runfiles/<repo>/...`) and as a test's runfile
(`stage_content_inputs`, crate::test_runner), files of tree and source
directory inputs included. Genuine Bazel 9.3 presents such a file as a
symlink into `<output_base>/external/<repo>` everywhere: its runfiles trees
are symlinks (SymlinkTreeHelper), its symlinked sandboxes link every input
(`SymlinkedSandboxedSpawn`) and its execroot reaches `external/<repo>` through
a directory symlink (`SymlinkForest`). A program that finds its installation
through its own resolved path then finds it complete in the repository tree:

* rules_nodejs's `bin/node` is a wrapper that follows `readlink` of its own
  path and runs the undeclared `nodejs/bin/node` beside it. As a staged blob
  it resolved to the runfiles directory and failed with exit 127
  (`.../bin/nodejs/bin/node: No such file or directory`; ~/code's
  `//src/beyondwork.ai/crossplane/testing/valuehunterlivedata:valuehunterlivedata_test`,
  data `@nodejs//:node`).
* CPython searches `lib/python3.X/` upwards from `realpath(argv[0])`
  (`Modules/getpath.py`). rules_python's PyCompile action runs
  `bazel-out/<exec>/bin/external/rules_python+/python/private/python3`, an
  `actions.symlink` of the hermetic interpreter (`py_exec_tools_toolchain.bzl`
  `current_interpreter_executable`); staged as a blob it resolved to itself
  and failed with `Could not find platform independent libraries <prefix>` /
  `No module named 'encodings'`.

The genuine capture `tests/fixtures/runfiles_repo_links` (capture.py,
reference_receipt.json; test
`runfiles_and_inputs_of_repository_files_link_into_their_repository`) pins a
test's runfile, an input run at its execution path and a tool's runfile, each
such a wrapper, under the standalone and sandboxed strategies (genuine:
local and processwrapper-sandbox): the runfiles are symlinks and every
wrapper runs its sibling.

Blob staging stays for everything else, where the digest guarantee needs a
copy of the keyed bytes: workspace sources that are not settled (settled
ones are live links checked after the process since B34,
docs/INPUT_MODES.md; before, every source was a blob — a declared
difference since N36), published outputs (already store inodes) and every
other path outside the repository tree stores (`REPOSITORY_TREE_STORES`; a
repository rule's working area, a symlinked-in source directory).

The key is unchanged (staging only). When it is linked, the tree file must
still be exactly the keyed input — size, mode and digest — or the action
fails with `input ... changed while it was being staged`. The key took the
digest from the per-process file memo, which keeps a store file's digest by
its path: without the digest check, a tree file rewritten in place after its
first read in this command would run its new bytes under a key computed from
the old ones (blob staging stages the blob of the keyed bytes instead). The
check hashes the file by its change-time key, so the digest memo answers
only for the unchanged file, never for a rewrite that kept the size and
restored the modification time (test
`tree_links_verify_the_keyed_content_when_staged`). After the process the
tree path itself is checked (the link in the execution root is the
process's own to replace): the same inode in a changed state (an in-place
write, `touch`, `chmod`) fails the action like a modified blob, and so does
another inode or none at that path — a file renamed over it, a removal —
unless the path holds a regular file with the keyed content and mode
(another process's republication of the same tree identity replaces every
inode by identical bytes and modes; test
`tree_links_count_replaced_tree_files_as_modified_unless_identical`). The
tree's file is never removed (the executor removes only `cas/` blobs).
Through the link a process cannot write to the tree file or next to it:
published trees are sealed (docs/REPOSITORY_SLOTS.md, "Sealed trees"; a
Python importing from a tree skips the `__pycache__` it cannot write, as it
does in rules_python's read-only `lib/`). A tree of an older binary, still
writable, that is written into makes the repository re-execute on the next
command (the store's verification). Tests:
`generated_executables_aliasing_tree_files_resolve_into_the_tree` (unit:
alias, own path, runfile and plain input),
`aliases_of_sources_and_outputs_keep_blob_staging` (unit),
`tests/tree_executables.rs` (CLI, sandboxed and standalone; aliases of a
repository file, a workspace source and a generated file; the genuine
capture above).

A program that goes the other way — from its resolved path up to the
directory holding the repositories and into a SIBLING repository by its
canonical name (toolchains_llvm's `cc_wrapper.sh` run at an absolute path,
B78) — finds it because the executor binds every repository it stages by
canonical name beside the trees before the process starts
(docs/REPOSITORY_SIBLING_NAMES.md; genuine capture
`tests/fixtures/realpath_siblings`).

`PERF-STAGE staging <s> calls=<n> tree_links=<n> blobs=<n>` (after
`execute.end`, under `BAZEL_RS_TIMING`) reports the summed wall time of input
staging over all workers and how many files took each path.

## Execution-root reuse (openroad-perf, P6)

Genuine reuses sandbox directories by default (`--reuse_sandbox_directories`,
SandboxStash, `SandboxHelpers.cleanExisting`: a stashed sandbox of the same
mnemonic is cleaned against the next spawn's inputs — every entry that is not
an expected symlink with the expected target goes — and only the missing
inputs are created). Native execution roots now do the same
(`src/action/reuse.rs`): while a scheduler executes a graph on a cache
(`StashScope`), the execution root of a successful local process action
(standalone, processwrapper-sandbox, the Landlock sandbox; not the namespace
sandbox, not workers, Java or `--sandbox_debug`; a sandboxed spawn's source
directory input is a symlink that is made again, docs/SOURCE_DIRECTORIES.md)
is stashed with what staging
placed in it (`Placed`: a repository tree link's text, a store hardlink's
store file and inode state), and the next action of its mnemonic takes one —
its owner's latest, else its package's, else the latest. `reconcile` walks
the root through directory descriptors and keeps an entry only when it is
exactly what staging places now: a symlink whose text (`readlinkat`) is the
tree file's path, a regular file in the recorded state of the same store
file (staging then also checks that store file is valid and still that
inode), a directory an input lies below with the mode this process creates
directories with (the umask from `/proc/self/status`). Everything else —
outputs, parameter files, logs, what the process created, an input it
replaced, directories no input needs (an unsandboxed spawn's empty tree
directories, a sandboxed spawn's read-only tree without files: removed with
their write bits restored, staged again if the next spawn needs them) —
goes (since P12 a directory subtree goes to the trash, removed in the
background: "Staging at scale (P12)" below); any error drops the stash and stages into a fresh root. Kept inputs are checked exactly like new ones
(tree files by size, mode and digest; after the process every staged inode).
The process sees the same paths, link texts, inodes and modes as in a fresh
root; only the change times of kept links and directories differ, as in
genuine's reused sandboxes. The stashes are removed when the scope ends
(with what the trash still holds, on up to eight threads).
`BAZEL_RS_REUSE_EXECROOTS=0` stages every root fresh (unit test
`reused_execution_roots_hold_exactly_each_actions_inputs`). A stash put
while the cache's last scope ends re-checks the scope under the stashes'
lock, so the end removes it or it is refused (`no_stash_outlives_the_last_scope`).

**Directories recorded unchanged (openroad-cpu).** On the overlay filesystem
every path component walked, `stat`, `readlink` and directory open goes
through overlayfs' credential override, whose shared counter all cores
contend for (16 threads: ~4 µs per one-component `fstatat`, ~13 µs per
directory open or four-component `fstatat`, against 0.5 µs alone); an
OpenROAD compile stages ~4,300 files in ~435 directories. Right after
staging, `reuse::record` stats each directory staging made or kept (inode
and change time) and keeps those whose change time is at least the digest
memo's racy margin (2 s) older than the clock read afterwards — so a later
change stamps another time even on filesystems rounding times to the second
(ext3, 128-byte ext4 inodes, HFS+, FAT) — and none on filesystems stamping
from another host's clock (NFS, SMB/CIFS, FUSE/virtiofs, 9p, Ceph, AFS,
VirtualBox shared folders, cluster filesystems: statfs), with
the exact listing of those holding nothing but placed files and the
directories above them (directories holding a staged symlink — a linked
source directory, an unresolved symlink input, a dangling link — are listed
again). The next reconciliation stats each directory by path; one found in
the recorded state holds exactly the entries it held then, so its recorded
listing stands for reading it and its placed entries are kept without
`readlinkat`/`stat` (a symlink's text cannot change in place; a kept file is
the same inode, whose state staging checks through its store file — one
inspection, which also validates the blob). Directories that changed are
read and verified entry by entry as before (unit tests
`reused_roots_trust_only_unchanged_directories`,
`directories_changed_within_the_racy_margin_are_not_recorded`). With the
margin, a directory staging changed is trusted from its second reuse on:
`//src/odb/src/db:db` trusts 83% of the reconciled directories (99.7% with
the coarse-clock rule of the first version), same wall and CPU.

**Tree files verified once per process (openroad-cpu).** Staging inspected
every repository tree file it linked, for every action (2.7 M inspections
for one OpenROAD library). A tree file verified in a settled state (times
older than the digest memo's racy margin) is remembered by path
(`verified_tree_files`); later stagings take that state, and the check after
the process compares the file's state *and change time* with it: another
state fails the action, a change time alone (a tool hardlinked the file)
re-checks the keyed content, and either drops the entry, so the next staging
inspects the file again (`a_verified_tree_file_changed_in_place_fails_the_check`).
The checks after the process use one `fstatat` per file.

**Not for standalone spawns** (B103): they run in the persistent execution
root (docs/LOCAL_EXECROOT.md), which is never stashed; their work directory
holds only the logs and the entry being published.

**Work directories of killed commands.** A command killed mid-build (or
crashing) leaves its execution roots in `work/` — with reuse up to 64
stashed ones per mnemonic, whose hardlinks keep store blobs alive past a
cache collection. Each process claims its work directories before creating
any: `work/.owner-<pid>`, exclusively `flock`ed until it exits or a
scheduler's execution on the cache ends (the file is then unlinked while
still locked, so a finished command leaves nothing in `work/`; a later
action claims it again). When a
process first sets up a cache (`ensure_cache`) it removes the work
directories `{key}-{pid}-{n}` of every other pid whose owner file it can
lock (the owner is gone, even if another process has the pid now), then that
owner file; a directory without an owner file (an older binary's) only when
no process has its pid. A live command's roots are never removed: its lock
is held (tests/work_sweep.rs; unit test
`work_directories_of_gone_owners_are_swept`). The trees a process moved
to its trash (`work/trash-<pid>-<n>`, "Staging at scale (P12)") are swept
the same way, and by the collection after a day (docs/CACHE_GC.md).

**A republished tree after the process.** A repository tree republished
while an action ran is another directory at the tree's path; the check after
the process compares each directory staging opened (device and inode, once
per directory) with its path and inspects the files of a replaced one by
path (`a_republished_tree_directory_is_checked_by_path`).

**Inspections through open directories.** On an overlay filesystem, path
lookups of directories every job shares serialize: with 16 jobs an `lstat`
of a repository header took 36 µs by its absolute path and 5 µs through its
open directory, a link or unlink ~70 µs. Staging checks each execution-root
directory once per staging (`EnsuredDirectories`), inspects repository tree
files through their directories opened once per staging (the descriptors
capped at an eighth of the open-file limit, `fd_budget::try_directory`, else
by path), store blobs through the `cas/` directory (opened once per thread)
and, after the process, staged destinations through the execution root's
directories. Each is the same `lstat` (directories resolved alike, the last
component not followed).

`PERF-STAGE parts` (summed seconds of directories, tree links and their
inspection, blob ensure/link/inspection, the check after the process,
removal, reconciliation) and `PERF-STAGE reuse` (roots reused, entries kept,
entries removed) under `BAZEL_RS_TIMING`. OpenROAD's `build //:openroad`
(13,479 actions, 7,642 spawns, `--jobs=16`, non-LTO): b8ce9666 1,490.9 s
(sys 11,167 s; staging 7,563 s summed) → 773.9 s (sys 2,333 s; staging 649 s,
reconciliation 400 s, kept 40.1 M of 42.2 M input files) at load 21–34;
genuine 9.3.1 693.5 s at load 24 (676–702 s before).

## Staging at scale (P12)

Sandboxed spawns (the default strategy; processwrapper-sandbox restricted
by Landlock on hosts without user namespaces, like this one and ~/code's
CI) stage into per-action execution roots. P12 measured where that time
goes and made it cheaper without giving up anything above: inputs are
still the keyed bytes (blobs verified before they are linked, settled
sources verified live links), every staged inode is still checked after
the process (a change fails the action and removes the blob), blobs stay
read-only, distinct artifacts distinct inodes (the ordinals decided in the
inputs' order), and the sandbox's writable roots are unchanged.

**Profile** (0.5.29 + counters, fast release builds, `--jobs=8`;
`PERF-STAGE sandbox-parts`, and a `PERF-STAGE spawn` line per staging of at
least `BAZEL_RS_STAGE_TRACE_MIN` files, default 2,000, under
`BAZEL_RS_TIMING`):

* examples-frontend cold (2,585 sandboxed spawns): staging 18.1 s summed
  over the jobs, reconciliation 1.5 s, the check after the process 4.3 s,
  removal 2.0 s. Distinct-inode copies dominated (31,385 made, 7.6 s, and
  6.0 s waiting for the creation locks); the next.js `JsRunBinary` (18,145
  files) staged in 3.6 s, 2.6 s of it its ~9,400 copies, and in 0.37 s on
  a warm cache (the copies exist). Genuine 9.3.1 (`--noslim_profile`):
  `sandbox.createFileSystem` 6.7 s summed over the same 2,585 spawns; for
  next.js 0.60 s cold, 0.27 s warm.
* ~/code `build //src/...` cold (24,860 sandboxed spawns): staging 215 s
  summed, reconciliation 128 s (of its walk's 111 s, ~80 s removing the
  subtrees a reused root held that the next action did not need), check
  32 s, record 16 s, removal 16 s, output directories 11 s: 418 s.
  A link took 15 µs, an inspection 5 µs, a directory 35 µs.
* Why operations were slow, and slower with more threads (micro-benchmark,
  this host's overlay filesystem, kernel 6.8): the overlay checks every
  component of every path walked through its mounter's credentials
  (`ovl_permission`; before Linux 6.13 that takes a reference on one shared
  `struct cred`), so concurrent walks of long paths contend on one cache
  line. With twelve extra components and 8 threads a `link` by absolute
  paths took 85 µs and did not scale past two threads, from open
  directories 22 µs; an `lstat` 19 µs against 2.7 µs. And entries made or
  removed in one directory serialize on its lock: copies into the one
  `cas/` directory ran no faster on 8 threads than on one.

**Changes.**

1. *Staging through open directories* (`action/root_dirs.rs`). While a
   thread stages a per-action root, until its outputs' directories are
   made, the root's directories are opened one component below their parent
   (`O_PATH | O_DIRECTORY | O_NOFOLLOW`; `O_RDONLY` off Linux), the chain of
   the last one used kept, and entries are made and inspected relative to
   them: `mkdirat`, `linkat` from the open `cas/` directory, `symlinkat`,
   `fstatat`, `unlinkat`. The operations and their results are the paths'
   (the error texts too); only a symlink anywhere in a directory's chain is
   now refused (`expected real directory`; before, only the last component
   was checked). Every such descriptor (the root's chain, the store's and
   the candidate directory's) holds a permit of the open-file budget
   (crate::fd_budget: an eighth of the limit) and all are closed when the
   staging ends; without a permit, or when the table is exhausted, paths
   are used, as before (`tests/resource_limits.rs`: 160 actions under a
   hard limit of 256). `remove_directory` removes each entry relative to
   its open directory, iteratively: below the directory it starts from
   (opened briefly, without a permit) it keeps at most three descriptors
   (one permit: the directory being emptied, the one entered or left, and
   the listing's own), enters each subdirectory in turn and leaves an
   emptied one through `..`. Each directory's device and inode are
   recorded when it is opened and the walk works only in those: `..` must
   be the directory it came down from, the entry removed there the
   directory just emptied, and the start still the start when it goes
   last; anything else — a directory moved out of the tree mid-walk, whose
   `..` is then another directory — ends the walk with an error, nothing
   outside the tree removed (`a_directory_moved_out_mid_removal_stops_the_removal_outside_it`;
   the leftovers go to the work directories' sweep or the collection, not
   to a removal by paths, which only descriptor exhaustion falls back to).
   The directory just emptied stays open until it is removed (P12 review):
   its descriptor pins its inode and its ancestors', so on an overlay
   filesystem whose layers are on different filesystems without `xino`
   (where a directory's inode number changes once it leaves the inode
   cache) the identity checks never see a reopened directory with a new
   number and report a spurious move, leaving the tree behind. The
   fallback by paths (`remove_directory_by_path`, used only when no
   descriptor is left: `EMFILE`/`ENFILE` or no permit) is the walk from
   before P12 and keeps its limit: it lists and removes by full paths, so
   an intermediate component swapped for a symlink between the listing
   and the removal is followed (`fs::read_dir`, `remove_file` and
   `remove_dir` resolve every component; only the last is not followed),
   and entries in the link's target can be removed. That predates P12 and
   applies only under descriptor exhaustion.
   Depth costs memory for the names still to visit, not stack (a chain
   5,000 directories deep is removed on a 256 KiB stack:
   `a_chain_thousands_of_directories_deep_is_removed`).
2. *Store candidates outside `cas/`*. A new blob's or distinct copy's bytes
   are written in the executing action's work directory (a helper thread:
   its own subdirectory there), verified, linked into `cas/` and unlinked:
   one change of `cas/` per new store file instead of three, and no
   candidates of different jobs in one directory. The work directory is on
   the cache's filesystem (checked by device; else `cas/` as before); one
   that still cannot be linked into `cas/` (`EXDEV`: two mounts of one
   filesystem, such as bind mounts, which the device check cannot tell)
   has its candidate made again in `cas/`, and the process makes all
   later candidates there; a stale `cas/` descriptor (a removed cache made
   again) is forgotten and the candidate linked by path, so an existing
   blob is found and kept rather than renamed over. A killed command's
   candidates go with its work directory.
3. *Small copies read whole*. A file of at most 1 MiB is read and its digest
   verified before its candidate is created (a source that changed is never
   written), then written in one go through open directories: the write
   descriptor is open for that write only, so a process start overlaps it
   less often and fewer copies need `spawn_lock::seal`'s second copy under
   the exclusive spawn lock (the ETXTBSY rule is unchanged).
4. *1,024 creation locks* keyed by the content and the copy's ordinal (64,
   by the digest's first byte, before).
5. *Asynchronous tree removal* (`action/trash.rs`), as genuine's
   AsynchronousTreeDeleter (`--experimental_sandbox_async_tree_delete_idle_threads`,
   default 4: deletions on one background thread while a command runs,
   SandboxHelpers.cleanExisting moving unneeded trees to its trash): while
   a scheduler runs on a cache, a reused root's subtree no input needs is
   renamed into `<cache>/work/trash-<pid>-<n>` — out of the root before
   staging goes on, so the spawn never sees it — and an ended action's work
   directory is queued instead of removed; one background thread removes
   them. The end of the cache's last scope removes what is left with the
   stashes on up to eight threads and waits, so a command still leaves
   nothing in `work/`; a killed command's trash is swept with its work
   directories (its owner file's lock) and by the collection. A subtree
   that cannot be moved (a read-only tree copy, whose `..` a rename must
   rewrite) is removed at once. `BAZEL_RS_ASYNC_TREE_DELETE=0` removes
   everything at once, as before.
6. *Output directories*: the directories staging made or found real stay
   known until the process starts (nothing else writes the root meanwhile),
   so the outputs' directories are not inspected again.
7. *Large stagings on helpers*. A staging of at least 2,000 files plans its
   files in the inputs' order — everything that depends on the order: the
   distinct-inode ordinals, whether a live source falls back to its blob
   (staged then), a reused root's entry — then stages them on up to eight
   threads (helpers from the process-wide budget, crate::action
   `HelperBudget`), each taking whole directories in units of at least 64
   files (two threads making entries in one directory made both slower);
   the staged files come back in order, and the error reported is the one
   a sequential staging reports: the lowest failing position is kept and
   only files after it are skipped, so every file before the first failure
   is staged (`a_staging_on_helpers_reports_the_first_failing_input`).
   Entries other than files (a sandboxed spawn's tree without files, a
   source directory's directories and dangling links, unresolved symlinks)
   are made in the planning pass, so a failure of one of them is reported
   before any file's. `BAZEL_RS_PARALLEL_STAGING=0` stages on the action's
   thread.

Tests: `large_stagings_on_helpers_place_what_a_sequential_staging_places`
(the same paths, inodes and modes from helpers, fresh and reused roots),
`staging_on_helpers_through_open_directories_catches_changed_inputs`
(on helpers, in a reused root: an input's link replaced by `mv` and a file
added to a staged directory are not kept for the next spawn; an in-place
`chmod` + write and a root-style write that restores the mode fail the
spawn as modified and remove the blob; the next spawn stages intact ones),
`unneeded_subtrees_and_ended_roots_are_removed_in_the_background` (Linux:
reuse needs the umask from /proc), the trash case of
`work_directories_of_gone_owners_are_swept`,
`a_staging_on_helpers_reports_the_first_failing_input`,
`a_chain_thousands_of_directories_deep_is_removed`,
`a_directory_moved_out_mid_removal_stops_the_removal_outside_it`,
`a_candidate_that_cannot_be_linked_into_the_store_is_made_there`,
`a_stale_store_directory_links_candidates_by_path`.

**Measurements** (fast release builds of 0.5.29 + counters = before and of
this change = after; fresh state per run, cold `--nobuild` first;
`--jobs=8`; before and after alternated; the host's other load varies
between runs: compare adjacent pairs). Overhead = staging, reconciliation,
the check after the process, record, removal and output directories,
summed over the jobs.

| examples-frontend | before | after | genuine 9.3.1 |
|---|---|---|---|
| cold build wall | 31.7 / 31.0 s | 29.9 / 30.9 s | 24.7 / 24.1 s |
| warm rebuild (`next.config.js` edited) | 10.5 / 11.0 s | 9.8 / 9.5 s | 16.0 / 16.1 s |
| overhead, cold | 27.0 / 26.9 s | 14.6 / 12.7 s | |
| next.js staging (reconcile + stage), cold | 3.57 / 3.63 s | 2.99 / 2.32 s | 0.60 s (createFileSystem) |
| next.js staging, warm | 0.41 / 0.46 s | 0.089 / 0.079 s | 0.27 s |

| ~/code `build //src/...` cold | before | after |
|---|---|---|
| wall (critical path) | 871.0 s (249.6) / 1,010.3 s (290.6) | 862.9 s (239.2) / 955.3 s (265.2) |
| overhead | 396.7 / 483.1 s | 233.5 / 259.0 s |
| staging (wall, summed) | 206.0 / 240.8 s | 122.8 / 136.5 s |
| reconciliation | 119.2 / 160.6 s | 51.3 / 57.3 s |
| removal | 17.0 / 19.8 s | 5.0 / 5.5 s |
| check / record / output directories | 28.9 / 14.8 / 10.7 s | 29.8 / 14.2 / 10.5 s |
| bazel-rs peak RSS (VmHWM, at loading) | 5.06 / 5.04 GiB | 5.06 / 5.08 GiB |
| warm no-op rebuild | 36.3 / 34.3 s | 35.3 / 33.3 s |

Outputs and keys are unchanged: the action dump (`BAZEL_RS_DUMP_ACTIONS`,
`build --nobuild //src/...`, 6.56 M lines) is identical, every build runs
the same 60,403 processes, and the action keys of two runs differ in the
same 587 keys whichever binaries ran them (the consumers of outputs that
embed a build id or time); examples-frontend in one state path: identical
dump, the same 215,818 output files of which the same 18 differ as between
any two runs (next.js's per-build id in `.next/`), 4 of 9,400 keys (the
consumers of that tree).

The cold staging that remains is mostly distinct-inode copies (100,800 on
~/code, 31,385 on examples-frontend, e.g. next.js's ~9,400): each still
changes the one `cas/` directory, and ~2% of them are re-copied under the
exclusive spawn lock because a process start overlapped their write. The
helpers spend more thread time per operation than one thread (contention:
a link took 14.5 µs of thread time before, 22.8 µs after) but shorten the
large stagings and the critical path; `BAZEL_RS_PARALLEL_STAGING=0`
measured 962 s wall and 284 s critical path against 942 s and 261 s with
helpers in one pair of runs.

Counters (`BAZEL_RS_TIMING`): `PERF-STAGE staging … on_helpers=<n>` counts
the stagings run on helpers, `PERF-STAGE reuse … trash: subtrees=<n>
work=<n> background=<n> drained=<n>` the trees moved to the trash and where
they were removed, `PERF-STAGE sandbox-parts` the thread time and calls of
each part (links, inspections, directories, blob and copy creation, their
locks, seals, reconciliation's listing, verification and subtree moves, the
check, removal, output directories).

## Benchmark

`tests/staging_bench.rs` (ignored; `cargo test --release --test
staging_bench -- --ignored --nocapture`): 2000 files x 256 KiB (500 MiB)
shared by 50 actions, `--jobs` 8, through `scheduler::execute_graph`; the same
file run against 6ae0cc8 is the baseline (release builds, overlay filesystem,
64 cores).

| | cold wall | warm (all hits) | peak cache disk | final cache disk |
|---|---|---|---|---|
| before (copy) | 20.97 s | 20.02 s | 3.99 GB | 0.8 MB |
| after (hardlink) | 3.29-3.78 s | 0.90-0.98 s | 0.72-0.80 GB* | 0.51 GB (one store copy) |

\* `du` samples include transient block preallocation of freshly written
blobs on this overlay filesystem; the settled size is the final column.

End to end through the CLI (`artifacts/staging-bench.py`, 50 genrules over a
2000-file glob, `--jobs=8`, release binaries) a cold build took 109.8 s before
and 71.9 s after, a warm one (all hits) 104.6 s and 69.3 s; about 65 s of the
after runs is single-threaded analysis/planning before the first action
(outside staging; N44 reduced the whole run to 4.9 s cold and 2.3 s warm,
docs/LOADING_VALIDATION.md). Peak RSS fell from 4.19 GB to 116 MB (inputs
are no longer held in memory) and peak cache disk from 3.59 GB to 0.69 GB
(0.51 GB settled). `validate_structure`'s overlap check, run three times per
action, is now O(n log n) (adjacent pairs in component order), with the
previous quadratic scan kept only to name the first overlap in declaration order.

## Module-extension I/O native capture

The native diagnostic capture of `scripts/validate_module_extension_io.py`
(`tests/fixtures/module_extension_io/native_capture.py`) snapshots each case's
whole `--cache-dir`. Before N36 it required every cache file to be single-link;
with N36 the consumer's published output and its `cas/<sha256>-555` blob are
one inode. The snapshot now accepts a hardlinked file only when all `st_nlink`
names of that `(st_dev, st_ino)` were walked inside the case's cache root (a
name outside the cache, or in another case's cache, is still a blocker;
symlinks and special files are still rejected) and records each group as
`links`. A recorded group must be one `cas/` blob plus published action outputs
with identical bytes and mode. `cas/` is a publication root: every blob must be
named by its own digest and read-only mode (`0444` plus executable bits), and a
negative case may leave none. Action manifests are checked as
`native-action-v9` (v8 before fix-digest-memo, v7 before the N41 x N42 merge) regular-file outputs
(`mode` `0555`, no `tree`/`symlink`).
Retained copies under `native-cache/` are independent single-link files.

## Paired capture

`artifacts/staging-capture.py` builds the fixture of
`tests/hardlink_staging.rs` with genuine Bazel 9.3.0 (local strategy, default
strategy, hermetic linux-sandbox when available) and with the native CLI
before and after N36; the receipt is
`tests/fixtures/hardlink_staging/reference_receipt.json`.

Capture results: 34 EXACT, 7 MISMATCH, 1 UNAVAILABLE (the hermetic
linux-sandbox: this host has no user namespaces, so Bazel registers no
`linux-sandbox` strategy; the default strategy was `processwrapper-sandbox`).
Against the default strategy native mismatched 10 of 20 observations before
N36 and 4 after; against `--spawn_strategy=local` 9 before and 3 after.
Changed by N36 and now equal to Bazel: `stat -L` inode equality of the source
header and its `_virtual_includes` alias (`different` -> `same`), of the
generated header and its alias (`different` -> `same`), the generated input's
mode (`755` -> `555`) and writability (`yes` -> `no`), the published aliases'
`lstat` kind (`file` -> `symlink`) and their followed-inode equality with the
target (`false` -> `true`). The remaining mismatches, all documented above
(reference string first, native second):

| reference | observation | Bazel | native |
|---|---|---|---|
| default, local | `source_mode` (inside the action) | `644` | `444` |
| default, local | `source_writable` | `yes` | `no` |
| default, local | `virtual_lstat` | `symbolic link` | `regular file` |
| default | `source_lstat` | `symbolic link` | `regular file` |

Since B34 (docs/INPUT_MODES.md) a settled source header is a live link, so
these four observations now equal Bazel's for it (`source_mode` the
source's `644`, `source_writable` `yes`, `source_lstat` and `virtual_lstat`
`symbolic link`; tests/hardlink_staging.rs waits for the source to settle).
