# What an action sees of its inputs: modes, times, links (B34)

Bazel 9.3.1 presents a source input to a spawn as a symlink to the live
source file, so a tool that copies or archives its inputs (`cp`, `tar`,
`zip`, rules_pkg's `build_tar.py`, rules_python's zipper, `@bazel_tools`'
zipper) records the source's own mode and modification time. bazel-rs
staged every source as a hardlink of a read-only store blob
(docs/HARDLINK_STAGING.md), so the same tool recorded `0444`/`0555` and the
time the blob was created. With full output hashing (corpus-rerun3,
docs/OSS_CORPUS.md) this was the last difference of rules_py (10 wheels),
rules_pkg (`pkg_tar_test` fails: `test-tar-preserve_mode-True.tar` holds
0444; `test-tar-preserve_mtime-True.tar` the blob's time), protobuf
(`*_mvn-lib-resources.jar`) and rules_python-bzlmod (its zipapp, whose
entries are mostly files of the downloaded Python toolchain).

## What genuine presents (capture)

`tests/fixtures/input_modes` (capture.py, reference_receipt.json): sources
with the modes 0644, 0664, 0755 and 0444 and a source that is a relative
symlink; a repository rule's files (0644, 0755, 0664 and a relative symlink,
as an extracted archive has them); a generated file; a tree artifact's
file; an `actions.symlink` alias of a source; an unresolved symlink. Every
source and repository file has the modification time 1000000000. They are
an action's inputs, an action tool's runfiles and a test's runfiles, under
genuine's `local` and `processwrapper-sandbox` strategies and native's
`standalone` and `sandboxed` (Landlock). The action `stat`s each input,
copies it with `cp` and `cp -p`, and archives the sources and repository
files with Python's `tarfile`/`zipfile` (following links, like rules_pkg
and zippers).

| input | genuine 9.3.1 (both strategies) | bazel-rs 0.5.9 |
|---|---|---|
| source file | symlink to the source (sandboxed: to the execroot's symlink to it); `stat`: the source's mode (0644, 0664, 0755, 0444) and mtime | hardlink of a store blob: 0444/0555, the blob's mtime |
| source that is a relative symlink | symlink to the source path, which is the relative link (sandboxed: one more absolute link before it) | the resolved file's blob |
| `actions.symlink` alias of a source | symlink chain to the source: its mode and mtime | the source's blob |
| repository file | the repository's file (local: through the execroot's `external/<repo>` directory link; sandboxed: a symlink to it): its own mode (0644/0664/0755) and mtime | symlink into the sealed repository tree: the mode without write bits (0444/0555), the mtime kept |
| relative symlink of a repository | `readlink(readlink(p))` is the relative text (`real.txt`) | symlink to the resolved tree file |
| generated file, tree file | file or symlink to it; 0555, its write time | hardlink of its blob; 0555, its write time (equal) |
| unresolved symlink | symlink with its text | the same |
| test runfile of a source | symlink to the source | the same (B15) |

So `cp` (`umask` 022 in both) keeps 0644/0755 and `cp -p` also the mtime
on genuine, 0444/0555 and the blob's time on bazel-rs; the tar and zip
differ in every source and repository member's mode, the tar also in the
sources' mtimes.

**Since B103** a standalone spawn runs in the persistent execution root
(docs/LOCAL_EXECROOT.md) and sees what genuine's `local` row shows: sources
through the workspace symlink forest (a source in a subdirectory is then a
regular file behind a directory link, as in genuine), repository files
through `external/<repo>` directory links (a repository's relative symlink
stays one), a tool's runfiles as genuine's links. `tests/input_modes.rs`
compares the standalone row with genuine's in every column but the
repository files' modes (sealed trees, "Repository files"). The live-link
checks below still verify each source, without the link.

## Constraints

* **The store stays immutable through a staged input.** A store file
  (`cas/` blob, repository tree file) is shared by every action, command and
  worktree on the cache. Hardlinks share the inode, so the inode's mode is
  what every link shows: a blob that shows 0644 is writable by its owner,
  and an action could rewrite it in place for everyone. The read-only blob
  mode is what makes an accidental in-place write fail with `EACCES`
  (forged writes are out of scope, as before: docs/HARDLINK_STAGING.md
  "Trade-offs").
* **Snapshot guarantee.** Whatever the action reads must be the bytes its
  key was computed from, or the action must not produce a cache entry.
* **Cost.** ~/code runs thousands of actions and ~60k processes per build;
  staging must not get noticeably slower, and the store must not grow per
  action.

## Options

1. **Writable copies only where needed.** Nothing tells which action copies
   its inputs' metadata (any `cp -p`, `tar`, `zip`, `jar`, wheel builder).
   Copying every source per action is the pre-N36 executor (20.97 s against
   3.29 s on the staging benchmark). Rejected.
2. **Symlinks to store blobs.** `stat` follows the link to the blob, whose
   mode is the inode's: still 0444. Gives genuine's link-ness, not its
   modes. Rejected on its own.
3. **Store blobs with the source's mode (and mtime).** Name blobs
   `cas/<digest>-<mode>` with the source's mode (0644) and key them by the
   source's mtime too (one content with two mtimes needs two inodes).
   Presents genuine's mode and mtime and keeps the snapshot, but every such
   blob is writable: an action's accidental in-place write succeeds and
   changes the blob for all concurrent and later stagings until the check
   after the process removes it (prevention becomes detection, against the
   first constraint), a group-writable source (0664) gives a group-writable
   store file, and every `touch`/checkout of a source copies it again into
   the store. Rejected.
4. **Read-only bind mounts / immutable inodes.** A read-only bind of each
   staged file needs a mount namespace (unavailable on hosts without user
   namespaces, this one included, and per file far too slow); `chattr +i`
   needs `CAP_LINUX_IMMUTABLE`. Rejected.
5. **Live source links (chosen for sources).** Stage a source like genuine:
   an absolute symlink to the live source file. No store file is involved,
   so the store's protection is unchanged; mode, mtime and link-ness are
   genuine's by construction. The snapshot guarantee is kept by checking
   instead of copying (below).
6. **Repository files: keep the files' write bits in sealed trees.**
   Genuine's repository modes need writable tree files (option 3's problem
   for the repository store). Not implemented; see "Repository files".

## Design: live source links

An input file outside the cache (a workspace source, a local repository's
file, what an `actions.symlink` alias of one resolves to) is staged as an
absolute symlink to its path (`stage_live_link`, crate::action) when, at
staging:

* it is a regular file with the keyed size and mode, whose content is the
  keyed digest (hashed by its change-time key, so the digest memo answers
  only for exactly the state that was hashed, never for a same-size rewrite
  that restored the mtime);
* it is **settled**: its modification time is at least the digest memo's
  racy margin (2 s) older than the staging clock, and not in the future;
* its filesystem stamps times from this host's clock (not NFS, SMB, FUSE,
  9p, Ceph, AFS, VirtualBox shared folders or a cluster filesystem — OCFS2,
  GFS2, Lustre, GPFS, BeeGFS: statfs, as for reused execution roots, once
  per device);
* under the `sandboxed` strategy, it lies below no root the sandbox lets the
  spawn write ("Sandboxed spawns" below).

Otherwise it is staged as before, as its blob's hardlink: a source written
in the last 2 s (just saved, just checked out), or one whose content changed
since the key — then the keyed content's blob, if the store has it, keeps
the snapshot as before, and otherwise its copy fails the action (`input
'<path>' changed while it was being staged`), as before.
`BAZEL_RS_LIVE_SOURCES=0` stages every source as its blob.

After the process (and every process it left, docs/PROCESS_WRAPPER.md) the
source path is checked like a repository tree link's file
(`check_staged`): the same inode in the staged state (size, mtime, mode)
with the staged change time is unchanged; another state of it fails the
action with genuine's `input dependency <path> was modified during
execution.`; so does another inode at the path, or none, even when it
holds the keyed content (review F1: between staging and the check the
process may have read other bytes — `git stash` and `pop`, a checkout and
back, `rebase --autostash`, an editor's save and undo — and the result
would be cached under the key of the bytes it did not read, also in disk
and remote caches). Only a change time alone on the staged inode (a tool
hardlinked it under `standalone`, or `chmod`ed and restored it) is accepted
when the file still holds the keyed content and mode, hashed anew
(`StagedFile::live`; repository tree links keep accepting a replaced file
with the keyed content: a republished tree replaces every inode).
Hashing such a file (a repository tree file or a live source, at staging
and in the check) is keyed by its change time, which another process's
link() or unlink() moves without touching the bytes: bazel_lib's
copy_to_directory with `hardlink = "on"` (rules_oci's pulled image layouts)
links the tree files into its output while the same action of another
configuration reads them (B97: `changed while it was being read` or `was
modified during execution` on aspect-bazel-examples' ubuntu layout). A read
during which only the change time moved — the inode, size, modification
time and mode unchanged — is repeated (up to ten reads, `hash_linked_file`);
only a read during which the change time stayed put gives a digest, so a
same-size rewrite that restored the modification time is read anew, never
taken for the old bytes.

**Sandboxed spawns** (review F2). The Landlock sandbox lets a spawn write
`/tmp`, its TMPDIR, `/dev`, `/dev/shm`, TEST_TMPDIR and every
`--sandbox_writable_path`/`--sandbox_tmpfs_path` (crate::sandbox
`landlock_config`). A live link to a source below one of them would let a
sandboxed action edit the user's file, where the read-only blob made the
write fail with `EACCES`. So under the `sandboxed` strategy (and for
sandboxed persistent workers and Java spawns) a source below any of those
roots, or their resolved paths (crate::sandbox `writable_roots`), keeps blob
staging (`live_link_allowed`; reused execution roots predict the same). The
namespace backend takes the same set, conservatively: its hermetic `/tmp`
mounts sources back read-only. A workspace below `/tmp` — the OSS corpus on
this host — therefore shows the blobs' 0444/0555 under `sandboxed`, the
default strategy (genuine's `processwrapper-sandbox` shows the sources'
modes); `standalone` and `processwrapper-sandbox` link them. Test runfiles
of sources stay live links under every strategy (B15, unchanged by this
change; a sandboxed test can write such a source below `/tmp` as before).

Everything else is unchanged: generated files and tree files stay blob
hardlinks (genuine shows 0555 and the write time for them too), repository
files stay links into their trees, test runfiles of sources were live links
already (B15, checked by `LiveInput::unchanged`). Reused execution roots
keep a live link like a tree link (a symlink whose text is the source
path). Test runfiles staged through `stage_test_inputs` and
`stage_content_inputs` keep their own handling (those paths never call the
check after the process).

### Soundness

The claim: an action whose process completes without a staging or check
error read exactly the keyed bytes of every live-linked source.

1. At staging the file at the path held the keyed digest in the state `S`
   (size, mtime, mode, inode, change time `C`), established by hashing that
   state or by the digest memo, which answers for a non-cache file only by
   its full stat key including the change time.
2. `S` is settled: its mtime is at least 2 s older than the staging clock,
   on a filesystem stamped by this host's clock. Any write to the inode
   after that (`write`, `truncate`, a shared writable mapping) sets the
   mtime to the current time, later than the staging clock, so it shows
   another mtime whatever the timestamp granularity up to 2 s. `chmod`,
   `chown`, `link` and `utimensat` (a forged mtime) set the change time to
   the current time, which no unprivileged process can choose. Replacing the
   path (rename over it, delete and recreate) gives another inode at the
   path. (The change time need not be settled: a change of metadata alone
   does not change the bytes, and a write shows in the mtime. Only a write
   whose mtime is then forged back to `S`'s within the same timestamp tick
   as the staging inspection would keep both times — a deliberate act, like
   forging a blob's metadata, docs/HARDLINK_STAGING.md "Trade-offs".)
3. After the process and all its descendants are gone, the path is
   inspected: the same inode in state `S` with change time `C` means no
   write, metadata change or replacement happened since staging, so every
   read the process made returned the keyed bytes. Any other observation
   either fails the action (no output is published and nothing is cached)
   or, for a change time alone on the same inode, requires the file to hold
   the keyed content and mode now (a `link` or `chmod`-and-restore by the
   tool). Another inode at the path, or none, always fails: the process may
   have read the bytes of whatever stood there in between. (A tool that
   rewrote the staged inode in place and wrote the original bytes back
   would pass; that is a deliberate act on its own input, as forging a
   blob's metadata is today.)
4. Reads happen only while the process runs: the supervisor reaps every
   descendant before the check, so nothing reads the source after it.

What changes for users:

* **A source edited while an action that reads it runs fails that action**
  (`input dependency ... was modified during execution.`) where the blob
  copy hid the edit. Only actions running at the moment of the edit and
  staging that file are affected; the next build re-runs them with the new
  content. Before, an edit between the key and the blob copy already failed
  (`changed while it was being staged`). Genuine does not check at all
  under `local`/`processwrapper-sandbox` (its local action cache may then
  hold an entry for content the action did not read;
  `--guard_against_concurrent_changes=lite` only keeps such results out of
  the remote cache).
* **Edits during a build fail more often.** A source edited between its
  key and its staging falls back to blob staging; the keyed bytes' blob
  keeps the old snapshot only when the store already has it. Before, every
  staging of a source created that blob, so it usually existed (from an
  earlier action or build) and such an edit went unnoticed; live-linked
  sources create none, so the fallback now usually has to copy the edited
  file and fails with `input '<path>' changed while it was being staged`.
  An atomic save with identical bytes while an action runs fails that
  action too (F1).
* **An action can reach the source through the link**, as on genuine:
  under `standalone` and `processwrapper-sandbox` a write through the link
  changes the user's file instead of failing with `EACCES` on a blob, and
  `chmod`/`touch` change it under every strategy that links it (Landlock
  does not restrict metadata operations); each of these then fails the
  action. Under `sandboxed` no source below a writable root is linked
  ("Sandboxed spawns"), and every other source lies outside the sandbox's
  writable set, so a write is denied as before.
* **Persistent workers** outlive the check after each request: a worker
  that reads an input after it answered is not covered (as for repository
  tree links); its next request stages and checks its inputs again.
* **macOS and other hosts**: live links are off (the filesystem clock check
  is Linux-only, reuse `local_clock_path`); sources stay blobs.
* The store is never written through a staged source: no store file is
  staged for it.

### Keys, caches, remote

Action keys are unchanged: genuine keys neither modes (beyond the
executable bit) nor mtimes, and the REAPI digest stays genuine's. An
output that depends on a source's mode or mtime therefore depends on
unkeyed state, exactly as on genuine (a checkout with umask 002 shows 0664,
a fresh clone new mtimes); a remote or disk cache hit returns whatever the
first executor saw. Manifests are unchanged too: entries that older
binaries produced from 0444 blobs stay valid until their actions run again
(`bazel clean` or a new cache rebuilds them with the sources' modes).

### Cost

Per live-linked source and action: one `lstat` and a digest-memo lookup at
staging, a `symlink`, one `lstat` after the process — in place of a blob
validation (`lstat` + memo lookup), a `link` and an `lstat` of the link
before and after. No store copy is ever made for a settled source, and the
distinct inode copies (`cas/<digest>-<mode>.<n>`) are no longer needed for
them.

Measured on a private clone of ~/code (28fa7e13), private caches, cold
`build` after a `build --nobuild` in the same fresh cache (repositories
fetched, analysis done), `--jobs=8`, non-LTO release builds of main
(0.5.9) and of this change, `BAZEL_RS_TIMING`; the shared host's load was
uncontrolled:

| target set | binary | build wall | user / sys | `PERF-STAGE staging` (summed over workers) | live links / blobs |
|---|---|---|---|---|---|
| `//src/beyondwork.ai/tools/oauth2token/...` (647 spawns) | 0.5.9 | 36.8 s, 37.1 s | 199 / 133 s, 199 / 133 s | 4.15 s, 4.11 s | 0 / 249,428 |
| | B34 | 37.1 s, 37.5 s | 197 / 130 s, 200 / 138 s | 4.25 s, 4.07 s | 85 / 249,343 |
| `//src/beyondwork.ai/bworker/...`¹ (8,064 spawns) | 0.5.9 | 264.2 s | 5,166 / 1,185 s | 44.6 s | 0 / 2,703,369 |
| | B34 | 260.9 s | 5,032 / 1,174 s | 43.9 s | 16,412 / 2,686,957 |

¹ without `//src/beyondwork.ai/bworker/docsfilter:docsfilter_test`.

~/code's Go and TypeScript actions read few workspace sources directly
(rules_js copies sources to the output tree first; Go actions mostly stage
the SDK and generated archives), so the change is in the noise there. Per
file, a live link cost ~6 µs to inspect and ~23 µs to create (bworker:
`live_inspect` 0.095 s, `live_link` 0.374 s for 16,412), a blob
~4 µs to ensure and ~4 µs to link; a `symlink` is about 1.5–2× a `link`
on this overlay filesystem (20,000 each: 15–21 µs against 9–18 µs).
Reused execution roots keep live links like tree links, so a C++ build
that stages thousands of workspace headers per compile pays the creation
once per reused root.

## Repository files

Repository trees are sealed (docs/REPOSITORY_SLOTS.md "Sealed trees"):
files and directories lose their write bits, and the manifest and identity
record the sealed modes. Genuine shows the repository rule's own modes
(0644/0664/0755), so rules_python-bzlmod's zipapp (mostly toolchain files)
still differs after the source change. Showing them needs writable tree
files: sealing only the directories (which already prevents what sealing
was introduced for — `pip` writing `__pycache__/` into a tree — since
creating, removing and renaming entries needs the directory's write bit)
and keeping the files' modes. An in-place rewrite of a tree file would
then succeed and be detected afterwards (the tree link check after the
process, the store's verification by the next command) instead of failing
with `EACCES`, every repository would get a new identity once, and
repository rules that copy trees would see writable copies. This is the
same prevention-to-detection trade as option 3, for the repository store.
**Decided (2026-12-06): a known difference, by design** — the store keeps
its read-only protection; a tool that copies or archives repository files
records 0444/0555 where genuine records the repository rule's modes
(rules_python-bzlmod's zipapp: 2,053 entries).

## Relative symlinks in repository trees

A repository's relative symlink (`bin/python3 -> python3.11`) is kept as a
symlink in its tree, but the executor stages a link to the resolved tree
file, so rules_python's zipper stores a file where genuine's sees the
relative link through its sandbox symlink. See "Status" below.

## Status

Implemented: live source links (`stage_live_link`, `live_source`,
`check_staged`; reused execution roots; Java and worker spawns; tool
runfiles in actions), with the review's fixes: another inode at a live
source's path fails the action (F1), no live link below a writable root of
the sandboxed strategy (F2). A known difference by design: repository
files' modes ("Repository files"). Not implemented: the relative-symlink chain of repository and
source symlinks ("Relative symlinks in repository trees": linking to the
unresolved tree entry is cheap — the destination's path below
`external/<repo>/` or `<x>.runfiles/<repo>/` names it, checked only when it
differs from the resolved file's — but changes nothing a corpus project
compares until the modes match too; a source symlink would need the
planner to keep the unresolved path, which it resolves in
crate::source_links).

Corpus (scripts/oss_corpus.py, every phase, every common output hashed),
before the review, 2026-12-05 (fc63c6ac): rules_pkg's `pkg_tar_test` passes and its `preserve_mode` and
`preserve_mtime` tars are identical (left: the stamped archives, C7);
rules_py's 10 zipper wheels are identical (left: 4 `pep517_whl` wheels
holding their build time, C7); rules_python-bzlmod's zipapp matches in every
main- and local-module entry, and its 2,063 differing entries are all
repository files: 2,053 modes (genuine 0644/0664/0755/0775 against the
sealed 0444/0555) and 10 relative toolchain links stored as files. After
the review (F2) the corpus's workspaces, below `/tmp` on this host, keep
blob staging under `sandboxed`, the default strategy: the rules_pkg rerun
(2026-12-06) fails `pkg_tar_test` and differs in its `preserve_mode` and
`preserve_mtime` tars again, as before this change.

Tests: `tests/input_modes.rs` (CLI, both strategies, against the genuine
receipt: every source's and the alias's mode, mtime and copies, link kind,
and the tar and zip of the sources byte for byte), unit tests
`settled_sources_are_live_links_checked_after_the_process`,
`reused_roots_keep_live_source_links`; `tests/hardlink_staging.rs` and
`tests/tree_executables.rs` now expect live links for settled sources.
