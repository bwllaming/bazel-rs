# Memory: the default cap, how to measure, what holds the memory (MEM2)

The goal on large monorepos is a peak RSS of about 6–8 GB for any command; bazel-rs must never use
unbounded memory. Every command is a fresh process (no daemon), so the peak of one command is what matters.

## The memory ceiling and its default

`--memory-limit=<MB>` (build/run/test/query) or `BAZEL_RS_MAX_MEMORY_MB` caps bazel-rs's own RSS
(crate::memory_limit; the flag wins over the environment). A watchdog thread polls `/proc/self/statm`
every 250 ms: above 75% of the cap it warns once; above the cap it kills the live child process groups
and exits with **33**, Bazel's OUT_OF_MEMORY. There is no RLIMIT_AS (it would be inherited by every child
action). The cap bounds bazel-rs itself, not its children. Prefer the environment variable: a
`--memory-limit` in a shared `.bazelrc` also reaches genuine Bazel, which rejects the unknown option.

When neither is set, the cap defaults to **the smaller of 16 GB and 50% of MemTotal**
(`memory_limit::default_cap_for_total_mb`, 1 GB = 1024 MB), announced once per run:

| MemTotal | default cap |
|---|---|
| >= 32 GB | 16 GB (16,384 MB) |
| < 32 GB | 50% of MemTotal |

```
bazel-rs: memory limit defaulted to 16384 MB (the 16 GB default cap; at most 50% of machine memory); set BAZEL_RS_MAX_MEMORY_MB (recommended) or pass --memory-limit=<MB> to change it; the cap bounds bazel-rs itself, not child actions
```

16 GB is the safety net, not the target: the measured peaks below are 2–5× under it. It replaced the
sliding scale of perf follow-up 3 (70% below 32 GB, 50% from 32–128 GB, a flat 64 GB above;
docs/REPOSITORY_WARM_PERF.md), which still let one invocation take 64 GB of the 251 GB development host.
The automatic `--loading_phase_threads` bound (`cap / 64 MB` per worker heap, at least 2) is unchanged
(256 workers at 16 GB, more than the CPUs of any host measured).

## Host preparation budgets

`crate::repository_budget::HostBudget` charges a bounded phase before it
copies borrowed data: eight weighted bytes per payload byte (more than once
where a phase copies, escapes or projects) and 128 per node, against a
cumulative byte and node ceiling. Bazel bounds none of these phases (no
attribute, package_group or JSON size limit; `json.encode`/`json.decode`
fail only on a stack overflow, `net/starlark/java/lib/json/Json.java:123-130,
384-394`), so a ceiling a legitimate package reaches is a parity bug, like
the repository caps removed before (docs/REPOSITORY_IO_STREAMING.md, "Cap
inventory") and B72's module metadata (docs/OSS_CORPUS.md).

| Phase (one budget each) | Where |
|---|---|
| a native rule's attributes; a package()/REPO.bazel argument; a Starlark rule's built-in attributes | `native_rules.rs` (Converter, BuiltinConverter) |
| a Starlark rule invocation: its schema and every attribute value | `custom_rule.rs` (rule call) |
| an attribute descriptor's default, provider requirements | `custom_rule.rs`, `providers.rs` |
| a BUILD file's package_group declarations; a visibility list | `package.rs` |
| every package_group the command resolves (cumulative, per command; each group once, also when its resolution restarts or evaluator workers race: `engine::GroupBudget`) | `engine.rs`, `engine/eval/nodes/loading.rs` |
| a `repository_rule()` definition, `subrule()` exports and attributes | `repository_rule.rs`, `subrule.rs` |
| a MODULE.bazel file's tag and innate repository attributes (one per file); an innate `use_repo_rule` group's declarations | `bzlmod.rs`, `repository.rs` |
| one `json.encode`/`encode_indent`/`indent` call; one `json.decode` call (its own floor: 256 MiB / 250,000 nodes and an 8 MiB input) | `json.rs` |

Module extension preparation is unbounded (`HostBudget::unbounded`); the
64-deep nesting guard stays everywhere.

The ceilings were fixed at 64 MiB weighted / 100,000 nodes, which a
legitimate package can exceed: a `filegroup(srcs = glob(...))` of 100,000
files, a Starlark rule with a 150,000-element `string_list`, a
package_group of 150,000 packages (or many smaller ones in one build: the
package_group budget is per command), a 13.5 MB `json.encode` result. Since
the host-budget branch they follow the memory cap the command installed
(`--memory-limit`, `BAZEL_RS_MAX_MEMORY_MB`, the default cap): a phase may
reserve the cap in weighted bytes and the nodes that weigh as much
(`repository_budget::default_ceilings`; `json.decode`'s input may be an
eighth of its byte ceiling). The weights overstate the real allocation
several-fold — a 13.5 MB JSON round trip (300,000 keys) is charged about
1 GB, while the whole command evaluating it with the other large values
below peaks at 269 MB RSS — so only an input that
would exhaust the cap anyway still fails here, before copying it, and the
watchdog's exit 33 stays the real memory limit. Without an installed cap
(library callers, unit tests) the fixed profile applies; it is also the
floor. With neither `--memory-limit` nor `BAZEL_RS_MAX_MEMORY_MB` the cap is
the default one above (the smaller of 16 GB and 50% of MemTotal), so whether
an input near a ceiling loads can depend on the machine: pin
`BAZEL_RS_MAX_MEMORY_MB` in CI (as the default-cap note recommends) for
reproducible outcomes. Snapshots do not key on the cap (src/snapshot/key.rs):
a failure saves none, so one recorded under a larger cap can only replay a
success under a smaller one. No corpus run reported a host preparation limit since B72's fix
(docs/OSS_CORPUS.md; the corpus's largest BUILD file is grpc's 309 KB
`src/core/BUILD`, its largest JSON lockfile 929 KB), and none of ~/code's
canary builds did: neither changes. The opt-in `BAZEL_RS_LARGE_PACKAGES` (×16)
of Otter-man/bazel-rs `ultimate-build` b9bdb6d7 was not ported: an opt-in
leaves the parity bug in place by default, and ×16 is just as arbitrary.

Genuine capture: `tests/fixtures/host_budget/` (capture.py, the workspace,
reference_receipt.json: a package with 110,000-element `filegroup` srcs and
`string_list`, a package_group of 110,001 packages that a consumer's
visibility check resolves and a 10.8 MB JSON round trip, every piece of which
failed with `host preparation node limit exceeded` or `JSON host preparation
resource limit exceeded` before), replayed by `tests/host_budget.rs` under
the suite's 2 GB cap.

## How to measure

- Peak and timeline: `BAZEL_RS_TIMING=1` prints `PERF <t>s rss=<kB> <mark> hwm=<kB>` at the phase marks
  (`plan.phase1_analysis_done`, `plan.phase2_actions_done`, `plan.end`, `execute.end`); with an explicit
  cap the last line is `bazel-rs: peak RSS (VmHWM) N MB (memory limit M MB)`. Measure analysis with
  `--nobuild` and `BAZEL_RS_SNAPSHOT=off` (a snapshot hit skips analysis).
- Retained structures: `BAZEL_RS_TIMING_ALLOC=1` (crate::engine::alloc_report) walks the planning
  structures at the end of phase 2: `PERF-ALLOC <bytes> <bucket>` (packages, plan, configured rules,
  every `action_planning.*` map, shared Starlark data), `PERF-ALLOC-DETAIL` (rule parts),
  `PERF-ALLOC-HEAP` (frozen heaps by referrer) and `PERF-ALLOC-NODES` (planned actions by mnemonic:
  count and bytes split over inputs, dependencies, outputs, arguments, environment, extra, strings,
  execution info and source inputs). `covered=` is the share of RSS the walk attributes.
  `PERF-ALLOC-HEAP-KIND` groups the frozen heaps by name (`rule` = a rule's context attributes before mem4, `analysis`
  = a target's analysis, `unnamed` = a temporary module's or a private heap) with their count and
  references; `PERF-ALLOC-HEAP-TYPE` splits their bytes by value type; `PERF-ALLOC-CONFIGURED` counts the
  configured nodes setting each provider field. `PERF-ALLOC-SHARING` counts, per mnemonic, the planned actions'
  source input lists, those lists without their first entry, their generated input lists and the shared groups,
  with how many are distinct by content (what sharing equal lists keeps). `BAZEL_RS_TIMING_ALLOC_FLAME=<path>` writes the whole
  allocative flame graph (`stack;frames <bytes>` lines) for a closer look. To find where unnamed heaps
  come from, a throwaway build that names every `Module::freeze`/`FrozenHeap::into_ref` heap after its
  caller (`#[track_caller]` in the vendored starlark) shows the call sites in `PERF-ALLOC-HEAP-KIND`.
- Allocation sites of everything live: a jemalloc heap profile. Build a profiling binary in its own
  target directory (no change to the sources):

  ```
  CARGO_PROFILE_RELEASE_STRIP=none CARGO_PROFILE_RELEASE_DEBUG=line-tables-only \
    cargo build --locked --release --features tikv-jemallocator/profiling
  ```

  run it with `_RJEM_MALLOC_CONF=prof:true,prof_final:true,lg_prof_sample:17,prof_prefix:/abs/dir/name`
  (the allocator's symbols are prefixed `_rjem_`, hence the variable name; `prof_final` dumps the heap at
  exit, which for `--nobuild` is the end-of-planning state because the planner's structures are not freed
  before exit) and read the `*.f.heap` file with jemalloc's `jeprof` (`bin/jeprof.in` of the
  tikv-jemalloc-sys crate with `@jemalloc_prefix@` replaced by `_rjem_`), or symbolize the stacks with
  `addr2line -i -f -C` for inline frames. Sampled sizes are scaled by `1/(1-exp(-size/2^lg_prof_sample))`.
  Beware identical-code folding: a monomorphized generic frame may carry another type's name.
  `BAZEL_RS_TIMING_HEAP_DUMP=<prefix>` dumps the heap at every `PERF` mark (`<prefix>.<seq>.<mark>.heap`);
  `BAZEL_RS_TIMING_JEMALLOC=1` adds `PERF-JEMALLOC` lines (allocated, active, resident, retained), which need
  jemalloc's statistics: build with `--features tikv-jemallocator/profiling,tikv-jemallocator/stats`. Compare two
  runs' dumps at the same mark site by site (mem4 diffed a snapshot miss against a snapshot-off analysis).

## What held the memory (MEM2, ~/code at integration-21 stage 3)

Warm `build --nobuild` with `BAZEL_RS_SNAPSHOT=off`, private caches, `--memory-limit=20000`. A heap profile
of `//src/beyondwork.ai/bworker/wcb/...` (3.6 GB live at the end of planning, 4.06 GB peak) showed:

| what | live | fix |
|---|---|---|
| attribute schemas (`BTreeMap<String, AttrSpec>`) copied per rule instance, per configured-target Rule clone and per generated repository | ~470 MB | `custom_rule::SharedSchema`: one `Arc` per rule class |
| module extension group provenance JSON kept for the rest of the process | ~134 MB | regenerated on demand from a small recipe (lockfile modes), checked against the prepared digest |
| package `.bzl` load graphs copied per package | ~135 MB | one shared copy per equal graph (`BzlCache::shared_load_graph`) |
| a second copy of every planned action's source paths (`ActionPlanning::source_inputs`) | ~137 MB | derived from the planned action when equal (`SourceInputs::planned`) |
| deep copies of a configured target's runfiles in its shared `Target` value | ~110 MB | `Target.runfiles: Arc<TargetRunfiles>`, shared with the views |

Peaks after each step are in the series' commit messages; the summary table is at the end of this file.

## TypeScript analysis (perf-ts, ~/code `//src/ts/...`)

aspect_rules_js generates one repository per npm package (~4,300 on ~/code), and an extension's
repositories share one mapping with an entry per sibling. Per-target work proportional to the
repository count dominated warm `build --nobuild //src/ts/...` (snapshot off, private caches):

| what | cost before | fix |
|---|---|---|
| the repo mapping manifest of every js_binary/js_test runfiles tree cloned (and dropped) the mapping of each transitive repository | ~61 s, the ~8.5 GB analysis spike | `runfiles_tree::MappingLookup` borrows the mappings |
| `validate_structure` scanned all inputs per declared tree/directory/symlink input | ~30 s | one `HashSet` lookup each; `namespace_may_overlap` hashes ancestors instead of sorting |
| `rule_surface` copied the rule's repository mapping (~0.8 MB for an npm package target) | ~2.3 s | `RepositorySet::shared_mapping`: one `Arc` per mapping table entry |
| `link_policy` re-canonicalized every materialized root per linked source; resolution re-ran realpath on each | ~4 s | the last canonical root list is shared (`Arc`), resolution trusts it |
| `ctx.expand_location` copied the rule's location map per call | ~2.6 s | read in place with the call's `targets` |

Result: `--nobuild //src/ts/...` 132 s / 8.2 GB peak -> 26 s / 4.6 GB; warm `build //src/ts/...`
(24,608 cache hits) 139 s / 9.1 GB -> 36 s / 4.6 GB. Action dump and action keys unchanged.

## Rust analysis (MEM3, ~/code `//src/rust/...`)

rules_rust expands depsets of provider instances (`CrateInfo`, `DepVariantInfo`, ... in `transitive_crates`
and friends) with `to_list()` in every rustc/clippy action of every crate. A depset element is an owned
snapshot (docs/DEPSETS.md, N49), and each expansion allocated the instance anew; each of its frozen
list/dict fields went to a private frozen heap of its own (N49b) that the caller's heap — and so the
target's frozen analysis heap — kept for the rest of the build. A heap profile of `build --nobuild
//src/rust/...` (8,692 targets, 2,001 actions) showed 8.2 GB of those copies (9.8 million frozen heaps)
out of 9.4 GB live at the end of planning.

| what | cost before | fix |
|---|---|---|
| a struct/provider depset element re-allocated by every `to_list()`, its list/dict fields on one private frozen heap each | ~8.2 GB, 9.8 M frozen heaps | `StructItem::frozen`: the element is allocated once, frozen on one heap with its containers, and shared by every expansion |

Result (`BAZEL_RS_SNAPSHOT=off`, private caches): `--nobuild //src/rust/...` 10.1 GB peak, plan 25 s ->
1.86 GB, plan 15 s; warm `build //src/rust/...` (2,001 cache hits) 10.1 GB / 31 s -> 1.86 GB / 18 s.
Action dump byte-identical and action keys unchanged (the warm build hits every action).

## The whole repository (MEM4, ~/code `//src/...`)

`build --nobuild //src/...` (10,500 packages, 121,000 configured targets, 96,000 planned actions)
peaked at 17.3 GB with the snapshot off and 20.7 GB on a first run with it on (default cap: 16 GB).
Nothing grew super-linearly: the per-tree peaks add up to more than the whole. What dominated was
copies — the same strings held once per place that refers to them:

| what | cost before | fix |
|---|---|---|
| a `File` (three Strings) copied into every depset, dependency view, `ctx.files` struct, target's files and runfiles | ~4.5 GB of String copies | `File` is `Arc<FileData>` |
| an `Artifact` (two PathBufs, owner, producer id) copied into `dry`, the declared map, the index, views and every runfiles mapping | ~2 GB | `Artifact` is `Arc<ArtifactData>` |
| every planned action's inputs and generated inputs as owned `(PathBuf, PathBuf)` pairs: the transitive inputs of Rustc, Clippy, PythonZipper, and each executable's runfiles tree and manifest | ~1.8 GB | `shared_path::SharedPath` (an `Arc<Path>` that compares, hashes and borrows as its `Path`) for `Action::inputs`, `Dependency::destination` and the artifacts' paths |
| each executable's runfiles mapping three times (manifest transform, tree transform, the target's entries) | ~0.8 GB | one shared `RunfilesEntries` list, shared path strings |
| the hidden top-level artifacts (every runfile of every requested executable) each with a copy of the target's key | ~0.6 GB spike at the end of planning | keys by index (`KeyTable`) |
| a configured rule copied into `configured_rules`; native targets deep-copied without select()s; call stacks per copy | ~0.6 GB | `Arc<Rule>` in the plan, the declared native target shared, `Arc<[..]>` call stacks |
| a depset `Item` sized by its largest variants (a label value, 72 bytes) | ~0.3 GB | label and symlink entries boxed: 32-byte items |
| the snapshot save: the 2.1 GB plan encoded, copied into one buffer and compressed while the analysis is in memory | +3.8 GB | parts compressed as they are encoded (`codec::encode_parts_with`, `format::compress_part`) |

Result (release builds, warm private cache, `--memory-limit=24000`):

| run | master 4b8e690 | MEM4 |
|---|---|---|
| `--nobuild //src/...`, snapshot off | 17.3 GB, 188 s | 6.8 GB, 168 s |
| `--nobuild //src/...`, snapshot on, first run (miss, save) | 20.7 GB, 146 s | 8.0 GB, 127 s |
| `--nobuild //src/...`, snapshot hit | — | 5.1 GB, 2 s |

The action dump (`BAZEL_RS_DUMP_ACTIONS=1`, 59,788 actions) is byte-identical.

## Snapshot hits (MEM5, ~/code)

A snapshot hit only decodes the planned request and runs the execution tail, but it held far more than the
decoded plan. On `--config=linux_arm64 //src/rust/...` (rules_rust cross-compiling through the zig cc
toolchain) a hit peaked at 2.6 GB, against 0.9 GB for amd64. A heap profile at the peak showed what was held:

| what | cost before | fix |
|---|---|---|
| every Rustc/Clippy action lists the toolchain's ~4,000 files in full: a 1.28 GB raw plan (arm64), decoded one `SharedPath` allocation per listing (1.2 GB) | ~2.5 GB at the arm64 peak | a path table per GROUPS/NODES section (format 8, docs/PLANNED_REQUEST.md): each distinct path once, every listing an index, decoded as one shared `SharedPath`. The raw plan is 55 MB and the stored snapshot 23 MB instead of 72 MB |
| the whole PLAN section inflated before decoding (768 MB for `//src/...`) and held beside the decoded actions | ~0.7 GB | `codec::decode_stored`: each section is inflated on the thread that decodes it, then dropped |
| an executable's runfiles manifest and tree encode the same entry list, and every name was decoded as its own `String` and then `Arc<str>` | ~0.4 GB (`//src/...`) | a list is written once per section, by content; names are path-table indices; decoded listings share the list and the names |
| stamped tree files' paths built with `join` (the copy grows by doubling); the tree memo of the TypeScript hit holds ~10^5 of them | ~0.08 GB (ts) | exact-size paths |

Result (release builds, warm private cache, real `.bazelrc`, `--memory-limit=20000`). Each hit was the third run
of its binary, and the two binaries ran back to back on the same ~/code state:

| hit | main 59b528b | MEM5 |
|---|---|---|
| `build //src/rust/...` | 889 MB, 0.9 s | 282 MB, 0.7 s |
| `build --config=linux_arm64 //src/rust/...` | 2,594 MB, 2.2 s | 470 MB, 1.5 s |
| `build //src/ts/...` | 1,058 MB, 1.6 s | 880 MB, 1.5 s |
| `build --nobuild //src/...` | 5,215 MB, 2.1 s | 1,202 MB, 1.0 s |

Each hit's stdout and stderr, apart from the PERF lines and timings, are identical to the base binary's. Every
action is still a cache hit (keys unchanged), and `BAZEL_RS_SNAPSHOT=verify` reports `verified` for arm64 rust,
ts and `//src/...`.

What remains:

- **`//src/...`.** The decoded plan itself: the actions' input vectors, each chunk's own path table, the
  dependencies and the path sets.
- **ts.** The execution's tree memo (the npm package trees, ~200 MB live) and the allocator.
- **The allocator.** jemalloc's default of 4 arenas per CPU (256 on the 64-CPU host) keeps memory freed by one
  thread out of the other threads' reach. With `_RJEM_MALLOC_CONF=narenas:4` the ts hit peaks at 776 MB instead of
  920 MB, and with `dirty_decay_ms:0` at 697 MB.
  - This is not changed here. It is process-wide, and fewer arenas may slow the parallel analysis.

## OpenROAD (openroad-perf, docs/OSS_CORPUS.md P6)

`build --nobuild //...` of OpenROAD (6,773 targets, 65,387 configured rule targets, 18,561 C++ compiles) peaked
at 9.2 GB (genuine 9.3.1: 3.0 GB). Heap profiles at every `PERF` mark (`BAZEL_RS_TIMING_HEAP_DUMP`) placed the
peak at the end of pass 2, when every target's delta waits for the cursor (the analysis critical path, boost's
cc_libraries, ends ~90% into the plan):

| what | at the peak | fix |
|---|---|---|
| each compile lists its compilation context's transitive headers (3,000–11,000; 54 M input pairs) | ~2.0 GB | `create_cc_compile_action` walks the headers (or the toolchain's `all_files`) through the memoized depset walk, so the registration carries it as a shared run (`input_memo`); the lowering holds it as one shared input group at its place among the action's own inputs (`PlannedAction::groups_at`, docs/PLANNED_REQUEST.md format 10) when listing it changes nothing but the list (none of the action's own execution paths is one of the run's; the listed action validates against the run's namespace) |
| the provisional reads of a memo value copied into every worker delta using it | ~0.8 GB | `TargetDelta::shared_reads`: the memo value's list, shared |
| a shared group's source paths as owned `PathBuf`s | ~0.5 GB | `InputGroup::sources` share the artifacts' `SharedPath`s |
| the linearizer's tape buffer kept the capacity of its largest step (recording runs only) | ~0.4 GB | shrunk to 64 Ki ops after a step |
| transcripts kept with their growth's spare room | ~0.2 GB | shrunk when published |

Result (non-LTO builds of b8ce9666 and the branch, alternating, three rounds, load 12–42; private caches; the
cold run fetches everything):

| run | b8ce9666 | openroad-perf |
|---|---|---|
| cold `--nobuild //...` | 125.9 / 111.0 / 110.8 s, 9,169 / 9,167 / 9,126 MB | 87.2 / 93.7 / 96.4 s, 6,961 / 6,957 / 6,983 MB |
| first repeat (re-analysis, recording) | 85.8 / 60.7 / 87.0 s, 9,130 / 9,116 / 9,141 MB | 66.4 / 47.1 / 48.9 s, 6,947 / 6,955 / 6,950 MB |
| snapshot miss (`--define` changed) | 57.0 / 57.1 / 56.0 s, 9,121 / 9,097 / 9,159 MB | 30.5 / 34.0 / 31.0 s, 6,934 / 6,944 / 6,952 MB |
| snapshot hit | 1.7 / 1.6 / 1.6 s, 3,333 / 3,309 / 3,328 MB | 1.3 / 1.2 s, 1,674 / 1,675 MB |
| `--nobuild`, snapshot off (heap profile's run) | 8.33 GB peak | 6.36 GB peak |

The action dump of `//src/utl:utl //src/sta:opensta_lib` (7,843 actions) is byte-identical, and the
`//:openroad` build's 15,223 `bazel-bin` files match genuine's. What holds the remaining ~6 GB live at the peak: the
analysis results awaiting their merge (Starlark heaps, providers, the registered actions' input lists, ~1.6 GB),
the deltas (~0.9 GB), the phase-1 configured rules and packages (~1.5 GB), the remaining listed inputs (~0.4 GB)
and, while recording, the transcripts (~1.1 GB at the end of phase 1). The next step is the cursor's lag: deltas
merged as their entries' turns come would not all be alive at once.

## Snapshot misses (analysis-memory, ~/code and OpenROAD)

Heap profiles at every `PERF` mark (`BAZEL_RS_TIMING_HEAP_DUMP`) and `BAZEL_RS_TIMING_ALLOC` of `build --nobuild`
snapshot misses (`--define` changed, recording on). Both peaks are at the end of the deferred walk, after the
cursor merged everything, not while results wait for it: OpenROAD's cursor waits ~10 s for the boost chain, but
what the waiting entries hold (prepares, unmerged deltas: ~1 GB live mid-wait) is gone again at the walk's end,
where the merged plan, the walk's tables and phase 1's structures peak together.

| what (~/code `//src/...`) | at the peak | fix |
|---|---|---|
| each of 31,114 PyCompile actions listed the Python runtime's ~1,650 files (rules_python `actions_run`: the interpreter as executable, `inputs = depset([src], transitive = [runtime files])`, the precompiler as a tool); the shared run could not be a group beside the precompiler's runfiles tree, and the run also held the interpreter listed first | 1.65 GB (mostly pruned as unreachable in the tail) | the run is one group beside the tree (planned request format 11: `groups_at` places shared runs only, runfiles trees stay after all own inputs), without the entries the action lists first (`SharedInputs::group_beside`) |

Result (non-LTO builds of main 0d2e0367 and the branch, alternating, three rounds, load 8–23, private caches):

| run | main | analysis-memory |
|---|---|---|
| ~/code `--nobuild //src/...`, snapshot miss | 22.0 / 23.5 / 23.3 s, 9,596 / 9,677 / 9,591 MB | 22.4 / 23.9 / 21.4 s, 7,915 / 7,954 / 7,927 MB |
| OpenROAD `--nobuild //...`, snapshot miss | 30.2 / 30.9 / 32.6 s, 6,895 / 6,909 / 6,911 MB | 28.6 / 29.8 / 28.3 s, 6,908 / 6,901 / 6,904 MB |

The action dump of ~/code `//src/...` (5.5 M lines) and stdout are byte-identical; `BAZEL_RS_RUN_GROUPS=0` (lists
every run in full) gives the same dump and the same aquery output (text and jsonproto, PyCompile included).

What remains on OpenROAD (live at the walk's end ~6.5 GB, 7.0 GB resident; genuine 3.0 GB), none of it a single
large item: the planned actions (1.2 GB: CppCompile arguments 250 MB as owned strings, 18,561 x ~200;
GenerateMoc's inputs 122 MB, its memoized run only the first of a dozen header depsets; the test runfiles
trees' and manifests' 30,839 nodes 190 MB), the targets' frozen analysis heaps (0.56 GB in 343,000 heaps),
packages and configured rules (0.9 GB), the walk's own tables freed at its end (published results, shared-input
memos, provisional reads, observations: ~0.4 GB) and phase 1's evaluator tables freed after it (~0.2 GB), and the
snapshot recording (+0.45 GB live: the incremental tracker's tapes and the observations; +0.8 GB resident
against `BAZEL_RS_SNAPSHOT=off`: 6.28 GB). jemalloc's arena count and decay times change nothing (narenas 16/64,
dirty decay 1 s, background thread: 6.87–7.05 GB).

## Test execution (miss-and-test-mem, ~/code)

`test` of a 129-target ~/code sample (Go, Python, JS/vitest tests; built beforehand, `--nocache_test_results`,
`--jobs=32`, derived snapshot hit: 1.8 GB at `execute.start`) grew bazel-rs to 7.8 GB within ~70 s and stayed
there while the tests ran. Heap profiles (`lg_prof_interval`) put ~5.4 GB of the 6.9 GB live heap in
`test_runner::Runner::run_unit`: each running test held its whole runfiles list several times over — the
expanded tree files (`ContentSource::Tree`: rules_js `node_modules` packages, hundreds of thousands of files per
test) as `(ContentInput, destination)` inputs, their layouts' exec paths, a cloned `staging` list, the `links`,
and inside `stage_test_inputs` a cloned `staged` map and a hex digest per entry — and kept the inputs, layouts
and links alive for the whole test run.

| what | at the peak | fix |
|---|---|---|
| a running test's runfiles inputs, layouts, staging copy and links, live until the test ends | ~5 GB at 32 jobs | the inputs and layouts are moved into the staging list (the remote view, which borrows them, keeps a copy only when a remote executor or spawn cache is active), `stage_test_inputs` consumes it (a first pass checks one-artifact-per-path with 32-byte digests, then the entries move into the staged/live maps), the links are dropped after staging |

Result (non-LTO, alternating, three rounds, load 31–42; bazel-rs's own peak VmRSS, 0.5 s polls):

| run | main 92711fc8 | branch |
|---|---|---|
| 129 tests, `--nocache_test_results`, snapshot hit | 7.76 / 7.78 / 7.81 GB, 238 / 241 / 245 s | 3.71 / 3.74 GB (first run a miss: 5.81 GB), 248 / 236 / 235 s |

Test cache keys are unchanged (the same `tests/<key>` entries); the staged set is the same (the first input at a
path is kept, a second identical one skipped, a different one fails as before). What remains at the peak
(~2.1 GB live): the tests mid-staging (their expanded tree entries, ~0.9 GB), the executed actions' cache
validation (`cache_valid`, tree stamps, ~0.5 GB) and the decoded plan.

## String interning (string-interning, ~/code and OpenROAD)

Sharing by `Arc` only helps when one value is handed around; equal strings computed independently were each
their own allocation. `BAZEL_RS_STRING_CENSUS=1` (crate::engine::string_census) walks the planned actions, the
labels of the main planning maps and the planned artifacts at the end of phase 2 and prints, per category, the
strings' count, their heap bytes (allocator size classes, an `Arc`-shared string once), their distinct contents
and what content interning would save (`bytes - (unique_bytes + 16 * unique)`; inline sizes not included).
Snapshot-miss `build --nobuild` (the largest rows; MB):

| category (~/code `//src/...`) | count | heap | distinct | saving |
|---|---|---|---|---|
| `Dependency::action_id` | 1,028,197 | 77.5 | 4.1 | 72.4 |
| action tree/symlink/constant-metadata paths | 451,409 | 73.2 | 10.0 | 62.1 |
| `Label` name / repository / package | 1,338,886 each | 59.8 / 50.1 / 10.0 | 6.2 / 0.3 / 0.1 | 51.6 / 49.7 / 9.9 |
| `Action::arguments` | 1,056,511 | 70.6 | 17.5 | 50.9 |
| artifact real/exec paths | 425,830 | 68.6 | 19.2 | 47.1 |
| parameter file contents | 32,965 | 191.3 | 160.4 | 30.4 |
| environment maps (whole) / execution-info maps (whole) | 95,524 | 22.8 / 19.5 | 1.8 / 0.0 | 21.0 / 19.5 |

| category (OpenROAD `//...`) | count | heap | distinct | saving |
|---|---|---|---|---|
| `Action::arguments` | 5,294,430 | 166.4 | 8.1 | 156.8 |
| write-action contents | 19,150 | 107.1 | 23.7 | 83.3 |
| `Dependency::action_id` | 1,457,326 | 81.3 | 2.2 | 78.5 |
| `Label` name / repository / package | 648,161 each | 27.9 / 16.3 / 6.7 | 3.4 / 0.0 / 0.0 | 23.1 / 16.3 / 6.6 |
| parameter file contents | 11,999 | 89.0 | 72.1 | 16.7 |

Whole argument lists are not shared: the distinct lists are all the non-empty ones (every compile names its own
source and output). The census counts labels only as keys of the main maps (plan, configured nodes and rules,
packages, the `action_planning` key maps, target identities); a `Label` value is held in many more places. The
frozen Starlark heaps (a measurement-only walk of every string value in the 315,000 / 296,000 heaps reachable from
the planning structures) hold 136 / 106 MB of strings, of which 127 / 95 MB are copies of a string in another heap
(none within one heap); deduplicating across frozen heaps would need values of one heap pointing into another and
is not done.

`crate::interner::IStr` is a process-global, sharded (64 mutexes, picked by the text's hash) interner in safe code.
A distinct text is copied once into a leaked arena chunk (split off the chunk's front and validated back into a
`str`) and gets the next id; an `IStr` is that 4-byte id (`NonZeroU32`, so `Option<IStr>` is 4 bytes too). The ids
name slots of a table of segments, each twice the size of the one before and allocated on first use; a slot is a
`OnceLock<&'static str>` set once when the text is interned and read without a lock. Equal texts are one id, so
equality compares ids. A thread's last 2,048 interns (by hash) answer repeats without the shard lock, which keeps a
snapshot hit's decode as fast as before. It hashes, orders, prints (`Display`, `Debug`) and serializes exactly as the
`String` of its text, so maps keep their order, action keys and the snapshot's encoded bytes are unchanged, and a
snapshot decode interns what it reads (a hit shares the texts too). It never frees: it holds only long-lived,
repeating strings — a planned action's arguments, a dependency's producer id, a `Label`'s repository, package and
name (`Label` is 12 bytes instead of 72 and its clone copies three ids), aquery's described arguments
(`InternedStrings`, which replaced the per-list packed allocation of `PackedStrings`). A transient label parsed and
dropped adds nothing new: the distinct label texts of a build are a few MB.

The representation matters (non-LTO, alternating, three rounds; peak RSS in MB): an `&'static str` (16 bytes) held
~300 MB more than an 8-byte thin pointer, which needs `unsafe`; the 4-byte id holds less than either:

| `IStr` | ~/code miss | OpenROAD miss |
|---|---|---|
| main a3fc9f40 (no interning) | 7,685 / 7,672 / 7,650 | 6,716 / 6,696 / 6,701 |
| `&'static str`, 16 bytes | 6,866 / 6,918 / 6,794 | 5,726 / 5,720 / 5,721 |
| thin pointer, 8 bytes (unsafe; not merged) | 6,528 / 6,508 / 6,583 | 5,422 / 5,416 / 5,415 |
| id, 4 bytes | 6,426 / 6,543 / 6,474 | 5,293 / 5,295 / 5,274 |

Result (non-LTO builds of main a3fc9f40 and the branch, alternating, three rounds, load 10–25; private caches;
peak RSS of the bazel-rs process; MB):

| run | main | string-interning |
|---|---|---|
| ~/code `--nobuild //src/...`, snapshot miss | 23.3 / 23.0 / 23.2 s, 7,615 / 7,665 / 7,605 | 21.3 / 21.3 / 21.0 s, 6,514 / 6,387 / 6,486 |
| ~/code snapshot hit | 0.6 / 0.7 / 0.6 s, 1,166 / 1,157 / 1,166 | 0.6 / 0.6 / 0.6 s, 1,043 / 1,061 / 1,047 |
| OpenROAD `--nobuild //...`, snapshot miss | 32.2 / 31.5 / 31.2 s, 6,705 / 6,697 / 6,708 | 28.5 / 28.5 / 29.0 s, 5,260 / 5,295 / 5,309 |
| OpenROAD snapshot hit | 1.2 / 1.2 / 1.2 s, 1,800 / 1,802 / 1,800 | 1.2 / 1.2 / 1.2 s, 1,529 / 1,529 / 1,529 |
| ~/code `aquery 'kind("cc_.*", //src/...)'` | 55.4 / 54.7 / 55.1 s, 10,718 / 10,725 / 10,737 | 46.2 s, 8,577 |

The cold OpenROAD run (everything fetched, on main db047837 with the 8-byte representation) peaked at 6,926–6,935
MB on main and 5,619–5,677 MB on the branch, in about the same time (downloads dominate). The saving is larger than
the census rows: every `Label` copy outside the measured maps (attribute values, dependency edges, providers'
owners, query and planning tables) shrank too. The action dumps of ~/code `//src/...` (5.7 M lines) and OpenROAD
`//:openroad` (17.6 M lines) and the aquery output (text, jsonproto and proto; OpenROAD `//src/utl:utl`, ~/code
`//src/rust/...`) are byte-identical.

Not done (each under ~80 MB on either workload): sharing equal environment and execution-info maps through one
`Arc` (~40 MB on ~/code), write-action contents (83 MB on OpenROAD), the artifacts' owner strings and File paths,
the Starlark `Label` value (`LabelValue`, three Strings in the frozen heaps; it is part of the frozen-heap page
format). Lazily expanded command lines (keeping a Starlark spawn's `Args` with its depsets and expanding argv only
for the key, the execution and aquery) would now save at most the 4-byte argument slots (OpenROAD: 21 MB of
5.3 M arguments) and the 8 MB of distinct texts, while every key computation, snapshot encode and aquery would
expand again and byte identity would rest on a second expansion path; not worth it.

## Snapshot misses, round 2 (openroad-mem2, OpenROAD and ~/code)

Heap profiles at every `PERF` mark (`BAZEL_RS_TIMING_HEAP_DUMP`), `BAZEL_RS_TIMING_ALLOC`, the string census, and the
process's RSS polled every 5 ms beside the marks (the marks alone missed where the peak was). New marks
`snapshot.save.sections_started`, `snapshot.save.plan_encoded` and `snapshot.save.sections_joined` bracket the
save's encoding; jemalloc's `prof.gdump` switched on between the first two (a throwaway build) dumped the heap at
each new high of the save. On ~/code the snapshot save was the process's peak (+0.45 GB over the analysis), and on
OpenROAD it rose as high as the analysis peak (+0.66 GB) once that came down:

| what | before | fix |
|---|---|---|
| the GROUPS table found distinct shared input groups by their encodings, every path in full, held as map keys | OpenROAD ~0.6 GB at the save (361 groups), the plan's encoding 2.9 s | a hash of each group's encoding (no buffer), equal hashes compared by value (`codec::group_table`); the GROUPS section encodes on its own thread beside the chunks: 1.4 s |
| every NODES chunk and the GROUPS section encoded whole (a doubling buffer, then a copy with its path table prepended) and then compressed; the DERIVE and INDEX sections encoded whole too (~/code: ~150 MB raw each) | ~/code ~0.3 GB at the save | sections stream into compressed frames as they are written (`codec::encode_parts_framed`, `codec::encode_compressed`): a path table and its body framed apart inflate to the same bytes, DERIVE and INDEX are byte-identical to `compress_plan`'s; a section's path table holds each path once |
| INPUTS sorted the 0.5 M observations with a stable sort's scratch copy, in a doubling vector, beside the plan's encoding | ~/code ~0.2 GB at the save | sorted per path (each path's list stably by operation: the same order), exactly sized, the per-tree selection's room returned; INPUTS starts once the plan is encoded (two transient peaks one after the other; the plan's encoding got faster by more than INPUTS takes) |
| an executable's runfiles paths (`Arc<str>`), one copy per executable | OpenROAD 141 MB (3.7 M entries, a few thousand paths) | shared by content (`interner::shared_str`) |
| write-action contents (each executable's repository mapping manifest, launcher scripts) | OpenROAD 83 MB saving | `WriteContent`: an `Arc<[u8]>` shared by content (`interner::shared_bytes`), deref, `Debug` and encoding as the `Vec<u8>` it replaced |
| `package::Rule::srcs`, a `String` per dependency label in each rule and in each configured copy (a select() or late-bound default clones the rule) | OpenROAD ~150 MB | interned (`IStr`) |
| a compilation context's headers memoized only from their second request in the run that created them: a target's first compile (the only one of a single-source `cc_test`) listed all of its dependencies' headers as its own inputs | OpenROAD CppCompile own inputs 190 MB | on the first request the run is the node's first child's memoized walk (`MemoUse::Shared` as `MemoUse::FirstChild` there; still a function of the run's sequential requests): 66 MB |
| a shared run's namespace computed twice (the walk's for the analysis check, the run's for planning) and a third map of first occurrences equal to the namespace's | OpenROAD ~150 MB at the walk's end | the walk's namespace when every execution path is its File's path (the same function of the same bytes), its map for the first occurrences |
| the growth room of deltas' reads and operations, captured events and load units' observations waiting for their merge | tens of MB | shrunk when built |

Result (non-LTO builds of main 5e58574b and the branch, alternating, three rounds, load 10–17; private caches; the
bazel-rs process's peak RSS, MB):

| run | main | openroad-mem2 |
|---|---|---|
| OpenROAD `--nobuild //...`, snapshot miss | 30.5 / 28.7 / 29.3 s, 5,327 / 5,299 / 5,289 | 25.6 / 26.9 / 28.0 s, 4,694 / 4,715 / 4,703 |
| OpenROAD snapshot hit | 1.2 / 1.2 / 1.3 s, 1,544 / 1,543 / 1,544 | 1.2 / 1.2 / 1.2 s, 1,281 / 1,276 / 1,277 |
| ~/code `--nobuild //src/...`, snapshot miss | 21.8 / 20.8 / 21.0 s, 6,538 / 6,398 / 6,431 | 19.7 / 18.4 / 21.1 s, 5,985 / 5,987 / 5,977 |
| ~/code snapshot hit | 0.6 / 0.7 / 0.7 s, 1,039 / 1,050 / 1,050 | 0.7 / 0.7 / 0.7 s, 1,032 / 1,030 / 1,029 |

The action dumps of OpenROAD `//:openroad` (17.6 M lines) and ~/code `//src/...` (5.7 M lines), stdout and stderr
(but progress counters) are byte-identical; `BAZEL_RS_SNAPSHOT=verify` reports `verified` for both misses' hits.

What remains: both peaks are now at the end of the deferred walk, where the analysis is complete and what the walk
held for its last merges coexists with it (OpenROAD ~4.6 GB live, ~0.58 GB of it freed within ~0.3 s after the
walk). The largest parts there: the frozen analysis heaps (~0.5 GB), the planned actions (~0.5 GB: CppCompile and
GenerateMoc own inputs 66 and 122 MB — GenerateMoc's inputs walk a dozen header depsets whose files overlap, so
only the first is a clean run —, the test runfiles trees' and manifests' identical input lists 118 MB), packages
and the configured rules' attribute maps (a select() or late-bound default deep-copies `CustomInvocation::attrs`:
~0.1 GB), loaded `.bzl` modules (~0.3 GB), the evaluator's phase-1 tables (~0.37 GB) and the shared runs' groups
with their source lists (~0.16 GB). OpenROAD's goal of 4.5 GB is not reached.

## Small frozen heaps and shared depset elements (mem3, rules_py and OpenROAD)

rules_py's cold `build --nobuild //...` peaked at ~6.1 GB (genuine 3.3 GB; docs/OSS_CORPUS.md P8): 277,426
configured targets, most of them rules_cc's rule-based toolchain targets (`cc_args`, `cc_feature`, `cc_tool`, ...)
configured ~16 times over the toolchain transitions. `BAZEL_RS_TIMING_ALLOC` at the end of a warm analysis
(snapshot off) and `PERF-ALLOC-HEAP-KIND`/`-TYPE` (frozen heaps by name and value type; the call sites of unnamed
heaps from a throwaway `#[track_caller]` build) showed:

| what | before | fix |
|---|---|---|
| a frozen struct or provider (a dependency's `FeatureInfo`/`ArgsListInfo` tree) snapshotted anew by every depset holding it, each element's value then copied onto a frozen heap of its own by its first `to_list()` | rules_py: 0.89 GB of snapshots (`shared:StructItem`), 688,731 frozen heaps reachable from the providers (0.50 GB) | the snapshot of a frozen value is kept by the value's address (weak entries) and shared; its element is the value itself, held with the evaluating heap's frozen heaps (docs/DEPSETS.md N49): 0.12 GB, 265,434 heaps |
| immutable string lists and dicts made per read, each on a frozen heap of its own that the reading heap kept: `ctx.fragments.cpp.copts` and the other fragment lists, ctx surface lists and dicts, `string_dict`/`string_list_dict` attribute values, `cc_common` expanded options | OpenROAD: 37,710 fragment-list heaps (31 MB); rules_py: 58,874 `string_dict` heaps | `crate::frozen_share`: one frozen value per distinct content, shared (Starlark has no identity comparison; equal frozen values are the same observable value) |
| `HeaderInfo`'s header getters: a frozen list per read; rules_cc reads its dependencies' lists in every compile | rules_py 24,267 heaps (58 MB), OpenROAD 28,386 (21 MB) | made once per `HeaderInfo`, shared by its copies |
| a configured node's inline provider options (424 bytes; most nodes set one field or none) | rules_py `configured_nodes` 191 MB | the rare providers boxed (112 bytes), an empty node one shared allocation: 104 MB |
| a depset struct snapshot's field names and provider key as `String`s, its fields in a growable vector | rules_py 0.12 GB after the first fix | interned (`IStr`), boxed slice: 68 MB |

The frozen heaps reachable from the providers went from 688,731 to 184,542 on rules_py and from 291,973 to 55,186
on OpenROAD. Warm `--nobuild` analysis (snapshot off) peaks: rules_py 5,669 -> 4,020 MB, OpenROAD 4,466 ->
4,138 MB. The action dumps of rules_py `//...` (3.3 M lines) are byte-identical, the warm rules_py `build` after the
change hits all 9,903 cached actions, and stdout is unchanged.

Results (non-LTO builds of main 2620fb87 and the branch, one run each under the heavy lock, `--jobs=8`, private
state; peak RSS of the bazel-rs process; the cold runs fetch everything):

| run | main 2620fb87 | mem3 |
|---|---|---|
| rules_py cold `--nobuild //...` | 71.5 s, 6,180 MB | 72.2 s, 4,894 MB |
| rules_py `build //...` (after the cold run) | 238.7 s, 5,950 MB | 229.8 s, 4,740 MB |
| rules_py `--nobuild`, snapshot off (`BAZEL_RS_TIMING_ALLOC`'s run) | 45.3 s, 5,669 MB | 35.0 s, 4,020 MB |
| OpenROAD cold `--nobuild //...` | 132.3 s, 4,812 MB | 194.0 s (slow downloads; CPU 247 s against 287 s), 4,230 MB; again: 103.4 s, 4,272 MB |
| OpenROAD `--nobuild`, snapshot off | 34.8 s, 4,466 MB | 33.3 s, 4,138 MB |
| ~/code cold `--nobuild //src/...` (528c2fdc) | 149.2 s, 6,386 MB | 126.6 s, 5,978 MB |
| ~/code snapshot miss (`--define` changed) | 35.6 s, 6,173 MB | 31.1 s, 5,727 MB |

`BAZEL_RS_SNAPSHOT=verify` reports `verified` on rules_py, OpenROAD and ~/code. The action dumps of OpenROAD
`//src/utl:utl //src/sta:opensta_lib` (1.8 M lines) and ~/code `//src/...` (5.95 M lines; the repository tree
paths of the two private caches normalized) are byte-identical, as are stdout and the rules_py dump.

What remains, by size at the end of a warm rules_py analysis (3.45 GB resident): the frozen heaps (0.42 GB; the
largest kind is each rule's context attributes, `ctx.attr`/`files`/`file`/... structs that a target's analysis heap
keeps for the rest of the build: rules_py 50,450 heaps, 106 MB, OpenROAD 16,078 heaps, 119 MB — mostly the
attribute structs' field maps and names and the `ctx.files` lists), the planned actions and the planning maps
(`nodes`, `dry`, `plan`, `views`: ~0.6 GB), packages (0.1 GB) and the depset DAG (0.08 GB). The cold peak sits
~0.8 GB above the warm one, during the deferred walk while the snapshot recording's tapes are alive. Building the
attribute structs on the analysis heap (immutable, not frozen, so the module freeze keeps only what the providers
hold) would release most of the attribute heaps; it changes how every `ctx.attr` value is allocated and is not done
here.

## Transcripts, context attributes, shared input lists (mem4, rules_py and OpenROAD)

Heap profiles at every `PERF` mark of a snapshot miss and of a snapshot-off analysis of rules_py (a profiling build
with `tikv-jemallocator/profiling,stats`, `BAZEL_RS_TIMING_HEAP_DUMP`, `BAZEL_RS_TIMING_JEMALLOC`), compared site by
site at the walk's highest mark, and `BAZEL_RS_TIMING_ALLOC` with the new `PERF-ALLOC-SHARING` showed:

| what | before | fix |
|---|---|---|
| the evaluator's transcripts: a 56-byte `Event` per recorded effect (a package id inline), millions of them held until the walk ends; the snapshot recording adds an `Access` per target lookup | rules_py miss: 0.79 GB of transcripts at the peak (0.19 GB with the snapshot off) — most of the ~0.8 GB the cold/miss peak sat above the warm one | `Event` is 16 bytes: rare large payloads boxed (`transcript::Text` for warnings/prints/errors, the package id, the print list), `Access(NodeId)`/`AccessLabel(Box<Label>)`, `MemoEnd(u64)`/`MemoFailed`, a scope's name a `&'static &'static str` |
| each rule's `ctx.attr`/`files`/`file`/`outputs`/`executable`/`split_attr` built on a frozen heap of its own, which the target's analysis heap referenced for the rest of the build | rules_py 50,450 heaps, 106 MB (frozen heaps 420 MB in all); OpenROAD 16,078, 119 MB (262 MB) | the structs are values of the analysis heap: immutable lists and dicts (the vendored `Heap::alloc_immutable_list`/`_dict`, mutating them fails with `trying to mutate a frozen list value` as before), `ctx.outputs`/`ctx.executable` hold heap values (`OutputsGen`/`ExecutableStructGen`), lifted subrule attributes on a frozen heap only when a rule has some; the module's freeze copies only what the providers hold. Frozen heaps: rules_py 241 MB, OpenROAD 115 MB |
| planned actions listing equal source input lists, each its own `Vec` | OpenROAD: 655 GenerateMoc lists of ~5,800 headers (39 distinct), 13,000 runfiles manifest/tree lists (4,641 distinct), 18,561 compile lists (9,782 distinct): 0.77 GB of planned nodes | `Action::inputs` is `action::InputPairs`, an `Arc<Vec<…>>` that derefs to the `Vec` and copies on write; planning looks each planned action's list (8 entries or more) up by a hash of its entries' bytes in a weak table and shares an equal one (`InputPairs::shared`). Planned nodes: OpenROAD 0.56 GB, rules_py 177 → 123 MB |
| an artifact's owner label and producer id, a File's owner, as `String`s per artifact/File | rules_py `dry` 186 MB, `FileData` 78 MB | interned (`IStr`: compares, orders, hashes, prints and pages as the `String`): 146 and 54 MB; OpenROAD artifact index 121 → 92 MB, `FileData` 52 → 37 MB |

Results (non-LTO builds of main 57dce636 and the branch, one run each under the heavy lock, `--jobs=8`, private
state; the bazel-rs process's peak RSS; the cold runs fetch everything):

| run | main 57dce636 | mem4 |
|---|---|---|
| rules_py cold `--nobuild //...` | 69.2 s, 4,813 MB | 66.6 s, 4,008 MB |
| rules_py `build //...` (after the cold run) | 239.7 s, 4,691 MB | 237.0 s, 3,895 MB |
| rules_py snapshot miss (`--define` changed) | 31.7 s, 4,705 MB | 32.6 s, 3,885 MB |
| rules_py `--nobuild`, snapshot off | 29.0 s, 4,066 MB | 24.8 s, 3,532 MB |
| OpenROAD cold `--nobuild //...` | 165.4 s (downloads), 4,310 MB | 111.2 s, 3,883 MB |
| OpenROAD `--nobuild`, snapshot off | 21.4 s, 4,093 MB | 22.3 s, 3,647 MB |
| ~/code cold `--nobuild //src/...` (32191501) | 126.1 s, 5,949 MB | 124.1 s, 5,627 MB |
| ~/code snapshot miss (`--define` changed) | 24.1 s, 5,748 MB | 23.5 s, 5,400 MB |

The snapshot miss of rules_py went 4,705 → 4,285 MB with the transcripts, → 3,965 MB with the context attributes,
→ 3,885 MB with the interned owners. `BAZEL_RS_SNAPSHOT=verify` reports `verified` on rules_py, OpenROAD and ~/code;
the action dumps of rules_py `//...` (3.3 M lines), OpenROAD `//src/utl:utl //src/sta:opensta_lib` (1.8 M lines) and
~/code `//src/...` (5.96 M lines) are byte-identical, as is stdout. Mutating any context attribute value fails as before (also an
aspect's `ctx.rule` lists of a Starlark rule, mutable before: they are the same immutable values now; a native
rule's `ctx.rule.attr` under an aspect, `native_aspect.rs`, built mutable lists and dicts until parity-b96, which made
them immutable like genuine's with the same helpers, tests/fixtures/native_aspect_immutable).

What remains: the peaks are at the end of the deferred walk, where the evaluator's tables (the key interner
~0.12 GB on rules_py, transcripts ~0.06 GB, attempts and published values ~0.1 GB, the speculative scratch engine's
cloned maps ~0.06 GB) coexist with the planning result. The planned actions' generated input lists are not shared
(OpenROAD's GenerateMoc 248 K entries in 11 distinct lists, compiles 573 K in 2,126), nor are the shared groups
(770, 457 distinct). With `--keep_going` the walk's dependency edges hold full configured-target keys (~0.11 GB on
rules_py). The snapshot recording's observations (OpenROAD ~0.19 GB at the peak) and the incremental tracker's
tables (~0.1 GB) are what the save needs. rules_py is still ~0.7 GB above genuine's 3.3 GB, OpenROAD ~0.6 GB.

## A module extension's closures (mem5, rules_python-bzlmod)

rules_python-bzlmod's cold `build --nobuild //...` peaks at 2.6 GB. Genuine Bazel peaks at 1.8–1.9 GB, and at
1.2 GB with every repository already fetched (docs/OSS_CORPUS.md, corpus-rerun5). The peak is a transient: RSS climbs
~0.6 GB/s from 3.0 s to 2.56 GB at 7.2 s, then falls to 1.1 GB.

**What it is.** The peak was located in three steps:

- A jemalloc profile every 256 MB of allocation (`lg_prof_interval:28`) peaks at 3.8 GB (scaled). 99% of it sits
  under `extension_ctx::execute`, the Starlark evaluation of one module extension. 2.8 GB of that is arena chunks of
  the extension's heap (`alloc_layout_slow`/`new_chunk`). The rest is Rust allocations owned by heap values (dict
  tables 0.42 GB, lists, strings).
- Per extension, `@rules_python//python/extensions:python.bzl%python` runs 3.9 s and leaves 2,815 MB of arena
  chunks. Every other extension stays under 64 MB.
- The vendored starlark's heap profile (`ProfileMode::HeapAllocated`) of that extension counts 27.0 M allocations
  and 2.43 GB. The bulk is the PEP 440 version parser (`python/private/version.bzl`), called 76,539 times, plus marker
  evaluation. It builds a parser struct of bound-method lambdas per parse (`mkmethod`: `lambda *args, **kwargs:
  method(self, ...)`) and predicate closures per token (`_in`, `_is`). By value type that is 9.9 M dicts, 4.6 M
  strings, 2.9 M lists, 2.6 M captured cells, 2.4 M functions and 1.0 M tuples. By function, the closure factories
  `_in`, `_is` and `mkmethod` alone account for 1.2 GB.

It is all garbage, but it stays until the extension's heap is dropped. The vendored starlark collects garbage only
between a module's top-level statements (`stmt.rs` `possible_gc`). An extension's implementation is one function
call, so nothing is collected during it. Genuine's JVM collects as the extension runs. Collecting inside a call
would require every root to be known, including values on Rust stacks, iterators and the embedder's own values. That
is not a small change.

**Why closures cost so much.** A micro-benchmark runs one extension that creates 1 M objects in a loop (peak RSS,
heap):

| object | heap | peak RSS |
|---|---|---|
| none | 0 | 45–90 MB |
| `lambda t: t in r` (or the same as a nested `def`) | 527 MB | 606–622 MB |
| 2-entry dict literal | 63 MB | 137 MB |
| `struct(a = i, b = i)` | 63 MB | 129 MB |

Each `def`/`lambda` instance (`InstrDefImpl`) builds its own `ParametersSpec`. That means the function name as a
`String`, the boxed kinds, a `String` per parameter name and a name→index hash table. It is stored inline in the
280-byte `DefGen` (the spec alone is 120 bytes). In total that is ~550 bytes per closure, 8× a small dict. The
spec differs between instances only by default values, which are evaluated afresh for each instance.

**Change: one parameter list per function without default values, shared by its later instances.** When no
parameter of a `def`/`lambda` has a default value, every instance has the same parameter list:

- The first instance builds its own list, as before. `DefInfo::instantiated` (an `AtomicBool`) is set.
- The second instance builds the list once into the function's `DefInfo` (`shared_parameters`, a `OnceLock`, since
  frozen code is shared between threads). It uses the same builder calls, now one function `def_parameters_spec`
  used by both paths.
- Later instances refer to it: `DefGen::own_parameters` is `None`. The field is a `Box` otherwise, so the inline
  struct shrinks by 112 bytes. All readers go through `DefGen::parameters()`.

A function made once keeps one list, as main did. That includes top-level `def`s, which are most functions of a big
repository. A function made many times keeps one extra. A frozen `def` made from a later instance gets its own copy
when it is frozen, so frozen values and the pagable serialization stay self-contained. Functions with default values
build their list per instance as before.

Soundness:

- The list is a pure function of the compiled `def` (its name and parameters, `InstrDefData`). The values in it
  would be the defaults, and there are none.
- `DefInfo` lives on the frozen heap that compiled the function, and every instance holds `def_info`, so the shared
  list lives as long as any instance.
- Binding, error texts, `repr`, documentation and `PortableDef` read the same list as before.
- Nothing observable changes except memory and time.

The first version had every instance share the list, including the first. That left a top-level `def` with two
copies: the cell and its frozen copy, about 470 bytes more per `def` (review follow-up).

**Measured.** Fast (non-LTO) builds of main b4e380c1 and the branch, `build --nobuild --keep_going //...`,
alternating rounds. Every run uses a new workspace path (its worktree state removed: module extensions evaluated)
and the filled store:

| project | main (s; CPU s; peak MB) | branch (s; CPU s; peak MB) |
|---|---|---|
| rules_python-bzlmod, 4 rounds | 12.26 (11.44–13.04); 40.1; 2,561 | 11.89 (11.84–11.98); 43.6; 1,554 |
| OpenROAD, 4 rounds | 22.14 (21.81–23.87); 185.7; 3,726 (3,693–3,760) | 22.19 (21.61–22.27); 185.5; 3,717 (3,691–3,736) |
| rules_py, 4 rounds | 20.30 (19.96–21.51); 132.1; 3,758 (3,751–3,794) | 21.06 (19.10–22.74); 137.2; 3,774 (3,767–3,794) |
| protobuf `//...` (the regression check), 4 rounds | 16.57 (16.39–22.05); 81.2; 2,406 | 16.52 (16.44–20.16); 71.0; 2,401 |

After the review follow-up (main bbc60ed4 against the branch, 3 alternating rounds after a fill):

- rules_python-bzlmod: main 12.79 s (12.59–12.94), CPU 43.2 s, 2,561 MB; branch 11.13 s (10.98–11.89), CPU 37.9 s,
  1,554 MB;
- rules_py: main 20.36 s (18.15–20.81), CPU 140.4 s, 3,781 MB; branch 20.92 s (20.73–22.81), CPU 141.0 s, 3,772 MB.
  The first round after the fill runs 18.2 s on main and 22.8 s on the branch; without it the medians are 20.59 s
  and 20.83 s.

The rules_python-bzlmod identity check was repeated: main twice and the branch twice, all equal.

Two smaller measurements:

- the micro-benchmark: 1 M lambdas peak 622 → 235 MB, and the loop takes 0.45 → 0.14 s;
- rules_python-bzlmod's python extension: heap 2,815 → 1,791 MB, run 3.9 → 2.9 s.

The new peak is still that extension: its dicts, strings and lists, and the remaining ~190 bytes of each closure.
After it, the process stays under ~1.0 GB. Genuine Bazel peaks at 1.2 GB with every repository fetched, 1.8–1.9 GB
cold. OpenROAD, rules_py and protobuf define few closures in loops and are unchanged (protobuf exits 1 in both:
its analysis errors under `--keep_going`, as in the corpus).

**Identity.** Each run at one fixed workspace path, with that path's worktree state removed (so every run evaluates
the module extensions), compares stdout, the action dump, the rest of stderr and the recorded observations (stat
keys normalized):

- rules_python-bzlmod: main twice and the branch twice agree (282,643 dump lines, 81,421 observations);
- rules_py `//...`: 3,309,792 dump lines, 78,094 observations;
- OpenROAD `//...` (no dump): 243,738 observations;
- OpenROAD `//:openroad`: 17,564,595 dump lines;
- protobuf: 2,775,419 dump lines, 35,871 observations.

The first run of a project at that path, whichever binary runs it, observes more (rules_python-bzlmod +3,463;
OpenROAD +57). Its prints also differ: protobuf's rules_jvm_external DEBUG lines are printed only when that
repository is fetched for the path. So the comparisons start from the second run. `tests/starlark_closures.rs`:

- binding errors are Bazel's texts (main's) for a closure's first instance (its own list), a later instance (the
  shared one) and a frozen one (a copy);
- a top-level `def` holds its own list and leaves the shared cell empty;
- four threads race the first instances;
- a later closure takes less than 260 bytes of heap (main 304, branch 192) and under 64 bytes of small allocations
  besides (branch 8; its own list was ~250);
- a top-level `def` without default values holds the same small allocations as one with a default (one list each;
  with two lists it held 474 bytes more).

The vendored crate's own lib tests, run in isolation as before, give 975 passed on main and on the branch. The same
`test_tabs_fail` fails on both (bazel-rs's lexer accepts tabs).

**Not changed:**

- The 80-byte `StmtCompiledCell` that only frozen `def`s use, inline in every instance. Boxing it would save
  another 72 bytes per closure.
- Dicts: 9.9 M here, mostly the empty `**kwargs` of each bound-method call and the parser's two-key contexts.
- Collecting garbage inside a call.

OpenROAD's end-of-phase-1 peak (3.8 GB, genuine 2.9) has no such transient. Heap profiles at the `PERF` marks show
jemalloc's allocated bytes at 1.74–1.95 GB through the deferred walk's first nine tenths and 3.33 GB at its last
tenth. Of the +1.39 GB, 77% is under `parallel::run_compute`:

- analysis 0.43 GB;
- action lowering 0.45 GB;
- input groups 0.15 GB;
- action sources 0.14 GB;
- C++ compile actions 0.12 GB;
- `register_spawn` 0.10 GB.

These are the planned results of the walk's heaviest tenth, the same structures mem4 left (above).

### The default cap in a container (0.5.26)

The default cap is the smaller of 16 GB and 50% of the memory this process
can have: the machine's MemTotal, or the cgroup's memory limit when it is
smaller (cgroup v2 `memory.max` on the process's cgroup path and its
ancestors; cgroup v1 `memory.limit_in_bytes`), as a JVM's default heap
follows its container's limit. The announcement then says "at most 50% of
the container's memory limit". Before 0.5.26 the default read MemTotal only,
so in a container with a smaller limit each process could plan for more
memory than the container had. The commands of one workspace also run one
at a time since 0.5.26 (docs/COMMANDS.md, "The output base lock"), so an
editor's burst of queries no longer loads the workspace N times at once.
