# Open-source corpus: bazel-rs against genuine Bazel 9.3.1

This corpus runs bazel-rs and genuine Bazel 9.3.1 side by side on public bzlmod
projects. It has two goals:

- find bazel-rs correctness bugs on code we did not write, and
- compare performance on the same commands.

The harness is `scripts/oss_corpus.py`. The projects, their pinned commits and
their workaround edits are in `scripts/oss_corpus_repos.json`. Unit tests for
the harness's pure parts are in `tests/test_oss_corpus.py`.

First run: 2026-11-16/17, bazel-rs 0.4.23 (the installed main binary, sha256
`69ce3bf6…`), genuine `bazel-9.3.1-linux-x86_64`. Second batch (27 more
projects, "Second batch" below) added 2026-11-24 (bazel-rs 0.4.37). Full
runs of all 64: 2026-11-25 (corpus-rerun2, the released bazel-rs 0.5.1;
"Results" below), 2026-12-02 (corpus-rerun3, the released bazel-rs 0.5.7;
"corpus-rerun3 (0.5.7)" below), 2026-12-08/09 (corpus-rerun4, the released
bazel-rs 0.5.14; "corpus-rerun4 (0.5.14)" below), 2026-12-16
(corpus-rerun5, the released bazel-rs 0.5.20; "corpus-rerun5 (0.5.20)"
below) and, the latest, 2026-12-28 (corpus-rerun6, the released bazel-rs
0.5.33; "corpus-rerun6 (0.5.33)" below).

## Method

- **Sources.** Each project is a public GitHub repository at a pinned commit,
  fetched with `git fetch --depth 1` (plus submodules where configured).
  Downloads come only from public sources: BCR, GitHub, PyPI, npm, crates.io,
  Maven Central and the Go proxy.
- **Isolation.** Each tool gets its own copy of the project (without `.git`)
  and its own HOME and TMPDIR. Genuine gets a private `--output_user_root`
  and a shared, pre-extracted `--install_base`. It also gets
  `--host_jvm_args=-Duser.home=<private home>`, because the JVM expands an rc
  file's `~` from getpwuid, not from `$HOME`. bazel-rs gets a private
  `--cache-dir`. Every command runs under
  `env -i PATH=/usr/bin:/bin HOME=… TMPDIR=…` at `nice -n 10`.
- **Flags.** Both tools read the project's own `.bazelrc` files
  (`--nohome_rc --nosystem_rc`). Both get the same `--jobs=16` and
  `--disk_cache= --remote_cache=`, so execution is local only. Genuine runs
  with `--batch`, except in the `server` phase.
- **Phases.** Each phase runs on both tools, in this order:
  1. `nobuild_cold`: `build --nobuild --keep_going //...` with fresh state.
     This covers module resolution, every fetch, loading and analysis.
  2. `nobuild_warm`: the same command twice more; the second run is measured.
     Before corpus-perf (P1), bazel-rs did not save an analysis snapshot
     for a command that wrote `MODULE.bazel.lock`, which the cold command
     does, so its first repeat re-analysed; the rows before that rerun were
     measured so, and the second repeat is the snapshot hit either way.
  3. `server` (genuine only): the same command twice in server mode; the
     second run, with a warm server, is measured. Then `shutdown`.
  4. `query`: `query --keep_going //...`. The two label sets are compared.
  5. `build`: `build --keep_going //...`. The file list of `bazel-bin` is
     compared, following directory symlinks and skipping `*.runfiles` trees.
     The SHA-256 of an even sample of up to 200 common files is compared too.
     Runfiles manifests are compared by their runfiles paths only, because
     their targets are absolute paths into each tool's own tree. The
     `<out>-N.params` files are counted separately (see C1).
  6. `test`: `test --keep_going //...`. Each target's status is compared.
     A project's `test_flags` and `test_timeout` (JSON) add flags and a
     longer cap to this phase only, on both tools (rules_kotlin:
     `--local_test_jobs=4`, 60 minutes; B53). Lines inside printed test
     logs (`--test_output=all`) are not statuses: a nested Bazel's own
     test summary there is not the run's.
- **Measurements.** For each command: exit code and wall time. Also the CPU
  time of the client's process tree (from wait4) and the tool's peak RSS:
  the VmHWM of the tool's own process, polled. For the warm genuine server,
  peak RSS is the server's VmHWM. The stderr tail and the full logs are kept.
- **Commands per project:** cold `build --nobuild`, then two more, then two
  genuine server runs, then `query //...`, `build //...` and `test //...`.
  Each command has a 20-minute cap.
- **Verdict per project:**
  - `OK`: identical exit codes, label sets, outputs and test statuses.
  - `RS-FAIL`: genuine succeeds in a phase where bazel-rs fails.
  - `DIFF`: same success, but different exit codes in a failing phase, or
    different labels, outputs or tests.
  - `BOTH-FAIL`: both fail the same way (for example, a project test that
    fails on both tools).
- **Host.** 64 CPUs and 251 GB RAM, shared with other workers. The load
  average was 15–60 during the first runs, 6–95 (mostly 10–35) during
  the corpus-rerun run and 8–164 (10th–90th percentile 14–50, the
  projects' own builds included) during corpus-rerun2, so timings are
  indicative only.

```
python3 scripts/oss_corpus.py clone --src /tmp/opencode/w/oss-src
python3 scripts/oss_corpus.py run --src /tmp/opencode/w/oss-src --work /tmp/opencode/w/oss-run \
    --genuine /path/to/bazel-9.3.1-linux-x86_64 --bazel-rs /path/to/bazel-rs [--only a,b] \
    [--phases nobuild_cold,nobuild_warm,server,query,build,test] [--keep]
python3 scripts/oss_corpus.py table --results /tmp/opencode/w/oss-run/results.json
```

Results accumulate in `results.json`, merged per project and phase. Logs go
to `<work>/logs/<project>/<tool>/<phase>.{out,err}`. A tool's state is
deleted after each project unless `--keep` is given.

## Projects

| project | lang | source | commit |
|---|---|---|---|
| abseil-cpp | C++ | abseil/abseil-cpp | 957149a29f4f |
| googletest | C++ | google/googletest | e882c3641019 |
| re2 | C++ | google/re2 | 2da0056814cf |
| capnproto | C++ | capnproto/capnproto `c++` | 20fe8fd325bf |
| highway | C++ | google/highway | 53bb99a6d506 |
| yalantinglibs | C++ | alibaba/yalantinglibs | 54f9c0642386 |
| tink-cc-examples | C++ | tink-crypto/tink-cc `examples` | a8d43aeece4c |
| riegeli | C++ | google/riegeli | 54b40506e54f |
| flatbuffers | C++ | google/flatbuffers | 5eb190f00005 |
| openroad | C++ | The-OpenROAD-Project/OpenROAD (+ OpenSTA submodule) | 4e64be82ff21 |
| protobuf | C++/Java/Python | protocolbuffers/protobuf (minus `csharp/`, `ruby/`) | 55e773ee73a6 |
| bazel-skylib | Starlark | bazelbuild/bazel-skylib | a920cdfe0215 |
| rules_cc | Starlark/C++ | bazelbuild/rules_cc | c100d5c63b2c |
| rules-template | Starlark/Go | bazel-contrib/rules-template | cb8787e74153 |
| with_cfg-examples | Starlark/C++/Java | fmeum/with_cfg.bzl `examples` | 104c28c5b3ef |
| diff.bzl | Starlark | kormide/diff.bzl | fa6aa97c7fab |
| buildtools | Go | bazelbuild/buildtools | fe6ef4d58b3b |
| bazel-gazelle | Go | bazel-contrib/bazel-gazelle | bc28018427cf |
| rules_go-basic_gazelle | Go | bazel-contrib/rules_go `examples/basic_gazelle` | e2d52babf321 |
| rules_jvm_external-simple | Java | bazel-contrib/rules_jvm_external `examples/simple` | 1ba9a81c928c |
| junit5-starter | Java | junit-team/junit-examples `junit-jupiter-starter-bazel` | 262f84d1d250 |
| examples-java-tutorial | Java | bazelbuild/examples `java-tutorial` | efab5bd4660e |
| examples-java-maven | Java | bazelbuild/examples `java-maven` | efab5bd4660e |
| rules_kotlin | Kotlin | bazelbuild/rules_kotlin | 55ce1fb0ef11 |
| rules_python-bzlmod | Python | bazel-contrib/rules_python `examples/bzlmod` | ea4234e6457c |
| rules_python-pip_parse | Python | bazel-contrib/rules_python `examples/pip_parse` | ea4234e6457c |
| examples-frontend | JS/TS | bazelbuild/examples `frontend` | efab5bd4660e |
| limdor-rust | Rust | limdor/bazel-examples `rust` | cd69be99aff9 |
| examples-rust-ffi | Rust/C++ | bazelbuild/examples `rust-examples/04-ffi` | efab5bd4660e |
| examples-rust-deps-cargo | Rust | bazelbuild/examples `rust-examples/05-deps-cargo` | efab5bd4660e |
| limdor-cpp | C++ | limdor/bazel-examples `cpp` | cd69be99aff9 |
| examples-cpp-tutorial | C++ | bazelbuild/examples `cpp-tutorial/stage3` | efab5bd4660e |
| examples-bzlmod-01 | C++ | bazelbuild/examples `bzlmod/01-depend_on_bazel_module` | efab5bd4660e |
| examples-bzlmod-05 | C++/Starlark | bazelbuild/examples `bzlmod/05-…package_manager` | efab5bd4660e |
| examples-configurations | Starlark/C++ | bazelbuild/examples `configurations` | efab5bd4660e |
| examples-rules | Starlark | bazelbuild/examples `rules` | efab5bd4660e |
| rules_zig | Zig | hermeticbuild/rules_zig | 4c6543de82a4 |

These projects were screened out because genuine 9.3.1 itself fails on them:

- google/glog: native `cc_*` rules were removed in Bazel 9.
- google/or-tools: about 1,200 loading errors.
- bazelbuild/examples `go-tutorial`: rules_go 0.4x uses the removed `CcInfo`.

flatbuffers is kept even though genuine fails on it too, through the old
rules_go's `CcInfo`, because bazel-rs's errors there differ (B82; the
earlier B12 turned out to be genuine's own error too).

### Workaround edits (applied to both tools)

Workaround edits are recorded per project in the JSON (`delete`, `replace`,
and the harness's `comment_out` and `vendor_archives`). Every edit is
applied to both tools, so the comparison stays like for like. Since the
corpus-rerun run no edit works around a bazel-rs bug: the B2 `comment_out`
lines (16 projects) and OpenROAD's vendored `kepler-formal` archive (B9,
B22) were dropped, because bazel-rs accepts every rc option of the corpus
and supports `archive_override`. The two edits left are for genuine:

- **rules-template.** Its v26 `MODULE.bazel.lock` is rejected by genuine
  9.3.1 too. It is deleted and the project runs with
  `--lockfile_mode=update`.
- **rules_go-basic_gazelle.** rules_go, gazelle and Go are bumped to 0.63.0,
  0.51.3 and 1.27.1, as in docs/BENCHMARKS.md. The pinned rules_go 0.52
  fails on Bazel 9 because `CcInfo` was removed.

rules_kotlin's `test` phase runs with `--local_test_jobs=4` on both tools
(JSON `test_flags`): not a workaround for a bazel-rs bug but for the host,
whose 64 cores the 51 nested Bazel servers otherwise overload (B53).

## corpus-rerun6 (0.5.33, 2026-12-28)

Full rerun of all 64 projects on 2026-12-28 (02:05 → 08:00, one pass, no
project retried), branch corpus-rerun6-docs: the released bazel-rs 0.5.33 (the
`x86_64-unknown-linux-musl` release archive, sha256 `5a03e538…`, checked
against the release's SHA256SUMS; binary `0de03822…`; tag commit
90bbf53f) against genuine `bazel-9.3.1-linux-x86_64`. Since corpus-rerun5
(0.5.20) bazel-rs changed where and how it runs actions — standalone
spawns in the persistent execution root (B103), placement and staging
rewrites (P11, P12), strategy refusal and tree inputs in sandboxes (B104,
B105) — and its failure consoles (B106–B111), took an exclusive lock per
output base and moved to Rust 1.100.1. The same harness
(scripts/oss_corpus.py, unchanged since corpus-rerun3: B101 phase 1's
change to it was reverted with B102), the same source checkouts (every one
at its pinned commit, clean), the same caps, gates and workspace location
as corpus-rerun5: `--jobs=8`, a 40-minute cap per command (OpenROAD's
`build //:openroad` by hand, rules_kotlin's `test` with its 60-minute
entry), bazel-rs with `BAZEL_RS_MAX_MEMORY_MB=6144`, genuine with
`--host_jvm_args=-Xmx6g`, one project at a time under the host's heavy-run
lock, states and workspace copies below `/home/coder/corpus-rerun6-ws`,
each project's states deleted once hashed, and **every** common `bazel-bin`
file hashed (536,617 files, 43.8 GB). One change to the gates: memory is
the dev container's (its cgroup's `memory.max` less anonymous, kernel and
shared memory), not the host's `MemAvailable`, which counts the host's 251
GB rather than the container's 96: a project starts with at least 60 GB
of container headroom and 120 GB of disk, and before each command the
harness pauses below 40 GB of headroom (until 50) or 60 GB of disk (until
80). No gate ever waited: headroom was 47–79 GB, disk 818–872 GB free; the
largest state was aspect-bazel-examples' 35 GB (rules_kotlin 29, bb-storage
29, OpenROAD 21, examples-frontend 19, protobuf 18, rules_py 16, every other
project 10 GB or less), 355 GB over the run.

The 1-minute load during the projects was 10–233 (10th–90th percentile
17–65; corpus-rerun5 7–179 and 15–64). Downloads were faster than on
2026-12-16 for both tools, and more so for genuine: the median project's
cold `--nobuild` took 21% less time on genuine and 15% less on bazel-rs
(the sums 2,434 → 1,771 s and 1,720 → 1,407 s), so cold ratios fell a
little while bazel-rs itself got faster; a controlled A/B of 0.5.20,
0.5.33 and genuine settles the call-outs (see "Performance vs genuine
(corpus-rerun6)"). `query //...` labels match on all 64 (59,464 labels);
exit codes match genuine's on every phase of 63 projects and corpus-rerun5's
on all but bazel-skylib's `build` and `test` (B112).

**Summary against corpus-rerun5** (its table below):

| class | corpus-rerun5 (0.5.20) | corpus-rerun6 (0.5.33) |
|---|---|---|
| identical | 30 | 30 |
| same failure | 9 | 8 |
| cosmetic only (C1–C12) | 21 | 21 |
| differing | 4 | 5 |
| blocked | 0 | 0 |

- **Regression: B112, bazel-skylib** (same failure → differing): its
  `copy_directory` of an empty tree builds a read-only output directory
  (its input is read-only now, as in genuine: B105), which bazel-rs cannot
  publish; `build` exits 1 (genuine 0), `copy_directory_tests` is FAILED
  TO BUILD, `test` exits 1 (genuine 3). The publication bug predates
  0.5.20; repro and cause below. One console regression, exit codes equal:
  examples-bzlmod-03's last line (B113). Nothing else got worse: every
  other project keeps its class, exit codes, `query` labels, file lists
  and test statuses (rules_py's one test failure is the project's own
  race, C12, which genuine shows too), and the file lists and hash
  differences are corpus-rerun5's apart from known flips and two
  improvements (below). No bazel-rs time or peak
  got worse: the A/B of every apparent slowdown (rules_cc's build,
  rules-template's cold run, rules_rust-proto's peak) finds 0.5.33 at
  0.5.20's medians.
- **Better since 0.5.20:** standalone spawns in the persistent execution
  root (B103) remove C3 (examples-frontend's 10 undeclared `.bin` shims
  are in `bazel-bin` now) and rules_pkg's C5 file (a failed local action's
  output stays, as in genuine); examples-frontend's build 39.6 → 29.4 s in
  the A/B (genuine 26.5; P10 1.43× → 1.11×); rules_python-bzlmod's cold
  peak 2,574 → 1,567 MB, below genuine's 1,867 (mem5); cel-cpp's failing
  warm `--nobuild` 4.4 → 0.35 s (a `--keep_going` analysis with errors
  saves its snapshot); 21 failing commands print more of genuine's console
  (B106, B110; "Failing commands' consoles" below).
- **Flips of known nondeterminism:** aspect-bazel-examples' qwik bundles
  (C10) differ again, as in corpus-rerun4; examples-frontend's
  `pages-manifest.json` (C11) matched this time; rules_kotlin's C8 pair
  stayed on `coffee_lib`.
- **New:** B112 (the regression), B113 and B114 (console), cosmetic class
  C12 (a scheduling-dependent test status: rules_py's tests race on
  `/tmp/rpy-<uid>`). No new performance item.

Times are wall seconds: genuine (g) against bazel-rs (rs); † marks a
non-zero exit. Rows are grouped by class. "vs corpus-rerun5" compares
with that project's row in corpus-rerun5's table.

| project | class | vs corpus-rerun5 | cold nobuild g / rs (s) | warm nobuild g-batch / g-server / rs (s) | build g / rs (s) | test g / rs (s) | peak RSS cold g / rs (MB) | outputs (common, only g, only rs, hash diff; all hashed) | tests g / rs | query labels | open differences |
|---|---|---|---|---|---|---|---|---|---|---|---|
| abseil-cpp | identical | unchanged | 13.1 / 7.8 | 3.0 / 0.1 / 0.1 | 134.8 / 122.6 | 57.5 / 56.6 | 1161 / 415 | 2767, 0, 0, 0 | PASSED:252 / same | 587 |  |
| abseil-py | identical | unchanged | 10.6 / 6.2 | 2.7 / 0.1 / 0.1 | 2.6 / 0.5 | 11.0 / 10.7 | 769 / 231 | 222, 0, 0, 0 | PASSED:26 / same | 62 |  |
| bb-storage | identical | unchanged | 148.9 / 123.3 | 4.8 / 0.5 / 0.2 | 80.3 / 72.5 | 10.1 / 8.8 | 2299 / 1109 | 4521, 0, 0, 0 | PASSED:36 / same | 473 |  |
| boringssl | identical | unchanged | 10.5 / 5.0 | 2.9 / 0.1 / 0.2 | 41.5 / 42.8 | 19.9 / 17.3 | 777 / 252 | 1479, 0, 0, 0 | PASSED:5 / same | 15 |  |
| buildtools | identical | unchanged | 21.9 / 22.3 | 4.8 / 0.3 / 0.2 | 62.1 / 53.5 | 12.4 / 3.5 | 1777 / 782 | 566, 0, 0, 0 | PASSED:25 / same | 176 |  |
| diff.bzl | identical | unchanged | 19.4 / 14.9 | 3.3 / 0.2 / 0.2 | 11.3 / 11.2 | 3.7 / 0.9 | 1128 / 336 | 308, 0, 0, 0 | PASSED:6 / same | 233 |  |
| examples-bzlmod-01 | identical | unchanged | 9.7 / 5.2 | 2.6 / 0.1 / 0.1 | 6.7 / 3.9 | 2.7† / 0.3† | 829 / 235 | 187, 0, 0, 0 | — | 1 |  |
| examples-bzlmod-02 | identical | unchanged | 9.3 / 5.1 | 2.7 / 0.1 / 0.1 | 6.3 / 3.9 | 3.1† / 0.3† | 758 / 242 | 195, 0, 0, 0 | — | 2 |  |
| examples-bzlmod-04 | identical | unchanged | 9.2 / 3.8 | 2.5 / 0.1 / 0.1 | 2.5 / 0.2 | 2.4† / 0.2† | 816 / 224 | 1, 0, 0, 0 | — | 1 |  |
| examples-bzlmod-05 | identical | unchanged | 6.9 / 2.6 | 1.9 / 0.1 / 0.1 | 2.1 / 0.1 | 1.9† / 0.1† | 454 / 74 | 1, 0, 0, 0 | — | 1 |  |
| examples-bzlmod-06 | identical | unchanged | 6.9 / 2.7 | 1.9 / 0.1 / 0.1 | 2.0 / 0.1 | 2.0† / 0.1† | 433 / 77 | 1, 0, 0, 0 | — | 1 |  |
| examples-cpp-tutorial | identical | unchanged | 10.5 / 4.5 | 2.5 / 0.1 / 0.1 | 2.7 / 0.5 | 2.4† / 0.3† | 756 / 227 | 13, 0, 0, 0 | — | 3 |  |
| examples-rules | identical | unchanged | 10.0 / 6.7 | 2.8 / 0.2 / 0.1 | 3.2 / 0.8 | 2.8 / 0.7 | 843 / 256 | 103, 0, 0, 0 | PASSED:1 / same | 54 |  |
| examples-rust-ffi | identical | unchanged | 55.4 / 14.2 | 3.1 / 0.2 / 0.2 | 6.4 / 1.8 | 3.0† / 0.6† | 789 / 402 | 57, 0, 0, 0 | — | 4 |  |
| googletest | identical | unchanged | 20.1 / 9.1 | 2.8 / 0.1 / 0.1 | 46.9 / 47.8 | 7.0 / 5.6 | 1182 / 392 | 529, 0, 0, 0 | PASSED:44 / same | 90 |  |
| grpc-gateway | identical | unchanged | 21.7 / 18.2 | 3.9 / 0.2 / 0.2 | 32.6 / 29.3 | 4.3 / 0.9 | 1591 / 500 | 1294, 0, 0, 0 | PASSED:13 / same | 78 |  |
| highway | identical | unchanged | 10.6 / 5.3 | 3.2 / 0.2 / 0.1 | 332.5 / 366.3 | 787.2 / 739.2 | 711 / 248 | 1053, 0, 0, 0 | PASSED:138 / same | 215 |  |
| limdor-cpp | identical | unchanged | 9.4 / 6.2 | 2.6 / 0.1 / 0.1 | 2.6 / 0.5 | 2.7 / 0.6 | 726 / 235 | 18, 0, 0, 0 | PASSED:1 / same | 4 |  |
| limdor-rust | identical | unchanged | 25.3 / 17.6 | 2.7 / 0.2 / 0.1 | 4.0 / 1.7 | 3.0 / 0.6 | 832 / 466 | 91, 0, 0, 0 | PASSED:1 / same | 4 |  |
| openroad | identical | unchanged; peak 3.9 GB (genuine 3.0) | 77.3 / 83.6 | 9.0 / 0.9 / 1.4 | 1239.3 / 1303.9 (`//:openroad`) | — / — | 2923 / 3787 | 19201, 0, 0, 0 | — | 7079 |  |
| rules-template | identical | unchanged | 22.5 / 34.6 | 4.1 / 0.2 / 0.2 | 27.4 / 22.7 | 8.0 / 1.1 | 1276 / 357 | 446, 0, 0, 0 | PASSED:2 / same | 27 |  |
| rules_buf-bzlmod | identical | unchanged | 22.5 / 18.4 | 3.2 / 0.3 / 0.1 | 78.2 / 76.3 | 3.5 / 0.8 | 1227 / 389 | 460, 0, 0, 0 | PASSED:1 / same | 7 |  |
| rules_go-basic_gazelle | identical | unchanged | 22.4 / 17.9 | 3.2 / 0.2 / 0.1 | 28.0 / 26.9 | 3.5 / 0.7 | 1284 / 384 | 117, 0, 0, 0 | PASSED:1 / same | 5 |  |
| rules_js-e2e-bzlmod | identical | unchanged | 15.0 / 10.7 | 3.1 / 0.2 / 0.2 | 6.9 / 5.7 | 3.4 / 1.1 | 1197 / 481 | 14220, 0, 0, 0 | PASSED:9 / same | 237 |  |
| rules_lint-shell | identical | unchanged | 21.8 / 20.1 | 3.3 / 0.3 / 0.1 | 22.6 / 19.6 | 3.9 / 0.6 | 1274 / 422 | 65, 0, 0, 0 | PASSED:8 / same | 30 |  |
| rules_oci-smoke | identical | unchanged | 12.2 / 8.0 | 2.4 / 0.1 / 0.1 | 3.0 / 0.6 | 3.0 / 1.2 | 824 / 279 | 60, 0, 0, 0 | PASSED:6 / same | 25 |  |
| rules_python-pip_parse | identical | unchanged | 29.2 / 24.1 | 3.1 / 0.3 / 0.2 | 3.9 / 0.9 | 4.1 / 1.6 | 1615 / 727 | 56, 0, 0, 0 | PASSED:2 / same | 9 |  |
| rules_rust-all_crate_deps | identical | unchanged | 62.8 / 45.9 | 2.9 / 0.2 / 0.2 | 31.2 / 28.8 | 3.3 / 0.8 | 1566 / 552 | 368, 0, 0, 0 | PASSED:3 / same | 7 |  |
| rules_rust-proto | identical | unchanged | 61.5 / 62.5 | 3.4 / 0.2 / 0.1 | 93.2 / 94.0 | 4.2 / 2.9 | 1566 / 762 | 402, 0, 0, 0 | PASSED:3 / same | 17 |  |
| tink-cc-examples | identical | unchanged | 15.8 / 10.0 | 3.1 / 0.1 / 0.1 | 171.2 / 152.9 | 4.4 / 1.7 | 1140 / 499 | 3499, 0, 0, 0 | PASSED:13 / same | 37 |  |
| bazel-gazelle | same failure | unchanged | 26.2 / 33.9 | 4.6 / 0.2 / 0.2 | 113.7 / 87.5 | 14.6† / 12.1† | 1465 / 694 | 2551, 0, 0, 0 | FAILED:2 PASSED:194 / same | 446 |  |
| cel-cpp | same failure | unchanged | 23.7† / 22.2† | 3.8† / 0.2† / 0.3† | 430.6† / 409.8† | 312.4† / 312.8† | 1527 / 574 | 4599, 0, 0, 0 | PASSED:244 TIMEOUT:1 / same | 726 |  |
| examples-bzlmod-03 | same failure | console: last line `there were loading phase errors` (B113; genuine and 0.5.20: `not all targets were analyzed`) | 7.4† / 2.5† | 1.9† / 0.1† / 0.1† | 2.0† / 0.1† | 2.1† / 0.1† | 430 / 81 | 2, 0, 0, 0 | — | 3 | B113 (console) |
| examples-configurations | same failure | unchanged | 7.2† / 3.5† | 1.8† / 0.2† / 0.2† | 1.7† / 0.1† | 1.7† / 0.1† | 618 / 95 | 0, 0, 0, 0 | — | 54 |  |
| grpc | same failure | unchanged | 35.5 / 37.9 | 5.5 / 0.3 / 0.2 | 613.9 / 571.0 | — / — | 1764 / 1061 | 9360, 0, 0, 0 | — | 11419 |  |
| re2 | same failure | unchanged | 11.6† / 8.2† | 2.7† / 0.1† / 0.9† | 26.8† / 25.5† | 343.2† / 337.1† | 978 / 282 | 1085, 0, 0, 0 | PASSED:21 / same | 34 |  |
| riegeli | same failure | unchanged | 24.3† / 18.9† | 3.7† / 0.2† / 2.3† | 126.5† / 141.1† | 12.1† / 11.4† | 1336 / 625 | 2800, 0, 0, 0 | PASSED:2 / same | 264 |  |
| rules_cc | same failure | unchanged | 21.3† / 19.0† | 5.6† / 0.5† / 5.4† | 104.6† / 121.1† | 7.6† / 6.9† | 2105 / 1483 | 1984, 0, 0, 0 | FAILED:1 PASSED:453 SKIPPED:2 / same | 2456 |  |
| bazel-remote | cosmetic only | unchanged | 24.0† / 23.8† | 4.2† / 0.3† / 2.2† | 36.4† / 34.5† | 8.7† / 6.9† | 1440 / 749 | 973, 0, 0, 1 | PASSED:13 / same | 73 | C7 |
| capnproto | cosmetic only | unchanged | 17.1 / 8.2 | 3.1 / 0.1 / 0.1 | 35.4† / 36.4† | 13.3† / 11.3† | 1099 / 348 | 1270, 132, 0, 0 | FAILED TO BUILD:5 SKIPPED:14 / same | 185 | C5 |
| examples-frontend | cosmetic only | C3 gone (B103: the 10 rules_js `.bin` shims are in bazel-bin now); C11 not seen this run; build 29.2 against 24.6 s (P10: was 45.1 against 27.6) | 30.6 / 28.2 | 5.4 / 0.4 / 0.2 | 24.6 / 29.2 | 8.8 / 8.1 | 1667 / 1381 | 215816, 2, 2, 14 | PASSED:15 / same | 8701 | C4, C7, C11; P10 (build 1.2×) |
| examples-java-maven | cosmetic only | unchanged | 29.0 / 32.3 | 3.0 / 0.2 / 0.2 | 7.4 / 5.0 | 6.3 / 2.6 | 1153 / 421 | 133, 2, 0, 0 | PASSED:2 / same | 11 | C2 |
| examples-java-tutorial | cosmetic only | console matches genuine's but for `INFO: Found` (B106) | 21.4† / 15.0† | 3.0† / 0.1† / 0.3† | 5.5† / 3.5† | 3.1† / 0.7† | 746 / 274 | 11, 2, 0, 0 | — | 2 | C2 |
| examples-rust-deps-cargo | cosmetic only | unchanged | 36.8 / 25.1 | 2.6 / 0.1 / 0.1 | 24.9 / 23.0 | 3.0† / 0.5† | 1093 / 354 | 103, 0, 0, 1 | — | 3 | C4 |
| junit5-starter | cosmetic only | unchanged | 21.7 / 17.7 | 3.1 / 0.1 / 0.1 | 6.7 / 4.5 | 3.9 / 1.2 | 1257 / 412 | 100, 28, 0, 0 | PASSED:1 / same | 5 | C2 |
| protobuf | cosmetic only | unchanged | 44.7† / 45.3† | 7.6† / 0.6† / 11.4† | 619.6† / 645.4† | — / — | 2606 / 2420 | 19843, 21244, 0, 18 | — | 3411 | C2, C5, C7 |
| rules_foreign_cc-examples | cosmetic only | unchanged | 15.8 / 11.6 | 3.6 / 0.2 / 0.2 | 20.9 / 16.3 | 4.3 / 1.2 | 1250 / 606 | 345, 0, 0, 34 | PASSED:23 / same | 123 | C4 |
| rules_java | cosmetic only | unchanged | 27.5 / 33.8 | 4.7 / 0.2 / 0.1 | 7.7 / 4.1 | 7.1 / 7.1 | 1603 / 1474 | 1021, 14, 0, 0 | PASSED:321 / same | 1278 | C2 |
| rules_kotlin | cosmetic only | unchanged (C8 on `coffee_lib`: 7 hash diffs) | 33.5 / 38.6 | 4.5 / 0.3 / 0.1 | 61.4 / 60.4 | 710.8 / 755.9 | 1774 / 1235 | 2235, 1116, 0, 7 | PASSED:268 / same | 1319 | C2, C7, C8 |
| rules_lint-python | cosmetic only | unchanged | 26.4 / 24.2 | 3.6 / 0.3 / 0.1 | 23.2† / 20.6† | 4.5† / 1.4† | 1526 / 635 | 311, 1, 0, 2 | FAILED:2 FAILED TO BUILD:1 PASSED:41 / same | 138 | C4, C5 |
| rules_nodejs-smoke | cosmetic only | unchanged | 12.3 / 8.7 | 3.3 / 0.5 / 0.2 | 3.4 / 1.4 | 3.1 / 0.6 | 1284 / 588 | 54, 0, 0, 1 | PASSED:10 / same | 34 | C4 |
| rules_pkg | cosmetic only | C5 gone: the failed `GitChangelog` (a local action) leaves `distro/changelog.txt` in bazel-bin as in genuine (B103) | 19.3 / 13.5 | 2.9 / 0.2 / 0.1 | 85.5† / 82.8† | 5.5† / 6.1† | 1247 / 538 | 956, 0, 0, 2 | FAILED:1 PASSED:104 SKIPPED:19 / same | 597 | C7 |
| rules_py | cosmetic only | `pytest_af_unix_test` failed on bazel-rs (C12: the project's tests race on `/tmp/rpy-<uid>`; genuine fails them too under `--runs_per_test=30`) | 39.5 / 54.9 | 7.4 / 0.7 / 0.2 | 184.7 / 192.1 | 12.4† / 10.8† | 3280 / 3866 | 4004, 0, 0, 4 | FAILED:2 PASSED:413 / FAILED:3 PASSED:412 | 7996 | C7, C12 |
| rules_rust-sys | cosmetic only | unchanged | 48.5 / 17.3 | 7.5 / 0.2 / 5.4 | 33.5 / 31.0 | 8.0 / 5.9 | 1264 / 376 | 815, 0, 0, 10 | PASSED:1 / same | 11 | C4 |
| rules_scala-scala3 | cosmetic only | unchanged | 18.4 / 12.6 | 3.1 / 0.2 / 0.1 | 10.3† / 9.7† | 4.1† / 1.9† | 811 / 316 | 10, 2, 0, 0 | — | 2 | C5 |
| rules_ts-examples | cosmetic only | unchanged | 17.4 / 11.8 | 3.8 / 0.3 / 2.0 | 96.0 / 92.3 | 4.8 / 2.3 | 1401 / 521 | 54123, 0, 0, 2 | PASSED:188 / same | 2321 | C7 |
| rules_zig | cosmetic only | unchanged | 26.5 / 30.8 | 11.2 / 0.4 / 8.8 | 34.3 / 32.1 | 12.6 / 11.0 | 1829 / 1074 | 1292, 0, 0, 28 | PASSED:211 SKIPPED:4 / same | 610 | C6 |
| with_cfg-examples | cosmetic only | unchanged | 31.8 / 25.0 | 8.0 / 0.3 / 0.1 | 12.8 / 6.3 | 5.4 / 1.2 | 1735 / 886 | 213, 31, 0, 0 | PASSED:20 / same | 194 | C2 |
| yalantinglibs | cosmetic only | unchanged | 10.4 / 4.8 | 3.0 / 0.2 / 0.1 | 69.9† / 63.7† | 52.8† / 50.5† | 789 / 229 | 128, 4, 0, 0 | FAILED TO BUILD:1 PASSED:2 SKIPPED:2 / same | 16 | C5 |
| aspect-bazel-examples | differing | C10 flipped again (corpus-rerun4's 20 qwik bundle names; +1 hash diff) | 151.4 / 91.1 | 9.3 / 0.7 / 0.3 | 146.5 / 158.2 | 23.6† / 36.9† | 2208 / 1968 | 157172, 1914, 20, 1188 | FAILED:2 PASSED:32 / FAILED:1 PASSED:33 | 6834 | C2, C4, C7, C9, C10 |
| bazel-skylib | differing | **regression (B112):** `copy_of_empty_dir`'s tree (a `cp -R` of a fileless tree, read-only since B105, as in genuine) cannot be published: build † (genuine 0), `copy_directory_tests` FAILED TO BUILD, `test` exit 1 (genuine 3) | 22.0 / 16.3 | 4.8 / 0.2 / 0.2 | 105.0 / 101.8† | 4.7† / 1.9† | 1301 / 464 | 689, 0, 0, 0 | FAILED:4 PASSED:158 / FAILED:4 FAILED TO BUILD:1 PASSED:157 | 445 | B112 |
| flatbuffers | differing | unchanged | 13.9† / 6.1† | 2.4† / 0.2† / 0.3† | 3.1† / 0.4† | 2.6† / 0.4† | 858 / 209 | 0, 0, 0, 0 | — | 91 | B82 |
| rules_jvm_external-simple | differing | unchanged | 42.1† / 21.1† | 3.8† / 0.3† / 0.3† | 3.7† / 1.6† | 3.5† / 1.3† | 1611 / 535 | 0, 0, 0, 0 | — | 2 | B47 |
| rules_python-bzlmod | differing | unchanged; peak 1.6 GB now (was 2.6; genuine 1.8) | 39.1 / 27.1 | 4.1 / 0.5 / 0.1 | 42.9 / 37.0 | 6.7 / 5.8 | 1822 / 1566 | 319, 0, 0, 2 | PASSED:31 / same | 176 | B34 (repository modes and links: by design) |

Notes:

- **bazel-skylib (B112, the regression):** `//tests/copy_directory:copy_of_empty_dir`
  copies the tree of an `empty_directory` target with skylib's
  `rm -rf "$2" && cp -fR "$1/" "$2"`. Since B105 a sandboxed spawn sees a
  tree without files as genuine does, read-only (0555: genuine stages a
  symlink to its published 0555 tree), so `cp -R` creates a 0555 output
  directory — in genuine too (a probe action printed `out 555 directory`
  on both). Genuine publishes it; bazel-rs renames the tree into its cache,
  and renaming a directory to another parent needs write permission on it
  (for its `..` entry): `cannot publish tree …: Permission denied (os
  error 13)`. So the build fails (370 of 372 top-level targets built,
  exit 1 against genuine's 0), `copy_directory_tests` is FAILED TO BUILD
  and `test` exits 1 (genuine 3, its four FAILED tests unchanged). The
  publication bug itself is older: 0.5.20 fails the same way on an action
  that leaves its tree's root read-only (`mkdir -p $1 && chmod 555 $1`);
  0.5.20 passed bazel-skylib only because it staged the empty tree
  writable. Deterministic (a targeted rerun on fresh states: genuine and
  0.5.20 pass, 0.5.33 fails); repro below.
- **examples-frontend (C3 gone):** 215,816 / 2 / 2 / 14 against
  corpus-rerun5's 215,806 / 12 / 2 / 15. The 10 rules_js lifecycle-hook
  `.bin` shims (C3) are in bazel-rs's `bazel-bin` too now: the hooks are
  standalone spawns (436 `local` processes on both tools), and since B103
  they run in the persistent execution root and write their undeclared
  files into the real `bazel-out`, as genuine's do. The next.js build id
  directory is renamed as always (C7, two files each side);
  `pages-manifest.json` matched this time (C11 is order-dependent, not
  gone). Its build: 29.2 against 24.6 s (corpus-rerun5 45.1 against 27.6;
  P10, see Performance).
- **rules_pkg (C5 gone):** `distro/changelog.txt`, the output of the
  failing `GitChangelog` action (`execution_requirements = {"local":
  "1"}`: it runs `git log` in the checkout, which the corpus copies without
  `.git`), stays in `bazel-bin`
  on both tools now (B103: a standalone spawn writes in the execution root,
  and a failed one's output remains, as in genuine): 956 / 0 / 0 / 2, the
  two C7 stamped archives left.
- **rules_py (C12):** `//py/tests/tmpdir-af-unix:pytest_af_unix_test`
  failed on bazel-rs (`test_alias_handles_non_utf8_path`: "non-UTF-8 path
  fell back to the long path"). The project's own tests race: rules_py's
  launcher puts short aliases of `TEST_TMPDIR` in the host's
  `/tmp/rpy-<uid>`, and `check_alias_dir_rejects_writable_modes` (run by
  both `pytest_af_unix_test` and `unittest_af_unix_test`) briefly makes
  that directory group- and world-writable to check that the launcher then
  refuses it; a test running at that moment gets no alias. Three reruns of
  the package pass on both tools; with `--runs_per_test=30` of the two
  tests genuine failed `unittest_af_unix_test` 2 times out of 30 and
  bazel-rs failed `pytest_af_unix_test` (`test_alias_dir_rejects_writable_modes`
  this time). A scheduling-dependent test status, either tool: new
  cosmetic class C12.
- **aspect-bazel-examples (C10):** flipped again to corpus-rerun4's state:
  bazel-rs wrote the 20 qwik bundle names of `//qwik/app:vite` built alone
  (`BQq30NBv-bundle-graph.json`), genuine its whole-build set; 157,172 /
  1,914 / 20 / 1,188 against corpus-rerun4's 157,168 / 1,918 / 20 / 1,188
  (four more common files, beyond the first 200 names the full hash
  keeps). Test statuses (C9) unchanged.
- **examples-bzlmod-03 (B113):** the same exit codes; its console gained
  genuine's `ERROR:` prefix on the dependency error and the `Analysis
  failed` line (B106), but its last line changed to `ERROR: command
  succeeded, but there were loading phase errors`, where genuine (and
  0.5.20) print `…, but not all targets were analyzed` for a dependency in
  an unresolvable repository (`@emojis//file`). Repro below.
- **rules_python-bzlmod:** the same 2 differences (B34's repository part,
  by design); its cold peak is 1,566 MB now (corpus-rerun5 2,575; genuine
  1,822): mem5, one parameter list per function without default values in
  rules_python's `python` extension.
- **openroad:** `build //:openroad` by hand at `--jobs=8`: genuine
  1,239.3 s, bazel-rs 1,303.9 s (0.95×; CPU time of the client tree 9,930
  against 10,295 s; peak RSS 2.3 against 1.7 GB), the same 13,480
  processes; all 19,201 `bazel-bin` files identical.
- **rules_kotlin:** unchanged, C8 on `coffee_lib` as in corpus-rerun5 (7
  hash differences).
- Every other row has corpus-rerun5's files: the analysis compared each
  project's hash differences and one-side files file by file with
  corpus-rerun5's full hash (the first 500 names of each list), its exit
  codes per phase, its `query` labels and its test statuses per label, for
  both tools.
- **Standalone spawns (B103):** 13 projects run `local` spawns (the
  process summaries agree on both tools): examples-frontend 436 in its
  build, bazel-gazelle 5 (+1 in `test`), aspect-bazel-examples 4, bazel-remote,
  examples-java-maven and rules_oci-smoke 2, protobuf, rules_nodejs-smoke
  and rules_py 1; tests tagged `local` in bazel-skylib (4), buildtools,
  rules_pkg and rules_zig (2). Their outputs, exit codes and test statuses
  match corpus-rerun5's except for the two improvements above
  (examples-frontend's shims, rules_pkg's changelog). No project's root
  `.bazelrc` selects `--spawn_strategy=local`/`standalone` outside an
  unused config (`ci`, `testone`; grpc's and rules_foreign_cc's strategy
  lines are in rc files the corpus does not read). Tree inputs (B105): the
  only output change is bazel-skylib's empty tree (B112).

### Failing commands' consoles (corpus-rerun6)

70 commands exit non-zero on at least one tool (corpus-rerun5: 69;
bazel-skylib's `build` is new). For each, the diagnostic lines of both
consoles — `ERROR:`, `WARNING:`, `FAILED:`, `Analysis failed`, native's
`bazel-rs:` fatal lines, `Target … failed to build`, the build and test
summaries, `INFO: N processes` — were compared after normalizing paths
(workspace, output base, bazel-rs's execution roots), configuration hashes
and times (script `/tmp/opencode/w/corpus-rerun6-console.py` on the host;
run on corpus-rerun5's logs for the baseline):

| console class | corpus-rerun5 (0.5.20) | corpus-rerun6 (0.5.33) |
|---|---|---|
| same lines, same order | 1 | 1 |
| same lines, other order | 10 | 10 |
| same `ERROR:` lines, other `INFO:`/`WARNING:` lines | 16 | 19 |
| different `ERROR:` lines | 42 | 40 |

The corpus runs every phase with `--keep_going`, so B106's main case (a
pattern or analysis failure without it) is not exercised; its
`--keep_going` part and B110 are, and they closed differing lines in 21
commands: examples-java-tutorial (4 commands: now genuine's `ERROR:`
location line, `Analysis failed` and `there were loading phase errors`;
only `INFO: Found 2 targets` against genuine's `1` and its place differ),
examples-bzlmod-03 (4: the `ERROR:` prefix and `Analysis failed`, but
B113), riegeli (4: the two `ERROR:` dependency lines and `Analysis
failed`), rules_cc (4: the last line), protobuf (3: `errors encountered
resolving select() keys`) and rules_jvm_external-simple (2: the last line
and `INFO: 1 process: 1 internal.`). Worse: bazel-skylib (B112's lines)
and examples-bzlmod-03's last line (B113). What still differs, all present
in corpus-rerun5:

- genuine's `WARNING: …MODULE.bazel:L:C: The attribute 'compatibility_level'
  in module() is a no-op …` (and `max_compatibility_level` in `bazel_dep()`)
  in 12 projects' every batch command; bazel-rs prints neither (B114);
- `INFO: Found N targets` counts the targets whose analysis failed and
  comes before the errors (genuine: after `Build succeeded for only`,
  without them);
- BUILD-file evaluation errors: `ERROR: error: name 'proto_library' is not
  defined …` once, without location (genuine: one `ERROR: FILE:L:C:` per
  use plus `package contains errors: PKG`; cel-cpp, riegeli), and
  Starlark tracebacks in starlark-rust's `* file:line` form (re2, grpc);
- a failing repository rule: `ERROR: repository NAME (RULE): Traceback …`
  (genuine `An error occurred during the fetch of repository 'NAME':` and
  the `no such package` lines; protobuf, rules_cc);
- examples-configurations still ends on native's fatal path
  (`bazel-rs: error loading project files: …`, without `INFO: 0 processes.`
  and `ERROR: Build did NOT complete successfully`): B106 covers pattern,
  analysis and input failures, not a `PROJECT.scl` without a package;
- B47's and B82's own errors (rules_jvm_external-simple, flatbuffers) and
  rules_cc's extra `no such target '//cc/private/bazel7:BUILD'` error.

### New bugs (corpus-rerun6), with minimal repros

- **B112 (regression of the corpus result; the bug is in 0.5.20 too): a
  tree output whose root directory is read-only cannot be published.** (Fixed in b112-b114: the bug table's row.)
  Workspace `/tmp/opencode/w/corpus-rerun6-b112` on the host (no
  dependencies; script `corpus-rerun6-b112.sh`): a rule declaring a
  directory output, run by `ctx.actions.run_shell`, with
  `empty` (`mkdir -p "$1"`), `copy_of_empty` (skylib's
  `rm -rf "$2" && cp -fR "$1/" "$2"` of `empty`), `ro_empty`
  (`mkdir -p "$1" && chmod 555 "$1"`), `ro_file` (the same with a file
  inside), `ro_sub` (only a subdirectory read-only) and `*_local`
  variants (`execution_requirements = {"local": "1"}`). `build
  --keep_going //...`: genuine exits 0 and every tree is published (0555).
  bazel-rs 0.5.20 fails `ro_empty`, `ro_file` and `ro_empty_local` with
  `ERROR: action '//:ro_empty#0': … has missing or invalid output
  'bazel-out/k8-fastbuild/bin/ro_empty': cannot publish tree
  '<cache>/work/<key>/completed/outputs/…': Permission denied (os error
  13)`; 0.5.33 also fails `copy_of_empty` and `copy_of_empty_local`, whose
  input is 0555 now (sandboxed: B105; standalone: the persistent execution
  root's real tree, B103), as genuine's is. `ro_sub` passes everywhere.
  Cause: `publish_tree` (src/action.rs) renames the tree's root
  directory into the cache, and rename(2) of a directory to another
  parent needs write permission on it. Without `--keep_going` the failure
  also takes native's fatal path (`bazel-rs: action '…': … cannot publish
  tree …`, the test NO STATUS, `Executed 0 out of 1 test: 1 was skipped.`;
  genuine reports an action failure and FAILED TO BUILD). Fix direction:
  make the tree root (and any directory publication must rename or write
  into) writable before the rename, then apply the published tree's modes
  as now.
- **B113 (console regression; exit codes equal): `--keep_going`'s last
  line for a dependency in an unresolvable repository.** (Fixed in b112-b114: the bug table's row.) Workspace
  `/tmp/opencode/w/corpus-rerun6-b113`: `//:unknown_repo`, a genrule with
  `srcs = ["@emojis//file"]` (no such repository), `//tgt:missing_target`
  with `srcs = ["//other:nope"]` (an existing package without that
  target), and good genrules. `build --keep_going`: genuine ends with
  `ERROR: command succeeded, but not all targets were analyzed` for
  `//:all` (the repository case), `…, but there were loading phase errors`
  for `//tgt:all //other:all` (the missing target) and for `//...` (both).
  0.5.20 printed `not all targets were analyzed` in all three, 0.5.33
  prints `there were loading phase errors` in all three. Genuine counts an
  unresolvable repository as an analysis failure, a missing target of a
  loaded package as a loading error.
- **B114 (console; 0.5.20 too): the `compatibility_level` no-op warnings.** (Fixed in b112-b114: the bug table's row.)
  Genuine 9.3.1 warns `WARNING: <root MODULE.bazel>:L:C: The attribute
  'compatibility_level' in module() is a no-op and will be removed in a
  future Bazel release. Please remove it from your MODULE.bazel file.`
  when the root module sets it (any value but the default -1), and the
  same for `max_compatibility_level` in a root `bazel_dep()`
  (ModuleFileGlobals.java:160-167, 291-298), whenever it evaluates the
  root module file (every `--batch` command; not a warm server's repeat);
  bazel-rs prints neither. 12 corpus projects: bazel-skylib, boringssl,
  flatbuffers, googletest, grpc, protobuf, re2, rules_cc, rules_kotlin,
  rules_py, rules_python-bzlmod, rules_zig.

The repros ran with genuine 9.3.1, bazel-rs 0.5.20 and 0.5.33 on fresh
states below `/home/coder` (removed afterwards); logs in
`/tmp/opencode/w/corpus-rerun6/{b112,repro,rerun}` on the host.

## corpus-rerun5 (0.5.20, 2026-12-16)

Full rerun of all 64 projects on 2026-12-16 (12:29 → 19:43), branch
corpus-rerun5: the released bazel-rs 0.5.20 (the
`x86_64-unknown-linux-musl` release archive, sha256 `bcc7f3a1…`; binary
`a8dc2e69…`; main 1d075e23) against genuine `bazel-9.3.1-linux-x86_64`.
The same harness (scripts/oss_corpus.py, unchanged since corpus-rerun3),
the same source checkouts (every one at its pinned commit, clean), the
same caps and the same workspace location as corpus-rerun4: `--jobs=8`, a
40-minute cap per command (OpenROAD's `build //:openroad` by hand,
rules_kotlin's `test` with its 60-minute entry), bazel-rs with
`BAZEL_RS_MAX_MEMORY_MB=6144`, genuine with `--host_jvm_args=-Xmx6g`, one
project at a time under the host's heavy-run lock with at least 60 GB
available, states and workspace copies below `/home/coder/corpus-rerun5-ws`
(outside sandbox-writable roots), and **every** common `bazel-bin` file
hashed (536,622 files, 43 GB). New in this run, for the host's nearly full
disk:

- absolute disk gates instead of corpus-rerun4's `df` below 90%: a project
  starts only with at least 120 GB free (OpenROAD's state was 25 GB at its
  end in corpus-rerun4, so its own gate, 25 + 40 GB, is below the general
  one); before each command of a project the harness pauses while less than
  60 GB are free (until 80 GB); once a project's results, full hashes and
  differing files are recorded, its workspace copies and both tools'
  output bases and caches are deleted (logs, results, hashes and the
  load, memory and disk samples are kept). Neither gate ever waited: free
  space was 116–153 GB during the first three projects and 0.5–2.4 TB after
  the host's owner freed space at about 13:00. One project's state at a
  time: aspect-bazel-examples 35 GB at most (bb-storage 29, rules_kotlin
  23, OpenROAD 21, examples-frontend 19, protobuf 18, rules_py 16, every
  other project 10 GB or less), 349 GB over the run.
- the first attempt of the first four projects (abseil-cpp, googletest,
  re2, capnproto) stopped in the harness's log copy (a log directory the
  run's setup had not created; no tool involved); they ran again from
  scratch after the other 60.

The 1-minute load during the projects was 7–179 (10th–90th percentile
15–64; corpus-rerun4 5–129 and 9–39), and downloads were slower than on
2026-12-08: the cold times of **both** tools rose on several projects
(tink-cc-examples genuine 19.1 → 34.8 s, bazel-rs 12.6 → 30.0;
junit5-starter 23.6 → 95.5 and 16.4 → 63.7; OpenROAD 71.6 → 127.3 and
82.3 → 119.7). Ratios within this run compare the tools; whether bazel-rs
itself changed is settled by a controlled A/B of 0.5.14, 0.5.20 and
genuine (alternating rounds, see "Performance vs genuine
(corpus-rerun5)"). `query //...` labels match on all 64 (59,464 labels);
exit codes match on every phase of all 64.

**Summary against corpus-rerun4** (its table below):

| class | corpus-rerun4 (0.5.14) | corpus-rerun5 (0.5.20) |
|---|---|---|
| identical | 30 | 30 |
| same failure | 9 | 9 |
| cosmetic only (C1–C11) | 21 | 21 |
| differing | 4 | 4 |
| blocked | 0 | 0 |

- **Regressions: none.** Every project keeps its class; no exit code,
  `query` label, file list or test status got worse, and the hash
  differences are corpus-rerun4's files apart from three flips of known
  nondeterminism (below). No bazel-rs time or peak RSS got worse: no
  project's cold peak moved by more than 10% (their sum 45.3 → 44.7 GB),
  and the A/B of the five projects whose cold ratio fell by more than 20%
  (bazel-skylib, rules-template, rules_scala-scala3, tink-cc-examples,
  yalantinglibs), googletest's build, examples-frontend's build and the
  three call-outs (OpenROAD, rules_py, rules_python-bzlmod) finds no
  slowdown: 0.5.20's medians are at or below 0.5.14's or within the
  spread of the runs, at the same or a lower peak RSS. The corpus's
  differences were the network and the load.
- **Better since 0.5.14:** rules_py's `test` 24.3 → 12.0 s (genuine 13.9;
  P9, the interpreter's bytecode compiled at publication); A/B medians:
  OpenROAD's cold analysis with the repositories fetched 24.2 → 21.5 s,
  rules_py's cold `--nobuild` 67.0 → 59.8 s, examples-frontend's build
  46.6 → 38.6 s. The one cost seen: about 1 s more CPU (not wall) on
  a cold fetch of a hermetic CPython (rules_scala-scala3, 12.2 → 13.2 s
  CPU), P9's compile at publication, as designed.
- **Changed by the environment:** examples-frontend's two `cosmo.zip`
  downloads succeed now (they hung in corpus-rerun4), so every phase exits
  0 on both tools (was † on both), `//react/src:lint` builds and passes on
  both, and B98 (fixed in 0.5.15) is not exercised. With the downloads
  gone its build is measurable for the first time: bazel-rs 45.1 against
  27.6 s (P10, below).
- **Flips of known nondeterminism:** aspect-bazel-examples' qwik bundles
  (C10) match this time (157,188 / 1,898 / 0 / 1,187, parity-b96's
  counts); rules_kotlin's C8 pair is back on `coffee_lib` (its jars and
  `coffee_app_deploy.jar`: 7 hash differences against 6); examples-frontend's
  `next.js/.next/server/pages-manifest.json` has its keys in another order
  on bazel-rs (new cosmetic class C11, below).
- **New:** C11 (next.js manifest key order) and P10 (examples-frontend's
  build: the critical path waits behind cheap npm actions). No new bug in
  the corpus; B101, found the same day outside it (bwllaming/code's gazelle
  job), is in the bug table.

Times are wall seconds: genuine (g) against bazel-rs (rs); † marks a
non-zero exit. Rows are grouped by class. "vs corpus-rerun4" compares
with that project's row in corpus-rerun4's table.

| project | class | vs corpus-rerun4 | cold nobuild g / rs (s) | warm nobuild g-batch / g-server / rs (s) | build g / rs (s) | test g / rs (s) | peak RSS cold g / rs (MB) | outputs (common, only g, only rs, hash diff; all hashed) | tests g / rs | query labels | open differences |
|---|---|---|---|---|---|---|---|---|---|---|---|
| abseil-cpp | identical | unchanged | 15.0 / 9.6 | 3.5 / 0.2 / 0.2 | 140.1 / 127.9 | 59.9 / 62.6 | 1132 / 412 | 2767, 0, 0, 0 | PASSED:252 / same | 587 |  |
| abseil-py | identical | unchanged | 12.0 / 7.2 | 2.9 / 0.3 / 0.1 | 4.5 / 1.0 | 13.4 / 11.1 | 786 / 236 | 222, 0, 0, 0 | PASSED:26 / same | 62 |  |
| bb-storage | identical | unchanged | 160.8 / 121.2 | 5.5 / 0.5 / 0.2 | 72.3 / 72.9 | 12.4 / 11.2 | 2008 / 1101 | 4521, 0, 0, 0 | PASSED:36 / same | 473 |  |
| boringssl | identical | unchanged | 13.7 / 6.4 | 3.6 / 0.3 / 0.2 | 50.5 / 50.2 | 21.5 / 18.2 | 833 / 248 | 1479, 0, 0, 0 | PASSED:5 / same | 15 |  |
| buildtools | identical | unchanged | 30.0 / 22.4 | 6.8 / 0.4 / 0.3 | 71.2 / 51.6 | 7.3 / 3.7 | 1677 / 777 | 566, 0, 0, 0 | PASSED:25 / same | 176 |  |
| diff.bzl | identical | unchanged | 21.4 / 14.7 | 3.1 / 0.2 / 0.2 | 11.6 / 11.0 | 3.7 / 0.8 | 1181 / 329 | 308, 0, 0, 0 | PASSED:6 / same | 233 |  |
| examples-bzlmod-01 | identical | unchanged | 12.2 / 5.8 | 3.1 / 0.2 / 0.1 | 7.4 / 4.3 | 3.5† / 0.3† | 662 / 237 | 187, 0, 0, 0 | — | 1 |  |
| examples-bzlmod-02 | identical | unchanged | 12.1 / 8.0 | 2.8 / 0.1 / 0.1 | 6.7 / 4.5 | 3.5† / 0.5† | 727 / 243 | 195, 0, 0, 0 | — | 2 |  |
| examples-bzlmod-04 | identical | unchanged | 32.6 / 4.7 | 2.8 / 0.2 / 0.2 | 2.7 / 0.2 | 2.8† / 0.2† | 805 / 223 | 1, 0, 0, 0 | — | 1 |  |
| examples-bzlmod-05 | identical | unchanged | 9.3 / 3.3 | 2.4 / 0.1 / 0.1 | 2.7 / 0.1 | 2.5† / 0.1† | 417 / 78 | 1, 0, 0, 0 | — | 1 |  |
| examples-bzlmod-06 | identical | unchanged | 8.7 / 3.6 | 2.4 / 0.1 / 0.1 | 2.5 / 0.1 | 2.5† / 0.1† | 408 / 78 | 1, 0, 0, 0 | — | 1 |  |
| examples-cpp-tutorial | identical | unchanged | 13.1 / 5.8 | 2.9 / 0.1 / 0.1 | 3.1 / 0.6 | 3.2† / 0.3† | 760 / 230 | 13, 0, 0, 0 | — | 3 |  |
| examples-rules | identical | unchanged | 14.2 / 8.1 | 3.2 / 0.2 / 0.1 | 3.8 / 1.1 | 3.7 / 0.8 | 831 / 260 | 103, 0, 0, 0 | PASSED:1 / same | 54 |  |
| examples-rust-ffi | identical | unchanged | 68.3 / 17.9 | 3.1 / 0.2 / 0.1 | 4.5 / 1.7 | 3.5† / 0.7† | 843 / 391 | 57, 0, 0, 0 | — | 4 |  |
| googletest | identical | unchanged | 18.4 / 10.3 | 3.3 / 0.2 / 0.1 | 40.1 / 50.0 | 11.0 / 10.1 | 1156 / 383 | 529, 0, 0, 0 | PASSED:44 / same | 90 |  |
| grpc-gateway | identical | unchanged | 24.7 / 20.4 | 4.1 / 0.3 / 0.2 | 35.4 / 31.7 | 4.8 / 1.0 | 1531 / 495 | 1294, 0, 0, 0 | PASSED:13 / same | 78 |  |
| highway | identical | unchanged | 27.6 / 6.4 | 3.0 / 0.2 / 0.1 | 373.2 / 338.6 | 777.8 / 796.5 | 673 / 246 | 1053, 0, 0, 0 | PASSED:138 / same | 215 |  |
| limdor-cpp | identical | unchanged | 11.9 / 6.1 | 2.9 / 0.2 / 0.1 | 4.0 / 0.7 | 5.6 / 1.5 | 782 / 245 | 18, 0, 0, 0 | PASSED:1 / same | 4 |  |
| limdor-rust | identical | unchanged | 29.3 / 21.8 | 3.3 / 0.2 / 0.1 | 4.9 / 1.8 | 3.3 / 0.6 | 801 / 465 | 91, 0, 0, 0 | PASSED:1 / same | 4 |  |
| openroad | identical | unchanged; peak 3.8 GB (genuine 2.9) | 127.3 / 119.7 | 8.7 / 0.7 / 1.4 | 1285.7 / 1325.6 (`//:openroad`) | — / — | 2907 / 3826 | 19201, 0, 0, 0 | — | 7079 |  |
| rules-template | identical | unchanged | 28.2 / 31.6 | 4.0 / 0.2 / 0.2 | 26.4 / 23.5 | 3.8 / 0.8 | 1351 / 349 | 446, 0, 0, 0 | PASSED:2 / same | 27 |  |
| rules_buf-bzlmod | identical | unchanged | 27.4 / 24.7 | 5.5 / 0.3 / 0.2 | 91.7 / 82.6 | 4.9 / 0.9 | 1354 / 390 | 460, 0, 0, 0 | PASSED:1 / same | 7 |  |
| rules_go-basic_gazelle | identical | unchanged | 30.4 / 20.7 | 3.6 / 0.3 / 0.2 | 30.6 / 28.2 | 4.0 / 0.7 | 1287 / 367 | 117, 0, 0, 0 | PASSED:1 / same | 5 |  |
| rules_js-e2e-bzlmod | identical | unchanged | 20.0 / 11.6 | 3.5 / 0.3 / 0.2 | 8.9 / 6.8 | 4.0 / 1.4 | 1224 / 478 | 14220, 0, 0, 0 | PASSED:9 / same | 237 |  |
| rules_lint-shell | identical | unchanged | 27.1 / 22.0 | 3.5 / 0.3 / 0.2 | 24.5 / 21.8 | 3.9 / 0.7 | 1226 / 430 | 65, 0, 0, 0 | PASSED:8 / same | 30 |  |
| rules_oci-smoke | identical | unchanged | 35.4 / 9.2 | 2.9 / 0.2 / 0.2 | 3.2 / 0.7 | 3.4 / 1.4 | 784 / 279 | 60, 0, 0, 0 | PASSED:6 / same | 25 |  |
| rules_python-pip_parse | identical | unchanged | 36.5 / 31.6 | 3.5 / 0.4 / 0.2 | 4.4 / 1.1 | 4.6 / 1.9 | 1639 / 739 | 56, 0, 0, 0 | PASSED:2 / same | 9 |  |
| rules_rust-all_crate_deps | identical | unchanged | 65.7 / 51.3 | 3.3 / 0.3 / 0.2 | 34.2 / 30.7 | 4.1 / 0.8 | 1579 / 539 | 368, 0, 0, 0 | PASSED:3 / same | 7 |  |
| rules_rust-proto | identical | unchanged | 73.2 / 69.9 | 3.9 / 0.3 / 0.2 | 106.6 / 99.6 | 4.7 / 3.3 | 1657 / 670 | 402, 0, 0, 0 | PASSED:3 / same | 17 |  |
| tink-cc-examples | identical | unchanged | 34.8 / 30.0 | 3.7 / 0.2 / 0.2 | 183.4 / 185.0 | 5.0 / 1.9 | 1248 / 496 | 3499, 0, 0, 0 | PASSED:13 / same | 37 |  |
| bazel-gazelle | same failure | unchanged | 39.3 / 44.8 | 4.5 / 0.3 / 0.1 | 100.2 / 103.5 | 47.7† / 51.0† | 1525 / 690 | 2551, 0, 0, 0 | FAILED:2 PASSED:194 / same | 446 |  |
| bazel-skylib | same failure | unchanged | 40.2 / 46.3 | 3.5 / 0.3 / 0.2 | 96.5 / 89.0 | 4.4† / 2.1† | 1386 / 471 | 689, 0, 0, 0 | FAILED:4 PASSED:158 / same | 445 |  |
| cel-cpp | same failure | unchanged | 28.4† / 24.5† | 4.0† / 0.2† / 4.4† | 430.3† / 451.5† | 314.5† / 313.5† | 1478 / 583 | 4599, 0, 0, 0 | PASSED:244 TIMEOUT:1 / same | 726 |  |
| examples-bzlmod-03 | same failure | unchanged | 11.2† / 3.3† | 2.4† / 0.1† / 0.1† | 2.6† / 0.1† | 2.5† / 0.1† | 412 / 80 | 2, 0, 0, 0 | — | 3 |  |
| examples-configurations | same failure | unchanged | 9.3† / 4.9† | 2.2† / 0.2† / 0.2† | 2.1† / 0.2† | 2.1† / 0.2† | 603 / 97 | 0, 0, 0, 0 | — | 54 |  |
| grpc | same failure | unchanged | 51.3 / 42.4 | 5.0 / 0.3 / 0.2 | 605.1 / 621.5 | — / — | 1631 / 1059 | 9360, 0, 0, 0 | — | 11419 |  |
| re2 | same failure | unchanged | 16.2† / 8.2† | 3.1† / 0.2† / 1.1† | 26.6† / 26.7† | 331.7† / 322.7† | 1023 / 282 | 1085, 0, 0, 0 | PASSED:21 / same | 34 |  |
| riegeli | same failure | unchanged | 38.2† / 17.0† | 4.2† / 0.2† / 2.5† | 140.4† / 140.9† | 12.0† / 14.0† | 1408 / 626 | 2800, 0, 0, 0 | PASSED:2 / same | 264 |  |
| rules_cc | same failure | unchanged | 38.9† / 19.1† | 7.1† / 0.5† / 4.7† | 106.8† / 90.8† | 7.2† / 7.4† | 2292 / 1480 | 1984, 0, 0, 0 | FAILED:1 PASSED:453 SKIPPED:2 / same | 2456 |  |
| bazel-remote | cosmetic only | unchanged | 30.1† / 26.0† | 4.7† / 0.3† / 2.3† | 39.1† / 37.9† | 9.3† / 7.4† | 1464 / 750 | 973, 0, 0, 1 | PASSED:13 / same | 73 | C7 |
| capnproto | cosmetic only | unchanged | 17.1 / 11.5 | 3.6 / 0.2 / 0.2 | 39.2† / 34.2† | 14.1† / 12.0† | 1059 / 346 | 1270, 132, 0, 0 | FAILED TO BUILD:5 SKIPPED:14 / same | 185 | C5 |
| examples-frontend | cosmetic only | the `cosmo.zip` host answers now (environment): every phase exits 0 on both (was † on both), `//react/src:lint` builds and passes on both; next.js build id renamed (C7); `pages-manifest.json` key order once (C11) | 56.8 / 40.2 | 5.2 / 0.3 / 0.2 | 27.6 / 45.1 | 10.1 / 9.7 | 1473 / 1394 | 215806, 12, 2, 15 | PASSED:15 / same | 8701 | C3, C4, C7, C11; P10 (build 1.6×) |
| examples-java-maven | cosmetic only | unchanged | 39.7 / 34.2 | 4.9 / 0.2 / 0.2 | 8.1 / 5.5 | 6.3 / 2.8 | 1328 / 431 | 133, 2, 0, 0 | PASSED:2 / same | 11 | C2 |
| examples-java-tutorial | cosmetic only | unchanged | 23.6† / 15.8† | 3.1† / 0.2† / 0.7† | 6.0† / 3.9† | 3.4† / 0.8† | 759 / 276 | 11, 2, 0, 0 | — | 2 | C2 |
| examples-rust-deps-cargo | cosmetic only | unchanged | 42.0 / 29.2 | 3.2 / 0.2 / 0.1 | 27.2 / 24.3 | 3.5† / 0.5† | 1035 / 354 | 103, 0, 0, 1 | — | 3 | C4 |
| junit5-starter | cosmetic only | unchanged | 95.5 / 63.7 | 3.5 / 0.2 / 0.1 | 8.1 / 5.1 | 4.6 / 1.4 | 1274 / 428 | 100, 28, 0, 0 | PASSED:1 / same | 5 | C2 |
| protobuf | cosmetic only | unchanged | 50.5† / 53.6† | 6.5† / 0.7† / 10.3† | 561.9† / 590.1† | — / — | 2407 / 2416 | 19843, 21244, 0, 18 | — | 3411 | C2, C5, C7 |
| rules_foreign_cc-examples | cosmetic only | unchanged | 27.2 / 13.8 | 4.3 / 0.3 / 0.2 | 24.1 / 22.8 | 4.6 / 1.3 | 1327 / 622 | 345, 0, 0, 34 | PASSED:23 / same | 123 | C4 |
| rules_java | cosmetic only | unchanged | 30.2 / 33.0 | 4.7 / 0.4 / 0.2 | 8.7 / 4.6 | 8.1 / 8.0 | 1646 / 1472 | 1021, 14, 0, 0 | PASSED:321 / same | 1278 | C2 |
| rules_kotlin | cosmetic only | C8 back on `coffee_lib` (and its `coffee_app_deploy.jar`): 7 hash diffs | 51.7 / 44.4 | 4.9 / 0.5 / 0.2 | 106.1 / 68.1 | 873.3 / 746.1 | 1832 / 1228 | 2235, 1116, 0, 7 | PASSED:268 / same | 1319 | C2, C7, C8 |
| rules_lint-python | cosmetic only | unchanged | 28.3 / 25.5 | 3.9 / 0.3 / 0.2 | 25.5† / 22.2† | 5.0† / 1.7† | 1461 / 637 | 311, 1, 0, 2 | FAILED:2 FAILED TO BUILD:1 PASSED:41 / same | 138 | C4, C5 |
| rules_nodejs-smoke | cosmetic only | unchanged | 33.0 / 9.1 | 3.6 / 0.5 / 0.1 | 4.0 / 1.7 | 3.8 / 0.6 | 1263 / 580 | 54, 0, 0, 1 | PASSED:10 / same | 34 | C4 |
| rules_pkg | cosmetic only | unchanged | 20.8 / 18.7 | 6.1 / 0.3 / 0.2 | 106.4† / 91.7† | 6.0† / 7.2† | 1287 / 542 | 955, 1, 0, 2 | FAILED:1 PASSED:104 SKIPPED:19 / same | 597 | C5, C7 |
| rules_py | cosmetic only | test 24.3 → 12.0 s (P9 fixed; genuine 13.9) | 41.3 / 55.0 | 8.0 / 1.1 / 0.3 | 199.6 / 226.2 | 13.9† / 12.0† | 3361 / 3928 | 4004, 0, 0, 4 | FAILED:2 PASSED:413 / same | 7996 | C7 |
| rules_rust-sys | cosmetic only | unchanged | 29.1 / 20.8 | 11.6 / 0.2 / 7.7 | 41.6 / 32.9 | 9.9 / 7.3 | 1352 / 398 | 815, 0, 0, 10 | PASSED:1 / same | 11 | C4 |
| rules_scala-scala3 | cosmetic only | unchanged | 20.6 / 20.1 | 11.4 / 0.1 / 0.1 | 11.7† / 10.8† | 4.8† / 2.4† | 788 / 348 | 10, 2, 0, 0 | — | 2 | C5 |
| rules_ts-examples | cosmetic only | unchanged | 38.0 / 15.5 | 3.9 / 0.4 / 2.4 | 130.0 / 120.6 | 7.4 / 3.3 | 1393 / 530 | 54123, 0, 0, 2 | PASSED:188 / same | 2321 | C7 |
| rules_zig | cosmetic only | unchanged | 33.1 / 34.3 | 13.6 / 0.6 / 11.3 | 41.5 / 35.3 | 16.3 / 13.6 | 2036 / 1075 | 1292, 0, 0, 28 | PASSED:211 SKIPPED:4 / same | 610 | C6 |
| with_cfg-examples | cosmetic only | unchanged | 49.8 / 32.1 | 7.3 / 0.4 / 0.1 | 10.3 / 6.4 | 4.7 / 1.6 | 1994 / 885 | 213, 31, 0, 0 | PASSED:20 / same | 194 | C2 |
| yalantinglibs | cosmetic only | unchanged | 19.7 / 14.2 | 2.9 / 0.1 / 0.1 | 79.6† / 65.2† | 54.4† / 60.7† | 711 / 232 | 128, 4, 0, 0 | FAILED TO BUILD:1 PASSED:2 SKIPPED:2 / same | 16 | C5 |
| aspect-bazel-examples | differing | C10 flipped back: the 20 qwik bundles and `q-manifest.json` match (parity-b96's counts) | 155.8 / 103.0 | 6.4 / 1.0 / 0.3 | 145.4 / 160.7 | 26.2† / 37.0† | 2210 / 1909 | 157188, 1898, 0, 1187 | FAILED:2 PASSED:32 / FAILED:1 PASSED:33 | 6834 | C2, C4, C7, C9, C10 |
| flatbuffers | differing | unchanged | 24.6† / 7.7† | 3.9† / 0.3† / 0.5† | 5.9† / 0.7† | 7.7† / 0.4† | 814 / 197 | 0, 0, 0, 0 | — | 91 | B82 |
| rules_jvm_external-simple | differing | unchanged | 116.8† / 29.9† | 3.9† / 0.3† / 1.4† | 3.8† / 1.5† | 4.1† / 1.4† | 1613 / 528 | 0, 0, 0, 0 | — | 2 | B47 |
| rules_python-bzlmod | differing | unchanged; peak 2.6 GB (genuine 1.8) | 44.6 / 32.6 | 4.4 / 0.3 / 0.2 | 42.8 / 37.3 | 6.0 / 6.5 | 1803 / 2575 | 319, 0, 0, 2 | PASSED:31 / same | 176 | B34 (repository modes and links: by design) |

Notes:

- **examples-frontend (C11, P10):** 215,806 / 12 / 2 / 15 against
  corpus-rerun4's 215,801 / 12 / 2 / 14: five more common files (the
  react lint target builds now), the next.js build id directory renamed
  (C7, two `_buildManifest.js`/`_ssgManifest.js` pairs on each side, as
  before) and `pages-manifest.json`: the same six entries, bazel-rs's file
  listing `/api/hello` before `/_error`. next.js 14.2.35 fills the
  manifest from `compilation.entrypoints`, whose insertion order is the
  completion order of the pages' asynchronous static-info reads
  (`createEntrypoints` in build/entries.ts: `Promise.all` over the pages,
  `server[bundlePath] = …` after `await getStaticInfoIncludingLayouts`), so
  the key order depends on I/O timing. Repro on fresh states (workspace
  copies below `/home/coder`): `build //next.js:next` twice and `build
  //...` twice per tool, then three `build //...` per tool after a cold
  `--nobuild` (the corpus's order): genuine wrote genuine's order 7 times
  out of 7 (8 with the corpus), bazel-rs 0.5.14 3 of 3, bazel-rs 0.5.20 6
  of 7 (the seventh: `/_document` before `/`; the corpus run was an eighth
  order). Identical inputs, different orders on one tool: the action
  itself is nondeterministic, and the mapping is the same; genuine was not
  seen flipping in its 8 runs. Its build (P10): 45.1 against 27.6 s in
  the corpus, 38.6 against 26.9 (0.5.14 46.6) in the A/B; see
  "Performance vs genuine (corpus-rerun5)".
- **aspect-bazel-examples (C10):** back to parity-b96's counts: the 20
  qwik bundles and `q-manifest.json` that differed in corpus-rerun4 match;
  the 1,187 other hash differences (C4/C7: mypy caches, rules_ruby's
  bundle), the 1,898 genuine-only files (C2) and the test statuses (C9;
  genuine's two Angular failures, its environment) are unchanged.
- **rules_kotlin (C8):** `coffee_lib-ksp-gensrc.jar`, `coffee_lib-kt.jar`,
  `coffee_lib.jar` and `coffee_app_deploy.jar` differ (corpus-rerun4:
  `ksp_mixed_resources_multiple_plugins`' three jars), the KSP2 worker's
  class-loader order of C8; the 3 C7 KSP srcjars (`chai_lib_src`,
  `generated_module_src`, `tea_lib_src`) unchanged.
- **rules_py (P9):** `test` 12.0 against genuine's 13.9 s (corpus-rerun4
  24.3 against 16.7): the Python-heavy tests run at genuine's speed now.
- **openroad:** `build //:openroad` by hand at `--jobs=8`: genuine
  1,285.7 s, bazel-rs 1,325.6 s (0.97×; CPU time of the client tree 10,441
  against 10,483 s; peak RSS 2.5 against 1.7 GB), the same 13,480
  processes; all 19,201 `bazel-bin` files identical.
- **rules_python-bzlmod:** the same 2 differences (B34's repository part,
  by design); peak RSS 2,575 against 1,803 MB (see Performance).
- Every other row has corpus-rerun4's files: the analysis compared each
  project's hash differences and one-side files file by file with
  corpus-rerun4's full hash (the first 500 names of each list; only
  aspect-bazel-examples has more), its exit codes per phase, its `query`
  labels and its test statuses per label, for both tools.

### New bugs (corpus-rerun5), with minimal repros

None. The one new output difference is C11 (above), next.js's own
nondeterminism. The repros were run with genuine 9.3.1, bazel-rs 0.5.14
and 0.5.20 on fresh states below `/home/coder` (removed afterwards); the
logs are in `/tmp/opencode/w/corpus-rerun5/{scratch-next,ab,diag}` on the
host.

## corpus-rerun4 (0.5.14, 2026-12-08/09)

Full rerun of all 64 projects on 2026-12-08/09 (22:28 → 04:53), branch
corpus-rerun4: the released bazel-rs 0.5.14 (the
`x86_64-unknown-linux-musl` release archive, sha256 `b5fc1e29…`; binary
`8647ca3e…`; main bf415197) against genuine `bazel-9.3.1-linux-x86_64`.
The same harness (scripts/oss_corpus.py, unchanged since corpus-rerun3),
the same source checkouts (every one at its pinned commit) and the same
caps as corpus-rerun3: `--jobs=8`, a 40-minute cap per command (OpenROAD's
`build //:openroad` by hand, rules_kotlin's `test` with its 60-minute
entry), bazel-rs with `BAZEL_RS_MAX_MEMORY_MB=6144`, genuine with
`--host_jvm_args=-Xmx6g`, one project at a time under the host's heavy-run
lock with at least 60 GB available, and **every** common `bazel-bin` file
hashed (536,597 files, 43 GB). One deliberate difference:

- the per-project states and workspace copies lie below
  `/home/coder/corpus-rerun4-ws`, not below `/tmp`. b34-modes stages
  settled sources as links to the live file except below a root the
  sandbox lets spawns write (`/tmp` and the like, see "B34 and the
  corpus's location" below), so this run sees sources staged as genuine
  stages them; corpus-rerun3 and its later per-project reruns saw blobs.

The 1-minute load during the projects was 5–129 (10th–90th percentile
9–39). `query //...` labels match on all 64 (59,464 labels); exit codes
match on every phase of all 64.

**Summary against corpus-rerun3** (corpus-rerun3's classes from its
latest rows: parity-b95, b78-external, p8-snapshot, b34-modes,
parity-b96):

| class | corpus-rerun3 (0.5.7 + later rows) | corpus-rerun4 (0.5.14) |
|---|---|---|
| identical | 30 | 30 |
| same failure | 9 | 9 |
| cosmetic only (C1–C10) | 18 | 21 |
| differing | 7 | 4 |
| blocked | 0 | 0 |

- **Regressions: none.** No project's exit codes, `query` labels, file
  lists or test statuses got worse, and no bazel-rs time or peak RSS got
  worse beyond the run-to-run noise. The one new output difference,
  aspect-bazel-examples' 20 qwik bundle names (plus `q-manifest.json`), is
  genuine's own nondeterminism (C10, below): genuine 9.3.1 writes both name
  sets for the same action key.
- **Better:** protobuf, rules_pkg and rules_py (differing → cosmetic):
  B34's source part is gone with the workspace outside `/tmp`. rules_pkg's
  `pkg_tar_test` passes on both tools and its `preserve_mode` and
  `preserve_mtime` tars match (2 C7 stamped archives left); protobuf's two
  `*_mvn-lib-resources.jar` match (18 C7 archives left); rules_py's 10
  zipper wheels match (4 C7 wheels left). rules_kotlin's C8 pair moved from
  `coffee_lib` to `ksp_mixed_resources_multiple_plugins` (genuine
  nondeterminism, as parity-b96 found).
- **Faster or smaller since 0.5.7** (mem3, mem4, orc-cold, p8-snapshot):
  OpenROAD's cold `build --nobuild` 121.2 → 82.3 s (genuine 71.6) and its
  peak RSS 4,743 → 3,867 MB; rules_py's cold 68.0 → 54.2 s, peak 6,044 →
  3,962 MB, warm 0.3 s; rules_lint-python's cold 46.5 → 29.2 s (genuine
  36.0); rules_java's peak 1,766 → 1,455 MB. The sum of bazel-rs's cold
  peaks over the 64 projects dropped 50.6 → 45.3 GB.
- **New:** B98 (the downloader's connect-timeout schedule:
  examples-frontend's slow failing downloads), B99 (extracted archive
  entries lose their mtimes), P9 (CPython cannot cache bytecode in the
  sealed repository trees: Python-heavy tests 3–4× slower) and the cosmetic
  class C10 (vite/rollup bundle names depend on the module-load order).
  B98, B99 and P9 are older than 0.5.7 (corpus-rerun3's numbers show them
  too); none is a regression.

Times are wall seconds: genuine (g) against bazel-rs (rs); † marks a
non-zero exit. Rows are grouped by class. "vs corpus-rerun3" compares
with that project's latest row.

| project | class | vs corpus-rerun3 | cold nobuild g / rs (s) | warm nobuild g-batch / g-server / rs (s) | build g / rs (s) | test g / rs (s) | peak RSS cold g / rs (MB) | outputs (common, only g, only rs, hash diff; all hashed) | tests g / rs | query labels | open differences |
|---|---|---|---|---|---|---|---|---|---|---|---|
| abseil-cpp | identical | unchanged | 14.9 / 10.7 | 3.6 / 0.2 / 0.2 | 131.3 / 123.4 | 84.5 / 72.4 | 1167 / 411 | 2767, 0, 0, 0 | PASSED:252 / same | 587 |  |
| abseil-py | identical | unchanged | 11.3 / 6.1 | 3.1 / 0.2 / 0.2 | 3.1 / 0.5 | 15.3 / 11.7 | 776 / 238 | 222, 0, 0, 0 | PASSED:26 / same | 62 |  |
| bb-storage | identical | unchanged | 134.4 / 110.6 | 5.5 / 0.2 / 0.2 | 70.3 / 74.1 | 12.3 / 11.8 | 1906 / 1141 | 4521, 0, 0, 0 | PASSED:36 / same | 473 |  |
| boringssl | identical | unchanged | 13.1 / 6.5 | 3.1 / 0.2 / 0.2 | 44.5 / 47.0 | 20.1 / 17.7 | 743 / 248 | 1479, 0, 0, 0 | PASSED:5 / same | 15 |  |
| buildtools | identical | unchanged | 24.3 / 21.6 | 4.6 / 0.3 / 0.2 | 51.0 / 49.6 | 8.4 / 4.2 | 1966 / 805 | 566, 0, 0, 0 | PASSED:25 / same | 176 |  |
| diff.bzl | identical | unchanged | 17.9 / 15.5 | 3.6 / 0.2 / 0.2 | 11.7 / 11.2 | 3.8 / 0.9 | 1089 / 339 | 308, 0, 0, 0 | PASSED:6 / same | 233 |  |
| examples-bzlmod-01 | identical | unchanged | 12.4 / 5.9 | 3.3 / 0.2 / 0.2 | 7.6 / 4.4 | 3.3† / 0.4† | 785 / 243 | 187, 0, 0, 0 | — | 1 |  |
| examples-bzlmod-02 | identical | unchanged | 11.4 / 6.3 | 3.1 / 0.2 / 0.1 | 7.5 / 4.5 | 3.5† / 0.5† | 780 / 246 | 195, 0, 0, 0 | — | 2 |  |
| examples-bzlmod-04 | identical | unchanged | 10.3 / 4.8 | 2.9 / 0.2 / 0.2 | 3.0 / 0.2 | 2.9† / 0.2† | 802 / 233 | 1, 0, 0, 0 | — | 1 |  |
| examples-bzlmod-05 | identical | unchanged | 8.8 / 3.6 | 2.3 / 0.2 / 0.1 | 2.5 / 0.1 | 2.5† / 0.1† | 423 / 80 | 1, 0, 0, 0 | — | 1 |  |
| examples-bzlmod-06 | identical | unchanged | 8.9 / 3.6 | 2.4 / 0.1 / 0.1 | 2.6 / 0.1 | 2.6† / 0.1† | 412 / 81 | 1, 0, 0, 0 | — | 1 |  |
| examples-cpp-tutorial | identical | unchanged | 12.1 / 5.8 | 3.2 / 0.2 / 0.2 | 3.4 / 0.6 | 3.3† / 0.3† | 763 / 233 | 13, 0, 0, 0 | — | 3 |  |
| examples-rules | identical | unchanged | 11.7 / 7.7 | 3.5 / 0.2 / 0.1 | 4.1 / 1.1 | 3.3 / 0.8 | 879 / 255 | 103, 0, 0, 0 | PASSED:1 / same | 54 |  |
| examples-rust-ffi | identical | unchanged | 55.7 / 16.5 | 2.9 / 0.1 / 0.1 | 4.1 / 1.7 | 3.1† / 0.8† | 832 / 411 | 57, 0, 0, 0 | — | 4 |  |
| googletest | identical | unchanged | 19.2 / 11.8 | 3.5 / 0.2 / 0.2 | 42.2 / 44.0 | 7.4 / 6.3 | 1199 / 387 | 529, 0, 0, 0 | PASSED:44 / same | 90 |  |
| grpc-gateway | identical | unchanged | 24.6 / 23.7 | 4.4 / 0.2 / 0.2 | 35.6 / 32.4 | 4.9 / 1.1 | 1455 / 520 | 1294, 0, 0, 0 | PASSED:13 / same | 78 |  |
| highway | identical | unchanged | 12.4 / 7.6 | 3.3 / 0.2 / 0.1 | 367.4 / 336.8 | 731.2 / 771.1 | 729 / 248 | 1053, 0, 0, 0 | PASSED:138 / same | 215 |  |
| limdor-cpp | identical | unchanged | 10.8 / 6.0 | 3.1 / 0.2 / 0.2 | 3.3 / 0.6 | 3.2 / 0.7 | 774 / 246 | 18, 0, 0, 0 | PASSED:1 / same | 4 |  |
| limdor-rust | identical | unchanged | 28.0 / 20.2 | 3.3 / 0.2 / 0.1 | 5.0 / 1.8 | 3.7 / 0.9 | 819 / 480 | 91, 0, 0, 0 | PASSED:1 / same | 4 |  |
| openroad | identical | unchanged; cold 121 → 82 s, peak 4.7 → 3.9 GB | 71.6 / 82.3 | 8.3 / 0.6 / 1.4 | 1300.9 / 1290.1 (`//:openroad`) | — / — | 3089 / 3867 | 19201, 0, 0, 0 | — | 7079 |  |
| rules-template | identical | unchanged | 26.4 / 21.4 | 3.7 / 0.3 / 0.2 | 26.5 / 23.6 | 4.1 / 0.9 | 1337 / 377 | 446, 0, 0, 0 | PASSED:2 / same | 27 |  |
| rules_buf-bzlmod | identical | unchanged | 28.2 / 25.6 | 3.9 / 0.3 / 0.1 | 85.0 / 82.3 | 3.9 / 1.1 | 1243 / 396 | 460, 0, 0, 0 | PASSED:1 / same | 7 |  |
| rules_go-basic_gazelle | identical | unchanged | 25.2 / 20.4 | 4.0 / 0.3 / 0.2 | 30.7 / 27.6 | 4.3 / 0.9 | 1250 / 376 | 117, 0, 0, 0 | PASSED:1 / same | 5 |  |
| rules_js-e2e-bzlmod | identical | unchanged | 17.8 / 11.2 | 3.8 / 0.3 / 0.2 | 9.0 / 7.6 | 4.3 / 1.5 | 1209 / 485 | 14220, 0, 0, 0 | PASSED:9 / same | 237 |  |
| rules_lint-shell | identical | unchanged | 25.8 / 22.4 | 3.8 / 0.3 / 0.2 | 24.9 / 21.4 | 4.2 / 0.7 | 1225 / 429 | 65, 0, 0, 0 | PASSED:8 / same | 30 |  |
| rules_oci-smoke | identical | unchanged | 16.0 / 8.3 | 3.0 / 0.2 / 0.2 | 3.4 / 0.8 | 3.6 / 1.4 | 778 / 287 | 60, 0, 0, 0 | PASSED:6 / same | 25 |  |
| rules_python-pip_parse | identical | unchanged | 33.1 / 28.2 | 3.5 / 0.3 / 0.2 | 4.5 / 1.1 | 4.6 / 2.0 | 1609 / 745 | 56, 0, 0, 0 | PASSED:2 / same | 9 |  |
| rules_rust-all_crate_deps | identical | unchanged | 64.6 / 49.4 | 3.5 / 0.2 / 0.2 | 34.6 / 31.0 | 4.2 / 1.0 | 1448 / 536 | 368, 0, 0, 0 | PASSED:3 / same | 7 |  |
| rules_rust-proto | identical | unchanged | 68.7 / 65.4 | 4.1 / 0.2 / 0.2 | 102.1 / 105.5 | 4.8 / 3.4 | 1732 / 686 | 402, 0, 0, 0 | PASSED:3 / same | 17 |  |
| tink-cc-examples | identical | unchanged | 19.1 / 12.6 | 3.6 / 0.2 / 0.1 | 169.2 / 164.8 | 4.5 / 1.9 | 1209 / 507 | 3499, 0, 0, 0 | PASSED:13 / same | 37 |  |
| bazel-gazelle | same failure | unchanged | 30.9 / 34.6 | 4.8 / 0.2 / 0.2 | 100.2 / 93.8 | 41.3† / 39.8† | 1489 / 710 | 2551, 0, 0, 0 | FAILED:2 PASSED:194 / same | 446 |  |
| bazel-skylib | same failure | unchanged | 20.2 / 16.2 | 3.5 / 0.3 / 0.2 | 85.8 / 86.6 | 4.2† / 2.3† | 1297 / 475 | 689, 0, 0, 0 | FAILED:4 PASSED:158 / same | 445 |  |
| cel-cpp | same failure | unchanged | 22.8† / 23.0† | 3.9† / 0.3† / 4.7† | 434.2† / 424.4† | 314.8† / 314.3† | 1414 / 603 | 4599, 0, 0, 0 | PASSED:244 TIMEOUT:1 / same | 726 |  |
| examples-bzlmod-03 | same failure | unchanged | 9.4† / 3.6† | 2.5† / 0.1† / 0.1† | 2.7† / 0.1† | 2.5† / 0.1† | 414 / 83 | 2, 0, 0, 0 | — | 3 |  |
| examples-configurations | same failure | unchanged | 9.1† / 4.6† | 2.1† / 0.1† / 0.2† | 2.2† / 0.2† | 2.2† / 0.2† | 570 / 101 | 0, 0, 0, 0 | — | 54 |  |
| grpc | same failure | unchanged | 42.1 / 41.4 | 5.2 / 0.4 / 0.2 | 590.7 / 593.5 | — / — | 1595 / 1070 | 9360, 0, 0, 0 | — | 11419 |  |
| re2 | same failure | unchanged | 12.4† / 8.4† | 3.6† / 0.3† / 1.1† | 26.9† / 26.4† | 322.8† / 332.6† | 1021 / 280 | 1085, 0, 0, 0 | PASSED:21 / same | 34 |  |
| riegeli | same failure | unchanged | 30.0† / 17.4† | 3.7† / 0.2† / 2.6† | 135.1† / 129.1† | 10.4† / 10.3† | 1379 / 659 | 2800, 0, 0, 0 | PASSED:2 / same | 264 |  |
| rules_cc | same failure | unchanged | 17.6† / 16.6† | 5.3† / 0.8† / 4.9† | 88.0† / 92.0† | 7.2† / 8.4† | 2227 / 1480 | 1984, 0, 0, 0 | FAILED:1 PASSED:453 SKIPPED:2 / same | 2456 |  |
| bazel-remote | cosmetic only | unchanged | 27.6† / 26.7† | 5.1† / 0.4† / 2.7† | 39.9† / 37.4† | 9.2† / 7.6† | 1490 / 750 | 973, 0, 0, 1 | PASSED:13 / same | 73 | C7 |
| capnproto | cosmetic only | unchanged | 17.8 / 10.3 | 3.2 / 0.2 / 0.1 | 39.1† / 34.4† | 14.2† / 12.0† | 1022 / 355 | 1270, 132, 0, 0 | FAILED TO BUILD:5 SKIPPED:14 / same | 185 | C5 |
| examples-frontend | cosmetic only | unchanged (B98: the slow download failures) | 88.0† / 119.9† | 60.7† / 110.7† / 97.1† | 60.6† / 133.1† | 61.0† / 105.6† | 1789 / 1472 | 215801, 12, 2, 14 | PASSED:14 / same | 8701 | C3, C4, C7; B98 (timing) |
| examples-java-maven | cosmetic only | unchanged | 29.0 / 26.7 | 3.7 / 0.2 / 0.2 | 9.1 / 6.1 | 7.8 / 3.0 | 1167 / 426 | 133, 2, 0, 0 | PASSED:2 / same | 11 | C2 |
| examples-java-tutorial | cosmetic only | unchanged | 17.5† / 13.8† | 3.4† / 0.2† / 0.8† | 6.4† / 4.1† | 3.7† / 1.0† | 864 / 281 | 11, 2, 0, 0 | — | 2 | C2 |
| examples-rust-deps-cargo | cosmetic only | unchanged | 39.0 / 27.5 | 3.4 / 0.2 / 0.2 | 27.6 / 24.4 | 3.7† / 0.7† | 1057 / 350 | 103, 0, 0, 1 | — | 3 | C4 |
| junit5-starter | cosmetic only | unchanged | 23.6 / 16.4 | 3.8 / 0.2 / 0.2 | 8.5 / 5.4 | 4.4 / 1.6 | 1255 / 438 | 100, 28, 0, 0 | PASSED:1 / same | 5 | C2 |
| protobuf | cosmetic only | better: B34 gone (workspace outside `/tmp`): the 2 `*_mvn-lib-resources.jar` match | 41.9† / 43.6† | 7.0† / 0.7† / 12.2† | 515.9† / 541.0† | — / — | 2449 / 2433 | 19843, 21244, 0, 18 | — | 3411 | C2, C5, C7 |
| rules_foreign_cc-examples | cosmetic only | unchanged | 17.7 / 12.7 | 4.4 / 0.2 / 0.2 | 23.6 / 20.1 | 5.1 / 1.7 | 1352 / 627 | 345, 0, 0, 34 | PASSED:23 / same | 123 | C4 |
| rules_java | cosmetic only | unchanged | 25.3 / 27.2 | 4.8 / 0.4 / 0.2 | 9.0 / 4.8 | 7.7 / 8.2 | 1643 / 1455 | 1021, 14, 0, 0 | PASSED:321 / same | 1278 | C2 |
| rules_kotlin | cosmetic only | unchanged (C8 moved to `ksp_mixed_resources_multiple_plugins`) | 29.4 / 33.8 | 5.0 / 0.5 / 0.2 | 60.1 / 56.2 | 647.5 / 670.4 | 2349 / 1235 | 2235, 1116, 0, 6 | PASSED:268 / same | 1319 | C2, C7, C8 |
| rules_lint-python | cosmetic only | unchanged; cold 46.5 → 29.2 s | 36.0 / 29.2 | 3.8 / 0.3 / 0.2 | 25.3† / 22.3† | 5.0† / 2.2† | 1525 / 643 | 311, 1, 0, 2 | FAILED:2 FAILED TO BUILD:1 PASSED:41 / same | 138 | C4, C5 |
| rules_nodejs-smoke | cosmetic only | unchanged | 14.9 / 9.9 | 3.9 / 0.5 / 0.2 | 4.1 / 1.7 | 3.8 / 0.7 | 1342 / 602 | 54, 0, 0, 1 | PASSED:10 / same | 34 | C4 |
| rules_pkg | cosmetic only | better: B34 gone (workspace outside `/tmp`): `pkg_tar_test` passes, the 2 tars match | 17.4 / 16.1 | 3.6 / 0.3 / 0.2 | 94.3† / 90.7† | 6.3† / 8.1† | 1316 / 548 | 955, 1, 0, 2 | FAILED:1 PASSED:104 SKIPPED:19 / same | 597 | C5, C7 |
| rules_py | cosmetic only | better: B34 gone (workspace outside `/tmp`); the 4 C7 wheels left | 36.2 / 54.2 | 7.8 / 1.4 / 0.3 | 197.5 / 226.0 | 16.7† / 24.3† | 3223 / 3962 | 4004, 0, 0, 4 | FAILED:2 PASSED:413 / same | 7996 | C7 |
| rules_rust-sys | cosmetic only | unchanged | 23.0 / 19.5 | 9.5 / 0.3 / 6.9 | 38.2 / 33.4 | 9.8 / 7.3 | 1300 / 392 | 815, 0, 0, 10 | PASSED:1 / same | 11 | C4 |
| rules_scala-scala3 | cosmetic only | unchanged | 18.6 / 12.5 | 3.8 / 0.3 / 0.1 | 12.4† / 11.1† | 5.1† / 2.4† | 1063 / 353 | 10, 2, 0, 0 | — | 2 | C5 |
| rules_ts-examples | cosmetic only | unchanged | 17.9 / 14.2 | 4.1 / 0.5 / 2.5 | 102.4 / 99.1 | 5.6 / 2.9 | 1297 / 528 | 54123, 0, 0, 2 | PASSED:188 / same | 2321 | C7 |
| rules_zig | cosmetic only | unchanged | 31.5 / 33.2 | 13.7 / 0.5 / 11.4 | 38.4 / 36.2 | 14.7 / 14.0 | 1888 / 1090 | 1292, 0, 0, 28 | PASSED:211 SKIPPED:4 / same | 610 | C6 |
| with_cfg-examples | cosmetic only | unchanged | 30.2 / 22.4 | 4.8 / 0.3 / 0.1 | 9.9 / 7.7 | 4.8 / 1.4 | 1504 / 878 | 213, 31, 0, 0 | PASSED:20 / same | 194 | C2 |
| yalantinglibs | cosmetic only | unchanged | 12.1 / 6.3 | 3.1 / 0.2 / 0.1 | 88.7† / 66.9† | 56.3† / 53.0† | 761 / 238 | 128, 4, 0, 0 | FAILED TO BUILD:1 PASSED:2 SKIPPED:2 / same | 16 | C5 |
| aspect-bazel-examples | differing | unchanged; 20 qwik bundle names + `q-manifest.json` differ (C10, genuine nondeterminism) | 132.1 / 93.2 | 6.6 / 0.8 / 0.3 | 149.6 / 157.8 | 23.0† / 37.1† | 2101 / 1924 | 157168, 1918, 20, 1188 | FAILED:2 PASSED:32 / FAILED:1 PASSED:33 | 6834 | C2, C4, C7, C9, C10 |
| flatbuffers | differing | unchanged | 18.2† / 6.9† | 2.8† / 0.2† / 0.4† | 2.8† / 0.4† | 2.8† / 0.4† | 816 / 211 | 0, 0, 0, 0 | — | 91 | B82 |
| rules_jvm_external-simple | differing | unchanged | 58.4† / 28.7† | 4.3† / 0.3† / 1.9† | 4.5† / 2.5† | 4.3† / 1.6† | 1547 / 530 | 0, 0, 0, 0 | — | 2 | B47 |
| rules_python-bzlmod | differing | unchanged | 41.0 / 30.3 | 4.7 / 0.4 / 0.2 | 43.9 / 38.4 | 6.7 / 7.3 | 1930 / 2577 | 319, 0, 0, 2 | PASSED:31 / same | 176 | B34 (repository modes and links: by design) |

Notes:

- **aspect-bazel-examples (C10):** the corpus run's 157,168 / 1,918 / 20 /
  1,188 against parity-b96's 157,188 / 1,898 / 0 / 1,187 are 20
  `qwik/app/dist` bundles named differently on the two tools and their
  `q-manifest.json`. A repro on fresh states (workspace copies below both
  `/home/coder` and `/tmp`): `build //qwik/app:vite` alone and `build
  //qwik/...` give the same 29 files on both tools (`BQq30NBv-bundle-graph.json`
  and its bundles); `build //...` gives genuine `5aSvjsju-bundle-graph.json`
  and 20 other bundle names, bazel-rs the `BQq30NBv` set, exactly the
  corpus's difference. The action key is the same in all of them (aquery;
  sandboxed, no execution requirements), and genuine's two outputs differ
  only in rollup's minified export names of the core chunk (`br as d, Ri as
  f, xi as g` against `Ri as d, xi as f, br as g`): the module-load order
  under concurrent load. bazel-rs matched genuine's whole-build set in
  parity-b96's final rerun and differed in its first, so both tools flip.
  The rest is as before: C2 `_javac` classes, C4/C7 mypy caches and
  rules_ruby's bundle, the test statuses (genuine fails the two Angular
  tests, its environment; bazel-rs fails `test_container`, C9, after 26.9 s
  against genuine's 4.4 s pass, most of the `test` phase's 37.1 against
  23.0 s).
- **examples-frontend (B98):** both tools fail the two
  `cosmo.zip` downloads of rules_ape (the host is unreachable from here; a
  connect hangs), every command repeats them (a failed fetch is not
  cached), and bazel-rs takes about 92 s to give up on a host genuine gives
  up on in about 55 s: build 133.1 against 60.6 s, warm 97.1 against 60.7
  (`--batch`), test 105.6 against 61.0, as in corpus-rerun3. See B98 below.
- **rules_py's tests (P9):** `test` 24.3 against 16.7 s is no re-analysis
  (a derived snapshot hit, 0 targets configured) but the tests:
  `//py/tools/unpack:unpack_test` 15.6 against 4.7 s and
  `//uv/private/pep517_whl/tests:local_cxx_companion_test` 6.3 against
  1.9 s, the same in isolation (three runs each with
  `--nocache_test_results`: 15.8/15.9/15.8 against 4.5/4.6/4.5 s). The test
  starts about 40 Python processes. See P9 below.
- **openroad:** `build //:openroad` by hand at `--jobs=8`: genuine 1,300.9 s,
  bazel-rs 1,290.1 s (1.01×; CPU time of the client tree 10,329 against
  10,088 s; peak RSS 2.1 against 1.8 GB), the same 13,480 processes; all
  19,201 `bazel-bin` files identical.
- **rules_python-bzlmod:** the same 2 differences (B34's repository part:
  the zipapp and its `.pyz`, whose repository entries keep the sealed
  trees' modes by design). Its cold peak RSS is unchanged since
  corpus-rerun3 (2,577 against genuine's 1,930 MB), the one project mem3 and
  mem4 did not move.
- The C4/C5/C6/C7 rows have the same files as in corpus-rerun3 (the
  next.js build id directory renamed, C7). Every hash difference of the
  run was compared file by file with the latest per-project full hash.

### New bugs (corpus-rerun4), with minimal repros

Each repro was run with genuine 9.3.1 and the released 0.5.14, from a
clean environment (no proxy variables), workspaces below `/home/coder`;
the logs are in `/tmp/opencode/w/corpus-rerun4-scratch` on the host.

- **B98: the downloader's connect-timeout schedule** (fixed on b98-b99).
  Genuine's
  HttpConnector (HttpConnector.java:57–60, 259–295) makes 8 attempts with a
  connect timeout that starts at 1 s and doubles up to 10 s, and does not
  sleep after a connect timeout ("we're already doing exponential backoff"):
  1 + 2 + 4 + 8 + 10 + 10 + 10 + 10 = 55 s to give up on a host that never
  answers. bazel-rs (src/extension_download.rs `connect_timeout()`) uses
  the 10 s maximum for every attempt and sleeps the exponential retry delay
  between them: about 80 + 12 s. Repro: `MODULE.bazel` with
  `http_file = use_repo_rule("@bazel_tools//tools/build_defs/repo:http.bzl",
  "http_file")` and `http_file(name = "x", url =
  "https://cosmo.zip/pub/cosmos/v/4.0.2/bin/assimilate", sha256 = 64 *
  "0")` (any host whose connects hang), `build @x//file`: genuine 57.4 s,
  bazel-rs 91.7 s, both `Connect timed out`. examples-frontend pays it on
  every command.
- **B99: extracted archive entries lose their mtimes** (fixed on b98-b99:
  the repro prints `1600000000` twice now). Genuine sets each
  extracted file's mtime from its entry (CompressedTarFunction.java:152,
  ZipDecompressor.java:178, GzFunction.java:51,
  SevenZDecompressor.java:145); bazel-rs does for `.ar` members only
  (docs/AR_ARCHIVES.md), so tar and zip files carry the fetch time. Repro:
  a repository rule that `rctx.extract`s a `.tar.gz` and a `.zip` whose
  entries carry mtime 1600000000 and a genrule running `stat -L -c %Y` on
  the two files: genuine `1600000000` twice, bazel-rs the fetch time
  twice. Visible to anything that compares timestamps: CPython's
  timestamp-validated `.pyc` files shipped in an archive are stale (P9),
  `make`, `tar --newer`.
- **P9: CPython cannot cache bytecode in the sealed repository trees**
  (options analyzed in docs/PYTHON_BYTECODE.md). **Fixed on p9-pyc
  (2026-12-09), option (a2):** a published interpreter tree gets its
  `lib/python3.N` bytecode compiled in as derived manifest entries
  (outside the identity, verified, never uploaded). Repro after: 20
  startups 1.19–1.43 s (before 6.09–6.32 s; genuine 1.51 s), `-X
  importtime` of asyncio 145–217 ms; rules_py's `unpack_test` 4.6–4.7 s
  (before 15.2–15.4 s; genuine 4.5 s). The archive's three stale
  `encodings/` pycs stay (content). rules_python 2.x links `__pycache__`
  outside the tree itself (`/tmp/rules_python_pycache`) and is left
  alone.
  Genuine's repository directories are writable, so the first Python
  process of a hermetic rules_python toolchain writes `__pycache__/*.pyc`
  into the toolchain's `lib/` (109 files after one test) and later processes
  load them. bazel-rs's store trees are read-only (0555/0444, by design:
  B34's repository part), so every Python process compiles each stdlib
  module it imports from source; with B99 even the archive's own `.pyc`
  files (3 in `encodings/`) are stale. Repro: `bazel_dep(name =
  "rules_python", version = "1.9.0")`, `python.toolchain(python_version =
  "3.13", is_default = True)`, a `py_test` that starts `python -c "import
  json, email.message, http.client, asyncio"` 20 times and runs `python -X
  importtime -c "import asyncio"`: genuine 1.51 s and 158 ms, bazel-rs
  5.99 s and 1,040 ms. rules_py's `unpack_test` 15.8 against 4.5 s.

## corpus-rerun3 (0.5.7, 2026-12-02)

Full rerun of all 64 projects (both batches) on 2026-12-02, branch
corpus-rerun3: the released bazel-rs 0.5.7 (the
`x86_64-unknown-linux-musl` release archive, sha256 `9d326953…`; binary
`3bd73c70…`; main aebca5a0 plus the version bump) against genuine
`bazel-9.3.1-linux-x86_64`. Every phase of each JSON entry, one project at
a time, from one detached, resumable driver; the source checkouts of
corpus-rerun2 (every one at its pinned commit). Differences from the
corpus-rerun2 method, all for the shared host's memory budget or for
coverage:

- `--jobs=8` (corpus-rerun2: 16), a 40-minute cap per command (20), and
  OpenROAD's `build //:openroad` by hand at `--jobs=8` too;
- bazel-rs with `BAZEL_RS_MAX_MEMORY_MB=6144`, genuine with
  `--host_jvm_args=-Xmx6g` (so genuine's peak RSS is lower than in
  corpus-rerun2, and the RSS ratios are not comparable with it);
- each project under the host's heavy-run lock, started only with at least
  60 GB of memory available;
- **every** common `bazel-bin` file hashed (535,931 files, 42 GB), not an
  even sample of 200: the outputs column below counts all hash
  differences. Copies of the differing files were kept for triage.

The 1-minute load during the projects was 3–156 (10th–90th percentile
7–26), the projects' own builds included, so timings are indicative only.
`query //...` labels match on all 64 (59,464 labels).

**Summary against corpus-rerun2** (corpus-rerun2's classes from its latest
rows: rules_java differing only by C2 since parity-b83, rules_py only by
B34 since java-pathmap):

| class | corpus-rerun2 (0.5.1 + later rows) | corpus-rerun3 (0.5.7) |
|---|---|---|
| identical | 30 | 30 |
| same failure | 10 | 8 |
| cosmetic only (C1–C7) | 15 | 16 |
| differing | 8 | 9 |
| blocked | 1 | 1 |

- **Regressions: none.** No project's exit codes, `query` labels, file
  lists or test statuses got worse. Every new hash difference is either
  newly visible (corpus-rerun2 hashed 200 files per project; this run all)
  or the build's clock; each new bazel-rs difference (B92–B95) reproduces
  with the released 0.5.1 as well (scratch repros below, run with genuine
  9.3.1, 0.5.1 and 0.5.7).
- **Better:** buildtools (same failure → identical: its two failing tests
  pass on both tools now; the project's own environment). Against
  corpus-rerun2's own 0.5.1 measurements, this run also confirms what later
  branches fixed: rules_java's 321 tests pass (B67), rules_py runs every
  phase and fails identically (B33, B83–B91), protobuf's
  `//bazel/tests:test_compile_path_mapping` builds (B33), and the 268
  rules_kotlin tests match with `--local_test_jobs=4` (B53).
- **Moved by the full hashing, not by a change:** rules_cc and rules_java
  (same failure / cosmetic → differing: B94, a `.repo_mapping` of a
  coverage analysis test), rules_ts-examples (identical → cosmetic: C7,
  tsc's `--generateTrace` timings). bazel-remote's one difference, the
  stamped `BUILD_TIMESTAMP`, is now classified C7 (differing → cosmetic).
- **New bugs:** B92 (genquery `buildfiles()`), B93 (`.repo_mapping` of a
  genrule's dependents), B94 (`.repo_mapping` under coverage), B95 (Bazel
  9's Python flag aliases), B96 (number for the known `repr()` of a
  `Target.actions` action, protobuf). New cosmetic class C7 (outputs that
  embed the build's clock). Performance: P8 (rules_py saves no analysis
  snapshot; its cold analysis needs about 6 GB).

- **parity-b95 (2026-12-02):** B92–B95 fixed. The five projects they
  affected were rerun with the same harness (scripts/oss_corpus.py, all
  phases, `--jobs=8`, every common output hashed) on the branch's release
  build; their rows below are that rerun's: rules_cc differing → same
  failure (its one hash difference was B94), rules_java differing →
  cosmetic (B94; C2 left), protobuf 22 → 21 differences (B93),
  rules_kotlin 8 → 6 (B92; the KSP2 outputs left), aspect-bazel-examples
  1,194 → 1,187 (B95: `logger/cli/cli_bin`'s, `py_mypy/cli/cli`'s and the
  two `oci_python_image/hello_world` runfiles manifests match; still
  blocked by B78). Nothing else changed on bazel-rs's side (exit codes,
  query labels, file lists, test statuses; genuine failed 2 of
  aspect-bazel-examples' tests this time, 3 in corpus-rerun3: its
  environment). Counts with these rows: identical 30, same
  failure 9, cosmetic 17, differing 7, blocked 1.
- **b78-external (2026-12-03):** B78 fixed (docs/REPOSITORY_SIBLING_NAMES.md:
  the executor binds every repository a spawn stages by canonical name
  beside the published trees, where toolchains_llvm's `cc_wrapper.sh`
  looks for clang from its own resolved path). aspect-bazel-examples was
  rerun with the same harness on the branch's release build: `build` exits
  0, the 686 outputs that did not build (rules_go's standard library with
  cgo and the Go packages above it) and the 5 tests that did not build now
  match genuine (157,188 common outputs, the 1,898 only-genuine files are
  C2 `_javac` classes, 0 only-bazel-rs, the same 1,187 hash differences:
  C4/C7 mypy caches and rules_ruby's bundle); tests 33 passed, 1 failed
  (`test_container`, as before) against genuine's 32/2 (the two Angular
  tests, its environment). Blocked → differing. Counts with this row:
  identical 30, same failure 9, cosmetic 17, differing 8, blocked 0.
- **p8-snapshot (2026-12-03):** P8 fixed (portable `map_each` captures of
  structs, provider instances, sets, Labels and rules' FilesToRunProviders,
  docs/ANALYSIS_SNAPSHOT.md). rules_py rerun with the same harness on the
  branch's release build, bazel-rs only (`--phases
  nobuild_cold,nobuild_warm,query,build,test`; genuine's numbers are
  corpus-rerun3's, outputs not re-hashed): warm `build --nobuild` 29.0 →
  **0.4 s** (a hit; genuine's server 1.2 s), `test` 58.8 → **27.1 s** (a
  derived hit instead of the re-analysis; genuine 13.5 s), cold 64.7 s,
  build 240.6 s, cold peak RSS 6,070 MB; the same 2 tests fail, 413 pass.
  `BAZEL_RS_SNAPSHOT=verify` on the warm `build --nobuild`: the full
  analysis agrees with the snapshot (9,859 actions, 14 `map_each`
  functions, 10 distinct).

- **parity-b96 (2026-12-08):** B96 fixed (an action's `repr()`), and
  rules_kotlin's KSP2 outputs and aspect-bazel-examples' `test_container`
  investigated: genuine nondeterminism (C8: the KSP2 worker's class-loader
  cache in genuine's one multiplex process) and the fallback sandbox's
  network denial (C9, intended). The rerun of aspect-bazel-examples found
  B97 (a flaky `was modified during execution` of rules_oci's pulled
  layout, built in two configurations at once), fixed on the branch. The
  three projects were rerun with the same harness (all phases, `--jobs=8`,
  every common output hashed) on the branch's release build (protobuf at
  ceb3a514, before B97's fix; the other two at 8f42ecbd): protobuf 21 → 20
  hash differences (`test_compile_override_progress_message.sh` matches),
  rules_kotlin differing → cosmetic (its 7 hash differences: 3 KSP srcjars'
  entry mtimes, C7; `coffee_lib`'s adapter source and the 3 jars built from
  it, C8; genuine gave `coffee_lib` the 1.17 style this time,
  `ksp_mixed_resources_multiple_plugins` in parity-b95), aspect-bazel-examples
  unchanged (the same 157,188 / 1,898 / 0 / 1,187; its first rerun, before
  B97's fix, failed `build` on the layout, and 20 qwik bundle names
  differed with it). `test_container` passes on bazel-rs with
  `--sandbox_default_allow_network` (on the kept state). Counts with these
  rows: identical 30, same failure 9, cosmetic 18, differing 7, blocked 0.

Times are wall seconds: genuine (g) against bazel-rs (rs); † marks a
non-zero exit. Rows are grouped by class. "vs corpus-rerun2" compares
with that run's latest row (the five parity-b95 rows: with corpus-rerun3's).

| project | class | vs corpus-rerun2 | cold nobuild g / rs (s) | warm nobuild g-batch / g-server / rs (s) | build g / rs (s) | peak RSS cold g / rs (MB) | outputs (common, only g, only rs, hash diff; all hashed) | tests g / rs | query labels | open differences |
|---|---|---|---|---|---|---|---|---|---|---|
| abseil-cpp | identical | unchanged | 15.1 / 10.2 | 3.4 / 0.2 / 0.1 | 133.2 / 127.3 | 1121 / 482 | 2767, 0, 0, 0 | PASSED:252 / same | 587 |  |
| abseil-py | identical | unchanged | 11.7 / 6.4 | 3.1 / 0.2 / 0.2 | 3.2 / 0.7 | 817 / 243 | 222, 0, 0, 0 | PASSED:26 / same | 62 |  |
| bb-storage | identical | unchanged | 137.6 / 125.7 | 5.5 / 0.4 / 0.3 | 73.5 / 83.6 | 1961 / 1255 | 4521, 0, 0, 0 | PASSED:36 / same | 473 |  |
| boringssl | identical | unchanged | 13.2 / 6.9 | 3.6 / 0.2 / 0.2 | 45.4 / 47.3 | 816 / 254 | 1479, 0, 0, 0 | PASSED:5 / same | 15 |  |
| buildtools | identical | better: its 2 failing tests pass on both | 25.1 / 22.2 | 4.8 / 0.4 / 0.2 | 52.9 / 51.6 | 1766 / 906 | 566, 0, 0, 0 | PASSED:25 / same | 176 |  |
| diff.bzl | identical | unchanged | 18.8 / 14.3 | 3.5 / 0.3 / 0.2 | 11.5 / 11.4 | 1154 / 337 | 308, 0, 0, 0 | PASSED:6 / same | 233 |  |
| examples-bzlmod-01 | identical | unchanged | 12.3 / 6.6 | 3.6 / 0.2 / 0.2 | 7.6 / 4.5 | 847 / 244 | 187, 0, 0, 0 | — | 1 |  |
| examples-bzlmod-02 | identical | unchanged | 11.9 / 7.0 | 3.1 / 0.2 / 0.1 | 7.8 / 4.6 | 733 / 241 | 195, 0, 0, 0 | — | 2 |  |
| examples-bzlmod-04 | identical | unchanged | 11.1 / 4.9 | 3.1 / 0.2 / 0.2 | 3.0 / 0.2 | 777 / 234 | 1, 0, 0, 0 | — | 1 |  |
| examples-bzlmod-05 | identical | unchanged | 9.0 / 4.1 | 2.4 / 0.2 / 0.1 | 2.8 / 0.1 | 409 / 81 | 1, 0, 0, 0 | — | 1 |  |
| examples-bzlmod-06 | identical | unchanged | 9.2 / 3.8 | 2.4 / 0.1 / 0.1 | 2.6 / 0.1 | 412 / 81 | 1, 0, 0, 0 | — | 1 |  |
| examples-cpp-tutorial | identical | unchanged | 12.3 / 6.6 | 3.1 / 0.2 / 0.2 | 3.6 / 0.6 | 754 / 231 | 13, 0, 0, 0 | — | 3 |  |
| examples-rules | identical | unchanged | 13.9 / 8.2 | 3.4 / 0.3 / 0.2 | 4.0 / 1.2 | 847 / 261 | 103, 0, 0, 0 | PASSED:1 / same | 54 |  |
| examples-rust-ffi | identical | unchanged | 51.0 / 17.4 | 3.3 / 0.2 / 0.2 | 4.7 / 1.8 | 813 / 413 | 57, 0, 0, 0 | — | 4 |  |
| googletest | identical | unchanged | 17.4 / 11.2 | 3.2 / 0.2 / 0.2 | 40.0 / 44.7 | 1268 / 407 | 529, 0, 0, 0 | PASSED:44 / same | 90 |  |
| grpc-gateway | identical | unchanged | 25.2 / 26.3 | 4.3 / 0.3 / 0.3 | 36.5 / 33.5 | 1540 / 553 | 1294, 0, 0, 0 | PASSED:13 / same | 78 |  |
| highway | identical | unchanged | 12.5 / 7.5 | 3.3 / 0.2 / 0.1 | 338.7 / 328.3 | 670 / 257 | 1053, 0, 0, 0 | PASSED:138 / same | 215 |  |
| limdor-cpp | identical | unchanged | 12.9 / 6.8 | 3.1 / 0.2 / 0.2 | 3.5 / 0.7 | 825 / 248 | 18, 0, 0, 0 | PASSED:1 / same | 4 |  |
| limdor-rust | identical | unchanged | 28.2 / 20.5 | 3.4 / 0.2 / 0.2 | 5.0 / 2.0 | 902 / 483 | 91, 0, 0, 0 | PASSED:1 / same | 4 |  |
| openroad | identical | unchanged | 72.4 / 121.2 | 8.7 / 0.6 / 1.4 | 1272.7 / 1322.4 (`//:openroad`) | 2787 / 4743 | 19201, 0, 0, 0 | — | 7079 |  |
| rules-template | identical | unchanged | 27.0 / 23.0 | 3.9 / 0.3 / 0.2 | 28.3 / 24.7 | 1287 / 379 | 446, 0, 0, 0 | PASSED:2 / same | 27 |  |
| rules_buf-bzlmod | identical | unchanged | 28.4 / 24.8 | 3.8 / 0.3 / 0.2 | 86.2 / 83.6 | 1318 / 414 | 460, 0, 0, 0 | PASSED:1 / same | 7 |  |
| rules_go-basic_gazelle | identical | unchanged | 25.5 / 22.3 | 4.0 / 0.4 / 0.2 | 32.2 / 29.1 | 1226 / 417 | 117, 0, 0, 0 | PASSED:1 / same | 5 |  |
| rules_js-e2e-bzlmod | identical | unchanged | 17.9 / 11.5 | 3.9 / 0.2 / 0.2 | 9.8 / 9.3 | 1110 / 468 | 14220, 0, 0, 0 | PASSED:9 / same | 237 |  |
| rules_lint-shell | identical | unchanged | 27.5 / 22.3 | 3.6 / 0.3 / 0.1 | 24.5 / 21.4 | 1279 / 454 | 65, 0, 0, 0 | PASSED:8 / same | 30 |  |
| rules_oci-smoke | identical | unchanged | 14.8 / 9.3 | 3.0 / 0.2 / 0.2 | 3.2 / 0.7 | 802 / 287 | 60, 0, 0, 0 | PASSED:6 / same | 25 |  |
| rules_python-pip_parse | identical | unchanged | 29.8 / 30.0 | 3.9 / 0.3 / 0.2 | 4.8 / 1.4 | 1533 / 763 | 56, 0, 0, 0 | PASSED:2 / same | 9 |  |
| rules_rust-all_crate_deps | identical | unchanged | 65.9 / 54.3 | 3.8 / 0.3 / 0.2 | 34.3 / 31.6 | 1528 / 556 | 368, 0, 0, 0 | PASSED:3 / same | 7 |  |
| rules_rust-proto | identical | unchanged | 65.2 / 71.3 | 4.5 / 0.3 / 0.2 | 103.0 / 100.5 | 1527 / 793 | 402, 0, 0, 0 | PASSED:3 / same | 17 |  |
| tink-cc-examples | identical | unchanged | 16.6 / 13.7 | 3.0 / 0.2 / 0.1 | 167.3 / 166.8 | 1163 / 536 | 3499, 0, 0, 0 | PASSED:13 / same | 37 |  |
| bazel-gazelle | same failure | unchanged | 33.6 / 39.3 | 4.8 / 0.3 / 0.2 | 108.9 / 94.7 | 1508 / 740 | 2551, 0, 0, 0 | FAILED:2 PASSED:194 / same | 446 |  |
| bazel-skylib | same failure | unchanged | 22.3 / 23.7 | 3.5 / 0.3 / 0.2 | 86.5 / 88.2 | 1240 / 494 | 689, 0, 0, 0 | FAILED:4 PASSED:158 / same | 445 |  |
| cel-cpp | same failure | unchanged | 27.0† / 27.9† | 3.9† / 0.2† / 5.6† | 436.5† / 432.9† | 1446 / 742 | 4599, 0, 0, 0 | PASSED:244 TIMEOUT:1 / same | 726 |  |
| examples-bzlmod-03 | same failure | unchanged | 9.3† / 3.6† | 2.4† / 0.2† / 0.1† | 2.8† / 0.2† | 432 / 83 | 2, 0, 0, 0 | — | 3 |  |
| examples-configurations | same failure | unchanged | 10.0† / 5.3† | 2.1† / 0.1† / 0.2† | 2.3† / 0.2† | 588 / 103 | 0, 0, 0, 0 | — | 54 |  |
| grpc | same failure | unchanged | 43.5 / 46.8 | 5.8 / 0.4 / 0.2 | 597.0 / 597.6 | 1537 / 1145 | 9360, 0, 0, 0 | — | 11419 |  |
| re2 | same failure | unchanged | 11.8† / 7.7† | 3.5† / 0.3† / 1.2† | 28.6† / 25.9† | 1071 / 295 | 1085, 0, 0, 0 | PASSED:21 / same | 34 |  |
| riegeli | same failure | unchanged | 29.3† / 18.6† | 4.3† / 0.3† / 3.1† | 145.8† / 133.5† | 1412 / 684 | 2800, 0, 0, 0 | PASSED:2 / same | 264 |  |
| rules_cc | same failure | better: B94 fixed (parity-b95) | 17.7† / 17.9† | 5.5† / 0.6† / 5.7† | 91.0† / 92.9† | 1922 / 1748 | 1984, 0, 0, 0 | FAILED:1 PASSED:453 SKIPPED:2 / same | 2456 |  |
| bazel-remote | cosmetic only | reclassified: the stamp is C7 | 28.0† / 28.6† | 5.0† / 0.3† / 2.9† | 40.6† / 39.9† | 1421 / 840 | 973, 0, 0, 1 | PASSED:13 / same | 73 | C7 |
| capnproto | cosmetic only | unchanged | 17.8 / 10.5 | 3.6 / 0.2 / 0.2 | 38.6† / 34.7† | 1094 / 364 | 1270, 132, 0, 0 | FAILED TO BUILD:5 SKIPPED:14 / same | 185 | C5 |
| examples-frontend | cosmetic only | unchanged | 88.9† / 123.6† | 60.7† / 110.8† / 98.7† | 60.9† / 138.7† | 1755 / 1604 | 215801, 12, 2, 14 | PASSED:14 / same | 8701 | C3, C4, C7 |
| examples-java-maven | cosmetic only | unchanged | 35.1 / 28.3 | 3.6 / 0.2 / 0.2 | 9.1 / 6.2 | 1166 / 447 | 133, 2, 0, 0 | PASSED:2 / same | 11 | C2 |
| examples-java-tutorial | cosmetic only | unchanged | 25.5† / 17.7† | 3.5† / 0.3† / 0.8† | 6.7† / 4.5† | 829 / 277 | 11, 2, 0, 0 | — | 2 | C2 |
| examples-rust-deps-cargo | cosmetic only | unchanged | 40.2 / 29.8 | 3.4 / 0.2 / 0.1 | 27.5 / 24.8 | 964 / 366 | 103, 0, 0, 1 | — | 3 | C4 |
| junit5-starter | cosmetic only | unchanged | 22.1 / 18.8 | 3.5 / 0.3 / 0.2 | 8.4 / 5.3 | 1241 / 448 | 100, 28, 0, 0 | PASSED:1 / same | 5 | C2 |
| rules_foreign_cc-examples | cosmetic only | unchanged | 17.6 / 14.3 | 5.2 / 0.2 / 0.2 | 25.6 / 22.7 | 1336 / 722 | 345, 0, 0, 34 | PASSED:23 / same | 123 | C4 |
| rules_lint-python | cosmetic only | unchanged | 29.8 / 46.5 | 4.1 / 0.3 / 0.2 | 26.8† / 23.6† | 1486 / 681 | 311, 1, 0, 2 | FAILED:2 FAILED TO BUILD:1 PASSED:41 / same | 138 | C4, C5 |
| rules_nodejs-smoke | cosmetic only | unchanged | 15.6 / 10.0 | 3.9 / 0.5 / 0.2 | 4.1 / 2.0 | 1325 / 558 | 54, 0, 0, 1 | PASSED:10 / same | 34 | C4 |
| rules_rust-sys | cosmetic only | unchanged | 32.1 / 21.1 | 9.7 / 0.3 / 7.4 | 39.0 / 33.7 | 1306 / 401 | 815, 0, 0, 10 | PASSED:1 / same | 11 | C4 |
| rules_scala-scala3 | cosmetic only | unchanged | 25.5 / 18.4 | 3.8 / 0.2 / 0.2 | 12.6† / 11.8† | 999 / 349 | 10, 2, 0, 0 | — | 2 | C5 |
| rules_ts-examples | cosmetic only | newly visible (full hash): C7 | 18.8 / 14.7 | 4.3 / 0.4 / 2.7 | 105.1 / 99.1 | 1352 / 547 | 54123, 0, 0, 2 | PASSED:188 / same | 2321 | C7 |
| rules_zig | cosmetic only | unchanged | 41.0 / 38.6 | 14.1 / 0.5 / 11.9 | 38.5 / 37.8 | 2114 / 1314 | 1292, 0, 0, 28 | PASSED:211 SKIPPED:4 / same | 610 | C6 |
| with_cfg-examples | cosmetic only | unchanged | 31.2 / 24.5 | 4.2 / 0.5 / 0.1 | 10.1 / 6.3 | 1728 / 1078 | 213, 31, 0, 0 | PASSED:20 / same | 194 | C2 |
| yalantinglibs | cosmetic only | unchanged | 12.0 / 7.2 | 3.3 / 0.3 / 0.2 | 82.3† / 64.5† | 756 / 236 | 128, 4, 0, 0 | FAILED TO BUILD:1 PASSED:2 SKIPPED:2 / same | 16 | C5 |
| rules_java | cosmetic only | better: B94 fixed (parity-b95) | 24.8 / 26.8 | 4.7 / 0.3 / 0.2 | 8.6 / 4.9 | 1635 / 1766 | 1021, 14, 0, 0 | PASSED:321 / same | 1278 | C2 |
| rules_kotlin | cosmetic only | reclassified: the KSP2 outputs are C8 (parity-b96; this row is its rerun) | 38.0 / 41.6 | 4.9 / 0.5 / 0.2 | 61.6 / 67.7 | 2336 / 1241 | 2235, 1116, 0, 7 | PASSED:268 / same | 1319 | C2, C7, C8 |
| flatbuffers | differing | unchanged | 16.5† / 7.0† | 3.9† / 0.3† / 0.5† | 3.1† / 0.5† | 871 / 196 | 0, 0, 0, 0 | — | 91 | B82 |
| rules_jvm_external-simple | differing | unchanged | 60.8† / 34.5† | 4.2† / 0.4† / 2.0† | 4.5† / 2.0† | 1622 / 560 | 0, 0, 0, 0 | — | 2 | B47 |
| rules_pkg | differing | unchanged (b34-modes after its review, 2026-12-06; this row is its run) | 21.9 / 17.2 | 3.8 / 0.3 / 0.2 | 99.6† / 91.8† | 1284 / 577 | 955, 1, 0, 4 | FAILED:1 PASSED:104 SKIPPED:19 / FAILED:2 PASSED:103 SKIPPED:19 | 597 | B34 (sources below `/tmp`, sandboxed), C5, C7 |
| rules_py | differing | better: P8 fixed (p8-snapshot); b34-modes before its review (2026-12-05, this row's run) | 43.3 / 68.0 | 8.3 / 1.0 / 0.4 | 202.5 / 241.0 | 4014 / 6044 | 4004, 0, 0, 4 | FAILED:2 PASSED:413 / same | 7996 | B34 (sources below `/tmp`, sandboxed; see notes), C7 |
| rules_python-bzlmod | differing | b34-modes before its review (2026-12-05, this row's run): source entries matched | 45.4 / 32.9 | 4.9 / 0.5 / 0.3 | 45.5 / 38.9 | 1975 / 2580 | 319, 0, 0, 2 | PASSED:31 / same | 176 | B34 (repository modes and links: by design; sources below `/tmp`, sandboxed) |
| protobuf | differing | better: B96 fixed (parity-b96; this row is its rerun, all phases) | 44.2† / 46.3† | 7.0† / 0.9† / 13.3† | 538.3† / 560.9† | 2644 / 2435 | 19843, 21244, 0, 20 | — | 3411 | B34, C2, C5, C7 |
| aspect-bazel-examples | differing | unchanged (parity-b96 rerun with B97 fixed; `test_container` classified C9) | 147.7 / 99.9 | 6.2 / 1.0 / 0.5 | 145.0 / 161.4 | 2073 / 1942 | 157188, 1898, 0, 1187 | FAILED:2 PASSED:32 / FAILED:1 PASSED:33 | 6834 | C2, C4, C7, C9 |

Notes:

- **openroad:** phases `nobuild_cold,nobuild_warm,server,query`, then
  `build --keep_going //:openroad` by hand on the same state at
  `--jobs=8`: genuine 1,272.7 s, bazel-rs 1,322.4 s (0.96×; CPU time of
  the client tree 10,380 against 10,542 s; peak RSS 2.7 against 2.1 GB),
  the same 13,480 actions; all 19,201 `bazel-bin` files identical.
- **protobuf:** the 22 hash differences: B93 (`php/build_extension.repo_mapping`,
  fixed on parity-b95: 21 left), B96 (`bazel/tests/test_compile_override_progress_message.sh`, the
  generated analysis test that fails on bazel-rs; fixed on parity-b96: 20 left), B34 (the
  `*_mvn-lib-resources.jar` entries' modes, 0444 against 0644) and C7
  (bnd's `Bnd-LastModified` in 12 `*_bundle`/`*_mvn-*` jars,
  `php/package.xml`'s `<time>`, the sdist and PECL tarballs' mtimes).
- **rules_kotlin:** B92 (`dep_hygiene_tests_loadgraph`, 56 more lines; its
  test passes on both; fixed on parity-b95) and the KSP outputs: the srcjars differ by their
  entries' mtimes (C7), and `coffee_lib`'s Moshi adapter source (and so
  `coffee_lib-kt.jar`, `coffee_lib.jar`, the deploy jar) differs in
  KotlinPoet's style (`public override`, `: Unit` on bazel-rs). The
  KotlinKsp2 command lines are identical on genuine, 0.5.1 and 0.5.7
  (aquery), and the processor classpath holds KotlinPoet 1.13.2 and
  1.17.0; the action runs in a multiplex worker, so the generated code
  probably depends on that worker's state. parity-b96 confirmed it: genuine
  nondeterminism, classified C8 (the KSP2 worker's class-loader cache; the
  targets built together give different styles in two genuine runs).
- **aspect-bazel-examples:** B78 fixed on b78-external (its row is that
  rerun): every Go output builds and the 5 tests that did not build pass
  (corpus-rerun3's 2,584 only-genuine files were 686 such Go outputs and
  1,898 C2 `_javac` classes); the 3 only-bazel-rs image blobs of
  corpus-rerun2 are gone. Of the 1,194 hash differences, the first 500 (sorted) are mypy
  caches (C4: absolute sandbox paths; C7: `data_mtime`), rules_ruby's
  `bundle` repository (C4: its absolute repository path) and B95
  (`logger/cli/cli_bin.runfiles_manifest` lists 27 `__init__.py` files
  genuine does not create; fixed on parity-b95 with three more runfiles
  manifests: 1,187 left); the rest were not listed. Genuine fails 3 tests
  now: the two Angular tests and `//rails_api:cache_controller_test`, all
  three passing on bazel-rs (environment, not investigated); bazel-rs's
  `//oci_python_image/hello_world:test_container` fails as before: C9
  (parity-b96: testcontainers' TCP connection to its Ryuk container is
  denied by the fallback sandbox under the project's
  `--nosandbox_default_allow_network`; it passes with
  `--sandbox_default_allow_network`). In parity-b96's rerun genuine failed
  the two Angular tests; `cache_controller_test` passed on both.
- **B34 and the corpus's location.** b34-modes stages settled sources as
  links to the live file (docs/INPUT_MODES.md). Its first run (2026-12-05,
  fc63c6ac) made rules_pkg (`pkg_tar_test` passed; the `preserve_mode` and
  `preserve_mtime` tars identical; only C5/C7 left) and rules_py (the 10
  zipper wheels identical) match. Its review then kept sources below a root
  the Landlock sandbox lets spawns write (`/tmp`, TMPDIR, `/dev/shm`,
  `--sandbox_writable_path`) as read-only blobs under `sandboxed`, the
  default strategy, so a sandboxed action cannot edit the user's file
  through the link (docs/INPUT_MODES.md "Sandboxed spawns"). The corpus
  workspaces lie below `/tmp/opencode/w` on this host, so there B34 shows
  again: the rules_pkg rerun after the review (its row) fails
  `pkg_tar_test` and differs in the two tars as before. Workspaces outside
  such roots, and `standalone`/`processwrapper-sandbox` everywhere, get the
  sources' modes.
- **rules_pkg:** the hash differences are B34 (above;
  `test-tar-preserve_mode-True.tar`, `test-tar-preserve_mtime-True.tar`)
  and C7 (`stamped_tar.tar`, `stamped_zip.zip`); the only-genuine file is
  C5 (`distro/changelog.txt`, a failed action's output).
- **rules_py:** every phase as genuine's (the same 2 tests fail). Its row
  is b34-modes before the review: the 10 zipper wheels were identical and
  the 4 hash differences left `pep517_whl` builds whose entries carry the
  build time (C7; the 3 of before and
  `+self_exclusion_fixture+…_sdist/whl.whl`, the same kind). After the
  review the 10 wheels are expected to differ again on this host (B34
  above; not rerun). See P8.
- **rules_python-bzlmod:** B34's zipapp and its `.pyz`. On b34-modes
  before the review every entry from the main and local modules matched;
  the 2,063 differing entries (of 2,076) are all files of repositories (the
  Python toolchain, pip wheels): 2,053 modes (genuine's
  0644/0664/0755/0775, the repository rules' own, against the sealed
  trees' 0444/0555; a known difference by design: the repository store
  keeps its read-only protection) and 10 relative toolchain links stored as
  files (docs/INPUT_MODES.md "Repository files", "Relative symlinks in
  repository trees").
- The C4/C5/C6 rows have the same causes as in corpus-rerun2, with more
  files visible (rules_zig 28, rules_foreign_cc-examples 34,
  rules_rust-sys 10); examples-frontend's 14 are next.js's build id and
  caches (C7) and `required-server-files.json`'s absolute paths (C4).

### New bugs (corpus-rerun3), with minimal repros

Each repro was checked with genuine 9.3.1 and the released 0.5.1 and 0.5.7
(both bazel-rs versions behave the same).

- **B92: genquery `buildfiles()` keeps the BUILD files of load-only
  packages** (rules_kotlin's `dep_hygiene_tests_loadgraph`). Genuine's
  genquery output omits the BUILD file of a package that only provides a
  loaded `.bzl` (no target of the scope there); `bazel query` lists it on
  both tools. Repro: `defs/rules.bzl` with `def my_rule(name):
  native.filegroup(name = name)`, an empty `defs/BUILD.bazel`, and
  `pkg/BUILD.bazel` with `load("//defs:rules.bzl", "my_rule")`,
  `my_rule(name = "t")`, `genquery(name = "q", expression =
  "buildfiles(deps(//pkg:t))", scope = ["//pkg:t"])`; `build //pkg:q`:
  genuine writes `//defs:rules.bzl` and `//pkg:BUILD.bazel`, bazel-rs also
  `//defs:BUILD.bazel`. Fixed on parity-b95 (GenQueryPackageProvider names
  only the scope's packages' BUILD files).
- **B93: `.repo_mapping` misses `@bazel_tools` behind a genrule**
  (protobuf's `php/build_extension`, an `sh_binary` over a genrule). A
  genrule's implicit dependencies (`@bazel_tools//tools/genrule`) make
  `bazel_tools` one of its dependents' transitive repositories in genuine.
  Repro: `MODULE.bazel` with `module(name = "zlib")` (a module bazel_tools
  depends on, so `bazel_tools` sees the root module) and
  `bazel_dep(name = "rules_shell", version = "0.6.1")`; `BUILD.bazel` with
  `genrule(name = "g", outs = ["o.txt"], cmd = "touch $@")` and
  `sh_binary(name = "c", srcs = ["b.sh"], data = [":g"])`; `build //:c`:
  genuine's `c.repo_mapping` has `bazel_tools,zlib,_main`, bazel-rs's not
  (the same with `data = ["o.txt"]`). Fixed on parity-b95.
- **B94: `.repo_mapping` under `--collect_code_coverage` misses the
  coverage tools' repositories** (rules_cc's
  `test_cctoolchain_coverage_files`, rules_java's
  `test_coverage_uses_coverage_runner_for_main`: analysis tests whose
  target under test is in a coverage configuration). Repro: the MODULE of
  B93's repro, `sh_test(name = "t", srcs = ["t.sh"])`; `build
  --collect_code_coverage //:t`: genuine's `t.repo_mapping` adds
  `bazel_tools+remote_coverage_tools_extension+remote_coverage_tools`,
  `bazel_tools+xcode_configure_extension+local_config_xcode`, `rules_java+`
  and `rules_java++toolchains+*` (the coverage-only implicit dependencies of
  test rules: the `lcov_merger`, the coverage support and output
  generator); bazel-rs lists only `bazel_tools`. Fixed on parity-b95: the
  late-bound `:coverage_report_generator` and `_lcov_merger` edges are
  analyzed like genuine's (which fetches remote_coverage_tools and the Java
  toolchains, as genuine does).
- **B95: Bazel 9's hard-coded Python flag aliases are missing**
  (aspect-bazel-examples: `common --incompatible_default_to_explicit_init_py`).
  With `ctx.fragments.py` removed (the Bazel 9 default), rules_python ≥ 1.7
  reads `@rules_python//python/config_settings:incompatible_default_to_explicit_init_py`;
  genuine aliases the native options `--incompatible_default_to_explicit_init_py`,
  `--build_python_zip`, `--python_path` and
  `--experimental_python_import_all_repositories` to rules_python's
  Starlark flags when the resolved rules_python is newer than 1.6.100 and
  its MODULE.bazel defines no `flag_alias()` (SkyframeExecutor.java
  `PY_FLAG_ALIASES`, `BAZEL_PY_FLAG_ALIASES`, getFlagAliases). bazel-rs
  routes only MODULE.bazel `flag_alias()` definitions (crate::flag_alias),
  so the option has no effect and every `py_binary` gets the `__init__.py`
  files. Repro: `bazel_dep(name = "rules_python", version = "1.1.0")`
  (resolves to 1.7.0 through bazel_tools), `py_binary(name = "b", srcs =
  ["b.py"])`; `build --incompatible_default_to_explicit_init_py //:b`:
  bazel-rs's runfiles manifest equals genuine's *without* the option (15
  more `__init__.py` entries). Fixed on parity-b95 (docs/MODULE_FLAG_ALIAS.md).
- **B96: `repr()` of a `Target.actions` action** is `action 'MNEMONIC'`
  where genuine prints the action's progress message (protobuf's
  `//bazel/tests:test_compile_override_progress_message` fails on bazel-rs;
  known since the path-mapping run, numbered now). Fixed on parity-b96 (AbstractAction.prettyPrint with
  describe(): the progress message, placeholders replaced, ` [for tool]`
  in an exec configuration; tests/fixtures/action_repr).

## Results

The corpus-rerun2 run (superseded by corpus-rerun3 above; kept for its
notes and the history of each row). Full rerun of all 64 projects on
2026-11-25 (branch corpus-rerun2): the
released bazel-rs 0.5.1 (the `x86_64-unknown-linux-musl` release archive,
sha256 `6811df0d…`; binary `672b2c1a…`), against genuine
`bazel-9.3.1-linux-x86_64`. Every project ran every phase of its JSON entry
(OpenROAD: `nobuild_cold,nobuild_warm,server,query`, then `build //:openroad`
by hand on the same state; rules_kotlin's `test` with `--local_test_jobs=4`
on both tools and a 60-minute cap, as the corpus-rerun recommendation
proposed for B53), with no workaround edits for bazel-rs bugs. One project
ran at a time, after the 1-minute load average fell below 20 (at most 60
minutes of waiting; no project needed more than 20). The "load" column of
the performance table is the 1-minute load sampled every 20 s during the
project, the project's own builds included (64 CPUs, shared with other
workers' runs; 8–164 over the run, 10th–90th percentile 14–50). The tables and notes of
both batches are from this run only; earlier runs' tables and notes are in
this file's git history (before this commit).

Times are wall seconds: genuine (g) against bazel-rs (rs); † marks a
non-zero exit. The "warm nobuild" column gives genuine `--batch` / warm
genuine server / bazel-rs. Peak RSS is the tool process during the cold run.
The outputs column counts `bazel-bin` files: common, only genuine, only
bazel-rs, and hash differences in the sample (C1's params files are not
counted). Rows are grouped: identical, the same failure, cosmetic
differences only (C1–C6), differing, blocked. `query //...` labels match on
all 64 projects (59,464 labels; rules_py's query answers too).

| project | verdict | cold nobuild g / rs (s) | warm nobuild g-batch / g-server / rs (s) | build g / rs (s) | peak RSS cold g / rs (MB) | outputs (common, only g, only rs, hash diff) | tests g / rs | open differences |
|---|---|---|---|---|---|---|---|---|
| abseil-cpp | **OK** | 14.4 / 10.3 (cold-p7: 14.8 / 11.0; orc-cold: 11.1) | 3.8 / 0.2 / 0.2 | 74.5 / 72.5 | 1089 / 481 | 2767, 0, 0, 0 | PASSED:252 / same |  |
| diff.bzl | **OK** | 21.5 / 15.4 | 3.4 / 0.3 / 0.2 | 11.8 / 11.3 | 1181 / 340 | 308, 0, 0, 0 | PASSED:6 / same |  |
| examples-bzlmod-01 | **OK** | 11.9 / 6.6 | 3.1 / 0.1 / 0.1 | 5.8 / 2.6 | 627 / 239 | 187, 0, 0, 0 | — |  |
| examples-bzlmod-05 | **OK** | 8.3 / 3.1 | 2.5 / 0.1 / 0.1 | 2.6 / 0.1 | 321 / 79 | 1, 0, 0, 0 | — |  |
| examples-cpp-tutorial | **OK** | 11.3 / 6.1 | 2.6 / 0.1 / 0.1 | 2.8 / 0.6 | 712 / 232 | 13, 0, 0, 0 | — |  |
| examples-rules | **OK** | 12.5 / 8.5 | 3.2 / 0.2 / 0.1 | 3.9 / 1.1 | 903 / 265 | 103, 0, 0, 0 | PASSED:1 / same |  |
| examples-rust-ffi | **OK** | 57.8 / 16.7 | 2.9 / 0.2 / 0.2 | 4.5 / 2.0 | 816 / 402 | 57, 0, 0, 0 | — |  |
| googletest | **OK** | 17.9 / 11.9 | 3.2 / 0.2 / 0.2 | 32.2 / 30.9 | 1149 / 400 | 529, 0, 0, 0 | PASSED:44 / same |  |
| highway | **OK** | 11.6 / 6.8 | 3.2 / 0.2 / 0.2 | 181.4 / 178.3 | 605 / 257 | 1053, 0, 0, 0 | PASSED:138 / same |  |
| limdor-cpp | **OK** | 11.0 / 6.3 | 2.6 / 0.1 / 0.2 | 3.2 / 0.6 | 722 / 250 | 18, 0, 0, 0 | PASSED:1 / same |  |
| limdor-rust | **OK** | 27.9 / 20.0 | 3.1 / 0.2 / 0.2 | 4.9 / 1.8 | 910 / 479 | 91, 0, 0, 0 | PASSED:1 / same |  |
| openroad | **OK**¹ | 75.9 / 106.0 (cold-p7: 74.6 / 104.6; orc-cold: 76.3 / 98.8, pre-filled 28.9–30.8 / 50.4–51.7) | 9.6 / 0.8 / 1.4 | `//:openroad` 674.5 / 1010.2 (openroad-cpu: 672.6 / 694.8) | 3330 / 4748 | `//:openroad` 19201, 0, 0, 0 (all hashed) | — |  |
| rules-template | **OK** | 25.7 / 21.2 | 3.8 / 0.2 / 0.2 | 29.0 / 24.5 | 1293 / 380 | 446, 0, 0, 0 | PASSED:2 / same |  |
| rules_go-basic_gazelle | **OK** | 25.2 / 42.8 | 3.9 / 0.3 / 0.2 | 32.5 / 32.7 | 1242 / 392 | 117, 0, 0, 0 | PASSED:1 / same |  |
| rules_python-pip_parse | **OK** | 30.1 / 28.9 | 3.8 / 0.4 / 0.2 | 6.0 / 1.2 | 1632 / 757 | 56, 0, 0, 0 | PASSED:2 / same |  |
| tink-cc-examples | **OK** | 16.7 / 15.1 | 3.8 / 0.2 / 0.2 | 99.6 / 85.7 | 1163 / 534 | 3499, 0, 0, 0 | PASSED:13 / same |  |
| bazel-gazelle | BOTH-FAIL² | 33.0 / 37.4 | 5.0 / 0.3 / 0.2 | 58.5 / 53.7 | 1662 / 745 | 2551, 0, 0, 0 | FAILED:2 PASSED:194 / same |  |
| bazel-skylib | BOTH-FAIL² | 22.1 / 16.8 | 3.7 / 0.2 / 0.2 | 47.7 / 50.8 | 1274 / 487 | 689, 0, 0, 0 | FAILED:4 PASSED:158 / same |  |
| buildtools | BOTH-FAIL² | 24.0 / 21.7 | 4.7 / 0.3 / 0.2 | 49.5 / 50.3 | 1776 / 916 | 566, 0, 0, 0 | FAILED:2 PASSED:23 / same |  |
| examples-configurations | BOTH-FAIL³ | 8.8† / 4.6† | 2.1† / 0.1† / 0.2† | 2.1† / 0.2† | 410 / 103 | 0, 0, 0, 0 | — |  |
| re2 | BOTH-FAIL⁴ | 12.1† / 7.9† | 3.3† / 0.2† / 1.2† | 16.4† / 16.8† | 1094 / 295 | 1085, 0, 0, 0 | PASSED:21 / same |  |
| riegeli | BOTH-FAIL⁵ | 31.0† / 16.1† | 4.0† / 0.3† / 3.1† | 70.9† / 68.7† | 1355 / 692 | 2800, 0, 0, 0 | PASSED:2 / same |  |
| rules_cc | BOTH-FAIL⁶ | 20.9† / 20.4† | 5.2† / 0.7† / 5.3† | 52.7† / 52.3† | 2720 / 1734 | 1984, 0, 0, 0 | FAILED:1 PASSED:453 SKIPPED:2 / same |  |
| capnproto | DIFF⁷ | 18.5 / 10.9 | 3.4 / 0.2 / 0.1 | 28.9† / 18.3† | 1145 / 360 | 1270, 132, 0, 0 | FAILED TO BUILD:5 SKIPPED:14 / same | C5 |
| examples-frontend | DIFF⁸ | 85.3† / 123.4† | 61.0† / 110.6† / 95.8† | 61.0† / 135.5† | 1536 / 1612 | 215801, 12, 2, 0 | PASSED:14 / same | C3, build id |
| examples-java-maven | DIFF | 31.3 / 32.0 | 3.1 / 0.1 / 0.2 | 8.0 / 6.5 | 1206 / 443 | 133, 2, 0, 0 | PASSED:2 / same | C2 |
| examples-java-tutorial | DIFF⁹ | 21.5† / 15.0† | 3.2† / 0.2† / 1.0† | 6.4† / 4.3† | 691 / 285 | 11, 2, 0, 0 | — | C2 |
| examples-rust-deps-cargo | DIFF¹⁰ | 40.0 / 28.8 | 3.3 / 0.3 / 0.2 | 27.3 / 25.8 | 1072 / 356 | 103, 0, 0, 1 | — | C4 |
| junit5-starter | DIFF | 24.0 / 21.9 | 3.5 / 0.2 / 0.2 | 8.2 / 5.4 | 1291 / 425 | 100, 28, 0, 0 | PASSED:1 / same | C2 |
| rules_zig | DIFF¹¹ | 33.8 / 50.5 | 13.2 / 0.5 / 11.0 | 37.9 / 37.9 | 2370 / 1263 | 1292, 0, 0, 5 | PASSED:211 SKIPPED:4 / same | C6 |
| with_cfg-examples | DIFF | 32.6 / 30.4 | 4.3 / 0.4 / 0.1 | 9.4 / 6.0 | 1721 / 1076 | 213, 31, 0, 0 | PASSED:20 / same | C2 |
| yalantinglibs | DIFF⁷ | 11.3 / 6.6 | 3.2 / 0.2 / 0.2 | 67.9† / 54.2† | 641 / 236 | 128, 4, 0, 0 | FAILED TO BUILD:1 PASSED:2 SKIPPED:2 / same | C5 |
| flatbuffers | BOTH-FAIL¹² | 17.5† / 7.5† | 3.0† / 0.3† / 0.4† | 3.0† / 0.5† | 674 / 214 | 0, 0, 0, 0 | — | B82 |
| protobuf | DIFF¹³ | 43.7† / 47.5† | 9.0† / 0.7† / 14.7† | 306.3† / 325.0† | 2929 / 2805 | 19843, 21244, 0, 0 | — | C2, C5 |
| rules_jvm_external-simple | BOTH-FAIL¹⁴ | 60.6† / 25.8† | 4.5† / 0.3† / 1.4† | 4.1† / 1.5† | 1712 / 566 | 0, 0, 0, 0 | — | B47 |
| rules_kotlin | DIFF¹⁵ | 36.8 / 42.7 | 5.2 / 0.4 / 0.2 | 56.2 / 62.2 | 2368 / 1422 | 2235, 1116, 0, 1 | PASSED:268 / same | C2, KSP srcjar |
| rules_python-bzlmod | DIFF¹⁶ | 40.7 / 33.2 | 4.8 / 0.3 / 0.2 | 44.4 / 39.3 | 1961 / 2577 | 319, 0, 0, 1 | PASSED:31 / same | B34 |

Notes:

1. Phases `nobuild_cold,nobuild_warm,server,query` (`query //...` matches,
   7,079 labels; `build --nobuild //...` exits 0 on both), then `build
   --keep_going //:openroad` by hand on the same state, `--jobs=16`:
   genuine 674.5 s (load 10–30), bazel-rs 1,010.2 s (load 12–76, median
   28), the same 13,480 actions (5,838 internal, 7,642 sandboxed
   spawns), critical path 54.5 s against 62.1 s, CPU time of the client
   tree 10,828 s against 14,464 s, peak RSS 2.9 GB against 2.2 GB. All
   19,201 `bazel-out/k8-opt/bin` files match byte for byte (all hashed;
   none only on one side, C1's params files aside).
2. The project's own failing tests (and the `query //...` exit 3 of its
   `--keep_going` loading errors) are identical on both tools.
3. Both tools abort on genuine's `error loading project files: Every .bzl
   file must have a corresponding package` (B24).
4. Both fail the project's `//app` package; every test status, label and
   output matches.
5. Both fail the same way in loading (`sh_binary` undefined in `//python`,
   `@local_config_tf` not visible); the outputs and tests match.
6. Both tools fail the same `//...` analyses (`//cc/private:srcs` and the
   integration tests needing a local `bazel`) and the same test
   (`//tests/system_library:system_library_test`); all 456 test statuses
   and all 1,984 `bazel-bin` files match.
7. The compile errors (gcc 13) are identical (capnproto: "Build succeeded
   for only 40 of 171 top-level targets", 1,177 processes on both); the
   only-genuine files are the failed compiles' `.d` files (C5).
8. `cosmo.zip` (the `ape` toolchain) times out from this host on both
   tools, so every command fails and the timings include connection
   timeouts. Only C3 (10 files) and next.js's random build id (2 files
   each side) differ.
9. Both fail loading on `//:greeter`; only C2 differs.
10. The hash difference is `_bs.out_dir/anyhow.d`, whose dep-info lines
    hold each tool's absolute sandbox path (C4).
11. Every phase exits 0 on both tools, `query //...` matches (610 labels),
    all 1,292 `bazel-bin` files are common and the 215 test statuses match.
    The 5 sampled hash differences are Zig compiler outputs that differ
    only in their `__anon_<n>` symbol numbers (C6).
12. Both fail: the old rules_go's removed `CcInfo`, aspect_bazel_lib 1.x's
    `@local_config_platform` (genuine 9.3.1 reports the same error, so B12
    is not a bazel-rs difference) and the `incompatible_use_toolchain_transition`
    of its toolchain repositories. `ts/BUILD.bazel` loads `@aspect_rules_ts`
    (failing) and then `@flatbuffers_npm`: genuine evaluates both loads and
    also reports that repository's fetch failure (rules_js
    `verify_node_modules_ignored`); bazel-rs stops at the first failing load
    and never fetches it (B82). Exit codes and labels match.
13. `//ruby/...` and `//csharp/...` excluded (genuine needs a system
    `ruby`), no `test` phase. `query` matches (3,411 labels). Both fail the
    same compiles (gcc 13) and the rules_ruby fetch. Row from the
    path-mapping run (2026-11-25, B33 fixed): `//bazel/tests:test_compile_path_mapping`
    analyzes and builds (13,945 processes on both; by hand its test
    passes, and 76 of `//bazel/tests:all`'s 77 do — the other,
    `test_compile_override_progress_message`, also fails on main: `repr()`
    of a `Target.actions` action is `action 'MNEMONIC'` instead of its
    progress message). Of the 21,244 only-genuine files, 21,243 are C2
    `_javac` class files. Its warm run re-analyses (14.7 s): a command
    whose analysis failed saves no snapshot.
14. Genuine fails too (no Android SDK); bazel-rs adds B47's transition
    error.
15. `build //...` succeeds on both; the only-genuine files are C2's
    `_javac` classes, the hash difference a KSP-generated srcjar (not
    investigated). `test //...` with `--local_test_jobs=4` (both tools)
    finishes on both: 736.5 s against 738.8 s, all 268 tests PASSED on both
    (B53 resolved). The tests print their logs (`--test_output=all` in the
    project's rc) and the nested Bazel integration tests' logs hold the
    nested runs' own test summaries; the harness counted those as tests
    (280 against 281, because genuine skips printing two 1.7 MB logs over
    `--experimental_ui_max_stdouterr_bytes`, while bazel-rs's run of the
    same test wrote 0.6 MB: the nested Bazel's progress output depends on
    timing). oss_corpus.py now skips printed test logs, nested ones
    included; the row is re-parsed from the kept logs.
16. `external/other_module+/other_module/pkg/bin_zipapp.zip` differs: the
    zipper stores the inputs' file modes and symlinks (B34).

**Summary (first batch).** 37 projects, no workaround edits for bazel-rs
bugs:

- **16 identical** (same exit codes, `query //...` labels, `bazel-bin`
  file lists, sampled SHA-256s and test results): abseil-cpp, diff.bzl,
  examples-bzlmod-01, examples-bzlmod-05, examples-cpp-tutorial,
  examples-rules, examples-rust-ffi, googletest, highway, limdor-cpp,
  limdor-rust, openroad (nobuild, query and the full `//:openroad`
  build: 19,201 identical files), rules-template, rules_go-basic_gazelle,
  rules_python-pip_parse, tink-cc-examples.
- **7 fail identically** (the project's own failures): bazel-gazelle,
  bazel-skylib, buildtools, examples-configurations, re2, riegeli, rules_cc.
- **9 differ only cosmetically**: capnproto, yalantinglibs (C5),
  examples-java-maven, examples-java-tutorial, junit5-starter,
  with_cfg-examples (C2), examples-rust-deps-cargo (C4), rules_zig (C6),
  examples-frontend (C3 and next.js's random build id).
- **5 differ**: protobuf (B33's analysis test, fixed by path-mapping; the
  rest is C2/C5), rules_python-bzlmod
  (B34, one zipapp), rules_kotlin (a KSP srcjar's hash, not investigated;
  its 268 tests now match), and, where genuine fails too, flatbuffers (B82,
  a missing second load error) and rules_jvm_external-simple (B47).

## Second batch (corpus-expand, 2026-11-24)

27 more projects, chosen to cover what the first 37 do not: rules_rust's
crate_universe, prost and `-sys` crates, rules_js / rules_ts /
rules_nodejs, rules_oci, rules_pkg, Go monorepos with protobuf and gRPC
(grpc-gateway, bb-storage, bazel-remote), rules_java's own tests,
rules_scala, rules_foreign_cc, rules_buf, aspect's rules_lint (shellcheck,
ruff/flake8/pylint aspects), rules_py, abseil-py, boringssl, cel-cpp, gRPC
C++ and four more bazelbuild/examples bzlmod lessons. Each is pinned in
`scripts/oss_corpus_repos.json` (the 27 entries after rules_python-pip_parse).

First run: branch corpus-expand, main 46ef3df1 = bazel-rs 0.4.37, non-LTO release
build (sha256 `82e5df11…`), against genuine `bazel-9.3.1-linux-x86_64`; every
phase of each JSON entry, caps as configured (20 minutes per command), one
project at a time after the 1-minute load fell below 20; the load during
the projects was 3–48 (mostly 10–35), so timings are indicative only. No
workaround edits for bazel-rs bugs.

| project | lang | source | commit |
|---|---|---|---|
| examples-bzlmod-02 | C++ | bazelbuild/examples `bzlmod/02-override_bazel_module` | c511c5d86591 |
| examples-bzlmod-03 | Starlark | bazelbuild/examples `bzlmod/03-introduce_dependencies_with_module_extension` | c511c5d86591 |
| examples-bzlmod-04 | Starlark | bazelbuild/examples `bzlmod/04-local_config_and_register_toolchains` | c511c5d86591 |
| examples-bzlmod-06 | C++ | bazelbuild/examples `bzlmod/06-specify_dev_dependency` | c511c5d86591 |
| rules_nodejs-smoke | JS | bazel-contrib/rules_nodejs `e2e/smoke` | 9b8ad51939aa |
| rules_oci-smoke | OCI | bazel-contrib/rules_oci `e2e/smoke` | b08db23806ae |
| rules_js-e2e-bzlmod | JS | aspect-build/rules_js `e2e/bzlmod` | f5f3e319f89b |
| rules_ts-examples | TS/proto | aspect-build/rules_ts `examples` | b179426d1b02 |
| rules_pkg | Starlark/Python | bazelbuild/rules_pkg | beb7bfc6395e |
| abseil-py | Python | abseil/abseil-py | 8064bfdfcb95 |
| rules_scala-scala3 | Scala | bazel-contrib/rules_scala `examples/scala3` | ab0b9b2c27ce |
| rules_rust-sys | Rust/C | bazelbuild/rules_rust `examples/sys` | 024c0011a4e7 |
| rules_rust-all_crate_deps | Rust | bazelbuild/rules_rust `examples/all_crate_deps` | 024c0011a4e7 |
| rules_rust-proto | Rust/proto | bazelbuild/rules_rust `examples/proto` | 024c0011a4e7 |
| rules_buf-bzlmod | proto/buf | bufbuild/rules_buf `examples/bzlmod` | 5d60eb4d0e45 |
| rules_lint-shell | Shell/lint | aspect-build/rules_lint `examples/shell` | fd5a4ffe9da3 |
| rules_lint-python | Python/lint | aspect-build/rules_lint `examples/python` | fd5a4ffe9da3 |
| rules_java | Java | bazelbuild/rules_java | 05bcb80779bf |
| rules_py | Python | aspect-build/rules_py | 0de7e5a9db17 |
| grpc-gateway | Go/proto | grpc-ecosystem/grpc-gateway | 5fdbf226b6b2 |
| bazel-remote | Go | buchgr/bazel-remote | 25245ce44a4d |
| boringssl | C/C++ | google/boringssl | 19fbfa833ec4 |
| rules_foreign_cc-examples | C/CMake/Make | bazel-contrib/rules_foreign_cc `examples` (14 example packages) | aa554e6002e6 |
| bb-storage | Go/proto | buildbarn/bb-storage | dc369a90a31b |
| cel-cpp | C++/proto | google/cel-cpp (minus `//conformance/...`) | 2ea8ea6d0e0b |
| aspect-bazel-examples | JS/TS/Go/Python/OCI | aspect-build/bazel-examples | fff3b47a4349 |
| grpc | C++/proto | grpc/grpc `//:all` (no `test` phase) | dda2275e7644 |

Edits (both tools, recorded in the JSON `description`s): rules_scala-scala3
deletes its `MODULE.bazel.lock` (a lockfile version genuine 9.3.1 rejects)
and runs with `--lockfile_mode=update`; grpc builds `//:all` only and adds
`--repo_env=CC=gcc` (its rc sets `--client_env=CC=clang`, and the host has no
clang); cel-cpp leaves out `//conformance/...`; rules_foreign_cc-examples
builds the 14 example packages that need no `third_party` build.

Screened out (genuine 9.3.1 fails, or the host lacks a toolchain):

- grpc `//...`: `objc_library` removed; the rbe toolchain configs'
  `rule(provides = [None])` (5,684 errors). `//:all` analyses.
- google/fuzztest: `aspect_rules_esbuild` fails to initialize (401 errors).
- google/benchmark: `@googletest//:gtest` "not declared" in its test packages (35 errors).
- uber/hermetic_cc_toolchain: the old rules_go's `CcInfo`; with rules_go 0.63
  its tests still use the removed native `cc_binary` and
  `@local_config_platform`.
- bazel-contrib/rules_jvm (contrib_rules_jvm) and aignas/rules_shellcheck:
  the old rules_go's `CcInfo`; contrib_rules_jvm with rules_go 0.63 still
  fails (rules_android in its maven repositories; gazelle needs Go ≥ 1.24.12).
- bazelbuild/rules_swift (Linux): no Swift toolchain on the host.
- envoy: a cold build does not fit the 20-minute cap.

### Results (second batch)

From the corpus-rerun2 run (the released 0.5.1; method and columns as in
the first table; † a non-zero exit, "—" for bazel-rs's RSS where it exited
at startup). `query //...` labels match on all 27 (rules_py and grpc
included: grpc's 11,419 labels, B66 fixed).

| project | verdict | cold nobuild g / rs (s) | warm nobuild g-batch / g-server / rs (s) | build g / rs (s) | peak RSS cold g / rs (MB) | outputs (common, only g, only rs, hash diff) | tests g / rs | open differences |
|---|---|---|---|---|---|---|---|---|
| abseil-py | **OK** | 11.6 / 6.5 | 3.1 / 0.2 / 0.2 | 3.2 / 0.6 | 690 / 238 | 222, 0, 0, 0 | PASSED:26 / same |  |
| bb-storage | **OK** | 149.8 / 135.5 | 5.3 / 0.5 / 0.2 | 58.7 / 66.7 | 2050 / 1260 | 4521, 0, 0, 0 | PASSED:36 / same |  |
| boringssl | **OK** | 12.8 / 6.9 | 3.0 / 0.1 / 0.2 | 27.0 / 28.0 | 643 / 250 | 1479, 0, 0, 0 | PASSED:5 / same |  |
| examples-bzlmod-02 | **OK** | 11.6 / 7.0 | 3.1 / 0.2 / 0.2 | 5.6 / 2.7 | 846 / 249 | 195, 0, 0, 0 | — |  |
| examples-bzlmod-04 | **OK** | 9.8 / 5.1 | 2.9 / 0.2 / 0.2 | 2.7 / 0.2 | 782 / 234 | 1, 0, 0, 0 | — |  |
| examples-bzlmod-06 | **OK** | 8.2 / 3.7 | 2.2 / 0.2 / 0.1 | 2.6 / 0.1 | 319 / 80 | 1, 0, 0, 0 | — |  |
| grpc-gateway | **OK** | 42.5 / 56.3 | 5.3 / 0.2 / 0.2 | 36.8 / 42.8 | 1525 / 545 | 1294, 0, 0, 0 | PASSED:13 / same |  |
| rules_buf-bzlmod | **OK** | 26.9 / 24.1 | 3.2 / 0.2 / 0.1 | 48.9 / 46.9 | 1389 / 414 | 460, 0, 0, 0 | PASSED:1 / same |  |
| rules_js-e2e-bzlmod | **OK** | 17.2 / 11.5 | 3.2 / 0.2 / 0.2 | 8.8 / 6.8 | 1221 / 477 | 14220, 0, 0, 0 | PASSED:9 / same |  |
| rules_lint-shell | **OK** | 26.4 / 27.4 | 3.8 / 0.3 / 0.2 | 26.3 / 22.7 | 1232 / 449 | 65, 0, 0, 0 | PASSED:8 / same |  |
| rules_oci-smoke | **OK** | 16.3 / 8.6 | 2.8 / 0.2 / 0.1 | 3.2 / 0.6 | 794 / 281 | 60, 0, 0, 0 | PASSED:6 / same |  |
| rules_rust-all_crate_deps | **OK** | 70.0 / 53.2 | 3.4 / 0.3 / 0.2 | 33.3 / 32.8 | 1841 / 553 | 368, 0, 0, 0 | PASSED:3 / same |  |
| rules_rust-proto | **OK** | 70.4 / 71.2 | 4.0 / 0.2 / 0.2 | 59.6 / 57.9 | 1658 / 694 | 402, 0, 0, 0 | PASSED:3 / same |  |
| rules_ts-examples | **OK** | 18.3 / 14.4 | 4.1 / 0.2 / 2.7 | 56.9 / 53.6 | 1349 / 550 | 54123, 0, 0, 0 | PASSED:188 / same |  |
| cel-cpp | BOTH-FAIL¹ | 25.6† / 24.9† | 3.8† / 0.3† / 5.5† | 230.6† / 247.1† | 1472 / 743 | 4599, 0, 0, 0 | PASSED:244 TIMEOUT:1 / same |  |
| examples-bzlmod-03 | BOTH-FAIL² | 8.9† / 3.7† | 2.4† / 0.2† / 0.1† | 2.7† / 0.1† | 337 / 84 | 2, 0, 0, 0 | — |  |
| grpc | BOTH-FAIL³ | 42.3 / 47.5 | 5.2 / 0.3 / 0.2 | 307.1 / 318.0 | 1767 / 1143 | 9360, 0, 0, 0 | — |  |
| rules_foreign_cc-examples | DIFF⁴ | 18.7 / 13.2 | 4.5 / 0.3 / 0.2 | 19.9 / 20.2 | 1430 / 717 | 345, 0, 0, 17 | PASSED:23 / same | C4 |
| rules_lint-python | DIFF⁵ | 28.4 / 51.7 (cold-p7: 32.2 / 33.9; orc-cold pre-filled rs 21.3–21.4) | 4.2 / 0.3 / 0.2 | 25.9† / 24.0† | 1612 / 782 | 311, 1, 0, 1 | FAILED:2 FAILED TO BUILD:1 PASSED:41 / same | C4, C5 |
| rules_nodejs-smoke | DIFF⁶ | 14.5 / 9.9 | 3.3 / 0.4 / 0.2 | 3.4 / 1.8 | 1350 / 585 | 54, 0, 0, 1 | PASSED:10 / same | C4 |
| rules_rust-sys | DIFF⁶ | 25.3 / 21.5 | 9.2 / 0.3 / 6.6 | 35.5 / 35.4 | 1370 / 399 | 815, 0, 0, 3 | PASSED:1 / same | C4 |
| rules_scala-scala3 | DIFF⁷ | 19.1 / 13.9 | 3.6 / 0.2 / 0.2 | 12.5† / 11.5† | 804 / 348 | 10, 2, 0, 0 | — | C5 |
| bazel-remote | DIFF⁸ | 29.0† / 27.8† | 4.5† / 0.3† / 2.8† | 40.2† / 38.1† | 1547 / 839 | 973, 0, 0, 1 | PASSED:13 / same | stamp |
| rules_pkg | DIFF⁹ | 20.3 / 17.4 | 3.6 / 0.2 / 0.2 | 60.4† / 55.7† | 1319 / 573 | 955, 1, 0, 2 | FAILED:1 PASSED:104 SKIPPED:19 / FAILED:2 PASSED:103 SKIPPED:19 | B34, stamp, C5 |
| aspect-bazel-examples | RS-FAIL¹⁰ | 149.3 / 116.6 | 6.5 / 0.8 / 0.5 | 88.0 / 136.2† | 2997 / 2060 | 156499, 2587, 3, 1 | FAILED:2 PASSED:32 / FAILED:1 FAILED TO BUILD:5 PASSED:25 | B78 |
| rules_java | DIFF¹¹ | 29.9 / 33.4 | 4.9 / 0.4 / 0.2 | 9.0 / 5.1 | 1898 / 1801 | 1021, 14, 0, 0 | PASSED:321 / same | C2 |
| rules_py | BOTH-FAIL¹² | 36.8 / 65.2 | 8.2 / 1.0 / 31.0 | 199.7 / 236.7 | 4568 / 6157 | 4004, 0, 0, 0 | FAILED:2 PASSED:413 / same | B34 |

Notes:

1. Both report the same loading errors in `@cel-spec` (native
   `proto_library` removed), so every command exits 1 on both; the 4,599
   outputs and the 245 test statuses (one TIMEOUT on both) match.
2. The lesson's `@emojis` is not visible on both tools.
3. `build //:all` identical (9,360 outputs, B59/B68 fixed); `query
   --keep_going //...` exits 3 on both (genuine's own package errors) with
   the same 11,419 labels (B66 and its missing-labels follow-up fixed).
4. The 17 hash differences are CMake/Make/Ninja logs and meson outputs
   holding each tool's absolute paths (C4); the 23 tests match (B64, B74
   fixed).
5. Tests identical (B60 fixed), no `.repo_mapping` differences (B62 fixed);
   left: bandit's report (C4) and a failed action's output (C5).
6. `help.txt` (`npm --help` prints npm's install path) and rules_rust-sys's
   bzip2 objects and rlib (cc-rs's debug info holds the sandbox path): C4.
7. Both fail scalac the same way; genuine keeps the failed action's
   `lib.diagnosticsproto` and `lib.sdeps` (C5).
8. Both fail the arm64/darwin cross targets the same way (no matching
   toolchain for gozstd's libzstd); the hash difference is rules_oci's
   stamped `_bazel-remote-image.digest_stamp.json` (`--stamp` with a
   `workspace_status_command` that runs `git` in a copy without `.git`;
   not investigated).
9. The only-genuine `distro/changelog.txt` is a failed action's output
   (both fail `git_changelog` without `.git`), C5; `tests/stamped_zip.zip`
   is stamped. bazel-rs fails `pkg_tar_test`'s `test_preserve_mode`: the
   tar of the source `tests/testdata/hello.txt` (0644) records 0444, the
   mode of bazel-rs's read-only staged store blob (B34), so the `.tar`'s
   hash differs. The test summary labels match (B71 fixed).
10. `query //...` identical (6,834 labels), every target analyzes and
    156,499 outputs match (B59, B63, B72, B76, B77, B79 fixed). Left: B78
    (toolchains_llvm's `cc_wrapper.sh` finds clang through the `realpath`
    of its own path, so every cgo GoStdlib action fails `could not find
    clang`: 2,587 Go outputs and 5 tests do not build). Also different, not
    investigated: the two Angular tests fail on genuine and pass on
    bazel-rs (environment), `//oci_python_image/hello_world:test_container`
    fails on bazel-rs (3 only-bazel-rs blobs in its image), and one mypy
    cache file's hash.
11. Row from the parity-b83 run (2026-11-26): all 321 tests pass (B67's
    last test, `test_strict_java_deps_error`, fixed: its testing aspect
    read `ctx.var` before the target platform was resolved). The 14
    only-genuine files are C2 `_javac` class files.
12. Row from the parity-b87 run (2026-11-26), after B87 (an aspect
    attribute's `configuration_field` default, stardoc's
    `java_proto_library` aspect), B88 (the `_solib_k8` directory of
    `@python_3_13`'s `libpython3.13.so`) and B90 (three `.repo_mapping`
    files missing `rules_license+`, bazel_skylib's `//lib:always_true`
    select() key's package metadata): the cold and warm `nobuild` now
    succeed like genuine's (they analyze `//docs/...`), `query //...`
    matches (7,996 labels), 4,002 outputs match, no only-bazel-rs output.
    The build stops at B33's explicit remainder: the native Javac/Turbine
    actions under `strip` (protobuf's `lite_runtime_only`,
    rules_jvm_external's zip tool, stardoc's renderer), so `//docs`'
    `py_api.md`/`uv_api.md` (the 2 only-genuine files) and its two
    `update_docs` tests do not build (genuine: one passes, one fails);
    the 412 other tests pass as on genuine (the same
    `//bazel:defaults.update_test` fails on both). The one sampled hash
    difference, `py/defs.doc_extract.binaryproto` (stardoc's extract of
    the `py_pex_binary` macro), was B91 (the inherited `toolchains` and
    `target_compatible_with` attributes' providers), fixed after the run
    (rebuilt in the run's state: identical, with `docs/py_api.extract`).
    A full comparison of the common outputs leaves 13 wheels: 10 zipped
    from main-repository sources (`@bazel_tools//tools/zip:zipper`) with
    genuine's 0644 against bazel-rs's read-only 0444 modes (B34), 3
    `pep517_whl` builds that embed the build time (genuine differs from
    itself). The build is slower than before because it now gets to
    the Java and stardoc actions. Row from the java-pathmap run
    (2026-12-01, `--jobs 8`), after B33's last remainder (the native
    Javac, Turbine and JavaResourceJar actions under `strip`, modelled:
    docs/PATH_MAPPING.md "Native Java actions"): every phase succeeds like
    genuine's, the build produces the same 4,004 outputs (none only on
    one side; `docs/py_api.md` and `docs/uv_api.md` now build, identical),
    and the tests match: `//bazel:defaults.update_test` and
    `//docs:update_docs_0_test` fail on both, the 413 others pass on
    both. A full comparison of the common outputs leaves the same 13
    wheels (B34's modes, the 3 time-stamped `pep517_whl` builds).

**Summary (second batch).** 27 projects: 14 identical (abseil-py, bb-storage,
boringssl, examples-bzlmod-02/04/06, grpc-gateway, rules_buf-bzlmod,
rules_js-e2e-bzlmod, rules_lint-shell, rules_oci-smoke,
rules_rust-all_crate_deps, rules_rust-proto, rules_ts-examples), 3 fail
identically (cel-cpp, examples-bzlmod-03, grpc's `query`), 5 differ only
cosmetically (rules_foreign_cc-examples, rules_lint-python,
rules_nodejs-smoke, rules_rust-sys: C4; rules_scala-scala3: C5), 2 differ
(bazel-remote: a stamped digest, not investigated; rules_pkg: B34) and 3 are
blocked on bazel-rs (aspect-bazel-examples: B78; rules_java: B67, after
path-mapping one test; rules_py: B83, B84 after path-mapping, which
modelled its `strip`). Since parity-b83 (2026-11-26) rules_java differs only
by C2; since parity-b87 rules_py is blocked only on B33's native Java
actions under `strip`; since java-pathmap (2026-12-01) rules_py fails
identically (the same 2 tests on both; its outputs differ only by B34's
wheel modes).

**Summary (all 64).** 30 identical, 10 fail identically, 14 differ only
cosmetically, 7 differ, 3 blocked (since parity-b83: 15 cosmetic, 2 blocked;
rules_java differs only by C2). Confirmed fixed by this run's
evidence: B53 (resolved with `--local_test_jobs=4`), B59 (except `strip`),
B60–B66, B68–B72, B74, B76, B77, B79; B12 is genuine's own error. New:
B82 (a package's later failing loads). Open, by projects affected: B33 (3:
protobuf, rules_java, rules_py; fixed by path-mapping, 2026-11-25, and,
the native Java actions under `strip`, by java-pathmap, 2026-12-01), B34 (2: rules_python-bzlmod, rules_pkg),
B67 (1: rules_java; fixed by parity-b83), B78 (1: aspect-bazel-examples), B47 (1:
rules_jvm_external-simple, genuine fails too), B82 (1: flatbuffers, genuine
fails too); not investigated: bazel-remote's stamped digest, rules_kotlin's
KSP srcjar, aspect-bazel-examples' `test_container`.

### Earlier reruns of the second batch

corpus2-quick, corpus2-rest, aspect-actions and parity-small (2026-11-24/25)
reran subsets of the second batch while B59–B79 were fixed; their tables
and notes are in this file's git history. The bugs they found are below.

### New bugs (second batch), with minimal repros

Each repro is a workspace with `MODULE.bazel` = `module(name = "x")` plus the
files shown, run as `bazel --ignore_all_rc_files build //:t`; genuine
9.3.1 exits 0, bazel-rs fails as quoted (checked on 0.4.37).

- **B59: rc options rejected at startup** (4 projects). `--macos_minimum_os=10.15`
  (aspect-bazel-examples `.bazelrc:27`), `--client_env=CC=clang` (grpc
  `tools/bazel.rc:58`), `--protocopt=--fatal_warnings` (bb-storage
  `.bazelrc:4`): `unsupported option "--…"; options are never silently
  ignored` (src/option_defaults.rs:207, src/main.rs:6016);
  `--noincompatible_enable_proto_toolchain_resolution` (rules_py
  `.bazelrc:11`, src/rc_options.rs:345) and `--experimental_output_paths=strip`
  (rules_py `bazel/workspace.bazelrc:22`, B33's path-mapping gap, modelled
  since path-mapping). Repro:
  `bazel build --macos_minimum_os=10.15 //:t` (likewise the others) with
  `filegroup(name = "t")`.
- **B60: `config.string(allow_multiple = True)`** (rules_py,
  rules_lint-python). aspect_rules_py's
  `py/private/interpreter/exclude_feature.bzl:28`: `error:
  config.string(allow_multiple=True) is unsupported` (src/build_settings.rs:92);
  it fails the registered `@python_interpreters//:all` toolchains, so every
  Python target. Repro: `s = rule(implementation = lambda ctx: [],
  build_setting = config.string(flag = True, allow_multiple = True))`,
  `s(name = "t", build_setting_default = "")`.
- **B61: `Target.actions` read by a non-test aspect** (rules_rust-proto,
  rules_java). rules_rust's `rust_analyzer_aspect`
  (`rust/private/rust_analyzer.bzl:200`, `find_proc_macro_dylib`, attached
  by prost's rules to `rust_proc_macro` targets) and rules_java's
  `test/java/testutil:artifact_closure.bzl` aspect: `'Target' value has no
  field or method 'actions' (did you mean 'actions'?)`. The documented
  "not kept" marker of docs/ANALYSIS_TESTS.md (src/target_actions.rs:38);
  genuine answers it for any rule target. Repro: `python3
  scripts/oss_corpus.py run --only rules_rust-proto --phases nobuild_cold …`.
- **B62: `.repo_mapping` misses repositories** (rules_rust-all_crate_deps,
  rules_lint-shell; outputs only). Genuine's
  `all_crate_deps_test.repo_mapping` has `apple_support+,bazel_tools,bazel_tools`:
  the path is a crate's `select()` key `@rules_rust//rust/platform:aarch64-apple-ios`
  (a config_setting) to its `@apple_support//constraints:device`
  constraint (genuine `cquery somepath`); B6 covers the select() keys'
  own repositories, not the config_setting's dependencies. rules_lint's
  `test/shellcheck.lint_test.sh.repo_mapping` misses 8 lines (rules_go,
  rules_cc, the cc and xcode config, `rules_lint++toolchains+sarif_parser_toolchains`,
  `rules_multitool++multitool+*`, `gazelle++go_deps+*`): repositories of
  the test's toolchain dependencies. The transitive repositories are kept
  per configured target in `Engine.repositories` (src/engine.rs:563,
  src/engine/parallel/buffer.rs:3299). Repro: `bazel build
  //:all_crate_deps_test` in rules_rust `examples/all_crate_deps`, compare
  `bazel-bin/all_crate_deps_test.repo_mapping`.
- **B63: `include()` in MODULE.bazel** (aspect-bazel-examples
  `MODULE.bazel:3`): `error: include() is unsupported until the resolver
  supplies include filesystem semantics` (src/bzlmod.rs:885). Repro:
  `MODULE.bazel` with `include("//:extra.MODULE.bazel")`, `extra.MODULE.bazel`
  with `bazel_dep(name = "platforms", version = "1.0.0")`.
- **B64: `ctx.resolve_command`** (rules_foreign_cc-examples; every example's
  make/ninja/m4/pkgconfig toolchain):
  `toolchains/native_tools/native_tools_toolchain.bzl:55`: `error:
  ctx.resolve_command is not implemented by the native profile`
  (src/analysis_ctx_surface.rs:319). Repro: a rule whose implementation
  calls `ctx.resolve_command(command = "echo hi", tools = [])`.
- **B65: `Args` formats a bool as `True`** (rules_ts-examples).
  `ts_proto_library` (`ts/private/ts_proto_library.bzl:85`) passes
  `args.add_joined(["--es_opt", "keep_empty_files", True], join_with = "=")`;
  protoc-gen-es fails `invalid option "keep_empty_files=True"`. Genuine's
  CommandLineItem.expandToCommandLine uses `Boolean.toString`: `true`,
  `false` (None stays `None`). src/args.rs:453-457 (and the aquery op at
  :426) use Starlark `str`. Repro: `args.add_joined(["--opt", "keep", True],
  join_with = "=")`, `args.add(False)` in a `run_shell` that echoes its
  arguments: genuine `--opt=keep=true false`, bazel-rs `--opt=keep=True False`.
- **B66: `query` does not finish on gRPC's Python packages** (grpc):
  `query --keep_going //...` hits the 20-minute cap (genuine: 10 s, 11,419
  labels). Any pattern whose packages load
  `@grpc_python_dependencies//:requirements.bzl` (rules_python `pip.parse`
  for 6 Python versions, `MODULE.bazel:162`) spins one core with no child
  process after the extension downloaded `https://pypi.org/simple` (49 MB):
  `query //src/python/grpcio_tests/tests/status:all` (genuine, cold: 25 s).
  Not the simple-index parse (rules_python's `parse_simpleapi_html` over
  the same file takes 2 s in a module extension), nor extension
  speculation or async downloads (`BAZEL_RS_DEBUG_NO_EXTENSION_SPECULATION`,
  `BAZEL_RS_DEBUG_NO_ASYNC_DOWNLOAD` hang the same); not narrowed further
  (no profiler on the host). Fixed (frozen-assert): a stack sample (a static gdb, the process
  started with `PR_SET_PTRACER_ANY`) showed `fast_string::skip_at_most_1byte`
  under string methods: `parse_simpleapi_html`'s `find`/`rfind` with a
  start and its slices scanned from the start of the 49 MB string (948,160
  entries, several calls each; with the main binary a 5 MB prefix of the
  index took 54 s in such an extension); see the bugs table.
- **B67: Java options in Starlark transitions** (rules_java, 36 + 1 analysis
  tests): `Starlark transition on '//command_line_option:<opt>' is not
  implemented in the native profile` (src/starlark_transitions.rs:940) for
  `experimental_strict_java_deps`, `java_header_compilation`,
  `experimental_one_version_enforcement` (6 each), `java_launcher` (2),
  `use_ijars`, `java_deps`, `experimental_java_classpath`,
  `incompatible_disallow_java_import_exports`, and
  `experimental_output_paths` (12, B33's gap, fixed by path-mapping); plus `java_common.compile`
  under coverage: `Java coverage instrumentation is not implemented in the
  native profile` (src/java_actions/compilation.rs:278;
  `test_coverage_uses_coverage_runner_for_main`). Repro: `python3
  scripts/oss_corpus.py run --only rules_java --phases nobuild_cold …`.
- **B68: `config_setting(values = {"compiler": …})`** (grpc, behind B59;
  `@opencensus-cpp//opencensus:llvm_compiler`): `select() on build option
  'compiler' is not implemented in the native profile`
  (src/config_setting.rs:455). Repro: `config_setting(name = "clang",
  values = {"compiler": "clang"})` and a `filegroup` selecting on it.
- **B69: conflicting `.repo_mapping` actions for a rules_js binary**
  (bb-storage, behind B59): `file 'pkg/otel/purgecss_/purgecss.repo_mapping'
  is generated by these conflicting actions: Label: //pkg/otel:purgecss`
  (src/shared_actions.rs:225; `purgecss_bin.purgecss_binary`, used as
  `js_run_binary(tool = ":purgecss")`); 39 of 222 targets are not analyzed.
  Repro: bb-storage with `.bazelrc:4` commented out, `build --nobuild //...`.
- **B70: testonly violations under `--allow_analysis_failures`** (rules_java
  `test_java_test_is_test_only`, `expect_failure = True`): bazel-rs fails
  the build with `non-test target '…/lib' depends on testonly target
  '…/test'` (src/engine/eval/nodes/phase1.rs:4814) instead of making it the
  target's `AnalysisFailureInfo` cause, as B55 did for the other
  prerequisite errors.
- **B71: test summary labels in canonical form** (rules_pkg): bazel-rs
  prints `@@+local_repository+mappings_test_external_repo//pkg:external_archive_test`,
  genuine `@mappings_test_external_repo//pkg:external_archive_test`
  (TestSummaryPrinter.java:150, `getDisplayForm(mainRepoMapping)`;
  src/test_command.rs:1718). Repro: `local_repository(name = "other", …)`
  through `use_repo_rule`, a test in it, `test_suite(name = "all", tests =
  ["@other//:t"])`, `bazel test //:all`.

New bugs of the corpus2-quick rerun (genuine fixture
tests/fixtures/corpus2_quick):

- **B72**: an extension whose implementation creates `r(name = "r", items =
  ["i%d" % i for i in range(150000)])` (an `attr.string_list`): bazel-rs
  `repository @@+ext+r: host preparation node limit exceeded (100000 nodes)`.
- **B73**: any MODULE.bazel error (e.g. `bazel_dep(name = "BAD", version =
  "1")`): genuine exits 48, bazel-rs 1 (fixed on corpus2-rest).
- **B74**: `ctx.actions.declare_file("a///b.txt")` (genuine `a/b.txt`;
  `../x` and `/abs` keep genuine's `not under package directory` error).
- **B75**: `r(name = "t", deps = {":a": "x"})` for an `attr.label_list`
  (genuine: the dict's keys); `attr.string_list(default = {...})` keeps the
  @Param `want 'sequence'` error.
- **B76**: `glob(["src/**/*"], exclude = ["dist/"])`.
- **B77**: a transition with inputs/outputs `//command_line_option:host_cpu`
  and `//command_line_option:platform_suffix`.
- **B78**: a repository rule writing a script that resolves
  `$(realpath "$0")`, goes up two directories and enters a sibling
  repository by its canonical name (toolchains_llvm's cc wrapper).
- **B79**: aspect-bazel-examples `build //tools:bazel_env` (not reduced).

### New bugs (corpus-rerun2), with minimal repros

- **B82: a package's later failing loads** (flatbuffers; genuine fails too).
  A BUILD file whose first `load` fails (an unknown repository) and whose
  second `load` names a repository whose fetch fails: genuine evaluates
  every load of the file and reports both (`An error occurred during the
  fetch of repository '+bad+bad'` and `error loading package 'pkg': Unable
  to find package for @@[unknown repo 'nonexistent' …]`); bazel-rs reports
  only the first (without genuine's `error loading package 'pkg':`
  prefix) and never fetches the second repository. Exit codes match (1).
  Repro: `MODULE.bazel` with `bad = use_repo_rule("//:r.bzl", "bad")`,
  `bad(name = "bad")`; `r.bzl` with a repository rule whose implementation
  calls `fail()`; `pkg/BUILD.bazel` with `load("@nonexistent//:defs.bzl",
  "a")`, `load("@bad//:defs.bzl", "b")`, `filegroup(name = "t")`; `build
  --nobuild --keep_going //pkg:t` (checked with genuine 9.3.1 and the
  released 0.5.1).

## Bugs (ranked by the number of projects they block)

Every bug below is a case where genuine 9.3.1 succeeds (or fails
differently) and bazel-rs fails or differs. The logs are in
`<work>/logs/<project>/rs/<phase>.err`. The "corpus-rerun2" column is this
run's evidence (the released 0.5.1, all 64 projects, 2026-11-25): open
bugs first, ranked by the projects they affect in it; the "status" column
says where each was found or fixed. B59–B71 are from the second batch
(corpus-expand), B72–B79 from its reruns, B80–B81 from parity-small, B82
from corpus-rerun2, B83–B84 from path-mapping, B85–B88 from parity-b83,
B89–B91 from parity-b87, B92–B96 from corpus-rerun3, B97 from parity-b96. corpus-rerun3 (the
released 0.5.7, all 64 projects, 2026-12-02, every output hashed) found no
regression and left every open bug below as it was: B34 (4 projects now:
rules_python-bzlmod, rules_pkg, rules_py, protobuf), B78 (1), B47 and B82
(1 each, genuine fails too), B81 (not exercised). corpus-rerun4 (the
released 0.5.14, 2026-12-08/09, workspaces outside `/tmp`) found no
regression either: B34's source part no longer shows (protobuf, rules_pkg,
rules_py match), its repository part stays by design
(rules_python-bzlmod); new B98 and B99 (below), P9 (Performance).
corpus-rerun5 (the released 0.5.20, 2026-12-16) found no regression and no
new bug: B98, B99 and P9 are fixed (B98 not exercised: examples-frontend's
host answers now), the open bugs are as before (B34's repository part by
design, B47, B82, B81, B100); new cosmetic class C11 and performance item
P10. corpus-rerun6 (the released 0.5.33, 2026-12-28) found one regression,
B112 (bazel-skylib: a tree output left read-only cannot be published,
exposed by B105), and two console items, B113 (a `--keep_going` last line
0.5.20 printed right) and B114 (0.5.20 too); B103 removed C3 and one of
rules_pkg's C5 files, B106/B110 closed console lines in 21 failing
commands; the open bugs are otherwise as before (B34's repository part by
design, B47, B82, B81, B101); new cosmetic class C12.

| id | corpus-rerun2 (0.5.1) | status | summary |
|---|---|---|---|
| B98 | **fixed** (b98-b99, 2026-12-09; found by corpus-rerun4, 0.5.7 too); 1 (examples-frontend: every command, its failing downloads; not rerun, the repro below measured; corpus-rerun5: not exercised, the `cosmo.zip` host answers now) | fixed (b98-b99): every HTTP download (repository and registry) uses HttpConnector's schedule: connect timeout 1 s doubling up to 10 s after each timed-out attempt (`--http_timeout_scaling` scales both), the next attempt without the backoff (1 ms); other failures keep the timeout and sleep the backoff (`extension_download::ConnectSchedule`, one reqwest client per timeout; loopback test with a full-backlog listener). The repro's host that never answers: genuine 57.4 s, bazel-rs 0.5.14 91.7 s, b98-b99 see "New bugs (corpus-rerun4)" | the downloader's connect timeout: genuine's HttpConnector starts at 1 s and doubles up to 10 s over its 8 attempts and does not sleep after a connect timeout (55 s to give up on a host that never answers); bazel-rs uses 10 s for every attempt plus the retry sleeps (about 92 s). Repro in "New bugs (corpus-rerun4)" |
| B99 | **fixed** (b98-b99, 2026-12-09; found by corpus-rerun4, 0.5.7 too); no output difference in the corpus (the trees' files are not outputs); behind P9 | fixed (b98-b99): regular tar and zip entries get their entry's time as atime and mtime (tar: the header's or a local PAX `mtime`, in milliseconds; zip: the central directory's DOS time in the local time zone, DOS_EPOCH when invalid, extended timestamps ignored); directories and links keep the extraction time, as in genuine; copies of trees (mutable and self-referencing slots) keep file times. Genuine capture tests/fixtures/archive_mtimes (UTC and Asia/Kolkata), tests/archive_mtimes.rs. The store's identity has no times; ctime still guards every stat key (a future or pre-1970 mtime is never "settled": hashed at each warm verification, a cost only) | tar and zip extraction (`rctx.extract`, `download_and_extract`, `http_archive`) leaves each file at the fetch time; genuine sets the entry's mtime (CompressedTarFunction.java:152, ZipDecompressor.java:178); bazel-rs does for `.ar` members only. Repro in "New bugs (corpus-rerun4)" |
| B100 | — (found by b98-b99 while reading DownloadManager for B98; not seen in the corpus) | **fixed** (small-items-1, 2026-12-26) | a refused connection (a `java.net.SocketException`) makes genuine's DownloadManager retry the whole download `--experimental_repository_downloader_retries` (5) more times, without a pause between rounds (DownloadManager.java:339-394; HttpDownloader puts each URL's failure on the aggregated exception as suppressed). Each round makes the 8 attempts with their backoff. On a closed loopback port: genuine 85.8 s and 6 `WARNING: Download from … failed: class java.net.ConnectException Connection refused` lines, bazel-rs 16.1 s and 1 line. bazel-rs retries rounds only for a body cut at the socket, and sleeps between rounds. Registry files follow the same rule in genuine (downloadAndReadOneUrlForBzlmod). Fixing it slows bazel-rs down on refused hosts so that the warnings match; scratch `/tmp/opencode/w/b98-scratch/refused.sh`. Fixed: a round whose mirror failed at the socket — refused (`java.net.ConnectException`) or cut — starts the next round at once, `--experimental_repository_downloader_retries` (now honoured, default 5) times, for repository downloads, registry files (silent) and registry source archives; each round reports its warnings. Refused host with the defaults: bazel-rs 75.6 s and 6 warnings against genuine's 81.6 s (≈6 s of it its start) and 6. tests/fixtures/download_rounds (genuine capture, 9 rows: rounds counted by the warnings for 1/2/0/−1 retries, two refused mirrors, a refused mirror beside a 404, a 404 alone, a backoff row and the defaults) and tests/download_rounds.rs; unit tests `refused_connections_make_the_whole_download_try_again`, `refused_registry_reads_are_tried_again_as_a_whole` |
| B101 | **open** (found 2026-12-16 by bwllaming/code PR #14797's gazelle job on 0.5.19; not seen in the corpus) | open | Runfiles manifest targets (and so what a manifest-based runfiles library such as rules_python's returns, e.g. rules_multirun's command paths) are per-action cache entries (`<cache>/actions/<key>/outputs/bazel-out/<cfg>/bin/...`, docs/RUNFILES_TREES.md), where Bazel's are paths in its one shared `bazel-out` tree. A program that finds another generated output beside its own resolved path then misses it: ~/code's `typedoc_copy.sh` (`SCRIPT_DIR/docs-out/README.md`, started by `multirun` through the manifest) read nothing and wrote an empty reference. Repro: an `sh_binary` with a `declare_directory` output as data that reads `$(dirname "${BASH_SOURCE[0]}")/<dir>/x`, started through a `rules_multirun` target (or any manifest lookup of the script): Bazel reads it, bazel-rs fails. Fix direction: a shared published output tree the manifest (and `realpath`) can point into, or an equivalent that keeps siblings reachable; ~/code's script was changed to look in its runfiles meanwhile. |
| B102 | **fixed by revert** (0.5.24; regression of B101 phase 1, released 0.5.21–0.5.23; found by bwllaming/code's gazelle job on the 0.5.21–0.5.23 pin PRs) | open (B101's redo) | With B101 phase 1, `run` started the program in the workspace's output tree, where `<exe>.runfiles` was a symlink to the runfiles tree's cache entry, and rules_python's bootstrap (rules_multirun) exported that path as `RUNFILES_DIR`. `find "$RUNFILES_DIR" -name tool` (no `-L`) does not descend into a symlink starting point: bwllaming/code's `update_jetgen.sh` printed `Error: jetgen_tool not found`. Bazel's (and 0.5.20's) runfiles directory there is a real directory. Repro: `multirun(commands = [":probe"])` with `sh_binary(name = "probe", data = [":tool"])` running `find "$RUNFILES_DIR" -name tool`: 0.5.20 finds it, 0.5.23 prints nothing. Fixed by reverting phase 1 in 0.5.24; B101's redo needs real runfiles directories in the output tree (docs/RUNFILES_SHARED_TREE.md). |
| B103 | **fixed** (b103-local-execroot, 2026-12-23; found by bwllaming/code's CI, `src/docker/docker.bzl` genrules with `local = True`; not seen in the corpus) | fixed (b103-local-execroot) | Standalone spawns (`local = True`, the `local`/`no-sandbox`/`nosandbox` tags, `--spawn_strategy=local`, `--strategy=M=local`, the remote local fallback) ran in a per-action work directory holding only their staged inputs, where genuine runs them in its persistent execution root (LocalSpawnRunner: a symlink forest of the workspace's top-level entries, `external/<repo>` links, the real `bazel-out/`). Symptoms: BuildKit's `-f` rejected the Dockerfile, a staged symlink (genuine: a regular file behind the forest's directory link); `$PWD` and `realpath` of inputs baked into outputs named the deleted work directory; undeclared reads (`ruff check src/python`) saw only the staged inputs. Cause: per-action execution roots for every strategy (N36, docs/HARDLINK_STAGING.md). Fix: such spawns run in `<state>/execroot/_main` with the forest planted at execution start, generated inputs placed as store hardlinks (distinct inodes, real tree and runfiles directories), outputs removed before and relinked after, every input still verified (docs/LOCAL_EXECROOT.md; genuine capture `tests/fixtures/local_execroot`). Tests, workers and Java spawns keep per-action directories (phase 2). |
| B104 | **fixed** (b104-b105, 2026-12-24; found while investigating how sandboxed spawns see tree inputs after the 0.5.28 canary's local-strategy genrule failures; not seen in the corpus) | fixed (b104-b105) | An explicit `--spawn_strategy=processwrapper-sandbox` (also `--strategy=M=` / `--genrule_strategy=` naming it, with nothing after it) ran `no-sandbox`, `local` and `local = True` spawns in the processwrapper sandbox; genuine refuses them (AbstractSandboxSpawnRunner.canExec = Spawns.mayBeSandboxed) and fails the action with SpawnStrategyResolver's "cannot be executed with any of the available strategies" error (exit 1). Cause: `sandbox::resolve_mapped` accepted `processwrapper-sandbox` like `standalone`. Fix: it refuses unsandboxable spawns like `sandboxed`; the refusal is reported like an action failure (`ERROR: LOCATION: DESCRIPTION failed: …`, `Target //x failed to build`, the action counted as internal; a test action fails its test to build: FAILED TO BUILD, exit 1) and the list names the strategies as genuine prints them (`sandboxed` as `processwrapper-sandbox`/`linux-sandbox`/`darwin-sandbox`), where native printed `bazel-rs: action …` (docs/SANDBOX.md; genuine capture `tests/fixtures/strategy_refusal`, 20 rows). A genrule's `nosandbox` tag never kept it out of a sandbox, in either (TargetUtils drops the tag); a test's raw tags entered its strategy selection, so a `nosandbox` test ran standalone by default and was refused under `processwrapper-sandbox` — fixed in review (its execution info only). A refusal's build events carry the Spawn code `NO_USABLE_STRATEGY_FOUND`. A Java compilation resolves its strategy before the cache lookup (declared, docs/SANDBOX.md). |
| B105 | **fixed** (b104-b105, 2026-12-24; found by the same capture; not seen in the corpus) | fixed (b104-b105) | A sandboxed spawn (`sandboxed`, `processwrapper-sandbox`) saw a tree input's empty subdirectories, and a tree without files (empty, or only empty directories) as a writable 0755 directory; genuine's sandboxes create only the directories above the tree's files (SpawnInputExpander expands a tree into its files) and stage a tree without files as a symlink to the published 0555 tree, so writes into it fail and `cp -rL tree/. tmp; rm -rf tmp` fails for a tree of empty directories. Trees with files were and are genuine's view (0755 directories, 555 files: `cp -rL …; rm -rf` and `cd tree; sed -i` work sandboxed in both, fail unsandboxed in both). Fix: sandboxed staging creates only the files' parents and stages a tree without files as a private read-only (0555) copy of its directories — not a link, so a root spawn cannot write into the cache's published tree (`stage_sandboxed_tree`, `reuse::record`; docs/HARDLINK_STAGING.md, docs/TREE_SYMLINKS.md; genuine capture `tests/fixtures/sandboxed_tree_inputs`). Declared: `lstat`/`readlink` show hardlinked files and a directory where genuine shows absolute links. A test's tree runfile without files (a link to the tree's execution-root path, as genuine's) is the same read-only copy under every strategy (`stage_fileless_tree`; a test sees a tree with files as linked files, no empty directory, like genuine's sandbox). Not covered, still the old view: sandboxed persistent workers (genuine's WorkerExecRoot stages like its sandboxes) and Java compilations (`action::java` stages their inputs unsandboxed-style); a test under `--spawn_strategy=local` sees a tree with files in its private root (genuine: the published tree; tests keep per-action roots). |
| B106 | **fixed** (b106-fatal-console, 2026-12-26; found by small-items-1's `FAILED: ` capture) | fixed (b106-fatal-console) | A `build`, `test`, `run` or `cquery` whose target pattern phase or analysis failed without `--keep_going`, a missing source file and `run` of a non-executable target ended on native's fatal path: `bazel-rs: <error>` (the error's events joined in one report), no `INFO: N processes.`, no `ERROR: Build did NOT complete successfully`, no completion bar, no `test`/`run` tail, BuildFinished without genuine's exit code name and failure detail. Genuine prints the events (`WARNING: Target pattern parsing failed.`, `ERROR: Skipping 'P': …`, one `ERROR:` per root-cause event, a rule error's `LOC: Analysis of target 'L' (config: C) failed`, `ERROR: Analysis of target 'L' failed; build aborted[: Analysis failed]`), the summary (`INFO: 1 process: 1 internal.` after an analysis failure: Skymeld's workspace status action), `ERROR: Build did NOT complete successfully` with its bar and `Couldn't start the build. Unable to run tests` / `No test targets were found, yet testing was requested` / `Build failed. Not running target`; `--nobuild` reads no input (a missing source succeeds). Fix: crate::failure_console and main's `fail_loading`/`fail_analysis`/`fail_inputs` (docs/PROGRESS.md "Failed builds"), `bep::failed_before_execution` (docs/BEP.md "Failed builds"); `--keep_going` too: missing dependencies are loading errors (`Analysis failed`, `there were loading phase errors`), one `ERROR:` per event, the workspace status action counted when every target failed. Review round: the abort message names the requested target whose analysis failed (the engine records it) and the other requested targets are configured (`Target L failed to build`, their TargetConfigured), events split before `--attempt_to_print_relative_paths` locates them, native limitations judged by each event's first line. Genuine capture `tests/fixtures/fatal_console` (92 rows), `tests/fatal_console.rs`. Declared: starlark-rust's syntax error and traceback texts, a package with errors, `--color=yes` event lines, internal process counts genuine's interruption leaves, BEP root-cause ids, which other requested targets genuine finished analyzing (a race). |
| B107 | **fixed** (b107-b108, 2026-12-26; found by the 0.5.31 canary; not seen in the corpus) | fixed (b107-b108) | A BUILD or `.bzl` file with a syntax error printed starlark-rust's parser message — `error: Parse error: unexpected identifier 'outs', expected symbol ')'`, EOF errors at 1:1, no location — as the pattern's error (`build`), or ended `query` with native's fatal `bazel-rs: …` (exit 1). Genuine prints each error at its line and column in Bazel's words (`PATH:4:5: syntax error at 'outs': expected ,`, `indentation error`, `unclosed string literal`, `invalid character: '$'`, `functions may not be defined in BUILD files. …`, `load statement not at top level`, `contains syntax errors`), then its follow-up lines: a BUILD file that does not compile leaves a package with errors and no targets (`no such target '//p:x': target 'x' not declared in package 'p' defined by PATH`; wildcards `package contains errors: p[: FIRST ERROR]`, `Error evaluating '//p/...': error loading package 'p': Package 'p' contains errors`; `query` exit 7), a `.bzl` file fails its package's load (`error loading package 'p': compilation of module 'p/defs.bzl' failed`; `query --keep_going`: `Skipping`, the warning, exit 3). Fix: `src/bazel_syntax.rs` ports Bazel's Lexer, Parser (with recovery), DotBazelFileSyntaxChecker and part of the Resolver, run only on files starlark-rust rejected; the package with errors goes through `query`'s kept packages and the pattern phase's loading errors (docs/STARLARK_VENDOR.md "Syntax errors"). Genuine capture `tests/fixtures/syntax_errors` (56 rows), `tests/syntax_errors.rs`; unit test `errors_match_genuine` (44 sources). Declared: the Resolver's name resolution (`name 'x' is not defined`) and `cannot assign to`; a file nested deeper than the port follows keeps native's message (genuine: an internal StackOverflowError); a lone non-UTF-8 byte of the file in a message prints as U+FFFD (genuine: the raw byte). |
| B108 | **fixed** (b107-b108, 2026-12-26; found by the 0.5.31 canary; not seen in the corpus) | fixed (b107-b108) | A test whose dependency failed to build (a `data` dependency's action, a runfiles-only dependency's, a dependency's dependency's) was `NO STATUS` without `--keep_going` (`Executed 0 out of 3 tests: 3 were skipped.`), its TargetComplete succeeded (with `--keep_going`: a TestSummary `FAILED_TO_BUILD` genuine does not post), the others' TargetComplete succeeded, BuildFinished carried `test`'s failure detail. Genuine: `FAILED TO BUILD` (`1 fails to build and 2 were skipped`), TargetComplete failed with the failed action's failure detail, no TestSummary, the others aborted (no reason for `test`, `INCOMPLETE` for `build`), BuildFinished without detail for `test`. Fix: the scheduler records which failed action blocked each action (`KeepGoingOutcome::blocked`, linear in the graph), the request maps each requested target's completion to its root failure (`BuildSummary::failed_to_build`, `bep::target_outcomes`); failure details drop native's `PROGRESS failed: (Exit N): ` prefix (docs/BEP.md "Failed builds", docs/PROGRESS.md "Failed builds"). Genuine capture `tests/fixtures/test_dep_failure` (11 rows), `tests/test_dep_failure.rs`. Declared: two tests sharing the failing dependency without `--keep_going` (genuine marks one, a race; native both), internal process counts of the interrupted actions. |
| B109 | **fixed** (b109-b111, 2026-12-27; left by the B107 review notes; 0.5.31 too; not seen in the corpus) | fixed (b109-b111) | A valid BUILD or `.bzl` file nested a few thousand levels deep — chained `not`, `if`/`else`, `lambda`, unary `-`, `+`, `.method()`, nested lists or parentheses — crashed bazel-rs (SIGSEGV, exit 139) in starlark-rust's recursive-descent parser or a recursive pass over its tree (validation, compilation, `Drop`): release capacity on the 8 MiB main thread about 1,000–3,000 levels, an unoptimized build's a few hundred. Genuine's parser catches its StackOverflowError and reports `internal error: stack overflow in Starlark parser. Please report the bug and include the text of FILE.` plus a Java trace (Parser.java:1371-1390), then the file's usual follow-up lines (exit 1 / query 7). Fix: the vendored parser (`src/syntax/parser_rd.rs`, provenance updated) counts its recursion and bounds the height of the tree it builds — a high-water mark with the invariant that every node built lies no deeper than it, the left side a chain's operator, a suffix or a conditional goes over counted (review: a parenthesised chain under a chain, a call's, an attribute chain's, a conditional wrapping one, and a comprehension's `for` clauses still crashed the first version; second review: clauses around a nested iterable, compiled one inside the other, still crashed the compiler, so clause j is counted j levels deep and the element below all of them) — and fails past `MAX_NESTING` (800; 100 unoptimized) with `ErrorKind::StackOverflow`, which bazel-rs reports in Bazel's words with B107's follow-up lines; the tree is never higher than the limit, so no later pass recurses deeper. Every thread that reaches Starlark has 16 MiB or more (review: the snapshot hit's plan thread, the snapshot replay's, the action execution workers' for `map_each`, the drop threads were 2 MiB) (docs/STARLARK_VENDOR.md "Deep nesting"). Genuine capture `tests/fixtures/deep_nesting` (28 rows, generated packages), `tests/deep_nesting.rs` (also the review's trees), unit tests `starlark_parser_stops_at_its_nesting_limit`, `left_operands_count_their_height` (per form), `random_nestings_never_overflow` (300 random nestings of every construct, a tenth of the steps families of one construct repeated, wide or near the limit both ways: parse and drop on 2 MiB, compilation and evaluation on 4 MiB, the compiled depth — clauses counted where the compiler nests them — within the limit); `scripts/release.py`'s deep nesting smoke test loads each construct, and clauses around nested iterables as wide as half the limit and as its square root, at the deepest nesting the binary accepts (passes on a 4 MiB main thread). Declared: the Java trace; the location and the depth (genuine's vary run to run); chains genuine's evaluator crashes on (`+`, `.method()`: `FATAL`, exit 37) fail cleanly natively. |
| B110 | **fixed** (b109-b111, 2026-12-27; found by the 0.5.32 canary; not seen in the corpus) | fixed (b109-b111) | With a single-package pattern (`//pkg:all`) and a syntax error, the console kept native's `while parsing '//pkg:all':` prefix on the first event (the package's errors and the pattern's message joined in one `Skipping` line) and lacked genuine's `package contains errors: pkg: …` / `Error evaluating '//pkg:all': error loading package 'pkg': Package 'pkg' contains errors`. Captured across `build`, `test` and `query` × `//pkg:all`, `//pkg:x`, `//pkg/...` × `--keep_going` or not × a BUILD-file and a `.bzl` error (36 rows): fixed those, plus `error loading package under directory 'DIR': …` for a directory pattern's package that fails to load (DIR the pattern's directory, review: also for a package below it, `//n_nested/...` with a failing `n_nested/sub`, and `''` for `//...`; `query` of a package whose `load()` fails reports it as a missing package, `tests/package_errors.rs` compares every row now), `query` of a directory with a package with errors failing with `Error evaluating …` (it printed `Evaluation of query … failed`), and under `--keep_going` a package with errors reported but not skipped (`package contains errors: pkg` for a directory), `no targets found beneath 'pkg'` when none of a directory's packages loaded, and `test`'s failure summary before `No test targets were found` (docs/PROGRESS.md "Failed builds", docs/KEEP_GOING.md). `tests/fixtures/syntax_errors` (98 rows). Declared: genuine `test` prints a failed pattern's `Skipping` line in some runs only; a `--keep_going` pattern failure's Pattern event (B106). |
| B111 | **fixed** (b109-b111, 2026-12-27; found by the 0.5.32 canary; not seen in the corpus) | fixed (b109-b111) | A test that built but did not run because a dependency of another test failed (B108's case) completed without children and posted nothing more; genuine's TargetComplete announces its attempts (each run's and shard's first TestResult) and TestSummary, which the end aborts without a reason. Also: a failed TargetComplete lacked the output groups of what built (a test's executable) and named the failed action only for the first target it stopped; `test` posted BuildToolLogs after the final progress (genuine: right after BuildFinished, as `run`). Fix: `bep::test_plan` (runs and shards per test), the skipped tests' ids announced and aborted (one HashSet lookup per aborted event, as S3), `completion_groups` with the built files, the posted failure remembered (docs/BEP.md "Failed builds"). Genuine capture `tests/fixtures/test_dep_failure` recaptured (15 rows: tests that built and were skipped, two shards, `--runs_per_test=2`, review: a test `--test_tag_filters` excludes, which announces nothing — only a test the command runs does), its projection now with TargetComplete's children and output groups and the stream's end order. Declared: the order among the final aborted events (genuine's varies run to run). |
| B112 | **fixed** (b112-b114, 2026-12-28; found by corpus-rerun6, 0.5.33; a regression of the corpus result, exposed by B105 and B103; the publication bug itself is in 0.5.20 too); 1 (bazel-skylib: `copy_directory_tests` FAILED TO BUILD, `build` exit 1 against genuine's 0) | fixed (b112-b114) | A tree output whose root directory the action leaves without write permission cannot be published: `ERROR: action '//p:t#0': … has missing or invalid output 'bazel-out/…/t': cannot publish tree '<cache>/work/<key>/completed/outputs/…': Permission denied (os error 13)`. `publish_tree` (src/action.rs) renames the tree's root into the cache, and rename(2) of a directory to another parent needs write permission on it (its `..` entry); genuine publishes such trees (and makes every tree 0555). skylib's `copy_directory` of an `empty_directory` (`rm -rf "$2" && cp -fR "$1/" "$2"`) hits it since 0.5.33 because a tree input without files is read-only now, as in genuine (sandboxed: B105, a 0555 copy where genuine stages a link to its 0555 tree; standalone: the persistent execution root's tree, B103), so `cp -R` copies the 0555 mode; 0.5.20 staged it writable. An action that runs `mkdir -p $1 && chmod 555 $1` fails on 0.5.20 too; a read-only subdirectory passes. Without `--keep_going` the failure takes native's fatal path (`bazel-rs: action …`, the test NO STATUS) where genuine reports a failed action and FAILED TO BUILD. Repro: "New bugs (corpus-rerun6)" (`/tmp/opencode/w/corpus-rerun6-b112`). Fix direction: make the root (and any directory publication renames or writes into) writable before the rename, then set the published modes as now. **Fix (b112-b114):** the walk of an output tree (`walk_tree`) gives every directory no link led to its owner's `rwx` where it lacks a bit, before listing it (genuine makes each entry 0555 before it lists a directory), never through a link (`owner_writable_directory`: `O_NOFOLLOW` + `fchmod`); `publish_tree`'s rename and store-inode replacements retry once made writable; publication seals the tree as before (0555 deepest first). The trash's renames (async again for B105's read-only trees), the standalone execution root's replacements and removals, `unshare_output` use the same helper; work-directory removal, the cache's collection and `clean` already made read-only directories writable. Output problems go through the action-failure console (checkOutputs' per-output errors, then `not all outputs were created or valid`; a sandboxed publication failure as genuine's `Could not copy outputs from sandbox: …`, exit 36), never native's fatal path. Genuine capture tests/fixtures/readonly_tree_outputs (sandboxed, `local`, `standalone`; `cp -fR` of a read-only empty tree, `chmod -R 555`, a read-only nested directory, hardlinks in a read-only directory, `chmod 000`, fail-then-fix with `--sandbox_debug` and `local`): every row equal; bazel-skylib's corpus `build`/`test` equal to genuine's again (docs/HARDLINK_STAGING.md "Read-only output directories"). Review fixes: a rule output directory the action leaves read-only (`chmod -R 555 $(RULEDIR)`: a tree, a file, an unresolved symlink output) is made writable for the rename (`rename_output`); a file output that is a link is genuine's: a dangling link `(declared) output 'P' is a dangling symbolic link`, a link to a directory (and a directory: only the first) `is a directory but was not declared as such`, a link to a file published as that file; a FIFO fails the action (genuine blocks reading it); all exit 1 (exit 36 only for a real I/O failure; BuildFinished `sandbox: COPY_OUTPUTS_IO_EXCEPTION`); an unopenable directory or file is changed through an `O_PATH` descriptor. |
| B113 | **fixed** (b112-b114, 2026-12-28; found by corpus-rerun6, 0.5.33; console only, the exit codes match); 1 (examples-bzlmod-03: every failing phase's last line) | fixed (b112-b114) | With `--keep_going`, a dependency in an unresolvable repository (`srcs = ["@emojis//file"]`) ends the build with `ERROR: command succeeded, but there were loading phase errors`; genuine prints `ERROR: command succeeded, but not all targets were analyzed` for it (an analysis failure) and `there were loading phase errors` for a missing target of a loaded package (`//other:nope`) or when both occur. 0.5.20 printed `not all targets were analyzed` for both kinds, 0.5.33 (B106's "missing dependencies are loading errors") `loading phase errors` for both. Repro: "New bugs (corpus-rerun6)" (`/tmp/opencode/w/corpus-rerun6-b113`). **Fix (b112-b114):** `failure_console::loading_root_cause` (a missing target of a loaded package, also through an implicit attribute or a toolchain; a target of a package with errors; a repository that failed to fetch: genuine's LoadingFailedCause) decides the last line; a dependency's NoSuchPackageException (an unresolvable repository, a missing package) is an analysis root cause (MissingEdgeError: AnalysisFailedCause). BuildFinished's detail of such an abort is genuine's (no `no such package 'P': ` prefix, `REPOSITORY_MISSING` / `BUILD_FILE_MISSING`). Genuine capture tests/fixtures/unresolved_repo_deps (`build` and `test`, with and without `--keep_going`: an unknown apparent name, a module the main one does not depend on, both from another module, a canonical name no repository has, a missing package, a missing target, a package with errors; 24 rows). Left, pre-existing and declared there: a canonical name no repository has (B115) and a dependency in a package with errors (B116) keep native's fatal report; the build events' order (B117). |
| B114 | **fixed** (b112-b114, 2026-12-28; found by corpus-rerun6's console comparison; 0.5.20 too); 12 (bazel-skylib, boringssl, flatbuffers, googletest, grpc, protobuf, re2, rules_cc, rules_kotlin, rules_py, rules_python-bzlmod, rules_zig: every command's console) | fixed (b112-b114) | Genuine 9.3.1 warns `WARNING: <root MODULE.bazel>:L:C: The attribute 'compatibility_level' in module() is a no-op and will be removed in a future Bazel release. Please remove it from your MODULE.bazel file.` when the root module sets `compatibility_level` (any value but the default -1), and the same for `max_compatibility_level` in a root `bazel_dep()` (ModuleFileGlobals.java:160-167, 291-298), whenever it evaluates the root module file (every `--batch` command of the corpus; not a warm server's repeat); bazel-rs prints neither. Console only. **Fix (b112-b114):** the MODULE evaluator collects both warnings for the root module (include()d segments too; at the call's left parenthesis, through `--attempt_to_print_relative_paths`) and reports them once the root module file ran (ModuleFileFunction.execModuleFile :686-688): after its print()s, before resolution's `--check_direct_dependencies` warnings, not when the file fails; a snapshot hit replays them like the DEBUG lines. Genuine capture tests/fixtures/compatibility_level_warning (docs/MODULE_OVERRIDES.md "No-op compatibility attributes"). |
| B115 | **fixed** (b115-b120, 2026-12-28; found by b112-b114's B113 capture; not seen in the corpus) | fixed (b115-b120) | A dependency on a canonical repository name no repository has (`srcs = ["@@nonexistent+//:file"]`) ends on native's fatal path: `bazel-rs: unknown canonical repository @@nonexistent+; extension repository not materialized or module not selected` (exit 1; with `--keep_going` that text as one `ERROR:` line in place of genuine's two events, and no `Analysis failed`). Genuine 9.3.1: `ERROR: no such package '@@nonexistent+//': The repository '@@nonexistent+' could not be resolved: Repository '@@nonexistent+' is not defined`, the same `… and referenced by '//:unknown_canonical'` at the rule, `ERROR: Analysis of target '//:unknown_canonical' failed; build aborted: Analysis failed` (BuildFinished: `REPOSITORY_MISSING`), exit 1; `--keep_going`: `Analysis failed`, `not all targets were analyzed`. Repro: tests/fixtures/unresolved_repo_deps `//:unknown_canonical` (rows `build_unknown_canonical`, `build_unknown_canonical_kg`, declared in tests/unresolved_repo_deps.rs). Fix direction: the package lookup of a canonical repository that `repository_defined` rejects reports PackageLookupFunction's NoSuchPackageException, like an unresolvable apparent name (`crate::label::unresolvable_package_message`). **Fix (b115-b120):** a package lookup in a canonical repository that `repository_defined` rejects reports PackageLookupFunction's NoSuchPackageException (`package::undefined_repository_message`: `no such package '@@R//P': The repository '@@R' could not be resolved: Repository '@@R' is not defined`), an AnalysisFailedCause like an unresolvable apparent name. Rows `build_unknown_canonical`, `_kg` compared in full. |
| B116 | **fixed** (b115-b120, 2026-12-28; found by b112-b114's B113 capture; not seen in the corpus) | fixed (b115-b120) | A dependency on a target of a package with errors (`broken/BUILD.bazel` declares `x`, then `fail("broken package")`) ends on native's fatal path without `--keep_going`: `bazel-rs: Traceback …` in starlark-rust's format with native's `Supported rules: …` note; with `--keep_going` the traceback is an `ERROR:` without genuine's edge event, no `Analysis failed`, and the last line is `not all targets were analyzed`. Genuine 9.3.1: `ERROR: Traceback (most recent call last): File "<WS>/broken/BUILD.bazel", line 8, column 5, in <toplevel> … Error in fail: broken package`, `ERROR: <WS>/BUILD.bazel:71:8: Target '//broken:x' contains an error and its package is in error and referenced by '//:broken_pkg'`, `Analysis of target '//:broken_pkg' failed; build aborted: Analysis failed`; `--keep_going`: `Analysis failed` and `there were loading phase errors` (TargetProducer's LoadingFailedCause; `crate::failure_console::loading_root_cause` already classifies genuine's event). Repro: tests/fixtures/unresolved_repo_deps `//:broken_pkg` (rows `build_broken_pkg`, `build_broken_pkg_kg`, declared). Related: KEEP_GOING.md's divergence that a package with errors contributes no targets. **Fix (b115-b120):** the loader keeps the partial package of a BUILD file that failed (the targets declared before the error, `package::package_in_error`); phase 1's missing edge to it reports the package's errors, then TargetProducer's `Target 'L' contains an error and its package is in error and referenced by 'R'` (a LoadingFailedCause), or Package.getTarget's `no such target` event and edge for a target the file never declared (new rows `*_broken_pkg_missing`), off the fatal path; `failure_console::missing_edge` knows the event. Declared: the package's own traceback stays starlark-rust's (rows compared from the edge event on, as tests/fatal_console.rs's macro rows). |
| B117 | **fixed** (b115-b120, 2026-12-28; found by b112-b114's B113 capture; not seen in the corpus) | fixed (b115-b120) | Build events of an analysis failure: native posts the requested targets' aborted TargetConfigured (`ANALYSIS_FAILURE`) after BuildFinished, among the events the end aborts (clearAnnouncedEvents), and posts no aborted root-cause events; genuine posts the TargetConfigured abort before BuildFinished and aborts the root cause's `unconfiguredLabel` (`INCOMPLETE`) after it. `build //:missing_target` (a missing target of another package): genuine's stream from BuildFinished on is `buildFinished, unconfiguredLabel //other:nope (aborted), buildToolLogs, buildMetrics`, native's `buildFinished, targetConfigured //:missing_target (aborted), buildToolLogs, buildMetrics`; for an unresolvable repository genuine has no event between BuildFinished and BuildToolLogs. The sorted event sets agree (tests/fatal_console.rs and tests/unresolved_repo_deps.rs compare them without the root-cause ids; neither receipt records the order). Repro: tests/fixtures/unresolved_repo_deps with test_dep_failure's `bep_order` capture added. **Fix (b115-b120):** the failed targets' TargetConfigured aborts post before BuildFinished, each with its own root causes as children (`bep::post_analysis_failures`, causes recorded by phase 1's missing edges with their events, `bep::note_root_cause`; a `--keep_going` target's are those its error reports, `bep::note_failed_target`: a shared cause under every target it fails, as genuine, the stream linear in targets and causes, tests/bep_root_causes.rs): an AnalysisFailedCause's `configuredLabel` (in the referencing rule's configuration) aborted `ANALYSIS_FAILURE` with its NoSuchPackage message, once and only when a posted TargetConfigured names it, a LoadingFailedCause's `unconfiguredLabel` aborted at the end (`INCOMPLETE` by `build` without `--keep_going`, else no reason). tests/fixtures/unresolved_repo_deps recaptured with `bep_order` and `children` (37 rows); the replay compares root-cause events and children where a receipt records them (docs/BEP.md "Failed builds"). |
| B118 | **fixed** (b115-b120, 2026-12-28; found by b112-b114's B114 capture; not seen in the corpus) | fixed (b115-b120) | `query --check_direct_dependencies=error` with a direct dependency the resolution changed prints genuine's `ERROR: For repository 'regdep', the root module requires module version regdep@1.0, but got regdep@2.0 …` but the query succeeds (exit 0, its result on stdout); genuine 9.3.1 then prints `ERROR: Error computing the main repository mapping: Direct dependency check failed.` and exits 48 without a result. Repro: tests/fixtures/compatibility_level_warning, row `query_error` (declared in tests/compatibility_level_warning.rs: compared up to the check's ERROR). **Fix (b115-b120):** `RepositorySet::check_root_direct_deps` resolves the module graph at startup for every command that computes the main repository mapping (`build`, `test`, `run`, `coverage`, `query`, `cquery`, `aquery`, `fetch`) when the check is on and the root module has dependencies, and reports the check's failure as `ERROR: Error computing the main repository mapping: Direct dependency check failed.`, exit 48 (`build` and `cquery` printed `ERROR: Direct dependency check failed.`; `mod` keeps it, exit 37). Rows `query_error`, `query_mainonly_error`, `build_mainonly_error`, `cquery_mainonly_error` compared in full. NATIVE_BOUNDARY, kept lazy (docs/RC_OPTIONS.md): a `warning` check with a remote registry and `--lockfile_mode=off` (no downloads for a query that does not need the graph), and resolution failures other than the check's (a query of the main repository still succeeds beside a dependency no registry has: tests/repositories.rs, tests/root_module_validation.rs, tests/registry_lockfile.rs pin the lazy profile). With file registries only, the startup resolution fetches `archive_override`/`git_override` modules on a cold cache (genuine too; once, memoized). Declared: genuine's `canonicalize-flags` computes the main repository mapping as well (CanonicalizeCommand.java:173-174), so it prints the check's warnings or fails with exit 48; bazel-rs answers it before reading the rc files, without module resolution. |
| B119 | **fixed** (b115-b120, 2026-12-28; found by b112-b114's B114 capture; not seen in the corpus) | fixed (b115-b120) | A `query` whose loaded BUILD files name no label of another module does not resolve the module graph natively, so `--check_direct_dependencies`'s warnings (`WARNING: For repository 'regdep', the root module requires …`) are missing; genuine 9.3.1 always computes the main repository mapping and prints them (the root module's own warnings, B114, print in both). Repro: tests/fixtures/compatibility_level_warning's workspace with `@dep_a//:MODULE.bazel` removed from `BUILD.bazel`'s `srcs` (the fixture keeps it so that both resolve), `query //:all`. **Fix (b115-b120):** B118's startup resolution. Cost: none where the graph is resolved anyway — a remote registry with a lockfile (the default BCR: ~/code) already resolves at startup, every build resolves it for toolchains, a loading phase of more than one package before its workers; a snapshot hit returns before it. Otherwise (a file registry or `--lockfile_mode=off`, a query of one package naming no other module) the resolution genuine does too: 11 → 37 ms for the fixture's `query //:all` (release, builtin module profile). Row `query_mainonly`. |
| B120 | **fixed** (b115-b120, 2026-12-28; found by the 0.5.34 canary; not seen in the corpus) | fixed (b115-b120) | Without `--keep_going`, a build of two targets one of which depends on an unresolvable repository (`bazel build //:ok //:unknown_repo`) printed `Target //:ok failed to build` and `Use --verbose_failures to see the command lines of failed build steps.` before the abort; genuine 9.3.1 prints neither for any missing dependency (an unresolvable repository, a missing package or target, a canonical name, a target of a package with errors): the dependency fails while Skymeld resolves it, before the other requested targets were configured, so they have no build result and their TargetConfigured stays announced (aborted at the end: `INCOMPLETE` by `build`, no reason by `test`). B106's "configured beside" model (`AnalysisFailure::configured`) counted every other requested target as configured. **Fix (b115-b120):** a missing-edge failure (`failure_console::missing_edge`) leaves the others `unconfigured` (announced by the Pattern's expansion, `bep::EarlyFailure::unconfigured`, aborted at the end). Genuine capture tests/fixtures/unresolved_repo_deps rows `build_two_*`, `test_two_unknown_repo`, `test_two_missing_target`. |
| B121 | **fixed** (b121-b123, 2026-12-29; found by b115-b120's B117 review capture; not seen in the corpus) | fixed (b121-b123) | With `--keep_going`, a rule with several missing dependencies (`genrule(name = "lib", srcs = ["//other:nope", "@emojis//file", "//nopkg:file"])`) reports only its first natively (one `… and referenced by '//:lib'` event, one root cause under each target that depends on it); genuine 9.3.1 reports every missing edge of the rule (three events, and the requested targets' TargetConfigured name all three causes). Also a missing target several rules reference: genuine prints its loading event (`<WS>/other/BUILD.bazel: no such target '//other:nope': …`) once, native once per referencing rule. Repro: the BUILD above plus `genrule`s `t1`, `t2` with `srcs = [":lib"]`, `t3` with `srcs = [":lib", "//other:nope2"]`, `u1`, `u2` with `srcs = ["//other:nope"]`, `other/BUILD.bazel` = `exports_files(["x"])`; `build --keep_going //:t1 //:t2 //:t3 //:u1 //:u2`. Fix direction: phase 1 collects every missing edge of a rule before failing it (genuine's ConfiguredTargetFunction reports all of a target's dependency errors), the loading event once per missing target. **Fix (b121-b123):** under `--keep_going` phase 1 collects every missing edge of a rule (`missing_edge_error` per dependency, `after_missing_edges`), still analyzing its other dependencies, and fails the rule with all of them (each a root cause under its targets: their TargetConfigured children match genuine's); `failure_console::events` starts an event at a missing package's own `no such package '…'` line after another edge; `report_keep_going_errors` prints each event once (a `HashSet` of printed events). Without `--keep_going` the first missing edge fails the rule (genuine reports whichever lookup fails first: declared, row `build_multi_missing` exit only). Genuine capture tests/fixtures/unresolved_repo_deps `*multi*` (4 rows, captured twice: the console order varies, compared as a multiset). |
| B122 | **fixed** (b121-b123, 2026-12-29; found by the 0.5.35 canary cn-out49 (c), on ~/code and scratch g110c; cosmetic, the exit codes and last lines match) | fixed (b121-b123) | Under `--keep_going`, a package that does not parse referenced by three packages printed its error pair — the syntax error and `<BUILD>: no such target '…'` — before each of the three `referenced by` lines (9 ERROR lines against genuine's 5); the same for a package whose BUILD file fails (its traceback per referencing rule). B121's mechanism: the package's errors are part of each referencing rule's error. **Fix (b121-b123):** B121's event-wise printing (each event once), also of an event the target pattern phase printed (`//syntax/...` beside the referencing targets printed the syntax error twice, genuine once: row `build_syntax_pattern_kg`). Also: a fail-fast build's BuildFinished detail for a dependency on such a package names the missing target's NoSuchTargetException (`no such target '//syntax:x': …`, `TARGET_MISSING`), not the package's syntax error (`failure_console::analysis_failure_detail`: a dependency's missing edge's own message). Genuine capture tests/fixtures/unresolved_repo_deps `*_three*` (3 rows; without `--keep_going` genuine stops at `//refs/b:g`, its evaluation race, native at `//refs/a:g`: compared with the two exchanged). |
| B123 | **fixed** (b121-b123, 2026-12-29; the docs/BEP.md known gap, and the 0.5.35 canary cn-out49 (d)) | fixed (b121-b123) | Build events: (a) a target that failed by its own rule error (a rule implementation's `fail()`) named no root cause; genuine's ConfiguredValueCreationException names the target itself, an AnalysisFailedCause: its `configuredLabel` (with configuration) aborted `ANALYSIS_FAILURE` with the error as description, before the TargetConfigured aborts naming it, also under every target depending on it. (b) genuine posts two failed actions' ActionExecuted events before the targets' TargetComplete events, native posted each failed action with its target (and successful targets' completions in plan order, after every failure). Genuine's order is its timing: a later failure (4 s) follows the completions before it (captured twice each). **Fix (b121-b123):** (a) `bep::note_rule_failure` where phase 2 fails a target (the keep-going `fail_own`, the fail-fast plan loops), a `--keep_going` target's causes the failing rules its failure reaches (`keep_going::State::own_causes`, memoized: linear in the failed keys' edges); the AnalysisFailedCauses are posted before the TargetConfigured aborts. (b) `post_execution` orders the execution events by the actions' recorded end times (a target's completion its last producer's end plus 1 s, docs/BEP.md). Genuine captures tests/fixtures/unresolved_repo_deps `*impl_error*` (3 rows; the rule error's text is starlark-rust's traceback natively: declared, its description not compared) and tests/fixtures/test_dep_failure `build_two_fail_kg`, `build_late_fail_kg` (`exec_order`). Declared: a phase-1 error of the rule's own (visibility, an attribute's) names no root cause natively. Review (S1): a `--keep_going` plan carries its root causes (codec format 15), recorded also without build events, so a snapshot hit streams them like the miss (tests/snapshot.rs); published successful actions (`--build_event_publish_all_actions`) and tests' results and summaries follow the same timing order (genuine captures `build_publish_all_kg`, `test_order`), on the monotonic clock. |
| B33 | **fixed** (path-mapping, 2026-11-25; the native Java actions under `strip`: java-pathmap, 2026-12-01); 3 (protobuf: its target builds; rules_java: its 12 tests pass; rules_py: fails identically, outputs differ only by B34) | fixed (path-mapping, java-pathmap) | protobuf analysis. Fixed on corpus-parity4: symbolic-macro visibility delegation and alias select() keys under `--incompatible_config_setting_private_default_visibility` (5 visibility errors), `declare_file(sibling=)` from another package, per-attribute aspect views of aspects propagating over one attribute (`UpbMinitableCcInfo`/`JavaInfo` on proto_library targets), `Target.actions` of targets merged with aspects and of a rule under test's dependencies, `--dynamic_mode` transitions (rules_fuzzing). Fixed on corpus-parity5: transitions writing `instrumentation_filter` (`generated_sources_not_coverage_instrumented`; the filter is per configuration natively too). Left, an explicit gap: `experimental_output_paths=strip` with `modify_execution_info` (`test_compile_path_mapping`). Genuine's path mapping (PathMappers/StrippingPathMapper) rewrites `bazel-out/<cfg>/` to `bazel-out/cfg/` in the argv of every action with `supports-path-mapping` (or a listed mnemonic) that is not `local`, executes it with its inputs and outputs staged at the mapped paths (a genuine capture: such an action that echoes its argv writes `bazel-out/cfg/bin/...` into its output), keys it with the mapper's GUID and falls back when two inputs collide after mapping. Modelling it needs a mapper in Args expansion (File arguments, map_each roots, some mnemonics' string heuristics), path-rewritten staging and publication, and the key: not cheap, and running such actions unmapped would silently change their outputs. So `--experimental_output_paths=strip` on the command line and a transition writing it failed explicitly, naming path mapping. **Fixed on path-mapping** (docs/PATH_MAPPING.md, genuine capture tests/fixtures/path_mapping): the option is a configuration option; spawns supporting path mapping get mapped command lines (Args values recorded mapped and unmapped, map_each re-run with File attributes reporting mapped paths, the executable, parameter files), `Target.actions` and aquery show them (aquery keys with FOR_FINGERPRINTING and the GUID), execution stages inputs and produces outputs at `bazel-out/cfg/...` and publishes them at their own paths, falls back on colliding inputs with different contents, requires a sandbox, and shares one remote/disk cache entry across configurations (the REAPI digest equals genuine's); `ctx.actions.write` of Args maps too, and `--modify_execution_info` written by a transition is that configuration's. Left then, explicit: the native Javac, Turbine and JavaResourceJar actions (and a mapped `cc_internal.get_link_args` CppLink) failed when they would run mapped. **Fixed on java-pathmap** (docs/PATH_MAPPING.md "Native Java actions"; genuine captures tests/fixtures/java_action_parity `genuine/strip.txt` and tests/fixtures/java_path_mapping): the Java actions' CustomCommandLines map artifacts and paths, and the javacopts and resource strings heuristically; Turbine's and JavaResourceJar's aquery and `Target.actions` argv are mapped, Javac's and JavacTurbine's not (JavaCompileAction.getArguments has no mapper); every key ends with PathMappers.addToFingerprint; each Javac attempt (reduced, fallback) and Turbine/JavaResourceJar spawn runs mapped, and the `.jdeps` is unmapped after the spawn cache stored the spawn's bytes (JavaCompileAction.createFullOutputDeps), so a second configuration's disk cache hits unmap to their own paths; rules_py builds every output identically except B34's wheels. Left, explicit: a mapped `cc_internal.get_link_args` CppLink and other native actions (CppCompile, Genrule) opted in to path mapping |
| B34 | **fixed for sources** (b34-modes, 2026-12-05/06, docs/INPUT_MODES.md), except under `sandboxed` for sources below a sandbox-writable root such as `/tmp` (kept read-only: the corpus on this host, so rules_pkg, rules_py still show it there); repository files' modes: **a known difference by design** (the store stays read-only; rules_python-bzlmod's zipapp); protobuf not rerun | open, 2 (rules_python-bzlmod; rules_pkg `pkg_tar_test` fails, corpus-expand); assessed on corpus-last; corpus-rerun3 (full hashes): 4 (also rules_py's wheels, protobuf's `*_mvn-lib-resources.jar` modes) and mtimes too (rules_pkg's `test-tar-preserve_mtime-True.tar` records the staged blob's mtime, not the checkout's) | `external/other_module+/other_module/pkg/bin_zipapp.zip` differs from genuine's: the same 2,076 entries, 2,059 of them with another mode and 10 a file instead of a symlink. rules_python's zipper (`tools/zipapp/zipper.py`) stores `st_mode` of each input (`os.stat` through the sandbox symlink: genuine's 0664/0644/0775/0755 for source and repository files, set by the checkout's umask and the download, against bazel-rs's read-only store blobs, 0444/0555), and stores an input as a relative symlink when the sandbox symlink's target is itself a relative symlink (10 links of the downloaded Python toolchain, `bin/python3 -> python3.11`, `lib/pkgconfig/python3.pc`; bazel-rs stages their resolved content, so the zip holds the file). Declared symlinks (`_bin.venv/bin/python3`) already match. Options: (1) genuine's modes need writable inodes (hardlinks share the inode's mode), which gives up the read-only blob protection of the store (docs/HARDLINK_STAGING.md): not sound; genuine's own modes also follow the umask, so its zip is not hermetic either. (2) Stage an input that is a relative symlink in an immutable repository tree as an absolute symlink to that tree entry (genuine's view, `readlink(readlink(p))` relative): sound for repository trees only (the workspace is live), but the executor rejects symlink inputs, verifies staged inodes and keys identities by blob, so it touches staging, verification and the REAPI input root: not cheap. Neither implemented. **b34-modes (2026-12-05)**: a capture of what genuine 9.3.1 presents per input kind (tests/fixtures/input_modes: sources are symlinks to the live file with its own mode and mtime, also through `actions.symlink` aliases and in tool runfiles; repository files show the rule's modes; generated and tree files 0555 on both) led to a third option, implemented: a source whose mtime is at least 2 s old is staged as an absolute symlink to the live file (no store file is staged, so the store's read-only protection is untouched), verified at staging (size, mode, digest) and checked after the process like a repository tree link (a write fails the action with `input dependency ... was modified during execution.`); a just-modified source keeps blob staging. tests/input_modes.rs: every source's mode, mtime and copies, and a tar and a zip of the sources byte for byte, equal genuine's. Left (docs/INPUT_MODES.md, for a decision): repository files' modes (the sealed trees' 0444/0555; genuine's need writable tree files) and relative links in repository trees (2,053 + 10 of rules_python-bzlmod's zipapp entries, all from the toolchain and pip repositories) |
| B94 | **fixed** (parity-b95, 2026-12-02; found by corpus-rerun3, 0.5.1 too) | fixed (parity-b95): in a coverage configuration test rules' late-bound `:coverage_report_generator` and `configuration_field("coverage", "output_generator")` defaults are dependency edges, analyzed like genuine's (`@remote_coverage_tools//:Main`, a rules_java java_binary, and the Java toolchains: fetched like genuine; the native coverage output generator still runs); genuine capture tests/fixtures/repo_mapping_implicit_deps `coverage_*`; rules_cc and rules_java match; was open (corpus-rerun3); 2 (rules_cc, rules_java: coverage analysis tests) | `.repo_mapping` of a test under `--collect_code_coverage` lacks the coverage-only implicit dependencies' repositories (`remote_coverage_tools`, `local_config_xcode`, `rules_java+`, `rules_java++toolchains+*`, rules_python's interpreter for cc). Repro: `sh_test` built with `--collect_code_coverage` ("New bugs (corpus-rerun3)") |
| B95 | **fixed** (parity-b95, 2026-12-02; found by corpus-rerun3, 0.5.1 too) | fixed (parity-b95): SkyframeExecutor.getFlagAliases's hard-coded rules_python aliases (version rule, own `flag_alias()` suppresses them, both `--incompatible_remove_ctx_*py_fragment` defaults), exec configurations keep the aliases, `--build_python_zip`/`--python_path`/`--experimental_python_import_all_repositories` are configuration data natively; genuine capture tests/fixtures/py_flag_aliases; aspect-bazel-examples' runfiles manifests match; was open (corpus-rerun3); 1 (aspect-bazel-examples: `cli_bin`'s runfiles; any rules_python ≥ 1.7 build setting the options) | Bazel 9's hard-coded Python flag aliases (SkyframeExecutor.java `PY_FLAG_ALIASES`/`BAZEL_PY_FLAG_ALIASES`, getFlagAliases): for a resolved rules_python newer than 1.6.100 whose MODULE.bazel defines no `flag_alias()`, genuine rewrites `--incompatible_default_to_explicit_init_py`, `--build_python_zip`, `--python_path` and `--experimental_python_import_all_repositories` to `@rules_python//python/config_settings:…`, which rules_python reads when `ctx.fragments.py` is removed (the Bazel 9 default). bazel-rs routes only `flag_alias()` definitions, so `--incompatible_default_to_explicit_init_py` has no effect and every `py_binary` gets `__init__.py` files. Repro in "New bugs (corpus-rerun3)" |
| B93 | **fixed** (parity-b95, 2026-12-02; found by corpus-rerun3, 0.5.1 too) | fixed (parity-b95): a native rule's fixed private prerequisites (`$genrule_setup`, config_feature_flag's allowlist) count as transitive repositories; genuine capture tests/fixtures/repo_mapping_implicit_deps; protobuf `php/build_extension.repo_mapping` matches; was open (corpus-rerun3); 1 (protobuf `php/build_extension.repo_mapping`) | `.repo_mapping` of a target depending on a genrule (its label or its output) lacks `bazel_tools`: the genrule's implicit `@bazel_tools//tools/genrule` dependencies are a transitive package in genuine (visible when bazel_tools sees the root module, i.e. the root is one of its dependencies). Repro in "New bugs (corpus-rerun3)" |
| B92 | **fixed** (parity-b95, 2026-12-02; found by corpus-rerun3, 0.5.1 too) | fixed (parity-b95): genquery `buildfiles()` names a loaded `.bzl`'s package BUILD file only for a package in the scope (GenQueryPackageProvider); genuine capture tests/fixtures/genquery `qf`; rules_kotlin `dep_hygiene_tests_loadgraph` matches; was open (corpus-rerun3); 1 (rules_kotlin `dep_hygiene_tests_loadgraph`, its test passes) | genquery `buildfiles()` keeps the BUILD file of a package that only provides a loaded `.bzl` (genuine's genquery drops it; `query` lists it on both). Repro in "New bugs (corpus-rerun3)" |
| B97 | **fixed** (parity-b96, 2026-12-08; found by its aspect-bazel-examples rerun) | fixed (parity-b96): a repository tree file or live source whose change time alone moved while it was hashed (another action's tool linked it) is read again while its inode, size, mtime and mode stay (docs/INPUT_MODES.md); repro below; was open; 1 (aspect-bazel-examples: `@rules_oci++oci+ubuntu_linux_amd64` layout, both configurations) | Flaky `input dependency external/rules_oci++oci+ubuntu_linux_amd64/blobs/sha256/de44b265… was modified during execution.` (or `input '…' changed while it was being read`): rules_oci's oci_pull layout is a bazel_lib `copy_to_directory(hardlink = "on")`; built in two configurations at once (the image and its platform-transitioned copy), one action's tool links the 30 MB layer while the other hashes it, which moves its change time, part of a tree file's digest key. Repro: `oci.pull(name = "ubuntu", …, platforms = ["linux/amd64"])` and a filegroup over `@ubuntu_linux_amd64` plus a `platform_transition_filegroup` of it; 4 of 6 builds with the action cache removed failed under 0.5.13, 0 of 8 after the fix |
| B96 | **fixed** (parity-b96, 2026-12-08; known since path-mapping; numbered by corpus-rerun3) | fixed (parity-b96): an action's repr is AbstractAction.prettyPrint, `action 'DESCRIPTION'` with describe() (the progress message with `%{label}`/`%{output}`/`%{input}` replaced, ` [for tool]` in an exec configuration, else the mnemonic's default), RunfilesTreeAction's `runfiles for LABEL`; genuine capture tests/fixtures/action_repr; was open; 1 (protobuf `//bazel/tests:test_compile_override_progress_message`) | `repr()` of a `Target.actions` action is `action 'MNEMONIC'`; genuine prints the action's progress message |
| B67 | 1 (rules_java: 4 tests at 0.5.1, 1 on main after it; 1 in the path-mapping run) | **fixed** (parity-b83, 2026-11-26; rules_java's 321 tests pass) | Starlark transitions on Java options: `experimental_strict_java_deps`, `java_header_compilation`, `use_ijars`, `java_deps`, `experimental_one_version_enforcement`, `one_version_enforcement_on_java_tests`, `incompatible_disallow_java_import_exports`, `java_launcher` and `host_java_launcher` are configuration options now (docs/CONFIGURATION.md; tests/fixtures/java_transition_options). `experimental_java_classpath` (the native Javac/JavacTurbine classpath modes) and `experimental_run_android_lint_on_java_rules` too, and `java_common.compile` under coverage instruments only what shouldInstrumentJar selects (parity-small; tests/fixtures/java_classpath_options). `experimental_output_paths` (12) is modelled since path-mapping (B33). Fixed on parity-b83: a testing aspect reading `ctx.var` in a configuration whose target platform was not resolved yet (`rule implementation needs the target platform`; `test_strict_java_deps_error`): an aspect application analyzed on the coordinator whose prepare saw the platform deferred resolves it at its turn and is analyzed again, as a rule's commit does (docs/PARALLEL_ANALYSIS.md; tests/fixtures/corpus_parity7 `aspectvar/`) |
| B78 | **open**; 1 (aspect-bazel-examples: 2,587 outputs, 5 tests) | **fixed** (b78-external, 2026-12-03): the executor binds every repository a spawn stages by canonical name beside the published trees (`<store>/<name>` → its tree) before the spawn runs, so a repository file's resolved path has its siblings beside it as genuine's `<output_base>/external` (docs/REPOSITORY_SIBLING_NAMES.md; genuine capture tests/fixtures/realpath_siblings: input at its relative and absolute path, from a subdirectory, tool and test runfiles, standalone and sandboxed); aspect-bazel-examples builds every output; concurrent commands sharing a cache that bind one canonical name to different trees: a spawn whose names were rebound while it ran keeps its result for its command but persists it nowhere (action, disk, remote cache, test results; oracle review); was open (corpus2-rest); 1 (aspect-bazel-examples, 2,587 outputs, 5 tests) | a repository script that finds a sibling repository through its own `realpath` (toolchains_llvm's `cc_wrapper.sh`, run by rules_go's GoStdlib with an absolute path: `realpath`, `dirname` twice, then the sibling's canonical name) lands in the native repository store, whose directories are content digests: `toolchain_path_prefix=<cache>/repositories/direct/trees/toolchains_llvm++llvm+llvm_toolchain_llvm/`. Genuine's realpath is `<output_base>/external/<repo>/...`, whose siblings are named. Any fix must make the parent of a repository file's real directory hold every repository by canonical name: a staged symlink cannot (realpath resolves it into the store); a per-worktree `external/` of real directories would need hardlink mirrors of whole repositories. Smallest sound-enough design (not implemented): constant links `direct/trees/<canonical name>` → `../../external/<canonical name>` (the repository's slot, docs/REPOSITORY_SLOTS.md, which already binds names cache-wide), created with the slot; it covers repositories with slots (module extension and builtin ones, toolchains_llvm's), inherits the slots' cache-wide binding (two worktrees using different versions of one canonical repository at once could see each other's), and needs the store's directory scans and the GC to skip non-digest entries |
| B47 | **open**; 1 (rules_jvm_external-simple; genuine fails too) | open, 1 (rules_jvm_external-simple; genuine fails too, no Android SDK) | rules_android's `android_split_transition` reads `//command_line_option:Android configuration distinguisher`: "transition inputs ... do not correspond to valid settings" (an unmodelled Android native option) |
| B82 | **open**; 1 (flatbuffers; genuine fails too) | open (corpus-rerun2); 1 (flatbuffers; genuine fails too); error reporting | a BUILD file whose first `load` fails (an unknown repository) and whose second names a repository whose fetch fails: genuine evaluates every load of the file and reports both failures (the fetch's and `error loading package 'pkg': …`); bazel-rs stops at the first failing load (reported without genuine's `error loading package` prefix) and never fetches the second repository. flatbuffers' `ts/BUILD.bazel` (`@aspect_rules_ts`, then `@flatbuffers_npm`, whose rules_js `verify_node_modules_ignored` check fails). Exit codes match |
| B83 | — (found by path-mapping) | **fixed** (parity-b83, 2026-11-26) | a repository rule that leaves `REPO.bazel` as a symlink (or anything but a regular file): repository_store's boundary check (`ensure_boundary`, src/repository_store.rs) inspects it without following the link and then fails `ERROR: cannot create REPO.bazel: File exists (os error 17)`; genuine's isValidRepoRoot follows it. Repro: `r = use_repo_rule("//:r.bzl", "r")`, `r(name = "rr")` with a rule doing `rctx.file("real", "")`, `rctx.symlink("real", "REPO.bazel")` and a `BUILD.bazel` with `filegroup(name = "t")`; `build @rr//:t` (genuine 9.3.1 builds it, checked). Not path mapping: the same with `--experimental_output_paths=off` | Fixed on parity-b83: the boundary check follows links like isValidRepoRoot (`Path.exists()`; a dangling `REPO.bazel` link gets the empty file created at its target, as genuine's createEmptyFile does), and a `REPO.bazel` or `.bazelignore` may link into another repository's published tree, as a BUILD file may (rules_py's llvm-project overlay links every top-level entry of `@llvm-raw`); tests/fixtures/corpus_parity7 `repo/`
| B84 | — (found by path-mapping) | **fixed** (parity-b83, 2026-11-26) | `platform(flags = ...)` (PlatformFunction.java:102-125: a platform's flags apply to the configurations targeting it): `ERROR: platform //py/tests/py-pex-binary:amd64_linux sets flags [--//uv/private/constraints/platform:platform_libc=glibc]: platform-based flags ... are not implemented in the native profile`; the `py_pex_binary` targets then fail `could not resolve the binary's interpreter version from its venv toolchain` (9 analysis errors). Repro: `platform(name = "p", flags = ["--//:s=x"])` with a `string_flag` `//:s` and a target built with `--platforms=//:p` | Fixed on parity-b83 (docs/PLATFORMS.md "Platform flags"): the flags merge into every configuration whose target platform the platform is, created by a Starlark transition, an exec transition or the command line (Starlark flags set or removed at their default, native options by their string conversion, `--define`, allowMultiple lists replaced); genuine capture tests/fixtures/corpus_parity7 `pf/` (the `ST-` output directories match)
| B85 | — (found by parity-b83) | **fixed** (parity-b83, 2026-11-26) | an aspect's `ctx.rule.toolchains` of a base target using automatic exec groups (`--incompatible_auto_exec_groups`, rules_py's `bazel/defaults.bazelrc`) listed no types (`<toolchain_context.resolved_labels: >`), so rules_py's `py_pex_binary` closure aspect found no `@bazel_tools//tools/python:toolchain_type` on its `py_venv` and failed `could not resolve the binary's interpreter version from its venv toolchain` (9 analysis errors). Genuine's AspectContext.getRequestedToolchainTypesLabels/getToolchainTarget (analysis/AspectContext.java:98-135) read the automatic exec groups' contexts for such a target; so does bazel-rs now (tests/fixtures/corpus_parity7 `aegtc/`) |
| B86 | — (found by parity-b83) | **fixed** (parity-b83, 2026-11-26) | an output below a source directory that is a symlink (`output include/__assertion_handler has an unsupported symlink source-tree parent …/libcxx/include`: llvm-project's overlay links `libcxx/include` from `@llvm-raw`; Bazel follows the link for its package-boundary check). bazel-rs now follows such a link in a repository's published tree when it lands in a published tree (its own or another repository's); in the main repository it stays an explicit error (tests/fixtures/corpus_parity7 `output_below_linked_source_directory`) |
| B87 | — (found by parity-b83) | **fixed** (parity-b87, 2026-11-26) | an aspect's private label attribute whose default is a `configuration_field(...)` (protobuf's `bazel_java_proto_aspect`: `_aspect_java_proto_toolchain = configuration_field(fragment = "proto", name = "proto_toolchain_for_java")`) was `None` in bazel-rs (the rule attribute resolves), so rules_py's stardoc `java_proto_library` failed `type 'NoneType' has no operator [](Provider)`. Genuine's DependencyResolutionHelpers.resolveAttribute resolves an aspect's analysis-dependent (`:x`) attribute through resolveLateBoundDefault with the configuration of the target the aspect applies to, whatever the attribute's `cfg` (a genuine capture: a `cfg = "exec"` one too, and a base target behind a transition sees its own configuration's value). Phase 1 and the aspect planning now use the aspect with its resolvable late-bound defaults resolved there (`crate::late_bound::configured_aspect`); such attributes skip the visibility check (CommonPrerequisiteValidator). An unresolvable field (not in crate::late_bound) stays `None` as before. tests/fixtures/corpus_parity7 `lbaspect/` |
| B88 | — (found by parity-b83) | **fixed** (parity-b87, 2026-11-26) | the `_solib_k8` directory of a shared library in an external repository: genuine links `@python_3_13//:libpython`'s `lib/libpython3.13.so` at `_solib_k8/_U_A_A+python_Uinterpreters+python_U3_U13_Ux86_U64_Uunknown_Ulinux_Ugnu_S_S_Clibpython___Ulib/`, bazel-rs linked it at `…___Uexternal_S+python_Uinterpreters+…_Slib/`: SolibSymlinkAction mangles Artifact.getRootRelativePath, which for a source file of an external repository drops `external/<repo>` (SourceArtifact.getRootRelativePath: its source root is the repository's directory); bazel-rs mangled the execution path. tests/fixtures/cc_compile `extuser/`, `extlib/` (genuine aquery `genuine_aquery_extlib.txt`: a `new_local_repository` cc_library with a prebuilt `.so` in `srcs`; the binary runs) |
| B89 | — (found by parity-b87) | **fixed** (snap-miss, 2026-11-30); no corpus project | a repository whose BUILD file is a symlink into the main repository's source tree: `new_local_repository(name = "r", path = "…", build_file = "//pkg:r.BUILD")` (bazel_tools' local.bzl does `rctx.symlink(rctx.attr.build_file, "BUILD.bazel")`) fails `bazel-rs: build file <cache>/repositories/direct/trees/<hash>/BUILD.bazel resolves outside workspace <same tree>` (crate::workspace::find_build_file accepts a link into the repository's own tree or another repository's published tree only, B83/sv-elab); genuine reads the BUILD file through the link (checked with 9.3.1). `build_file_content` works. Fixed on snap-miss: a published store tree's BUILD file may resolve into the main repository (outside the cache; `crate::workspace::in_main_repository`). The package's READ follows the link — the main-repository file's bytes and stat key, plus the link's LSTAT — and the analysis snapshot keeps observations at or below a link of a verified tree (`per_tree_summary`), so an edit of the file misses (`READ …/trees/<id>/BUILD.bazel: content changed`; incremental analysis falls back to the full one: the path is inside the cache) and the package loads again, as genuine's. tests/fixtures/linked_build_file (genuine capture: build and query, the file edited, build and query again; natively also the hits between and a verify run) |
| B90 | — (found by parity-b87) | **fixed** (parity-b87, 2026-11-26) | rules_py's 3 `.repo_mapping` hash differences (`py-venv-multi-exec:test_data_beta`, `test_runfiles_mapping_data`, `py-pex-binary:test__print_modules_scie`): genuine lists `rules_license+,bazel_tools,bazel_tools`. Their `select()` keys reach bazel_skylib's `//lib:always_true` (an alias with a configurable `actual`) whose package's `default_applicable_licenses` (`package_metadata`, a no-config edge) is `//:license` over `@rules_license//licenses/spdx:Apache-2.0`; genuine analyzes a select() key with its package_metadata edges, so those packages are the dependent's transitive packages. bazel-rs's static walk of select-key prerequisites (B62) skipped a walked rule's package metadata, a native rule's no-config edges contributed only their own repository, and a prepare computed ahead of its turn read the keys' planned repositories before they were published (select() keys are no dependency edges; nondeterministic manifests). Now: the walk adds the package metadata targets' planned repositories of a walked config_setting/alias (not of a constraint or platform: genuine excludes a constraint_value's), native no-config edges read their targets in the no-config configuration, and the merge buffer and the pipeline's ahead prepares (Starlark and native) wait for the keys those reads name. tests/fixtures/repo_mapping_closure `from_metadata_*` |
| B91 | — (found by parity-b87) | **fixed** (parity-b87, 2026-11-26) | rules_py's `py/defs.doc_extract.binaryproto` (stardoc's extract of `py_pex_binary`, a symbolic macro with `inherit_attrs`): genuine documents the inherited built-in `toolchains` and `target_compatible_with` attributes with their required providers (`TemplateVariableInfo`, `ConstraintValueInfo`, origin `<native>`; BaseRuleClasses.java:328-361, StarlarkRuleClassFunctions.java:165-189), bazel-rs without (the native built-in attribute table carries no providers). The macro's inherited native attributes now carry them. tests/fixtures/starlark_doc_extract `inherit/` (genuine capture) |
| B81 | open; not exercised | open (parity-small); no project | a REPO.bazel that exists but cannot be read (a directory, an unreadable file): genuine `build` reports `ERROR: error reading REPO.bazel file at <path>` with the failed build's summary (exit 1) and `query` `ERROR: Target parsing failed due to unexpected exception: error reading REPO.bazel file at <path>` (exit 7); bazel-rs prints the same message as `bazel-rs: …` without the summary and exits 1 for both (genuine 9.3.1 scratch capture). The message itself matches (no cause; bazel-rs names the cause of a descriptor exhaustion only, crate::workspace::repo_file_read_error) |
| B72 | fixed (aspect-bazel-examples analyzes) | fixed (corpus2-quick); 1 (aspect-bazel-examples) | native host budgets (100,000 nodes / 64 MiB weighted bytes) on module metadata Bazel bounds nowhere: the direct repository catalog (every direct repository's complete mapping is charged; a large root module exceeded it, and every load needing a repository mapping failed with `host preparation node limit exceeded`) and an extension-generated repository's recorded attributes (`repository @@…: host preparation node limit exceeded`). Both are unbounded now (depth and overflow still fail); the innate `use_repo_rule` group keeps its deliberate per-group profile |
| B73 | not exercised | fixed (corpus2-rest); every project with a broken MODULE.bazel; exit code only | a module resolution failure (a root or dependency MODULE.bazel that fails, a missing `include()`, a module no registry has, an unparsable MODULE.bazel.lock or, under `--lockfile_mode=error`, an old one or a missing registry checksum) exits 48 like Bazel (ExitCode.EXTERNAL_DEPS_ERROR) in every command that computes the main repository mapping, `fetch` included (it reported `Fetching some target dependencies failed`, exit 2); 37 in `mod` and for a `local_path_override` whose directory does not exist (the override repository's fetch failure); crate::exit_code::module_failure, genuine matrix tests/fixtures/module_failure_exit_codes |
| B80 | not exercised (`mod` not run) | fixed (parity-small); `mod` only | `mod graph` (and the other inspecting subcommands) evaluates every module extension in Bazel (BazelModuleInspectorFunction) and fails with `Results may be incomplete as N extension(s) failed.`, exit 2, when one fails (a failing implementation, a missing extension `.bzl`, an imported repository the extension does not generate); bazel-rs evaluated none for `mod graph` and exited 0. Every subcommand but `dump_repo_mapping` and `tidy` now evaluates (or reuses from the lockfile) every extension first, reports each failure and fails with exit 2 after its output (tests/fixtures/module_failure_exit_codes' `mod graph` rows pinned; docs/MOD_COMMAND.md) |
| B74 | fixed (rules_foreign_cc-examples' meson outputs) | fixed (corpus2-quick); 1 (rules_foreign_cc-examples, meson) | `ctx.actions.declare_file("lib///introspect.json")` failed as an invalid target name; Bazel normalizes the path (PathFragment.create: empty and `.` segments, `..`) |
| B75 | not exercised (rules_py stops at `strip`; exercised since path-mapping, no recurrence) | fixed (corpus2-quick); 1 (rules_py, behind B59's `strip`) | a list-typed attribute rejected a dict (bazel_env.bzl's `toolchain_targets = {}`); Type.ListType.convert takes any Iterable (a dict's keys, a set's elements) |
| B76 | fixed (aspect-bazel-examples) | fixed (corpus2-quick); 1 (aspect-bazel-examples) | a glob exclusion with an empty segment (`exclude = ["dist/"]`) failed as an invalid pattern; Bazel never validates exclusions (UnixGlob.removeExcludes), such a pattern matches nothing |
| B77 | fixed (`//tools:bazel_env` builds) | fixed (corpus2-quick); 1 (aspect-bazel-examples `//tools:bazel_env`) | Starlark transitions on `--host_cpu` and `--platform_suffix` (bazel_env.bzl's `_flip_output_dir`) were not modelled |
| B79 | fixed (`//tools:bazel_env` builds) | fixed (corpus2-rest); 1 (aspect-bazel-examples `//tools:bazel_env`) | two aspect-planning gaps behind bazel_env.bzl. (1) An aspect's `ctx.rule.attr` of a Starlark-transition attribute that declares aspects (`_toolchain.target`, `cfg = _flip_output_dir, aspects = [_extract_toolchain_info]`) is the attribute's aspect view; the application inserted it under the plain transition key only (`attribute target: dependency … was not resolved`). (2) A top-level aspect (rules_mypy's `--aspects`) on a target whose rule transition is not idempotent (`_bazel_env_rule`'s `cfg = _flip_output_dir`) was keyed by the delegate's configuration with `shouldApplyRuleTransition` true, a key nothing was analyzed under: its exec edges fell back to the target configuration (`internal analysis order error: …function_transition_allowlist`). Phase 1 and the plan key the application by the delegate's own key now. Genuine fixture tests/fixtures/aspect_transition_attribute |
| B59 | fixed except `strip` (aspect-bazel-examples, bb-storage, grpc start; rules_py: B33, modelled since path-mapping) | fixed (corpus2-quick) except `strip`; 4 (aspect-bazel-examples, bb-storage, grpc, rules_py) | rc options rejected at startup. `--client_env` (crate::client_env: rc values under the process environment, command-line values over it), `--macos_minimum_os`/`--host_macos_minimum_os`, `--protocopt` and `--noincompatible_enable_proto_toolchain_resolution` are modelled (docs/RC_OPTIONS.md; tests/fixtures/corpus2_quick). `--experimental_output_paths=strip` stays the explicit path-mapping gap (B33, corpus-last), so rules_py still stops at startup |
| B60 | fixed (rules_lint-python's tests match) | fixed (corpus2-quick); 2 (rules_py, rules_lint-python) | `config.string(allow_multiple = True)`: repeated values accumulate into a list, `[default]` by default, config_setting matches an element, transitions must set a list and always stay in the configuration (genuine compares with the default wrapped twice) (docs/BUILD_SETTINGS.md) |
| B61 | fixed (rules_rust-proto identical) | fixed (aspect-actions) | `Target.actions` read by an aspect outside analysis tests (rules_rust `rust_analyzer_aspect` on prost's toolchain attributes): the "not kept" marker. Every Starlark rule target not inspected by an analysis test now holds a lazy marker; an analysis (aspect application or rule implementation) that reads it before it is filled ends with an internal sentinel, and the coordinator analyzes that target again with its views kept, fills the marker and runs the reader again (docs/ANALYSIS_TESTS.md, "Target.actions"; tests/fixtures/aspect_target_actions). ~/code `build --nobuild //src/...`: +7–8.5 MB retained (3,758 → 3,765 MB), peak RSS unchanged. Left, explicit: the merged target of an aspect application whose actions were not kept (an aspect reading the `target` of a required aspect that registered actions) has no `actions` field |
| B62 | fixed (rules_rust-all_crate_deps, rules_lint-shell identical; no `.repo_mapping` difference) | fixed (corpus2-rest: select() keys; aspect-actions: aspect dependencies) | `.repo_mapping` missed the repositories of a select() key's config_setting dependencies: a config_setting's `constraint_values` and `flag_values` keys, a constraint_value's `constraint_setting`, a platform's constraints and parents, an alias's `actual` (not dependency edges of those native rules, and a select() key is looked up before its dependent is configured) are walked over their loaded packages now (`Engine::prerequisite_repositories_in`; rules_rust-all_crate_deps' manifest identical; tests/fixtures/repo_mapping_closure `from_constraint`). The packages of an attribute aspect's dependencies — its own attributes, its resolved toolchains, the applications it propagates to — are a dependent's transitive packages too: each application carries its transitive repositories with its providers (crate::aspect_repositories, docs/ASPECTS.md) and a Starlark rule's prepare adds those of its aspect-applied edges (rules_lint's `shellcheck_test`: its lint aspect's `shellcheck_bin`, `.shellcheckrc` and the sarif_parser toolchain; rules_lint-shell identical; tests/fixtures/repo_mapping_closure `from_aspect`, `over_aspect`) |
| B63 | fixed (aspect-bazel-examples) | fixed (corpus2-quick); 1 (aspect-bazel-examples) | `include()` in MODULE.bazel: Bazel's syntax check, breadth-first segment reading with its BAD_MODULE messages, in-place evaluation with per-segment bindings, one module-wide tag order (the lockfile usages digest is genuine's), the cycle error, dev includes, the registry-module error (docs/MODULE_INCLUDE.md) |
| B64 | fixed (rules_foreign_cc-examples' 23 tests match) | fixed (corpus2-quick); 1 (rules_foreign_cc-examples) | `ctx.resolve_command`: CommandHelper over `tools`/`label_dict`, exec-path location expansion, Make variables, `/bin/bash -c` argv and the tools' inputs (docs/CTX_SURFACE.md) |
| B65 | fixed (rules_ts-examples identical) | fixed (corpus2-quick); 1 (rules_ts-examples; 8 tests) | `Args` formats a bool as Java's Boolean.toString (`true`/`false`) on the command line and in the action key |
| B66 | fixed (grpc `query //...`: 11,419 labels match) | fixed (frozen-assert); 1 (grpc `query //...`) | query of packages loading a rules_python `pip.parse` hub (gRPC's, 6 Python versions) spun past the 20-minute cap; genuine 10 s. rules_python's `parse_simpleapi_html` walks pypi.org's 49 MB simple index with `find(x, cursor)` and slices, each a scan from the string's start in the vendored starlark: ASCII strings index in O(1) now (docs/STARLARK_VENDOR.md "ASCII strings"). gRPC `query --keep_going //...` with the extension evaluated: 12.8 s; `//src/python/grpcio_tests/tests/status:all` 11.4 s (genuine cold 25 s). The output then lacks 10 of genuine's 11,419 labels: the targets `examples/objective-c/BUILD` defines before its failing `objc_library` (a package with errors; genuine's `--keep_going` query keeps them; fixed on frozen-followups, docs/QUERY.md "Packages with errors") |
| B68 | fixed (grpc `//:all` identical) | fixed (corpus2-quick); 1 (grpc) | `--compiler`/`--host_compiler` are configuration options (config_setting, transitions, the exec func `compiler = host_compiler`) |
| B69 | fixed (bb-storage identical) | fixed (corpus2-rest), 1 (bb-storage) | conflicting `.repo_mapping` actions for a rules_js `*_binary` used as a `js_run_binary` tool: the binary is analyzed in two exec configurations that differ only in `--platforms` (`@platforms//host` and the `--host_platform`, both `host` platforms naming their output directory `k8`), so both register `bazel-out/k8-opt-exec/.../purgecss.repo_mapping`; Bazel shares equal actions, its runfiles support's included. The runfiles support actions are keyed by output path and content now and shared when equal (`ActionKey::native`; tests/fixtures/shared_runfiles_support) |
| B70 | fixed (rules_java) | fixed (corpus2-quick); 1 (rules_java; 1 test) | a Starlark rule's testonly violation under `--allow_analysis_failures` is an `AnalysisFailureInfo` cause with its other prerequisite errors |
| B71 | fixed (rules_pkg's test labels match) | fixed (corpus2-quick); 1 (rules_pkg); cosmetic | the test summary prints the main repository's display form (`@apparent//pkg:t`), kept in the planned tests (snapshot hits too) |
| B53 | resolved (rules_kotlin with `--local_test_jobs=4`: 736.5 / 738.8 s, all 268 tests match) | not a bazel-rs bug (test-exec-speed); 1 (rules_kotlin); `test //...` | rules_kotlin's `test //...` runs 51 nested Bazel integration tests (`//examples:*_test`), each a genuine Bazel 7/8/9 whose server sizes itself to the whole host (64 CPUs) and builds with its own cold caches. One test alone takes the same under both tools (`android_.bazelversion_test` 280 s genuine, 279 s bazel-rs), and so does the batch of 51 at 16 jobs (445 s genuine, 412 s bazel-rs, low outside load). The test environment matches too (env, TEST_TMPDIR layout, limits, cgroup, namespaces, network). Small differences: stdin is /dev/null rather than a closed pipe, NoNewPrivs is set (Landlock), and test-setup.sh got `name` where genuine passes `./name`; that last one is fixed, fixture tests/fixtures/test_exec_env. In the full `test //...`, each tool runs 16 nested servers at once (both tools are scheduled alike). The 64-core machine then reaches a load of about 1,300 and almost stops making new processes, and both tools hit the 30-minute cap (genuine at 244/268 in run3 and run4, bazel-rs at 224/268). Genuine's 772 s in corpus-parity6 was a luckier window. oss_corpus.py now kills the nested servers that outlive a timed-out command: they had kept building for hours and skewed later measurements |
| B54 | fixed (rules_cc: 456 statuses match) | fixed (corpus-rulescc); 1 (rules_cc `//tests/debug_files`) | an aspect over a Starlark rule target that sets `target_compatible_with` (or `exec_compatible_with`) failed with `attribute target_compatible_with: dependency ... was not resolved`: the aspect's `ctx.rule.attr` had no prerequisites of those built-in attributes, which the rule's own analysis has (skylib's `_action_retrieving_aspect` on rules_cc's `dwo_files` targets) |
| B55 | fixed (rules_cc: 456 statuses match) | fixed (corpus-rulescc); 1 (rules_cc `test_wrong_cc_import_definitions_fails`) | `--allow_analysis_failures`: prerequisite validation errors (`target ... does not exist`, `... does not produce any ... files`, misplaced files, missing providers) failed the build instead of becoming the target's `AnalysisFailureInfo` causes (the attribute errors' own messages), and an aspect applied to an errored target ran instead of being the errored aspect with the target's causes (ConfiguredTargetFactory.createAspect, MergedConfiguredTarget.getAnalysisFailures; capture tests/fixtures/corpus_rulescc `prerequisite_failures_allowed`) |
| B56 | fixed (rules_zig's tests match) | fixed (corpus-zig); 1 (rules_zig); 3 analysis tests | a Starlark transition on `//command_line_option:apple_generate_dsym` (rules_zig's `dsym_test_test_4..6` set it through `analysistest.make(config_settings = ...)`) was not a modelled native option, so the three tests were not analyzed. It is a configuration option now (CppOptions.appleGenerateDsym, boolean, default false, not propagated to exec): transitions read and write it, `select()` and the ST- hash see it, and `ctx.fragments.cpp.apple_generate_dsym` reads it, which rules_cc's `configure_features` turns into the `generate_dsym_file` or `no_generate_debug_symbols` feature (tests/fixtures/corpus_zig) |
| B57 | fixed (rules_zig's tests match) | fixed (corpus-zig); 1 (rules_zig); 2 tests | `Target.actions`' `inputs` of a Starlark spawn listed a File `executable` first; rules_zig's `module_binary_test` and `multiple_sources_binary_test` assert that the main source is the first input. Genuine's inputs are a STABLE_ORDER NestedSet: the declared inputs, then the tools, whose transitive sets (an executable's or tool's FilesToRunProvider: its files to build, its `<executable>.runfiles` tree artifact, the executable; a depset) precede the direct Files (a File executable without runfiles, File tools) (SpawnAction.Builder.buildSpawnAction). `Target.actions`, aquery's primary input and print_action use that order now (print_action leaves out the runfiles trees, as SpawnInfo does); the registered inputs, and so the action keys, keep their order (tests/fixtures/corpus_zig) |
| B58 | fixed (rules_zig's outputs compared) | fixed (corpus-zig); 1 (rules_zig); the outputs column | `info` and `clean` rejected `--flag_alias` (and the aliases it defines) from the inherited `build` rc options as an unsupported option, so the corpus read no `bazel-rs info bazel-bin` for rules_zig (its `.bazelrc.flags`). Every command with CoreOptions parses it (OptionsParser.withAliasFlag): the first parsing pass now checks the definitions and rewrites the aliases for every command (tests/fixtures/corpus_zig) |
| B13c | fixed (rules_zig) | fixed (b13c); 1 (rules_zig) | one toolchain implementation for two execution platforms in one configuration (ConfiguredTargetKey.executionPlatformLabel) ended the command; the key carries the execution platform of toolchain dependencies now (design and soundness below) |
| B32 | fixed (rules_cc: 456 statuses match) | fixed (corpus-last); 1 (rules_cc's own tests: all 456 statuses match) | rules_cc's own analysis tests. Fixed on corpus-parity4: `--fission`, `--build_test_dwp`, `--legacy_whole_archive`, `--incompatible_remove_legacy_whole_archive` are configuration options and `--dynamic_mode` is transitionable; a fission compile's `.dwo` is declared where genuine declares it. Fixed on corpus-parity5: `cc_internal.freeze` is Bazel's shallow immutable copy (the vendored starlark's immutable list/dict that is not frozen yet, docs/DEPSETS.md; the 38 thin-LTO and linkstamp targets), `create_header_info_with_deps` adds the merged deps' headers (cc_import's `direct_public_headers`), a toolchain's `artifact_name_pattern` applies (mingw/msvc dll names), `objc.target_should_alwayslink` of an explicit `alwayslink`, map_each's `must be declared by a top-level def statement` error, structs/providers with frozen list fields are hashable, and transitions on `instrumentation_filter`, `save_temps`, `start_end_lib`, `interface_shared_objects`, `process_headers_in_dependencies` (tests/fixtures/corpus_parity5). Fixed on corpus-rulescc (tests/fixtures/corpus_rulescc, tests/cc_compile.rs `thin_lto_actions_match_genuine`, `linkstamp_compiles_match_genuine`, `fdo_profiles_match_genuine`; 346 → 387 → 441 → 451): the ThinLTO backends (`cc_internal.create_lto_backend_action`, LtoBackendAction's argv, progress message and computeKey; `collect_per_file_lto_backend_opts`; `wrap_link_actions(sharable_artifacts = True)`), the shareable linkstamp compile, any `cc_internal.freeze` copy in a depset element (LtoCompilationContextInfo's BitcodeInfo with mutable `copts`), `get_artifact_name_extension_for_category` positional; the FDO/Propeller/memprof options (`--fdo_optimize`, `--fdo_profile`, `--xbinary_fdo`, `--cs_fdo_profile`, `--cs_fdo_absolute_path`, `--fdo_prefetch_hints`, `--propeller_optimize*`, `--memprof_profile`, `--fdo_instrument`, `--cs_fdo_instrument`), `--custom_malloc`, `--grte_top`/`--host_grte_top`, `--experimental_cpp_modules`, `--ltobackendopt`/`--ltoindexopt`/`--per_file_ltobackendopt` and `--action_env` as configuration options (command line, transitions, config_setting, ST- hashes), the cpp fragment's accessors of them, the late-bound `configuration_field("cpp", ...)` defaults per configuration (`custom_malloc`, `fdo_*`, `xbinary_fdo` and `propeller_optimize` with genuine's precedence, `libc_top`, `zipper`), `cc_internal.absolute_symlink` (aquery-equal, executing it fails explicitly), C++20 module compiles' module map inputs, `cc_internal.expand_and_tokenize`, `Target.actions` of every target of an analysis test's configuration, B54 and B55. Fixed on corpus-last (tests/fixtures/corpus_last, tests/corpus_last.rs; 451 → 453): a kept `genrule` answers its GenRuleAction as `Target.actions` (`test_fdo_profile_action_graph`; also when a frozen walk's worker would have published it), an executable's views end with its RunfilesSupport actions, a registered symlink is `Symlink`/`ExecutableSymlink`/`SolibSymlink`/`UnresolvedSymlink`, and a requested analysis test with a propagating attribute aspect keeps every target's actions (`test_propeller_host_builds` reads an exec tool's, its toolchains' and wrappers'; docs/ANALYSIS_TESTS.md). Not modelled: the input discovery of LtoBackendAction (imports file) and of C++20 module compiles (module map). |
| B43 | fixed (with_cfg-examples: C2 only) | fixed (corpus-last); 1 (with_cfg) | genuine builds `cc_no_copt_binary/binary_/binary.runfiles_manifest` and `.repo_mapping`: with_cfg's frontend forwards the wrapped `cc_binary`'s OutputGroupInfo, whose `_hidden_top_level_INTERNAL_` group is the `cc_binary`'s runfiles tree artifact (RuleConfiguredTargetBuilder.java:155-173: a target with a RunfilesSupport has its tree there, not its runfiles' artifacts). bazel-rs put the default runfiles' artifacts there. Now the group holds `<exe>.runfiles`, and a requested group holding another target's tree builds that tree (its manifests and runfiles; tests/fixtures/corpus_last, `forwarded_runfiles_tree`) |
| B12 | genuine's own error (genuine 9.3.1 reports the same `@local_config_platform` error on flatbuffers) | open, 1 (flatbuffers; genuine fails too) | `@local_config_platform` unknown (aspect_bazel_lib 1.x `platform_utils.bzl:3`) |
| B52 | fixed (capnproto's summary matches) | fixed (corpus-parity6) | the test summary listed `FAILED TO BUILD` targets in string order (`//a/b:c` before `//a:z`); genuine orders them as Label.compareTo, package before name (capnproto's first five lines) |
| B48 | fixed (protobuf: 13,940 / 13,945 processes, B33's target) | fixed (corpus-parity6) | protobuf built protoc in 8 extra exec configurations and the prebuilt-protoc validation in 17 extra target configurations: an analysis test (`testing.analysis_test`, rules_testing) propagated its target under test's `_validation` group; RuleConfiguredTargetBuilder.propagateValidationActionOutputGroup propagates none for analysis tests. protobuf: 13,940 processes against 13,945 (B33's target), 302 s against 290 s |
| B49 | fixed (examples-rust-deps-cargo: file lists match) | fixed (corpus-parity6) | rules_rust's `cargo_build_script` `_bs-` runfiles manifest: a tool's runfiles manifest and tree are built with the action that stages the tool's runfiles (Bazel's spawn holds the tool's runfiles tree artifact, whose RunfilesTreeAction takes the MANIFEST); never staged in the sandbox (tests/fixtures/corpus_parity6) |
| B50 | fixed (capnproto: 1,177 processes on both) | fixed (corpus-parity6) | capnproto `build --keep_going`: a runfiles manifest or tree still runs for a binary whose link failed (SourceManifestAction's inputs are the unresolved symlinks only, SymlinkTreeAction's the input manifest); the tree tallies as SymlinkTreeAction alone then. 1,177 processes on both |
| B51 | fixed (rules_kotlin builds on both) | fixed (corpus-parity6) | rules_kotlin's multiplex JdepsMerge reads the `-kt.jar` beside the jdeps it merges, not an input: a non-sandboxed worker runs in genuine's shared execution root, so its native working directory also holds the other outputs of its inputs' producing actions (docs/PERSISTENT_WORKERS.md) |
| B1 | fixed (googletest, highway identical) | fixed (googletest, re2, highway identical) | `config_setting(values = {"features": …})` |
| B2 | fixed (every rc option of the corpus but `strip`, B33; `strip` too since path-mapping) | fixed (every rc option of the corpus; all `comment_out` edits dropped) | rc options rejected at startup: "options are never silently ignored" |
| B3 | fixed (no recurrence) | fixed (bazel-skylib, junit5-starter, with_cfg analyse) | `native.existing_rule` / `existing_rules` missing in BUILD and legacy-macro context |
| B9 | fixed (openroad identical) | fixed (openroad's own `archive_override`, rules_cc, protobuf, examples-rust-deps-cargo) | `archive_override` unsupported |
| B10 | fixed (rules_kotlin, riegeli, openroad) | fixed (rules_kotlin, riegeli, openroad) | `override_repo()` / `inject_repo()` unsupported in MODULE.bazel |
| B11 | fixed (tink-cc-examples identical) | fixed (tink-cc-examples identical, capnproto) | `strip_prefix` with a trailing `/` rejected |
| B14 | fixed (no recurrence) | fixed (tink-cc-examples, examples-java-maven) | internal errors "has no recorded duplicate-label check" / "internal analysis order error" |
| B20 | fixed (no recurrence) | fixed (capnproto analyses) | `rule(output_to_genfiles=True)` |
| B21 | fixed (no recurrence) | fixed (rules_zig's repository rules) | `attr.int_list` in repository rules |
| B22 | not exercised | not exercised (OpenROAD's `archive_override` works, so the `git_override` alternative is not needed) | `git_override` of a repository with submodule gitlinks |
| B23 | fixed (no recurrence) | fixed (examples-rules identical) | predeclared `attr.output` given as `":name"` |
| B24 | fixed (examples-configurations aborts as genuine) | fixed (corpus-parity4; examples-configurations aborts as genuine) | PROJECT.scl project files: looked up and loaded before the analysis, genuine's `error loading project files` (docs/CONFIGURATION.md "PROJECT.scl project files"); a project with configurations fails explicitly |
| B25 | fixed (examples-frontend's `test`: 14/14) | fixed (examples-frontend's warm `test` passes 14/14) | "needs-repository: repository @@rules_diff+ is unfetched and this thread does not fetch" on a warm `test` |
| B6 | fixed (no recurrence) | fixed (corpus-parent) | `_repo_mapping` manifest missed the repositories of select() keys and of an output file's generating rule |
| B4 | fixed (no recurrence) | fixed (corpus-parity2) | `android_common` global undefined: now the `.bzl` toplevel; its two methods fail explicitly |
| B13 | fixed (no recurrence) | fixed (bazel-skylib, rules_zig, rules_cc, bazel-gazelle) | analysis tests: `analysis_test_transition`, `testing.analysis_test`, `Target.actions`, `AnalysisFailureInfo` (docs/ANALYSIS_TESTS.md) |
| B13a | fixed (no recurrence) | fixed (corpus-parity2) | transition on `//command_line_option:minimum_os_version` and `ctx.fragments.cpp.minimum_os_version()` |
| B13b | fixed (no recurrence) | fixed (corpus-parity2) | `srcs = ["."]` (the package directory as a source label): "unsafe source label //tests/directory:." |
| B13d | fixed (no recurrence) | fixed (= B29) | rules_cc's own `cc_test.bzl`/`cc_binary.bzl` "cannot use private API" |
| B13e | fixed (no recurrence) | fixed (corpus-parity2) | `cc_import` of `mylib.dll`/`mylib.lib` on Linux: "does not match expected filetype" |
| B15 | fixed (no recurrence) | fixed (corpus-runfiles) | test runfiles were hardlinks, not symlinks |
| B7 | fixed (no recurrence) | fixed (corpus-parity2) | transition: "Starlark flag and its alias have different values: False and "false"" |
| B5 | fixed (no recurrence) | fixed (corpus-parity2) | `local_repository` → `rctx.symlink(path, ".")` rejected (now a copy plus a `watch_tree` input, docs/LOCAL_REPOSITORIES.md) |
| B8 | fixed (no recurrence) | fixed (corpus-parity3) | declared output "crosses a package boundary": a `declare_file`/`declare_directory` output may lie below a subpackage; predeclared outputs keep genuine's `Label ... is invalid because ... is a subpackage` |
| B16 | fixed (no recurrence) | fixed (corpus-macros) | symbolic macro `inherit_attrs` |
| B17 | fixed (no recurrence) | fixed (corpus-parent) | `rule(parent=…)` rule extension (docs/RULE_EXTENSION.md) |
| B18, B19 | fixed (no recurrence) | fixed (corpus-ccshared) | `cc_shared_library` (`cc_common.check_experimental_cc_shared_library`); solib naming in transitioned configurations |
| B26 | fixed (no recurrence) | fixed | depset elements holding functions that are not top-level defs (skylib `DirectoryInfo` in rules_cc `cc_args`; openroad) |
| B27 | fixed (no recurrence) | fixed (corpus-runfiles) | `depset` was not a BUILD-file global, and list-typed attributes did not accept depsets (`@openssl//:BUILD.bazel:508`, `select({...: depset([...])})`) |
| B28 | fixed (no recurrence) | fixed (corpus-runfiles) | `build //...` missed genuine's `.pic.o`/`.pic.d` of external C++ deps: the rule-returned `_hidden_top_level_INTERNAL_` group (rules_cc cc_library's transitive objects) was not built |
| B29 | fixed (no recurrence) | fixed (corpus-parity2) | "file '//cc/private/rules_impl:cc_test.bzl' cannot use private API": the private-API allowlist now treats the main repository as rules_cc when the root module is rules_cc |
| B30 | fixed (no recurrence) | fixed (corpus-ccshared) | `provider in target` fails "Target membership requires an exported provider constructor" in with_cfg's `transitioning_alias.bzl:55` |
| B31 | fixed (no recurrence) | fixed (corpus-parity3) | `config_common.config_feature_flag_transition`: loads; no transition unless the attribute sets flag values, which fails explicitly (docs/TEST_FLAGS.md) |
| B35 | fixed (no recurrence) | fixed (corpus-parity3) | rules_kotlin: `download_and_extract(rename_files=…)`, `Target.actions` through an alias, TestingAspectInfo (per-attribute aspect views), `check_java_toolchain_is_declared_on_rule`, mutable `default_jvm_opts`, genquery `buildfiles` scope |
| B36 | fixed (no recurrence) | fixed (corpus-ccshared) | `ctx.actions.write(execution_requirements=…)` rejected (rules_cc_autoconf `ctx_actions_write.bzl`; 360 OpenROAD targets) |
| B37 | fixed (no recurrence) | fixed (corpus-ccshared) | a repository's BUILD file symlinked into another repository's tree: "build file … resolves outside workspace" (sv-elab's `vendored-hashlib`) |
| B38 | fixed (no recurrence) | fixed (corpus-ccshared) | `repository_ctx.delete()` of the repository directory itself (bazel_tools `git_repository`'s `git_worker.bzl`; sv-elab's `vendored-slang`) |
| B39 | fixed (no recurrence) | fixed (corpus-ccshared) | a tool hardlinking a repository file into its output (bazel_lib `copy_to_directory`): publication chmod'ed the shared tree file, then libcxx compiles failed "changed while it was being staged" |
| B40 | fixed (no recurrence) | fixed (corpus-parity3) | `copy_to_directory` over a source-directory input: sandboxed spawns now see the directory as a symlink, as genuine's sandboxes stage it (docs/SOURCE_DIRECTORIES.md) |
| B41 | fixed (no recurrence) | fixed (corpus-parity3) | rules_js `node_modules` links in `bazel-bin`: a relative symlink output keeps its text in the output tree (docs/UNRESOLVED_SYMLINKS.md) |
| B42 | fixed (no recurrence) | fixed (corpus-ccshared) | a test's runfile of an `actions.symlink` output of a generated file was a copy at the link's exec path, so `$ORIGIN` of a with_cfg-forwarded `cc_binary` missed its `dynamic_deps` |
| B44 | fixed (no recurrence) | fixed (corpus-parity3) | `ctx.actions.write(mnemonic=...)` was dropped: rules_cc's module maps are `CppModuleMap` in aquery, the profile and `Target.actions` |
| B45 | fixed (no recurrence) | fixed (corpus-parity3) | compiles staged the toolchain's `all_files` instead of `compiler_files` (`as_files` for `assemble`) |
| B46 | fixed (no recurrence) | fixed (corpus-parity4) | `Target.actions` `argv` is empty for an action whose `Args` use `map_each` |

### Details and minimal repros

**B2: rc options rejected.** bazel-rs exits at the first rc line it does not
model, while genuine accepts it. The options seen:

- Startup: `--host_jvm_args=…` (the aspect `bazelrc-presets`, used by
  rules-template, diff.bzl and frontend) and `--[no]windows_enable_symlinks`
  (capnproto, rules_kotlin, rules_zig, with_cfg, rules_python,
  rules_rust examples, or-tools).
- Common/build: `--show_timestamps`, `--http_connector_attempts`,
  `--http_timeout_scaling`, `--experimental_downloader_config`,
  `--downloader_config`, `--module_mirrors`, `--distdir`,
  `--noexperimental_check_external_repository_files`,
  `--incompatible_default_to_explicit_init_py`,
  `--incompatible_enforce_starlark_utf8=error`,
  `--incompatible_config_setting_private_default_visibility`,
  `--incompatible_use_cc_configure_from_rules_cc`,
  `--noexperimental_merged_skyframe_analysis_execution`,
  `--experimental_platform_in_output_dir`, `--grpc_keepalive_time`,
  `--terminal_columns`.
- Non-default incompatible values: `--noincompatible_disallow_empty_glob` and
  `--incompatible_disallow_empty_glob=false` ("only the Bazel 9.3 default …
  is modelled").
- `query` rejects `common --noslim_profile` and the
  `--experimental_profile_include_*` options, which `build` accepts.

Repro: a workspace whose `.bazelrc` has `startup --host_jvm_args=-Dx=1`, then
`bazel-rs build //...`. Suspicion: most of these are no-ops for bazel-rs
(JVM, Windows, UI, downloader tuning) and could be accepted and recorded. A
few need modelling: `module_mirrors`, `distdir`, `downloader_config` and
empty globs.

**B1: `config_setting` on `features`.** "select() on build option
'features' is not implemented in the native profile". googletest's
`BUILD.bazel:61` (`:emscripten_without_threads`, `values = {"features":
"-threads"}` style) breaks `@googletest//:gtest`. Repro: in googletest at
e882c364, run `bazel-rs build --nobuild //:gtest`. re2 and highway hit it through their
googletest dependency. abseil-cpp, on BCR googletest 1.18.0, is not affected.

**B3: `native.existing_rule(s)` in BUILD context.** docs/EXISTING_RULES.md
lists this as unsupported, but it is common:

- skylib `docs/private:stardoc_with_diff_test.bzl:92` and
  `tests/unittest_tests.bzl:315`;
- `apple_rules_lint` `get_lint_config.bzl:38`, through contrib_rules_jvm
  `java_test_suite`;
- aspect_bazel_lib `docs.bzl:57`, through rules_zig.

**B9: `archive_override`.** "archive_override for module X is unsupported:
no archive fetching/extraction". Seen for rules_testing (rules_cc),
kepler-formal (openroad), rules_fuzzing (protobuf) and rules_rust
(rust-examples).

**B10: `override_repo` / `inject_repo`.** "override_repo() is unsupported in
MODULE evaluation". It appears in rules_kotlin's MODULE.bazel:42, in BCR
`rules_swift` 4.1.1 MODULE.bazel:361 (which riegeli depends on) and in BCR
`hermetic_launcher` 0.0.15 (`inject_repo(crate, "bzip2")`, which openroad
depends on).

**B11: `strip_prefix` with a trailing slash.** "repository @@boringssl+ is
not materialized: strip_prefix must contain only normal path components".
BCR boringssl 0.20261105.0 `source.json` has `"strip_prefix":
"boringssl-0.20261105.0/"`. Likely fix: drop the trailing `/` first (trivial).

**B14: internal errors after B11 / B4.** Fixed on branch corpus-parent for
the "has no recorded duplicate-label check" form: with `--keep_going`, a
requested target failing after the evaluator's last flush (a dependency
whose package fails to load, after a select() key's flush) left the
configured targets it planned after that flush unpublished, and the end of
phase 1 pruned their node keys before the final publication; their phase 2
then found no phase-1 record. The keys of unpublished configured targets
are kept now (`tests/eval_keep_going.rs`
`keep_going_failure_after_the_last_flush_plans_as_the_walk`). The
"internal analysis order error" form (tink-cc) was not rerun. The messages: "internal error:
@@protobuf+//bazel/flags/cc:cc_proto_library_header_suffixes has no recorded
duplicate-label check" (×10), "internal analysis order error:
@@bazel_tools//tools/def_parser:def_parser" (tink-cc) and "internal error:
@@bazel_tools//tools/jdk:TestRunner has no recorded duplicate-label check"
(java-maven). They only appear in the same run as a loading failure, so they
are probably a cascade. Recheck after fixing B11 and B4.

**B6: `_repo_mapping` manifest.** Fixed on branch corpus-parent:
RepoMappingManifestAction's transitive packages are the configured
target's, which include its select() keys' (ConfigConditionsProducer shares
the target's TransitiveDependencyState) and, for a dependency on an output
file, the generating rule's closure (its exec tools). The missing lines
were `bazelrc-preset.bzl+,bazel_tools,bazel_tools` (a select() key in
`@bazelrc-preset.bzl`), and skylib's/buildtools' stardoc and genrule tool
repositories. Genuine capture `tests/fixtures/repo_mapping_closure`. For rules-template
`//tools:preset.update_update.sh`, genuine's `.repo_mapping` contains
`bazelrc-preset.bzl+,bazel_tools,bazel_tools`, and bazel-rs omits that line.
The missing repository holds a target in the runfiles graph that
contributes no files. The same kind of difference appears in diff.bzl,
skylib (`tests/run_binary/run_bin_test-test.sh.repo_mapping`) and buildtools
(`lang/tables.gen.go_checkshtest.repo_mapping`).

**B15: test runfiles are hardlinks.** buildtools `//:make_location_lint`, a
`buildifier_test` with `no_sandbox = True`, passes on genuine and fails on
bazel-rs with "xargs: : No such file or directory". The runner does
`readlink buildifier/buildifier_/buildifier` and `realpath WORKSPACE`. In
bazel-rs's per-test execroot (`<cache>/tests/work/<key>/execroot/…runfiles/_main`)
runfiles are hardlinked regular files, so `readlink` prints nothing and
`realpath WORKSPACE` stays inside the runfiles tree. Genuine's runfiles are
symlinks. Repro: `bazel-rs test //:make_location_lint` in buildtools at
fe6ef4d5. Fixed on branch corpus-runfiles: a test's runfiles are symlinks to
the artifacts staged at their exec paths and to the live sources
(docs/RUNFILES_TREES.md "Test runfiles", genuine capture
`tests/fixtures/runfiles_symlinks`).

**B7: flag and alias values.** rules_python's `_zipapp_transition`
(`python/private/zipapp/py_zipapp_rule.bzl:307`) sets
`//python/config_settings:build_python_zip` = False and
`//command_line_option:build_python_zip` = "false". bazel-rs fails with
"Starlark flag and its alias have different values: False and "false"".
Genuine converts the native value through the alias and compares typed
values. Repro: `bazel-rs build //tests/other_module:other_module_import_test`
in `examples/bzlmod`.

**B5: local_repository symlink.** diff.bzl's `use_repo_rule`
`local_repository(path = "diff/tests/external_workspace")` fails: "Could
not create symlink from <ws>/diff/tests/external_workspace to
<cache>/repositories/external/+local_repository+external_workspace: the
repository directory itself cannot be a symlink" (bazel_tools `local.bzl:64`
`rctx.symlink(path, ".")`).

**B8: output crossing a package boundary.** aspect rules_js
`js_run_binary(out_dirs = ["build", "public/build"])` in `react-router/`,
where `react-router/public/BUILD.bazel` exists. bazel-rs fails with "output
public/build crosses a package boundary" (engine.rs:2626). Genuine builds it,
and its `//react-router:build_smoke_test` passes. Genuine does not check
`declare_directory` / `declare_file` outputs this way. Fixed on
corpus-parity3: only predeclared outputs (targets of the package) are
checked, with genuine's `Label '//p:sub/x' is invalid because 'p/sub' is a
subpackage; perhaps you meant to put the colon here: '//p/sub:x'?`
(tests/corpus_parity3.rs).

**B16–B19 (with_cfg.bzl):**

- B16 (fixed on branch corpus-macros, docs/SYMBOLIC_MACROS.md): symbolic
  macro "macro inherit_attrs is unsupported" (`wrapper.bzl:31`).
- B17 (fixed on branch corpus-parent, docs/RULE_EXTENSION.md): "rule(parent=...)
  rule extension is not supported" (`extend.bzl:10`).
- B18 (fixed on branch corpus-ccshared): `cc_shared_library` failed:
  "cc_common.check_experimental_cc_shared_library is not implemented". It
  now returns `--experimental_cc_shared_library` (default false), and
  rules_cc's Starlark implementation runs on the existing
  cc_common/cc_internal surface: the graph structure aspect,
  `CcSharedLibraryInfo`, `exports_filter`, `dynamic_deps` between shared
  libraries and on `cc_binary`, `shared_lib_name`. Genuine fixture:
  tests/fixtures/cc_compile `shared` (aquery of every compile, archive,
  link and SolibSymlink action; the binary runs).
- B19: in transitioned configurations (`k8-fastbuild-ST-…`), solib names and
  rpaths differ. Genuine has `_solib_k8/libST-b44ef279653a_external_Srules_Ucc+…so`
  with rpath `$ORIGIN/../../../_solib_k8/`. bazel-rs has
  `_solib_k8/libST-b44ef279653a/bin_external_…so` with rpath `…/_solib_k8/libST-b44ef279653a`.
  So the linked binaries differed (8 hash differences, `cc_define_test`,
  `cc_asan_test`). Fixed on branch corpus-ccshared: the soname mangles the
  configuration mnemonic, not the output root `bazel-out/<mnemonic>/bin`.

**B26–B28 (rerun 2026-11-17).** B26 is the next OpenROAD analysis error
after `inherit_attrs` (toolchains_llvm's `resource_directory` macro now
expands): "a depset element containing a function that is not a global def
of a loaded .bzl file is not implemented" (fixed on branch corpus-depset; 10 targets under
`@llvm//toolchain/args/linux`). B27: openssl's BUILD.bazel uses
`depset([...])` as a `select()` branch; genuine accepts `depset` in BUILD
files and converts a depset to a list attribute value (Type.ListType.convert,
packages/Type.java:731-738). B28: genuine's riegeli `bazel-bin` has ~600
`.pic.o`/`.pic.d` files of external libraries (curl, google_cloud_cpp, xz,
bzip2) that bazel-rs does not build; no `.params` link file names them;
probably an output group of rules_cc targets (not investigated). Fixed on
branch corpus-runfiles: B27 (`depset` in BUILD files, depsets for list
attributes, docs/DEPSETS.md) and B28 (rules_cc's cc_library returns its and
its deps' objects in `_hidden_top_level_INTERNAL_`, which genuine builds for
every requested target; bazel-rs built only the default runfiles' part of
that group, docs/RUNFILES.md).

**B20.** `rule(output_to_genfiles=True)` "accepted at load time but not
analyzed" (capnproto's `capnp_gen`).

**B21.** "repository attribute "exec_lengths": attribute kind IntList is not
supported for repository rules" (rules_zig `zig_toolchains`).

**B22.** `git_override` of a repository with submodules: "unsupported Git
tree entry: expected file or symlink blob (no gitlinks)". Genuine skips
gitlinks when `init_submodules = False`.

**B23.** A legacy macro passing `outs = [":dog.md5"]`-style labels to
`attr.output_list` fails: "invalid output path ":dog.md5": target names may
not contain ':'" (examples `rules/predeclared_outputs/hash.bzl:68`).

**B12.** aspect_bazel_lib 1.x `platform_utils.bzl:3` loads
`@local_config_platform//:constraints.bzl`. bazel-rs fails with "unknown
apparent repository @local_config_platform"; genuine still provides it.
corpus-rerun2: genuine 9.3.1 reports the same error on flatbuffers
(`No repository visible as '@local_config_platform' from repository
'@@aspect_bazel_lib+'`), so this is not a bazel-rs difference; the
project's remaining difference is B82.

**B4.** rules_android `reexport_android_common.bzl:23`: "name
'android_common' is not defined". Genuine 9.3.1 still has the global.

**B24.** Genuine rejects a `PROJECT.scl` outside any package ("error loading
project files: Every .bzl file must have a corresponding package").
bazel-rs does not run that check. Fixed on corpus-parity4 (footnote 23):
both tools abort the same way.

**B25.** In examples-frontend, the `test //...` run after `build //...`
failed every target with "While resolving toolchains … invalid registered
toolchain '//diff/toolchain/...': needs-repository: repository @@rules_diff+
is unfetched and this thread does not fetch". The earlier commands had
fetched that repository. It looks like an internal fetch-scheduling bug on a
warm command. Not reproduced on corpus-parity3 (the warm `test` passes
14/14): 502d3267 stopped the ignored-subdirectories memo from caching a
worker's sentinel answer, the same path (a recursive registration pattern
in a repository a pool attempt may not fetch).

**B13 (fixed).** skylib `analysistest`, rules_testing and
`analysis_test_transition`, including `expect_failure`, are analysed
(docs/ANALYSIS_TESTS.md). One known gap remains: an aspect applied to a
target in a configuration where nothing resolved the target platform, for
example a failure target below `expect_failure`'s transition analysed
alone (`test //tests/directory:nonexistent_subdirectory_test` in
bazel-skylib), stops with the deferred-platform sentinel "rule
implementation needs the target platform" when it reads `ctx.var`. The
whole `//tests/directory/...` package analyses.

**B13a.** skylib's `change_setting_test`,
`change_setting_with_failure_test` and `inspect_output_dirs_test` set
`//command_line_option:minimum_os_version` (CppOptions, default null). It is
not a modelled native option.

**B13c.** `zig/tests:version_validation_test` needs the zig toolchain for
two execution platforms in one configuration, which ends the whole command.

**B13c (open).** Genuine keys a toolchain implementation's configured
target by its parent's execution platform (DependencyResolver
`executionPlatformLabel`, ConfiguredTargetKey); rules_zig's
`version_validation_test` resolves one SDK for two execution platforms in
one configuration and expects two validation stamps. The native
`ConfiguredTargetKey` is (label, configuration, apply-rule-transition);
adding the execution platform touches every evaluator (walk, eval,
parallel, prepare, linearize pass 1's `toolchain_implementations` claim and
its whole-command stop), cquery and the snapshot codec. Not attempted on
corpus-parity2.

**B13c (design, corpus-parity4).** Not attempted: the change cannot be
made soundly in one step. What genuine does
(ToolchainsForTargetsProducer/DependencyResolver, ConfiguredTargetKey): a
toolchain implementation's key carries the execution platform of its
parent's exec group (`executionPlatformLabel`), and only those edges; every
other configured target stays keyed by (label, configuration). So one
target can exist twice in one configuration, differing only in the
execution platform its own exec-transitioned tools see. A sound native
design:

1. `ConfiguredTargetKey` gains `exec_platform: Option<Label>`, set only on
   toolchain-resolution edges (the resolved implementation and an alias
   chain to it), `None` everywhere else, so existing keys, their ordering
   and their encodings stay byte-identical when it is `None` (the snapshot
   codec writes the field only when present, with a format-version bump).
2. Inside a key with `exec_platform`, the exec transition of the target's
   own exec-configured dependencies uses that platform instead of the one
   its own toolchain resolution picks (genuine: the toolchain's `cfg =
   "exec"` attributes follow the parent's execution platform).
3. Every place that collapses keys to labels needs an audit: the
   evaluators' memo/`configured_contains`, linearize pass 1's
   `toolchain_implementations` claim (today the whole-command stop),
   the action owners and output paths (two keys of one target in one
   configuration must not register the same outputs: genuine relies on
   the shared-action check, `ActionConflict`; the exec-configured tools
   differ, the toolchain target's own outputs usually do not), cquery
   (`--output` shows the same label twice; genuine prints both), aquery
   and the analysis snapshot's key interning.

The cost is in step 3: the claim in linearize pass 1 assumes one node per
(label, configuration); removing it without the conflict check would let
two nodes write one output. The order: the key field and codec (no
behaviour change), then the exec-platform propagation behind the existing
whole-command stop (verified by the walk/eval/verify modes), then the
shared-action conflict check, and only then lifting the stop.

**B13c (corpus-parity5): the shared-action conflict check.** The
prerequisite exists: crate::shared_actions (docs/SHAREABLE_ARTIFACTS.md,
tests/shared_actions.rs against a genuine receipt, 31 cases MATCH) keys
every registered action (mnemonic, command lines, environment, execution
info, inputs and outputs without owner, the execution platform and the exec
properties) and checks each output path across all configured targets
(crate::engine `register_output`), whatever their label or configuration:
equal shareable actions share, anything else is genuine's `file 'X' is
generated by these conflicting actions` (`Label:` line). corpus-parity5
adds the B13c-relevant genuine cases (tests/fixtures/corpus_parity5,
`exec_platform_*`): two targets' equal `run_shell`/`write` actions on one
execution platform share their output, on two execution platforms they
conflict, natively too. For rules_zig the two `zig_toolchain` copies
declare `<name>/<escaped exec platform>.version_validation`, so no output
is shared. What B13c itself still needs (not attempted: it touches the
key of every evaluator, the dependency views and their (label,
configuration) lookups — engine.rs `dependency_labels`/`artifacts`/
`runfiles_info`, the parallel buffer's and prepare's waits, the eval
host's `analyze(label, config)` and `forced_exec`/`toolchain_implementations`
claims, linearize pass 1, cquery and the snapshot codec): the execution
platform in `ConfiguredTargetKey` on toolchain-resolution edges, and,
for unshareable actions (C++ compiles), the owner identity of their
outputs (`ActionKey`'s owned files) must include it, since genuine's
Artifact owner is the full ConfiguredTargetKey: two copies' equal C++
compiles conflict in genuine, while today's native owner (label and
configuration) would share them.

**B13c (fixed, b13c): the execution platform in the configured-target
key.** `ConfiguredTargetKey` (crate::config_registry) has
`exec_platform: Option<ExecPlatform>`, genuine's `executionPlatformLabel`
(DependencyProducer.java:160-175, PrerequisitesProducer.getPrerequisiteKey);
`ExecPlatform` is a two-byte process-wide interned id, so the key keeps its
48 bytes (a unit test pins the size). The key orders by label,
configuration, rule-transition flag, then the platform's label (absent
first, TransitiveDependencyState's comparator); `Display` (cycle reports)
is unchanged.

- Set only on toolchain dependency edges (phase 1's
  `analyze_toolchain_dependency`, for a rule's default and exec-group
  contexts and an aspect's own contexts), to the context's selected
  execution platform P, *normalized*: the configuration's first execution
  platform candidate (the registered platforms, then the host platform:
  PlatformKeys.build) keeps the plain key (`None`). The context records it
  at resolution (`UnloadedToolchainContext::key_exec_platform`). A rule
  transition's delegate keeps the key's platform (RuleTransitionApplier.java:150-160),
  normalized against the transitioned configuration C′ like a toolchain
  edge there: when P is C′'s first candidate the delegate is C′'s plain key,
  claimed for P (`normalize_delegate`), so the delegate and a toolchain
  edge in C′ reach one configured target as they reach genuine's one
  (L, C′, P). A `config.none()` delegate is the plain key: the no-config
  configuration resolves no toolchains, nothing there observes P
  (genuine keeps P in that key, TargetAndConfigurationProducer.java:300-310;
  natively the copies' analyses would be identical).
- A key with a platform forces it in its own toolchain resolution
  (`toolchain_context_key`: ToolchainContextUtil.java:136-141), so its
  `cfg = "exec"` dependencies follow P. The plain key keeps the existing
  first-claim record (`toolchain_implementations`, linearize pass 1 in the
  evaluator). Only claims of the first candidate are made, so two claims of
  one key cannot disagree: the former whole-command stop is kept as an
  internal error.
- A consumer reads such a dependency by key: its ToolchainInfo and
  TemplateVariableInfo (`load_toolchain_context`, aspects' `ctx.var`), its
  transitive repositories, and the waits of the parallel planning
  (`ahead_requirements`, `native_requirements`, the buffer's
  `requirements`). It has no dependency view (views are per label and
  configuration); the copy's own planning is keyed by its key throughout
  (its contexts, exec configurations, plan entry, providers, files to
  build, and its actions' execution platform, `action_execution_table`).
  Its action owner is `L[@P]` (`L[<config8>@P]` outside the top-level
  configuration), so the copies own distinct action ids.
- Outputs: the copies register their outputs separately; the shared-action
  check (corpus-parity5) decides. Equal shareable actions share only on one
  execution platform (it is in the action key); an unshareable action (C++
  compiles) of another owner always conflicts (`sharing_between_owners`),
  so the "owner of a C++ compile's outputs" prerequisite holds as is.
- cquery: the capture and the configured graph identify a node by (label,
  configuration, platform), so both copies are results, printed alike, as
  genuine prints them (`label_kind`, `files` with each copy's files,
  `graph` merging the equal labels). aquery maps each copy's actions to
  its own node (a side table; the stored graph format is unchanged).
- Incremental analysis: the tracker's key identity and the snapshot INDEX
  section's `IndexKey` carry the platform (snapshot FORMAT 7). The new
  analysis input, the configuration's candidate list, is the registered
  execution platforms toolchain resolution already reads (a shared
  computation). A key that appears or gains a platform between runs is a
  key the saved index does not have, which falls back to the full
  analysis ("the re-analysis reached //tc:impl, which the saved analysis
  did not"). A key that loses its platform (its consumer now selects the
  first candidate) does not always: the splice's graph check accepts a
  dependency planned before the consumer (`check_graph`'s `late` filter),
  and the copy (L, C, P) nobody reaches any more stays in the merged plan
  with its actions — the existing behaviour for any dependency removed
  that way.

Soundness. (1) The common case is the old code path: when every toolchain
context of a configuration selects its first candidate (one execution
platform, or the unconstrained default), every key is plain, no key with a
platform exists and every branch taken is the previous one (claims, views,
`analyze(label, config)`), so keys, action ids, plans and outputs are
unchanged (abseil and OpenROAD action dumps compared, below). (2) The
platform of a key is a function of the selected platform and the
configuration only, never of visit order, and a key with a platform forces
from its own key rather than from shared state: the evaluator's attempts,
restarts and pass 1 see the same keys in any schedule (the default and
`BAZEL_RS_EVAL_RESTARTS=7` suites; the fixture also under the walk,
`BAZEL_RS_EVAL_VERIFY`, `BAZEL_RS_EVAL_VERIFY_PHASE1`, the ahead/view/
artifact/delta verifiers and snapshot `verify` after incremental edits). (3)
The native key N(L, C, P) is plain exactly when P is C's first candidate,
so it is one-to-one on toolchain edges; the one merge left is genuine's
key without a platform (a top-level or attribute edge to L) with
(L, C, first candidate), which is the previous behaviour, and the forced
platform equals what an unforced resolution of an implementation without
toolchain types or execution constraints picks.

Measured (2026-11-23, non-LTO release builds of main 5e58574b and of this
change, `build --nobuild --keep_going //...`, snapshot off, warm
repositories, load 10–20): abseil-cpp 2.5/2.6/2.6 s against 2.7/2.6/2.6 s,
peak RSS 476/474/479 against 477/478/485 MB, stderr with
`BAZEL_RS_DUMP_ACTIONS=1` (2,313 actions) identical in each of three
pairs; OpenROAD 21.6/22.4/24.6 s against 22.2/23.3/23.1 s, peak RSS
4919/4955/4888 against 4940/4884/4925 MB, the action dump (43,868 actions,
43.6 M stderr lines) identical but for the peak-RSS line (22,213 against
22,215 MB). Neither project has a toolchain resolved off its first
execution platform: no key with a platform, as expected.

Explicit gaps (errors, never another target's result): aspects propagated
by `toolchains_aspects` to a toolchain keyed by a platform, and a genrule
whose `toolchains` resolve to implementations for a non-first platform (a
genrule without toolchains on such a platform builds). A dependency keyed by
a platform has no view, so under `--allow_analysis_failures` its
AnalysisFailureInfo does not propagate to the consumer (genuine's would).
Capture: tests/fixtures/toolchain_exec_key (two copies, one copy on the
second platform, the implementation also top-level, an alias
implementation whose actual stays unforced, the copies' conflicting
equal FileWrite, cquery `label_kind`/`files`/`graph`, aquery with the
genuine ActionKeys, a genrule without toolchains on the second platform,
a toolchain whose incoming rule transition makes //tc:eb the first
candidate — one configured target), tests/toolchain_exec_key.rs (default,
walk, `BAZEL_RS_EVAL_RESTARTS=7`).

**B36–B42 (corpus-ccshared).** OpenROAD's analysis after B18/B30 hit B36
(rules_cc_autoconf), B37 and B38 (sv-elab's repository rules); its
`//:openroad` build hit B39. B40: bazel_lib's `copy_to_directory` walks
its inputs; a source directory input is a symlink in genuine's sandbox
(docs/SOURCE_DIRECTORIES.md "Staging", the declared divergence `view`), so
the tool apparently copies nothing below it, while bazel-rs stages a real
directory and the tool copies `include/` and `share/` of the prebuilt
clang's resource directory. The compiles do not read that tree, so the
binary is identical. (openroad-perf: matching genuine means staging a
source directory of a repository tree as a directory symlink under the
sandbox strategies — genuine's local execution shows the real directory —
not done.) B41: in the output tree, `node_modules/<pkg>` is an
absolute link into the producing action's cache entry, where the package
store's relative link does not resolve (the declared `bazel run`
difference of docs/RUNFILES_TREES.md, here in `bazel-bin`).

**B31–B35** are the next blockers the corpus-parity2 rerun found. B31, B35,
B40, B41, B44 and B45 are fixed on corpus-parity3; B46 and B47 are what that
rerun found next. B48–B51 are what the corpus-rerun full run found (table
above); corpus-parity6 fixed them and B52 and found B53; corpus-zig
fixed rules_zig's B56 and B57 and found and fixed B58. The "note"/"footnote" numbers cited in this section and under
Performance refer to the earlier runs' results notes (this file's git
history before the corpus-rerun commit).

### Cosmetic differences

- C1: C++ link actions' `<output>-N.params` files remain in genuine's
  `bazel-bin`, not in bazel-rs's.
- C2: genuine leaves JavaBuilder's `_javac/<target>/<target>_classes/*.class`
  in `bazel-bin`; bazel-rs does not (genuine's persistent JavaBuilder
  worker writes them into the shared execution root; native workers have
  their own working directories; not matched).
- C3: genuine leaves rules_js lifecycle hooks' undeclared
  `node_modules/.aspect_rules_js/<pkg>/node_modules/.bin/*` shims in
  `bazel-bin` (10 files in examples-frontend; no action declares them);
  bazel-rs does not. Gone in corpus-rerun6 (0.5.33): the hooks are
  standalone spawns (rules_js's `no-sandbox`), which run in the persistent
  execution root since B103 and leave the shims in `bazel-out` as
  genuine's do.
- C4: dep-info (`.d`) files a build script writes hold the absolute
  sandbox path of each tool's execution root
  (`_bs.out_dir/anyhow.d` in examples-rust-deps-cargo); they differ between
  two genuine runs too. More generally, outputs that record a
  tool's absolute paths: rules_rust-sys's bzip2 objects (cc-rs debug info),
  rules_nodejs-smoke's `help.txt`, rules_foreign_cc's CMake/Make/Ninja logs
  and meson outputs, rules_lint-python's bandit report.
- C5: after a failed action genuine's `bazel-bin` keeps the failed
  compiles' `.d` files (yalantinglibs, capnproto, protobuf) and other
  failed actions' outputs (rules_scala-scala3, rules_lint-python, rules_pkg);
  bazel-rs does not. (The failing targets' runfiles manifests match since B50.
  A failed standalone spawn's outputs stay in bazel-rs's `bazel-out` too
  since B103: rules_pkg's `distro/changelog.txt` matches in corpus-rerun6.)
- C6: Zig compiler outputs (rules_zig's test binaries and shared
  libraries) differ in their `__anon_<n>` symbol numbers. rules_zig points
  every compile at the host `/tmp/zig-cache`, which both tools' spawns
  share here (genuine runs processwrapper-sandbox on this host, without a
  private `/tmp`; bazel-rs's spawns wrote the cache too), so the outputs
  depend on what the cache held; two genuine builds differ too.
- C7 (corpus-rerun3): outputs that embed the build's clock or a random
  id, so two genuine builds differ too: bnd's `Bnd-LastModified` in
  protobuf's bundle and Maven jars, `php/package.xml`'s `<time>` and the
  sdist/PECL tarballs' mtimes (protobuf), stamped files (`BUILD_TIMESTAMP`
  in bazel-remote's `digest_stamp.json`, rules_pkg's `stamped_tar.tar` and
  `stamped_zip.zip`), tsc's `--generateTrace` output (rules_ts-examples),
  next.js's build id and webpack caches (examples-frontend), mypy caches'
  `data_mtime` (aspect-bazel-examples), KSP srcjar entries' mtimes
  (rules_kotlin) and time-stamped `pep517_whl` wheels (rules_py). The
  corpus-rerun3 full hashing also found more C4 files: mypy caches' and
  next.js's absolute sandbox paths, rules_ruby's `bundle` repository
  (its absolute repository path).
- C8 (parity-b96): rules_kotlin's KSP2 outputs (`coffee_lib`'s and
  `ksp_mixed_resources_multiple_plugins`' Moshi adapter sources and the jars
  built from them: KotlinPoet's `public override`/`: Unit` style or not).
  Genuine nondeterminism: the KSP2 worker (Ksp2Task.getKspClassLoader)
  caches one class loader per sorted processor classpath, built in the
  first request's order; the two targets have the same processors in
  different orders, with KotlinPoet 1.13.2 and 1.17.0 on the classpath, so
  in genuine's one multiplex worker process the second target gets the
  first one's KotlinPoet. Two identical genuine builds of both targets
  (fresh output bases) gave both the 1.17 style once and both the 1.13 style
  once; each target alone gets its own order's style. bazel-rs runs
  concurrent multiplex requests in separate processes (declared divergence,
  docs/PERSISTENT_WORKERS.md "Multiplex workers"), so each target gets its
  own style; with `--worker_max_multiplex_instances=KotlinKsp2=1` it is
  order-dependent like genuine. The command lines are identical on both
  tools.
- C9 (parity-b96; not cosmetic: a test status, intended):
  aspect-bazel-examples' `//oci_python_image/hello_world:test_container`
  (testcontainers) fails on bazel-rs with `PermissionError: [Errno 13]`
  when it connects to the Ryuk container's mapped TCP port. The project
  sets `--nosandbox_default_allow_network`. On this host genuine runs
  processwrapper-sandbox (no user namespaces), which ignores the network
  setting, so the test reaches Docker; bazel-rs's fallback sandbox enforces
  it with Landlock's TCP denial, as linux-sandbox's network namespace would
  on a host where it works (docs/SANDBOX.md "The fallback sandbox"). With
  `--sandbox_default_allow_network` the test passes on bazel-rs too (see the
  aspect-bazel-examples note).
- C10 (corpus-rerun4): vite/rollup bundle names that depend on the
  module-load order. aspect-bazel-examples' `//qwik/app:vite` (one action
  key) writes the `BQq30NBv-bundle-graph.json` set when built alone and
  another set (`5aSvjsju-bundle-graph.json`, 20 bundle names and
  `q-manifest.json`) in genuine's whole `build //...`; the bundles differ
  only in rollup's minified export names. Either tool writes either set
  (bazel-rs matched genuine's whole-build set in parity-b96's final rerun).
- C11 (corpus-rerun5): next.js's `.next/server/pages-manifest.json` key
  order (examples-frontend). The same entries; next.js 14.2.35 inserts
  them in the completion order of the pages' asynchronous static-info
  reads (`createEntrypoints`, build/entries.ts: `Promise.all` over the
  pages, `server[bundlePath] = …` after `await
  getStaticInfoIncludingLayouts`), so the order follows I/O timing.
  bazel-rs 0.5.20 wrote three different orders in 8 builds with identical
  inputs; genuine wrote one order in 8. The file matched in corpus-rerun6.
- C12 (corpus-rerun6; not cosmetic: a test status, scheduling-dependent on
  either tool): rules_py's `//py/tests/tmpdir-af-unix` tests race on the
  host's `/tmp/rpy-<uid>`, where rules_py's launcher keeps short aliases of
  `TEST_TMPDIR`; `check_alias_dir_rejects_writable_modes` makes that
  directory group- and world-writable for a moment, and a test resolving
  its alias then gets the long path (`test_alias_handles_non_utf8_path`:
  "non-UTF-8 path fell back to the long path"). bazel-rs failed
  `pytest_af_unix_test` in corpus-rerun6; with `--runs_per_test=30` of the
  two tests genuine failed `unittest_af_unix_test` 2 times in 30.
- Error message formats differ; for example, Starlark tracebacks use the
  `* file:line` style. The exit codes match.

## Performance

### Performance vs genuine (corpus-rerun6, 2026-12-28)

From the corpus-rerun6 run above (the released bazel-rs 0.5.33, the same
caps and method as corpus-rerun5: `--jobs=8`, bazel-rs capped at 6,144 MB,
genuine at `-Xmx6g`, one project at a time; "load" is the 1-minute load
sampled every 20 s during the project). Wall seconds; † a non-zero exit
(both tools exit alike on every phase but bazel-skylib's `build` and
`test`, B112). Each × is genuine ÷ bazel-rs, so above 1 means bazel-rs is
faster or smaller; warm compares bazel-rs's fresh process with genuine's
warm server; peak RSS is the cold `build --nobuild` run's. The "rerun5"
columns are bazel-rs's own cold time (with that run's ×) and peak RSS in
corpus-rerun5. OpenROAD's build is `build //:openroad` (by hand,
`--jobs=8`); protobuf, grpc and OpenROAD run no `test` phase. Downloads
were faster for both tools than on 2026-12-16, more so for genuine (median
cold −21% against −15%), so the ×s of cold commands fell a little while
bazel-rs's own times fell; the controlled A/B after the table says whether
bazel-rs changed.

| project | load | cold g / rs (s) | × | rs cold rerun5 (×) | warm g-batch / g-server / rs (s) | × vs server | build g / rs (s) | × | test g / rs (s) | × | peak RSS cold g / rs (MB) | × | rs RSS rerun5 (MB) |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| abseil-cpp | 21–41 | 13.1 / 7.8 | 1.68 | 9.6 (1.57) | 3.0 / 0.1 / 0.1 | 1.00 | 134.8 / 122.6 | 1.10 | 57.5 / 56.6 | 1.02 | 1161 / 415 | 2.8 | 412 |
| abseil-py | 14–15 | 10.6 / 6.2 | 1.72 | 7.2 (1.66) | 2.7 / 0.1 / 0.1 | 1.00 | 2.6 / 0.5 | 5.69 | 11.0 / 10.7 | 1.03 | 769 / 231 | 3.3 | 236 |
| bb-storage | 21–77 | 148.9 / 123.3 | 1.21 | 121.2 (1.33) | 4.8 / 0.5 / 0.2 | 2.25 | 80.3 / 72.5 | 1.11 | 10.1 / 8.8 | 1.14 | 2299 / 1109 | 2.1 | 1101 |
| boringssl | 19–25 | 10.5 / 5.0 | 2.12 | 6.4 (2.13) | 2.9 / 0.1 / 0.2 | 0.75 | 41.5 / 42.8 | 0.97 | 19.9 / 17.3 | 1.15 | 777 / 252 | 3.1 | 248 |
| buildtools | 46–128 | 21.9 / 22.3 | 0.98 | 22.4 (1.34) | 4.8 / 0.3 / 0.2 | 1.50 | 62.1 / 53.5 | 1.16 | 12.4 / 3.5 | 3.53 | 1777 / 782 | 2.3 | 777 |
| diff.bzl | 48–67 | 19.4 / 14.9 | 1.30 | 14.7 (1.45) | 3.3 / 0.2 / 0.2 | 1.00 | 11.3 / 11.2 | 1.01 | 3.7 / 0.9 | 4.03 | 1128 / 336 | 3.4 | 329 |
| examples-bzlmod-01 | 28–32 | 9.7 / 5.2 | 1.87 | 5.8 (2.09) | 2.6 / 0.1 / 0.1 | 1.00 | 6.7 / 3.9 | 1.73 | 2.7† / 0.3† | 9.03 | 829 / 235 | 3.5 | 237 |
| examples-bzlmod-02 | 15–17 | 9.3 / 5.1 | 1.82 | 8.0 (1.52) | 2.7 / 0.1 / 0.1 | 1.00 | 6.3 / 3.9 | 1.62 | 3.1† / 0.3† | 8.89 | 758 / 242 | 3.1 | 243 |
| examples-bzlmod-04 | 12–13 | 9.2 / 3.8 | 2.45 | 4.7 (6.93) | 2.5 / 0.1 / 0.1 | 1.00 | 2.5 / 0.2 | 12.55 | 2.4† / 0.2† | 12.05 | 816 / 224 | 3.6 | 223 |
| examples-bzlmod-05 | 15–16 | 6.9 / 2.6 | 2.70 | 3.3 (2.82) | 1.9 / 0.1 / 0.1 | 3.00 | 2.1 / 0.1 | 20.60 | 1.9† / 0.1† | 38.20 | 454 / 74 | 6.1 | 78 |
| examples-bzlmod-06 | 14–17 | 6.9 / 2.7 | 2.55 | 3.6 (2.44) | 1.9 / 0.1 / 0.1 | 3.00 | 2.0 / 0.1 | 20.10 | 2.0† / 0.1† | 40.20 | 433 / 77 | 5.7 | 78 |
| examples-cpp-tutorial | 22–24 | 10.5 / 4.5 | 2.32 | 5.8 (2.28) | 2.5 / 0.1 / 0.1 | 1.00 | 2.7 / 0.5 | 5.91 | 2.4† / 0.3† | 8.03 | 756 / 227 | 3.3 | 230 |
| examples-rules | 16–19 | 10.0 / 6.7 | 1.50 | 8.1 (1.77) | 2.8 / 0.2 / 0.1 | 1.33 | 3.2 / 0.8 | 3.72 | 2.8 / 0.7 | 3.94 | 843 / 256 | 3.3 | 260 |
| examples-rust-ffi | 11–24 | 55.4 / 14.2 | 3.89 | 17.9 (3.83) | 3.1 / 0.2 / 0.2 | 1.00 | 6.4 / 1.8 | 3.56 | 3.0† / 0.6† | 5.02 | 789 / 402 | 2.0 | 391 |
| googletest | 31–34 | 20.1 / 9.1 | 2.22 | 10.3 (1.79) | 2.8 / 0.1 / 0.1 | 1.00 | 46.9 / 47.8 | 0.98 | 7.0 / 5.6 | 1.26 | 1182 / 392 | 3.0 | 383 |
| grpc-gateway | 17–22 | 21.7 / 18.2 | 1.19 | 20.4 (1.21) | 3.9 / 0.2 / 0.2 | 1.00 | 32.6 / 29.3 | 1.11 | 4.3 / 0.9 | 4.76 | 1591 / 500 | 3.2 | 495 |
| highway | 10–61 | 10.6 / 5.3 | 2.00 | 6.4 (4.29) | 3.2 / 0.2 / 0.1 | 1.33 | 332.5 / 366.3 | 0.91 | 787.2 / 739.2 | 1.06 | 711 / 248 | 2.9 | 246 |
| limdor-cpp | 21–25 | 9.4 / 6.2 | 1.52 | 6.1 (1.94) | 2.6 / 0.1 / 0.1 | 1.00 | 2.6 / 0.5 | 5.12 | 2.7 / 0.6 | 4.84 | 726 / 235 | 3.1 | 245 |
| limdor-rust | 24–30 | 25.3 / 17.6 | 1.44 | 21.8 (1.35) | 2.7 / 0.2 / 0.1 | 1.67 | 4.0 / 1.7 | 2.42 | 3.0 / 0.6 | 4.93 | 832 / 466 | 1.8 | 465 |
| openroad (`//:openroad`) | 23–75 | 77.3 / 83.6 | 0.92 | 119.7 (1.06) | 9.0 / 0.9 / 1.4 | 0.67 | 1239.3 / 1303.9 | 0.95 | — / — | — | 2923 / 3787 | 0.8 | 3826 |
| rules-template | 53–114 | 22.5 / 34.6 | 0.65 | 31.6 (0.89) | 4.1 / 0.2 / 0.2 | 1.00 | 27.4 / 22.7 | 1.21 | 8.0 / 1.1 | 7.58 | 1276 / 357 | 3.6 | 349 |
| rules_buf-bzlmod | 15–26 | 22.5 / 18.4 | 1.23 | 24.7 (1.11) | 3.2 / 0.3 / 0.1 | 2.00 | 78.2 / 76.3 | 1.02 | 3.5 / 0.8 | 4.34 | 1227 / 389 | 3.2 | 390 |
| rules_go-basic_gazelle | 14–18 | 22.4 / 17.9 | 1.26 | 20.7 (1.47) | 3.2 / 0.2 / 0.1 | 1.67 | 28.0 / 26.9 | 1.04 | 3.5 / 0.7 | 5.34 | 1284 / 384 | 3.3 | 367 |
| rules_js-e2e-bzlmod | 22–24 | 15.0 / 10.7 | 1.40 | 11.6 (1.72) | 3.1 / 0.2 / 0.2 | 1.25 | 6.9 / 5.7 | 1.21 | 3.4 / 1.1 | 3.20 | 1197 / 481 | 2.5 | 478 |
| rules_lint-shell | 17–21 | 21.8 / 20.1 | 1.09 | 22.0 (1.23) | 3.3 / 0.3 / 0.1 | 2.00 | 22.6 / 19.6 | 1.15 | 3.9 / 0.6 | 6.53 | 1274 / 422 | 3.0 | 430 |
| rules_oci-smoke | 23–25 | 12.2 / 8.0 | 1.53 | 9.2 (3.86) | 2.4 / 0.1 / 0.1 | 1.00 | 3.0 / 0.6 | 5.38 | 3.0 / 1.2 | 2.47 | 824 / 279 | 3.0 | 279 |
| rules_python-pip_parse | 12–19 | 29.2 / 24.1 | 1.21 | 31.6 (1.15) | 3.1 / 0.3 / 0.2 | 1.50 | 3.9 / 0.9 | 4.36 | 4.1 / 1.6 | 2.52 | 1615 / 727 | 2.2 | 739 |
| rules_rust-all_crate_deps | 13–21 | 62.8 / 45.9 | 1.37 | 51.3 (1.28) | 2.9 / 0.2 / 0.2 | 1.25 | 31.2 / 28.8 | 1.08 | 3.3 / 0.8 | 4.41 | 1566 / 552 | 2.8 | 539 |
| rules_rust-proto | 16–22 | 61.5 / 62.5 | 0.98 | 69.9 (1.05) | 3.4 / 0.2 / 0.1 | 1.67 | 93.2 / 94.0 | 0.99 | 4.2 / 2.9 | 1.48 | 1566 / 762 | 2.1 | 670 |
| tink-cc-examples | 19–44 | 15.8 / 10.0 | 1.58 | 30.0 (1.16) | 3.1 / 0.1 / 0.1 | 1.00 | 171.2 / 152.9 | 1.12 | 4.4 / 1.7 | 2.56 | 1140 / 499 | 2.3 | 496 |
| bazel-gazelle | 24–111 | 26.2 / 33.9 | 0.77 | 44.8 (0.88) | 4.6 / 0.2 / 0.2 | 1.25 | 113.7 / 87.5 | 1.30 | 14.6† / 12.1† | 1.21 | 1465 / 694 | 2.1 | 690 |
| cel-cpp | 22–57 | 23.7† / 22.2† | 1.07 | 24.5† (1.16) | 3.8† / 0.2† / 0.3† | 0.57 | 430.6† / 409.8† | 1.05 | 312.4† / 312.8† | 1.00 | 1527 / 574 | 2.7 | 583 |
| examples-bzlmod-03 | 13–15 | 7.4† / 2.5† | 2.96 | 3.3† (3.38) | 1.9† / 0.1† / 0.1† | 2.00 | 2.0† / 0.1† | 20.10 | 2.1† / 0.1† | 21.10 | 430 / 81 | 5.3 | 80 |
| examples-configurations | 20–24 | 7.2† / 3.5† | 2.06 | 4.9† (1.92) | 1.8† / 0.2† / 0.2† | 0.80 | 1.7† / 0.1† | 11.40 | 1.7† / 0.1† | 11.40 | 618 / 95 | 6.5 | 97 |
| grpc | 29–57 | 35.5 / 37.9 | 0.94 | 42.4 (1.21) | 5.5 / 0.3 / 0.2 | 1.75 | 613.9 / 571.0 | 1.08 | — / — | — | 1764 / 1061 | 1.7 | 1059 |
| re2 | 24–46 | 11.6† / 8.2† | 1.41 | 8.2† (1.99) | 2.7† / 0.1† / 0.9† | 0.16 | 26.8† / 25.5† | 1.05 | 343.2† / 337.1† | 1.02 | 978 / 282 | 3.5 | 282 |
| riegeli | 16–32 | 24.3† / 18.9† | 1.29 | 17.0† (2.25) | 3.7† / 0.2† / 2.3† | 0.11 | 126.5† / 141.1† | 0.90 | 12.1† / 11.4† | 1.06 | 1336 / 625 | 2.1 | 626 |
| rules_cc | 49–72 | 21.3† / 19.0† | 1.12 | 19.1† (2.03) | 5.6† / 0.5† / 5.4† | 0.08 | 104.6† / 121.1† | 0.86 | 7.6† / 6.9† | 1.10 | 2105 / 1483 | 1.4 | 1480 |
| bazel-remote | 17–28 | 24.0† / 23.8† | 1.01 | 26.0† (1.16) | 4.2† / 0.3† / 2.2† | 0.14 | 36.4† / 34.5† | 1.05 | 8.7† / 6.9† | 1.25 | 1440 / 749 | 1.9 | 750 |
| capnproto | 42–60 | 17.1 / 8.2 | 2.09 | 11.5 (1.48) | 3.1 / 0.1 / 0.1 | 1.00 | 35.4† / 36.4† | 0.97 | 13.3† / 11.3† | 1.17 | 1099 / 348 | 3.2 | 346 |
| examples-frontend | 26–34 | 30.6 / 28.2 | 1.08 | 40.2 (1.41) | 5.4 / 0.4 / 0.2 | 1.64 | 24.6 / 29.2 | 0.84 | 8.8 / 8.1 | 1.09 | 1667 / 1381 | 1.2 | 1394 |
| examples-java-maven | 18–24 | 29.0 / 32.3 | 0.90 | 34.2 (1.16) | 3.0 / 0.2 / 0.2 | 1.00 | 7.4 / 5.0 | 1.47 | 6.3 / 2.6 | 2.45 | 1153 / 421 | 2.7 | 431 |
| examples-java-tutorial | 21–23 | 21.4† / 15.0† | 1.43 | 15.8† (1.49) | 3.0† / 0.1† / 0.3† | 0.50 | 5.5† / 3.5† | 1.57 | 3.1† / 0.7† | 4.44 | 746 / 274 | 2.7 | 276 |
| examples-rust-deps-cargo | 15–22 | 36.8 / 25.1 | 1.46 | 29.2 (1.44) | 2.6 / 0.1 / 0.1 | 1.00 | 24.9 / 23.0 | 1.08 | 3.0† / 0.5† | 6.58 | 1093 / 354 | 3.1 | 354 |
| junit5-starter | 24–30 | 21.7 / 17.7 | 1.23 | 63.7 (1.50) | 3.1 / 0.1 / 0.1 | 1.00 | 6.7 / 4.5 | 1.48 | 3.9 / 1.2 | 3.26 | 1257 / 412 | 3.1 | 428 |
| protobuf | 42–130 | 44.7† / 45.3† | 0.99 | 53.6† (0.94) | 7.6† / 0.6† / 11.4† | 0.05 | 619.6† / 645.4† | 0.96 | — / — | — | 2606 / 2420 | 1.1 | 2416 |
| rules_foreign_cc-examples | 19–32 | 15.8 / 11.6 | 1.35 | 13.8 (1.98) | 3.6 / 0.2 / 0.2 | 1.00 | 20.9 / 16.3 | 1.28 | 4.3 / 1.2 | 3.57 | 1250 / 606 | 2.1 | 622 |
| rules_java | 13–26 | 27.5 / 33.8 | 0.82 | 33.0 (0.92) | 4.7 / 0.2 / 0.1 | 1.67 | 7.7 / 4.1 | 1.87 | 7.1 / 7.1 | 1.01 | 1603 / 1474 | 1.1 | 1472 |
| rules_kotlin | 19–233 | 33.5 / 38.6 | 0.87 | 44.4 (1.16) | 4.5 / 0.3 / 0.1 | 2.33 | 61.4 / 60.4 | 1.02 | 710.8 / 755.9 | 0.94 | 1774 / 1235 | 1.4 | 1228 |
| rules_lint-python | 13–18 | 26.4 / 24.2 | 1.09 | 25.5 (1.11) | 3.6 / 0.3 / 0.1 | 2.00 | 23.2† / 20.6† | 1.13 | 4.5† / 1.4† | 3.20 | 1526 / 635 | 2.4 | 637 |
| rules_nodejs-smoke | 16–24 | 12.3 / 8.7 | 1.42 | 9.1 (3.63) | 3.3 / 0.5 / 0.2 | 2.25 | 3.4 / 1.4 | 2.50 | 3.1 / 0.6 | 5.58 | 1284 / 588 | 2.2 | 580 |
| rules_pkg | 16–23 | 19.3 / 13.5 | 1.43 | 18.7 (1.11) | 2.9 / 0.2 / 0.1 | 1.33 | 85.5† / 82.8† | 1.03 | 5.5† / 6.1† | 0.90 | 1247 / 538 | 2.3 | 542 |
| rules_py | 18–38 | 39.5 / 54.9 | 0.72 | 55.0 (0.75) | 7.4 / 0.7 / 0.2 | 2.60 | 184.7 / 192.1 | 0.96 | 12.4† / 10.8† | 1.15 | 3280 / 3866 | 0.8 | 3928 |
| rules_rust-sys | 11–19 | 48.5 / 17.3 | 2.81 | 20.8 (1.40) | 7.5 / 0.2 / 5.4 | 0.05 | 33.5 / 31.0 | 1.08 | 8.0 / 5.9 | 1.37 | 1264 / 376 | 3.4 | 398 |
| rules_scala-scala3 | 14–15 | 18.4 / 12.6 | 1.46 | 20.1 (1.03) | 3.1 / 0.2 / 0.1 | 1.33 | 10.3† / 9.7† | 1.06 | 4.1† / 1.9† | 2.15 | 811 / 316 | 2.6 | 348 |
| rules_ts-examples | 19–30 | 17.4 / 11.8 | 1.47 | 15.5 (2.45) | 3.8 / 0.3 / 2.0 | 0.15 | 96.0 / 92.3 | 1.04 | 4.8 / 2.3 | 2.11 | 1401 / 521 | 2.7 | 530 |
| rules_zig | 16–24 | 26.5 / 30.8 | 0.86 | 34.3 (0.96) | 11.2 / 0.4 / 8.8 | 0.05 | 34.3 / 32.1 | 1.07 | 12.6 / 11.0 | 1.14 | 1829 / 1074 | 1.7 | 1075 |
| with_cfg-examples | 41–64 | 31.8 / 25.0 | 1.27 | 32.1 (1.55) | 8.0 / 0.3 / 0.1 | 2.00 | 12.8 / 6.3 | 2.03 | 5.4 / 1.2 | 4.48 | 1735 / 886 | 2.0 | 885 |
| yalantinglibs | 16–26 | 10.4 / 4.8 | 2.15 | 14.2 (1.39) | 3.0 / 0.2 / 0.1 | 1.33 | 69.9† / 63.7† | 1.10 | 52.8† / 50.5† | 1.04 | 789 / 229 | 3.5 | 232 |
| aspect-bazel-examples | 19–49 | 151.4 / 91.1 | 1.66 | 103.0 (1.51) | 9.3 / 0.7 / 0.3 | 2.17 | 146.5 / 158.2 | 0.93 | 23.6† / 36.9† | 0.64 | 2208 / 1968 | 1.1 | 1909 |
| bazel-skylib | 55–88 | 22.0 / 16.3 | 1.34 | 46.3 (0.87) | 4.8 / 0.2 / 0.2 | 1.25 | 105.0 / 101.8† | 1.03 | 4.7† / 1.9† | 2.47 | 1301 / 464 | 2.8 | 471 |
| flatbuffers | 26–32 | 13.9† / 6.1† | 2.30 | 7.7† (3.21) | 2.4† / 0.2† / 0.3† | 0.71 | 3.1† / 0.4† | 7.80 | 2.6† / 0.4† | 6.40 | 858 / 209 | 4.1 | 197 |
| rules_jvm_external-simple | 22–32 | 42.1† / 21.1† | 1.99 | 29.9† (3.90) | 3.8† / 0.3† / 0.3† | 1.00 | 3.7† / 1.6† | 2.35 | 3.5† / 1.3† | 2.71 | 1611 / 535 | 3.0 | 528 |
| rules_python-bzlmod | 20–31 | 39.1 / 27.1 | 1.44 | 32.6 (1.37) | 4.1 / 0.5 / 0.1 | 3.33 | 42.9 / 37.0 | 1.16 | 6.7 / 5.8 | 1.15 | 1822 / 1566 | 1.2 | 2575 |

- **Cold `build --nobuild //...`:** bazel-rs is faster or even on 52 of 64
  (median 1.41×; corpus-rerun5 57, 1.46×). Slower by more than 10%:
  rules-template (34.6 against 22.5 s, 0.65×, at loads of 53–114; A/B
  15.3 against 21.2), rules_py (0.72×; 0.75× in corpus-rerun5), bazel-gazelle
  (0.77×), rules_java (0.82×), rules_zig (0.86×), rules_kotlin (0.87×) and
  examples-java-maven (0.90×). Apart from rules-template, bazel-rs's own
  times on these are corpus-rerun5's or lower (bazel-gazelle 44.8 → 33.9 s,
  rules_kotlin 44.4 → 38.6, rules_zig 34.3 → 30.8); genuine's fell more.
  bazel-rs's own cold time rose by more than 10% and 1 s on one project
  only: riegeli (17.0 → 18.9 s, at the same CPU time; genuine 38.2 → 24.3).
- **Warm `build --nobuild`:** 0.05–0.3 s on 53 of 64 (corpus-rerun5 50).
  cel-cpp's failing warm run saves and hits a snapshot now (4.4 → 0.35 s;
  genuine's server 0.2). Still without one: a failed analysis (protobuf
  11.4 s against the server's 0.6, rules_cc 5.4, riegeli 2.3, bazel-remote
  2.2, re2 0.95), `--lockfile_mode=off` (rules_zig 8.8, rules_rust-sys
  5.4), a printing repository rule (rules_ts-examples 2.0); OpenROAD 1.35 s
  against the server's 0.9.
- **Full build:** faster or even on 52 of 64 (median 1.12×; corpus-rerun5
  51, 1.15×). OpenROAD `//:openroad` 1,303.9 against 1,239.3 s (0.95×;
  0.97× in corpus-rerun5). Slower by more than 10%: rules_cc (121.1
  against 104.6 s, 0.86×, at loads up to 72; A/B 99.8 against 96.9, 0.5.20
  100.3), examples-frontend (29.2 against 24.6, 0.84×; was 0.61×) and
  riegeli (141.1 against 126.5, 0.90×; bazel-rs's own time unchanged, 140.9
  in corpus-rerun5). googletest (0.80× in corpus-rerun5) is even (0.98×),
  rules_py 0.96× (was 0.88×).
- **Tests:** faster or even on 57 of 61 (median 2.56×; corpus-rerun5 52,
  2.48×). Slower by more than 10%: aspect-bazel-examples only (C9's
  `test_container`).
- **Memory:** bazel-rs's cold peak RSS is lower on 62 of 64 (median 2.77×;
  corpus-rerun5 60, 2.75×). rules_python-bzlmod is below genuine now
  (1,566 against 1,822 MB; was 2,575: mem5). Higher: OpenROAD (3,787
  against 2,923, 0.77×) and rules_py (3,866 against 3,280, 0.85×). The sum
  of bazel-rs's peaks 44.7 → 43.7 GB; one other project moved by more than
  10% and 50 MB, rules_rust-proto (670 → 762 MB), within its spread in the
  A/B (650–734 MB on both versions).

**Controlled A/B: 0.5.20 against 0.5.33 (and genuine).** After the corpus,
the same command on fresh states in alternating rounds (0.5.20, 0.5.33,
genuine; then 0.5.33, genuine, 0.5.20; then genuine, 0.5.20, 0.5.33), the
corpus's flags, workspace copies below `/home/coder`; median of three
(range) and median peak RSS, every run downloading as in the corpus. The
projects: every one whose bazel-rs time or peak rose by more than 10% in
the corpus beyond what genuine's did (rules_cc's build, rules-template's
cold run, rules_rust-proto's peak), rules_python-bzlmod's peak and
examples-frontend's build (P10; 436 standalone spawns, B103).

| project | command | genuine (s; MB) | 0.5.20 (s; MB) | 0.5.33 (s; MB) | 0.5.33 ÷ 0.5.20 (wall; CPU) |
|---|---|---|---|---|---|
| rules_cc | cold `build`, nothing shared | 96.9 (95.3–101.6); 1966 | 100.3 (96.4–103.5); 1478 | 99.8 (97.8–103.0); 1479 | 0.99; 1.01 |
| rules-template | cold `build --nobuild`, nothing shared | 21.2 (20.0–24.5); 1305 | 15.4 (14.8–18.1); 348 | 15.3 (14.8–19.1); 347 | 0.99; 0.91 |
| rules_python-bzlmod | cold `build --nobuild`, nothing shared | 38.3 (38.2–38.4); 1867 | 26.3 (26.2–27.9); 2574 | 26.9 (25.3–27.5); 1567 | 1.02; 0.98 |
| rules_rust-proto | cold `build --nobuild`, nothing shared | 35.0 (34.2–63.9); 1614 | 36.3 (24.4–64.8); 669 | 28.2 (24.8–60.5); 673 | 0.78; 0.98 |
| examples-frontend | `build` after a cold `--nobuild` (the corpus's order) | 26.5 (24.4–26.5); 1406 | 39.6 (36.5–40.3); 1322 | 29.4 (28.4–37.8); 1317 | 0.74; 0.88 |

- **Nothing got worse since 0.5.20.** rules_cc's build (99.8 against
  100.3 s) and rules-template's cold run (15.3 against 15.4, below
  genuine's 21.2) are 0.5.20's: the corpus's 121.1 and 34.6 s were the load
  (up to 72 and 114). rules_rust-proto's peak is 0.5.20's (673 against 669
  MB median, 650–734 over both versions' six runs); its first round was
  slow for all three tools (60–65 s, a download).
- **rules_python-bzlmod:** 1,567 MB against 0.5.20's 2,574 (genuine 1,867)
  at the same time (26.9 against 26.3 s): mem5 (rules_python's `python`
  extension's closures share one parameter list per function without
  default values; docs/MEMORY.md).
- **P10, examples-frontend's build:** 29.4 s against 0.5.20's 39.6
  (genuine 26.5; 1.11× of genuine, corpus-rerun5's A/B 1.43×), 12% less
  CPU, the same peak. Its 304 lifecycle hooks carry rules_js's default
  `no-sandbox` (436 standalone spawns in all): since B103 they run in the
  persistent execution root, their inputs placed there (P11), instead of
  staging ~8,900 inputs each into a private root, the staging cost P10
  named; P12 made sandbox staging cheaper. Not profiled further; the files
  are corpus-rerun5's but for C3, which is gone.

### Performance vs genuine (corpus-rerun5, 2026-12-16)

From the corpus-rerun5 run above (the released bazel-rs 0.5.20, the same
caps and method as corpus-rerun4: `--jobs=8`, bazel-rs capped at 6,144 MB,
genuine at `-Xmx6g`, one project at a time; "load" is the 1-minute load
sampled every 20 s during the project). Wall seconds; † a non-zero exit
(both tools exit alike on every phase of all 64). Each × is genuine ÷
bazel-rs, so above 1 means bazel-rs is faster or smaller; warm compares
bazel-rs's fresh process with genuine's warm server; peak RSS is the cold
`build --nobuild` run's. The "rerun4" columns are bazel-rs's own cold time
(with that run's ×) and peak RSS in corpus-rerun4. OpenROAD's build is
`build //:openroad` (by hand, `--jobs=8`); protobuf, grpc and OpenROAD run
no `test` phase. This run's load was higher and its downloads slower than
corpus-rerun4's (cold times of both tools rose on some projects), so the
controlled A/B after the table, not the "rerun4" columns, says whether
bazel-rs changed.

| project | load | cold g / rs (s) | × | rs cold rerun4 (×) | warm g-batch / g-server / rs (s) | × vs server | build g / rs (s) | × | test g / rs (s) | × | peak RSS cold g / rs (MB) | × | rs RSS rerun4 (MB) |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| abseil-cpp | 20–45 | 15.0 / 9.6 | 1.57 | 10.7 (1.39) | 3.5 / 0.2 / 0.2 | 1.25 | 140.1 / 127.9 | 1.10 | 59.9 / 62.6 | 0.96 | 1132 / 412 | 2.7 | 411 |
| abseil-py | 26–40 | 12.0 / 7.2 | 1.66 | 6.1 (1.87) | 2.9 / 0.3 / 0.1 | 2.00 | 4.5 / 1.0 | 4.46 | 13.4 / 11.1 | 1.21 | 786 / 236 | 3.3 | 238 |
| bb-storage | 8–37 | 160.8 / 121.2 | 1.33 | 110.6 (1.22) | 5.5 / 0.5 / 0.2 | 2.25 | 72.3 / 72.9 | 0.99 | 12.4 / 11.2 | 1.10 | 2008 / 1101 | 1.8 | 1141 |
| boringssl | 13–37 | 13.7 / 6.4 | 2.13 | 6.5 (2.02) | 3.6 / 0.3 / 0.2 | 1.50 | 50.5 / 50.2 | 1.01 | 21.5 / 18.2 | 1.18 | 833 / 248 | 3.4 | 248 |
| buildtools | 23–111 | 30.0 / 22.4 | 1.34 | 21.6 (1.13) | 6.8 / 0.4 / 0.3 | 1.33 | 71.2 / 51.6 | 1.38 | 7.3 / 3.7 | 2.00 | 1677 / 777 | 2.2 | 805 |
| diff.bzl | 29–58 | 21.4 / 14.7 | 1.45 | 15.5 (1.16) | 3.1 / 0.2 / 0.2 | 1.00 | 11.6 / 11.0 | 1.05 | 3.7 / 0.8 | 4.65 | 1181 / 329 | 3.6 | 339 |
| examples-bzlmod-01 | 15–17 | 12.2 / 5.8 | 2.09 | 5.9 (2.10) | 3.1 / 0.2 / 0.1 | 1.33 | 7.4 / 4.3 | 1.74 | 3.5† / 0.3† | 11.70 | 662 / 237 | 2.8 | 243 |
| examples-bzlmod-02 | 20–24 | 12.1 / 8.0 | 1.52 | 6.3 (1.80) | 2.8 / 0.1 / 0.1 | 1.00 | 6.7 / 4.5 | 1.51 | 3.5† / 0.5† | 7.69 | 727 / 243 | 3.0 | 246 |
| examples-bzlmod-04 | 10–16 | 32.6 / 4.7 | 6.93 | 4.8 (2.13) | 2.8 / 0.2 / 0.2 | 1.00 | 2.7 / 0.2 | 13.30 | 2.8† / 0.2† | 11.24 | 805 / 223 | 3.6 | 233 |
| examples-bzlmod-05 | 11–11 | 9.3 / 3.3 | 2.82 | 3.6 (2.47) | 2.4 / 0.1 / 0.1 | 3.00 | 2.7 / 0.1 | 26.60 | 2.5† / 0.1† | 25.10 | 417 / 78 | 5.4 | 80 |
| examples-bzlmod-06 | 12–15 | 8.7 / 3.6 | 2.44 | 3.6 (2.46) | 2.4 / 0.1 / 0.1 | 3.00 | 2.5 / 0.1 | 25.10 | 2.5† / 0.1† | 25.10 | 408 / 78 | 5.3 | 81 |
| examples-cpp-tutorial | 20–28 | 13.1 / 5.8 | 2.28 | 5.8 (2.08) | 2.9 / 0.1 / 0.1 | 1.00 | 3.1 / 0.6 | 5.65 | 3.2† / 0.3† | 10.53 | 760 / 230 | 3.3 | 233 |
| examples-rules | 11–13 | 14.2 / 8.1 | 1.77 | 7.7 (1.52) | 3.2 / 0.2 / 0.1 | 1.33 | 3.8 / 1.1 | 3.63 | 3.7 / 0.8 | 4.88 | 831 / 260 | 3.2 | 255 |
| examples-rust-ffi | 11–17 | 68.3 / 17.9 | 3.83 | 16.5 (3.38) | 3.1 / 0.2 / 0.1 | 1.67 | 4.5 / 1.7 | 2.64 | 3.5† / 0.7† | 4.94 | 843 / 391 | 2.2 | 411 |
| googletest | 26–66 | 18.4 / 10.3 | 1.79 | 11.8 (1.63) | 3.3 / 0.2 / 0.1 | 1.33 | 40.1 / 50.0 | 0.80 | 11.0 / 10.1 | 1.09 | 1156 / 383 | 3.0 | 387 |
| grpc-gateway | 17–30 | 24.7 / 20.4 | 1.21 | 23.7 (1.04) | 4.1 / 0.3 / 0.2 | 1.50 | 35.4 / 31.7 | 1.12 | 4.8 / 1.0 | 4.78 | 1531 / 495 | 3.1 | 520 |
| highway | 13–69 | 27.6 / 6.4 | 4.29 | 7.6 (1.63) | 3.0 / 0.2 / 0.1 | 1.33 | 373.2 / 338.6 | 1.10 | 777.8 / 796.5 | 0.98 | 673 / 246 | 2.7 | 248 |
| limdor-cpp | 10–11 | 11.9 / 6.1 | 1.94 | 6.0 (1.80) | 2.9 / 0.2 / 0.1 | 1.67 | 4.0 / 0.7 | 5.74 | 5.6 / 1.5 | 3.84 | 782 / 245 | 3.2 | 246 |
| limdor-rust | 12–15 | 29.3 / 21.8 | 1.35 | 20.2 (1.39) | 3.3 / 0.2 / 0.1 | 1.33 | 4.9 / 1.8 | 2.69 | 3.3 / 0.6 | 5.52 | 801 / 465 | 1.7 | 480 |
| openroad (`//:openroad`) | 14–108 | 127.3 / 119.7 | 1.06 | 82.3 (0.87) | 8.7 / 0.7 / 1.4 | 0.52 | 1285.7 / 1325.6 | 0.97 | — / — | — | 2907 / 3826 | 0.8 | 3867 |
| rules-template | 25–50 | 28.2 / 31.6 | 0.89 | 21.4 (1.23) | 4.0 / 0.2 / 0.2 | 1.25 | 26.4 / 23.5 | 1.12 | 3.8 / 0.8 | 4.71 | 1351 / 349 | 3.9 | 377 |
| rules_buf-bzlmod | 9–43 | 27.4 / 24.7 | 1.11 | 25.6 (1.10) | 5.5 / 0.3 / 0.2 | 1.20 | 91.7 / 82.6 | 1.11 | 4.9 / 0.9 | 5.40 | 1354 / 390 | 3.5 | 396 |
| rules_go-basic_gazelle | 11–42 | 30.4 / 20.7 | 1.47 | 20.4 (1.24) | 3.6 / 0.3 / 0.2 | 1.50 | 30.6 / 28.2 | 1.08 | 4.0 / 0.7 | 5.74 | 1287 / 367 | 3.5 | 376 |
| rules_js-e2e-bzlmod | 7–15 | 20.0 / 11.6 | 1.72 | 11.2 (1.59) | 3.5 / 0.3 / 0.2 | 1.20 | 8.9 / 6.8 | 1.30 | 4.0 / 1.4 | 2.96 | 1224 / 478 | 2.6 | 485 |
| rules_lint-shell | 16–33 | 27.1 / 22.0 | 1.23 | 22.4 (1.15) | 3.5 / 0.3 / 0.2 | 1.50 | 24.5 / 21.8 | 1.12 | 3.9 / 0.7 | 5.95 | 1226 / 430 | 2.9 | 429 |
| rules_oci-smoke | 8–9 | 35.4 / 9.2 | 3.86 | 8.3 (1.93) | 2.9 / 0.2 / 0.2 | 1.00 | 3.2 / 0.7 | 4.94 | 3.4 / 1.4 | 2.44 | 784 / 279 | 2.8 | 287 |
| rules_python-pip_parse | 20–39 | 36.5 / 31.6 | 1.15 | 28.2 (1.18) | 3.5 / 0.4 / 0.2 | 2.00 | 4.4 / 1.1 | 4.17 | 4.6 / 1.9 | 2.48 | 1639 / 739 | 2.2 | 745 |
| rules_rust-all_crate_deps | 16–27 | 65.7 / 51.3 | 1.28 | 49.4 (1.31) | 3.3 / 0.3 / 0.2 | 1.50 | 34.2 / 30.7 | 1.11 | 4.1 / 0.8 | 5.15 | 1579 / 539 | 2.9 | 536 |
| rules_rust-proto | 10–36 | 73.2 / 69.9 | 1.05 | 65.4 (1.05) | 3.9 / 0.3 / 0.2 | 1.50 | 106.6 / 99.6 | 1.07 | 4.7 / 3.3 | 1.43 | 1657 / 670 | 2.5 | 686 |
| tink-cc-examples | 28–93 | 34.8 / 30.0 | 1.16 | 12.6 (1.51) | 3.7 / 0.2 / 0.2 | 1.00 | 183.4 / 185.0 | 0.99 | 5.0 / 1.9 | 2.63 | 1248 / 496 | 2.5 | 507 |
| bazel-gazelle | 35–83 | 39.3 / 44.8 | 0.88 | 34.6 (0.89) | 4.5 / 0.3 / 0.1 | 2.00 | 100.2 / 103.5 | 0.97 | 47.7† / 51.0† | 0.93 | 1525 / 690 | 2.2 | 710 |
| bazel-skylib | 18–29 | 40.2 / 46.3 | 0.87 | 16.2 (1.24) | 3.5 / 0.3 / 0.2 | 1.55 | 96.5 / 89.0 | 1.08 | 4.4† / 2.1† | 2.12 | 1386 / 471 | 2.9 | 475 |
| cel-cpp | 14–99 | 28.4† / 24.5† | 1.16 | 23.0† (0.99) | 4.0† / 0.2† / 4.4† | 0.06 | 430.3† / 451.5† | 0.95 | 314.5† / 313.5† | 1.00 | 1478 / 583 | 2.5 | 603 |
| examples-bzlmod-03 | 17–19 | 11.2† / 3.3† | 3.38 | 3.6† (2.65) | 2.4† / 0.1† / 0.1† | 1.50 | 2.6† / 0.1† | 25.60 | 2.5† / 0.1† | 24.60 | 412 / 80 | 5.1 | 83 |
| examples-configurations | 13–15 | 9.3† / 4.9† | 1.92 | 4.6† (1.97) | 2.2† / 0.2† / 0.2† | 1.00 | 2.1† / 0.2† | 10.30 | 2.1† / 0.2† | 10.55 | 603 / 97 | 6.2 | 101 |
| grpc | 15–65 | 51.3 / 42.4 | 1.21 | 41.4 (1.02) | 5.0 / 0.3 / 0.2 | 1.20 | 605.1 / 621.5 | 0.97 | — / — | — | 1631 / 1059 | 1.5 | 1070 |
| re2 | 10–72 | 16.2† / 8.2† | 1.99 | 8.4† (1.48) | 3.1† / 0.2† / 1.1† | 0.19 | 26.6† / 26.7† | 0.99 | 331.7† / 322.7† | 1.03 | 1023 / 282 | 3.6 | 280 |
| riegeli | 21–65 | 38.2† / 17.0† | 2.25 | 17.4† (1.73) | 4.2† / 0.2† / 2.5† | 0.10 | 140.4† / 140.9† | 1.00 | 12.0† / 14.0† | 0.86 | 1408 / 626 | 2.2 | 659 |
| rules_cc | 16–57 | 38.9† / 19.1† | 2.03 | 16.6† (1.06) | 7.1† / 0.5† / 4.7† | 0.11 | 106.8† / 90.8† | 1.18 | 7.2† / 7.4† | 0.97 | 2292 / 1480 | 1.5 | 1480 |
| bazel-remote | 15–29 | 30.1† / 26.0† | 1.16 | 26.7† (1.04) | 4.7† / 0.3† / 2.3† | 0.13 | 39.1† / 37.9† | 1.03 | 9.3† / 7.4† | 1.25 | 1464 / 750 | 2.0 | 750 |
| capnproto | 11–28 | 17.1 / 11.5 | 1.48 | 10.3 (1.73) | 3.6 / 0.2 / 0.2 | 1.00 | 39.2† / 34.2† | 1.14 | 14.1† / 12.0† | 1.18 | 1059 / 346 | 3.1 | 355 |
| examples-frontend | 10–29 | 56.8 / 40.2 | 1.41 | 119.9† (0.73) | 5.2 / 0.3 / 0.2 | 1.40 | 27.6 / 45.1 | 0.61 | 10.1 / 9.7 | 1.04 | 1473 / 1394 | 1.1 | 1472 |
| examples-java-maven | 18–33 | 39.7 / 34.2 | 1.16 | 26.7 (1.09) | 4.9 / 0.2 / 0.2 | 1.00 | 8.1 / 5.5 | 1.47 | 6.3 / 2.8 | 2.23 | 1328 / 431 | 3.1 | 426 |
| examples-java-tutorial | 23–35 | 23.6† / 15.8† | 1.49 | 13.8† (1.27) | 3.1† / 0.2† / 0.7† | 0.36 | 6.0† / 3.9† | 1.55 | 3.4† / 0.8† | 4.20 | 759 / 276 | 2.8 | 281 |
| examples-rust-deps-cargo | 14–19 | 42.0 / 29.2 | 1.44 | 27.5 (1.42) | 3.2 / 0.2 / 0.1 | 1.67 | 27.2 / 24.3 | 1.12 | 3.5† / 0.5† | 7.02 | 1035 / 354 | 2.9 | 350 |
| junit5-starter | 13–33 | 95.5 / 63.7 | 1.50 | 16.4 (1.44) | 3.5 / 0.2 / 0.1 | 1.67 | 8.1 / 5.1 | 1.58 | 4.6 / 1.4 | 3.36 | 1274 / 428 | 3.0 | 438 |
| protobuf | 16–111 | 50.5† / 53.6† | 0.94 | 43.6† (0.96) | 6.5† / 0.7† / 10.3† | 0.07 | 561.9† / 590.1† | 0.95 | — / — | — | 2407 / 2416 | 1.0 | 2433 |
| rules_foreign_cc-examples | 15–36 | 27.2 / 13.8 | 1.98 | 12.7 (1.40) | 4.3 / 0.3 / 0.2 | 1.50 | 24.1 / 22.8 | 1.06 | 4.6 / 1.3 | 3.55 | 1327 / 622 | 2.1 | 627 |
| rules_java | 11–22 | 30.2 / 33.0 | 0.92 | 27.2 (0.93) | 4.7 / 0.4 / 0.2 | 2.00 | 8.7 / 4.6 | 1.90 | 8.1 / 8.0 | 1.01 | 1646 / 1472 | 1.1 | 1455 |
| rules_kotlin | 19–179 | 51.7 / 44.4 | 1.16 | 33.8 (0.87) | 4.9 / 0.5 / 0.2 | 2.04 | 106.1 / 68.1 | 1.56 | 873.3 / 746.1 | 1.17 | 1832 / 1228 | 1.5 | 1235 |
| rules_lint-python | 17–27 | 28.3 / 25.5 | 1.11 | 29.2 (1.23) | 3.9 / 0.3 / 0.2 | 1.50 | 25.5† / 22.2† | 1.15 | 5.0† / 1.7† | 3.01 | 1461 / 637 | 2.3 | 643 |
| rules_nodejs-smoke | 10–13 | 33.0 / 9.1 | 3.63 | 9.9 (1.51) | 3.6 / 0.5 / 0.1 | 3.33 | 4.0 / 1.7 | 2.42 | 3.8 / 0.6 | 6.37 | 1263 / 580 | 2.2 | 602 |
| rules_pkg | 32–78 | 20.8 / 18.7 | 1.11 | 16.1 (1.08) | 6.1 / 0.3 / 0.2 | 1.75 | 106.4† / 91.7† | 1.16 | 6.0† / 7.2† | 0.84 | 1287 / 542 | 2.4 | 548 |
| rules_py | 9–57 | 41.3 / 55.0 | 0.75 | 54.2 (0.67) | 8.0 / 1.1 / 0.3 | 3.70 | 199.6 / 226.2 | 0.88 | 13.9† / 12.0† | 1.16 | 3361 / 3928 | 0.9 | 3962 |
| rules_rust-sys | 26–42 | 29.1 / 20.8 | 1.40 | 19.5 (1.18) | 11.6 / 0.2 / 7.7 | 0.03 | 41.6 / 32.9 | 1.27 | 9.9 / 7.3 | 1.35 | 1352 / 398 | 3.4 | 392 |
| rules_scala-scala3 | 26–53 | 20.6 / 20.1 | 1.03 | 12.5 (1.48) | 11.4 / 0.1 / 0.1 | 1.00 | 11.7† / 10.8† | 1.08 | 4.8† / 2.4† | 1.98 | 788 / 348 | 2.3 | 353 |
| rules_ts-examples | 12–124 | 38.0 / 15.5 | 2.45 | 14.2 (1.25) | 3.9 / 0.4 / 2.4 | 0.17 | 130.0 / 120.6 | 1.08 | 7.4 / 3.3 | 2.27 | 1393 / 530 | 2.6 | 528 |
| rules_zig | 17–36 | 33.1 / 34.3 | 0.96 | 33.2 (0.95) | 13.6 / 0.6 / 11.3 | 0.05 | 41.5 / 35.3 | 1.18 | 16.3 / 13.6 | 1.20 | 2036 / 1075 | 1.9 | 1090 |
| with_cfg-examples | 18–64 | 49.8 / 32.1 | 1.55 | 22.4 (1.35) | 7.3 / 0.4 / 0.1 | 2.67 | 10.3 / 6.4 | 1.60 | 4.7 / 1.6 | 2.99 | 1994 / 885 | 2.3 | 878 |
| yalantinglibs | 18–77 | 19.7 / 14.2 | 1.39 | 6.3 (1.92) | 2.9 / 0.1 / 0.1 | 1.00 | 79.6† / 65.2† | 1.22 | 54.4† / 60.7† | 0.90 | 711 / 232 | 3.1 | 238 |
| aspect-bazel-examples | 18–47 | 155.8 / 103.0 | 1.51 | 93.2 (1.42) | 6.4 / 1.0 / 0.3 | 2.86 | 145.4 / 160.7 | 0.90 | 26.2† / 37.0† | 0.71 | 2210 / 1909 | 1.2 | 1924 |
| flatbuffers | 48–59 | 24.6† / 7.7† | 3.21 | 6.9† (2.64) | 3.9† / 0.3† / 0.5† | 0.67 | 5.9† / 0.7† | 8.92 | 7.7† / 0.4† | 19.32 | 814 / 197 | 4.1 | 211 |
| rules_jvm_external-simple | 28–61 | 116.8† / 29.9† | 3.90 | 28.7† (2.03) | 3.9† / 0.3† / 1.4† | 0.24 | 3.8† / 1.5† | 2.62 | 4.1† / 1.4† | 3.05 | 1613 / 528 | 3.1 | 530 |
| rules_python-bzlmod | 12–17 | 44.6 / 32.6 | 1.37 | 30.3 (1.35) | 4.4 / 0.3 / 0.2 | 1.75 | 42.8 / 37.3 | 1.15 | 6.0 / 6.5 | 0.93 | 1803 / 2575 | 0.7 | 2577 |

- **Cold `build --nobuild //...`:** bazel-rs is faster or even on 57 of 64
  (median 1.46×; corpus-rerun4 55, 1.37×). Slower by more than 10%:
  rules_py (55.0 against 41.3 s, 0.75×; 0.67× in corpus-rerun4),
  bazel-gazelle (0.88×; 0.89×), bazel-skylib (46.3 against 40.2, 0.87×;
  1.24× in corpus-rerun4) and rules-template (31.6 against 28.2, 0.89×;
  1.23×). The last two are this run's network and load: in the A/B below
  bazel-rs is faster on both (16.5 against 19.8 s, 19.6 against 25.2).
  OpenROAD is at 1.06× (119.7 against 127.3 s) with both tools slowed by
  its downloads; examples-frontend at 1.41× now that its downloads
  succeed.
- **Warm `build --nobuild`:** 0.05–0.3 s on 50 of 64 (corpus-rerun4 49).
  No snapshot, as before: a failed analysis (protobuf 10.3 s against the
  server's 0.7, rules_cc 4.7, cel-cpp 4.4, riegeli 2.5, bazel-remote 2.3,
  rules_jvm_external-simple 1.4, re2 1.05, examples-java-tutorial 0.7),
  `--lockfile_mode=off` (rules_zig 11.3, rules_rust-sys 7.7), a printing
  repository rule (rules_ts-examples 2.4); OpenROAD 1.35 s against the
  server's 0.7, flatbuffers 0.45 (B82's failure), aspect-bazel-examples
  0.35. examples-frontend's warm run is 0.25 s now (97.1 in corpus-rerun4:
  B98's downloads).
- **Full build:** faster or even on 51 of 64 (median 1.15×; corpus-rerun4
  53, 1.13×). OpenROAD `//:openroad` 1,325.6 against 1,285.7 s (0.97×; the
  same CPU time). Slower by more than 10%: examples-frontend (45.1 against
  27.6 s, 0.61×: P10 below), googletest (50.0 against 40.1, 0.80×; even in
  the A/B: 52.4 against 52.7, 0.5.14 53.7) and rules_py (226.2 against
  199.6, 0.88×; 0.87× in corpus-rerun4).
- **Tests:** faster or even on 52 of 61 (median 2.48×; corpus-rerun4 51,
  2.34×). rules_py is faster than genuine now (12.0 against 13.9 s: P9).
  Slower by more than 10%: aspect-bazel-examples (C9's `test_container`),
  riegeli (14.0 against 12.0 s), rules_pkg (7.2 against 6.0) and
  yalantinglibs (60.7 against 54.4); the last three are `test` phases that
  build, at loads up to 65–78, and moved by less than 20% against
  corpus-rerun4's ratios.
- **Memory:** bazel-rs's cold peak RSS is lower on 60 of 64 (median 2.75×;
  corpus-rerun4 61, 2.7×). Higher: rules_python-bzlmod (2,575 against
  1,803 MB, 0.70×), OpenROAD (3,826 against 2,907, 0.76×) and rules_py
  (3,928 against 3,361, 0.86×); protobuf even (2,416 against 2,407). No
  project's bazel-rs peak moved by more than 10% since 0.5.14 (the sum
  45.3 → 44.7 GB).

**Controlled A/B: 0.5.14 against 0.5.20 (and genuine).** After the corpus,
the same command on fresh states in alternating rounds (0.5.14, 0.5.20,
genuine; then 0.5.20, genuine, 0.5.14; then genuine, 0.5.14, 0.5.20), the
corpus's flags, workspace copies below `/home/coder`; median of three
(range) and median peak RSS. "Nothing shared" is the corpus's cold run
(every run downloads). "Repositories fetched" isolates the analysis:
genuine with a shared, filled `--repository_cache` (its repo contents cache
there skips fetching), each bazel-rs version with its own filled
`--cache-dir` (the repository store) and a new workspace path per run (no
analysis snapshot). The "shared `--repository_cache`" rows give bazel-rs
no store (it extracts every archive again; genuine reuses its contents
cache), so they compare the two bazel-rs versions only.

| project | command | genuine (s; MB) | 0.5.14 (s; MB) | 0.5.20 (s; MB) | 0.5.20 ÷ 0.5.14 (wall; CPU) |
|---|---|---|---|---|---|
| openroad | cold `build --nobuild`, nothing shared | 72.3 (71.3–89.7); 2808 | 94.5 (91.9–125.1); 3844 | 116.0 (85.7–192.7); 3807 | 1.23; 0.89 |
| openroad | cold `--nobuild`, one shared filled `--repository_cache` | 14.7 (14.3–15.0); 2921 | 47.2 (46.6–47.5); 3908 | 38.2 (37.6–43.2); 3816 | 0.81; 0.84 |
| openroad | cold `--nobuild`, repositories fetched (genuine: shared repository cache; bazel-rs: its filled `--cache-dir`, a new workspace path) | 14.9 (14.5–15.2); 2708 | 24.2 (24.2–25.0); 3904 | 21.5 (21.4–23.3); 3764 | 0.89; 0.93 |
| rules_py | cold `build --nobuild`, nothing shared | 41.6 (40.2–44.4); 3283 | 67.0 (62.6–72.5); 3964 | 59.8 (58.9–59.9); 3957 | 0.89; 1.06 |
| rules_py | cold `--nobuild`, one shared filled `--repository_cache` | 10.3 (10.2–10.3); 2660 | 38.7 (33.6–42.1); 4005 | 31.8 (28.6–33.9); 4003 | 0.82; 0.94 |
| rules_py | cold `--nobuild`, repositories fetched (genuine: shared repository cache; bazel-rs: its filled `--cache-dir`, a new workspace path) | 10.5 (10.4–10.7); 2942 | 29.0 (26.7–29.6); 3951 | 28.0 (26.0–30.1); 3884 | 0.96; 1.05 |
| rules_python-bzlmod | cold `build --nobuild`, nothing shared | 42.1 (40.8–43.7); 1907 | 32.7 (30.0–38.4); 2577 | 29.4 (28.6–30.1); 2575 | 0.90; 0.92 |
| rules_python-bzlmod | cold `--nobuild`, repositories fetched (genuine: shared repository cache; bazel-rs: its filled `--cache-dir`, a new workspace path) | 14.4 (14.2–15.6); 1238 | 13.0 (12.7–17.3); 2574 | 12.4 (12.2–13.1); 2554 | 0.95; 0.88 |
| bazel-skylib | cold `build --nobuild`, nothing shared | 19.8 (19.1–20.5); 1224 | 18.2 (15.7–26.9); 472 | 16.5 (13.9–18.2); 466 | 0.91; 0.98 |
| rules-template | cold `build --nobuild`, nothing shared | 25.2 (24.4–26.9); 1237 | 21.5 (21.2–23.6); 368 | 19.6 (18.4–21.1); 343 | 0.91; 0.97 |
| rules_scala-scala3 | cold `build --nobuild`, nothing shared | 19.6 (17.8–30.1); 820 | 14.9 (12.9–19.7); 320 | 15.0 (13.4–16.9); 318 | 1.00; 1.12 |
| tink-cc-examples | cold `build --nobuild`, nothing shared | 15.9 (15.0–16.1); 1135 | 11.9 (11.6–14.9); 503 | 12.5 (9.2–12.6); 498 | 1.05; 0.90 |
| yalantinglibs | cold `build --nobuild`, nothing shared | 11.7 (11.3–14.0); 733 | 5.5 (5.0–8.1); 234 | 5.9 (4.4–6.0); 232 | 1.07; 0.93 |
| googletest | cold `build`, nothing shared | 52.7 (48.8–57.8); 1278 | 53.7 (53.6–56.7); 395 | 52.4 (51.1–54.7); 393 | 0.98; 0.99 |
| examples-frontend | `build` after a cold `--nobuild` (the corpus's order) | 26.9 (26.9–27.2); 1374 | 46.6 (41.2–48.8); 1333 | 38.6 (37.5–43.0); 1315 | 0.83; 1.03 |

- **Nothing got worse since 0.5.14.** Every 0.5.20 median is at or below
  0.5.14's but four: OpenROAD with nothing shared (its downloads: 86–193 s
  over the three runs, CPU 0.89× of 0.5.14's; with the repositories
  fetched 21.5 against 24.2 s) and rules_scala-scala3, tink-cc-examples and
  yalantinglibs (0.1–0.6 s, ranges overlapping). Peaks are the same or
  lower (0 to −7%). CPU, not wall: rules_scala-scala3's cold run takes
  about 1 s more (12.2 → 13.2 s; it fetches a hermetic CPython 3.11), P9's
  bytecode compile at publication (docs/PYTHON_BYTECODE.md), as designed.
- **rules_python-bzlmod (2.6 against 1.8–1.9 GB; corpus-rerun4 2.6 against
  1.9):** unchanged since 0.5.14 (A/B 2,577 → 2,575 MB). Not fetching: with
  every repository already in the store the peak is the same (2,554 MB;
  genuine 1,238). `BAZEL_RS_TIMING` and a 100 ms RSS timeline put it in
  the loading of `//...` (`select.discovered` → `select.loaded`): anonymous
  memory climbs about 0.7 GB/s, from 0.1 GB at 3.0 s to 2.55 GB at 6.6 s,
  and drops to 1.0 GB when loading ends (7.0 s); the analysis after it
  holds 0.9–1.2 GB (`BAZEL_RS_TIMING_ALLOC`: 372 MB of planning
  structures). Next step: a heap profile at `select.loaded`
  (docs/MEMORY.md, the jemalloc profiling build) to name what loading
  accumulates.
- **OpenROAD (3.8 against 2.9 GB; corpus-rerun4 3.9 against 3.1):** 3,844
  → 3,807 MB (A/B). The peak is at the end of analysis phase 1
  (`plan.eval_phase1_done`, 3.86 GB; 1.8 GB during loading). Its cold run
  (corpus 119.7 against 127.3 s) is download-bound here; with the
  repositories fetched bazel-rs takes 21.5 s (0.5.14 24.2) against
  genuine's 14.9.
- **rules_py (3.9 against 3.4 GB, cold 55.0 against 41.3 s; corpus-rerun4
  4.0 against 3.2 GB, 54 against 36 s):** A/B 59.8 s (0.5.14 67.0, genuine
  41.6), peak 3,957 MB (3,964; genuine 3,283). With the repositories
  fetched genuine takes 10.5 s and bazel-rs 28.0 s: fetching costs both
  about 31 s, and the gap is the analysis. Genuine spends 224–250 s of CPU
  in its 10.5 s (about 23 cores busy), bazel-rs 173–191 s in 28 s (about
  6.5): less work, much less parallelism. `BAZEL_RS_TIMING` of that run:
  the `config_conditions` stage adds up to 251 s over 421,009 evaluations
  in a 25.6 s analysis — more than the process's whole CPU time, so
  workers wait inside condition evaluation (OpenROAD: 132,583 evaluations,
  5.4 s). Peak 4.06 GB at the end of phase 1 (the evaluation graph), 3.5
  GB once the graph is dropped.
- **P10 (corpus-rerun5; 0.5.14 too): examples-frontend's build waits
  behind cheap actions.** 45.1 against 27.6 s in the corpus; in the A/B
  (`build //...` right after a cold `--nobuild`) 0.5.20 38.6 s, 0.5.14
  46.6, genuine 26.9, the same 9,445 actions (2,585 sandboxed). Their
  `--profile`s: genuine starts next.js's `JsRunBinary` (the long action of
  the critical path) at 13.3 s and ends the build at 25.8; bazel-rs starts
  it at 20.8 s and ends at 38.3. bazel-rs begins executing 2.8 s later
  (here it re-analyses: the cold run wrote the lockfile and saved no
  snapshot; in the corpus the warm phases had saved one); then the three
  critical-path steps after `NpmPackageExtract` (two `TsProject` and the
  `JsRunBinary`) each wait about 2.5 s for a job slot after their input is
  done, while all 8 slots run off-path `NpmLifecycleHook` (304 actions,
  85 s of work) and `NpmPackageExtract` actions; and the next.js build
  itself takes 15.1 against 12.5 s. bazel-rs orders ready actions by the longest chain
  of dependent actions, counted in actions (crate::scheduler `ready_key`;
  its comment cites Bazel's `PriorityTracker`, which 9.3.1 does not have).
  Genuine 9.3.1 runs its merged analysis and execution on a `ForkJoinPool`
  of `--jobs` threads in LIFO mode
  (QuiescingExecutorsImpl.getMergedAnalysisAndExecutionExecutor,
  NamedForkJoinPool with `asyncMode = false`), so an action readied by the
  one that just finished tends to run next on that thread. Hidden in
  corpus-rerun4 by B98's failing downloads. **Improved on a branch, then
  reverted before 0.5.25 (no gain on bwllaming/code's full build;
  docs/SCHEDULER.md, p10-ready-order):** two causes, measured with per-action timelines of
  both tools. (1) The order: by chain length the next.js chain waited
  15.4 s in all behind longer chains of cheap hooks. Ready actions now go
  by an estimated chain time: per mnemonic the mean time its executed
  actions held their job, with the chain length times the mean process
  time as a floor. (2) The actions hold their jobs longer: 201 s summed
  against genuine's 118 s, about as much process time; the rest is input
  staging (hooks ~8,900 inputs each: 35 s summed; the next.js action's
  18,360 inputs 8.7 s, its process 8.3 s). The next.js action is slower
  because of its staging, not CPU contention. A/B (3 rounds, medians):
  genuine 28.0 s, bazel-rs before 38.9, after 31.1; bazel-bin identical
  but for next.js's per-build files. The staging cost remains (open).

### Performance vs genuine (corpus-rerun4, 2026-12-08/09)

From the corpus-rerun4 run above (the released bazel-rs 0.5.14, the same
caps and method as corpus-rerun3: `--jobs=8`, bazel-rs capped at 6,144 MB,
genuine at `-Xmx6g`, one project at a time; "load" is the 1-minute load
sampled every 20 s during the project). Wall seconds; † a non-zero exit
(both tools exit alike on every phase of all 64). Each × is genuine ÷
bazel-rs, so above 1 means bazel-rs is faster or smaller; warm compares
bazel-rs's fresh process with genuine's warm server; peak RSS is the cold
`build --nobuild` run's. The "rerun3" columns are bazel-rs's own cold time
and peak RSS in that project's corpus-rerun3 row (or its later rerun).
OpenROAD's build is `build //:openroad` (by hand, `--jobs=8`); protobuf,
grpc and OpenROAD run no `test` phase.

| project | load | cold g / rs (s) | × | rs cold rerun3 (s) | warm g-batch / g-server / rs (s) | × vs server | build g / rs (s) | × | test g / rs (s) | × | peak RSS cold g / rs (MB) | × | rs RSS rerun3 (MB) |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| abseil-cpp | 5–15 | 14.9 / 10.7 | 1.39 | 10.2 | 3.6 / 0.2 / 0.2 | 1.25 | 131.3 / 123.4 | 1.06 | 84.5 / 72.4 | 1.17 | 1167 / 411 | 2.8 | 482 |
| abseil-py | 14–17 | 11.3 / 6.1 | 1.87 | 6.4 | 3.1 / 0.2 / 0.2 | 1.25 | 3.1 / 0.5 | 6.22 | 15.3 / 11.7 | 1.31 | 776 / 238 | 3.3 | 243 |
| bb-storage | 8–25 | 134.4 / 110.6 | 1.22 | 125.7 | 5.5 / 0.2 / 0.2 | 1.25 | 70.3 / 74.1 | 0.95 | 12.3 / 11.8 | 1.04 | 1906 / 1141 | 1.7 | 1255 |
| boringssl | 22–68 | 13.1 / 6.5 | 2.02 | 6.9 | 3.1 / 0.2 / 0.2 | 1.00 | 44.5 / 47.0 | 0.95 | 20.1 / 17.7 | 1.14 | 743 / 248 | 3.0 | 254 |
| buildtools | 18–70 | 24.3 / 21.6 | 1.13 | 22.2 | 4.6 / 0.3 / 0.2 | 1.75 | 51.0 / 49.6 | 1.03 | 8.4 / 4.2 | 2.00 | 1966 / 805 | 2.4 | 906 |
| diff.bzl | 19–30 | 17.9 / 15.5 | 1.16 | 14.3 | 3.6 / 0.2 / 0.2 | 1.25 | 11.7 / 11.2 | 1.04 | 3.8 / 0.9 | 4.19 | 1089 / 339 | 3.2 | 337 |
| examples-bzlmod-01 | 5–5 | 12.4 / 5.9 | 2.10 | 6.6 | 3.3 / 0.2 / 0.2 | 1.25 | 7.6 / 4.4 | 1.71 | 3.3† / 0.4† | 7.95 | 785 / 243 | 3.2 | 244 |
| examples-bzlmod-02 | 16–19 | 11.4 / 6.3 | 1.80 | 7.0 | 3.1 / 0.2 / 0.1 | 1.33 | 7.5 / 4.5 | 1.66 | 3.5† / 0.5† | 6.92 | 780 / 246 | 3.2 | 241 |
| examples-bzlmod-04 | 10–12 | 10.3 / 4.8 | 2.13 | 4.9 | 2.9 / 0.2 / 0.2 | 1.00 | 3.0 / 0.2 | 11.84 | 2.9† / 0.2† | 14.30 | 802 / 233 | 3.4 | 234 |
| examples-bzlmod-05 | 12–15 | 8.8 / 3.6 | 2.47 | 4.1 | 2.3 / 0.2 / 0.1 | 4.00 | 2.5 / 0.1 | 25.10 | 2.5† / 0.1† | 24.60 | 423 / 80 | 5.3 | 81 |
| examples-bzlmod-06 | 11–11 | 8.9 / 3.6 | 2.46 | 3.8 | 2.4 / 0.1 / 0.1 | 3.00 | 2.6 / 0.1 | 25.60 | 2.6† / 0.1† | 25.60 | 412 / 81 | 5.1 | 81 |
| examples-cpp-tutorial | 10–14 | 12.1 / 5.8 | 2.08 | 6.6 | 3.2 / 0.2 / 0.2 | 1.00 | 3.4 / 0.6 | 6.11 | 3.3† / 0.3† | 9.31 | 763 / 233 | 3.3 | 231 |
| examples-rules | 9–12 | 11.7 / 7.7 | 1.52 | 8.2 | 3.5 / 0.2 / 0.1 | 1.67 | 4.1 / 1.1 | 3.72 | 3.3 / 0.8 | 3.89 | 879 / 255 | 3.4 | 261 |
| examples-rust-ffi | 9–17 | 55.7 / 16.5 | 3.38 | 17.4 | 2.9 / 0.1 / 0.1 | 1.00 | 4.1 / 1.7 | 2.37 | 3.1† / 0.8† | 3.82 | 832 / 411 | 2.0 | 413 |
| googletest | 8–16 | 19.2 / 11.8 | 1.63 | 11.2 | 3.5 / 0.2 / 0.2 | 1.25 | 42.2 / 44.0 | 0.96 | 7.4 / 6.3 | 1.18 | 1199 / 387 | 3.1 | 407 |
| grpc-gateway | 13–20 | 24.6 / 23.7 | 1.04 | 26.3 | 4.4 / 0.2 / 0.2 | 1.25 | 35.6 / 32.4 | 1.10 | 4.9 / 1.1 | 4.30 | 1455 / 520 | 2.8 | 553 |
| highway | 5–82 | 12.4 / 7.6 | 1.63 | 7.5 | 3.3 / 0.2 / 0.1 | 1.67 | 367.4 / 336.8 | 1.09 | 731.2 / 771.1 | 0.95 | 729 / 248 | 2.9 | 257 |
| limdor-cpp | 9–12 | 10.8 / 6.0 | 1.80 | 6.8 | 3.1 / 0.2 / 0.2 | 1.00 | 3.3 / 0.6 | 5.52 | 3.2 / 0.7 | 4.51 | 774 / 246 | 3.1 | 248 |
| limdor-rust | 6–15 | 28.0 / 20.2 | 1.39 | 20.5 | 3.3 / 0.2 / 0.1 | 1.33 | 5.0 / 1.8 | 2.82 | 3.7 / 0.9 | 4.31 | 819 / 480 | 1.7 | 483 |
| openroad (`//:openroad`) | 12–111 | 71.6 / 82.3 | 0.87 | 121.2 | 8.3 / 0.6 / 1.4 | 0.40 | 1300.9 / 1290.1 | 1.01 | — / — | — | 3089 / 3867 | 0.8 | 4743 |
| rules-template | 17–29 | 26.4 / 21.4 | 1.23 | 23.0 | 3.7 / 0.3 / 0.2 | 1.50 | 26.5 / 23.6 | 1.12 | 4.1 / 0.9 | 4.59 | 1337 / 377 | 3.5 | 379 |
| rules_buf-bzlmod | 22–75 | 28.2 / 25.6 | 1.10 | 24.8 | 3.9 / 0.3 / 0.1 | 2.00 | 85.0 / 82.3 | 1.03 | 3.9 / 1.1 | 3.53 | 1243 / 396 | 3.1 | 414 |
| rules_go-basic_gazelle | 13–17 | 25.2 / 20.4 | 1.24 | 22.3 | 4.0 / 0.3 / 0.2 | 1.50 | 30.7 / 27.6 | 1.11 | 4.3 / 0.9 | 4.80 | 1250 / 376 | 3.3 | 417 |
| rules_js-e2e-bzlmod | 8–10 | 17.8 / 11.2 | 1.59 | 11.5 | 3.8 / 0.3 / 0.2 | 1.20 | 9.0 / 7.6 | 1.19 | 4.3 / 1.5 | 2.88 | 1209 / 485 | 2.5 | 468 |
| rules_lint-shell | 10–19 | 25.8 / 22.4 | 1.15 | 22.3 | 3.8 / 0.3 / 0.2 | 1.75 | 24.9 / 21.4 | 1.16 | 4.2 / 0.7 | 6.04 | 1225 / 429 | 2.9 | 454 |
| rules_oci-smoke | 7–10 | 16.0 / 8.3 | 1.93 | 9.3 | 3.0 / 0.2 / 0.2 | 1.25 | 3.4 / 0.8 | 4.20 | 3.6 / 1.4 | 2.46 | 778 / 287 | 2.7 | 287 |
| rules_python-pip_parse | 12–20 | 33.1 / 28.2 | 1.18 | 30.0 | 3.5 / 0.3 / 0.2 | 1.50 | 4.5 / 1.1 | 4.07 | 4.6 / 2.0 | 2.30 | 1609 / 745 | 2.2 | 763 |
| rules_rust-all_crate_deps | 7–21 | 64.6 / 49.4 | 1.31 | 54.3 | 3.5 / 0.2 / 0.2 | 1.25 | 34.6 / 31.0 | 1.12 | 4.2 / 1.0 | 4.14 | 1448 / 536 | 2.7 | 556 |
| rules_rust-proto | 10–55 | 68.7 / 65.4 | 1.05 | 71.3 | 4.1 / 0.2 / 0.2 | 1.25 | 102.1 / 105.5 | 0.97 | 4.8 / 3.4 | 1.42 | 1732 / 686 | 2.5 | 793 |
| tink-cc-examples | 18–31 | 19.1 / 12.6 | 1.51 | 13.7 | 3.6 / 0.2 / 0.1 | 1.67 | 169.2 / 164.8 | 1.03 | 4.5 / 1.9 | 2.34 | 1209 / 507 | 2.4 | 536 |
| bazel-gazelle | 8–43 | 30.9 / 34.6 | 0.89 | 39.3 | 4.8 / 0.2 / 0.2 | 1.25 | 100.2 / 93.8 | 1.07 | 41.3† / 39.8† | 1.04 | 1489 / 710 | 2.1 | 740 |
| bazel-skylib | 14–25 | 20.2 / 16.2 | 1.24 | 23.7 | 3.5 / 0.3 / 0.2 | 1.50 | 85.8 / 86.6 | 0.99 | 4.2† / 2.3† | 1.85 | 1297 / 475 | 2.7 | 494 |
| cel-cpp | 7–22 | 22.8† / 23.0† | 0.99 | 27.9 | 3.9† / 0.3† / 4.7† | 0.06 | 434.2† / 424.4† | 1.02 | 314.8† / 314.3† | 1.00 | 1414 / 603 | 2.3 | 742 |
| examples-bzlmod-03 | 13–15 | 9.4† / 3.6† | 2.65 | 3.6 | 2.5† / 0.1† / 0.1† | 1.50 | 2.7† / 0.1† | 18.07 | 2.5† / 0.1† | 25.10 | 414 / 83 | 5.0 | 83 |
| examples-configurations | 12–14 | 9.1† / 4.6† | 1.97 | 5.3 | 2.1† / 0.1† / 0.2† | 0.60 | 2.2† / 0.2† | 11.05 | 2.2† / 0.2† | 10.80 | 570 / 101 | 5.6 | 103 |
| grpc | 8–28 | 42.1 / 41.4 | 1.02 | 46.8 | 5.2 / 0.4 / 0.2 | 1.60 | 590.7 / 593.5 | 1.00 | — / — | — | 1595 / 1070 | 1.5 | 1145 |
| re2 | 8–48 | 12.4† / 8.4† | 1.48 | 7.7 | 3.6† / 0.3† / 1.1† | 0.26 | 26.9† / 26.4† | 1.02 | 322.8† / 332.6† | 0.97 | 1021 / 280 | 3.6 | 295 |
| riegeli | 21–32 | 30.0† / 17.4† | 1.73 | 18.6 | 3.7† / 0.2† / 2.6† | 0.10 | 135.1† / 129.1† | 1.05 | 10.4† / 10.3† | 1.01 | 1379 / 659 | 2.1 | 684 |
| rules_cc | 14–27 | 17.6† / 16.6† | 1.06 | 17.9 | 5.3† / 0.8† / 4.9† | 0.16 | 88.0† / 92.0† | 0.96 | 7.2† / 8.4† | 0.85 | 2227 / 1480 | 1.5 | 1748 |
| bazel-remote | 13–88 | 27.6† / 26.7† | 1.04 | 28.6 | 5.1† / 0.4† / 2.7† | 0.15 | 39.9† / 37.4† | 1.07 | 9.2† / 7.6† | 1.22 | 1490 / 750 | 2.0 | 840 |
| capnproto | 12–15 | 17.8 / 10.3 | 1.73 | 10.5 | 3.2 / 0.2 / 0.1 | 1.33 | 39.1† / 34.4† | 1.14 | 14.2† / 12.0† | 1.18 | 1022 / 355 | 2.9 | 364 |
| examples-frontend | 5–20 | 88.0† / 119.9† | 0.73 | 123.6 | 60.7† / 110.7† / 97.1† | 1.14 | 60.6† / 133.1† | 0.46 | 61.0† / 105.6† | 0.58 | 1789 / 1472 | 1.2 | 1604 |
| examples-java-maven | 9–19 | 29.0 / 26.7 | 1.09 | 28.3 | 3.7 / 0.2 / 0.2 | 1.00 | 9.1 / 6.1 | 1.49 | 7.8 / 3.0 | 2.62 | 1167 / 426 | 2.7 | 447 |
| examples-java-tutorial | 15–21 | 17.5† / 13.8† | 1.27 | 17.7 | 3.4† / 0.2† / 0.8† | 0.27 | 6.4† / 4.1† | 1.55 | 3.7† / 1.0† | 3.72 | 864 / 281 | 3.1 | 277 |
| examples-rust-deps-cargo | 9–16 | 39.0 / 27.5 | 1.42 | 29.8 | 3.4 / 0.2 / 0.2 | 1.25 | 27.6 / 24.4 | 1.13 | 3.7† / 0.7† | 5.63 | 1057 / 350 | 3.0 | 366 |
| junit5-starter | 9–16 | 23.6 / 16.4 | 1.44 | 18.8 | 3.8 / 0.2 / 0.2 | 1.25 | 8.5 / 5.4 | 1.57 | 4.4 / 1.6 | 2.83 | 1255 / 438 | 2.9 | 448 |
| protobuf | 18–40 | 41.9† / 43.6† | 0.96 | 46.3 | 7.0† / 0.7† / 12.2† | 0.05 | 515.9† / 541.0† | 0.95 | — / — | — | 2449 / 2433 | 1.0 | 2435 |
| rules_foreign_cc-examples | 14–32 | 17.7 / 12.7 | 1.40 | 14.3 | 4.4 / 0.2 / 0.2 | 1.25 | 23.6 / 20.1 | 1.17 | 5.1 / 1.7 | 2.98 | 1352 / 627 | 2.2 | 722 |
| rules_java | 14–22 | 25.3 / 27.2 | 0.93 | 26.8 | 4.8 / 0.4 / 0.2 | 2.00 | 9.0 / 4.8 | 1.87 | 7.7 / 8.2 | 0.94 | 1643 / 1455 | 1.1 | 1766 |
| rules_kotlin | 8–129 | 29.4 / 33.8 | 0.87 | 41.6 | 5.0 / 0.5 / 0.2 | 2.00 | 60.1 / 56.2 | 1.07 | 647.5 / 670.4 | 0.97 | 2349 / 1235 | 1.9 | 1241 |
| rules_lint-python | 11–43 | 36.0 / 29.2 | 1.23 | 46.5 | 3.8 / 0.3 / 0.2 | 1.50 | 25.3† / 22.3† | 1.13 | 5.0† / 2.2† | 2.28 | 1525 / 643 | 2.4 | 681 |
| rules_nodejs-smoke | 9–11 | 14.9 / 9.9 | 1.51 | 10.0 | 3.9 / 0.5 / 0.2 | 2.30 | 4.1 / 1.7 | 2.46 | 3.8 / 0.7 | 5.46 | 1342 / 602 | 2.2 | 558 |
| rules_pkg | 13–22 | 17.4 / 16.1 | 1.08 | 17.2 | 3.6 / 0.3 / 0.2 | 1.50 | 94.3† / 90.7† | 1.04 | 6.3† / 8.1† | 0.78 | 1316 / 548 | 2.4 | 577 |
| rules_py | 11–32 | 36.2 / 54.2 | 0.67 | 68.0 | 7.8 / 1.4 / 0.3 | 4.53 | 197.5 / 226.0 | 0.87 | 16.7† / 24.3† | 0.69 | 3223 / 3962 | 0.8 | 6044 |
| rules_rust-sys | 10–19 | 23.0 / 19.5 | 1.18 | 21.1 | 9.5 / 0.3 / 6.9 | 0.05 | 38.2 / 33.4 | 1.15 | 9.8 / 7.3 | 1.35 | 1300 / 392 | 3.3 | 401 |
| rules_scala-scala3 | 12–23 | 18.6 / 12.5 | 1.48 | 18.4 | 3.8 / 0.3 / 0.1 | 2.00 | 12.4† / 11.1† | 1.11 | 5.1† / 2.4† | 2.15 | 1063 / 353 | 3.0 | 349 |
| rules_ts-examples | 8–18 | 17.9 / 14.2 | 1.25 | 14.7 | 4.1 / 0.5 / 2.5 | 0.18 | 102.4 / 99.1 | 1.03 | 5.6 / 2.9 | 1.95 | 1297 / 528 | 2.5 | 547 |
| rules_zig | 8–44 | 31.5 / 33.2 | 0.95 | 38.6 | 13.7 / 0.5 / 11.4 | 0.04 | 38.4 / 36.2 | 1.06 | 14.7 / 14.0 | 1.05 | 1888 / 1090 | 1.7 | 1314 |
| with_cfg-examples | 16–36 | 30.2 / 22.4 | 1.35 | 24.5 | 4.8 / 0.3 / 0.1 | 2.00 | 9.9 / 7.7 | 1.29 | 4.8 / 1.4 | 3.59 | 1504 / 878 | 1.7 | 1078 |
| yalantinglibs | 20–51 | 12.1 / 6.3 | 1.92 | 7.2 | 3.1 / 0.2 / 0.1 | 1.33 | 88.7† / 66.9† | 1.33 | 56.3† / 53.0† | 1.06 | 761 / 238 | 3.2 | 236 |
| aspect-bazel-examples | 9–26 | 132.1 / 93.2 | 1.42 | 99.9 | 6.6 / 0.8 / 0.3 | 2.43 | 149.6 / 157.8 | 0.95 | 23.0† / 37.1† | 0.62 | 2101 / 1924 | 1.1 | 1942 |
| flatbuffers | 13–16 | 18.2† / 6.9† | 2.64 | 7.0 | 2.8† / 0.2† / 0.4† | 0.62 | 2.8† / 0.4† | 6.90 | 2.8† / 0.4† | 6.90 | 816 / 211 | 3.9 | 196 |
| rules_jvm_external-simple | 6–16 | 58.4† / 28.7† | 2.03 | 34.5 | 4.3† / 0.3† / 1.9† | 0.16 | 4.5† / 2.5† | 1.83 | 4.3† / 1.6† | 2.69 | 1547 / 530 | 2.9 | 560 |
| rules_python-bzlmod | 9–21 | 41.0 / 30.3 | 1.35 | 32.9 | 4.7 / 0.4 / 0.2 | 2.00 | 43.9 / 38.4 | 1.14 | 6.7 / 7.3 | 0.93 | 1930 / 2577 | 0.7 | 2580 |

- **Cold `build --nobuild //...`:** bazel-rs is faster or even on 55 of 64
  (median 1.37×; corpus-rerun3 48, 1.29×). Slower by more than 10%:
  rules_py (54.2 against 36.2 s, 0.67×; 68.0 in corpus-rerun3),
  examples-frontend (B98), OpenROAD (82.3 against 71.6 s, 0.87×; 121.2 in
  corpus-rerun3), rules_kotlin (33.8 against 29.4) and bazel-gazelle (34.6
  against 30.9). rules_lint-python is faster now (29.2 against 36.0; 0.64×
  in corpus-rerun3).
- **Warm `build --nobuild`:** 0.05–0.3 s on 49 of 64. No snapshot, as
  before: a failed analysis (protobuf 12.2 s against the server's 0.7,
  rules_cc 4.9, cel-cpp 4.7, bazel-remote 2.7, riegeli 2.6,
  rules_jvm_external-simple 1.9, re2 1.2, examples-java-tutorial 0.8),
  `--lockfile_mode=off` (rules_zig 11.4, rules_rust-sys 6.9), a printing
  repository rule (rules_ts-examples 2.5) and examples-frontend's failing
  downloads (97.1, B98); OpenROAD 1.4 s against the server's 0.6,
  flatbuffers 0.4 (B82's failure) and aspect-bazel-examples 0.35.
- **Full build:** faster or even on 53 of 64 (median 1.13×). OpenROAD
  `//:openroad` 1,290 against 1,301 s (1.01×). Slower by more than 10%:
  examples-frontend (133.1 against 60.6 s, B98) and rules_py (226.0
  against 197.5, 0.87×).
- **Tests:** faster or even on 51 of 61 (median 2.3×). Slower by more than
  10%: rules_py (P9), aspect-bazel-examples (C9's `test_container`),
  examples-frontend (B98), rules_pkg (8.1 against 6.3 s) and rules_cc (8.4
  against 7.2).
- **Memory:** bazel-rs's cold peak RSS is lower on 61 of 64 (median 2.7×;
  corpus-rerun3 59, 2.6×). Higher: rules_python-bzlmod (2,577 against
  1,930 MB, 0.75×, unchanged since corpus-rerun3), OpenROAD (3,867 against
  3,089, 0.80×; 4,743 in corpus-rerun3) and rules_py (3,962 against 3,223,
  0.81×; 6,044). protobuf and aspect-bazel-examples are below genuine now.
  No project's bazel-rs peak grew by more than 10%; twelve fell by more
  (rules_py −2.1 GB, OpenROAD −0.9 GB, rules_java, rules_cc, rules_zig,
  with_cfg-examples −0.2–0.3 GB each).
- **P9 (corpus-rerun4): Python bytecode in sealed repository trees.**
  Fixed on p9-pyc (option a2; unpack_test 15.4 → 4.6 s, genuine 4.5). See
  "New bugs (corpus-rerun4)": every process of a hermetic rules_python
  interpreter compiles its stdlib imports from source (20 interpreter
  startups 6.0 against 1.5 s; rules_py's `unpack_test` 15.8 against 4.5 s).
  Genuine's toolchain directory is writable and collects the `.pyc` files
  on first use. B99 (archive mtimes) is fixed on b98-b99; the options are
  analyzed in docs/PYTHON_BYTECODE.md (recommended: compile the
  interpreter's bytecode at publication as derived manifest entries outside
  the identity). Earlier note: keep the archive's mtimes (B99)
  and compile the stdlib's `.pyc` files into the tree when it is published
  (deterministic, but a repository tree genuine does not have), or give
  Python processes a writable bytecode cache outside the tree
  (`PYTHONPYCACHEPREFIX` changes the action environment and keys, so no).

### Performance vs genuine (corpus-rerun3, 2026-12-02)

From the corpus-rerun3 run above (the released bazel-rs 0.5.7, `--jobs=8`,
bazel-rs capped at 6,144 MB, genuine at `-Xmx6g`; one project at a time;
"load" is the 1-minute load sampled every 20 s during the project, its own
builds and other tenants included). Wall seconds; † a non-zero exit (both
tools fail the same command unless the results table says otherwise).
Each × is genuine ÷ bazel-rs, so above 1 means bazel-rs is faster or
smaller; warm compares bazel-rs's fresh process with genuine's warm
server; peak RSS is the cold `build --nobuild` run's (genuine's now under
`-Xmx6g`, lower than in corpus-rerun2). OpenROAD's build is `build
//:openroad` (by hand, `--jobs=8`); protobuf, grpc and OpenROAD run no
`test` phase.

| project | load | cold g / rs (s) | × | warm g-batch / g-server / rs (s) | × vs server | build g / rs (s) | × | test g / rs (s) | × | peak RSS cold g / rs (MB) | × |
|---|---|---|---|---|---|---|---|---|---|---|---|
| abseil-cpp | 10–30 | 15.1 / 10.2 | 1.48 | 3.4 / 0.2 / 0.1 | 1.33 | 133.2 / 127.3 | 1.05 | 56.5 / 68.5 | 0.83 | 1121 / 482 | 2.3 |
| abseil-py | 12–13 | 11.7 / 6.4 | 1.83 | 3.1 / 0.2 / 0.2 | 1.25 | 3.2 / 0.7 | 4.94 | 10.4 / 12.0 | 0.87 | 817 / 243 | 3.4 |
| bb-storage | 8–34 | 137.6 / 125.7 | 1.10 | 5.5 / 0.4 / 0.3 | 1.33 | 73.5 / 83.6 | 0.88 | 13.2 / 13.1 | 1.01 | 1961 / 1255 | 1.6 |
| boringssl | 12–15 | 13.2 / 6.9 | 1.91 | 3.6 / 0.2 / 0.2 | 1.25 | 45.4 / 47.3 | 0.96 | 20.1 / 17.8 | 1.14 | 816 / 254 | 3.2 |
| buildtools | 10–63 | 25.1 / 22.2 | 1.13 | 4.8 / 0.4 / 0.2 | 2.00 | 52.9 / 51.6 | 1.02 | 9.3 / 5.4 | 1.73 | 1766 / 906 | 1.9 |
| diff.bzl | 14–19 | 18.8 / 14.3 | 1.31 | 3.5 / 0.3 / 0.2 | 1.50 | 11.5 / 11.4 | 1.01 | 3.8 / 1.0 | 3.78 | 1154 / 337 | 3.4 |
| examples-bzlmod-01 | 11–15 | 12.3 / 6.6 | 1.86 | 3.6 / 0.2 / 0.2 | 1.25 | 7.6 / 4.5 | 1.69 | 3.6† / 0.5† | 8.02 | 847 / 244 | 3.5 |
| examples-bzlmod-02 | 12–15 | 11.9 / 7.0 | 1.71 | 3.1 / 0.2 / 0.1 | 1.67 | 7.8 / 4.6 | 1.71 | 3.5† / 0.6† | 5.85 | 733 / 241 | 3.0 |
| examples-bzlmod-04 | 7–9 | 11.1 / 4.9 | 2.29 | 3.1 / 0.2 / 0.2 | 1.25 | 3.0 / 0.2 | 11.84 | 2.9† / 0.2† | 11.64 | 777 / 234 | 3.3 |
| examples-bzlmod-05 | 12–12 | 9.0 / 4.1 | 2.20 | 2.4 / 0.2 / 0.1 | 4.00 | 2.8 / 0.1 | 27.60 | 2.7† / 0.1† | 27.10 | 409 / 81 | 5.1 |
| examples-bzlmod-06 | 12–14 | 9.2 / 3.8 | 2.44 | 2.4 / 0.1 / 0.1 | 3.00 | 2.6 / 0.1 | 25.60 | 2.6† / 0.1† | 25.60 | 412 / 81 | 5.1 |
| examples-cpp-tutorial | 7–10 | 12.3 / 6.6 | 1.86 | 3.1 / 0.2 / 0.2 | 1.00 | 3.6 / 0.6 | 6.02 | 3.3† / 0.4† | 8.28 | 754 / 231 | 3.3 |
| examples-rules | 7–17 | 13.9 / 8.2 | 1.71 | 3.4 / 0.3 / 0.2 | 1.50 | 4.0 / 1.2 | 3.32 | 3.7 / 1.0 | 3.63 | 847 / 261 | 3.2 |
| examples-rust-ffi | 5–11 | 51.0 / 17.4 | 2.94 | 3.3 / 0.2 / 0.2 | 1.00 | 4.7 / 1.8 | 2.58 | 3.5† / 1.3† | 2.68 | 813 / 413 | 2.0 |
| googletest | 10–17 | 17.4 / 11.2 | 1.55 | 3.2 / 0.2 / 0.2 | 1.00 | 40.0 / 44.7 | 0.89 | 7.2 / 6.3 | 1.15 | 1268 / 407 | 3.1 |
| grpc-gateway | 9–21 | 25.2 / 26.3 | 0.96 | 4.3 / 0.3 / 0.3 | 1.00 | 36.5 / 33.5 | 1.09 | 5.0 / 1.3 | 3.85 | 1540 / 553 | 2.8 |
| highway | 5–18 | 12.5 / 7.5 | 1.67 | 3.3 / 0.2 / 0.1 | 1.33 | 338.7 / 328.3 | 1.03 | 738.4 / 745.1 | 0.99 | 670 / 257 | 2.6 |
| limdor-cpp | 5–6 | 12.9 / 6.8 | 1.90 | 3.1 / 0.2 / 0.2 | 1.25 | 3.5 / 0.7 | 5.01 | 3.4 / 0.8 | 4.01 | 825 / 248 | 3.3 |
| limdor-rust | 6–9 | 28.2 / 20.5 | 1.38 | 3.4 / 0.2 / 0.2 | 1.00 | 5.0 / 2.0 | 2.50 | 4.0 / 0.8 | 4.72 | 902 / 483 | 1.9 |
| openroad (`//:openroad`) | 7–35 | 72.4 / 121.2 | 0.60 | 8.7 / 0.6 / 1.4 | 0.43 | 1272.7 / 1322.4 | 0.96 | — / — | — | 2787 / 4743 | 0.6 |
| rules-template | 14–39 | 27.0 / 23.0 | 1.18 | 3.9 / 0.3 / 0.2 | 1.75 | 28.3 / 24.7 | 1.15 | 4.2 / 0.9 | 4.63 | 1287 / 379 | 3.4 |
| rules_buf-bzlmod | 7–14 | 28.4 / 24.8 | 1.15 | 3.8 / 0.3 / 0.2 | 1.50 | 86.2 / 83.6 | 1.03 | 4.3 / 1.0 | 4.32 | 1318 / 414 | 3.2 |
| rules_go-basic_gazelle | 9–17 | 25.5 / 22.3 | 1.15 | 4.0 / 0.4 / 0.2 | 1.60 | 32.2 / 29.1 | 1.11 | 4.3 / 0.9 | 4.55 | 1226 / 417 | 2.9 |
| rules_js-e2e-bzlmod | 7–9 | 17.9 / 11.5 | 1.56 | 3.9 / 0.2 / 0.2 | 1.00 | 9.8 / 9.3 | 1.05 | 4.5 / 1.8 | 2.54 | 1110 / 468 | 2.4 |
| rules_lint-shell | 18–24 | 27.5 / 22.3 | 1.23 | 3.6 / 0.3 / 0.1 | 2.33 | 24.5 / 21.4 | 1.15 | 3.9 / 0.8 | 5.15 | 1279 / 454 | 2.8 |
| rules_oci-smoke | 9–12 | 14.8 / 9.3 | 1.59 | 3.0 / 0.2 / 0.2 | 1.25 | 3.2 / 0.7 | 4.59 | 3.6 / 1.6 | 2.24 | 802 / 287 | 2.8 |
| rules_python-pip_parse | 8–20 | 29.8 / 30.0 | 0.99 | 3.9 / 0.3 / 0.2 | 1.40 | 4.8 / 1.4 | 3.57 | 4.9 / 2.4 | 2.08 | 1533 / 763 | 2.0 |
| rules_rust-all_crate_deps | 6–12 | 65.9 / 54.3 | 1.21 | 3.8 / 0.3 / 0.2 | 1.20 | 34.3 / 31.6 | 1.08 | 4.2 / 1.1 | 3.93 | 1528 / 556 | 2.8 |
| rules_rust-proto | 8–15 | 65.2 / 71.3 | 0.91 | 4.5 / 0.3 / 0.2 | 1.20 | 103.0 / 100.5 | 1.02 | 4.8 / 3.8 | 1.28 | 1527 / 793 | 1.9 |
| tink-cc-examples | 15–38 | 16.6 / 13.7 | 1.22 | 3.0 / 0.2 / 0.1 | 1.67 | 167.3 / 166.8 | 1.00 | 4.8 / 2.1 | 2.26 | 1163 / 536 | 2.2 |
| bazel-gazelle | 9–52 | 33.6 / 39.3 | 0.85 | 4.8 / 0.3 / 0.2 | 1.20 | 108.9 / 94.7 | 1.15 | 45.5† / 45.3† | 1.00 | 1508 / 740 | 2.0 |
| bazel-skylib | 8–19 | 22.3 / 23.7 | 0.94 | 3.5 / 0.3 / 0.2 | 1.50 | 86.5 / 88.2 | 0.98 | 4.6† / 2.5† | 1.86 | 1240 / 494 | 2.5 |
| cel-cpp | 4–22 | 27.0† / 27.9† | 0.97 | 3.9† / 0.2† / 5.6† | 0.04 | 436.5† / 432.9† | 1.01 | 315.2† / 316.0† | 1.00 | 1446 / 742 | 1.9 |
| examples-bzlmod-03 | 9–11 | 9.3† / 3.6† | 2.57 | 2.4† / 0.2† / 0.1† | 2.00 | 2.8† / 0.2† | 14.05 | 2.6† / 0.1† | 17.07 | 432 / 83 | 5.2 |
| examples-configurations | 8–9 | 10.0† / 5.3† | 1.90 | 2.1† / 0.1† / 0.2† | 0.60 | 2.3† / 0.2† | 9.04 | 2.2† / 0.2† | 11.05 | 588 / 103 | 5.7 |
| grpc | 7–33 | 43.5 / 46.8 | 0.93 | 5.8 / 0.4 / 0.2 | 1.60 | 597.0 / 597.6 | 1.00 | — / — | — | 1537 / 1145 | 1.3 |
| re2 | 6–26 | 11.8† / 7.7† | 1.54 | 3.5† / 0.3† / 1.2† | 0.25 | 28.6† / 25.9† | 1.10 | 335.6† / 322.8† | 1.04 | 1071 / 295 | 3.6 |
| riegeli | 11–38 | 29.3† / 18.6† | 1.58 | 4.3† / 0.3† / 3.1† | 0.10 | 145.8† / 133.5† | 1.09 | 12.2† / 12.6† | 0.97 | 1412 / 684 | 2.1 |
| bazel-remote | 14–29 | 28.0† / 28.6† | 0.98 | 5.0† / 0.3† / 2.9† | 0.12 | 40.6† / 39.9† | 1.02 | 9.9† / 8.1† | 1.22 | 1421 / 840 | 1.7 |
| capnproto | 7–11 | 17.8 / 10.5 | 1.69 | 3.6 / 0.2 / 0.2 | 1.25 | 38.6† / 34.7† | 1.11 | 14.6† / 12.6† | 1.16 | 1094 / 364 | 3.0 |
| examples-frontend | 3–17 | 88.9† / 123.6† | 0.72 | 60.7† / 110.8† / 98.7† | 1.12 | 60.9† / 138.7† | 0.44 | 60.8† / 108.7† | 0.56 | 1755 / 1604 | 1.1 |
| examples-java-maven | 5–12 | 35.1 / 28.3 | 1.24 | 3.6 / 0.2 / 0.2 | 1.00 | 9.1 / 6.2 | 1.46 | 8.1 / 3.4 | 2.42 | 1166 / 447 | 2.6 |
| examples-java-tutorial | 8–10 | 25.5† / 17.7† | 1.44 | 3.5† / 0.3† / 0.8† | 0.35 | 6.7† / 4.5† | 1.50 | 3.8† / 1.0† | 3.74 | 829 / 277 | 3.0 |
| examples-rust-deps-cargo | 6–8 | 40.2 / 29.8 | 1.35 | 3.4 / 0.2 / 0.1 | 1.67 | 27.5 / 24.8 | 1.11 | 3.9† / 0.6† | 6.53 | 964 / 366 | 2.6 |
| junit5-starter | 10–15 | 22.1 / 18.8 | 1.18 | 3.5 / 0.3 / 0.2 | 1.50 | 8.4 / 5.3 | 1.58 | 4.8 / 1.6 | 2.99 | 1241 / 448 | 2.8 |
| rules_foreign_cc-examples | 9–18 | 17.6 / 14.3 | 1.23 | 5.2 / 0.2 / 0.2 | 1.00 | 25.6 / 22.7 | 1.13 | 5.3 / 1.9 | 2.80 | 1336 / 722 | 1.8 |
| rules_lint-python | 17–23 | 29.8 / 46.5 | 0.64 | 4.1 / 0.3 / 0.2 | 1.75 | 26.8† / 23.6† | 1.13 | 5.4† / 2.5† | 2.17 | 1486 / 681 | 2.2 |
| rules_nodejs-smoke | 8–14 | 15.6 / 10.0 | 1.55 | 3.9 / 0.5 / 0.2 | 2.50 | 4.1 / 2.0 | 2.08 | 4.2 / 0.9 | 4.85 | 1325 / 558 | 2.4 |
| rules_rust-sys | 6–8 | 32.1 / 21.1 | 1.52 | 9.7 / 0.3 / 7.4 | 0.04 | 39.0 / 33.7 | 1.16 | 10.4 / 7.8 | 1.33 | 1306 / 401 | 3.3 |
| rules_scala-scala3 | 6–10 | 25.5 / 18.4 | 1.39 | 3.8 / 0.2 / 0.2 | 1.00 | 12.6† / 11.8† | 1.07 | 5.1† / 2.6† | 1.96 | 999 / 349 | 2.9 |
| rules_ts-examples | 8–15 | 18.8 / 14.7 | 1.27 | 4.3 / 0.4 / 2.7 | 0.15 | 105.1 / 99.1 | 1.06 | 6.3 / 3.1 | 2.03 | 1352 / 547 | 2.5 |
| rules_zig | 5–27 | 41.0 / 38.6 | 1.06 | 14.1 / 0.5 / 11.9 | 0.04 | 38.5 / 37.8 | 1.02 | 16.2 / 14.8 | 1.09 | 2114 / 1314 | 1.6 |
| with_cfg-examples | 9–31 | 31.2 / 24.5 | 1.27 | 4.2 / 0.5 / 0.1 | 3.00 | 10.1 / 6.3 | 1.59 | 4.9 / 1.5 | 3.34 | 1728 / 1078 | 1.6 |
| yalantinglibs | 7–15 | 12.0 / 7.2 | 1.68 | 3.3 / 0.3 / 0.2 | 1.50 | 82.3† / 64.5† | 1.28 | 54.9† / 57.7† | 0.95 | 756 / 236 | 3.2 |
| flatbuffers | 16–23 | 16.5† / 7.0† | 2.37 | 3.9† / 0.3† / 0.5† | 0.78 | 3.1† / 0.5† | 6.80 | 3.1† / 0.5† | 6.91 | 871 / 196 | 4.4 |
| protobuf | 6–21 | 43.2† / 46.5† | 0.93 | 7.7† / 0.8† / 14.6† | 0.05 | 529.6† / 544.2† | 0.97 | — / — | — | 2364 / 2794 | 0.8 |
| rules_cc | 15–51 | 20.0† / 18.0† | 1.11 | 5.1† / 0.5† / 5.0† | 0.09 | 100.6† / 102.5† | 0.98 | 7.8† / 8.3† | 0.94 | 2064 / 1743 | 1.2 |
| rules_java | 14–28 | 27.2 / 29.1 | 0.93 | 5.3 / 0.5 / 0.2 | 2.25 | 8.7 / 5.1 | 1.71 | 8.0 / 9.1 | 0.88 | 1764 / 1763 | 1.0 |
| rules_jvm_external-simple | 7–19 | 60.8† / 34.5† | 1.76 | 4.2† / 0.4† / 2.0† | 0.20 | 4.5† / 2.0† | 2.23 | 4.6† / 2.0† | 2.33 | 1622 / 560 | 2.9 |
| rules_kotlin | 8–156 | 29.9 / 36.9 | 0.81 | 5.2 / 0.5 / 0.2 | 2.00 | 63.3 / 56.8 | 1.11 | 683.9 / 709.7 | 0.96 | 1988 / 1449 | 1.4 |
| rules_pkg | 9–15 | 21.1 / 22.5 | 0.94 | 3.5 / 0.2 / 0.2 | 1.25 | 94.9† / 91.6† | 1.04 | 6.8† / 10.3† | 0.66 | 1250 / 571 | 2.2 |
| rules_py (p8-snapshot) | — | 36.5 / 64.7 | 0.56 | 8.6 / 1.2 / 0.4 | 3.00 | 200.0 / 240.6 | 0.83 | 13.5† / 27.1† | 0.50 | 3291 / 6070 | 0.5 |
| rules_python-bzlmod | 6–25 | 40.8 / 33.8 | 1.21 | 4.8 / 0.5 / 0.3 | 1.67 | 44.3 / 39.5 | 1.12 | 7.1 / 9.8 | 0.72 | 1806 / 2575 | 0.7 |
| aspect-bazel-examples | 5–33 | 132.8 / 95.8 | 1.39 | 6.8 / 1.0 / 0.6 | 1.82 | 156.2 / 155.3† | 1.01 | 23.0† / 44.8† | 0.51 | 2236 / 2270 | 1.0 |

- **Cold `build --nobuild //...`:** bazel-rs is faster or even on 48 of
  64 (median 1.29×). Slower by more than 10%: OpenROAD (121.2 against
  72.4 s; 106.0 against 75.9 in corpus-rerun2, 104.6 since cold-p7: P7),
  rules_py (59.8 against 36.5; P8), rules_lint-python (46.5 against 29.8;
  1.6× in corpus-rerun2 too), examples-frontend (download timeouts on both),
  rules_kotlin (36.9 against 29.9) and bazel-gazelle (39.3 against 33.6),
  corpus-rerun2's set plus rules_py, minus grpc-gateway, grpc,
  rules_go-basic_gazelle and rules_zig (within 10% or faster now).
- **Warm `build --nobuild`:** 0.05–0.3 s on 48 of 64. No snapshot as
  before: a failed analysis (protobuf 14.6 s, cel-cpp 5.6, rules_cc 5.0,
  riegeli 3.1, bazel-remote 2.9, rules_jvm_external-simple 2.0, re2 1.2),
  `--lockfile_mode=off` (rules_zig 11.9, rules_rust-sys 7.4), a printing
  repository rule (rules_ts-examples 2.7). New in the table: rules_py
  (29.0 s against the server's 1.2 s; P8; 0.4 s since p8-snapshot).
- **Full build:** faster or even on 54 of 63 (median 1.11×). OpenROAD
  `//:openroad` is even now (1,322 against 1,273 s, 0.96×; CPU time
  10,542 against 10,380 s; 1.5× in corpus-rerun2, fixed on openroad-cpu).
  Slower: examples-frontend (download timeouts), rules_py (238.9 against
  200.0 s), bb-storage (83.6 against 73.5; 0.88× in corpus-rerun2 too) and
  googletest (44.7 against 40.0).
- **Tests:** faster or even on 47 of 61 (median 2.2×). Slower: rules_py
  (58.8 against 13.5 s: about 28 s re-analysis, P8 — 27.1 s since
  p8-snapshot, a derived snapshot hit —, and the tests
  themselves about 30 s against about 5, `//py/tools/unpack:unpack_test`
  alone over 13 s; not investigated further), aspect-bazel-examples
  (fewer tests built, B78), examples-frontend (downloads), rules_pkg,
  rules_python-bzlmod, abseil-cpp, abseil-py and rules_java (0.66–0.88×,
  about as in corpus-rerun2).
- **Memory:** bazel-rs's cold peak RSS is lower on 59 of 64 (median 2.6×,
  against genuine capped at `-Xmx6g`). Higher: OpenROAD (4.7 against
  2.8 GB), rules_py (6.1 against 3.3 GB), rules_python-bzlmod (2.6 against
  1.8 GB), protobuf (2.8 against 2.4 GB) and aspect-bazel-examples (2.3
  against 2.2 GB).
- **P8: rules_py.** (1) Its warm commands re-analyse (29 s; genuine's
  server 1.2 s, `--batch` 8.6 s): `BAZEL_RS_SNAPSHOT_EXPLAIN` reports
  `not saved: taint map-each-deferred (3)`: `py/private/py_image_layer.bzl`'s
  `_merge_aspect`/`_layer_aspect` actions pass `map_each` closures
  (`_make_glob_map_each`, `allow_closure = True`) whose captured values
  include a `struct`, which has no portable form (docs/ANALYSIS_SNAPSHOT.md,
  "Args map_each functions"), so the analysis snapshot is never saved and
  the `test` phase re-analyses too. (2) Its cold analysis peaks at about
  6.1 GB (6,067 MB in the run, 6,157 in corpus-rerun2); a repeat of the
  cold run and of the `test` command with `BAZEL_RS_SNAPSHOT_EXPLAIN=1`
  hit the 6,144 MB cap (`memory limit of 6144 MB exceeded (killed)`, exit
  33), while genuine stays at 3.3 GB under `-Xmx6g`.
  **Fixed on p8-snapshot (1):** the closures captured `PyLayerTierInfo`
  provider instances (a dict of codec `struct`s, a `set`, strings; a tier
  with a `py_layer_compressor` also its `PyLayerCompressorInfo` with a
  FilesToRunProvider), all portable now (docs/ANALYSIS_SNAPSHOT.md, "Args
  map_each functions"): the warm `build --nobuild` hits in 0.4 s and is
  verified, `test` derives from it (27.1 s, the tests themselves). **(2),
  assessed, not changed:** 277,426 configured targets (genuine 287,076)
  and 9,859 actions; `BAZEL_RS_TIMING_ALLOC` at the end of a warm analysis
  (5.8 GB peak, 5.0 GB live, 65% attributed) holds 0.92 GB of frozen
  Starlark heaps, 0.89 GB of depset `struct` element snapshots
  (crate::depset_items, rules_py's `depset[struct]` layer infos over the
  aspect graph), 0.50 GB in 688,731 per-provider-result frozen heaps
  (~725 B each), 0.19 GB configured nodes and ~0.65 GB of action planning
  maps; genuine's peak is about 11 KB per configured target, bazel-rs's
  about 22 KB. Nothing cheap: the per-result heaps and the struct-element
  snapshots are the shapes MEM3/MEM4 already shrank; pooling small frozen
  heaps is the next lever (a MEM item, not P8).
  **(2) on mem3 (2026-12-07):** the snapshots of frozen depset elements
  are shared and their element is the value itself, small immutable
  string lists/dicts are shared by content, HeaderInfo's header lists are
  made once and configured nodes are compact (docs/MEMORY.md "Small frozen
  heaps and shared depset elements"): cold `--nobuild //...` 6,180 →
  4,894 MB (72 s as before), `build` 5,950 → 4,740 MB; OpenROAD cold
  4,812 → 4,230–4,272 MB; outputs and action dumps unchanged. Still above
  genuine's 3.3 GB: each rule's frozen context attributes, the planning
  maps and the snapshot recording during the cold walk.
  **(2) on mem4 (2026-12-07):** transcript events are 16 bytes, each
  rule's context attribute structs live on its analysis heap, planned
  actions share equal source input lists and artifacts/Files intern their
  owner (docs/MEMORY.md "Transcripts, context attributes, shared input
  lists"): cold `--nobuild //...` 4,813 → 4,008 MB (66.6 s), `build`
  4,691 → 3,895 MB, a snapshot miss 4,705 → 3,885 MB; OpenROAD cold
  4,310 → 3,883 MB; outputs and action dumps unchanged. Still ~0.7 GB
  above genuine's 3.3 GB: the evaluator's tables at the end of the walk
  beside the planning result.

### Performance vs genuine (corpus-rerun2, 2026-11-25)

From the full rerun above (the released bazel-rs 0.5.1; one project at a
time; "load" is the 1-minute load average sampled during the project, its
own builds and other workers' runs included). Wall seconds; † a non-zero
exit (both tools fail the same command unless the results tables say
otherwise). Each × is genuine ÷ bazel-rs, so above 1 means bazel-rs is
faster or smaller: warm compares bazel-rs's fresh process with genuine's
warm server, peak RSS is the cold `build --nobuild` run's. Cold includes
every download from the public mirrors. OpenROAD's build is `build
//:openroad` (by hand, load 10–30 for genuine and 12–76 for bazel-rs; its
peak RSS 2.9 GB genuine, 2.2 GB bazel-rs); the test column of OpenROAD,
protobuf and grpc is not run (JSON phases). rules_py's bazel-rs commands
stopped at startup in this run (B33), so it has no ratios (since
path-mapping it runs every phase, its results row).

| project | load | cold g / rs (s) | × | warm g-batch / g-server / rs (s) | × vs server | build g / rs (s) | × | test g / rs (s) | × | peak RSS cold g / rs (MB) | × |
|---|---|---|---|---|---|---|---|---|---|---|---|
| abseil-cpp | 16–40 | 14.4 / 10.3 (cold-p7: 14.8 / 11.0) | 1.40 (1.35) | 3.8 / 0.2 / 0.2 | 1.00 | 74.5 / 72.5 | 1.03 | 33.4 / 59.3 | 0.56 | 1089 / 481 | 2.3 |
| diff.bzl | 10–12 | 21.5 / 15.4 | 1.39 | 3.4 / 0.3 / 0.2 | 1.20 | 11.8 / 11.3 | 1.04 | 3.8 / 0.9 | 4.24 | 1181 / 340 | 3.5 |
| examples-bzlmod-01 | 9–11 | 11.9 / 6.6 | 1.81 | 3.1 / 0.1 / 0.1 | 1.00 | 5.8 / 2.6 | 2.23 | 3.4† / 0.3† | 9.60 | 627 / 239 | 2.6 |
| examples-bzlmod-05 | 16–17 | 8.3 / 3.1 | 2.68 | 2.5 / 0.1 / 0.1 | 3.00 | 2.6 / 0.1 | 25.60 | 2.4† / 0.1† | 24.10 | 321 / 79 | 4.0 |
| examples-cpp-tutorial | 17–17 | 11.3 / 6.1 | 1.87 | 2.6 / 0.1 / 0.1 | 1.00 | 2.8 / 0.6 | 5.11 | 2.8† / 0.5† | 5.52 | 712 / 232 | 3.1 |
| examples-rules | 18–21 | 12.5 / 8.5 | 1.48 | 3.2 / 0.2 / 0.1 | 1.33 | 3.9 / 1.1 | 3.40 | 3.4 / 0.9 | 3.54 | 903 / 265 | 3.4 |
| examples-rust-ffi | 15–23 | 57.8 / 16.7 | 3.45 | 2.9 / 0.2 / 0.2 | 1.00 | 4.5 / 2.0 | 2.20 | 3.1† / 1.4† | 2.25 | 816 / 402 | 2.0 |
| googletest | 18–42 | 17.9 / 11.9 | 1.50 | 3.2 / 0.2 / 0.2 | 1.00 | 32.2 / 30.9 | 1.04 | 7.0 / 6.1 | 1.15 | 1149 / 400 | 2.9 |
| highway | 14–52 | 11.6 / 6.8 | 1.71 | 3.2 / 0.2 / 0.2 | 1.00 | 181.4 / 178.3 | 1.02 | 776.1 / 765.5 | 1.01 | 605 / 257 | 2.4 |
| limdor-cpp | 9–17 | 11.0 / 6.3 | 1.74 | 2.6 / 0.1 / 0.2 | 0.75 | 3.2 / 0.6 | 5.27 | 3.0 / 0.8 | 4.01 | 722 / 250 | 2.9 |
| limdor-rust | 8–10 | 27.9 / 20.0 | 1.39 | 3.1 / 0.2 / 0.2 | 1.25 | 4.9 / 1.8 | 2.77 | 3.5 / 0.8 | 4.68 | 910 / 479 | 1.9 |
| openroad (`//:openroad`) | 9–35 | 75.9 / 106.0 (cold-p7: 74.6 / 104.6) | 0.72 (0.71) | 9.6 / 0.8 / 1.4 | 0.57 | 674.5 / 1010.2 (openroad-cpu: 672.6 / 694.8) | 0.67 (0.97) | — / — | — | 3330 / 4748 | 0.7 |
| rules-template | 16–26 | 25.7 / 21.2 | 1.21 | 3.8 / 0.2 / 0.2 | 1.25 | 29.0 / 24.5 | 1.18 | 4.2 / 0.9 | 4.64 | 1293 / 380 | 3.4 |
| rules_go-basic_gazelle | 20–41 | 25.2 / 42.8 | 0.59 | 3.9 / 0.3 / 0.2 | 1.50 | 32.5 / 32.7 | 0.99 | 4.3 / 0.9 | 4.74 | 1242 / 392 | 3.2 |
| rules_python-pip_parse | 14–20 | 30.1 / 28.9 | 1.04 | 3.8 / 0.4 / 0.2 | 1.60 | 6.0 / 1.2 | 4.81 | 5.0 / 2.4 | 2.11 | 1632 / 757 | 2.2 |
| tink-cc-examples | 16–26 | 16.7 / 15.1 | 1.11 | 3.8 / 0.2 / 0.2 | 1.00 | 99.6 / 85.7 | 1.16 | 4.4 / 1.7 | 2.63 | 1163 / 534 | 2.2 |
| bazel-gazelle | 15–41 | 33.0 / 37.4 | 0.88 | 5.0 / 0.3 / 0.2 | 1.50 | 58.5 / 53.7 | 1.09 | 37.8† / 34.8† | 1.09 | 1662 / 745 | 2.2 |
| bazel-skylib | 10–27 | 22.1 / 16.8 | 1.32 | 3.7 / 0.2 / 0.2 | 1.25 | 47.7 / 50.8 | 0.94 | 3.7† / 1.9† | 1.94 | 1274 / 487 | 2.6 |
| buildtools | 10–108 | 24.0 / 21.7 | 1.10 | 4.7 / 0.3 / 0.2 | 1.75 | 49.5 / 50.3 | 0.99 | 9.1† / 4.5† | 2.04 | 1776 / 916 | 1.9 |
| examples-configurations | 18–22 | 8.8† / 4.6† | 1.90 | 2.1† / 0.1† / 0.2† | 0.75 | 2.1† / 0.2† | 10.55 | 1.9† / 0.2† | 9.55 | 410 / 103 | 4.0 |
| re2 | 11–31 | 12.1† / 7.9† | 1.53 | 3.3† / 0.2† / 1.2† | 0.17 | 16.4† / 16.8† | 0.98 | 329.2† / 328.7† | 1.00 | 1094 / 295 | 3.7 |
| riegeli | 9–22 | 31.0† / 16.1† | 1.93 | 4.0† / 0.3† / 3.1† | 0.10 | 70.9† / 68.7† | 1.03 | 11.2† / 11.3† | 1.00 | 1355 / 692 | 2.0 |
| rules_cc | 14–28 | 20.9† / 20.4† | 1.02 | 5.2† / 0.7† / 5.3† | 0.13 | 52.7† / 52.3† | 1.01 | 6.5† / 7.6† | 0.86 | 2720 / 1734 | 1.6 |
| capnproto | 18–42 | 18.5 / 10.9 | 1.70 | 3.4 / 0.2 / 0.1 | 1.67 | 28.9† / 18.3† | 1.58 | 8.8† / 7.6† | 1.15 | 1145 / 360 | 3.2 |
| examples-frontend | 8–31 | 85.3† / 123.4† | 0.69 | 61.0† / 110.6† / 95.8† | 1.15 | 61.0† / 135.5† | 0.45 | 61.4† / 106.4† | 0.58 | 1536 / 1612 | 1.0 |
| examples-java-maven | 16–20 | 31.3 / 32.0 | 0.98 | 3.1 / 0.1 / 0.2 | 0.75 | 8.0 / 6.5 | 1.22 | 7.0 / 3.4 | 2.06 | 1206 / 443 | 2.7 |
| examples-java-tutorial | 16–21 | 21.5† / 15.0† | 1.43 | 3.2† / 0.2† / 1.0† | 0.25 | 6.4† / 4.3† | 1.50 | 3.6† / 0.9† | 4.01 | 691 / 285 | 2.4 |
| examples-rust-deps-cargo | 13–29 | 40.0 / 28.8 | 1.39 | 3.3 / 0.3 / 0.2 | 1.50 | 27.3 / 25.8 | 1.06 | 3.7† / 0.6† | 6.10 | 1072 / 356 | 3.0 |
| junit5-starter | 16–23 | 24.0 / 21.9 | 1.09 | 3.5 / 0.2 / 0.2 | 1.25 | 8.2 / 5.4 | 1.53 | 4.5 / 1.5 | 3.01 | 1291 / 425 | 3.0 |
| rules_zig | 10–19 | 33.8 / 50.5 | 0.67 | 13.2 / 0.5 / 11.0 | 0.05 | 37.9 / 37.9 | 1.00 | 14.2 / 12.7 | 1.12 | 2370 / 1263 | 1.9 |
| with_cfg-examples | 11–25 | 32.6 / 30.4 | 1.07 | 4.3 / 0.4 / 0.1 | 2.67 | 9.4 / 6.0 | 1.56 | 5.0 / 1.4 | 3.57 | 1721 / 1076 | 1.6 |
| yalantinglibs | 20–34 | 11.3 / 6.6 | 1.72 | 3.2 / 0.2 / 0.2 | 1.00 | 67.9† / 54.2† | 1.25 | 57.6† / 53.6† | 1.07 | 641 / 236 | 2.7 |
| flatbuffers | 16–18 | 17.5† / 7.5† | 2.34 | 3.0† / 0.3† / 0.4† | 0.87 | 3.0† / 0.5† | 6.58 | 2.8† / 0.5† | 6.13 | 674 / 214 | 3.1 |
| protobuf | 12–34 | 66.3† / 45.4† | 1.46 | 7.1† / 0.8† / 13.7† | 0.06 | 285.7† / 300.2† | 0.95 | — / — | — | 3006 / 2718 | 1.1 |
| rules_jvm_external-simple | 19–24 | 60.6† / 25.8† | 2.35 | 4.5† / 0.3† / 1.4† | 0.21 | 4.1† / 1.5† | 2.73 | 4.2† / 1.4† | 2.91 | 1712 / 566 | 3.0 |
| rules_kotlin | 15–164 | 36.8 / 42.7 | 0.86 | 5.2 / 0.4 / 0.2 | 2.00 | 56.2 / 62.2 | 0.90 | 736.5 / 738.8 | 1.00 | 2368 / 1422 | 1.7 |
| rules_python-bzlmod | 15–23 | 40.7 / 33.2 | 1.22 | 4.8 / 0.3 / 0.2 | 1.75 | 44.4 / 39.3 | 1.13 | 6.8 / 9.7 | 0.70 | 1961 / 2577 | 0.8 |
| abseil-py | 19–27 | 11.6 / 6.5 | 1.77 | 3.1 / 0.2 / 0.2 | 1.25 | 3.2 / 0.6 | 5.35 | 10.4 / 9.3 | 1.12 | 690 / 238 | 2.9 |
| bb-storage | 11–43 | 149.8 / 135.5 | 1.11 | 5.3 / 0.5 / 0.2 | 1.80 | 58.7 / 66.7 | 0.88 | 12.3 / 11.6 | 1.05 | 2050 / 1260 | 1.6 |
| boringssl | 18–34 | 12.8 / 6.9 | 1.85 | 3.0 / 0.1 / 0.2 | 0.75 | 27.0 / 28.0 | 0.96 | 17.1 / 16.9 | 1.01 | 643 / 250 | 2.6 |
| examples-bzlmod-02 | 13–16 | 11.6 / 7.0 | 1.67 | 3.1 / 0.2 / 0.2 | 1.00 | 5.6 / 2.7 | 2.07 | 4.1† / 0.9† | 4.51 | 846 / 249 | 3.4 |
| examples-bzlmod-04 | 14–15 | 9.8 / 5.1 | 1.94 | 2.9 / 0.2 / 0.2 | 1.00 | 2.7 / 0.2 | 10.84 | 2.4† / 0.2† | 12.05 | 782 / 234 | 3.3 |
| examples-bzlmod-06 | 18–18 | 8.2 / 3.7 | 2.23 | 2.2 / 0.2 / 0.1 | 3.20 | 2.6 / 0.1 | 25.60 | 2.5† / 0.1† | 25.10 | 319 / 80 | 4.0 |
| grpc-gateway | 16–63 | 42.5 / 56.3 | 0.75 | 5.3 / 0.2 / 0.2 | 1.25 | 36.8 / 42.8 | 0.86 | 4.7 / 1.4 | 3.50 | 1525 / 545 | 2.8 |
| rules_buf-bzlmod | 19–49 | 26.9 / 24.1 | 1.12 | 3.2 / 0.2 / 0.1 | 1.67 | 48.9 / 46.9 | 1.04 | 3.9 / 1.0 | 3.87 | 1389 / 414 | 3.4 |
| rules_js-e2e-bzlmod | 17–24 | 17.2 / 11.5 | 1.50 | 3.2 / 0.2 / 0.2 | 1.25 | 8.8 / 6.8 | 1.29 | 3.9 / 1.6 | 2.51 | 1221 / 477 | 2.6 |
| rules_lint-shell | 18–33 | 26.4 / 27.4 | 0.96 | 3.8 / 0.3 / 0.2 | 1.50 | 26.3 / 22.7 | 1.16 | 3.9 / 0.8 | 4.90 | 1232 / 449 | 2.7 |
| rules_oci-smoke | 18–19 | 16.3 / 8.6 | 1.89 | 2.8 / 0.2 / 0.1 | 1.33 | 3.2 / 0.6 | 5.27 | 3.4 / 1.5 | 2.26 | 794 / 281 | 2.8 |
| rules_rust-all_crate_deps | 18–27 | 70.0 / 53.2 | 1.32 | 3.4 / 0.3 / 0.2 | 1.50 | 33.3 / 32.8 | 1.02 | 4.0 / 1.0 | 3.97 | 1841 / 553 | 3.3 |
| rules_rust-proto | 15–45 | 70.4 / 71.2 | 0.99 | 4.0 / 0.2 / 0.2 | 1.00 | 59.6 / 57.9 | 1.03 | 4.8 / 4.1 | 1.17 | 1658 / 694 | 2.4 |
| rules_ts-examples | 11–34 | 18.3 / 14.4 | 1.27 | 4.1 / 0.2 / 2.7 | 0.09 | 56.9 / 53.6 | 1.06 | 5.0 / 2.3 | 2.15 | 1349 / 550 | 2.5 |
| cel-cpp | 12–73 | 25.6† / 24.9† | 1.03 | 3.8† / 0.3† / 5.5† | 0.06 | 230.6† / 247.1† | 0.93 | 314.1† / 310.9† | 1.01 | 1472 / 743 | 2.0 |
| examples-bzlmod-03 | 16–18 | 8.9† / 3.7† | 2.39 | 2.4† / 0.2† / 0.1† | 2.00 | 2.7† / 0.1† | 18.07 | 2.7† / 0.1† | 17.73 | 337 / 84 | 4.0 |
| grpc | 18–33 | 42.3 / 47.5 | 0.89 | 5.2 / 0.3 / 0.2 | 1.20 | 307.1 / 318.0 | 0.97 | — / — | — | 1767 / 1143 | 1.5 |
| rules_foreign_cc-examples | 18–32 | 18.7 / 13.2 | 1.41 | 4.5 / 0.3 / 0.2 | 1.50 | 19.9 / 20.2 | 0.99 | 4.7 / 1.7 | 2.81 | 1430 / 717 | 2.0 |
| rules_lint-python | 16–35 | 28.4 / 51.7 (cold-p7: 32.2 / 33.9) | 0.55 (0.95) | 4.2 / 0.3 / 0.2 | 1.20 | 25.9† / 24.0† | 1.08 | 5.0† / 2.5† | 1.99 | 1612 / 782 | 2.1 |
| rules_nodejs-smoke | 14–28 | 14.5 / 9.9 | 1.46 | 3.3 / 0.4 / 0.2 | 2.00 | 3.4 / 1.8 | 1.95 | 3.3 / 0.8 | 4.07 | 1350 / 585 | 2.3 |
| rules_rust-sys | 14–24 | 25.3 / 21.5 | 1.18 | 9.2 / 0.3 / 6.6 | 0.05 | 35.5 / 35.4 | 1.00 | 9.5 / 7.5 | 1.26 | 1370 / 399 | 3.4 |
| rules_scala-scala3 | 15–21 | 19.1 / 13.9 | 1.38 | 3.6 / 0.2 / 0.2 | 1.25 | 12.5† / 11.5† | 1.09 | 4.8† / 2.7† | 1.78 | 804 / 348 | 2.3 |
| bazel-remote | 15–38 | 29.0† / 27.8† | 1.04 | 4.5† / 0.3† / 2.8† | 0.11 | 40.2† / 38.1† | 1.05 | 10.5† / 8.1† | 1.29 | 1547 / 839 | 1.8 |
| rules_pkg | 15–37 | 20.3 / 17.4 | 1.17 | 3.6 / 0.2 / 0.2 | 1.25 | 60.4† / 55.7† | 1.08 | 6.1† / 8.9† | 0.69 | 1319 / 573 | 2.3 |
| aspect-bazel-examples | 13–136 | 149.3 / 116.6 | 1.28 | 6.5 / 0.8 / 0.5 | 1.67 | 88.0 / 136.2† | 0.65 | 22.9† / 46.0† | 0.50 | 2997 / 2060 | 1.5 |
| rules_java | 20–66 | 79.2 / 38.3† | 2.07 | 4.7 / 0.3 / 5.6† | 0.05 | 8.8 / 11.4† | 0.77 | 8.1 / 7.4† | 1.10 | 2020 / 1613 | 1.3 |
| rules_py | 13–57 | 43.1 / 0.1† | — | 8.2 / 0.9 / 0.1† | — | 120.6 / 0.1† | — | 15.4† / 0.1† | — | 4056 / — | — |

- **Cold `build --nobuild //...`** (module resolution, every fetch,
  loading, analysis): bazel-rs is faster on 51 of 63 projects (rules_py
  aside), typically 1.1–2× (examples-rust-ffi 16.7 s against 57.8,
  rules_java 38.3 against 79.2, both with slow genuine downloads), even on
  3. Slower on 9: rules_lint-python (51.7 against 28.4 s; 51.1 against 29.2
  in corpus-expand too), rules_go-basic_gazelle (42.8 against 25.2; 22.3
  against 25.7 in corpus-rerun), rules_zig (50.5 against 33.8),
  examples-frontend (123.4 against 85.3, both failing on a download
  timeout), OpenROAD (106.0 against 75.9 s, P7), grpc-gateway (56.3 against
  42.5), rules_kotlin (42.7 against 36.8), bazel-gazelle (37.4 against
  33.0) and grpc (47.5 against 42.3). Only rules_lint-python, OpenROAD and
  rules_kotlin were slower in the earlier runs too; the others moved by
  more than the difference between runs (downloads).
- **Warm `build --nobuild`:** a fresh bazel-rs process with its analysis
  snapshot takes 0.1–0.3 s on 47 of 63, like genuine's warm server
  (0.1–0.8 s) and 10–30× faster than genuine `--batch` (2.1–13.2 s);
  OpenROAD 1.4 s against the server's 0.8 s and `--batch`'s 9.6 s. No
  snapshot: a command whose analysis failed saves none, so its repeat
  re-analyses (protobuf 13.7 s, rules_java 5.6, cel-cpp 5.5, rules_cc 5.3,
  riegeli 3.1, bazel-remote 2.8; re2, examples-java-tutorial and
  rules_jvm_external-simple 1.0–1.5 s; examples-frontend's commands all wait
  on download timeouts). Three succeed
  and still miss: rules_zig (11.0 s) and rules_rust-sys (6.6 s) set
  `common --lockfile_mode=off`, so every command reads the registry's
  `MODULE.bazel` files over the network again and bazel-rs saves no
  snapshot (`BAZEL_RS_SNAPSHOT_EXPLAIN`: `not saved: taint network (206)`;
  genuine `--batch` pays the same, 13.2 and 9.2 s); rules_ts-examples
  (2.7 s): aspect_tools_telemetry's repository rule prints, so the cold
  run and the first repeat save no snapshot (`taint
  repository-rule-executed`) and the measured second repeat is the first
  to save one.
- **Full build:** bazel-rs is faster or even on 54 of 63 (tink-cc 85.7 s
  against 99.6, yalantinglibs 54.2 against 67.9, capnproto 18.3 against
  28.9). Slower: OpenROAD `//:openroad` (1,010 against 674 s for the same
  13,480 actions; CPU time 14,464 against 10,828 s, at a higher load:
  median 28 against 25, peaks 76 against 30; 994.6 against 714.0 in
  corpus-rerun, 773.9 against 693.5 in openroad-perf; 694.8 against 672.6
  since openroad-cpu, below), examples-frontend
  (135.5 against 61.0, both failing), aspect-bazel-examples (136.2 against
  88.0, failing on B78), rules_java (11.4 against 8.8, failing analysis),
  grpc-gateway (42.8 against 36.8), bb-storage (66.7 against 58.7; 68.2
  against 57.1 in corpus-expand too), rules_kotlin (62.2 against 56.2,
  CPU 1,813 against 1,436 s), cel-cpp (247.1 against 230.6) and
  bazel-skylib (50.8 against 47.7).
- **Tests:** faster or even on 54 of the 60 `test` commands (some without
  test targets). Slower: aspect-bazel-examples (fewer tests built),
  examples-frontend (download timeouts), abseil-cpp (59.3 against 33.4 s;
  a rerun of its `build,test` alone at load 10–18: 60.4 against 63.0 s, so
  genuine's 33.4 s was a luckier window), rules_pkg and rules_cc (one
  test more fails or less runs), rules_python-bzlmod (9.7 against 6.8 s;
  10.3 against 7.5 in corpus-rerun too).
- **Memory:** bazel-rs's cold peak RSS is lower on 60 of 63, by 2.6× in
  the median. Higher: OpenROAD (4.7 GB against 3.3 GB; 6.9 against 3.7 GB
  in corpus-rerun), rules_python-bzlmod (2.6 against 2.0 GB) and
  examples-frontend (1.6 against 1.5 GB).

### Earlier summary (first runs, 2026-11-16/18)

- **Cold `build --nobuild //...`**: bazel-rs was faster on 9 of the 11
  matching projects, by 1.2–1.7×, slower on rules_python pip_parse (P3) and
  OpenROAD (P4); since cold-eval (fully cold) abseil 10.5–12.6 s against
  13.1–13.8, pip_parse 29.6–30.5 against 28.0–33.4, OpenROAD 110–111
  against 70–76 (67 s with the download cache pre-filled; P7).
- **Warm `build --nobuild`:** 0.1–0.2 s with the snapshot; since
  corpus-perf the command that wrote `MODULE.bazel.lock` saves a snapshot
  too (P1).
- **Full build:** bazel-gazelle (P2, fixed) even with genuine; OpenROAD
  `//:openroad` 1,536 s → 773.9 s against 693.5 s (P6).

### Findings and fixes (branch corpus-perf)

Measured with non-LTO release builds of main (460717e5) and the branch,
alternating, three rounds; genuine 9.3.1 `--batch` in the same rounds. The
load average is the 1-minute value when each command started. Profiles:
`--profile`, `BAZEL_RS_TIMING=1` (PERF marks), `BAZEL_RS_TIMING_TIMELINE=1`
(`PERF-TL` spans of every repository execution, download, extension and
module root, docs/MODULE_EXTENSIONS.md "Profiling") and
`BAZEL_RS_EVAL_TIMELINE=1` (the evaluator's slow attempts and lane fetches).

| | load | genuine | main | corpus-perf |
|---|---|---|---|---|
| OpenROAD cold `--nobuild` (exit 1 on bazel-rs) | 18–40 | 87.6 s | 205.4 / 174.4 / 185.7 s | 144.1 / 153.0 / 143.5 s |
| OpenROAD second repeat (exit 1) | 13–33 | 8.4 s (`--batch`) | 67.5 / 66.9 / 65.2 s | 15.4 / 16.1 / 17.4 s |
| OpenROAD first repeat | 14–29 | | 111.7 / 99.6 / 68.1 s | 31.9 / 31.2 / 45.2 s |
| abseil-cpp cold `--nobuild` | 18–27 | | 15.0 / 12.2 / 11.9 s | 13.5 / 13.0 / 13.4 s |
| abseil-cpp first repeat | 19–27 | | 3.51 / 3.20 / 3.27 s | 0.24 / 0.19 / 0.23 s (hit) |
| bazel-gazelle `build //...` (after the cold analysis, outputs and action cache removed) | 22–47 | 58.0 / 62.5 / 53.0 s | 71.6 / 65.0 / 63.5 s | 59.7 / 55.5 / 55.1 s |
| rules_python-pip_parse cold `--nobuild` | 13–30 | 30.3 / 34.5 / 35.7 s | 44.2 / 43.4 / 49.6 s | 46.5 / 51.7 / 50.1 s |

Output identity: stdout and stderr (without timings, progress and PERF
lines) of every abseil-cpp and OpenROAD command match main's; the snapshot
hit after a lockfile-writing cold run passed `BAZEL_RS_SNAPSHOT=verify`
with `BAZEL_RS_SNAPSHOT_VERIFY_STRICT=1`; bazel-gazelle's 2,551 `bazel-bin`
files hash identically before and after the scheduler change.

- **P5: `--keep_going` report, O(artifacts × failed targets)** (fixed).
  After execution (also `--nobuild`), every requested artifact was checked
  against the failed targets by a linear scan (`KeepGoingResult::built`):
  48 s of one core on OpenROAD's 5,439 failed targets, in the cold run and
  in every repeat. Now a set (`KeepGoingResult::not_built`).
- **Git override warm check** (fixed). `qt-bazel`'s `git_override` tree
  (262 MB, 17,632 files) was hashed in full by every command's module
  resolution (3.3 s of `startup.modules`); its warm check now takes digests
  from the persistent digest memo, like registry trees
  (`startup.modules` 0.46–0.52 s).
- **rules_m4 / rules_flex re-executed every command** (fixed).
  `ctx.template("src/m4.h", "src/m4.h", …)` applied twice left `stage:`
  template probes the published tree could never satisfy, so both toolchain
  repositories were fetched again by every repeat (m4 1.5–3.8 s, once 90 s
  on a slow mirror). Such a probe is no longer recorded
  (docs/REPOSITORY_RULES.md).
- **P1: no snapshot after a lockfile write** (fixed; soundness-sensitive,
  docs/ANALYSIS_SNAPSHOT.md "The workspace lockfile as written"). The run
  that writes MODULE.bazel.lock now records the lockfile's READ as the
  bytes it writes, and the registry downloads it made without a checksum
  settle when the written lockfile records their hash (or absence), as do
  the `metadata.json` reads the written lockfile answers. Not recorded so:
  `--native-lockfile=<path>` before that path exists, and `readonly`.
- **P2: bazel-gazelle build, ready-action order** (fixed). The profile
  showed `GoStdlib` starting 17 s after its only input
  (`GoToolchainBinaryBuild`, the Go builder) finished: the 16 jobs took
  ready C++ compilations by action id first. With more than one job the
  scheduler now starts the ready action heading the longest chain of
  dependent actions first (`Graph::ready_key`; Bazel's evaluator orders by
  depth likewise). The jobs stay busy to the end (16.0 per 5 s window from
  the first to the last but one).
- **P6: OpenROAD `build //:openroad` was 2.2× genuine** (fixed; regressed
  by B40 and fixed again in openroad-cpu, below;
  openroad-perf, footnote 20): 1,490.9 s → 773.9 s against genuine's
  693.5 s (676–702 s before) for the same 13,479/13,480 actions and 7,642
  sandboxed spawns; critical path 80.1 → 61.0 s against 56.6 s. The
  profile (`PERF-STAGE parts`) showed the time in the kernel (sys 11,167 s
  of 20,428 s CPU): staging (7,563 s summed over the jobs: a tree link,
  two inspections and a directory check per input, 5,600 inputs per
  compile) and removing execution roots (2,726 s). On the overlay
  filesystem a link or unlink costs ~70 µs with 16 jobs and absolute-path
  lookups of shared directories serialize. Now execution roots are reused
  like genuine's `--reuse_sandbox_directories` (95% of the input files
  kept) and staging inspects through open directories
  (docs/HARDLINK_STAGING.md, "Execution-root reuse"); sys 2,333 s. What
  remains is reconciliation (400 s summed, a `readlinkat` per kept link,
  as genuine's) and the checks genuine does not make (the inputs' and the
  staged inodes' states before and after the process, ~670 s).
- **OpenROAD memory** (openroad-perf, footnote 20; docs/MEMORY.md
  "OpenROAD"): cold `--nobuild //...` peak 9.2 → 7.0 GB (genuine 3.0 GB),
  a snapshot miss 9.1 → 6.9 GB in 56–57 → 30–34 s, a hit 3.3 → 1.7 GB in
  1.6 → 1.2–1.3 s. Each compile listed its compilation context's
  transitive headers (54 M input pairs); it now holds them as one shared
  input group. The rest of the peak is the analysis results and deltas
  waiting for pass 2's cursor. genuine's "150,522 targets configured"
  against bazel-rs's 65,387 is the counting difference of
  docs/BENCHMARKS.md (genuine counts every configured target value, file
  targets included; bazel-rs the rule targets it plans), not missing work.
- **OpenROAD cold `--nobuild` after B18/B30** (corpus-ccshared): now that
  analysis passes, 242.5 s against genuine's 89.6 s (peak RSS 9.2 GB
  against 3.0 GB), the first repeat 58.2 s against 20.5 s, the second
  1.8 s (snapshot hit) against 8.9 s.
- **P4: OpenROAD cold `--nobuild` is still 1.6–1.7× genuine** (open). With
  the fixes above, ~145 s against 88 s. The process uses about one core
  (95 s user + 65 s sys over 145 s; genuine 246 + 54 s over 88 s). The
  timeline shows why: of ~550 repositories (348 executed; 84–97 s of
  execution summed) the evaluator demands most one at a time. Pool workers
  never fetch: a load that needs an unfetched repository parks, and the
  coordinator's single FIFO lane materializes it (registry module roots
  `module-root` on `main`, e.g. freetype 7.6 s, icu 4.9 s, tcl_lang 4.1 s,
  git 6.9 s) before the parked load runs again and discovers the next
  one; module-root warm-ups and repository speculation start only when
  the demand is discovered, so they overlap the lane by seconds, not the
  chain. Long single waits stall everything: one run spent 91 s in
  `Pkg(@@rules_m4++…m4_v1.4.18//rules_m4_internal)` waiting for a 90 s
  download of `m4-1.4.18.tar.xz` from mirrors.kernel.org. Module
  resolution itself is 13–26 s (the registry files arrive in 4.7 s; the
  rest is the `qt-bazel` `git_override` clone, 262 MB). Genuine fetches as
  many repositories at once as Skyframe evaluates. The fix is in the
  evaluator: demands of different pool attempts fetched side by side (the
  lane's queue fetched concurrently, or speculation requested for every
  queued demand), keeping the order-independence of recorded inputs
  (docs/EVALUATOR.md "Repositories"). corpus-fetch tried the lane's
  queue fetched side by side (branch `corpus-fetch-lane`, not merged): it
  was not the bottleneck; the next design items are P4a and P4b below.
- **P3: rules_python-pip_parse cold fetch is ~1.4× genuine** (open; same
  cause as P4). The timeline is one chain: the Python interpreter
  (8.8 s), the wheels, then rules_rust's `stable_tools` (16 s, on the
  fetch pool but alone), then the `crate` extension (12.7 s) whose
  evaluation fetches `rust_host_tools` (12.2 s) on `main`: both rust
  repositories decompress the same `rustc`, `llvm-tools` and `rust-std`
  archives (the second from the download cache, 5.3 s of xz alone), one
  after the other. Genuine runs them side by side. Since corpus-fetch the
  second extraction reads the first's decoded tar (`rust_host_tools`
  11.8 s → 3.4 s); the chain itself remains (below).
- **First repeat after a cold OpenROAD run** (open, by design): 31–45 s,
  because the files of every repository tree published by the cold run
  were younger than the digest memo's racy margin, so the first repeat
  hashes all 2 GB of them once (`PERF-DMEMO registry=152,302 files`); the
  second repeat reads none.
- **Memory:** bazel-rs's peak RSS is 1.3–3.5× lower on cold analysis (for
  example 453 MB against 1,131 MB on abseil). The exceptions are the large JS
  (1.8 GB against 1.35 GB) and rules_python bzlmod (2.6 GB, about equal)
  workspaces.

### Findings and fixes (branch corpus-fetch)

Non-LTO release builds of main (0b26c20d) and the branch, alternating with
genuine 9.3.1 `--batch`, three rounds, the corpus harness's flags and
isolation (note 19). The "corpus-fetch" column is the measured build:
the merged changes plus the side-by-side lane experiment (kept on branch
`corpus-fetch-lane`, not merged: no measured win, the riskiest part). The
load average is the 1-minute value when each
command started.

| | load | genuine | main | corpus-fetch |
|---|---|---|---|---|
| OpenROAD cold `--nobuild` (exit 1 on bazel-rs) | 7–23 | 77.9 / 85.5 / 84.6 s | 182.3 / 211.5 / 198.7 s | 184.3 / 248.9 / 195.1 s |
| rules_python-pip_parse cold `--nobuild` | 8–29 | 34.9 / 37.8 / 35.8 s | 71.6 / 62.2 / 49.5 s | 61.0 / 38.7 / 52.7 s |
| abseil-cpp cold `--nobuild` | 8–36 | 17.5 / 16.6 / 16.1 s | 40.6 / 38.7 / 16.7 s | 24.4 / 44.6 / 41.9 s |
| library suite (`cargo test --lib`, debug) | 11–28 | | 18.3 / 18.0 / 18.2 s | 17.9 / 17.8 / 22.7 s |
| the same from a background job (`trap '' INT QUIT`) | 12–32 | | 106.7 / 113.1 / 120.0 s | 18.7 / 18.6 / 25.2 s |
| 2,000 trivial genrules, `build` (`trap '' INT` or not) | 20–27 | | 1.0–1.03 s either way | 0.99–1.30 s either way |

- **Experiment, not merged: the repository lane side by side** (branch
  `corpus-fetch-lane`, commit 76fc6e48 there). The pool's queued lane
  demands (registry module roots, extension and local-rule blockers) ran
  on up to 8 threads (`BAZEL_RS_EVAL_LANE_WIDTH`), each demand's parked
  loads re-queued when its own fetch ended instead of behind the queue's
  head (icu's 4.4 s root held 20 ready roots' demanders); what a fetch
  wrote and observed stayed keyed by its blocker. On OpenROAD the lane's
  busy time (the union of its module-root spans) fell from 102.5 s to
  80.0 s (175 and 146 fetches, up to 8 overlapping), but the wall time
  did not move beyond the mirrors' noise (table): the run is not
  lane-bound. The timeline (`BAZEL_RS_TIMING_TIMELINE`,
  `BAZEL_RS_EVAL_TIMELINE`) shows the process at ~0 cores most of the
  time, waiting on one chain at a time, for the two causes below.
  Single long downloads remain too (`m4-1.4.18.tar.xz` 33 s,
  kepler-formal's `boost_headers` 11–23 s, `abc+` 15 s during the
  configuration phase).
- **P4a (largely fixed on cold-eval, below): pool loads that need a
  direct or extension-generated repository wait for the sequential
  pass.** Such a load parked (`INLINE`); its repository speculation
  started, but every configured target behind it waited until the
  sequential pass reached it in the requested targets' order, so later
  repositories were discovered only then (`//:_openroad.so`, the first
  requested target, took 105 s; `openssl+` was first demanded at +119 s,
  `capnp-cpp+` at +170 s, each a lone 4–7 s root).
- **P4b (fixed on cold-eval, below): module extensions never run ahead on
  a cold run.** An extension speculation was eligible only with a
  reusable lockfile entry (docs/COLD_ANALYSIS.md), so every extension
  evaluated on the sequential pass, one after another: pip_parse's
  `crate` extension waited for rules_rust's `stable_tools` (15–17 s).
- **Decoding shared between rules** (docs/COLD_FETCH.md). A finished
  rule's decoded tar stream is kept for any thread, by decoder and
  archive SHA-256, at most 1 GiB in all (`archive::RETAINED`):
  `rust_host_tools` (the `crate` extension, on the coordinator) reads the
  `rustc`, `llvm-tools` and `rust-std` tar streams `stable_tools` decoded on
  a fetch worker, 11.8 s → 3.4 s on pip_parse's chain. Only decoding is
  skipped; every entry and check runs as before.
- **Inherited-ignored signals are held** (docs/PROCESS_WRAPPER.md,
  src/signals.rs). Started from a background job (SIGINT/SIGQUIT ignored)
  or under nohup, every start added a `pre_exec` reset hook, which forces
  std's fork path; forking a large many-threaded process is slow. bazel-rs
  now blocks such signals in every thread from main's first line with a
  handler that does nothing (it still never acts on them), so exec(2) and
  std's cleared start mask give children the defaults without a hook.
  Starts that want the process-wrapper's defaults (and the spawn
  supervisors) keep posix_spawn; `Client`/`Jvm` starts and
  `spawn_lock::spawn` without defaults (which inherits) get a hook that
  sets the held signals back to SIG_IGN in the child. The CLI's actions
  were not affected (they start through the posix-spawned supervisor);
  direct starts from the big process (git for git repositories,
  persistent workers, credential helpers) and every library-test start
  were: the library suite from a background job takes 18.6–25.2 s instead
  of 107–120 s. tests/signal_dispositions.rs (genuine's receipt) passes
  unchanged.

### Findings and fixes (branch cold-eval)

Non-LTO release builds of main (97611a75) and the branch, alternating,
three rounds, the harness's flags and isolation (note 22); fully cold with
genuine 9.3.1 `--batch` in the same rounds, and with the download cache
pre-filled (no network noise; genuine not run so). The load average is
the 1-minute value when each command started.

| | load | genuine | main | cold-eval |
|---|---|---|---|---|
| OpenROAD cold `--nobuild`, download cache pre-filled | 6–17 | | 87.0 / 87.0 / 86.3 s | 67.1 / 67.3 / 67.4 s |
| rules_python-pip_parse, the same | 8–16 | | 26.5 / 26.0 / 26.3 s | 21.7 / 22.6 / 22.0 s |
| abseil-cpp, the same | 8–13 | | 9.7 / 9.8 / 9.9 s | 8.4 / 9.1 / 9.0 s |
| OpenROAD cold `--nobuild`, fully cold | 7–19 | 76.3 / 72.0 / 69.9 s | 173.2 / 139.4 / 146.2 s | 198.8 (mirror timeout) / 110.7 / 109.9 s |
| rules_python-pip_parse, fully cold | 10–16 | 33.4 / 31.8 / 28.0 s | 36.2 / 34.3 / 35.9 s | 30.4 / 30.5 / 29.6 s |
| abseil-cpp, fully cold | 10–17 | 13.5 / 13.1 / 13.8 s | 12.8 / 12.6 / 13.2 s | 12.6 / 10.5 / 10.9 s |

An earlier build of the branch (before its last two fixes) at load 13–39
measured the same picture: pre-filled OpenROAD 68.4–69.0 s against main's
86.9–95.7, fully cold 112.0–124.6 against 164.2–190.7 (genuine 69.9–75.0,
once 192.9).

OpenROAD's phase 1 (plan start to the evaluator's end, pre-filled cache)
went from 51.7 s to 32.1 s; the "87–96 s" of openroad-perf (note 20)
were runs with the download cache pre-filled too, the fully cold runs take
139–191 s on main.

- **Extensions evaluated ahead (P4b)** (docs/COLD_ANALYSIS.md "Module
  extensions evaluated ahead"). A group the evaluator's pool waits for —
  a parked load's, the registered toolchains', what a speculation is
  blocked on — is evaluated on the speculation workers with no lockfile
  entry to reuse, its output, observations, roots, definitions and taint
  held back, and committed where the sequential engine prepares the group
  after that engine's own lockfile check: the same lockfile state, still
  nothing reusable, and the evaluation's entry current (its digests and
  every recorded input unchanged, the condition for the next command's
  reuse); then the entry is recorded and re-probed there. pip_parse:
  `crate` and `rust_host_tools` are evaluated ahead (the chain was
  stable_tools → crate → rust_host_tools); OpenROAD: 34 groups committed
  from evaluations ahead (llvm, pycross, kepler-formal's deps, rules_java's
  toolchains, …); abseil-cpp: `go_sdk`.
- **Repositories ahead (P4a)** (docs/EVALUATOR.md "cold-eval"). A pool
  load waits for a repository's speculation instead of the sequential pass
  (the published root serves its reuse-only probe, counting where the tape
  replays the load); what a speculation is blocked on — and every
  repository its rule's label attributes name — is requested too; the
  registered toolchains' repositories (also `/...` patterns') are prepared
  ahead; the lane holds a demand whose speculation or module-root warm-up
  is still running instead of waiting for it on the sequential pass's
  thread.
- **A latent ordering bug fixed.** The lane prepared a speculatively used
  extension group through a statistics lookup (`wait_eval_local`'s
  `speculation_slot`) when it ran, not where the walk prepares the group;
  an input a local rule rewrote in between was missed. Found by the new
  cold-run test; reachable before with `BAZEL_RS_SNAPSHOT=off`.
- **What remains (P7, fully cold OpenROAD 110–125 s against genuine's
  70–76 s).** With the cache pre-filled the run is 67–69 s; the rest is
  the network on the discovery chain: module resolution (12.2 s cold),
  the target pattern phase's `pip` extension (10 s on the coordinator,
  for `//docs`), `llvm-project` (7.4 s download, then 8.1 s of extraction
  on the sequential pass — every analysis waits for the registered
  toolchains), the `pycross` toolchains extension (8 s on the sequential
  pass: its `rules_pycross_internal` chain exhausts the speculation's
  four attempts), then CPython 3.13 (12.4 s transfer while other
  downloads share the bandwidth), `boost_1_89_0.tar.gz` (14.6 s) and
  `m4` (8.9 s), each discovered only once the analysis reaches it.
  Directions: demanded transfers ahead of speculative ones on the
  critical path, more speculation attempts for chains whose blockers are
  all requested, the pattern phase's extensions ahead.

### Findings and fixes (branch openroad-cpu)

Non-LTO release builds of main 8462f37f and the branch, genuine 9.3.1
`--batch --host_jvm_args=-Xmx6g`, one after another under the host lock,
`--jobs=16` on both tools (the harness's value). `build //:openroad` from
scratch with the repositories kept; CPU split by polling the tool's own
`/proc/<pid>/stat` (self) against wait4's total (children = total − self).

| `//:openroad` | load (median) | wall (s) | CPU (s) | self user | self sys | children user | children sys | critical path |
|---|---|---|---|---|---|---|---|---|
| bazel-rs main | 22 | 988.0 | 14,535 | 369 | 3,973 | 8,695 | 1,498 | 62.7 |
| bazel-rs openroad-cpu | 20 | 694.8 | 10,931 | 381 | 730 | 8,660 | 1,160 | 57.0 |
| genuine 9.3.1 | 21 | 672.6 | 10,795 | 414 | 472 | 8,658 | 1,251 | 54.0 |

Two earlier rounds of the branch at load 29–39: 692.1 and 809.1 s against
genuine's 672.3 and 713.8 s.

- **The extra CPU was bazel-rs's own kernel time, not the actions'.** The
  compilers cost the same on both tools; bazel-rs's own system time was
  3,744–3,973 s against genuine's 475. Execution-root reuse (P6) was off
  for every compile since B40 (6bc458f3): OpenROAD's compiles have a
  source directory input (the clang resource directory), which sandboxed
  spawns see as a symlink, and such roots were never stashed (`PERF-STAGE
  reuse roots=551` of 7,642; staging 2,453 s and root removal 1,517 s
  summed over the jobs). Now they are reused (the link's path keeps
  nothing in a reconciled root; staging links it again): 7,505 roots.
- **Reconciliation trusts directories recorded unchanged; tree files are
  verified once per process** (docs/HARDLINK_STAGING.md "Directories
  recorded unchanged", "Tree files verified once"): on the overlay root
  filesystem every path component, `stat` and directory open contends on
  overlayfs' credential override (16 threads: ~4 µs per one-component
  `fstatat`, ~13 µs per directory open, against 0.5 µs alone). Self
  system time 966 s with reuse alone, 730 s with both.
- **Cold `--nobuild` (P7, not fixed).** Fully cold (fresh output root,
  cache and HOME): OpenROAD 81.5 s genuine, 104.2 s main, 103.7 s branch
  (peak RSS 2.8 / 4.8 / 4.8 GB); rules_lint-python 31.4 / 51.8 / 50.2 s.
  bazel-rs uses less CPU (OpenROAD 296–299 s against 343 s); the time is
  the evaluator's sequential pass waiting for one repository after another
  (`BAZEL_RS_EVAL_TIMELINE`): rules_lint-python's 44 s of phase 1 are
  python 3.12 (5.8 s), the `pip` extension (8.9 s), multitool (3.1 s),
  `pip_312_attrs` (3.5 s), `aspect_rules_js` (4.9 s) and gazelle's
  `go_deps` errorformat (9.4 s, reached only at +29 s by `//test:flake8`),
  which genuine fetches side by side from +11–15 s. Most waits are pool
  loads "left by the pool" because their repository is unfetched and its
  extension group not prepared: the repositories-ahead speculation of
  cold-eval does not cover them. Next step: request such a repository (and
  its group) ahead the moment the pool leaves the load. Done on cold-p7
  (below): rules_lint-python 1.05×, OpenROAD unchanged in kind.

### Findings and fixes (branch cold-p7)

Non-LTO release builds of main (8e07b14b, 0.5.4) and the branch, genuine
9.3.1 `--batch --host_jvm_args=-Xmx6g`, one run at a time under the host
lock, `build --nobuild --keep_going --jobs=8 --disk_cache= --remote_cache=
//...` (`--jobs=8`: the memory-tight cap; nothing executes), every run in
a fresh cache / output root **and** a fresh HOME and TMPDIR. "Pre-filled":
the download cache only (bazel-rs `repositories/{download_ids,downloads}`,
genuine `--repository_cache` holding only `content_addressable`, never the
repo contents cache). Load is the host's (other tenants), the median over
the run.

| | load | genuine | main | cold-p7 |
|---|---|---|---|---|
| rules_lint-python, pre-filled | 10–28 | 24.4 / 24.4 s | 42.5 / 36.2 s | **21.5 / 25.9 s** |
| rules_lint-python, fully cold | 15–26 | 32.2 s | 45.5 s | **33.9 s** |
| OpenROAD, pre-filled | 8–27 | 30.6 / 33.4 s | 67.9 / 62.4 s | 60.1 / 60.0 s |
| OpenROAD, fully cold | 14–23 | 74.6 s | 112.5 s | 104.6 s |
| abseil-cpp, pre-filled | 7–9 | 14.7 / 13.0 s | 9.1 / 8.8 s | 9.0 / 9.3 s |
| abseil-cpp, fully cold | 7 | 14.8 s | 11.0 s | 11.0 s |

CPU and peak RSS are unchanged (rules_lint-python 143 / 143 CPU-s, 768–819
/ 709–728 MB; OpenROAD 276–327 / 283–324 CPU-s, 4.8 / 4.8 GB). stdout,
stderr (but elapsed times and the memory-usage warning), `MODULE.bazel.lock`
and the action dumps (`BAZEL_RS_DUMP_ACTIONS=1`: rules_lint-python `//...`,
abseil-cpp `//...` 2,313 actions, OpenROAD `//:openroad` 13,460 actions —
`//...`'s dump exceeds the 10 GB limit on both) identical between main and
the branch, cold and pre-filled.

- **What it was** (docs/EVALUATOR.md "cold-p7"): `pip`'s evaluation ahead
  was never kept (a memo hit on a module of a repository of the only
  speculatively prepared `python` group raised a swallowed sentinel);
  gazelle's `errorformat` chain (`go_deps` → `non_module_deps`' go
  repository cache and tools → a file of the registry module `gazelle+`)
  stopped at the first group its speculation needed and was executed by
  the sequential pass at +27 s (8.8 + 9.4 s); the lane, on the sequential
  pass's thread, re-queued blocked wheel speculations and waited for each;
  a race cached `pip` as never adoptable.
- **Fixed**: extensions adopt a speculated group on a memo hit as on a
  load; a repository speculation blocked on a group's preparation uses
  that group's speculative preparation (waiting for it as for a
  dependency), its outcome then held for the coordinator's demand, which
  prepares those groups first and keeps the outcome only when they are
  the very preparations (`commit_adopting`); the lane materializes a
  registry root at the end of a chain of blocked speculations for the
  pool load that needs it; the lane re-queues instead of waiting; the
  verdict race. `errorformat` on the sequential pass (pre-filled,
  `BAZEL_RS_EVAL_TIMELINE`): 9.4 s → 0.6 s, its chain now starting at
  +8–10 s on the speculation workers.
- **What remains on OpenROAD** (pre-filled, 60 s against genuine's 31–33
  s, `BAZEL_RS_EVAL_TIMELINE`): module resolution and the pattern phase
  13.1 s (select.loaded), phase 1 32.8 s — the `llvm` extension parked on
  the lane at its start (8.6 s), the CT1 chains waiting on nodes (13.6 s
  of sequential self time), kepler-formal's `boost_headers` local rule
  (4.7 s) — and the deferred pass-2 walks after phase 1 (12.4 s,
  `plan.eval_graph_dropped` → `plan.eval_walks_done`). Loads left by the
  pool are down to 1.1 s. Genuine's pre-filled 31 s also means OpenROAD's
  fully cold gap (75 against 105 s) is mostly not the network.

### cold-p7-fix: ~/code's cold regression

The canary of main 6d0da1f4 measured ~/code's cold `build --nobuild
//src/...` (private clone of `use-bazel-rs` 7e85fe44, fresh cache, HOME and
TMPDIR, lockfile present, storagebox overrides) 182–318 s against 127–147
s before P7, outputs identical. Cause (docs/EVALUATOR.md "cold-p7-fix"):
P7 held every repository speculation that used a group other than its own
— all 169 go_deps `go_repository` speculations, which read
non_module_deps' go repository cache and tools — so the pool could load
none of their packages until the walk reached them; the switch
`BAZEL_RS_EVAL_ADOPT_AHEAD=0` did not help. Fix: such roots are published
again, their groups committed where the root counts (fail closed if a
recorded input changed in between).

| ~/code cold `build --nobuild //src/...` (one at a time, host lock) | before P7 (15fbb99d) | main (6d0da1f4) | cold-p7-fix |
|---|---|---|---|
| LTO binaries (the canary's) | 126.7 / 129.6 s | 185.7 / 182.2 s (`ADOPT_AHEAD=0`: 189.7 / 182.7 s) | — |
| non-LTO release builds | 139.7 / 128.7 / 132.1 / 137.7 s | 183.7 / 326.3 s | 131.6 / 127.1 / 127.1 / 125.2 / 122.6 / 126.1 s |

stdout, stderr (but timings) and the lockfile (68f4e6d411e6, unchanged)
identical across all. rules_lint-python with the download cache pre-filled
(non-LTO, same setup as cold-p7): before P7 38.3 / 40.4 s, main 22.1 s,
cold-p7-fix 21.9 / 21.8 s; stdout, stderr and lockfile identical.

### cold-p7-v2: the bimodal cold and the verify mismatch

The 0.5.6 canary (cn-out18) measured ~/code's cold `build --nobuild
//src/...` on P7 (main c33a3bf9, reverted since) bimodal: 127–133 s or
258–288 s (5 of 13 runs), against 0.5.5's 153–168 s; and one
`BAZEL_RS_SNAPSHOT=verify` after a slow cold reported a publication
selection (`@@rules_python++config+pypi__more_itertools`) missing from the
snapshot. Causes and fixes: docs/EVALUATOR.md "cold-p7-v2". The verify
mismatch was a torn manifest read in the first warm run's receipt
(pre-existing, any cold); the slow mode `go_deps` speculations stopped at
`go_repository_cache`'s root, never queued again once it was published into
non_module_deps' speculative preparation, then taken one after another by
the lane — triggered by a late go SDK.

| ~/code cold `build --nobuild //src/...` (fresh cache, HOME, TMPDIR; one at a time, host lock; proxy env) | c33a3bf9's scheduling (+ the receipt fix, non-LTO) | cold-p7-v2 (non-LTO) | 0.5.5 (LTO) |
|---|---|---|---|
| as is | 124.7 / 126.7 / 125.2 / 141.2 / 144.2 / 158.2 / **274.8** s; 136.2 s under 24 busy loops | 132.7 s; 132.6 s under 24 busy loops | — |
| the go SDK slowed (`dl.google.com` at 1.5 MB/s through a forwarding proxy, ~47 s late) | **258.8 / 263.8 s** (planning 222 / 226 s) | 165.2 / 177.7 s (planning 128 / 139 s) | 161.2 s (planning 124 s) |

Acceptance (LTO 6f81a453 against 0.5.5, rotating, same setup; the go SDK's
download took 42–56 s in 8 of the 12 runs that day, ~15 s in cn-out18):

| | runs (s) | median (planning) |
|---|---|---|
| cold-p7-v2 | 144.2 / 150.7 / 146.7 / 134.2 / 139.2 / 155.7 / 163.2 / 150.7 (SDK quick in the 134.2 and 139.2 s runs) | 148.7 s (112.8 s) |
| 0.5.5 | 152.7 / 144.2 / 150.7 / 149.7 | 150.2 s (114.9 s) |

No slow mode. `BAZEL_RS_SNAPSHOT=verify` after a warm run following 4 of
the colds: verified each time. rules_lint-python with the download cache
pre-filled (LTO, same setup as cold-p7): cold-p7-v2 22.7 / 22.6 s, 0.5.5
42.9 / 44.1 s; stderr and lockfile identical.

stderr (DEBUG and WARNING lines in order; timings, progress and PERF
lines aside) and the lockfile (68f4e6d411e6, unchanged) identical across
every run above.

### Findings and fixes (branch orc-cold)

OpenROAD's cold `build --nobuild` with the download cache pre-filled (P7's
remaining gap). Same setup as cold-p7: non-LTO release builds of main
(4ec8ac01, 0.5.12) and the branch, genuine 9.3.1 `--batch
--host_jvm_args=-Xmx6g`, one run at a time under the host lock, `build
--nobuild --keep_going --jobs=8 --disk_cache= --remote_cache= //...`, every
run in a fresh cache / output root, HOME and TMPDIR; "pre-filled": the
download cache only.

**Where main's 60 s went** (pre-filled; `BAZEL_RS_TIMING`,
`BAZEL_RS_EVAL_TIMELINE`, `BAZEL_RS_TIMING_TIMELINE`, the ahead-debug log, a
per-thread CPU sampler; genuine from `--profile`):

| | genuine | main |
|---|---|---|
| module resolution (`compute main repo mapping` / `startup.modules`) | 5.2 s | 6.8–7.4 s |
| target patterns | 3.8 s | 4.3–4.5 s |
| analysis (genuine) / phase 1 + deferred pass-2 walk + tail (bazel-rs) | 17.9 s | 32.7 + 13.9 + 2.6 s |

1. **The deferred pass-2 walk (13.9 s) was bound by one chain of boost
   `cc_library` computes** (critical path 9.75 s: `@boost.geometry` 2.8 s,
   `@boost.spirit` 2.2 s, …). The BCR boost modules set
   `features = ["parse_headers"]`: one compile per header, each over every
   transitive header, and `create_cc_compile_action` copied them all into a
   per-action set to dedup the inputs after them — 5.6 of
   `deps(@boost.geometry)`'s 10.5 s of `cc_library` compute (no parse_headers:
   1.1 s). **Fixed**: the headers' memoized walk is listed as one block and
   later inputs are checked against its own set (docs/CC_ACTIONS.md "Inputs:
   the headers' memoized walk as one block"); the list is the same.
   `deps(@boost.geometry)` 10.5 → 4.8 s; OpenROAD's pass-2 walk 13.9 → 7.4
   s, its critical path 9.75 → 3.4 s.
2. **Big trees published on phase 1's chain.** `@llvm-project` (every rule
   waits for it: the registered toolchains' package `@llvm//toolchain` loads
   its `vars.bzl`) took 8.3 s: two bsdtar passes 3.55 + 1.58 s (genuine
   3.46 + 1.73 s), then hashing the tree 0.96 s, sealing 0.26 s and the
   re-probe's verification 1.15 s; kepler-formal's `@boost_headers` 10.1 s
   (extraction 5.3 s, hashing 1.9 s, sealing 0.5 s, re-probe 2.2 s) — serial,
   every file by its full path. **Fixed**: files hashed side by side, by name
   in their directory's descriptor (docs/REPOSITORY_SLOTS.md "Hashing side by
   side"): 0.53 + 0.69 s and 0.89 + 1.43 s; the hashing threads' kernel time
   19.4 → 3.0 s (overlayfs contends on every path component).
3. **Not fixed (scheduling):**
   - Module resolution is mostly `qt-bazel`'s `git_override` fetch (network,
     both tools).
   - Phase 1 starts with everything waiting for `@llvm-project`: when its
     speculation is blocked at that moment (on tar.bzl's toolchains group,
     evaluated ahead 10 ms later), the coordinator executes it on the
     sequential pass's thread; otherwise it waits for the speculation. Either
     way the sequential pass and the repository lane are held ~8 s, and the
     toolchain packages that need local rules (rules_java's
     `compatibility_proxy`, `local_jdk`, …) load only after it
     (`RegToolchains` +3–4 s). Cores in use stay near 0 for ~8 s.
   - The configured-target chains: a rule hints its dependencies only after
     its toolchain resolution, so nothing below the requested targets loads
     during that window, and `@boost_headers` (12 configured-target levels
     down) is reached only at phase 1 +19–21 s (genuine: 2 s after
     `@llvm-project`), its execution then the end of phase 1. Tried, not
     kept: hinting a rule's target-configuration dependencies when its
     toolchain resolution stops the attempt. It loads the closure in ~2 s,
     but on the pool's round 1, which runs to quiescence before the
     sequential pass and its lane start (phase 1 26.9 against 28.3 s,
     `@boost_headers` at +16 s); restricted to the serving phase it reaches
     nothing. Next steps: a lane that keeps serving local rules while a long
     repository is fetched; dependency hints outside round 1.
   - Kernel time (per-thread sampler, one pre-filled run): the evaluator's
     pool 47 s, module-root warmers 27 s, fetch workers 23 s (package
     loading and extraction on overlayfs) against genuine's 45–49 s in all.

| OpenROAD `build --nobuild //...` | genuine | main | orc-cold |
|---|---|---|---|
| pre-filled | 30.3 / 28.9 / 30.8 s | 68.6 / 59.7 / 60.0 s | **51.1 / 50.4 / 51.7 s** |
| fully cold | 76.3 s | 107.6 s | **98.8 s** |

| rules_lint-python, pre-filled | — | 21.9 / 21.9 / 21.4 s | 21.4 / 21.4 / 21.3 s |
| abseil-cpp, pre-filled | — | 8.5 / 8.5 / 8.4 s | 8.5 / 8.9 / 8.7 s |
| abseil-cpp, fully cold | — | 12.5 s | 11.1 s |

CPU and peak RSS unchanged (OpenROAD pre-filled 310–312 / 297–307 CPU-s,
3.9 / 3.9 GB). stdout, stderr (but elapsed times and the memory-usage
warning) and `MODULE.bazel.lock` identical between main and the branch in
every pair; the action dumps (`BAZEL_RS_DUMP_ACTIONS=1`) identical: OpenROAD
`//:openroad` 13,460 actions, abseil-cpp `//...` 2,313, rules_lint-python
`//...` 403.

## Recommendations

From the corpus-rerun6 run (2026-12-28, the released 0.5.33), in priority
order. One regression against corpus-rerun5: bazel-skylib (B112); 30
projects identical, 8 fail identically, 21 differ only cosmetically, 5
differ (bazel-skylib B112; flatbuffers B82 and rules_jvm_external-simple
B47, where genuine fails too; rules_python-bzlmod's repository modes, by
design; aspect-bazel-examples' test statuses, genuine's environment and
C9), none is blocked. B103 shows in two projects as more parity (C3 and
rules_pkg's C5 gone), B106/B110 in 21 failing consoles; no time or peak
got worse (A/B), rules_python-bzlmod's peak fell below genuine's.

1. **B112** (the regression): make `publish_tree` (src/action.rs) give the
   tree's root (and any directory it renames or writes into) write
   permission before the rename, then set the published modes as now; a
   genuine-captured fixture from `/tmp/opencode/w/corpus-rerun6-b112`
   (an empty tree copied with `cp -R`, a tree whose action ends with
   `chmod 555`, sandboxed and standalone). Also route the error through
   the action-failure report (without `--keep_going` it ends on native's
   fatal path and the dependent test is NO STATUS, not FAILED TO BUILD).
   **Done (b112-b114).**
2. **B113 and B114** (console): classify an unresolvable repository as an
   analysis failure in `--keep_going`'s last line (genuine's
   `not all targets were analyzed`), and print the root module's
   `compatibility_level` / `max_compatibility_level` no-op warnings (12
   projects' every batch command). **Done (b112-b114).**
3. **The other console gaps** of failing commands ("Failing commands'
   consoles (corpus-rerun6)"): `INFO: Found N targets` (count and place),
   BUILD-file evaluation errors without their locations (cel-cpp,
   riegeli), repository rule failures in genuine's words (protobuf,
   rules_cc), and examples-configurations' `PROJECT.scl` error on native's
   fatal path.
4. **Cold analysis parallelism (rules_py, OpenROAD)** and **memory where
   bazel-rs is above genuine** (OpenROAD 3.8 against 2.9 GB, rules_py 3.9
   against 3.3 GB, both at the end of analysis phase 1): unchanged since
   corpus-rerun5 (see its recommendations below).
5. **Warm commands without a snapshot:** cel-cpp's failing warm `--nobuild`
   saves one now (4.4 → 0.35 s); protobuf (11.4 s against the warm
   server's 0.7), rules_cc (5.4), riegeli (2.3), bazel-remote (2.2) and
   `--lockfile_mode=off` (rules_zig 8.8, rules_rust-sys 5.4) still do not.
6. Smaller, genuine fails too: B82 (flatbuffers), B47
   (rules_jvm_external-simple), B81 (not exercised).
7. Corpus method: the memory gate must read the container's cgroup, not
   `/proc/meminfo`; keep comparing consoles of failing commands
   (`/tmp/opencode/w/corpus-rerun6-console.py`), and settle apparent
   slowdowns with the alternating A/B (`corpus-rerun6-ab.py`): this run's
   rules_cc build (121.1 against 104.6 s at loads up to 72) was 99.8 against
   96.9 s there. C8, C10, C11 and now C12 flip between runs.

### Recommendations of corpus-rerun5

From the corpus-rerun5 run (2026-12-16, the released 0.5.20), in priority
order. No regression against corpus-rerun4 (classes, exits, labels, file
lists, test statuses, hashes, times and peaks; a controlled A/B finds no
slowdown of 0.5.20 against 0.5.14); 30 projects identical, 9 fail
identically, 21 differ only cosmetically, 4 differ (flatbuffers B82 and
rules_jvm_external-simple B47, where genuine fails too;
rules_python-bzlmod's repository modes, by design; aspect-bazel-examples'
test statuses, genuine's environment and C9), none is blocked. B98, B99
and P9 are fixed (P9 visible: rules_py's tests at genuine's speed); no new
bug. What is left is performance and the small parity items:

1. **Cold analysis parallelism (rules_py, OpenROAD):** with every
   repository already fetched, genuine analyses rules_py in 10.5 s on about
   23 cores and bazel-rs in 28.0 s on about 6.5 (less CPU in total);
   OpenROAD 14.9 against 21.5 s. Start with rules_py's `config_conditions`
   stage (`BAZEL_RS_TIMING`: 251 s summed over 421,009 evaluations in a
   25.6 s analysis, more than the process's CPU time, so its workers wait
   there; OpenROAD 5.4 s over 132,583): what they wait on, and whether
   conditions shared by many targets are evaluated once.
2. **Memory where bazel-rs is above genuine:** rules_python-bzlmod (2.6
   against 1.8 GB; unchanged since corpus-rerun3) is a transient of
   loading `//...`: +2.5 GB of anonymous memory in 3.6 s, released when
   loading ends, also with every repository in the store (genuine: 1.2 GB
   then). A heap profile at `select.loaded` should name it. OpenROAD (3.8
   against 2.9 GB) and rules_py (3.9 against 3.4 GB) peak at the end of
   analysis phase 1 (the evaluation graph).
3. **P10, the execution order on a busy pool** (examples-frontend's build
   38.6 against 26.9 s in the A/B, 1.4×): the order is improved
   (p10-ready-order: 38.9 → 31.1 s, genuine 28.0; docs/SCHEDULER.md;
   reverted before 0.5.25: no gain, possibly a few percent slower, on
   bwllaming/code's full build — open again).
   Left: input staging of actions with large node_modules input sets
   (examples-frontend's actions hold their jobs about 1.7× as long as
   genuine's at about the same process time; the next.js action stages
   18,360 inputs in 8.7 s, genuine's sandbox setup about 1 s).
4. **Warm commands without a snapshot** (unchanged): a failed analysis
   (protobuf 10.3 s against the warm server's 0.7; rules_cc, cel-cpp,
   riegeli, bazel-remote 2.3–4.7 s) and `--lockfile_mode=off` (rules_zig
   11.3, rules_rust-sys 7.7). Genuine's server keeps its graph in both
   cases; saving the analyzed part of a failed analysis needs a soundness
   design (the failures must replay).
5. **B100** (open; not in the corpus): a refused connection makes genuine
   retry the whole download 5 more rounds (85.8 s and 6 warnings on a
   closed port, bazel-rs 16.1 s and 1). A parity fix that makes bazel-rs
   slower on refused hosts, so the warnings match.
6. Smaller, genuine fails too: B82 (the second failing load of a BUILD
   file is not evaluated, flatbuffers), B47 (rules_android's Android
   configuration distinguisher), B81 (not exercised).
7. Corpus method: compare ratios within a run, and settle any apparent
   slowdown with the alternating A/B (`/tmp/opencode/w/corpus-rerun5-ab.py`
   on the host; corpus-rerun5's five cold "slowdowns" were the network and
   the load). C8, C10 and C11 flip between runs; compare those files with
   several runs of each tool before calling a difference. Keep the absolute
   disk gates (120 GB to start, pause below 60) and delete each project's
   states once hashed: the largest project needs 35 GB.

The corpus-rerun4 recommendations (P9, B98, B99 since fixed; the memory,
cold-analysis and warm-snapshot items carried into corpus-rerun5's list),
the corpus-rerun3 recommendations (B92–B96, P8, B78 since fixed; B34;
the KSP2 output, rules_py's tests, `test_container`, since explained) and
the corpus-rerun2 recommendations (B33, B83–B91 since fixed; B34, B78,
B47, B82; OpenROAD performance) are in this file's git history.
