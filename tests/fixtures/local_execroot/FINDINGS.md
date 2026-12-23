# B103 genuine capture — findings (2026-12-23)

Genuine 9.3.1 (`.direnv/reference/bazel-9.3.1-linux-x86_64`,
`--batch --nosystem_rc --nohome_rc --noworkspace_rc`, private output user
root), workspace and repositories in this directory,
script `capture.py`, receipt `reference_receipt.json` (raw `ls -la` listings:
`capture.py --raw`). Native before: bazel-rs 0.5.26.

Probes: `probe_local` (`local = True`) and `probe_nosandbox` (`tags =
["no-sandbox"]`) under the default strategy (processwrapper-sandbox on this
host), `probe_plain` under `--spawn_strategy=local`. All three show exactly
the same picture, except that the two concurrent probes each see two
`local-spawn-runner.*` directories (their own and the other's).

## Answers to the design's open questions

| question | genuine 9.3.1 |
|---|---|
| does `build --nobuild` plant the forest? | **No.** `<OB>/execroot/_main` exists but is EMPTY after `build --nobuild` (no links, no `external/`, no `bazel-out/`). Planting happens at execution only. |
| tool runfiles directory in X: `MANIFEST`, `_repo_mapping`? | **Both, as symlinks**: `MANIFEST -> <X>/bazel-out/k8-opt-exec/bin/tool.sh.runfiles_manifest`, `_repo_mapping -> <X>/bazel-out/k8-opt-exec/bin/tool.sh.repo_mapping`; both files exist beside the tool. The directories (`.`, `_main`, `_main/src`, `<repo>`) are REAL; every entry is a symlink; a tree artifact is ONE symlink to the tree directory (`_main/tree -> <X>/bazel-out/.../tree`); the executable itself is `_main/tool.sh -> <X>/.../tool.sh`. Generated entries point to `<X>/<exec path>`, sources to `<WS>/<path>`, repository files to `<OB>/external/<repo>/<path>`. |
| is a `.bazelignore`d top-level directory excluded? | **Yes**, and so is a REPO.bazel `ignore_directories` one (both `missing` in X). |
| does `external/` hold only the closure's repositories? | **Yes**: `bazel_tools` (genrule-setup), `+gen_repo+used_gen`, `+local_repository+used_local`. NOT the unused ones, NOT `platforms` although genuine materialized `@platforms` (and `@platforms//host`) in its `<OB>/external`. `external/` is a real directory of links. |
| `local_repository` link target | `X/external/+local_repository+used_local -> <OB>/external/+local_repository+used_local`, itself a link to the directory (`rctx.symlink(path, ".")`), so `realpath` of its file is `<REPOS>/used_local/r.txt`. Generated repository: `<OB>/external/+gen_repo+used_gen` is a real directory. |
| does `local-spawn-runner.*` show in `ls`? | **Yes**: `LocalSpawnRunner.createActionTemp` makes `X/local-spawn-runner.<random>/` (with `work/`) per running local spawn, removed afterwards; concurrent spawns see each other's. TMPDIR stays `/tmp`. |
| distinct inodes in X | Two generated files with one content: distinct inodes, `nlink` 1 each, mode 555, not writable. |

## Other observations

- Top-level forest: one symlink per workspace entry, dotfiles and `.git`
  included (`.bazelignore`, `.dotfile`, `.git`, `MODULE.bazel.lock`, `REPO.bazel`,
  every file and directory), except `bazel-*`, `external` and the ignored
  directories. `bazel-out` and `external` are real directories.
- `docker/Dockerfile`: `stat` sees a REGULAR FILE (the `docker` entry is the
  directory link); symptom 1 (BuildKit `-f` rejecting a symlinked Dockerfile)
  is fixed by the forest.
- `realpath`: source → `<WS>/src/data.txt`; generated file →
  `<X>/bazel-out/k8-fastbuild/bin/gen.txt`; tree file →
  `<X>/bazel-out/k8-fastbuild/bin/tree/sub/f.txt`; generated repository file
  → `<OB>/external/<repo>/g.txt`; local repository file → its own path.
- Generated inputs are regular files, tree artifacts real directories
  (`find` lists `d sub`, `f g.txt`, `f sub/f.txt`).
- Undeclared reads see the workspace (`cat undeclared/u.txt` works, `ls src`
  lists the undeclared `other.txt`).
- The output (`$@`) does not exist when the spawn starts (deleted
  beforehand), its directory is a real directory.
- `$PWD` (= `pwd -P` = `<X>`) still exists after the build.
- After `build --spawn_strategy=local //:probe_plain` the forest is the same;
  `external/` again holds the closure (re-planted).

## Native 0.5.26 (before)

Per-action `<CACHE>/work/<key>-<pid>-<n>/execroot` (gone after the build):
real `docker/`, `src/` directories, the Dockerfile and `src/data.txt` as
symlinks, `external/<repo>` real directories, no dotfiles/`.git`/undeclared
files; generated files hardlinks (nlink 7/3); tool runfiles: generated
entries and the tree as regular files/directories, `_repo_mapping` a file,
no `MANIFEST`, no `<tool>.repo_mapping`/`.runfiles_manifest` beside the tool;
repository runfiles link into `<CACHE>/repositories/direct/trees/<id>` (the
local repository too: natively it is published as a tree).

## Design consequences

- No architectural contradiction: proceed with phase 1.
- `external/` must be the closure (genuine does not link `platforms`); the
  "every materialized repository" superset would differ visibly.
- Add `local-spawn-runner.<n>/work` per local spawn in X (created before,
  removed after), as LocalSpawnRunner does.
- Tool runfiles in X: real directories, symlinks to `<X>/<exec path>` for
  generated files and tree artifacts (one link per tree), sources to the
  workspace, repository files into the repository directory; `MANIFEST` and
  `_repo_mapping` links to the manifest/repo-mapping files beside the tool,
  when the native has them.
- Declared divergences remaining: repository files resolve into the native
  repository store (`<CACHE>/repositories/...`, also for local
  repositories, which the native publishes as trees), not
  `<OB>/external/<repo>`; generated inputs share their CAS inode (nlink > 1).
