# The parallel analysis evaluator

Status: **the default engine** (0.4.16, "Selecting the engine" below).
The evaluator plans every request (no fallback is left since
eval-profile);
`BAZEL_RS_ANALYSIS=walk` forces today's sequential phase-1 walk with the
P3/S1/S2 pipeline (docs/PARALLEL_ANALYSIS.md); `BAZEL_RS_EVAL_VERIFY=1`
plans with both and compares.

## Selecting the engine

`src/engine/eval/select.rs`, at the start of every planning
(`Engine::plan_build_with_checkpoint`; every analyzing command goes
through it):

| `BAZEL_RS_ANALYSIS` | Engine |
|---|---|
| unset, empty, `auto` (the default) | the evaluator (a fallback below would apply here) |
| `eval` | the evaluator (also where a future speed fallback would pick the walk: tests, measurements) |
| `walk` | the walk, always |
| anything else | an error naming the three values |

A test-suite binary built with `BAZEL_RS_DEFAULT_ANALYSIS=walk` (or
`eval`) has that as its default (the walk-forced and eval-forced suite
runs; tests that set `BAZEL_RS_ANALYSIS` themselves are unaffected).
`BAZEL_RS_ANALYSIS_REPORT=1` (hidden) prints one line per planning:
`bazel-rs: analysis engine: eval` or `walk (forced)`.

`BAZEL_RS_ANALYSIS_ORDER=genuine` (opt-in; default `exact`) relaxes the
console order and the first error to genuine Bazel's ("Genuine parity,
task C" below).

**Fallbacks**: none is left. The coverage fallbacks (`--keep_going`,
cquery and its root checkpoint, aquery/print_action, top-level aspects)
are gone since eval-coverage; the last, `--profile` (a speed fallback: the
evaluator kept every flush ordered there and was slower than the walk),
since eval-profile ("eval-profile: `--profile` on the evaluator" below).
`select::Selected` has `Eval` and `Forced`; a future fallback would be a
variant reported as `walk (fallback: <reason>)`; `tests/eval_default.rs`
checks the default and `eval` against the forced walk byte for byte.

A snapshot recording (`BAZEL_RS_SNAPSHOT` `on`/`verify` on a miss — the
default mode —, `record`) and the incremental tracker plan with the
evaluator since eval-record (0.4.16 had a `snapshot recording or
incremental tracking` fallback: the evaluator kept every flush ordered
there and was slower, 81.5 s / 10.5 GB against the walk's 63 s / 9.9 GB):
their flushes are deferred too, the tape's tracker ops applied in plan
order by the deferred walk ("eval-record" below).

Everything else plans with the evaluator: `cquery`, `aquery`,
`print_action`, `build`, `test`, `run`, `coverage` (with `--keep_going`/`-k`,
`--aspects`, the validation aspect; with `--nobuild`, `--check_up_to_date`, `--run_under`, test
sharding, `--platforms`, Starlark flags and transitions, several
configurations, the workspace status, BEP, remote/disk caches — execution
reads the plan, not the engine), `affected` (its `test --nobuild`
subprocesses; the in-place one records when the snapshot is on) and the
self-build (`scripts/self_build.py`), with the snapshot on (a miss
records and saves; a hit's partial plannings, `verify`'s shadow analysis)
or off. Commands without analysis are unaffected (`query`, `fetch`,
`info`, `mod`, `config`, `dump`, `clean`, `gc`).

**Internal errors** of an evaluator planning name the workaround: an error
returned from it that contains `internal error` and not yet
`BAZEL_RS_ANALYSIS=walk` gets ` (the parallel analysis evaluator, the
default engine; rerun with BAZEL_RS_ANALYSIS=walk to plan with the
sequential walk)` appended (`select::with_workaround`; a user error is the
walk's text, unchanged), and a panic while it plans (any thread:
`internal_error::EvaluatorScope`) prints `bazel-rs: the panic happened
while the parallel analysis evaluator (the default engine) planned; rerun
with BAZEL_RS_ANALYSIS=walk …` after the panic (`tests/internal_error.rs`).
Such an error is the one place where the engines differ visibly.

**Measured** (2026-11-10, ~/code `91867d4ddf` private clone, release
build of this branch, warm repositories, 48 threads, host load ~15):

| | walk (`BAZEL_RS_ANALYSIS=walk`) | default |
|---|---|---|
| `build --nobuild //src/...`, snapshot off: elapsed / max RSS | 44.5 / 43.9 s, 8.96 / 8.89 GB | 25.1 / 25.0 s (eval), 9.32 / 9.26 GB |
| the same, snapshot on, a miss (records and saves) | 63.1 s, 9.88 GB | 63.7 s, 9.91 GB (walk: fallback; eval forced: 81.5 s, 10.50 GB); since eval-record the evaluator: 43.5 s, 10.3 GB (below) |
| `affected --scope=full --base=HEAD^` | 219.9 s, 9.13 GB | 84.7 s, 9.53 GB |
| `cquery 'deps(//src/rust/...)'` | 28.5 s | 13.0 s (walk: fallback; the walk run was first) |

Identical: the action dump (`BAZEL_RS_DUMP_ACTIONS=1`, 6,620,633 lines)
and stdout of `build` and `test --nobuild //src/...`; the snapshot
recording (`BAZEL_RS_SNAPSHOT=record`, 521,010 observations; timings
aside) walk vs eval; `affected --base=HEAD^` (scoped and `--scope=full`, 7
of 2,021); `cquery 'deps(//src/rust/...)'` and `cquery //src/python/...
--output=jsonproto`; snapshot `on` (save) → `on` (hit) → `verify` clean. A
real `build //src/rust/graphlake/...` (1,864 actions) and `test
//src/rust/graphlake/...` (187 tests pass) on the evaluator, then the walk:
everything up to date / cached (the same action and test keys). The
self-build (`scripts/self_build.py check --no-test`, snapshot off) on the
evaluator: built and smoke-tested.

**No automatic retry with the walk**: when an evaluator planning fails,
the process has fetched repositories (and may have written the lockfile),
written console output (warnings, `print()`, fetch progress) and fed the
snapshot recording and the tracker; a second planning would print and
record twice and could see the repositories in another state. Not
provably side-effect free, so not done.

Goal: cold analysis of `~/code //src/...` (repositories fetched, analysis
snapshot off) below genuine Bazel (~10–11 s; bazel-rs today ~49–50 s). The
estimate is wall ≈ X + 6–8 s, X the pre-analysis span (everything before
`plan.start`); below 11 s needs X ≤ ~3 s and the linearizer's pass 2 ≤ 1.5 s.

This document adapts the design review of 2026-11-07 (the oracle session
behind /tmp/opencode/w/plans/evaluator-design.md); it replaces the
pipeline plan's S3–S6 (docs/PARALLEL_ANALYSIS.md).

## 1. Model

A restart-based, Skyframe-style evaluator. Every value analysis computes is
a **node**, named by a `NodeKey` and interned to a dense `NodeId` (u32).
A node's **body** is a synchronous function of the shared read view
(`&EvalShared`, `Sync`) and a context (`&mut dyn Cx`): it asks for the
values it needs with `cx.need(&[keys])`, which either returns them all (in
key order) or returns `Missing`; the body returns that at once (`?`), the
attempt is dropped, and the node is re-run from its start once what it
waits for is done. Batches follow the walk's dependency phases: select()
conditions; the target platform; toolchains; dependency edges; toolchain
implementations; native prerequisites; config_setting prerequisites;
aspect edges. If the CPU spent re-running exceeds 20%, a per-node
compute-state (kept across restarts) is added for the expensive bodies.

**Inline driver**: at one thread, `need` runs each missing node
immediately, depth first — exactly today's DFS. It is S1's correctness
baseline.

### Nodes (`src/engine/eval/key.rs`)

| Key | Value | Replaces |
|---|---|---|
| `Pkg(PackageId)` | loaded package | `packages`, `generated`, crate::prefetch |
| `Tgt(Label)` | target lookup (rule/output/source) | `rule_targets`, `source_targets`, `declared_inputs`, `source_dir_probes` |
| `Src(Label)` | source file's visibility | `analyzed_sources` |
| `Group(Label)` | resolved package group | `group_nodes` |
| `Ct1(CtKey)` | phase 1: configured node, rule, toolchain ctx, exec groups/configs, edge configs, delegation, **transcript** | `configured`, `toolchain_contexts`, `exec_group_contexts`, `exec_configurations`, `group_exec_configurations`, `edge_configs`, `deferred_duplicates`, `configured_rules`, `rule_delegations` (value side) |
| `CsMatch(CtKey)` | config_setting matching (may need CT2 of Starlark flags) | `plan_pending` flushes from phase 1 |
| `Platform(ConfiguredTargetKey)` | PlatformValue | `platforms`, `resolving_platforms` |
| `RegToolchains(ConfigId)` / `RegExecPlatforms(ConfigId)` / `ModuleExecPlatforms` | registrations | `registered_toolchains`, `registered_execution_platforms`, `module_execution_platforms`, the `computing_*` guards |
| `ExecCfg(ConfigId, Label)` | exec configuration | `exec_transitions` |
| `Transition(TransitionCacheKey)` | configurations + print() lines | `transition_cache` |
| `TransitionDetails(Vec<Label>)` | build-setting details | `transition_details` |
| `FlagScope(Label)` | target-scoped flag | `flag_scopes` |
| `AspectPred(Label, String)` | predicate + its prints | `aspect_predicates` |
| `AspectAttrAspects(ConfiguredTargetKey, String)` | function attr_aspects lists | `aspect_attr_aspects` |
| `AspectToolchains(ConfigId, String)` | aspect toolchain contexts | `aspect_toolchains`, `resolving_aspect_toolchains` |
| `Status` | workspace status (coordinator-only) | `workspace_status_once` |
| `Ct2(CtKey)` | prepare + compute + commit **as a delta** (natives too) | phase 2's commit, `ActionPlanning` per-key maps |
| `View(ConfiguredTargetKey)` | dependency view | `views` |
| `Aspect(AspectApplicationKey)` | aspect application | `aspect_providers`, `aspect_target_identities` |

### CtKey and its normalization

`CtKey = ConfiguredTargetKey + { platform_tree: bool, forced_exec:
Option<Label> }`: the two facts today's walk reads from **first-visit
state** instead of from the key.

- `platform_tree`: analyzed inside a platform's tree
  (`!resolving_platforms.is_empty()`): the empty configuration (no
  toolchain resolution, exec edges fail, `empty_configuration_rules`).
- `forced_exec`: a selected toolchain implementation forced to its
  parent's execution platform (`toolchain_implementations`, read by
  `toolchain_context_key`).

Normalization (`CtKey::normalized`, unit-tested): `platform_tree` is
dropped in the no-config configuration only — it is kept for every rule
of a platform's tree, because the context propagates to the rule's
dependencies (the earlier per-rule rule, "dropped for rules that neither
use toolchain resolution nor have exec edges", was unsound: a filegroup's
genrule dependency escaped the empty configuration; the bodies pass
`exec_edges: true` for every rule); `forced_exec` is dropped unless the
rule uses toolchain resolution outside a platform tree. A requester needs `Tgt`
first (it already does: `self.target(&dependency)` precedes `analyze`),
so it normalizes before needing `Ct1`.

**First-visit rule** (pass 1): when two variants of one
ConfiguredTargetKey are reached, the variant reached first in DFS order is
the configured node and plan entry; later reaches are memo hits of it. A
consumer whose CT1 read a non-canonical variant's *observable* fields
(the configured node's providers, `target_incompatibility`) is re-run
with the canonical one (pass 1 reports it; rare: only toolchain-resolving
targets reached both inside and outside a platform tree, or both as a
toolchain implementation and before any registration).

### Scheduling (worker A)

rayon-core pool, 16 MiB stacks, arena binding per thread. Node states
Fresh → Queued → Running → Waiting{missing} → Done; claims by CAS;
completion spawns ready waiters LIFO on the local deque; a boost heap
favours the linearizer's frontier (the lowest unmerged plan indices). No
lock is held across a body, a fetch or Starlark.

**As built (S1, worker A)** — `graph.rs`, `scheduler.rs`, `cycles.rs`:

- `Graph`: the interner plus one `Entry` per id in a segmented arena
  (lock-free by id): state (`Fresh`, `Queued`, `Running`, `Waiting`,
  `Done`, `Deferred`), `missing` (outstanding deps + 1 guard), `epoch`
  (bumped per park; a waiter registration carries it, stale ones are
  ignored), `attempts`, `wanted`, the value (`OnceLock<Arc<NodeValue>>`),
  the transcript of the successful attempt (`Entry::transcript`, the
  events it `emit`ted) and a short mutex over the waiter list and what
  the node waits for (`Wait`). `Tracked` mutexes count the locks a thread
  holds (debug builds); `graph::assert_no_locks(what)` checks it where a
  body or a fetch starts (bodies may call it before Starlark).
- `trait Bodies: Sync { type Attempt; begin(id, key) -> Attempt;
  run(&mut dyn Cx, key) -> Result<NodeValue, Missing>; finish(Attempt,
  NodeValue) -> NodeValue; abandon(Attempt); target_platform(ConfigId) ->
  NodeKey; stops_build(key, value) -> bool }`: `begin`/`finish`/`abandon`
  bracket every attempt on its thread — **the hook for the caller's
  Isolation and `observed_fs` frame** (a `Missing` attempt is abandoned,
  a done one finished; at one thread the frames nest like the walk's).
  `FnBodies { shared, body: NodeFn, target_platform }` adapts a `NodeFn`.
- `Evaluator::new(&bodies, EvalConfig { threads, keep_going,
  jitter_micros })`; `evaluate(&roots, &mut dyn RepoLane, &mut dyn
  CycleHandler) -> Outcome { complete, unresolved, deferred, first_error
  }`; `value(&key)`, `graph()`, `boost(&key, priority)`, `stats()`,
  `frontier_only()`. Several `evaluate` calls share the graph.
  `EvalConfig::for_build(loading_phase_threads, keep_going, cap_mb)`:
  threads = `worker_threads` = min(cores, `--loading_phase_threads`,
  cap / 64 MB), at least 1; jitter from `BAZEL_RS_EVAL_JITTER` (µs bound
  of a reproducible per-attempt sleep; a snapshot test hook).
- **Inline driver** (`threads == 1`, no pool): `need` runs each missing
  key in place, in key order (today's DFS); a key that is running (an
  ancestor, or the node itself) answers `BackEdge(key)` if no earlier key
  of the batch is missing; `Missing::Repo` is fetched at once through the
  lane and the node re-run; a body's own `Missing::Nodes` runs the fresh
  ones and re-runs. A node that cannot finish (an unconverted back edge)
  parks; `need` re-runs parked nodes it meets.
- **Pool driver**: `build_pool` (16 MiB stacks, `eval-N` threads bound to
  the caller's jemalloc arena). Each attempt: CAS `Queued → Running`;
  `need` answers from published values only (`BackEdge` for the node
  itself and for handler-answered pairs); a value is published and its
  waiters counted down — the first ready one continues on the same
  thread, the rest are pushed on the local deque (LIFO); `Missing` parks:
  `Nodes` (deduplicated; fresh ones claimed and spawned in chunks: ≥ 8
  per worker, ≤ 64 nodes each), `TargetPlatform(cfg)` (as `Nodes` of
  `Bodies::target_platform(cfg)`), `Repo(name)` (parked on the name; the
  coordinator's FIFO lane fetches each once and re-queues the demanders;
  a repository fetched *before* the attempt began is `Unresolvable`),
  `BackEdge` (parked for the handler). Coordinator-only keys run on the
  thread that called `evaluate`, which also runs the lane.
- **Quiescence** (no job outstanding, coordinator queues empty, roots not
  done): the coordinator builds a `WaitGraph` (parked nodes and their
  waits in need order, deferred nodes, answered pairs) and calls
  `CycleHandler::at_quiescence` → `Resolution::Answer(vec![(parent,
  child)])` (each parent re-runs; its `need` of the child answers
  `BackEdge`) or `Stop`. A pair is answered at most once; nothing new →
  stop, parked nodes in `Outcome::unresolved`. `cycles::DfsCycles` (the
  first back edge of a DFS from the roots over the wait graph) is the
  stand-in until pass 1 (C) provides the handler.
- **Frontier-only**: without `keep_going`, the first value
  `Bodies::stops_build` calls fatal (default: a failed CT1/CT2/Aspect)
  sets `Outcome::first_error` and switches it on: queued nodes not
  `wanted` become `Deferred` instead of running. `boost(key, p)` wants a
  node and (transitively) what it waits for, un-defers them, and pushes
  it on the boost heap that every job pops (lowest `p`) before its own
  nodes; a wanted node's dependencies inherit `wanted` when it parks,
  when it helps them (`help_first`: a fresh dependency it runs in place)
  and when it hints them — otherwise its attempt set each fresh
  dependency aside and restarted once per dependency it needs one after
  another (a filegroup's sources: ~/code's fail-fast exit after a package
  error took 300-1200 s instead of ~15 s; `tests/eval_fail_fast.rs`, the
  hidden hook `BAZEL_RS_EVAL_TEST_MAX_ATTEMPTS=<n>` reports a node's `n`th
  pool attempt).
  The inline driver ignores the mode (it is the DFS itself).
- **Panics** in a body propagate out of `evaluate` (no hang: the job's
  outstanding count is released by a drop guard).

Measured (release without LTO, this host, `cargo test --release --lib
eval_scheduler_bench -- --ignored --nocapture`; trivial bodies, keys
pre-interned):

| Graph | 1 thread (inline) | 2 | 8 | 32 |
|---|---|---|---|---|
| tree 64×64×50 (208,961 nodes) | 0.85 µs/node | 0.83 | 0.42 wall (3.4 CPU) | 0.23 wall (7.3 CPU) |
| one node needing 200,000 | 0.69 µs/node | 1.51 | 1.36 | 1.22 |

Chain latency (dependency completed → dependent's attempt running), a
5,000 chain: median 0.35–0.39 µs, p99 0.74–0.90 µs, max 3–8 µs at 2/8/32
threads; with two dependencies where the last completes on another
worker: median 0.59 µs, p99 2.7 µs (target ≤ 50 µs).

CT2(K) runs when CT1(K), the CT2 of its edges, toolchain implementations
and aspects are done **and** pass 1 has assigned K's plan index. Memory:
unmerged CT2 deltas capped at 16,384; CT2 far beyond the merge frontier
is not started.

### Cycles and errors

Reentrancy guards (`resolving_platforms`, `computing_toolchains`,
`computing_execution_platforms`, the CT1 `active` stack) become
`Missing::BackEdge`. At quiescence with parked nodes, pass 1's DFS replay
finds the back edge in walk order and reports today's text
(`cycle_error`, `toolchain_cycle`, `execution_platform_cycle`).

Errors are values (`Result` inside `NodeValue`). Without `--keep_going`
the first error (in linearized order) switches the evaluator to
frontier-only mode (only nodes the linearizer still needs to reach the
error's position); with it, errors are memoized and their transcripts
replayed on revisit.

### Repositories

Workers never fetch: a body that needs an unfetched repository gets the
sentinel and returns `Missing::Repo(name)`; the coordinator's single
FIFO repository lane fetches (repository speculation as today) and the
node is re-run. Fetch stderr is emitted at the first demander's
linearized position. A repository whose recorded-input keys would depend
on the order of demands is an internal error naming
`BAZEL_RS_ANALYSIS=walk`.

On a cold run the pool runs ahead of the sequential pass on speculations
it waits for (section "cold-eval" at the end): extensions evaluated ahead,
repositories executed ahead, the lane's blockers held until their
speculation settled.

### Determinism: pass 1 and pass 2 (worker C)

Bodies record what the walk's order decides as transcript **events**
(`transcript.rs`): `Reach`, `Access`, `Source`, `PkgCommit`, `MemoUse`,
`Warn`, `Print`, `CqueryEdge`, `ScopeEnter`/`ScopeExit`, `Flush`,
`Continue(CsMatch)`, `ToolchainImpl`, `Error`, `PlanPush`.

- **Pass 1** replays the CT1 transcripts depth first from the requested
  targets (the walk's DFS): plan indices, `rule_delegations`,
  `empty_configuration_rules`, the `toolchain_implementations` conflict
  check and first-visit `forced_exec`, keep-going edges, the cquery
  capture, and the **tape** (`Tape`: `Effect`, `Plan`, `Flush`).
- **Pass 2** streams the tape: emits phase-1 effects at their positions;
  at each `Flush` and at the end merges the CT2 deltas of
  `plan[flushed..len]` with `merge_ops` (the merge `Engine::merge_delta`
  uses, S0); then top-level aspects and the planning tail.

Producers are written only by pass 2 (`ReOwned` set and outcome rebuild
for shared paths); console output goes through `DeferredConsole`s emitted
at linearized positions; the workspace status through a `NeedsStatus`
op; the deferred target platform through today's `platform_pending`
logic; `observed_fs` per-attempt frames are committed at merge; captured
sets are replayed on memo hits (mandatory); the incremental tracker is
owned by the linearizer.

### Data (`shared.rs`, `value.rs`)

`EvalShared` (immutable for bodies): `repositories`, the request options
(`EvalOptions`), `configurations` (concurrent intern; ids are content
digests), `aspects` (AspectRegistry), `loaded_functions`, the client
environment, and the shared single-flight caches (`input_groups`,
`input_memos`, `ConcurrentArtifactIndex` — stamps become a debug check —,
target identities; the `.bzl` cache lives in the repository set).
Everything else is a node value, a transcript event, linearizer-only, or
removed (§5).

## 2. Ownership (S1 starts in parallel)

| Worker | Owns | S1 deliverable |
|---|---|---|
| **A** evaluator core | `eval/key.rs`, `eval/cx.rs`; new `eval/graph.rs`, `eval/scheduler.rs`, `eval/cycles.rs` | graph storage, node states, inline driver + pool scheduler implementing `Cx`, BackEdge/cycle plumbing, unit tests (toy node functions over `cx::tests::MapCx`-style fixtures) |
| **B** node functions | `eval/value.rs`, `eval/shared.rs`; new `eval/bodies/*.rs`; the phase-1 region of `src/engine.rs` (`analyze_key_body` … `inputs`, ~4600–10650) | CT1 + memo bodies off `&mut self` (writes per §5), `EvalShared` built from the Engine, run by A's inline driver |
| **C** linearizer / determinism | `eval/transcript.rs`, `eval/replay_bench.rs`, `eval/verify.rs`; new `eval/pass1.rs` (S3: `eval/pass2.rs`); `delta::merge_ops` | pass 1 over transcripts; the old walk driven by the tape; `BAZEL_RS_EVAL_VERIFY` |

Changing a frozen interface (a `NodeKey` variant, a `Missing` variant, an
`Event`, a field of `Ct1Value`/`Ct2Value`/`EvalShared`) is a reviewed
change announced to the other two workers; adding a helper is not.

## 3. Interfaces (frozen in S0)

- `key.rs`: `NodeKey` (21 variants above), `CtKey { key, platform_tree,
  forced_exec }` + `CtKey::plain`/`normalized(Observes)`, `NodeId(u32)`,
  `Interner` (64 mutex shards key→id, segmented append-only arena
  id→key with lock-free reads; `intern`, `get`, `key`, `len`).
- `cx.rs`: `trait Cx { need(&[NodeKey]) -> Result<Vals, Missing>;
  need_one; emit(Event); current() }`; `Missing::{Nodes(Vec<NodeId>),
  Repo(String), TargetPlatform(ConfigId), BackEdge(NodeId)}`; `Vals`;
  `type NodeFn = fn(&EvalShared, &mut dyn Cx, &NodeKey) ->
  Result<NodeValue, Missing>`; `cx::tests::MapCx` (test context).
- `value.rs`: `NodeValue` (one variant per key kind, wrapping today's
  types; errors are values), `Ct1Value { outcome: Result<Ct1Ok, String>,
  transcript }`, `Ct1Ok` (one field per §5 "node value" write),
  `Ct2Value { reads: Ct2Reads, delta: Mutex<Option<TargetDelta>>, error }`,
  `TransitionValue`, `AspectValue`. Compile-time `Send + Sync` checks.
- `shared.rs`: `EvalShared`, `EvalOptions` (compile-time `Sync` check).
- `transcript.rs`: `Event`, `Transcript`, `TapeOp`, `Tape`.
- `mod.rs`: `AnalysisMode::{Walk, Eval}` from `BAZEL_RS_ANALYSIS`;
  `check_mode()` at the start of planning; `verify.rs`: the
  `BAZEL_RS_EVAL_VERIFY=1` entry point and the `Compared` stages.
- `delta.rs`: `merge_ops`/`merge_op`/`MergeSink` (the linearizer's
  merge; `Engine::merge_delta` calls it), `DeltaOp::kind`,
  `DeltaOp::replay_copy`.

### Interface changes

- 2026-11-07 (A, S1): none to the frozen interfaces. Added beside them:
  `graph.rs`, `scheduler.rs` (`Bodies`, `FnBodies`, `RepoLane`,
  `Evaluator`, `EvalConfig`, `Outcome`), `cycles.rs` (`CycleHandler`,
  `WaitGraph`, `Resolution`, `DfsCycles`); `key::slot_of` is
  `pub(super)` (the graph shares the interner's arena layout). Semantics
  made precise: `Cx::need` takes the keys in order and answers
  `BackEdge(k)` only when no earlier key of the batch is missing
  (`MapCx` answers it first); the events a body `emit`s are kept with the
  successful attempt (`Entry::transcript`), not put into the value.
- 2026-11-07 (B, S1): `Cx::id_of(&self, &NodeKey) -> NodeId` (the id an
  event names a node by: `Reach`, `MemoUse`; `InlineCx`/`PoolCx`/`MapCx`
  intern through the graph). `Ct1Value::transcript` keeps a copy of the
  attempt's events (the same as `Entry::transcript`).
  `CtKey::normalized`'s per-rule `platform_tree` rule is unsound: the
  context propagates to the rule's dependencies (a filegroup inside a
  platform's tree would let its genrule escape the empty configuration);
  B's bodies keep `platform_tree` for every rule of a tree (they pass
  `Observes { exec_edges: true, .. }`; `forced_exec` is normalized as
  documented). The `ExecCfg` value marks an interning failure with
  `nodes::phase1::EXEC_INTERN_ERROR` (the consumer locates it at its
  rule).
- 2026-11-14 (snapshot-miss-speed): `frozen::NativeMerge` and
  `NativePublished` carry the worker's `observations` and tracker
  `accesses`; `observed_fs::{redone, Observations::order_dependent}`;
  `observed_fs::Captured::events` is a `Mutex` (emptied once recorded).
  While recording: 6 frozen workers (the deferred walk 12), the tail
  frozen, the sweep on
  ("snapshot-miss-speed" below).
- 2026-11-14 (eval-profile): `select::Fallback` and `Selected::Fallback`
  are gone (`select_engine` keeps its signature). `--profile` no longer
  changes the evaluator's scheduling: `lin.defer`, the speculative flag
  phase 2s (`speculate::run`) and `fast_natives` ignore it. The
  `configured target` span is the planning loops' (`profile::TargetSpan`
  per plan entry in `plan_targets_timed`, `plan_targets_pipelined` and the
  buffered walk's loop; `span.skip()` on a `--keep_going` skip) — not
  `plan_one_target_body`/`commit_turn`'s any more (their `profiled`
  parameter is gone); `speculate::isolated` runs under
  `profile::without_targets`. `package::LoadUnit::profiled` (a
  `profile::PendingSpan`) is committed by `settle_load_unit` /
  `package::evaluate_in`; a new path that consumes a `LoadUnit` must
  commit or drop it. The driver records `evaluator phase 1 and pass 1`
  and `evaluator deferred walks` spans.
- 2026-11-10 (eval-phase1, step 1): `repository::EvalAdoption::start_limited(&[group keys])`
  (adoption restricted to those groups; thread-local `EVAL_ALLOWED`);
  `nodes::loading::PkgValue::adopted_groups` (the groups the pool load
  that produced the value used speculatively; empty for a sequential
  load); `target_body`'s source-file part is `source_lookup`.

**Phase-1 bodies as built (S1, worker B)** — `eval/nodes/`:

- `phase1.rs`: the walk's phase-1 region (`analyze_key_body` …
  `check_target_compatibility`, the memo functions' bodies, aspects'
  phase 1), moved off `&mut Engine` into `trait Phase1: Host` (default
  methods, blanket impl). `host.rs`: `trait Host`, the primitives a body
  reads and writes (shared reads, loading, dependency edges, the analyzed
  key's results, order-observable effects, memo nodes).
- `walk.rs`: `Walk { engine, active, configured, plan }` implements
  `Host` with today's code (`BAZEL_RS_ANALYSIS=walk` is unchanged; the
  engine's `analyze`, `target_platform`, `platform_info`, … wrap it).
- `eval_host.rs`: `EvalHost` implements `Host` for one attempt: reads go
  to `EvalShared` or needed nodes; writes become the `Ct1Ok` fields or
  events (`Reach`, `PlanPush`, `MemoUse` of Platform / RegToolchains /
  RegExecPlatforms / ExecCfg / FlagScope / TransitionDetails, `Warn`,
  `Print`, `CqueryEdge`, `Flush`, `ToolchainImpl`, `Error`; `Access` /
  `Source` only while incremental tracking is on; `ScopeEnter`/`Exit`
  not yet: S4). `body()` serves `Tgt`, `Group` (S1: the engine, see
  below), `Src`, `Ct1`, `Platform`, `RegToolchains`, `RegExecPlatforms`,
  `ExecCfg`, `FlagScope`, `TransitionDetails`, `CsMatch` (S1: the
  config_setting's CT1 matching).
- `bodies.rs`: `Phase1Bodies` implements A's `Bodies`; `begin`/`finish`/
  `abandon` keep the stack of attempts (the walk's active chain: cycle
  texts, the 256 depth limit, "registered toolchains in progress") and the
  done CT1 values a body reads without a need (`configured` lookups).
  `trait Phase1Cx<'e>: Cx { coord() }`: the S1 coordinator (`Coord`):
  the engine's loading services (package loading, target lookups, package
  groups, source visibility, package args, aspect definitions,
  registration patterns, module execution platforms — `Pkg`/`Tgt`/`Group`
  bodies over `EvalShared` in S2) and the first-visit state pass 1
  decides from S2 on (`FirstVisit`: the first `CtKey` variant per
  ConfiguredTargetKey, toolchain-implementation claims and `forced_exec`,
  cycle reports, aspect memos, the transition cache).
- `verify_phase1.rs`: `BAZEL_RS_EVAL_VERIFY_PHASE1=1` (log of successes:
  `BAZEL_RS_EVAL_VERIFY_PHASE1_LOG=<file>`): after the walk's phase 1
  (or its failure), the requests are evaluated by A's evaluator (one
  thread, a 1 GiB stack) and compared with the walk: plan order (a DFS
  replay of the transcripts), configured nodes, delegations, configured
  rules, toolchain/exec-group contexts, exec/group/edge configurations,
  deferred duplicates, empty-configuration rules, toolchain claims, the
  error text. Not compared (S2+): plan entries phase 2 analyzes (a
  deferred target platform); errors after a `Flush` (Starlark
  flag_values keys: the walk plans their CT2 there; `planned_feature_flag`
  reads the walk's planning in S1); which registered target a toolchain /
  execution-platform cycle report names (the graph memoizes the first
  failure, the walk re-analyzes it per registration: pass 1's, §7);
  cquery captures, `--keep_going`, top-level `--aspects` (skipped, S4).
  Measured: the test suites (2,952 verified builds), ~/code //src/...
  (`build` and `test --nobuild`: 133,173 configured targets, 133,156
  plan entries, 444,236 nodes, identical; the inline evaluation 13 s
  after the walk loaded every package).

- 2026-11-07 (C, S1; announced to A and B):
  - `Event::Done` (new): the body's configured node is complete (the
    walk's `configured.insert`); later reaches are memo hits, reaches after
    it are no longer below the key in the active chain. B emits it where
    the walk inserts the node (main path, delegation, incompatible target).
  - `Event::PlanPush` carries no key (always the body's own CtKey);
    `Event::CqueryEdge(Box<CqueryEdge>)` and
    `Event::ToolchainImpl(Box<ToolchainImpl>)` box their payloads: `Event`
    is 80 bytes instead of 248 (~/code: 5.9 M events in phase 1).
  - `Event::ScopeEnter` also names the tracker's pattern and suite scopes
    (`"\0pattern"`, `"\0suite"`, incremental::PATTERN_SCOPE/SUITE_SCOPE).
  - `Event::Reach` contract: emitted at the walk's `track_key` point; what
    the walk does before it (the reached label's lookup, a package
    group's resolution) belongs to the reacher.
  - `TapeOp` (C-owned) extended (`Segment`, `Reach`, `Fail`, `Leave`,
    `Plan { key, position }`); `pass1::TapeSink` streams it.
  - Pass 1 reads per CT1 visit `empty_configuration` (also for a failed
    body: the walk inserts it before most errors) and `incompatible`
    (`pass1::Ct1Record`), besides the value's `delegate`.
- 2026-11-08 (C, S1 integration):
  - `Event::Console(u32)` (new): a console write a coordinator service made
    while the evaluator ran, by index into the evaluation's captured
    writes; written once at its linearized position.
  - `Event::PkgCommit(PackageId, bool)`: the commit's BUILD-printed flag
    (the incremental tracker's package record).
  - B's `EvalHost` adapted: `Done` at `publish_node` of its own key,
    `PlanPush` without key, boxed payloads, `MemoUse` of `Src` and `Group`,
    no `Access` for the CT1 body's own lookup, phase-1 prefetch fed as the
    walk does, the first-visit memos written through to the engine, the
    registration cycle reports reworded for the current chain;
    `Coord` keeps the running attempts' events and the finished
    transcripts (`linearize::driver::Store`), and drains the engine's
    services into them; with the linearizer the coordinator's store is the
    transcript of record (`Entry::transcript`/`Ct1Value.transcript` stay
    empty).
  - Pass 1 is resumable (`Pass1::resume`, `Transcripts::segment`,
    records with a `complete` flag); a body's transcript is replayed again
    on each revisit of a failed key (no per-visit records).
- 2026-11-08 (C, S2 part 2: the first-visit decisions out of the bodies;
  announced to eval-s2-load and the extensions worker):
  - `Event::Info(String)` (new): a `--toolchain_resolution_debug` INFO
    event, captured instead of printed while the evaluator runs
    (`toolchains::capture_debug_events`, drained with
    `linearize::capture::take`); the tape application prints it at its
    linearized position, deduplicated process-wide as before.
  - `Event::MemoBegin(u64)` / `Event::MemoEnd(Option<u64>)` (new): a
    first-visit memo's computation (the four aspect memos), by a digest of
    its key; the end carries the value's digest (`None`: it failed, not
    memoized).
  - `ToolchainImpl.location` (new): where the walk reports a conflict.
  - `TransitionValue` is now produced: `NodeKey::Transition(key)` has a body;
    its input (`nodes::host::TransitionInput`: definition, kind, target,
    configuration, attributes) is registered by the first requester in
    `EvalShared::transitions` (new field, a mutex'd map by cache key).
  - `NodeKey::Ct2(ct)` has an S2 body: the providers a flush planned (a
    config_setting's Starlark flag_values key, `planned_feature_flag`).
  - `Host` (B's trait) gains `transition_node`, `open_cycle_report`,
    `memo_failed` (defaults: the walk's behaviour), and
    `claim_toolchain_implementation` takes the consumer's location; `phase1`
    splits `compute_transition`, `compute_aspect_toolchains`,
    `compute_aspect_attribute_configurations` out of their memoizing
    callers; `phase1::REGISTRATION_IN_PROGRESS` is the answer to a back edge
    to `RegToolchains`/`RegExecPlatforms` (the body words the report).
  - `FirstVisit` is gone; `Coord` keeps `ct1_done` (the first variant done
    of each key: reads of a key a body did not reach) and `ct1_values`
    (every variant, by CtKey); `edge_ct_key(no_config, rule, key,
    platform_tree, forced_exec)` takes the context only.
  - **What the pool driver must provide** (eval-s2-load): (1) a parked
    attempt's events up to its `Missing` stay visible to pass 1 as a
    partial transcript until the re-run replaces them (identical prefix;
    pass 1 never consumed beyond it) — a config_setting's `Flush` and its
    `Ct2` need are in one attempt; (2) `Coord::active_ct1` (the inline
    driver's chain, used for the inline cycle and depth checks) must be
    empty on pool threads: cycles then come from `Pass1Cycles` as
    `Missing::BackEdge`, the depth limit from pass 1; (3) the `Ct2` S2 body
    and the published memo values run on the coordinator (they hold the
    engine); (4) call `Coord::frontier()` and `Evaluator::boost` whenever
    pass 1 is blocked (the driver does it per segment today).
- 2026-11-08 (eval-s2-load, S2 part 1: loading nodes and the pool;
  announced to eval-s2-pass1; branch based on eval-s2-pass1):
  - `NodeValue::Pkg(Result<Arc<nodes::loading::PkgValue>, String>)` (was
    `Arc<Package>`): the package with its output-file and declared-input
    indexes. `EvalShared::loading` (new field, `nodes::loading::Loading`):
    the packages loaded before phase 1, the source-directory probes and
    the package-group budget (moved in from the engine and back), the
    resolved groups, the lane's units, the aspect definitions' prints;
    `EvalShared::aspects` is the engine's registry (moved in and back).
  - `Event::LoadPrints(Arc<[LoadPrintEvent]>)` (new): a load's buffered
    print events, written by the tape where the walk's
    `Engine::emit_load_prints` writes them (a module's lines once). A Pkg
    node's transcript is its commit: `LoadPrints`/`PkgCommit` in the
    engine's order; the tape's `PkgCommit` commits the package into the
    engine (`packages`, `generated`, loaded functions, progress) unless
    the engine loaded it itself meanwhile (a flush's phase 2). Every
    lookup `MemoUse`s its package's Pkg node (once per attempt; not for a
    package loaded before phase 1).
  - `Cx::hint(keys)` and `Cx::peek(key)` (new, default no-ops): schedule
    nodes a body needs soon / read a done value without depending on it.
    `EvalConfig::{help_first, stack}` (new), `Evaluator::set_inline`,
    `Evaluator::pooled`, `build_pool(threads, stack)`.
  - `Phase1Cx::flags()` (new; `nodes::bodies::Flags`): tracking and
    linearized, read without the coordinator's lock. The running attempts
    are per thread (`nodes::bodies::{with_running, push_running,
    active_ct1, in_progress}`, no longer `Coord::stack`); `active_ct1` is
    empty on a pool thread (requirement (2) above).
  - `Host::hint_edges(deps)` (new, default no-op): the edge loop's
    dependencies, hinted to the pool.
  - `Coord::{begin_attempt, finish_attempt, abandon_attempt}` take/return
    the `Running` attempt (the thread-local stack is the bodies').

- 2026-11-08 (eval-csmatch, the CsMatch split): `Phase1Cx::{scratch,
  ct1_done}` (new): the speculative phase 2s' scratch engine and the done
  CT1 values without the coordinator's lock; `Coord::ct1_done` is a
  sharded `Ct1Done`. `NodeKey::Ct2` is no longer coordinator-only (a
  pooled evaluation speculates it on the pool; the sequential pass runs
  it inline as before). `Evaluator::evaluate_values` (new): `evaluate`
  without the outcome's scan. `Pass1::take_flush_point` (new): where each
  `Flush` of the tape happens. `progress::analysis_counts` includes the
  configured-target count.

- 2026-11-08 (eval-s3, S3 pass 2; announced to eval-round1): `Loading::
  stable_sources` (new field, `nodes/loading.rs`): the `Tgt` body records
  the source files it resolved to a memoizable path, which the linearizer
  publishes into `Engine::source_targets` (as the walk's lookups memoize
  them) when flushes are deferred. `EvalHost::flush_pending`: in an
  evaluation that defers flushes the sequential pass's flush is a marker
  too (as on the pool), and a flag's `Ct2` there is speculated
  (`flag_ct2`), else every deferred flush runs first
  (`Coord::linearize_all`, new). `Coord::defers` (new). Engine fields
  `eval_pass2`, `eval_async_phase2`, `frozen_walk` (pass 2's ops, the
  build's phase 2 after phase 1, the frozen view of a walk);
  `engine::PlanReads` (new trait: what a prepare reads of the planned
  targets' results).

- 2026-11-08 (eval-round1; announced to eval-s3, which owns `linearize/`):
  - `bodies.rs` owns the attempt bookkeeping that lived in `driver.rs`:
    `Coord::{begin_attempt, missing_here, finish_attempt, abandon_attempt}`
    moved there (`finish_attempt` takes `FinishParts`, computed on the
    attempt's thread); pool attempts hand them to an `Inbox` (records
    sharded by node, applied whenever `Phase1Bodies::coord()` takes the
    lock) instead of taking the coordinator's lock. Anything that reads the
    store goes through `Phase1Bodies::coord()` (it does today).
  - `Phase1Cx::{defer, missing_here}` (new): a store update without the
    lock (`EvalHost::publish`, a Pkg node's roots, a lookup's source side);
    a body's `Missing` without the lock on the pool.
  - `driver::commit_roots` returns its console writes (an extension group's
    commit among the roots, below): the tape writes them at that position
    (S3: an effect at the node's position, like `Console`).
  - `linearize_with` keeps a rerun/adoption mismatch in
    `Store::rerun_mismatch` (sticky) and checks it again after applying the
    tape (a caller that ignored its result lost it).
  - `ROUNDS` (stats) carries each later round's start offset.

- 2026-11-09 (eval-t2, T2; no frozen interface changed; rebased on
  eval-round1, which does not touch these files): the artifact index's
  entries carry `provisional` (registered from a published phase-2 result,
  `ConcurrentArtifactIndex::publish_provisional`) and `superseded`;
  `ConcurrentArtifactIndex::register` takes whether the registration is a
  worker prepare's (`provisional`: it never canonicalizes); `get_entry`
  (the stamp of a provisional hit), `current`. `delta::ProvisionalRead`,
  `delta::check_reads`, `TargetDelta::reads`; `SingleFlight::{peek,
  remove}`; the memo values `ExpandedTree`/`SharedInputs` keep their fill's
  provisional reads. `engine::native_results` (new module): a native rule's
  own results as functions of a `prepare::Lookup` and `PlanReads`
  (`native_validation_in`, `inputs_in`, `native_plain_in`,
  `native_transitive_in`), called by `commit_native_target`/`prepare_target`
  and by the frozen walk's workers. `PlannedResults::publish_delta`,
  `Engine::{publish_ahead, dispatch_native, publish_native,
  check_published_native}` (`parallel/frozen.rs`).

- 2026-11-10 (eval-t3, round 3; no frozen interface changed): engine.rs's
  deferred-walk aspect planning (`plan_aspect_collection`,
  `plan_aspect_application`, `plan_aspect_attribute_dependencies`,
  `plan_aspect_dependency`) knows the dry walk of `parallel::aspects`
  (`PENDING`, `Analysis`); `source_target_with` beside `source_target_in`
  (unchanged; `eval/nodes/loading.rs` untouched); `KeyedParts::input_memo`;
  `analysis_runtime::OutputIndex` (a `Context` field).

- 2026-11-11 (task A, the sweep): `DeltaOp::Lowering` carries its
  Starlark action's id (`None`: a native lowering); a new
  `DeltaOp::Rewritten` (a rewritten delta's lowering in flight, placed
  through `PlannedNodes::enqueue_rewritten`); `Engine::commit_with_nodes`
  (each placed node passed to a hook). The sweep is on only with the T3
  merge buffer, i.e. only in frozen walks; a walk the driver keeps ordered
  (recording or tracking, task E) sees none of it. No change to the
  recording/driver side.
- 2026-11-11 (task B, aspect jobs): `Engine::plan_aspect_dependency`'s
  recursion is generic (`engine/aspect_plan.rs`: `AspectCx`, the
  coordinator's `CoordAspects`, `commit_application`);
  `Engine::split_attribute` and `analyzed_edge_configurations_in` take a
  `prepare::Lookup`; `SharedPrepare` gains `aspect_jobs` (attribute
  aspects planned over the frozen view instead of aborting) and
  `SharedRecord::aspects`; `Frozen::aspects` (`aspect_jobs::AspectTable`:
  the walk's applications and aspect-configured `Target` values,
  single-flight; phase 1's aspect tables the pass-2 ops publish, read at
  the job's position like `Frozen::platform_at`); `FrozenOutcome::aspects`;
  `SingleFlight::get` (waits for a fill in progress). Frozen walks only
  (no tracker): the recording/driver side is unchanged.
- 2026-11-11 (task B round 4; no frozen interface changed):
  `frozen::run_frozen` takes `resolve_sources` (the merge buffer's jobs:
  source lookups resolved on the worker, `FrozenOutcome::sources`, applied
  at the merge as `NativeMerge::sources` are); `merge_published_native`
  takes the rule (alias-like targets) and returns the commit's `Result`;
  `aspect_plan::BaseView` hashes its files by path; `SingleFlight` shards
  are FxHash maps. Frozen walks only: the recording/driver side is
  unchanged.

- 2026-11-11 (task E, eval-record; no frozen interface changed):
  `NodeValue::Tgt(result, observed)` (what the lookup observed, replayed
  at every use by `NodeValue::tgt()`); `observed_fs::Observations::
  {into_captured, of_captured}`, `Captured::is_recorded`,
  `observed_fs::wait_commits` (`commit_to_recorder` is applied by
  background threads; every reader of the recorder waits);
  `SourceDirProbe` is a struct (`found: DirProbe`, `recorded`: the probe's
  captured observations while recording); `incremental::TrackOp`,
  `TapeReplay::{compact, replay}` (the tape's tracker part, kept by plan
  position: `Linearizer::track`, `pass2::Pending::{track, replay}`,
  `Engine::eval_pass2_track` beside `eval_pass2_turn` at the three walk
  loops); `FrozenOutcome::accesses` (a worker's prepare's tracker
  accesses; the frozen fork carries an empty tracker as the tracking
  mark), `buffered_starlark` wraps its commit in the entry's planning
  frame (`buffered_commit`), `frozen_dependency_view` captures and replays
  its lookups for the tracker; fast native merges are off with the
  tracker; `sweep::enabled()` is false while the snapshot records;
  `Loading::source_observed`.
- 2026-11-12 (eval-coverage, cquery): `Event::Cquery(Box<CqueryOp>)`
  (new; `eval/cquery_ops.rs`): a cquery capture write other than an edge,
  with symbols for the capture's ids; `EvalShared::cquery_symbols` (new
  field); `Host` gains `cquery_rule`, `cquery_applications`,
  `cquery_request`, `cquery_aspect_targets`, `cquery_aspect_target`,
  `cquery_propagated` (defaults: the walk's capture) and
  `capture_cquery_aspect_toolchain_context` takes the aspect (`owner`);
  `pass2::Op::{CqueryEdge, Cquery, KeepGoingFailure}`;
  `Pass1::{segment_active, first_toolchains, take_keep_going}` (the
  reaches' keep-going edges and the requested labels' roots, since
  `TapeOp::Reach` carries neither key nor parent); `Host::flush_pending` takes
  the config_setting's Starlark flag keys, `Host::unpublish_node` (new).
- 2026-11-12 (task D, eval-task-d): `Frozen::memos` is an
  `Arc<BatchMemos>` (shared with the early boards; `thaw` applies them only
  when no early board holds them); `Board::new`; `Engine::early_ct2`
  (`parallel::EarlyCt2`, taken by `plan_targets_buffered`),
  `Engine::early_ct2_extend`, `Engine::freeze_early`,
  `Frozen::platform_resolved`, `Coord::early_ct2`;
  `ConcurrentArtifactIndex::first_provisional(limit)`;
  `PlannedResults::{seed, catch_up}` are `pub(super)`; a worker delta's
  `reads` hold each provisional read once.
- 2026-11-12 (eval-t3, the sweep while recording; no frozen interface
  changed): `delta::InputGroups` is a struct (derefs to its
  `SingleFlight<u64, ExpandedTree>`; `note_provisional`/`provisional_fill`:
  a worker's fill from provisional reads by the group's address, and
  `rewritten`: each such group's rewrite for the build);
  `SingleFlight::settle` (the coordinator replaces or keeps a memo value,
  waiting for a fill in progress); `sweep::rewrite` takes the build's
  `InputGroups`; `sweep::enabled()` while the snapshot records only with
  `BAZEL_RS_EVAL_SWEEP_RECORDING=1` (the frozen walk's 4 workers while
  recording stay); the T3 buffer keeps no analysis beside a sweep-merged
  delta while recording.
- 2026-11-12 (eval-speed; no frozen interface changed): `Coord::ct1_by_node`
  (the done CT1 values by node, beside `ct1_values`; pass 1's `View` reads
  it); `Evaluator::into_graph`; `engine::drop_elsewhere` is `pub(crate)`,
  `engine::purge_elsewhere` (the arena purge on the planning dropper thread,
  after what was handed to it); `SourceInputs::{own_where, listed_where}`
  replace `own`/`listed`.
- 2026-11-13 (task C, eval-t3: `BAZEL_RS_ANALYSIS_ORDER`; no frozen
  interface changed): `eval::{AnalysisOrder, order, genuine,
  order_is_default}`, `engine::analysis_order_is_default` (the snapshot's
  `test_hook` and the record mode's taint); `ui::write_block`;
  `FrozenOutcome::streamed`, `ComputeOutcome::streamed`,
  `Engine::{streamed_redo, abandon_analysis_workers,
  track_analysis_print}`; `AnalysisPool::abandon`; the buffer's
  `Board::{fail_fast, failed}`, `Claimed::Failed`,
  `Finished::confirmed_error`. eval-coverage: once `--keep_going` plans on
  the evaluator, the T3 walk keeps fail fast off there
  (`Board::fail_fast` reads `Engine::keep_going`); eval-speed: none.
- 2026-11-13 (eval-speed round 3): `TapeOp::Reach` is `{ node, enter }`
  (no key: the tracker's `TapeReplay::compact(op, reached)` and the tape
  dump read it by node; no parent: never read), `TapeOp::Plan` names its
  `node` (the driver reads the rule by node); `Ct1Ok::node` and the values
  of `ConfiguredNodes` are `Arc<ConfiguredNode>`; `Pass1::{index_by_node,
  plan_on_tape, planned, reserve, set_yield, stepping}` (the driver's pass:
  canonical nodes by node id, the plan on the tape only); `graph::Entry::rank`
  and `Evaluator::start` ranking its keys in order (`BAZEL_RS_EVAL_RANKED=0`
  off); `linearize::driver::PriorityWait` (`BAZEL_RS_EVAL_YIELD=0` off).
- 2026-11-13 (eval-speed round 4, task D's in-phase walks; no frozen
  interface changed): `Coord::in_phase_walk` (a `catch_up` from the
  sequential thread's `Bodies::idle`, after a step with nothing left;
  `BAZEL_RS_EVAL_INPHASE_WALK=1`, off); the buffer's `Board::fence` (an
  early board's entries before it are a walk's: their jobs no longer
  start), `EarlyCt2::hand_over` keeps the boards reaching past the walk
  (fenced, readied through the walk board's `next`), `EarlyCt2::finished_until`
  / `Engine::early_finished_until`; the job's `QUEUED -> RUNNING` exchange is
  `SeqCst` (paired with the fence). eval-coverage: `--keep_going` keeps
  in-phase walks off (`Coord::in_phase_walk` reads `Engine::keep_going`), as
  the tracker and a recording do.
- 2026-11-13 (eval-speed round 6; no frozen interface changed):
  `PrepareCx::spread_edges` and `AspectCx::{spreads, spread}` (default no-op;
  `aspect_plan::Spread`), `parallel::buffer::spread_aspect_walk`,
  `aspect_jobs::helper_walk` (takes the walk's `stopped`),
  `AspectTable::helper_sources`, `Board::spread`; `delta::SingleFlight`'s shards
  are `hashbrown::HashTable<(u64, K, Slot<V>)>` (same methods);
  `parallel::aspects::cheap` is `pub(super)`.
- 2026-11-13 (eval-keepgoing-speed; no frozen interface changed):
  `Engine::keep_going_buffered` (`--keep_going`'s pass-2 walks are frozen
  walks through the merge buffer; `Engine::frozen_prepares` accepts them
  beside `commits_ahead`; `BAZEL_RS_EVAL_KEEP_GOING_FROZEN=0` off);
  `frozen_workers(threads, lowering)` (a quarter more workers when the
  jobs lower their actions); the buffer's `Board::claim_skipped`,
  `Board::streams` (genuine order without `--keep_going`: the job's console
  written when it finishes — `run_job` no longer reads `eval::genuine`
  itself), `Board::{requires, withdrawn}`, `Engine::keep_going_withdraw`,
  `Engine::check_keep_going_reads`; `PlannedResults::{withdraw,
  withdraw_declared}`, `ConcurrentArtifactIndex::withdraw(stamp)`,
  `Declared::remove`, `SingleFlight::remove_where`,
  `keep_going::State::is_failed`, `AspectRecord::reads` and
  `AspectTable::helper_reads` (what a job's walks ahead read; both checked
  by `place_aspects` under `--keep_going`); `Host::keep_going_aspect_owner`
  (default no-op; the walk's), `keep_going::State::{aspect_owners,
  mark_aspect_edge}`, `Linearized::aspect_edges` and
  `Pass1::take_keep_going -> KeepGoingEdges` (an attribute aspect's own
  dependencies are its rule's keep-going edges); `Engine::merge_delta`
  drops a failing delta's ops under `--keep_going`; `PERF-PARALLEL buffer`
  `keep_going_{skipped,failed,withdrawn}`, `PERF-PARALLEL aspect_jobs`
  `keep_going_fallbacks`. eval-speed: the cursor's loop
  (`buffered_walk`) checks `keep_going_state.dependency_failed` before it
  classifies/claims an entry, and records a merge's error instead of
  returning it under `--keep_going`.
- 2026-11-14 (eval-speed round 7; no frozen interface changed):
  `source_links::LinkPolicy::others` is an `Arc<RootList>` (the roots in
  shared chunks: `iter`, `len`, `push`/`extend`; set semantics only) and
  `RepositorySet::link_others` keeps it incrementally (`LinkOthers`: the
  roots known by name and path, the failed ones retried, the visit
  count); `path_key::PathFilter` (a last-component prefilter of a path
  set); `engine::reachable_positions` (the tail prune's lookups on
  workers); `validate_output_directory_with` (a per-target
  `DirectoryMemo` of the source directories on the declared outputs'
  ways, off while the snapshot records); the eval interner's shards are
  `HashTable`s with the key's hash (256 shards); `Engine::source_targets`,
  `deferred_duplicates` and `configured_rules` are FxHash maps (the eval
  verify compares `configured_rules`' keys sorted); new `BAZEL_RS_TIMING`
  marks `plan.tail.toplevel.{requested,seen,runfiles}`,
  `plan.tail.pruned.reached`, `plan.tail.inputs.{flagged,candidates}`.
- 2026-11-14 (eval-speed round 8; no frozen interface changed):
  `Engine::toolchain_contexts`, `Ct1Ok::toolchain_context` and
  `Host::toolchain_context_of` hold `Arc<UnloadedToolchainContext>`;
  `analyzed_sources`, `emitted_bzl_prints`, `console_owners`,
  `LoadedFunctions`, the board's `index_of` and the aspect table's
  `positions` are FxHash maps (order-free); the analysis pool's
  `JobQueue` bounds the jobs running at once per walk
  (`Engine::walk_workers(WalkKind)`: `BAZEL_RS_T3_DEFERRED_WORKERS`, 24,
  `BAZEL_RS_T3_TAIL_WORKERS`, 14; the pool starts with the most);
  `ConcurrentArtifactIndex::register_visible` (a worker prepare's
  registration of a canonical, visible entry under the read lock) and
  `Frozen::visible_views` (`VisibleViews`: a view's artifacts found all
  canonical and visible are not registered again on later hits; checked
  in debug builds and under `BAZEL_RS_VERIFY_ARTIFACTS`); the thaw's
  `apply_memos` fills its three tables on scoped threads;
  `PlannedResults::catch_up` on scoped threads; the per-package label
  memos are keyed by package then text. Recording mode: the deferred and
  tail walks keep the recording cap (4).
- 2026-11-14 (eval-speed round 9; no frozen interface changed):
  `RegistrationLoader::found(&[Label])` (a default no-op; the expansion
  reports each toolchain pattern's labels as it finds them) and
  `EvalHost::hint_keys` (`hint_edges` without recording the hinted keys
  as waited for); `EvalHost::registration_hints` is set only by the
  RegToolchains body. Loading: `loading::bzl_helpers` (`Loader::helpers`,
  `BzlCache::helped`), allowed only on a pattern-loading worker's thread
  (`loading::allow_bzl_helpers`) in its no-demand, reuse-only,
  committed-unit mode.
- 2026-11-15 (index-parity; no frozen interface changed):
  `Linearizer::{tracker_paused, track_access}` (beside `direct`): while
  deferred tracker ops are queued, the driver's requested-target
  compatibility check collects its lookups (`Engine::track_collect_accesses`,
  `Tracker::collected`) and queues them as tape `Access` ops at the current
  position, outside every frame, in the walk's order.
- 2026-11-15 (eval-speed round 10; no frozen interface changed):
  `RepositorySet::{registration_packages, request_eval_local,
  request_eval_group}` (the RegToolchains body hints the registration
  packages as `Pkg` nodes; a pool load parked on a group or a local rule
  requests its speculation at once, `BAZEL_RS_EVAL_LANE_AHEAD`);
  `RootList::contains` (an index of the roots, built at the first lookup;
  `StoreTrees::anchor` takes a membership predicate);
  `label::displayed_source` (a per-package memo of `java_call_stack`'s
  paths); `.bzl` helpers stop at their unit's end (`Loader::stop`) and
  release abandoned labels (`BzlCache::unhelp`).
- 2026-11-15 (eval-speed round 12; no frozen interface changed): the
  linearizer's `Store` per-node tables (`keys`, `transcripts`, `memo_ok`,
  `carry`, `released`, `replayed`) and `Coord::ct1_by_node` are
  `eval::dense::{DenseMap, DenseSet}` (indexed by `NodeId`; same lookup
  API); pass 1's `visited` is a `Visited` table hashed once per first
  visit (`Frame::Body` carries the key's hash to its `Done`);
  `label::plain_relative_label` (the native converter's fast path for a
  plain relative target name, `BAZEL_RS_PLAIN_LABELS=0` off).
- 2026-11-16 (snapshot-miss2): `Event::Access` carries an
  `transcript::Accessed` — `Node(NodeId)` (the lookup's own `Tgt` node,
  emitted by the bodies and the requested lookups) or `Label(Box<Label>)`
  (the engine services' captured lookups, the compatibility check's);
  `TapeReplay::compact` takes a `key_of(NodeId)` resolver (the linearizer
  store's `key_of`: the graph's interner, shared with the store as
  `Store::interner` until the graph's drop, then `Store::keys`).
  `AspectCx::applying(key, context)` and `AspectCx::end_application(ok)`
  (the aspect jobs record their tracker marks). The planned incremental
  index is a `snapshot::incremental::PlannedIndex` (made, or pending on a
  thread; `take_planned_index` waits, the save's INDEX encoding waits
  through `take_planned`).

## 4. Stages and gates

| Stage | Work | Gate |
|---|---|---|
| S0 (done) | skeleton, measurements, classification | fmt, clippy, lib tests, ptest unchanged, release build |
| S1 (done) | A graph/scheduler/cx/cycles; B CT1 + memo bodies, inline driver; C transcript, pass 1, the tape applied (eval = bodies + pass 1) | threads=1 eval identical across all suites; EVAL_VERIFY clean on ~/code |
| S2 (1–2 wk) | parallel CT1; Pkg nodes replace prefetch.rs; CsMatch split; streaming pass 1 | identical at 1/2/8/32 threads + jitter; phase 1 ≤ 2 s; wall ≤ ~33 s |
| S3 (3–4 wk) | plan-index gating, delta cap, platform waits; native deltas; pass 2 | EVAL_VERIFY + per-node verify; linearizer ≤ 3 s; wall ≤ 15 s |
| S4 (~3 wk) | repo lane + cold tests; Aspect nodes, top-level aspects, deferred platform trees; keep_going, aquery/cquery, snapshots, affected digests | all suites in the thread matrix; ~/code identical; wall ≤ 11 s |
| S5 (1–2 wk) | delete Pipeline, the lowering queue, ui::HELD, plan_pending, … | after 2 weeks green CI and one release with `walk` available |

### S1, worker C: pass 1, the linearizer and the S1 integration

Code: `src/engine/eval/linearize/{pass1,driver,capture,cycles}.rs`,
`eval/verify.rs`, `incremental::TapeReplay`, the `Coord` store
(`nodes/bodies.rs`), `ui::{SharedWork, DeferredConsole::bypass}`.

**`BAZEL_RS_ANALYSIS=eval` (S1, as integrated)**: worker B's node bodies
on worker A's inline driver (one thread: `need` evaluates in place, the
walk's DFS) produce the transcripts; pass 1 linearizes them; the tape is
applied to the engine; phase 2 runs on pass 1's plan (`Engine::eval_phase1`,
`linearize::driver`). Requests the evaluator does not cover yet plan with
the walk (cquery/aquery captures, `--keep_going`, top-level aspects, the
cquery root checkpoint: S4).

- **Transcripts**: the coordinator keeps, per running attempt, what it
  emitted plus what the engine's coordinator services did in between
  (`Coord::drain` at every emit, begin and finish): the tracker scopes and
  the engine's own target lookups and package commits (`capture`), the
  warnings the engine pushed (`Warn`), and every console write — the
  evaluation runs inside a `DeferredConsole`; each held write becomes
  `Event::Console(i)`. A `Tgt` lookup's events belong to its user (the walk
  looks targets up inline); `Src` and `Group` are `MemoUse`d like the other
  memos. One copy: under the linearizer the store is the transcript of
  record (A's `Entry::transcript` and `Ct1Value.transcript` stay empty).
  An abandoned attempt keeps what happened anyway (console, warnings) for
  its rerun.
- **Pass 1 is resumable**: an explicit frame stack over transcripts that
  may still grow; `resume` runs as far as they go (`Progress::Blocked`)
  and continues there. It runs at each `Flush` (a config_setting with
  Starlark `flag_values`: `EvalHost::flush_pending` calls
  `Coord::linearize`) and at the end.
- **The tape's application** (`Coord::linearize`, S1's pass 2 without
  deltas): console writes and `print()` lines are written around the
  evaluation's `DeferredConsole` into the console it was started in
  (`DeferredConsole::bypass`), warnings join the engine's list, the
  incremental tracker replays the tape in its own scope context
  (`TapeReplay`), plan entries get their configured rule; at a `Flush` the
  done CT1 and memo values are published into the engine's maps (what
  phase 2 reads: `configured`, contexts, exec configurations, edge
  configurations, delegations, configured rules, empty-configuration rules,
  platforms, registrations, exec transitions, flag scopes, transition
  details, analyzed sources; the first-visit memos are written through as
  the bodies decide them) and the plan so far's phase 2 runs with the
  engine as the walk has it (configurations, tracker, direct console,
  capture paused). Plan entries that phase 2 makes itself (a deferred
  platform's tree) are external to pass 1 (complete, planned) and counted
  by the tracker replay.
- **First-visit decisions** (B's `FirstVisit`): in S1 they stay in the
  bodies, decided in the inline driver's order, which is the walk's DFS;
  pass 1 checks or recomputes what it can. S2 (parallel CT1) must move
  them:

| Decision | S1 | S2 (as built, part 2; see "S2, worker C" below) |
|---|---|---|
| CtKey variant of a key (`canonical`) | first edge in DFS order (`edge_ct_key`); pass 1 checks `platform_tree`/`forced_exec` and `same_observable` (divergences are internal errors) | the body's context only (inside a platform tree, its own claim); pass 1 decides the configured target (first reach in DFS order) and publishes it; a consumer of another variant is compared (`same_observable`: success and configured node; a divergence stays an internal error, no re-run) |
| toolchain implementation claims / `forced_exec` | `claims` at claim time, written through to `toolchain_implementations`; pass 1 recomputes them from `ToolchainImpl` (conflict error, forced check) | the body knows its own claims only; pass 1 decides the first claim in DFS order, publishes `toolchain_implementations`, and stops the build at a conflict with the walk's located error |
| toolchain / execution-platform cycle reports | the bodies; a memoized failure carrying a report from another registration's chain is reworded for the current chain (`EvalHost::reword_cycle_report`: the walk re-analyzes the failed target there) | built bottom-up (`linearize::chains`): created with no chain where detected (an in-progress check, or a back edge to the registration), each failing configured target adds itself, the registration renders it; dependency cycles likewise (rendered by the requested target's segment, with the test-trimmed root) |
| aspect memos (predicate + prints, attr aspects, toolchains, attribute configurations) | `FirstVisit`, written through | memo **scopes**, not nodes: every attempt computes them, `MemoBegin`/`MemoEnd` delimit the computation's events, pass 1 replays them at the first linearized use and skips later uses (the walk's hits; a different value digest is a divergence) |
| transition cache (+ prints) | `FirstVisit`, written through | `Transition` nodes (input registered in `EvalShared::transitions`); a failure is applied again by the requester (the walk does not memoize failures) |
| Starlark `flag_values` (CsMatch after a flush) | the flush runs phase 2 of pass 1's plan prefix inside the body | the flush still runs at the config_setting's `Flush` (its errors are the walk's there); the FeatureFlagInfo is read through a `Ct2(flag)` node computed by today's phase-2 path on the coordinator; the matching stays in the config_setting's CT1. **eval-csmatch** (below): on the pool the `Flush` is a marker the tape applies, the `Ct2(flag)` a speculative phase 2 off the sequential pass |
| `--toolchain_resolution_debug` events | printed from resolution, deduplicated process-wide | `Event::Info` through the transcript, printed and deduplicated at the linearized position |

- **Pass 1** (`pass1::Pass1`) replays transcripts depth first over the
  top-level segments (`SegmentKind`: `Setup` — the explicit
  `--platforms` resolution —, one `Root` per requested label, `RootsDone`,
  `TopLevelAspects` per label), each with an empty active chain. A Reach of
  a complete key (its body's `Done` passed) is a memo hit; otherwise the
  frame begins, the cycle check and the depth limit run, and the body
  replays with the key on the chain; `Done` pops the chain's top (as the
  walk's `active.pop()`), marks the key complete and records its
  delegation. A failed body (no `Done`) stays on the chain like the walk's
  `?` leaves it and is replayed again on a revisit (the walk re-runs it).
  A memo's transcript is replayed at its first use; a platform /
  registration memo's reaches each start a fresh chain. PkgCommit, Warn and
  Console are applied once (warnings reported before phase 1 count);
  ToolchainImpl keeps the first execution platform and reports the walk's
  conflict error. Output (`Linearized`): the plan, delegations, the
  empty-configuration rules, the reach edges (keep-going), toolchain
  implementations, warnings, pass-1 failures, each segment's final chain
  length, the first successful registered-toolchains configuration.
- **The tape** (`TapeOp`): `Segment`, `Reach{node, key, parent, enter}`,
  `Fail` (cycle/depth), `Leave`, `Effect(Event)`, `Plan{key, position}`,
  `Flush`; `pass1::TapeSink` streams it (`BAZEL_RS_EVAL_TAPE_DUMP=<file>`
  writes it).
- **Cycles**: `linearize::cycles::Pass1Cycles` is the walk-order
  `CycleHandler` for A's evaluator (used by the driver): the parked graph
  is replayed depth first from the roots in need order; a CT1 node is a
  back edge only when active in the current chain, the
  platform/registration memos open a fresh chain, any other node is a back
  edge when active anywhere. At one thread the bodies word the cycle errors
  themselves (the inline driver's chain is the walk's).
- **`BAZEL_RS_EVAL_VERIFY=1`** (`verify.rs`): `plan_build` forks the
  engine before planning (`Engine::fork_for_verify`: every pre-planning
  field cloned, the per-build state fresh, the same `Arc<RepositorySet>`),
  plans the walk on the fork with its console captured, then the evaluator
  on the engine, captured, and compares in `Compared` order: the planning
  outcome; for a successful analysis the phase-1 plan, configured nodes
  (Debug digests), toolchain/exec-group contexts and exec configurations,
  delegations, empty-configuration rules, toolchain implementations,
  configured rules (a failed walk keeps partial writes the build never
  reads); the planned actions (`request::format_action_graph`) and
  requested/result artifacts; warnings/errors and the console writes; the
  incremental index (the SNAPSHOT_INDEX_DUMP form; a difference names its
  section); the cquery capture. Process-wide state the walk leaves is
  restored first (progress counters, printed `--toolchain_resolution_debug`
  events). Writes of work shared through the repository set (repository
  rules, module extensions, first `.bzl` evaluations: `ui::SharedWork`,
  `Deferred::Shared`) happen in the walk only: when only they differ, the
  consoles agree, and the walk's console is written.
  `BAZEL_RS_EVAL_VERIFY_DUMP=<dir>` writes both consoles. B's
  `BAZEL_RS_EVAL_VERIFY_PHASE1` (the nodes after the walk's phase 1, in one
  engine) is kept for walk-mode runs.
- **Test-suite modes**: a binary built with `BAZEL_RS_DEFAULT_ANALYSIS=eval`
  (resp. `BAZEL_RS_DEFAULT_EVAL_VERIFY=1`) plans that way unless the
  environment says otherwise (the integration tests clear it).
- **Console audit**: `execute(quiet=False)`'s echo, the direct-dependency
  check's `ERROR` and a git fetch's cleanup error go through `ui::raw`
  (held/deferred like every console write; unit test). Under the
  evaluator's deferred console, held writes count as prints and private
  notes are swallowed before deferral (module extension re-probes).

### S2, worker C (part 2): pass 1 over out-of-order completions

Branch `eval-s2-pass1`. The bodies keep no first-visit state (`FirstVisit`
is gone) and write nothing order-dependent to the engine; what the walk's
order decides is pass 1's (the table above).

- **Streaming pass 1**: nodes finish in any order. A reach of a node that
  has not run, a memo use of an unrun memo, a plan entry of a body still
  running, and a memo hit of another variant whose value is not done wait
  (`Blocker`; nothing is consumed: the replay resumes at the same event);
  the delegation is recorded when the body's frame ends. `Pass1::blocked_on`
  / `Coord::frontier()` name the frontier for `Evaluator::boost` (lowest
  plan length first). A transcript pass 1 will not read again (a body past
  its `Done`, a memo other than a transition, a finished segment) is
  released and freed by the driver (`Store::release`). Random-order unit
  test: 60 random phase 1s × 4 completion orders with partial transcripts
  and released transcripts emptied give the sequential result
  (`any_completion_order_gives_the_sequential_result`).
- **Stops**: a toolchain implementation conflict and the depth limit are
  pass 1's (`Linearized::stop`, `Progress::Stopped`): the tape before them
  is applied and the build fails with the walk's text.
- **Publication** follows pass 1: the configured targets it decided
  (`take_canonical`, published once their value is done), its
  `toolchain_implementations`; the memo values (platforms, registrations,
  exec configurations, flag scopes, transition details, sources,
  transitions, aspect memos) from the store, first one wins (equal values
  per key).
- **Order-independent chain errors** (`linearize::chains`): a node's error
  text depends on its subtree only. Caveat: a memoized failure reached
  later from another chain keeps its subtree's text; in fail-fast mode the
  first error in DFS order is the build's, so this only differs from the
  walk where S1 already did (a target reached outside a registration after
  failing inside it).
- **Test hook** `BAZEL_RS_EVAL_RESTARTS=<seed>`: a node's first need of a
  key is answered `Missing` at random (one in four): attempts are abandoned
  and re-run as in the pool; the output must not change. It found two
  order dependences, fixed: (1) an abandoned attempt whose partial
  transcript pass 1 had replayed (a flush inside a child) lost those
  events — now its events up to the `Missing` stay as the rerun's prefix,
  which the rerun re-emits in place (`Coord::push_event`; the one-time
  effects of the engine's services there — a package's load output and
  commit, its warnings, a `Tgt` node's lookups and scopes — are not
  re-emitted; any other difference is an internal error); (2) the walk's
  `analyzed_sources` shortcut read completion-order state — a source
  file's lookup is now a memo scope (replayed at the first successful
  linearized use).
- **`Tgt` events** (for eval-s2-load): a `Tgt` node's captured effects go
  to the attempt that first needed it (S1: "the walk looks targets up
  inline"); with parallel completion they belong at the first linearized
  use — make them a memo (`MemoUse`, or the `Pkg` node's transcript).
- **Open** (not in this part; done in eval-csmatch below, with the
  matching kept in the config_setting's CT1): the CsMatch split proper (the matching as a
  node of its own needing the flags' CT2, so that a config_setting's CT1
  does not wait for phase 2) needs the pool's partial transcripts
  (interface changes above) and moves the flush's error wording from the
  config_setting to its consumers; parallel-order testing end to end
  (pre-evaluating roots out of order) is blocked on it (a flush inside a
  pre-evaluated body has no plan prefix yet).

**S2 part 2 results** (2026-11-08, ~/code `80d6724f3a` private clone,
release build without LTO, warm repositories, `BAZEL_RS_SNAPSHOT=off`, the
evaluator on the inline driver; host load 14–17):

| `build --nobuild //src/...` | walk | eval |
|---|---|---|
| wall | 43.9 / 48.0 s | 57.6 / 55.5 s |
| plan.start-relative phase 1 done | 35.8 / 39.6 s | 49.2 / 47.4 s |
| max RSS (process) | 8.87 / 8.89 GB | 9.30 / 9.32 GB (+4.8%; S1: +6.7%) |
| eval phase 1 (`BAZEL_RS_EVAL_STATS`) | | pass 1 2.1–2.2 s, tape application 0.17–0.19 s, publication 0.53–0.65 s, flushes' phase 2 21.8–23.1 s |

Byte-identical stderr with `BAZEL_RS_DUMP_ACTIONS=1` (6,485,168 lines)
walk vs eval, and vs eval under `BAZEL_RS_EVAL_RESTARTS=3` (2,037 s: the
hook re-runs bodies quadratically). `BAZEL_RS_EVAL_VERIFY=1` clean on
`build --nobuild //src/...`, `test --nobuild //src/...`,
`cquery 'deps(//src/rust/...)'`, `affected --base=HEAD^` (32 GB memory
limit: two engines). Test suite (ptest): walk 3679/3679, eval
(`BAZEL_RS_DEFAULT_ANALYSIS=eval`) 3679/3679, eval with
`BAZEL_RS_EVAL_RESTARTS=7` 3679/3679.
### S2, part 1 (eval-s2-load): loading nodes and the pool

Branch `eval-s2-load` (rebased on main `f397e89a`, eval-s2-pass1 merged).

- **Integration with pass 1's part 2**: the rerun prefix lives in the
  per-thread running attempts (`bodies::push_running`: a rerun re-emits its
  abandoned attempt's events in place, one-time effects excepted — now also
  `LoadPrints`; a difference is the internal error, `bodies::rerun_mismatch`).
  A parked attempt's events stay visible to pass 1 (`Store::carry`) until
  its rerun replaces them; an attempt the pool leaves to the sequential
  pass (a swallowed sentinel, a flush) keeps only its rerun prefix. So
  does a pool attempt that swallowed a sentinel and then stopped on a
  `Missing`: its events after the sentinel depended on it. For example, a
  cquery genrule takes its `$genrule_setup` edge only once `@bazel_tools`
  has a root. Before this, its rerun failed with "re-emits MemoUse"
  (`cquery --platforms=` a main-repository platform,
  tests/cquery_main_platform.rs).
  `active_ct1` is empty on pool threads. `Ct2` is coordinator-only
  (help-first leaves such nodes to the coordinator); memo values are
  published by the linearizer on the coordinator. Each pool round boosts
  pass 1's frontier (`Coord::frontier`). A `Tgt` node emits nothing of its
  own (its lookup's `Access` and its package's `MemoUse` are the user's),
  so its effects are the `Pkg` memo's.

- **Loading nodes** (`nodes/loading.rs`): `Pkg`, `Tgt`, `Src`, `Group`
  over `EvalShared` replace the engine's loading services (package
  loading, target lookups, package groups, source visibility, package
  args, implicit tests, registration pattern expansion, aspect
  definitions, module execution platforms); the engine's helpers became
  free functions over the repository set (`settle_load_unit`,
  `source_target_in`, `expand_registration_patterns_in`,
  `load_aspect_definition`, …) so the walk is unchanged. A Pkg node's
  transcript is its commit (`LoadPrints`, `PkgCommit` in the engine's
  order); every lookup `MemoUse`s its package (once per attempt, never for
  a package loaded before phase 1); the tape's `PkgCommit` commits the
  package into the engine, its `LoadPrints` are written with the walk's
  `.bzl` deduplication. A package group's include graph is resolved in its
  Group body (the walk's recursion). Phase-1 prefetch is the walk's only.
- **The pool** (threads = `--loading_phase_threads` bounded by the cores,
  > 1): `EvalConfig::help_first` — a `need` of a node nobody runs claims
  and runs it in place, depth first (a restart only when a dependency runs
  on another worker); `Cx::hint` (the edge loop's dependencies,
  `Host::hint_edges`) spreads the work; an attempt that parks waits for
  everything it hinted. 512 MiB worker stacks, arena binding (A's
  `build_pool`). Running attempts are per thread (help-first nesting);
  `active_ct1` is empty on a pool thread.
- **Two passes**: the pool evaluates what the requests need
  (`warm_up`: the lookups, then the configured roots); what only the
  sequential order can do parks on the `INLINE` marker (`Missing::Repo`,
  the lane does nothing for it): a flush (a config_setting with Starlark
  `flag_values`), a repository sentinel (the repository is fetched ahead
  by repository speculation), an order-dependent decision; cycles and
  back edges park too. Then the walk's order drives the inline driver over
  the same graph (`drive`), which runs what is parked and finds the rest
  done; after a requested target whose sequential pass did work, the pool
  runs again (`pool_round`: unresolvable nodes retried, waiters an inline
  completion woke scheduled).
- **Repositories**: the lane materializes a module repository's root a
  unit was blocked on (`lane_fetch`; what it writes and observes is the
  re-run unit's); extension preparation and direct repositories go to the
  sequential pass (their recorded-input keys depend on the order:
  `phase1_prefetch`'s recorded-input tests), with speculation started for
  the pool. Roots a pool unit obtained count from where the tape replays
  the node; the sequential pass of a pooled evaluation applies the tape
  before each attempt (the roots, commits and observations the walk would
  have by then).
- **Observations**: in a pooled evaluation every attempt observes in its
  own `observed_fs` frame (`Bodies::Attempt`), committed where the tape
  replays the node (entered, first used); an abandoned attempt's frame is
  dropped. The tape and its pass-2 walks are applied outside every frame
  (`observed_fs::outside_frames` in `Coord::linearize` and
  `Coord::with_engine`): the sequential pass applies the tape inside a
  running attempt when a nested need linearizes first (a config_setting
  whose `flag_values` key is a rule returning FeatureFlagInfo needs that
  key's phase 2 at once), and the walk's results stay whatever becomes of
  that attempt. Until 2026-11-24 the walk observed into the attempt's
  frame (a frozen walk's merges committed there too, tripping the
  frozen-everywhere suite's debug assertion in `buffer.rs`): an abandoned
  attempt dropped them while the loaded packages, materialized roots and
  memoized sources stayed — a recording (and so a saved snapshot) without
  them, in the default mode too. Test hook
  `BAZEL_RS_EVAL_TEST_ABANDON_WALKED=1` (the attempt a walk ran in is
  answered `Missing` at the need's return); test
  `eval_pass2::a_walk_inside_an_abandoned_attempt_is_in_the_recording`.
  Leaving the walk's events out of the attempt-captured sets (a `Tgt`
  value's set, `source_observed`, the store's package observations) is
  safe because those memos never outlive the window they are replayed
  into: they live in one evaluation's structures (`EvalShared`, the store,
  the linearizer), a process opens at most one window (`RECORDER` is a
  `OnceLock`), a capture exists only while recording, and a replay after
  the window closed reaches no recorder (and consumes nothing). The one
  other recorder, a private proof's (`record_private`, repository
  publication proofs on a fresh `RepositorySet`), copies the sets it
  replays instead of consuming them (before, its throwaway recorder marked
  a window's set recorded and freed its events, so the window's own commit
  of it recorded nothing); a set the window recorded already taints the
  proof (a conservative miss). Test
  `observed_fs::private_proofs_do_not_consume_the_windows_captured_sets`.
  `outside_frames`' invariant — no frame opened before the call is closed
  or dropped during it — is checked in debug builds.

Results (2026-11-08, ~/code `80d6724f3a`, LTO release binary, warm
repositories, `BAZEL_RS_SNAPSHOT=off`, `build --nobuild //src/...`, one run
each, the host loaded by other work; action dump, stdout and stderr
identical in all four):

| | walk, default threads | eval, default threads (48) | eval, 1 thread | walk, 1 thread |
|---|---|---|---|---|
| plan.start → phase 1 done | 36.6 s | 58.9 s | 75.1 s | 57.5 s |
| wall | 54.2 s | 76.6 s | 102.6 s | 83.6 s |
| CPU (user+sys) | 139 s | 191 s | 105 s | 86 s |
| maxrss (with the action dump) | 11.1 GB | 11.2 GB | 11.5 GB | 11.2 GB |

Of eval's 58.9 s: the flushes' phase 2 23.4 s, pass 1 1.9 s, publication
0.6 s, the tape 0.5 s. The pool alone does little on ~/code: its first
round completes 14k of 462k nodes in 0.1 s, then the roots wait for
config_settings with Starlark `flag_values` (their flush is the
sequential pass's) and the sequential pass runs most of the graph; the
later rounds help (75 → 59 s). **The S2 gate (phase 1 ≤ 2 s) needs the
CsMatch split** (the flag's CT2 as a node, the matching without a
flush), then the pool can take the subtrees below the config_settings.
`EVAL_VERIFY` clean on `build`/`test --nobuild //src/...`.

### S2, the CsMatch split (eval-csmatch)

Branch `eval-csmatch` (main `08c7174b`). A config_setting with Starlark
`flag_values` keys no longer waits for the sequential pass:

- **The flush is a marker.** On the pool `EvalHost::flush_pending` emits
  `Event::Flush` and continues (no linearization in the body). Pass 1
  replays it where the walk flushes; the tape's `Flush` runs phase 2 of
  the plan so far there (`Coord::flush`, unchanged), so the console order,
  the flush's phase-2 work and its errors are the walk's. The inline
  driver (one thread, and the sequential pass of a pooled evaluation)
  flushes in the body as before (S1's baseline).
- **The flag's `Ct2` off the sequential pass** (`nodes::speculate`,
  `eval_host::flag_ct2`): the providers the planning state holds once a
  flush planned the key; otherwise a **speculative phase 2**: the flag's
  subtree as a fresh walk analyzes it (`Coord::subtree`: a pass 1 over
  the subtree's transcripts with one `Reach` segment; what a flush or an
  earlier speculation planned is imported instead of replayed — its
  phase-2 entries (`dry`, providers, provider keys, runfiles, validation,
  native output groups, transitive repositories) copied from the planning
  state; the registration and platform memos' declarations are skipped),
  its plan entries prepared, computed and committed on a **scratch
  engine** (`Scratch`: `fork_for_verify` of the engine before the pool
  runs, sequential planning, the subtree's CT1 values and the published
  memo values and packages published into it, the configurations absorbed
  from `EvalShared`). Only the providers are kept: console writes,
  observations, captures, `--toolchain_resolution_debug` events and the
  progress counters of the run are dropped (`speculate::isolated`,
  `capture::isolated`); the workspace status is never computed there
  (`speculate::speculating`). A run that cannot be speculated (a
  transcript freed, a repository sentinel, a failure anywhere in the
  subtree) leaves the `Ct2` to the sequential pass (the
  `INLINE` marker), which flushes as the walk does. A failed run discards
  the scratch engine (the next one forks anew).
- **Verification.** The FeatureFlagInfo a config_setting read is compared
  with the planned one by the flush that plans the key
  (`Coord::verify_speculated`; at once if planned already): a difference
  is an internal error naming `BAZEL_RS_ANALYSIS=walk`.
- **Released transcripts** are freed only once a flush planned them
  (`Store::delay_release`, a pooled evaluation): the subtree replay finds
  a node either planned (imported) or with its transcript.
- **A flush that fails in the tape** (`FlushFailure`, sticky: later
  linearizations fail with it): when its config_setting runs in the
  sequential pass, the body receives the error as in the walk
  (`flush_failure_delivered`); when the pool finished it (it read its
  flags speculatively), the driver asks the walk for the error text
  (`Coord::flush_failure`): pass 1 records where each `Flush` happens
  (`FlushPoint`: segment and chain), the walk re-analyzes the segment's
  requested target on the published values, the chain's nodes left out
  (its memos unpublished), and its `plan_pending` fails with the flush's
  error at the config_setting (`Engine::eval_flush_failure`), so every
  consumer on the chain words it as the walk does ("errors encountered
  resolving select() keys for …"); its effects are dropped. A requested
  target whose evaluation failed still linearizes first: a failing flush
  earlier in the walk's order is the build's error. So the error wording
  does not move: the matching stays in the config_setting's CT1.
- **The driver.** The sequential pass evaluates requested targets with
  `Evaluator::evaluate_values` (no O(nodes) outcome scan: 3 scans of
  461k nodes per requested target were 7.6 s of ~/code's phase 1); the
  pool runs again after a requested target whose sequential pass ran
  attempts (`bodies::SEQUENTIAL_ATTEMPTS`; was: took ≥ 5 ms, which every
  flush did). The done CT1 values (`Ct1Done`, 64 shards) are read without
  the coordinator's lock (3.45 M → 1.0 M acquisitions on ~/code).
- Tried and dropped: resolving the sequential pass's blockers one at a
  time with a pool round after each (it ran the pool ahead of a failure —
  `parallel_fetch`'s cancelled speculation — and loaded a blocked package
  before its demander's rerun had observed its prefix —
  `phase1_prefetch`'s obtained-root keys); the inline driver evaluating a
  fresh CT1's subtree on the pool first (449 sequential CT1 attempts on
  ~/code: no gain).

Diagnostics: `BAZEL_RS_EVAL_STATS=1` adds the later pool rounds (nodes of
the first 16, time), the driver's split, the coordinator lock's
contention and the speculations; `BAZEL_RS_EVAL_SPECULATE_DEBUG=1` names
each speculation (its time, plan entries, FeatureFlagInfo or why it was
left); `BAZEL_RS_EVAL_PARKED_DEBUG=1` the parked nodes after the first
round and the sequential attempts by kind.

Tests: `tests/eval_csmatch.rs` (a transition setting the flags, select()
on them, defaults, a FeatureFlagInfo flag, a flag derived from another
through a select() — nested flushes in the speculated subtree —, a flag
read by many config_settings in many packages, a toolchain's
`target_settings` on a flag, the flag's implementation failing, an
unrelated phase-2 failure planned before a flush) at 1/2/8/32 threads,
with jitter and `BAZEL_RS_EVAL_RESTARTS`, stderr (with the action dump)
and stdout byte-identical to the walk.

**Results** (2026-11-08, ~/code `80d6724f3a` private clone, release
without LTO, warm repositories, `BAZEL_RS_SNAPSHOT=off`, `build --nobuild
//src/...`, 48 threads, two runs each, host load ~14):

| | walk (main) | eval (main) | walk (branch) | eval (branch) |
|---|---|---|---|---|
| plan.start → phase 1 done | 36.4 / 36.1 s | 56.3 / 56.4 s | 35.7 / 35.2 s | 39.4 / 38.7 s |
| wall | 47.1 / 46.4 s | 66.8 / 67.3 s | 46.0 / 45.3 s | 50.0 / 49.5 s |
| max RSS | 8.96 / 8.97 GB | 9.65 / 9.61 GB | 8.97 / 9.04 GB | 9.72 / 9.81 GB |

Nodes per pool round (eval, branch): the first round 14,126 of 461,579
(75 ms), then #2 295,738 (2.4 s), #3 73,064, #4 7,532, #5 1,371, #6
11,185; 450 loads, 449 CT1 and ~12k lookups left to the sequential pass;
294 speculative phase 2s (383 scratch plan entries, 0 left to the
sequential pass, 1.0 s, 0.8 s of it holding the coordinator's lock). On
main: the first round 14,118, flushes 3,826 left to the sequential pass.
Of the branch's 38.7 s: the linearizer 27.2 s (the flushes' phase 2
23.5 s, pass 1 2.5 s, publication 0.66 s, tape 0.58 s), the pool rounds
5.5 s, the sequential pass's own attempts ~5 s.

**What remains for the S2 gate (phase 1 ≤ 2 s).** (1) The first round is
no longer stopped by flushes but by packages that need a module
extension's preparation or a direct repository (`prepare:ordinary` of
rules_distroless `apt`, gazelle `go_deps`, aspect_rules_js `pnpm`,
rules_rust, …: order-dependent recorded inputs, the sequential pass's);
the root package `//:` itself needs `go_deps`, so the second round starts
only after the first requested target's sequential pass. (2) The flushes'
phase 2 (23.5 s) still runs inside phase 1 on the coordinator, as the
walk's `pending_flush` does: it is phase-2 work the walk does there too;
moving it out of phase 1 is S3's pass 2 (per-node deltas merged in plan
order; the speculative phase 2's scratch engine then gives way to the
flag's own CT2 delta merged at its plan position). (3) The pool scales
poorly past ~16 threads: the coordinator's lock (begin/finish of every
attempt: 0.36 M contended acquisitions, 47 s waited across threads) —
the store's transcripts per thread would remove it. (4) The linearizer
runs between rounds; overlapping it with the pool (the engine out of the
coordinator's lock while a flush plans) would hide the rounds' 5.5 s.

### S3, pass 2 (eval-s3)

Branch `eval-s3` (main `dc344493`). Code: `eval/linearize/pass2.rs`,
`eval/linearize/driver.rs` (`Coord::flush`, `catch_up`, `linearize_all`),
`engine/parallel/frozen.rs`, `engine::PlanReads`.

**Deferred flushes (on by default in a pooled evaluation).** A flush no
longer runs phase 2 inside phase 1. At a `Flush` of the tape the
configured targets pass 1 decided are published at once (phase 2 reads
them by key, a dependency only after it was analyzed; the work ahead of
its turn needs them); everything else the tape applies from there on —
the memo values the flush publishes (platforms, registrations, exec
transitions, sources, transitions, aspect memos), console writes,
`print()` lines, warnings, `--toolchain_resolution_debug` events, load
prints — is kept as a `pass2::Op` by the plan position before whose turn
the ordered walk applies it: effects between flush k-1 and flush k come
after the phase 2 of the plan up to flush k-1. Package commits stay
eager (the engine's packages: work ahead of its turn reads them; phase 2
loading a package itself is the case the walk already skips). Pass 2 is
then one walk over many flushes' segments (`Coord::catch_up`), each op
applied at its turn by `Engine::eval_pass2_turn` (the pipelined walk
places every lowering before a due op: a deferred segment's failure is
found in its segment). A failure inside a deferred segment is that
flush's (`FlushFailure` with its `FlushPoint`, worded by the walk's
re-analysis as before); the ops after it are dropped. What forces the
deferred walks to run (`linearize_all`): a body that needs the planning
state (a flag the sequential pass cannot speculate), a failure of a
requested target (an earlier flush's failure comes first), pass 1's stop,
the end of phase 1. The scratch-engine speculation of a flag's
FeatureFlagInfo stays (verified against the planned value after the walk
that plans it); the sequential pass speculates too.

A flush stays **ordered** (its walk runs at once, after every deferred
one) when the order would show (counted, `BAZEL_RS_EVAL_STATS`):

| Reason | Why | ~/code `build //src/...` |
|---|---|---|
| it publishes a new platform | work ahead of its turn would see the platform deferred where the ordered walk sees it resolved (ctx surface, execution table); the deferred segments are walked before it is published | 5 (the first 22,397 plan entries) |
| its segment holds a Starlark rule or genrule whose configuration's target platform is unresolved | its phase 2 may resolve the deferred platform, whose tree the ordered walk plans at the flush (`Engine::eval_pass2_resolves_platform`: an internal error if it happens in a deferred segment anyway); the no-config configuration's rules (licenses, package metadata) have none to resolve | 0 (68 before the no-config exception) |
| `BAZEL_RS_EVAL_NO_DEFER=1` | a diagnostics switch (`--profile` kept every flush ordered until eval-profile) | 0 |

(Until eval-record the tracker and the observation recording kept every
flush ordered too: "eval-record" below.)

Memory: the transcripts are freed at the end of phase 1, before the
deferred walk (they were held until a flush planned them: the
speculations' subtree replays).

**Prepares on the workers (`BAZEL_RS_EVAL_FROZEN_PREPARES=1`, off by
default).** A pass-2 walk can prepare its Starlark entries on the
analysis workers while the coordinator commits (`parallel::frozen`):
the workers read a frozen view — the engine forked when the walk starts
(phase 1 is complete), the configured nodes, the planning state's
dependency views / `Target` identities / native output groups (moved in
for the walk; the walk's fills are single-flight memos shared with the
coordinator's own views, one value per key) and the committed targets'
results (`PlannedResults`, the planning state's per-target entries copied
when an entry commits, ahead of its turn or at it, before its dependents
wake; `PlanReads` is the read interface of a prepare, over the planning
state's maps or these). One job prepares, computes and builds the delta;
a prepare that needs the coordinator (a package not loaded, an attribute
aspect) aborts and the entry is prepared at its turn; the turn of an
entry still on a worker commits others ahead while it waits. Output
identical on the suites (`tests/eval_pass2.rs`, `=all`: every walk) and
~/code. It is off because it does not pay on ~/code: the coordinator's
prepares (~11 s of its CPU) leave it, but the walk is bound by its **turn
chain** (below), and the fork costs ~0.4 s and ~0.5 GB.

**Results** (2026-11-08, ~/code `80d6724f3a` private clone, LTO release,
warm repositories, `BAZEL_RS_SNAPSHOT=off`, `build --nobuild //src/...`,
48 threads, two runs each, alternating, host load 16–18):

| | walk (main) | eval (main) | walk (branch) | eval (branch) | eval (branch, frozen prepares) |
|---|---|---|---|---|---|
| plan.start → phase 1 done | 37.4 / 35.3 s | 39.8 / 40.0 s | 36.3 / 37.7 s | 36.7 / 34.8 s | 37.5 s |
| of it: the flushes' phase 2 (eval) | | 24.8 / 24.4 s | | 21.2 / 20.0 s (5 ordered walks + the deferred walk) | 20.6 s |
| plan.start → phase 2 done | 43.1 / 41.9 s | 46.3 / 46.5 s | 42.4 / 43.6 s | 43.1 / 40.9 s | 45.3 s |
| wall | 47.4 / 46.3 s | 50.7 / 50.9 s | 46.6 / 48.1 s | 47.4 / 45.2 s | 50.9 s |
| max RSS | 8.93 / 8.90 GB | 9.75 / 9.72 GB | 8.95 / 8.97 GB | 9.69 / 9.64 GB | 10.47 GB |

Phase 1 proper (the evaluation, before the deferred walk) is ~15 s; pass
2 (~20 s plus the ~6 s tail) is one walk instead of ~3,800. Eval is 3–5 s
faster than on main and on par with the walk: the walk's phase 2 is the
same work in fewer walks. Byte-identical stderr with
`BAZEL_RS_DUMP_ACTIONS=1` (6,486,167 lines) walk vs eval for `build` and
`test --nobuild //src/...`; `BAZEL_RS_EVAL_VERIFY=1` clean on both and on
`affected --base=HEAD^`. Suites (ptest): walk 3697/3697, eval
(`BAZEL_RS_DEFAULT_ANALYSIS=eval`) 3697/3697; with frozen prepares on every
walk (`BAZEL_RS_DEFAULT_EVAL_FROZEN_PREPARES=all`) 3695/3697 — the two are
instrumentation expectations (`parallel_rule_implementations`
`action_graph_and_prints_are_the_sequential_ones` asserts the batch
prepares ran; `plan_timings` stage coverage), not output.

**Where pass 2's time goes** (`BAZEL_RS_TIMING=1`, `PERF-PARALLEL
coordinator split`, the one walk of ~110k entries, frozen prepares on):
Starlark entries at their turn 14.5 s (~3,600 entries not committed
ahead: waiting for their worker 5 s, prepared at the turn 5 s, computed
at the turn 4.5–5.5 s, their deltas built here 3 s), natives committed
ahead 3.0 s, commits ahead 2.0–2.4 s, classification 1.7 s, the ops'
turns 1.2–1.4 s (the lowering drains before them), natives at their turn
0.9 s, the rest ~5 s. The entries at their turn are chains through the
commit order: an entry is ready only when its requirements are
**committed**, and a commit ahead of the turn waits for every earlier
entry of a related package whose outputs are unknown (`unsettled
package`: ~/code's `npm_package_store_internal` targets share one package
and commit almost in plan order), behind attribute-aspect barriers, the
committed budget and an unresolved platform. Raising the budget
(`BAZEL_RS_COMMITTED_LIMIT=65536`) gains ~2 s.

**What remains for S3** (in order of yield):

1. Readiness on results, not commits: a dependent may prepare as soon as
   its requirements' CT2 results exist (their worker finished), with
   their artifacts registered at their stamp; the merge stays in plan
   order. The hazard is a shared action or conflict with an earlier entry
   whose outputs were unknown (the producer of the later one's artifacts
   changes): its dependents' deltas (and the view memos built from it)
   must be discarded and redone at the merge — the invalidation the
   pipeline avoids today by waiting.
2. Native rules as deltas on the workers (91k of ~/code's 133k entries
   commit ahead on the coordinator: ~4 s; their prepares and views too):
   `commit_native_target` writes the planning state directly.
3. Then the coordinator only merges (~1.4 s at ~94k merges/s; the 2–3
   thread split of a batched merge applies at a hook position, where
   nothing reads the maps).
4. Overlap pass 2 with phase 1's pool rounds: the pool's attempts barely
   use the engine (warnings in `Coord::drain`, the speculation's planned
   imports), so a walk could run while a round runs if `Coord` did not
   hold `&mut Engine` across rounds (eval-round1's coordinator-lock work).
5. The lowering drain before an op (1.2 s): attribute a failed lowering to
   its plan entry instead.

### S2, round 1 and the coordinator's lock (eval-round1)

Branch `eval-round1` (main `dc344493`).

**Extensions on the pool.** A pool package load (`Pkg` body,
`crate::repository::EvalAdoption`) that needs an extension group the
coordinator has not prepared uses the group's finished speculative
preparation (docs/COLD_ANALYSIS.md "Module extensions prepared ahead"):
`RepositorySet::eval_adopt_group`, through the existing chained-adoption
hook (`adopt_speculated_group`, the generated repositories' roots,
`note_obtained` for a `.bzl` cache hit in such a repository). Used only when
the speculation finished and its lockfile entry is still reusable
(`eval_adoption_check`: the commit's check without its effects, once per
group; chained groups likewise). The load records the group as
`EVAL_GROUP_KEY + id` first among its obtained roots; where the tape
replays the node (`commit_roots` → `note_committed_roots`) the group is
prepared — the speculation taken and committed, verified as today —
before its repositories count, so the group's commit happens where the
walk's load prepares it, and the order-dependent sets
(`sequential_roots`) are the walk's. The prepared group must be the very
preparation the pool used (`check_eval_group`, also when the sequential
pass prepares it first): otherwise an internal error naming
`BAZEL_RS_ANALYSIS=walk` (`EVAL_ADOPTION_MISMATCH`). The output-file
checks of the package run under the same guards (a sentinel there leaked
into the value before).

**The lane resolves what such a load waits for** (`nodes::loading`,
`lane_fetch`): a group whose speculation is running, queued, not
requested (a group the root module does not use) or blocked
(`\u{2}extension:` blocker: requested and waited for, at most 10 s; what
it is blocked on is resolved — another group's speculation, a repository
below, a registry module root materialized on the lane as `lane_fetch`
does, its writes the waiting unit's), and a repository executed ahead by
repository speculation for the load (`\u{2}local:` blocker,
`eval_local_blocker`/`wait_eval_local`): a `local = True` rule (never
speculated before) when it calls no `execute()` (`repository_ctx`
refuses it there: a subprocess may write anything; it stays the
sequential pass's), or a repository of a group the pool uses
speculatively (its speculation adopts the group too). Its root is
published as any speculation's (not when it printed), counting where the
tape replays the load. Never while local executions are captured for
replay (`BAZEL_RS_SNAPSHOT` on/record: `RepositorySet::state.replay`).

**Single-flight snapshot verification** (`repository_store`,
`verify_snapshot_shared`): with the loads on the pool, 47 threads'
recorded-input checks nested-probed the Go SDK's root (17,377 files) at
once (nested probes never wait for each other); a tree's verification now
runs once and the others take its result (+60 s CPU, round 2 2.7 → 5 s
before the fix).

**The coordinator's lock out of begin/finish/abandon**: pool attempts
push their records into the `Inbox` (64 shards by node; a node's records
in order, its attempts never overlap); the carried events of an abandoned
attempt are kept per node for its rerun (`take_carry`), the store gets
them for pass 1 with the records; the done CT1 value is published to the
sharded `Ct1Done` at once. The coordinator (any thread taking
`Phase1Bodies::coord()`) applies the records first.

**Residual (documented, tested)**: the files an adopted group's recorded
inputs name must not change during the invocation before the group's
commit — as for every warm-reuse probe (`sequential_roots`). A local rule
whose `execute()` rewrites such a file in phase 1, after the pool's use
and before the walk's first demand of the group, fails the command (since
cold-eval, naming the recorded input that changed: "a recorded input of
the module extension … changed during the command after the analysis had
used the extension's result; rerun the command"; before, an internal
error; `an_input_rewritten_in_phase_one_after_the_pools_use_fails_the_command`);
a rewrite before phase 1 (the target pattern phase) fails the use check
and changes nothing.

**Review fixes (eval-round1, second round).**
- A `.bzl` module the pool loaded through an adopted group sits in the
  shared cache: a hit by a load that does not adopt (the sequential pass's
  package before the adopter in walk order, a loading worker) would skip
  the group's preparation. `RepositorySet::note_obtained` (now called
  before a hit is served) prepares the group there on a thread that may
  demand (`root()`, as the walk's load), or notes `EVAL_GROUP_KEY` and the
  root in the unit (no demand), counting a sentinel (an evaluator attempt
  other than a package load leaves itself to the sequential pass).
- The mismatch check runs only at a used group's commit
  (`commit_eval_group`): an attempt discarded after its use, or a
  repository speculation's use, is no mismatch. When the walk prepares a
  used group otherwise, what the pool loaded from the speculative
  preparation leaves the shared caches (`evict_dropped_group`: the `.bzl`
  modules of its repositories and their loaders, transitively, the
  load-graph memo, the ignored subdirectories). The use check compares a
  materialized registry root with the one the speculation used.
- A group key among the roots of an attempt the tape replayed before it
  finished is not committed on the thread applying the record: an internal
  error (fail closed; never expected: only package loads adopt).
- A local rule the lane asked speculation for: the coordinator's own
  evaluation of its root takes that speculation (waiting while it runs),
  and a speculation gives up while the coordinator evaluates the root —
  never two executions. A rule refused for `execute()` is not queued again;
  the lane waits at most 10 s per blocker. No local rule runs ahead while
  any replay capture is installed (checked at use).
- Residuals: a published local root's workspace or host reads can go stale
  if an earlier repository's `execute()` writes them (as for any
  non-local speculation); the module events of a discarded pool attempt
  of a package (kept for its rerun) may name a module re-evaluated after
  such an eviction (its lines are printed once, the first version's).

**Not done: overlapping the linearizer with the pool rounds** (item (4)
of "What remains" above): it runs in `driver.rs` beside eval-s3's pass 2,
which moves the flushes' phase 2 out of the coordinator's linearization
(the overlap's only large part); left to S3.

Results (2026-11-08, ~/code `80d6724f3a` private clone, release without
LTO, warm repositories, `BAZEL_RS_SNAPSHOT=off`, `build --nobuild
//src/...`, interleaved, host load 10–57):

| | main (dc344493) | eval-round1 |
|---|---|---|
| pool round 1 | 14,106–14,129 nodes, 77–118 ms | 14,645–14,668 nodes, 0.29–0.59 s (the lane waits for speculations) |
| round 2 | 295k nodes, 2.6–3.1 s | 306–308k nodes, 2.9–3.0 s, starts at +2.7–2.8 s |
| coordinator lock (48 threads) | 615–631k uncontended, 344–360k contended, 42–55 s waited | 102–104k uncontended, 0.7–1.3k contended, 2.4–4.7 s waited |
| coordinator lock (16 threads) | 257–271k contended, 15.7–16.3 s waited | 0.9k contended, 2.7–2.9 s waited |
| plan.start → phase 1 done | 44.2 / 44.2 s | 41.2 / 42.3 s |
| CPU (user+sys) | 199 / 201 s | 188 / 197 s |
| max RSS | 9.71 / 9.72 GB | 9.71 / 9.72 GB |

What still stops round 1 on ~/code: `rules_java++toolchains+local_jdk`, a
local rule that calls `execute()` (the toolchain registrations' package:
1,586 CT1 nodes wait for `RegToolchains`), so the first requested
target's sequential pass still runs ~17k attempts (2.3–2.8 s) before round
2. Making that rule's execution available ahead needs its `execute()` to
be known side-effect free (e.g. a allow-list of read-only probes) — not
done.

**S1 results** (2026-11-08, ~/code `80d6724f3a`, LTO release binary
sha256 `272b5f78…`, warm repositories, `BAZEL_RS_SNAPSHOT=off`, default
loading threads, the evaluator at one thread):

| | walk | eval |
|---|---|---|
| wall (`build --nobuild //src/...`) | 47.4–53.5 s | 62.3–64.9 s |
| plan.start → phase 1 done | 36.1–38.4 s | 50.7–50.8 s |
| hwm | 8.9 GB | 9.5 GB |
| with the incremental tracker (snapshot save) | phase 1 54 s, hwm 9.8 GB | phase 1 69 s, hwm 11.3 GB |

Eval phase 1 (`BAZEL_RS_EVAL_STATS=1`): the flushes' phase 2 24–27 s (the
walk's `pending_flush` 23 s), pass 1 1.7–2.0 s, publication 0.55 s, the
tape's application 0.2 s; the rest (~23 s vs the walk's ~14 s outside its
flushes) is the bodies on the inline driver (`config_conditions` 20.1 s vs
15.5 s).

Byte-identical to the walk (stderr without timing lines, stdout,
BAZEL_RS_DUMP_ACTIONS; the incremental index): `build --nobuild` and
`test --nobuild //src/...`, `cquery 'deps(//src/rust/...)'`,
`cquery //src/python/... --output=jsonproto` (the walk plans cquery in S1),
`affected --base=HEAD^` (digests), each under `BAZEL_RS_ANALYSIS=eval` and
`BAZEL_RS_EVAL_VERIFY=1`. Test suite: walk 3661/3661, eval 3661/3661,
verify 3647/3661 — the 14 are the harness's two plannings in one process
(snapshot recording counts and status-command runs, the allocation report,
the cquery root checkpoint given to the evaluator only, a once-per-process
lowering-failure hook, the hidden lockfile seeding, the definition `.bzl`
cache's print replay across two engines), none a pass-1 difference.

## 5. Test strategy

- **EVAL_VERIFY** (`BAZEL_RS_EVAL_VERIFY=1`): the dual-engine oracle — two
  Engines over one `Arc<RepositorySet>`, the walk then the evaluator,
  compared in order: plan (keys and order), configured nodes, contexts,
  delegations, action dump, stderr, incremental index, cquery graph; per
  node, `compare_deltas` (the BAZEL_RS_VERIFY_DELTA comparison). The first
  difference names the key and the field.
- **Thread matrix**: every suite at 1, 2, 8 and 32 threads; plus a jitter
  mode (reproducible per-node sleeps, like `BAZEL_RS_LOADING_JITTER`) that
  shuffles completion order. Outputs must be byte-identical
  (stdout/stderr, BAZEL_RS_DUMP_ACTIONS, keys).
- **Unit tests** per module (S0 has them for the interner, normalization,
  `need` batching/back edges, values, the tape, the switch).
- **~/code canary**: `build`/`test --nobuild //src/...` action dumps and
  stdout identical to the walk; cold timing per stage gate.

## 6. Measured (S0)

All on ~/code `80d6724f3a` (private clone), `build --nobuild //src/...`,
repositories fetched (warm cache), `BAZEL_RS_SNAPSHOT=off`, default
threads, `BAZEL_RS_TIMING=1` (+ `BAZEL_RS_TIMING_TIMELINE=1` for the
spans), fast release profile (no LTO). Wall 49.7–50.3 s.
With the LTO release binary: wall 47.9 s, X = 3.06 s (modules 0.21 s,
configuration 0.24 s, pattern loading 2.56 s), phase 1 35.4 s, phase-2 tail
6.5 s, plan.built 1.7 s.

### The pre-analysis span X = 3.07–3.09 s

New marks (S0): `startup.rc`, `startup.options`, `startup.modules`,
`startup.configuration`, timeline spans `pattern-unit` (a loading
worker's unit) and `pattern-commit` (the coordinator's commit, with its
inline re-run).

| Span | Time | What |
|---|---|---|
| main.start → startup.options | 0.002 s | argv, rc files, options |
| → startup.modules | 0.20 s | registry session, RepositorySet, root module, module graph (`resolve` 0.08 s) |
| → startup.configuration | 0.20 s | Starlark options: loads `@rules_python//python/config_settings` (0.09 s), `@rules_rust//rust/settings` (0.09 s), `@protobuf//bazel/toolchains`; the python/bazel_features extensions on the way |
| → select.discovered | 0.035 s | 514 packages below //src |
| → select.loaded | **2.63 s** | see below |
| → plan.start | 0.017 s | |

Pattern loading: the 514 worker units take 0.055 s wall (1.1 s CPU). The
coordinator then commits in pattern order for 2.57 s, mostly **inline
re-runs** of units that needed an extension or an unpublished repository
(workers never fetch): `//src/ts` 0.73 s, `//src/website3` 0.47 s,
`//src/beyondwork.ai/idl/api/taskrunner` 0.28 s (the npm extension,
0.26 s), `//src/vscode/beyondwork` 0.18 s, `//src/ansible` 0.17 s (pip,
0.15 s), `//src/rust/graphlake/core` 0.09 s (crate, 0.07 s); 3,531
`aspect_rules_js++npm+npm__*__links` repositories are reuse-validated by
the fetch pool (3.47 s busy over 32 workers, but demanded a few at a time
by the sequential re-runs: a 1.14–2.84 s window); ~500 plain commits
~0.4 s.

Since branch `pre-analysis-x` (docs/COLD_ANALYSIS.md, "Pattern loading:
blocked units re-run on the workers"): X = 2.09–2.51 s with the LTO binary
(main 2.80–4.61 s on the same host the same hour); `select.discovered` →
`select.loaded` 1.68 s. Blocked units re-run on the workers once the
coordinator satisfied their demand (~600 re-runs, in waves); the
critical path is the coordinator's inline re-runs up to the `npm`
extension (~0.93 s), then `//src/ts` on a worker (0.73–0.86 s).

What would cut X (to ~1 s):

1. ~~Bulk repository demand for pattern loading~~ (done in
   `pre-analysis-x`, as pipelined re-runs: 2.6 → 1.7 s; the batch shape
   is limited by the demands only the coordinator satisfies, in order).
2. ~~Evaluate the module extensions the lockfile names in parallel at
   startup~~ (done in `parallel-extensions`: the root module's groups
   are prepared ahead and committed at their demand; X median 2.30 →
   1.96 s, docs/COLD_ANALYSIS.md "Module extensions prepared ahead").
3. Overlap the Starlark-option package loads (0.2 s) with pattern
   discovery/loading.
4. Pkg nodes (S2): pattern loading and phase 1 overlap; the coordinator
   orders only effects.
5. Module resolution (0.2 s): reuse the resolved graph when MODULE.bazel
   files and the lockfile are unchanged (digest memo).

### The planning tail

| Span | Time |
|---|---|
| plan.start → plan.phase1_analysis_done | 38.2 s |
| → plan.phase2_actions_done | 6.6 s (the plan walk's remaining commits after phase 1, top-level aspects) |
| → plan.built (new) | 1.48 s (top-level output groups and artifacts, reachability prune, BuildPlan) |
| → plan.end | 0.02 s |
| → execute.end | 0.21 s (`--nobuild`) |
| → exit | ~0.6 s (reports, teardown) |

### Linearizer merge throughput (`BAZEL_RS_EVAL_REPLAY_BENCH=1`)

The bench copies each delta `merge_delta` merges, times the real merge,
and at `plan.phase2_actions_done` replays the copies through `merge_ops`
into a fresh `ActionPlanning` (the stub linearizer): untimed best of 3,
presized best of 3, and once with every operation timed.

| | Merges | Time | Per merge | Rate |
|---|---|---|---|---|
| real `merge_delta` (in the build) | 38,757 | 0.77–0.79 s | 19.9–20.3 µs | ~50k/s |
| stub replay | 38,757 (677,594 ops; 92,678 in-flight lowerings not copied) | 0.57–0.63 s | 14.8–16.1 µs | 62–68k/s |
| stub replay, maps presized | 38,757 | 0.52 s | 13.5 µs | 74k/s |
| extrapolated: every target a delta (final state volume) | 133,156 | 1.12 s | 8.4 µs | **119k/s** |

Per operation (timed replay): artifact registration 1.66 µs × 4.0 per
merge = 6.7 µs; output (producer) 1.75 µs × 2.8 = 4.9 µs; declared 0.62 µs
× 4.0 = 2.5 µs; providers 1.6 µs; action execution 0.40 µs × 2.3 = 0.9 µs;
dry 0.6 µs; runfiles info 0.65 µs; shared 0.15 µs; node 1.5 µs. Volume of
the build: 133,156 plan entries, 109,914 producers, 95,414 nodes, 298,216
indexed artifacts, 109,914 declared, 133,173 dry.

**Gate (≥150k merges/s): not met** (≈0.8×). The merge is hashing and
allocation bound. Fixes, in order of yield: (a) one hash per artifact
registration (today `get` then `insert`, each hashing the File and taking
a shard lock; the linearizer is the single writer); (b) `Producers::insert`
allocates a `PathBuf` per new ancestor and hashes into `PathHashes`:
carry precomputed path/ancestor hashes in the delta (computed on the CT2
worker) into hash tables keyed by them; (c) presize from the CT2 count
(−9% measured); (d) merge the independent maps on 2–3 linearizer threads
(index | producers + declared | per-key maps; order matters within a map
only). (a)+(b)+(c) are estimated ~2× (≈240k/s), inside pass 2's 1.5 s.

### Merge throughput after the fixes (branch eval-merge-throughput)

Fixes (a)–(c) and two found by the per-operation profile, all in
`delta.rs`/`engine.rs`; the merge's semantics and order are unchanged:

- **Artifact registration**: the shards of `ConcurrentArtifactIndex` are
  `hashbrown::HashTable`s hashed by the FxHash of the File's path (stored in
  the entry: growth never rehashes); `register_artifact` is one hash, one
  write lock and one probe (`ConcurrentArtifactIndex::register`: an entry
  visible to the reader is kept and checked, one registered ahead of its
  turn is replaced with the earlier stamp, else inserted). A delta's
  `DeltaOp::Artifact` carries the hash (computed on the worker) and the
  merge moves its File and Artifact in (no clone).
- **Producers**: `DeltaOp::Output` carries a `HashedPath` — the path, its
  `parallel::path_hash` and its proper ancestors' hashes, computed on the
  worker. `Producers::insert_hashed` feeds them to `PathHashes`, to the
  ancestor set (a `HashTable` of `(hash, path)`: an ancestor path is
  allocated only when new, where it used to be allocated per ancestor
  visited) and to the paths table (`HashTable<ProducerEntry>`).
  `delta_meets_producers` uses them too (`meets_producer_hashed`).
- **Declared outputs**: `Declared` is a `HashTable` keyed by `DeclaredKey`
  (configuration, path, hash = path hash ^ the configuration digest's first
  word); `Path`'s component-wise `Hash` of the old `(ConfigId, PathBuf)` key
  was most of the cost. `DeltaOp::Declared` carries the key.
- **Action executions**: an FxHashMap by action id (lookups only) instead of
  a B-tree whose insert compared ~17 cold ids.
- **Presizing**: phase 2 sizes `dry` (a plan entry each), `custom_providers`,
  `provider_keys` and `runfiles_info` (a Starlark rule target each) from the
  plan before it walks (`ActionPlanning::presize`; at most what growth
  reaches). Presizing the artifact index, producers and declared from the
  plan's size measured no gain and was dropped; so was a stored-hash table
  for the action executions.

Measured with the release build, ~/code `//src/... build --nobuild`,
`BAZEL_RS_EVAL_REPLAY_BENCH=1`, three runs each (main ada4ba6d → branch):

| | main | branch | |
|---|---|---|---|
| real `merge_delta` (38,757 merges) | 18.0–18.6 µs, 54–56k/s | 10.6 µs, 94–95k/s | 1.75× |
| stub replay | 12.7–14.8 µs, 67–79k/s | 6.4–6.9 µs, 146–156k/s | 2.1× |
| stub replay, presized | 11.7–12.0 µs, 84–86k/s | 5.5–6.0 µs, 168–183k/s | 2.0× |
| extrapolated all-delta (timed per-op, noisy) | 132–145k/s | 179–259k/s | |

Per operation now (timed replay, timing overhead ~0.1 µs/op included):
artifact 0.60 µs × 4.0, output 0.63 µs × 2.8, declared 0.23 µs × 4.0,
providers 1.2 µs, action execution 0.41 µs × 2.3, dry and runfiles info
0.5 µs each. What remains is mostly cache misses on large cold tables
(probe + entry write per map, and the configured-target key's clones for
the four per-target maps). The real merge is slower than the replay
because the coordinator's caches are cold between merges.

**Splitting the merge across threads (d), not done.** The maps a merge
writes are independent, and within each map only the order of the
operations on one key matters: the artifact index per File (kept, replaced
or inserted, and the re-registration check), producers per path (the last
registration of a path wins; `first_below` takes the least path whatever
the order), declared per key (replace vs keep), the per-target maps per
key, the action executions per id; the planned nodes, lowerings and their
console marks are one ordered sequence. So three threads — the artifact
index | producers, `PathHashes` and declared | the per-target maps, nodes
and the engine's tables — each applying its operations of the batch's
deltas in merge order give the sequential result, as long as nothing reads
those maps before the join. That holds for pass 2's batched merge at a
`Flush` (S3), not for today's walk, which merges one delta at a time
between reads (a thread hand-off costs as much as a merge). Expected from
the per-op costs above: ~2.4 | ~2.8 | ~3.2 µs per merge plus partitioning
the operations by kind, ~1.5–1.7× on a batch.

## 7. The phase-1 writes, classified

Every `self.` write of the phase-1 region (`analyze` … `inputs`,
src/engine.rs ~4600–10650) and of the `&mut self` helpers it calls.
Kinds: **V** node value (which node), **T** transcript event, **L**
linearizer-only, **S** shared (`EvalShared`, single-flight or concurrent),
**R** removed. ⚠ = a hidden first-visit memo (the result depends on what
the walk visited first; pass 1 reproduces it).

| Write | Where | Kind | Becomes |
|---|---|---|---|
| `configured.insert` (local `ConfiguredNodes`) | analyze_key_body, delegation, publish_incompatible | V + L | `Ct1Ok.node`; pass 1 builds the map from the first-reached variant |
| `plan.push` (local) | analyze_key_body, publish_incompatible | T + L | `PlanPush`; pass 1 assigns the index |
| `active` push/pop (local) | analyze_key_body, rule_transition | R | the evaluator's active chain → `Missing::BackEdge`, pass-1 cycle text |
| `analyze_depth` | analyze | R | per-node timing in the scheduler |
| `ahead` | analyze_key_body (`ahead_abort`) | R | P3 ahead mode goes away |
| `analyzed_sources` ⚠ | analyze_key_body | V + T | `Src(label)` (pure: visibility does not depend on the consumer; failures were not memoized and are recomputed identically); `Source` |
| `rule_delegations` | analyze_key_body | V + L | `Ct1Ok.delegate`; pass 1 builds the map |
| `keep_going_state.record_edge` | analyze_key_body | T + L | `Reach` (pass 1 records edges in DFS order) |
| `empty_configuration_rules` ⚠ | analyze_key_body | V + L | `Ct1Ok.empty_configuration` / `CtKey.platform_tree`; pass 1's set |
| `resolving_platforms` push/pop ⚠ | platform_info | R | `CtKey.platform_tree` on edges inside a platform's tree; `BackEdge` for the reentrancy error |
| `platforms` | platform_info | V | `Platform(key)` |
| `planning_plan` take/set | deferred_target_platform | R + L | `Missing::TargetPlatform(cfg)`; the linearizer's platform_pending logic |
| `module_execution_platforms` | module_execution_platforms | V | `ModuleExecPlatforms` (coordinator-only) |
| `registered_toolchains` | registered_toolchains | V | `RegToolchains(cfg)` |
| `computing_toolchains` push/pop | registered_toolchains | R | `BackEdge` |
| `toolchain_cycle_reports` insert/remove ⚠ | toolchain_cycle, compute_registered_toolchains | L | pass 1 decides the report at quiescence (the text names the registered target being analyzed) |
| `root_checkpoint.first` | registered_toolchains | T + L | `MemoUse(RegToolchains)`: first successful configuration in linearized order |
| `registered_execution_platforms` | execution_platforms | V | `RegExecPlatforms(cfg)` |
| `computing_execution_platforms` | execution_platforms | R | `BackEdge` |
| `execution_platform_cycle_reports` ⚠ | compute_execution_platforms, execution_platform_cycle | L | as toolchain cycle reports |
| `toolchain_contexts` ⚠ | analyze_key_body | V | `Ct1Ok.toolchain_context` (depends on `forced_exec`, `platform_tree`: in the key) |
| `exec_group_contexts` ⚠ | analyze_key_body | V | `Ct1Ok.exec_groups` (same) |
| `toolchain_implementations` ⚠ | toolchain_implementation (read by toolchain_context_key) | T + L | `ToolchainImpl`; pass 1's conflict check and first-visit `forced_exec` |
| `exec_configurations` | analyze_key_body | V | `Ct1Ok.exec_config` |
| `group_exec_configurations` | analyze_key_body | V | `Ct1Ok.group_exec_configs` |
| `exec_transitions` | exec_configuration | V | `ExecCfg(cfg, platform)` |
| `configurations.intern_*` | exec_configuration, apply_transition, analyze_key_body, split | S | concurrent intern (content-addressed ids; mnemonics verified by EVAL_VERIFY) |
| `flag_scopes` | target_scoped_flags | V | `FlagScope(label)` |
| `transition_cache` ⚠ (prints) | apply_transition | V + T | `Transition(key)` with its prints; a `Print` per application (a hit replays them); failures not memoized |
| `transition_details` | transition_details | V | `TransitionDetails(labels)` |
| `edge_configs` | analyze_key_body | V | `Ct1Ok.edge_configs` |
| `deferred_duplicates` | analyze_key_body | V | `Ct1Ok.deferred_duplicates` |
| `configured_rules` | analyze_key_body, publish_incompatible | V + L | `Ct1Ok.rule`; pass 1's map |
| `warnings.push` (deduplicated) | analyze_key_body (config_setting), expand_registration_patterns, prerequisite_error, report_pattern_deprecation | T + L | `Warn`; dedup at the linearized position |
| `cquery_capture` (`&mut`, rules, incompatible, edges) | analyze_key_body, aspect edges/applications, capture_cquery_edge, publish_incompatible | T + L | `CqueryEdge`; rules/incompatible from `Ct1Ok`; the capture is pass 1's |
| `group_nodes` | resolve_group | V | `Group(label)` |
| `group_budget` | resolve_group | S | atomic budget; which group exhausts it is decided by pass 1 |
| `prefetch_followed`, `prefetch_platforms` | resolve_toolchains, prefetch_compatible_toolchain, prefetch_rule | R | Pkg nodes replace crate::prefetch (S2) |
| `aspect_predicates` ⚠ (prints once) | aspect_collection_for | V + T | `AspectPred` with its prints; `MemoUse` prints them at the first linearized use |
| `aspect_attr_aspects` | with_computed_attr_aspects | V | `AspectAttrAspects` |
| `aspect_attribute_configs` | aspect_attribute_configurations | V | `Ct1Ok.aspect_attribute_configs` |
| `aspect_toolchains` | aspect_toolchain_contexts | V | `AspectToolchains(cfg, aspect)` |
| `resolving_aspect_toolchains` | aspect_toolchain_contexts | R | a parameter of the AspectToolchains body (error wording) |
| `rule_targets`, `source_targets` | target | V | `Tgt(label)` |
| `declared_inputs` | target → declared_source | V | part of the `Pkg` value (computed once per package) |
| `source_dir_probes` | source_target | S | single-flight filesystem probe cache |
| `source_directories`, `missing_sources` | source_target | T + L | `Source`/`Access`; linearizer-only maps |
| `access_capture` | target → track_access | R | `Access` events |
| `packages`, `generated` | load_package → commit_loaded_package | V | `Pkg(id)` |
| `loaded_functions.register` | commit_loaded_package | S | append-only registry |
| `emitted_bzl_prints`, progress | commit_load_unit | T + L | `PkgCommit` |
| `incremental` (track_key/enter/entry/position/restore/source, printed_keys) | analyze_key, analyze_key_body, note_analysis_print | T + L | `Reach`/`Access`/`Source`/`ScopeEnter`/`ScopeExit`/`PlanPush`; the tracker is the linearizer's |
| console (`ui::note`) | note_analysis_print | T | `Print` |
| `action_planning` take/set | plan_pending (from config_conditions) | R + T + L | `CsMatch` node; `Flush`/`Continue`; the merge at the flush is pass 2's |
| `ahead_aborted` | ahead_abort | R | |

Phase-2 state for reference (not phase-1 writes, owned by C): `plan`,
`producers`, `nodes`, `source_inputs`, `action_executions`, `declared`,
`console_owners`, `errors`, `keep_going_state`, `bep_groups`, the
aquery capture and `status` are linearizer-only; `views`,
`target_identities`, `input_groups`, `input_memos` and the artifact index
are shared single-flight; `view_accesses`, `view_artifacts` and the
tracker's deferral are removed.

## 8. T1: order coupling audit

Branch `eval-t1-audit` (main `c4bcf177`). The plan "compute in any order,
merge in plan order": a target's phase 2 (prepare + compute + delta) runs
on the evaluator pool as soon as CT1(K) and the phase-2 results of its
dependencies, toolchains and aspects exist — not gated on plan order or on
commits — and a plan-ordered merge buffer applies the deltas in pass 1's
order (first wins, conflict errors, console, tracker and dump unchanged).
That is sound only if phase 2 reads nothing another target's **merge**
writes, other than through its declared dependencies' values. T1 classifies
every read of `prepare_custom`/`prepare_target`, `compute_target`,
`DeltaBuilder::custom_target`, `commit_custom_target`,
`commit_native_target` (+ `commit_native_instrumented`), the dependency
views (`plan_dependency_view` → `dependency_view_in`), aspect applications
(`plan_aspect_collection` → `plan_aspect_application`) and toolchain
loading (`load_toolchain_context`): **(A)** a dependency's value (the
dependency's, toolchain implementation's or aspect's phase-2 result, the
target's own CT1, a phase-1 memo node) or **(B)** state another target's
merge writes.

### The reads

(A), no change but the source: `PlanReads::{dry, providers, provider,
provider_keys, runfiles_info, validation, repositories}` are keyed by the
dependency's (or toolchain implementation's) configured target key
(`shared_artifacts_in` for a rule target, `dependency_view_in`,
`planned_validation_in`, `dependency_repositories_in`,
`load_toolchain_context`, the template variables of `prepare_custom`, the
natives' `artifacts`/`inputs`/`planned_validation`/`custom_providers`/
`runfiles_info` reads, an alias's forwarded providers); the phase-1 maps
(`configured`, `rule_delegations`, `configured_rules`, `toolchain_contexts`,
`exec_group_contexts`, `exec_configurations`, `group_exec_configurations`,
`edge_configs`, `aspect_attribute_configs`, `aspect_toolchains`,
`empty_configuration_rules`, `toolchain_implementations`); packages and
targets (`cx.target`, the transition allowlist's package group, genquery's
scope, a test_suite's implicit tests, starlark_doc_extract's module); the
configurations. Today they are read from the engine's published maps; under
T2 they become need edges (`Ct2`, `Ct1`, `Pkg`/`Tgt`/`Group`, memo nodes).
The last three phase-1 maps are pass-1 decisions (first visit): available
once pass 1 has linearized K (or computed on the variant and checked with
`same_observable` at the merge, as pass 1 does for CT1).

(B):

| # | Read (file: function) | What it reads | Differs with the merge order? | How it becomes (A) / where it goes |
|---|---|---|---|---|
| B1 | engine.rs `ConcurrentArtifactIndex::get` via `DeltaBuilder::{lookup, artifact}` (action inputs, DefaultInfo `defaults`, runfiles support entries and executable, `SharedInputs` and tool-runfiles group fills), `commit_native_target` (a genrule tool's executable), `indexed_artifact` (a filegroup's `output_group` files) | File → Artifact; visible by stamp (`turn`/`stamp_ahead`/`view_artifacts`) | **Producer only**: a shared output's Artifact names the first owner's action (`output_artifact`'s `first`); a different-label owner's File (a distinct entry) names the winner, a same-label cross-configuration File is one entry registered by the winner. Source Artifacts and every other field are functions of the File. Visibility is readiness, not value | An index without stamps filled when a phase-2 **result** is published (each File by its declaring owner, which is in the reader's closure: Files reach a target only through providers and views); provisional producer = the owner's own action; canonicalized at the merge (T3 alias map) |
| B2 | engine.rs `shared_artifacts_in` (Output target) → `PlanReads::declared(config, path)` | the output-file label's Artifact in the generating rule's configuration (`rule_delegations`) | No in value (the generating rule predeclares it: `replace`; another writer of the path with `replace` is a conflict); its producer as B1 | Read the generating rule's `Ct2` value (its predeclared outputs) instead of the global map; the loser's `Declared { replace }` is decided at its merge |
| B3 | engine.rs `check_output`/`register_output`, delta.rs `DeltaBuilder::register_output` (`Combined` over the build's producers), `delta_meets_producers`, `PathHashes::{meet, meet_earlier}`, parallel.rs `Pipeline::{unsettled, meets_known}` | the producers of output paths, written by earlier merges | **Yes**: who is first (New / Shared / conflict), the `Shared` ops, the dropped nodes, the conflict text | Merge-time only (T3): the merge checks every `Output` op against the producers; a loser's delta is rebuilt there; `PathHashes`, the unsettled-package rules and the commit-ahead barriers go away |
| B4 | engine.rs `plan_aspect_collection` / `plan_aspect_application` (inside the first dependent's prepare), `aspect_providers`, `aspect_target_identities` | an aspect application computed — actions registered, console owner, prints — by whichever dependent prepares first | Value no (a function of the base target and its dependencies); **placement yes** (its actions, owner and prints land at the first preparer) | `Aspect(AspectApplicationKey)` nodes with their own delta, merged right before the first dependent in plan order (the walk's position) |
| B5 | engine.rs `prepare_custom` (`custom.target_platform`, `ctx_surface`), `plan_aspect_application`, `commit_native_target` (genrule surface), delta.rs `Engine::remote_platforms`, parallel.rs `platform_resolved` | `Engine::platforms`: a deferred default target platform resolved by a phase-2 commit (`deferred_target_platform`), an execution platform analyzed yet | Value no (an implementation that asks gets NEEDS_TARGET_PLATFORM and is computed again with it; `remote_platforms` decides only where the delta is built); **placement yes**: the platform's tree is planned at the first asker's commit | `Platform` node edge for the value; the tree's plan entries at the first asker's merge (the ordered flush rule of S3 stays) |
| B6 | engine.rs `ensure_workspace_status_with` (via `DeltaBuilder::ensure_status`, `indexed_artifact`, a stamped genrule), delta.rs `resolve_build_info` | the workspace status planned on first need | Value no (`Artifact::workspace_status`); placement of its nodes yes | Merge-time: the first merged delta that needs it plans it (workers fall back today: 12 deltas) |
| B7 | delta.rs `SingleFlight` memos `input_groups` (tool runfiles trees), `input_memos` (memoized depset walks, keyed by the walk's address — kept alive by the process-wide flat memo) | Artifacts looked up by the first filler | Producer only (B1) | Keep (single-flight); fill from the provisional index; lowering of a contested reader at its merge |
| B8 | engine.rs `views` (`DependencyViews`), `target_identities`, `native_output_groups` (and the frozen walk's `BatchMemos`) | memos keyed by the dependency's key, filled by the first consumer | No: functions of the dependency's values; a view keeps Files only (B1's Artifacts are converted with `Artifact::file`) | (A) memos; keep single-flight |
| B9 | `console_owners`, `aquery_owner`, `note_analysis_print`, warnings, the tracker's accesses (`SharedRecord`) | writes | — | Merge-time, at the entry's position (as today) |
| B10 | `compute_target`'s repository demand (NEEDS_REPOSITORY, re-run at the commit slot) | whether a repository is fetched | Placement only | `Missing::Repo` on the lane, as in phase 1 |

**No producer choice reaches providers or views.** `Artifact` is private
to `crate::engine`; providers are frozen Starlark values, `DependencyView`,
`TargetRunfiles` and depsets are defined outside it and hold `File`s; a
`File` has no producer (`starlark_types.rs` `FileData`: path, short path,
owner, is_source, is_directory, is_symlink) and `Artifact::file` depends on
the producer's presence, never its id. The tripwire test
`engine::tests::file_names_no_producer` destructures `FileData` without
`..` (a new field fails it) and checks that two owners' Artifacts of one
shared output give the same File. The Starlark compute reads only its
snapshot (views, rule, configuration): order-free.

### Measured (`BAZEL_RS_ORDER_AUDIT=1`)

`src/engine/order_audit.rs`: hooks at the merge (`DeltaOp::Shared`, the
coordinator's `register_output`), `shared_artifacts_in`,
`dependency_view_in`, the target-platform reads, `deferred_target_platform`,
`ensure_workspace_status_with`, `plan_aspect_collection` and
`commit_custom_target`, and a scan of the planning state at the end of phase
2: a **contested reader** is a planned target (action owner) whose result
names a shared action's winning id — its nodes' generated inputs, its
shared input groups, its files to build (`dry`), its runfiles support's
artifacts — the winner itself excepted (an upper bound: a reader through the
winner's own chain is counted too). `BAZEL_RS_ORDER_AUDIT_LIST=1` lists the
winners and readers. Off: the hooks are behind one `LazyLock` flag; dumps
identical (below).

~/code `80d6724f3a` private clone, `build --nobuild //src/...` (walk; `test
--nobuild` gives the same numbers), fast release build:

| | |
|---|---|
| plan entries | 133,156 |
| shared output registrations (contested Files: a later owner's File whose Artifact names the winner) | 47,761 |
| shared actions (winners) = contested paths | 12,958 |
| owners that shared (losers) | 464 |
| action / prefix conflicts | 0 |
| **contested readers** | **836 (0.63%)**: 68 losers, 768 others |
| — through their nodes' own inputs / shared input groups / `dry` / runfiles support | 215 / 26 / 621 / 117 (only through `dry`: 621, i.e. no action of theirs reads it) |
| — references | node inputs 189,003, group inputs 2,544, dry 180,587, runfiles 73,508 |
| winners reading their own shared outputs | 5 |
| dependency views built from a contested Artifact (File kept only) | 180,824 of 1,234,986 |
| output-file label resolutions (`declared`) | 440 (401 paths), contested 0 |
| target-platform reads | 41,396 (1,363 deferred); platforms resolved by phase 2: 0 |
| workspace status planned on first need | 1 (`--nobuild`: no status nodes, 0 readers) |
| aspect applications planned inside a dependent's prepare / memo hits of other dependents | 1,777 / 64,793 |
| Starlark deltas: worker / coordinator / rebuilt because an output met a producer / workspace status | 35,885 / 2,514 / 346 / 12 |
| today's waits this removes (PERF-PARALLEL) | unsettled package 19,758, enclosing 461, enclosed 1,434, outputs 68; `Pipeline` parks ~21.7k |

Every shared action is aspect_rules_js's: npm package stores of different
packages (`.aspect_rules_js/node_modules/<pkg>`) sharing their dependencies'
symlink/copy actions, and `copy_to_bin` of one source by many targets of a
package (`//src/ts` 4,992 winners, `//src/website3` 4,523, `//src/ts/neui`
1,608, `//src/vscode/beyondwork` 881, …). The readers are the stores'
`node_modules/<pkg>` link targets (450, `dry` only), the stores (120), and
the binaries/tests/`*_runfiles`/`*_js_info_files` above them.

**Gate: met.** Contested readers 0.63% ≤ ~1%; no producer choice in
providers or views (static: type privacy + tripwire; measured: the 180,824
contested Artifacts views read reach them as Files). Every other (B) read is
value-neutral (B4–B8) or merge-time already (B3, B9).

Behaviour off: `BAZEL_RS_DUMP_ACTIONS=1` stderr (6,486,167 lines, the
elapsed-time line dropped) identical for main's installed binary
(`c4bcf177`), the branch with the audit off and on (the `ORDER-AUDIT`
lines dropped).

### T2: phase 2 as an order-free node

`Ct2(CtKey)` runs prepare + compute + delta on the pool. Its needs:
`Ct1(K)`; for every dependency edge (label, edge configuration) the `Ct2`
of the dependency (after the alias chain and delegation, as
`dependency_view_in` keys it); for an output-file edge the `Ct2` of the
generating rule in its delegated configuration; the `Ct2` of each resolved
toolchain implementation; the `Aspect` nodes of its edges' aspect
collections; `Platform` of its target platform (value only); `Pkg`/`Tgt`/
`Group` for its lookups; `Missing::Repo` for a repository. Its value: the
results its dependents read (dry, providers + keys, runfiles info,
validation, transitive repositories, the predeclared outputs' Artifacts)
and the delta (ops + prints + console owner), plus `platform_read`.

- **Reads → edges.** `PlanReads` gets a node-backed implementation (the
  needed `Ct2` values; `PlannedResults` of the frozen walk is the shape);
  `declared(config, path)` becomes the generating rule's value (B2); the
  phase-1 maps become `Ct1`/memo node reads (the pass-1 decisions from pass
  1's output, or checked at the merge).
- **The artifact index** loses its stamps (`turn`, `stamp_ahead`,
  `view_artifacts`, `ConcurrentArtifactIndex::register`'s replace-ahead):
  a `Ct2` publishes its outputs' **provisional** Artifacts (producer = its
  own action id) when its result is published; a same-label File registered
  by two owners keeps either (both are canonicalized at the merge). Source
  Artifacts are computed from the File; the status Artifacts are fixed values.
- **Native rules as delta builders.** `commit_native_target` (genrule,
  filegroup, alias, test_suite, genquery, starlark_doc_extract, platform
  providers, java_plugins_flag_alias) and `commit_native_instrumented`
  write the planning state directly; they become a
  `DeltaBuilder::native_target` emitting `Providers`, `Dry`, `RunfilesInfo`,
  a new `Validation` op, genrule/genquery/doc-extract `Output` (native
  producer), `Artifact`, `Declared` and `Node` ops — the same order as
  today's writes — so the 91k natives committed ahead on the coordinator
  (~4 s) move to the pool. Their `inputs()` check ("different artifacts map
  to the same execution path", comparing producers) runs on canonical
  producers: in the delta build when no input is provisional-shared, else at
  the merge.
- **Aspects**: `plan_aspect_collection`'s applications become `Aspect`
  nodes (their own prepare/compute/delta over the base target's `Ct2` and
  their dependencies'); the dependent reads their providers (the merged
  view is a function of node values).
- **Stays merge-time**: output registration (B3), the workspace status (B6),
  the deferred platform's tree (B5), console/owners/tracker (B9).

### T2 as built (eval-t2)

Branch `eval-t2` (main `2e929159`). Code: `parallel/frozen.rs`
(publication, native jobs, the Ct2 profile), `native_results.rs` (new),
`delta.rs` (`ProvisionalRead`, `check_reads`), `engine.rs` (the index's
provisional entries, `commit_custom_target`'s check), `parallel.rs` (the
pipeline's readiness on published results).

**Where `Ct2` runs.** In this step `Ct2(K)` is the frozen walk's job
(S3's `dispatch_frozen`: prepare + compute + delta on an analysis worker,
`BAZEL_RS_EVAL_FROZEN_PREPARES=1`), not yet an evaluator node: its prepare
reads `&Engine` (the published phase-1 maps), so it runs over the frozen
view after phase 1, where every pass-1 decision it needs
(`empty_configuration_rules`, `forced_exec`/`toolchain_implementations`,
the canonical variant, `rule_delegations`) is published. Moving it into
phase 1 needs the prepare's engine reads as node reads (a `PrepareCx` over
`Ct1`/memo values; open). What changed is its gating:

- **Readiness on results, not commits.** A Starlark entry is ready when
  each requirement (`ahead_requirements`: dependency edges after the alias
  chain / output-file generating rule, toolchain implementations) is
  committed **or published**; a worker's finished job publishes its results
  at once (`Engine::publish_ahead`): `PlannedResults::publish_delta` (the
  delta's `Providers`, `Dry`, `RunfilesInfo`, `Declared`, the transitive
  repositories) and its `Artifact` ops as **provisional** index entries
  (B1, B2). Not published: a sentinel (B10), a failed compute or a delta
  with an error, a delta not built (workspace status, B6; build-info; an
  unknown execution platform), an implementation that asked for a deferred
  target platform (B5). The merge republishes the planning state's entries
  over the provisional ones.
- **Native rules' results on the workers.** `native_results` splits the
  part of `commit_native_target` that computes a native rule's own results
  (the transitive `_validation` group, `inputs`, the platform / feature
  flag / forwarded providers, filegroup and test_suite runfiles, the
  transitive repositories) into functions of a `prepare::Lookup` and
  `PlanReads`: the commit calls them over the planning state (its output
  is unchanged: same code), a worker of the frozen walk over the published
  results (`Engine::dispatch_native`, once the rule's requirements are
  published or committed; a filegroup selecting an `output_group` reads its
  `srcs`' views there). Its results and its `inputs`' registrations are
  published like a Starlark rule's; its commit stays on the coordinator
  (reading committed state only), where `check_published_native` checks
  the published results against the committed ones (Files, provider ids —
  their values under `BAZEL_RS_VERIFY_DELTA` and in debug builds —,
  runfiles, validation, repositories; a difference is an internal error
  naming `BAZEL_RS_EVAL_NO_PUBLISH=1`). Not on the workers: genrule,
  genquery, starlark_doc_extract (outputs: their commit registers
  producers), java_plugins_flag_alias, package_group, coverage, cquery;
  their dependents wait for their commit.
- **Provisional reads (B1, B7).** A provisional entry is visible to later
  plan indices, not to its publisher's own builds (a rebuild registers it
  again), and only a merge's registration replaces it (a different
  canonical artifact — a shared output's loser naming the winner — is kept
  as `superseded` for re-registrations of the stale copy; so is a later
  sharer's published artifact when an earlier entry registered the File
  first, merged or published — its readers' prepares register copies of
  it). A worker build's own output that another sharer registered first
  still names the build's own action (`DeltaBuilder::register_output` sees
  only the build's producers): the shared output's loser, decided and
  rewritten at the merge; only the build's own registrations are held to
  one artifact. These two were the debug-only `re-registered with a
  different artifact` panics of the frozen-everywhere suite's
  corpus_parity5 (two configurations sharing an output root; 5 of 16 runs
  on main; the index's entries are unchanged, so release builds behave as
  before). Tests `engine::tests::a_later_sharers_published_copy_is_superseded`,
  `delta::tests::a_worker_builds_shared_output_is_not_a_second_artifact`. A worker's
  delta records every read of a provisional entry and every generated File
  it found unregistered (`TargetDelta::reads`); the tool runfiles groups
  and shared input runs keep their fill's reads (users inherit them; a
  value whose reads are stale is dropped and filled again). At the merge
  `check_reads` compares them with the index: stale → the delta is rebuilt
  there from a recompute (`provisional_stale`, the contested readers of
  §8); a commit ahead of its turn waits until the publishers merged
  (`provisional_pending`, parked on the publisher) and until what it became
  ready on is committed (`provisional_dependency`), so a coordinator build
  never reads a provisional entry. Producers stay merge-time (B3:
  `delta_meets_producers` and the recompute, unchanged).
- **Bounds.** The pipeline's horizon (4,096 entries past the turn) and
  held bound (768 entries prepared ahead) stay the defaults (memory);
  `BAZEL_RS_T2_HORIZON` / `BAZEL_RS_T2_HELD` (hidden) widen them.
- `BAZEL_RS_TIMING=1`: `PERF-PARALLEL ct2` (the Ct2 completion profile:
  when each job finished relative to its walk's start, when its turn came,
  the lag), `PERF-PARALLEL provisional published= natives= stale_rebuilt=
  with_reads= memo_refilled=`.

**Review fixes (eval-t3, first part).** Silent-divergence holes of the
provisional index, each with a unit test (two same-path owners, late
publication):

- A published result makes only its **predeclared** outputs visible as
  `declared` (`DeltaOp::Declared::predeclared`): a same-package sharer of
  the generating rule's action (rules_js `copy_to_bin`) publishing after it
  no longer hands readers of the output-file label its own Artifact.
- A **source** File read as missing is recorded too, and a late
  publication by an earlier entry lowers the stamp of an occupied
  producer-less entry (as that entry's merge would); `check_reads` reads
  the entry now (`current`, provisional included: no `reader - 1`
  off-by-one) and treats a read entry stamped at or after the reader
  (inherited from a memo a later entry filled) as stale.
- A worker prepare's registration never chooses a producer: it inserts or
  flips an entry only for a producer-less artifact, never replaces a
  canonical later-stamped entry with another artifact; a vacant generated
  File there is an internal error in debug builds and under
  `BAZEL_RS_VERIFY_ARTIFACTS`.
- `check_published` at every published key's successful commit, Starlark
  rules too: files to build, provider ids and keys, runfiles
  (`TargetRunfiles::same_published`: identity, else each set's contents),
  validation and repositories (natives); provider values by identity, else
  by repr — always for an alias, in debug builds and under
  `BAZEL_RS_VERIFY_DELTA` otherwise.
- A successful frozen walk fails with an internal error if an index entry
  is still provisional (one scan).
- A worker's memo fill that resolved a File through its own unpublished
  registrations (recording no read) is dropped from the memo after its use.

### T3: the plan-ordered merge buffer

Deltas land in a buffer by plan index in completion order; the cursor
merges the next one as soon as it is present (`merge_ops`, batches split
over 2–3 threads where nothing reads between, §6). At each merge:

1. **Producers** (exact, as today): each `Output` op checked against the
   build's producers. A conflict is the build's error at that position
   (**fail-fast stop**: the evaluator switches to frontier-only — the
   existing `first_error` mode —, the buffer beyond is dropped; with
   `--keep_going` recorded and continued). A `Shared` registration makes the
   delta a **loser**: it is rebuilt here from its kept `AnalysisResult`
   (no Starlark re-run; today's `meets_producer` path recomputes, 346 on
   ~/code, ~1 s): shared actions plan no node, its outputs' Artifacts name
   the winner, `Declared` keeps the winner's entry unless predeclared; and
   the **alias map** records `loser action id → winner id`.
2. **Contested readers**: a delta lists the foreign action ids its
   Artifacts name (built with it, a few per delta); if one is in the alias
   map, its lowering and native input checks run here on canonical ids
   (the delta is rebuilt from its kept result, or its `Node`/`Dry`/
   `RunfilesNodes` ops rewritten through the map when it has no
   producer-comparing check). **No cascade**: the rewrite changes only that
   delta's Artifacts; its dependents computed from Files (providers, views)
   are unaffected, and their own Artifacts are canonicalized at their own
   merge — later in plan order (postorder), when every alias of their inputs
   is known (the winner precedes the loser, the loser precedes its readers).
   ~/code: ≤ 836 + 464 entries (≤ 1%).
3. Effects at the position: prints, console owners, aquery owners, tracker,
   the workspace status on first need, an aspect application's delta before
   its first dependent, the deferred platform's tree.

**Buffer cap and boost**: unmerged deltas ≤ 16,384 (§1); beyond it only the
cursor's missing entries and what they need run (`Evaluator::boost` on the
cursor's `Ct2` and, transitively, its waits; deferred nodes otherwise).

### T3 as built (eval-t3)

Branch `eval-t3`. Code: `parallel/buffer.rs` (new), `parallel/frozen.rs`
(the jobs as functions of the frozen view, genrule results, the results
kept across walks), `engine.rs` (`Shared`), `eval/verify.rs`
(`fork_frozen`), `lowering.rs`.

**The merge buffer** replaces the pipeline in a frozen walk (every eval
pass-2 walk of ≥ 2,048 entries; `BAZEL_RS_EVAL_FROZEN_PREPARES=0` off,
`=all` every walk; `BAZEL_RS_EVAL_NO_BUFFER=1` the T2 pipeline):

- **Classification on the workers**, 64 entries per job, for the window
  ahead of the cursor (16,384, `BAZEL_RS_T3_WINDOW`; 262,144 since task B): a Starlark rule's
  requirements (`ahead_requirements` over the frozen view: dependency edges
  after the alias chain, output files' generating rules — looked up in the
  frozen packages —, resolved toolchains), a native rule's whose results a
  worker computes (`publishes_native`, now including genrules: their
  outputs, declarations and data runfiles); attribute-aspect rules,
  package groups and coverage natives are the cursor's at their turn.
- **Dispatch on publication**: an entry whose requirements all have
  results (published by a worker or committed) is queued; its job (a
  Starlark rule's prepare + compute + delta, a native rule's results)
  publishes its own results and readies its dependents (`Board::mark`).
  The queue takes the lowest plan index first.
- **Per-entry stage** (idle, classifying, queued, running, done, claimed):
  the cursor takes a done job, waits for a running one, runs a queued one
  itself (`stolen`), and prepares an idle one at its turn (`buffered_at_turn`:
  prepare + compute there, as the walk).
- **The cursor only merges**: `commit_turn` (the producers' exact check;
  a delta meeting a producer, or with stale provisional reads, is rebuilt
  there — from the kept analysis result when the worker left it, else
  computed again), the pass-2 ops at their positions, the effects the
  jobs held (console, observations, roots) applied in plan order. A plain
  native rule whose results a worker published is merged from them
  (`merge_published_native`: artifacts resolved through the index, the
  published files to build reused when no producer changed;
  `BAZEL_RS_VERIFY_DELTA` / `BAZEL_RS_VERIFY_AHEAD` /
  `BAZEL_RS_T3_NATIVE_COMMIT=1` commit instead, checking them; `--profile`
  did until eval-profile). The first
  error in plan order stops the walk (fail fast; later finished jobs held
  their effects: dropped; a worker's panic is raised at its turn).
- **Declarations**: a merge republishes a declaration only as an
  output-file target's when it is one (`frozen::predeclared`): another
  target's earlier declaration of the path no longer hides the generating
  rule's published one (`shared_actions` `write_output_first`, reachable
  under T2's frozen walks too).
- What the buffer makes unnecessary in the eval path: commit-ahead
  classification and retries (`Pipeline::unsettled`, barriers, parks),
  Starlark at the turn, the turn-stamped prepares (merges are at the turn).
  The walk keeps the pipeline unchanged.

**The frozen view without a fork**: the phase-1 tables the workers read
are `Shared<T>` (an `Arc`, copied on the first write while shared:
`Arc::make_mut`), as are the configured nodes; `fork_frozen` shares them
and leaves out phase 2's own tables (console owners, action executions,
warnings, errors, BEP groups, run plans). The committed results
(`PlannedResults`) are kept in the planning state from one frozen walk to
the next (each catches up with what was committed since), and a finished
walk's view memos keep no `view_artifacts` (every entry merged). Freezing
took 0.35 s + 0.94 s and ~0.6 GB on ~/code; now ~0 s and ~0 MB.
`PERF-SHARED copies` (`BAZEL_RS_TIMING`) names the tables a write copied
(`walk:` during a frozen walk).

**Scheduling**: 8 workers for frozen walks (the cursor bounds the walk;
48 workers gave the same walk time and +0.35 GB of concurrent computes),
`--loading_phase_threads / 3` lowering workers (4–16; the op positions
drain the lowerings: hooks 1.85 → 0.35 s).

**Diagnostics** (`BAZEL_RS_TIMING=1`): `PERF-PARALLEL buffer` (classified
by kind, dispatched, stolen, cursor waits and µs, at-turn entries, fast
natives), `buffer at_turn` (by why and rule class), `buffer classified_turn`,
`buffer cursor` (the cursor's time at each tenth of each walk, also as
`PERF … pass2.cursor` marks with the RSS), the coordinator split's
`cursor_claim`, `merge_starlark`, `merge_native`, `at_turn`, `fast_native`.
`BAZEL_RS_T3_DEBUG=1`: the 40 slowest cursor steps per walk with the chain
of what readied each entry.

**Measured** (2026-11-09, ~/code `80d6724f3a` private clone, LTO release,
warm repositories, `BAZEL_RS_SNAPSHOT=off`, `build --nobuild //src/...`,
default threads, alternating runs, host load 10–19):

| | main eval | main eval, frozen + T2 wide bounds | T3 eval (default) | main walk | T3 walk |
|---|---|---|---|---|---|
| plan.start → phase 1 done | 36.6 / 34.1 s | 30.4 s | 24.9 / 24.1 s | 35.2 s | 35.0 s |
| phase 2 done (process time) | 45.2 / 42.5 s | 37.5 s | 31.0 / 29.6 s | 43.2 s | 42.8 s |
| wall | 47.6 / 44.7 s | 39.9 s | 33.4 / 32.0 s | 45.4 s | 45.1 s |
| CPU (user+sys) | 175 / 188 s | 207 s | 186 / 192 s | 135 s | 131 s |
| max RSS | 9.69 / 9.63 GB | 10.71 GB | 9.94 / 9.94 GB | 8.93 GB | 8.89 GB |

The big deferred walk (96,694 entries) takes 9.9 s on the cursor (T2:
16.6 s): the Ct2s are published at p50 2.4 s / p99 8.4 s, the cursor's
time at each tenth 1.5/3.3/3.5/4.3/4.5/4.6/5.8/8.4/9.1 s. Of its ~10 s:
waits for a running job 3.9 s (chains through entries the cursor
commits: attribute-aspect rules — rust_clippy / rustfmt_test 2.5 s at
their turn —, unpublished filegroups, rules_js npm stores whose deltas
meet a shared action's producer and so publish nothing), Starlark merges
2.1 s (of it ~1.1 s rebuilding 439 such deltas from their kept analysis),
native merges 1.9 s + 0.5 s published natives, publication 1.0 s.

Identical output: the action dump (6,486,165 lines) of `build` and `test
--nobuild //src/...` for main's walk, T3 eval and T3 walk;
`BAZEL_RS_VERIFY_DELTA=1 BAZEL_RS_VERIFY_ARTIFACTS=1` clean (38,070 worker
deltas verified); `BAZEL_RS_EVAL_VERIFY=1` clean on `build`, `test
--nobuild` and `affected --base=HEAD^`. Suites (ptest): walk 3735/3735, eval
3736/3736; frozen walks everywhere (`BAZEL_RS_DEFAULT_EVAL_FROZEN_PREPARES=all`,
also with `BAZEL_RS_EVAL_RESTARTS=7`) 3730/3736 — the six are the
pipeline's instrumentation expectations (`plan_timings` stage coverage,
`parallel_rule_implementations`' commit-ahead and shared-prepare counters),
not output. `tests/eval_buffer.rs`: shared outputs and a conflict where the
loser finishes first, a reader of the loser; an output-file label whose
path another target declared first; a fail-fast error mid-plan with the
later entries finished; prints across buffered merges — each at 2/8/32
threads, with jitter, restarts, a window of 3 and `BAZEL_RS_VERIFY_DELTA`.

**Not done**: the 2–3-thread split of a batched merge (merges are one at
a time at the cursor; natives are interleaved with Starlark deltas, so a
batch without reads in between is short); contested readers rewritten
through an alias map instead of rebuilt (publishing a loser's delta made
~540 readers stale at their merge: +6 s, so a delta meeting a producer
publishes nothing and is rebuilt from its kept analysis); attribute
aspects and package groups as jobs; `Aspect` nodes (T2c).

### T3, round 2 (eval-t3, after the review)

- **Memory** (~/code peak 9.94 → 9.36–9.37 GB, same host): phase 1's
  evaluator graph and the speculations' scratch engine are dropped before
  the deferred walks; jemalloc's dirty pages are purged
  (`alloc_arena::purge`, `arena.<all>.purge`) once they are freed and
  after phase 1's structures go; a published delta sharing an output keeps
  only what its merge's rebuild needs.
- **Native rules' sources**: a native rule's worker resolves the declared
  source files its lookups miss (`SharedPrepare::resolve_sources`: the
  package's declared inputs, `source_target_in` without the memo), the
  lookups' records (memoized path, missing files, source directories)
  applied at its merge; the 11 large filegroups that published nothing
  (python runtimes, `npm_files`, pip `:srcs`) now publish and merge as
  published (`native_unpublished` 11 → 0, native merges 1.9 → 0.9 s).
- **Shared outputs**: a delta whose output path an earlier entry computed
  or registered (`SharedView::meets_earlier`) is built anyway and its
  results published, its shared outputs naming the earlier entry's
  artifact (the index's: `PlannedResults::publish_shared`; none registered
  yet → unpublished as before); its analysis result, runfiles support and
  outputs check are kept and the delta dropped, so its merge rebuilds it
  from them as before (no implementation run). Its dependents no longer
  wait for its merge.
- Not done: attribute-aspect rules (rust_clippy, rustfmt_test: ~2.7 s at
  their turn) as worker jobs — their prepare applies aspects over the
  dependency tree, writing the planning state (the `Aspect` nodes of T2c);
  the 2–3-thread merge split. The cursor's remaining waits (~5 s) are
  chains of computes readied by their last dependency (each link a
  compute's latency) and long single computes started late by the
  lowest-index-first queue.

### T3, round 3 (eval-t3): scheduling, natives, aspects

- **Critical-path scheduling**: every entry is classified when the walk
  starts; its job is queued `BAZEL_RS_T3_CHAIN_WEIGHT` (256) entries
  earlier per Starlark implementation in its longest chain of dependents;
  ready entries beyond the window are parked until the cursor reaches
  them. Neutral on ~/code (the remaining waits are not queue order).
- **Natives**: a worker resolves each source file once per job, reading
  the engine's directory probes and one link policy per repository
  (`source_target_with`; `RepositorySet::link_policy` canonicalized the
  store per symlinked source, 2–9 ms each).
- **Action keys** hash the inputs in content-defined blocks, a memoized
  depset walk's blocks once (`shared_actions::MemoBlocks`): the same key
  with or without the memo; rules_python's PyCompile action per source no
  longer hashes the runtime's 1.6k files each.
- **Attribute aspects at their turn** (`parallel/aspects.rs`): a Starlark
  rule with attribute aspects (rules_rust's clippy, rustfmt) stays at its
  turn, but before its prepare the coordinator walks its aspect-applied
  edges *dry* — `Engine::plan_aspect_dependency`'s recursion building
  each application's `AspectApplication`, which is queued as a job
  instead of analyzed (`PENDING` up the walk; siblings walked on). The
  jobs run on the walk's workers and the cursor, isolated like a
  compute; as each finishes, the dependencies that waited for nothing
  else are walked again (an analyzed application's providers stand for its
  result, a planned dependency is walked once per turn). Nothing commits
  while dry (no aspect memo, action, print). The prepare then replays: each
  application takes its analysis from the table and commits in the
  sequential order (first-wins and the aspect memo unchanged: the memo is
  filled by the prepare only). An analysis that failed, panicked or had
  effects is redone by the prepare at its point. Aspects whose analyses
  are cheap (< 1 ms on average) are analyzed inline in the dry walk, and a
  turn whose aspects are all cheap is not prefetched. `BAZEL_RS_T3_ASPECTS=0`
  turns it off; `BAZEL_RS_VERIFY_DELTA=1` analyzes every replayed
  application again and compares; `PERF-PARALLEL aspects`. ~/code: clippy
  turns 1.6 → 0.53 s, rustfmt 1.0 → 1.1 s, the big walk's cursor 9.5 →
  8.5 s.
- Not done: a full `Aspect` node (applications off the coordinator's
  planning walk altogether); `RegisteredAction.inputs` sharing the
  memoized walk (about 33 µs per PyCompile action cloning 1.6k `Arc`s;
  ~60 readers of `inputs`).

### Phase 1, measured and cut (eval-phase1)

Branch `eval-phase1`. "Phase 1 proper" below is plan.start →
`plan.eval_graph_dropped` (the evaluation, before the deferred walks of
pass 2, which are T3's).

**Instrument: `BAZEL_RS_EVAL_TIMELINE=1`** (`src/eval_timeline.rs`;
diagnostics only, off by default): marks with the process CPU since the
previous mark (rounds, each requested target's evaluation and
linearization, every pass-2 walk, assist rounds, slow sequential attempts
≥ 20 ms, slow pool attempts ≥ 50 ms, slow lane fetches, probe waits ≥
50 ms), the cores in use per 250 ms, the graph's queued/running/waiting
counts per 100 ms (serving), the pool attempts' self time by kind per
250 ms, the sequential pass's attempts by cause (the node's state before:
fresh, waiting on a node — with the chain of first unfinished
dependencies to what blocks it —, left by the pool with the sentinel's
subject, queued, a lane blocker) and by root cause (a fresh node inherits
its parent's), occupancy of the speculations, the scratch engines, `.bzl`
claim, probe-claim and speculation waits, and the coordinator lock's
contended waits by call site. `BAZEL_RS_EVAL_WATCHDOG=1` prints every 5 s
what the sequential pass waits for, the running nodes and what each
thread blocks on (it found the deadlocks below).

**Where phase 1's ~13–15 s went** (main `ce83252b`, ~/code `//src/...`,
warm, snapshots off, 48 threads; plan.start-relative):

| Span | Time | What |
|---|---|---|
| round 1 | 0–0.48 s | 14.7k of 461.6k nodes; everything else waits for `RegToolchains`, which waits for `Pkg(@rules_java++toolchains+local_jdk)` (a local rule calling `execute()`: left to the sequential pass) |
| requested #0's sequential pass | 0.48–2.48 s | 17,246 attempts on one core: local_jdk 0.1 s, then the woken 1,587 CT1s' subtrees inline (`Pkg` fresh 769 attempts 2.5 s self, CT1 fresh 9.3k 0.9 s, Tgt 24k 0.3 s) |
| round 2 | 2.48–6.05 s | 307k nodes, 54 core-s; cores 20–35, then 5–15 for the last ~1.5 s |
| later sequential passes | ~2.4 s | #8 0.6 s (2.3k attempts), #148 1.5 s (29.8k), #1023 0.5 s, small ones; root causes: `RegToolchains` woken subtrees, `apt`/`go_deps`/`pnpm`/`i` extension sentinels on `Tgt` lookups (left by the pool), pool waiters woken by inline completions |
| later rounds | ~1.4 s | 69k, 7.5k, 1.4k, 7.4k nodes |
| linearization | ~4.6 s | pass 1 2.6 s (5.9 M events), tape 0.5 s, publication 0.7 s, the new-platform ordered walks 0.9 s; serial, between rounds (the pool idle) |

CPU: ~1 core in use outside the rounds (≈ 8 of the ~15 s). The sequential
pass's own work that the pool could not do was small (1 `Pkg` left by
the pool, 0.1 s; 8 `Tgt`s): the rest was its depth-first runs of fresh
or woken subtrees, plus pass 1.

**What changed** (in order of the measured gain):

1. **The pool serves beside the sequential pass** (`Evaluator::serve`,
   `BAZEL_RS_EVAL_NO_SERVE=1` falls back to rounds): after round 1 the
   pool's coordinator runs on a thread of its own and never stops at
   quiescence; the sequential pass (this thread, marked
   `loading::set_sequential`: its attempts are the sequential pass's
   whatever `Loading::pooled` says, `Loading::pooled_here`) claims nodes
   by CAS (`claim_inline`) and waits while the pool makes progress on
   what it needs (`pool_progresses`: the chain of first unfinished
   dependencies reaches a queued or pool-running node, or a lane
   blocker); a fresh CT1/Pkg/Transition/Platform/registration node is
   handed to the pool first; the end of the waited chain is boosted.
   Inline completions schedule their waiters at once; an inline attempt
   that parks registers as its dependencies' waiter
   (`park_inline_on_nodes`); a back edge is a node on this thread's
   `INLINE_STACK`, not any running node. Repository demands stay on the
   sequential thread (`lane_work`: the serving coordinator queues them).
   While waiting, the sequential thread linearizes (`Bodies::idle`, in
   steps of 20k pass-1 events, the coordinator released in between).
   The sequential pass hints its edges (and a registration's toolchains)
   to the pool. Round 1 stays a round (its lane's writes are where the
   walk's are).
2. **Pass 1** 2.6 → 1.5 s: the hot loop reads a node's events without
   its value (`Transcripts::events`), keys by reference, events by
   reference (cloned only into the tape), Fx hash maps, no keep-going
   edges (`Options::no_edges`).
3. **The coordinator's lock off the pool's paths**: a `Flush` marks
   `Phase1Bodies::saw_flush` (an atomic; it took the lock: 28 s of
   threads blocked), a speculated FeatureFlagInfo is checked through the
   inbox, the planned-providers check uses `try_coord`; a speculation
   takes its subtree and the store's new packages/memos/CT1 values under
   the lock and publishes them into its scratch engine after it
   (packages by insertion order, not a scan of all).
4. **Speculations on 2 scratch engines** (`BAZEL_RS_EVAL_SCRATCHES`).
5. Smaller: toolchain implementations published incrementally.
6. With `BAZEL_RS_EVAL_NO_SERVE=1` (rounds between requested targets),
   the sequential pass hands what inline completions woke to the pool
   once ≥ 8 are woken (an *assist round*, `BAZEL_RS_EVAL_ASSIST_WOKEN`,
   `BAZEL_RS_EVAL_NO_ASSIST=1`), and the coordinator linearizes while a
   round runs (`BAZEL_RS_EVAL_NO_IDLE_LINEARIZE=1`): phase 1 proper
   ~11–13.8 s there.

**Fixes found on the way** (latent before, exposed by the concurrency):
released transcripts were freed after *any* walk (a deferred segment's
nodes too: a speculation then failed on "a transcript of the subtree was
freed"; now `free_released(walked)`); a speculation's progress counters
were restored to a snapshot (racing the tape's package commits: "10244
packages loaded"; now `progress::uncounted` per thread); a rerun's start
on a pool thread removed the abandoned attempt's events from the store
before the rerun finished, so pass 1, inside that memo's partly replayed
transcript, saw no transcript and ended the memo there (a
`RegToolchains` memo lost ~3.5k plan entries in ~1 of 4 runs: "129636
targets configured"); now the carry stays until the rerun finishes or
stops, and pass 1 waits for a vanished transcript before the end.
Deadlocks found with the watchdog and fixed: an inline attempt's rerun
re-claiming its own node; an inline park without waiter registrations;
a timeline mark taking the coordinator's lock under the timeline's lock;
a registration-package hint whose module-graph resolution waited for a
demand on the coordinator (removed).

**Measured** (2026-11-10, ~/code `80d6724f3a` private clone, LTO release
of main `2c7c1a64` and of the branch rebased on it, warm, snapshots off,
`build --nobuild //src/...`, default threads, alternating, host load
10–13):

| | main | eval-phase1 |
|---|---|---|
| phase 1 proper (plan.start → graph dropped) | 18.1 / 15.1 / 15.4 s | 9.5 / 9.5 / 8.7 s |
| plan.start → phase 1 done | 28.5 / 26.1 / 26.4 s | 20.2 / 20.6 / 19.6 s |
| `INFO: Elapsed time` | 37.6 / 34.0 / 34.1 s | 28.0 / 28.3 / 28.3 s |
| max RSS | 9.3–9.5 GB | 9.2–9.3 GB |

Byte-identical: `BAZEL_RS_DUMP_ACTIONS` stderr of `build` and `test
--nobuild` (6,486,165 lines; walk = branch eval), `affected --base=HEAD^`
(737 of 802); `BAZEL_RS_EVAL_VERIFY=1` clean on `build`, `test --nobuild`
and `affected`; `MODULE.bazel.lock` (native), the hidden lockfile and the
snapshot recording (520,171 records) identical between main's walk and the
branch's eval. Suites: eval default (`BAZEL_RS_DEFAULT_ANALYSIS=eval`)
3738/3738, also with `BAZEL_RS_EVAL_RESTARTS=7`.

**What remains of phase 1 proper (~9 s)** (the final timeline):
round 1 0.3 s; requested #0 until 4.4 s — the zig toolchain's
`Pkg(@hermetic_cc_toolchain++toolchains+zig_config)` loads for 0.6–0.9 s
on one thread on `RegToolchains`' path, local_jdk 0.1 s, go_deps probe
claims (up to 18 threads wait for one repository's warm-reuse probe,
~8 s of thread time), speculations serialized on their subtree replay
under the coordinator's lock (~3–4 s of waits); 4.4–9.3 s: the
sequential pass reaches what the pool left (`Tgt` lookups whose
extension group is not prepared: `apt`, `go_deps`, `pnpm`, `i`; ~6–8k
nodes wait for it) while linearizing (pass 1 1.4 s, tape 0.5 s,
publication 0.7 s — mostly `publish_ct1`'s map inserts and the `Shared`
tables copied after each ordered walk —, the ordered new-platform walks
0.9 s), on one core. Next, in order: (a) `Tgt`/`Src` nodes adopting a
finished extension speculation as `Pkg` loads do (repository-side; needs
review) so the pool does not wait for the sequential pass; (b) the
publication without copying the shared tables (fewer ordered walks, or
publication batched before a walk); (c) the subtree replay of a
speculation outside the coordinator's lock (a store readable
concurrently); (d) warm-reuse probes of a repository's tree started
ahead (go_deps); (e) `local_jdk` executed ahead when its `execute()`
calls are known read-only.

**After the review of 5d835ab4** (four fixes, each its own commit):
(1) the internal error of a speculated flag, a rerun or an extension
adoption that differs is sticky in the store (`Coord::sticky_mismatch`):
the idle steps, a sequential attempt's begin and the stepped
linearization drop their result, and the error was taken with it; now
every later linearization and the end of phase 1 fail with it (hook
`BAZEL_RS_EVAL_TEST_FLAG_MISMATCH=1`, test in `eval_csmatch`). (2) An
extension group's adoption by a pool load against the group's eviction
when the sequential thread prepares it otherwise: adopting loads count
themselves in flight per group until the load ends (`GroupFlight`); the
eviction marks the group dropped under the adoption locks (no
`eval_used` fast path), adoption re-checks the mark, and an adopter in
flight at the drop is the adoption-mismatch internal error. (3) A
platform memo is published at the first flush after the tape's first
use of it (held in `Linearizer::held_platforms` until then; the rest at
phase 1's end), not at the first flush after the pool finished it: the
walk's segment before that use saw the platform deferred. The
new-platform walks are now order-invariant
(`BAZEL_RS_EVAL_PLATFORM_LOG=1` logs each publication's flush; the same
51 publications at the same flushes on ~/code in every run, also under
`BAZEL_RS_EVAL_RESTARTS=3` with `BAZEL_RS_EVAL_JITTER=100`; test in
`eval_pass2`). Its cost: ~/code's pass 2 is now always "new platform 27,
walks 51 (112,246 entries)" (before: 5–6 new-platform walks, 9–16 walks,
~22k entries, by timing: the pool's early platforms hid the new ones);
the ordered walks run on the sequential thread inside phase 1, so phase 1
proper is 23.5–23.7 s (was 9.8–10.2 s), flush phase 2 15.0–15.4 s (was
11.0–11.3 s), phase 1 done at 24.4–24.6 s (was 20.4–21.0 s), elapsed
32.8–33.2 s (was 28.9–29.5 s), RSS 9.4–9.5 GB. Getting this back means
deferring a new platform's flush instead of walking at once (the
platform published as an effect at its position in the deferred walk),
which is pass 2's deferral (the deferred walks' area). Rebased on T3
round 3 (642cbd8a): phase 1 proper 22.0–22.7 s, phase 1 done 23.0–23.6 s,
elapsed 31.4–31.8 s, RSS 9.4–9.5 GB.

**Step 1 (repository side, separate commit for review): lookups adopt.**
A `Tgt` lookup on the pool whose source-file part (`source_target_with`
→ `root()`) needs an extension group not prepared yet raised a sentinel
and went to the sequential pass (~/code: 4,765, the `go_deps`, `apt`,
`pnpm`, `i`, `protoc` repositories) although the package's own pool
load had adopted that group's speculative preparation. Such a lookup now
adopts the groups the load of the very package value it read adopted
(`PkgValue::adopted_groups`, `EvalAdoption::start_limited`; a debug
assertion checks the subset), and no other. A lookup records no group
itself: it has no replay point of its own (its events are its user's),
and the groups are among that load's roots. Their commit stays the
load's: where the tape replays the `Pkg` (the lookup's user replays
`MemoUse(Pkg)` before it reads the target), and the commit's check
(`check_eval_group`) still fails closed when the walk prepares the group
otherwise; the lookup counts in flight for the eviction check as a load
does. ~/code: repository sentinels 4,765 → 0, output identical (dump,
platform publications). No suite fixture leaves such a lookup to the
sequential pass (their groups are committed before the lookups run), so
the change has no regression test of its own. (4) The serving
sequential pass's wait is bounded by progress: no node completed and no
repository fetched for 300 s (`BAZEL_RS_EVAL_SERVE_STALL_SECS`) is an
internal error naming `BAZEL_RS_EVAL_NO_SERVE=1` (a cycle of a `.bzl`
claim, a demand and a speculation the claim waits' own detection does
not see); a waiting claim whose dependencies are all done is taken over
(a park without waiter registrations no longer spins). No suite test
reaches the serving wait (the test workspaces finish in round 1). A
debug assertion checks that a pool thread's root commits write nothing;
the suggested one on pass 1's blocker after a begin does not hold for
cycles (pass 1 waits for `cycle_b`, parked on `cycle_a`, while `cycle_a`
begins again with its back edge answered), so it is not kept.
The sticky mismatch surfaced two reruns that differ in the suites
(`test_flags` `early_planned_flag_keys…`, `toolchains`
`registration_pattern_errors…`, eval default): an attempt abandoned
after a flush whose phase 2 fails (or past pass 1's stop) reruns with
the error where it emitted a `MemoUse`; pass 1 never replayed those
events (it stops at the failure). So a mismatch fails a build that would
succeed, and a build the walk fails keeps the walk's error.

### Genuine parity, task A: the sweep (eval-t3)

Design: `plans/genuine-parity-design.md` (workers do the heavy work in any
order; every position-dependent decision is a function of plan order and
the delta's own ops). What is built (`src/engine/sweep.rs`,
`BAZEL_RS_EVAL_SWEEP`, on; `=0` keeps the T3 cursor's rebuilds):

- **Losers are not built again.** A worker's delta always names its own
  actions (a shared output's loser publishes its results with its own
  action ids when the winner's artifact is not known yet, instead of
  publishing nothing). At its merge, `localize` replays the walk's output
  registration over the build's producers — `check_output` per `Output`
  op in order: New / Shared (winner and its stamp), the partial-share rule
  (every output of an action as its first), any conflict — and turns each
  shared action into the walk's: its `Output` ops `Shared`, its
  declarations `replace` only when predeclared, its node, execution,
  build-info and listing marker dropped, its id mapped to the winner's. An
  error, a failed output, a conflict, a partial share or a sharing inside
  the delta is built again as before (its exact text and partial state).
- **Contested readers are not built again.** `read_aliases` checks a
  delta's recorded index reads at its merge: a read that differs from the
  index's canonical entry now *only in its producer id* (same output
  index, every other field equal, stamped before the reader) maps that id
  to the canonical one; any other difference (a File read as missing that
  is registered now, a still-provisional entry that differs) is built again.
  A read once found canonical is remembered by its artifact's identity
  (`ActionPlanning::canonical_reads`: canonical entries never change and
  readers merge in plan order), so the memoized depset walks' reads every
  PyCompile delta inherits are checked once.
- **The rewrite** (`rewrite`): every Artifact naming a mapped id names the
  canonical one (its output index kept: a shared action shares every
  output, in order), each once by identity — `Artifact`, `Declared`,
  `Dry`, `RunfilesNodes` —, and so does every generated input of the
  delta's nodes and shared input groups (each `Arc<InputGroup>` once, by
  pointer). A lowering in flight becomes `DeltaOp::Rewritten`: where it is
  placed, a shared action's product is dropped and another's rewritten (a
  listed action's nodes after the placement builds them). Nothing else of
  a node depends on a producer id (inputs at one exec path are one input
  by producer class, dbb5be3c). Dependents are not touched: providers and
  views hold Files.
- **Hooks**: `BAZEL_RS_PARITY_VERIFY=1` builds every rewritten delta again
  as the T3 cursor does (from the kept analysis, else computed again) and
  compares op for op (lowerings as placed, groups by content), and at each
  walk's end checks that every generated input of every node, every file to
  build and runfiles artifact names a planned action (no unaliased loser id
  is left); `BAZEL_RS_PARITY_REVERSE=1` runs the ready job latest in plan
  order first. `tests/eval_buffer.rs` runs both at 1/2/8/32 threads with
  jitter and restarts, and `BAZEL_RS_EVAL_SWEEP=0`.
- **Workers**: 16 for frozen walks (8 with the sweep off).
- `BAZEL_RS_TIMING`: `PERF-PARALLEL sweep` (readers, losers, fallbacks,
  verified, artifacts rewritten, the time of each step),
  `PERF-PARALLEL buffer cursor … last_job=` (when the walk's last job
  ended).

Not built (the rest of task A): the cursor itself — claims, waits,
steals, the per-entry stages and at-turn entries stay; output registration
is replayed at the cursor's merge rather than in a separate sweep; no
per-entry result slots (the published results stay `PlannedResults`).

**Measured** (2026-11-10, ~/code `80d6724f3a` private clone, LTO release,
warm, snapshots off, `build --nobuild //src/...`, alternating, host load
6–9):

| | main dbb5be3c | sweep, 8 workers | sweep, 16 workers |
|---|---|---|---|
| `INFO: Elapsed time` | 25.7 / 26.2 s | 24.3 / 24.1 s | 23.3 s (12: 23.9 s, 24: 22.9 s) |
| big deferred walk (119k entries) | 9.2–9.4 s | 8.7 s | 8.2–8.4 s |
| cursor `merge_starlark` | 2.2–2.6 s | 1.4 s | 1.4 s |
| deltas built again at the merge | 432 losers + ~170 stale | 0 (734 rewritten: 464 losers, ~270 readers; 0 fallbacks) | 0 |
| max RSS | 9.2 GB | 9.3–9.4 GB | 9.8 GB (24: 10.0 GB) |

**Memory** (8 → 16 workers: 9.3–9.4 → 9.7–9.8 GB; main 9.2 GB): mostly
the 16 workers' computes in flight. The rest: the kept analysis results of
the deltas that meet an earlier entry's outputs (kept only for those,
~430 on ~/code, for a fallback rebuild), the rewritten Artifacts (~70k)
and the per-delta copies of the shared input groups a rewrite touches
(the memo's own value is refilled by later users), and
`canonical_reads` (one artifact handle per provisional read found
canonical, for the planning run).

**After the review of 19223aae**: a shared action's lowering is dropped
at the rewrite (the lowering op carries its action id), so a failure only
its lowering finds no longer fails the build (`BAZEL_RS_LOWERING_FAIL`
test) and is not waited for; the sweep needs the merge buffer
(`BAZEL_RS_EVAL_NO_BUFFER=1` is the T2 pipeline, whose builds ahead of
their turn record no reads); the walk-end scan also covers the index's
entries, the declarations, the execution table and the source inputs;
debug builds and `PARITY_VERIFY` assert no alias chain and no mapped or
dropped id left in a rewritten delta or a placed node.

The rewrites cost 0.3 s on the cursor (reads 0.1 s, replay 0.09 s,
rewrite 0.11 s) where the rebuilds cost ~1.3 s. The walk still ends with its
last job (`last_job` within 0.3 s of the end), but the jobs themselves are
gated by the cursor: a profile of the cursor (pprof, 16 workers) is 42%
entries at their turn (`buffered_at_turn`: attribute-aspect applications,
rustfmt/clippy 1.1 + 0.5 s), 13% Starlark merges, 12% published natives'
merges, 6% natives committed at their turn; and `BAZEL_RS_T3_DEBUG`'s slow
steps are those turns and the chains they ready (a `package_group` at its
turn readying the cc toolchain, `_sandbox_native.so`'s cc_binary readying
`//src/python:web_lib` → `:web`, 0.4 s). Those are task B (no at-turn
entries).

Identical output: `BAZEL_RS_DUMP_ACTIONS` stderr of `build --nobuild`
(85ae7ead3db2, 6,486,165 lines) for the walk, the sweep at 16 workers and
under `BAZEL_RS_PARITY_REVERSE=1`; `test --nobuild` (941d72967f5c).
`BAZEL_RS_PARITY_VERIFY=1`: 758 rewritten deltas compared, the producer-id
scan clean; `BAZEL_RS_VERIFY_DELTA=1 BAZEL_RS_VERIFY_ARTIFACTS=1` clean
(37,916 worker deltas, 771 rewritten ones); `BAZEL_RS_EVAL_VERIFY=1`
(`--memory-limit=40000`) clean.

### Genuine parity, task B: no at-turn entries (eval-t3, in progress)

- **Package groups** are worker natives: a worker resolves the group
  read-only over the frozen view (`Engine::resolve_group_readonly`: loaded
  packages, no memo, no budget; anything else leaves it at its turn) and
  publishes its PackageSpecificationInfo, empty files to build and
  transitive repositories; its merge (`merge_published_group`) resolves it
  again as the commit does (the memo, the budget, an error at its
  position). ~/code: 29 at-turn package groups → 0 (no walk-time change:
  their readers were not the critical chain). Test
  `eval_buffer::package_groups_publish_from_the_workers`.
- A published native rule's console owner is built on its worker
  (`NativeMerge::owner`; 5% of the cursor's time).
- The T3 window is 262,144 entries (was 16,384): with the cursor slower
  than the workers, the window held ready jobs back (Ct2 published p90
  6.2 → 3.3 s); ~/code's deferred walk 8.4 → 7.6–7.8 s, peak RSS unchanged
  (9.8 GB).
- **Attribute-aspect rules are worker jobs** (`parallel/aspect_jobs.rs`,
  `BAZEL_RS_T3_ASPECT_JOBS`, on; `=0` the prefetch at the rule's turn,
  `parallel::aspects`). The aspect planning (`plan_aspect_dependency`'s
  recursion, now generic over `aspect_plan::AspectCx`) runs in the rule's
  prepare on the worker over the frozen view (`FrozenAspects`): dependency
  views as any worker's, the aspect memo as the walk froze it, phase 1's
  aspect tables (`aspect_attribute_configs`, `aspect_toolchains`,
  predicates, `attr_aspects`) from the engine or from the pass-2 ops at the
  job's position, a predicate or `attr_aspects` missing computed there.
  Each application is analyzed once per walk, by whichever job needs it
  first (`AspectTable`, single-flight; the analysis isolated like a
  compute): its providers, analysis, prints, owners and the applications
  its own dependencies met (its "subs", in the recursion's order). A
  dependency whose results are not published yet sends the job back to
  wait for them (`Board::wait_for`, ≤ 16 times). Nothing is committed on
  the worker.
- **Placement** at the rule's merge (`Engine::place_aspects`): the source
  lookups its prepare made are applied, each aspect-configured `Target`
  value it used is checked against the planning state's (the first in plan
  order wins; another one prepares the rule at its turn), then the
  applications its edges met are walked in the recursion's order, each
  one's subs first, and those not in the aspect memo are committed with
  the sequential code (prints, console and aquery owners, workspace status,
  `register_action_outputs`, nodes, executions; `commit_application`), an
  error located at the rule as its prepare reports it. The rule's own
  commit follows (`commit_turn`, its delta built on the cursor). An
  application that could not be used (failed, panicked, had effects) or an
  input not registered yet stops the placement: the rule is prepared at its
  turn from there (what was placed is a prefix of the sequential commits),
  and the coordinator's walk takes the analyses from the table
  (`Engine::walk_aspect_analysis`; `BAZEL_RS_VERIFY_DELTA=1` analyzes each
  again from the coordinator's inputs and compares).
  `BAZEL_RS_T3_ASPECT_JOBS=verify` runs the jobs and prepares every such
  rule at its turn (with `BAZEL_RS_VERIFY_DELTA`: every worker analysis
  checked against the coordinator's inputs). `BAZEL_RS_T3_ASPECT_DELTAS=1`
  (off): the job builds the rule's delta too (published for its
  dependents; one failing on its applications' files is computed again at
  the merge) — no gain on ~/code now. `PERF-PARALLEL aspect_jobs`.
- **Classification in plan order**: the classification chunks are queued at
  their first entry's plan index among the jobs (they were all ahead of
  every job: a job readied early waited up to ~1.9 s for the whole walk's
  classification); `BAZEL_RS_T3_CLASSIFY_FIRST=1` the old order.
- Measured (~/code `80d6724f3a`, LTO release, warm, snapshots off,
  `build --nobuild //src/...`, alternating, host load 13–20; "before" =
  the same binary with `BAZEL_RS_T3_ASPECT_JOBS=0
  BAZEL_RS_T3_CLASSIFY_FIRST=1`):

  | | before | task B aspect jobs |
  |---|---|---|
  | `INFO: Elapsed time` | 23.6 / 22.9 / 23.3 s | 22.1 / 21.6 / 20.9 s |
  | big deferred walk (119k entries) | 7.61–7.70 s | 5.55–5.66 s |
  | its cursor's CPU | 5.47–5.55 s | 3.62–3.66 s |
  | max RSS | 9.67–9.73 GB | 9.79–9.83 GB |

  At-turn entries: no attribute-aspect rule (22 aspect jobs in the frozen
  walks, 1,777 applications placed, 0 fallbacks; 6 `unready` natives).
  The walk now ends with its last job: the job DAG's critical path is
  2.3 s (`BAZEL_RS_T3_CRITICAL`: `server_clippy`'s job alone ~2.0 s — its
  closure's applications analyzed in one job), work 69 s / 16 workers.
  Identical: the action dumps of `build` (85ae7ead3db2, also under
  `BAZEL_RS_PARITY_REVERSE=1`) and `test --nobuild` (941d72967f5c);
  `BAZEL_RS_T3_ASPECT_JOBS=verify BAZEL_RS_VERIFY_DELTA=1` (1,703 worker
  analyses compared), `BAZEL_RS_VERIFY_DELTA=1 BAZEL_RS_VERIFY_ARTIFACTS=1`,
  `BAZEL_RS_PARITY_VERIFY=1 BAZEL_RS_PARITY_REVERSE=1` and
  `BAZEL_RS_EVAL_VERIFY=1` (`--memory-limit=40000`) clean.
- **After the review** (an application's analysis depends on how it was
  reached, not only on its key): the walk's table is keyed by key and
  *context* (`aspect_plan::Context`: the collection's aspects, the content
  of the base view the `target` parameter is built from — provider values
  and runfiles by identity, so an alias's view and its actual's share an
  analysis —, the target-platform answer). Each entry records the
  plan-position range where its position-dependent reads hold (target
  platforms, phase 1's aspect tables published by pass-2 ops) and the
  aspect-configured `Target` values its dependencies' views hold. A
  placement: an application already committed must have the very
  providers the job saw (else the rule at its turn), an entry only inside
  its range, its `Target` values checked and put in the planning state
  (the rule's own after all its placements). The `Target` table is keyed
  by key and variant (requested label, the merged applications' provider
  identities); the coordinator takes its values from it. The coordinator
  takes a job's analysis only where it holds (range, `Target` values, its
  dependencies' applications as committed); a rule whose job was not
  placed is prepared at its turn with the prefetch. Applications committed
  by earlier merges are memo hits for later jobs. A requeue stops when the
  key is published already. Tests: `eval_buffer`
  `an_aspect_application_reached_in_two_contexts_is_the_first_in_plan_orders`,
  `an_alias_first_in_plan_order_keeps_its_aspect_configured_target`;
  `eval_pass2`
  `aspect_applications_under_deferred_platforms_read_them_at_the_placing_rules_position`.
- ~/code after the review: 14 aspect rules placed, 8 at their turn (6
  `Target` values differ: crate_universe's `@crates//:x` aliases and
  protobuf's `@protobuf//:any_proto` aliases make the one shared
  aspect-configured `Target` value of a crate the first requester's in
  plan order, alias kind or not, and the jobs above it saw the other kind;
  2 applications committed in another context), 689 analyses redone at
  those turns. Big walk 6.2–6.7 s (before task B 7.4–7.8 s; the
  pre-review jobs 5.6 s), `INFO: Elapsed time` 21.2–21.7 s vs 22.0–23.6 s
  (`BAZEL_RS_T3_ASPECT_JOBS=0 BAZEL_RS_T3_CLASSIFY_FIRST=1`, alternating,
  host load 10–12). Dumps identical (build, build under
  `BAZEL_RS_PARITY_REVERSE=1`, `test --nobuild`); `=verify` +
  `BAZEL_RS_VERIFY_DELTA`, `VERIFY_DELTA` + `VERIFY_ARTIFACTS`,
  `PARITY_VERIFY` + `REVERSE`, `EVAL_VERIFY` clean.
- **Parity fix (merged targets)**: genuine 9.3.1 prints an aspect-applied
  dependency as `<merged target ACTUAL>` (MergedConfiguredTarget.repr)
  whether it was requested through an alias or directly and whatever the
  request order (tests/fixtures/aspect_merged_alias, genuine-captured);
  bazel-rs shared one value per (actual, configuration, aspects) whose kind
  was the first requester's in plan order (`<alias target …>` or
  `<target …>` for every consumer). Now `TargetKind::Merged` over the
  requested view's kind (an alias's label kept for `expand_location`), the
  shared value keyed by the requested label: no order dependence. ~/code:
  the 8 aspect rules that fell back (6 `Target` values, 2 contexts, 689
  analyses redone) are all placed now (22 placed, 0 fallbacks, 0 redone);
  the big walk 5.6–5.9 s. A rule whose job is not placed is prepared at its
  turn with the prefetch: its non-cheap analyses run on the workers in its
  exact context (cheap ones, < 1 ms on average, inline), so redoing the
  fallbacks' analyses on the workers needed nothing more.
- Left at their turn: the natives committed there (genrules, filegroups,
  aliases: published, so nobody waits, ~0.85 s cursor CPU; round 4 below
  merges the aliases and filegroups from their published results). Not done: an
  application's delta built on its worker (`DeltaBuilder` +
  `sweep::adopt`: the placement commits on the cursor), the applications of
  one large closure analyzed in parallel (the critical path's
  `server_clippy`).

### eval-record: the recording and the tracker under deferred flushes (task E)

Until 0.4.16 the evaluator kept every flush ordered while the analysis
snapshot recorded or the incremental tracker ran, and `auto` planned those
requests with the walk. Measured on ~/code (`80d6724f3a` private clone,
`build --nobuild //src/...`, a snapshot miss, main `fc955997`): eval 81 s
against the walk's 63–65 s. Why:

- **Ordered flushes**: ~2,357 small walks inside phase 1 instead of one
  deferred frozen walk (T3) — snapshot off with `BAZEL_RS_EVAL_NO_DEFER=1`
  44 s against 26 s deferred;
- **classification not quiet**: the evaluator's source lookups were not
  memoized for phase 2 when not deferring, so 9k Starlark entries' lookups
  observed and stayed at their turn (`fallback requirements=8983`, turn
  Starlark 35 s against 16 s);
- **the recorder's commits on the coordinator** (the tape's frames: 6.4 s
  of "tape application");
- **48 threads re-probing** what a recording did not memoize: source
  directories (3.6M more stats than off, mostly BUILD probes of pip trees
  under `site-packages`) and store trees (each frame's claim walked the
  tree: the Go SDK's 17k entries ~94 times) — kernel time on the pool's
  threads went from 35 s to 210 s.

What changed:

1. **Deferral under the recording**: the recorder is a set (first outcome
   wins, a second one is Unstable), so the order of its commits does not
   show; only which observations reach it. Two holes the ordered flushes
   had masked (phase 2 looked everything up again): a `Tgt` lookup's
   observations went to its first user's frame, lost when that attempt was
   abandoned while the lookup stayed done (~/code: 43,656 STAT/LSTAT of
   source files) — the value now keeps them and every use replays them
   (the memo rule of docs/ANALYSIS_SNAPSHOT_RECORDING.md); and the sources
   the evaluation resolved are memoized for phase 2 only once their
   lookup's observations are recorded (else before a later deferred walk,
   or never: phase 2 then looks them up and observes, as the walk's first
   lookup).
2. **Deferral with the tracker**: the tape's tracker ops become compact
   `TrackOp`s (keys, labels, packages interned) kept by plan position like
   the tape's other effects and applied before the turns of the deferred
   walk (`Engine::eval_pass2_track`; no lowering drain), so the tracker
   sees phase 2 and the tape in the walk's order (key ids, package ids and
   first reasons depend on it). ~/code: 6.8M ops pending at the end of
   phase 1 (~110 MB). The requested target's compatibility check (the
   driver's, on the published nodes) looks targets up outside the tape:
   while ops are pending (`Linearizer::tracker_paused`) its lookups are
   held (`Engine::track_collect_accesses`) and queued as tape `Access` ops
   at the current position, so they land outside every frame as the
   walk's do (index-parity, 2026-11-15: before, the tracker was still in
   the frames of the pending ops — on the eval_pass2 fixture `//p3:other`
   "looked up" `//:all`, an access the walk does not have; over-invalidation,
   not a stale reuse).
3. **T3 frozen walks with the tracker**: a worker's prepare records its
   accesses, replayed in the entry's planning frame at its turn; the
   coordinator's frozen dependency views capture and replay their lookups
   as `plan_dependency_view` does (~/code: 265 accesses of the
   attribute-aspect rules otherwise missing); fast native merges are off
   (committed at the turn, in their planning frame).
4. **Speed of the recording**: source-directory probes are memoized while
   recording with their captured observations (a hit replays them; the
   walk too); a tree claim inside a frame walks a store tree once
   (`Recorder::walked`); the tape's commits go to background threads
   (`wait_commits` before every read of the recorder and at the end of
   phase 1); the probes move into the engine for the deferred walk.
5. **The sweep was off while recording**: a rewritten delta's input
   groups were groups of their own, so the planned request a snapshot saves
   shared 107 input groups instead of the walk's 105 — not the same from
   run to run, the action dump the same — and verify mode reported a plan
   mismatch for every walk/eval pairing. Built again at the merge there
   (the T3 cursor's rebuilds). Since 2026-11-12 the rewrite keeps the
   walk's sharing; the sweep runs while recording with
   `BAZEL_RS_EVAL_SWEEP_RECORDING=1` ("The sweep while recording" below).
6. `select.rs`: the `Recording` fallback is gone; `--profile` keeps the
   walk (its spans' order).

**Measured** (2026-11-11, ~/code `80d6724f3a` private clone, release build
of the branch rebased on main `e3a704cc`, warm repositories, host load
10–25; a miss: the snapshot store emptied first):

| `build --nobuild //src/...` | walk | eval (default) |
|---|---|---|
| snapshot on, a miss (records, tracks, saves) | 63.1 / 61.9 s, 9.94 / 9.93 GB | 43.5 / 43.5 s, 10.33 / 10.30 GB |
| `BAZEL_RS_SNAPSHOT=record` | 60–66 s, 10.4 GB | 38–41 s, 10.7 GB |
| snapshot off (for comparison) | 48.9 s, 8.89 GB | 24.1 s, 9.68 GB |

Identical walk vs eval: the record mode's dump (520,098 observations,
425,099 integrity entries, 8,848 trees; timings aside), the incremental
index (`BAZEL_RS_SNAPSHOT_INDEX_DUMP`, 15.8M lines), stderr with the action
dump (6,486,301 lines); a miss → `verify` (strict) → hit cycle clean and
stderr identical for every pairing (walk saves / eval verifies, eval saves
/ walk verifies, eval/eval, walk/walk). The walk's index and dumps equal
main's walk. Test: `eval_pass2::the_recording_and_the_incremental_index_are_the_walks`
(1–32 threads, jitter, restarts, frozen prepares on and off; a restarted
attempt's source lookup, an aspect's implicit tool, an alias view shared
between a worker and the turn).

**After the review** (eval-record, round 2):

- A source the evaluation resolved becomes publishable for phase 2 only
  after its lookup's observations are kept with it (`stable_pending`,
  moved by the lookup's finish after `source_observed`): the coordinator
  could take the label first and memoize a path whose observations it
  never saw. Test hook `BAZEL_RS_EVAL_TEST_SOURCE_SLEEP_MS` (a snapshot
  test hook).
- **Audit of dropped frames** (`observed_fs::audit_dropped`): what the
  evaluator's nodes the tape never replayed observed is checked against
  the recording when the window closes (`BAZEL_RS_EVAL_STATS`,
  `BAZEL_RS_EVAL_AUDIT=1`; a binary built with
  `BAZEL_RS_DEFAULT_EVAL_AUDIT_LOG=<file>` logs every window). The memos
  (values the engine keeps for phase 2) must be recorded; configured
  targets, packages and lookups the tape never used need not (the walk
  never analyzed or loaded them; phase 2 observes them itself). The
  eval-forced suite: 50 windows with dropped frames, memos not recorded 0
  (Transition in 33 windows, all recorded); ~/code: CT1 150 dropped, 0 not
  recorded.
- The recorder's background commits: done in a drop guard (a panicking
  commit fails every later reader: an internal error, no hang);
  `confirm_provisional` and `settle_plan_taints` wait for them; a frame
  holding an order-dependent event (taint, provisional taint) applies that
  part at once in the tape's order, a supersession after the background
  commits; tree claims and selections stay in the background (their rules
  are order-free).
- Discarded work's frame (a sentinel recompute, a delta meeting a
  producer, an invalidated compute) keeps its taints but its action
  registrations, which the redone work counts: a plan-dependent
  registration could count twice (the 12 vs 11 `map-each-deferred` seen
  once on ~/code; the walk's pipeline had the same paths).
- Source-directory probes are keyed by repository, then path (a
  directory's boundary depends on its repository's ignore list).
- Debug assertions: no effect or tracker op kept past a walk that planned
  entries itself; a frozen fork's tracker (the tracking mark) stays empty.

**Memory** (the miss 10.3 → 9.9 GB, record 10.7 → 9.6 GB on ~/code, after
heap profiles at every mark: `BAZEL_RS_TIMING_HEAP_DUMP`, docs/MEMORY.md):
the tape's tracker ops in a chunked queue freed as applied; at the end of
phase 1 the node keys (the graph's only copy) kept only for flush points'
chains, the published memo values drained, the effects due moved, the
recorder's tree walks forgotten; after phase 2 the prepares' memos
(dependency views, Target values, their accesses) dropped and the freed
memory purged (both engines: the walk's miss 9.86 → 9.7 GB); the tracker's
key ids kept by hash; a purge before the snapshot's plan encoding; 4
frozen workers while recording; while recording the planning tail after
the deferred walk walks on the pipeline (−0.2 GB, ~+3 s;
`BAZEL_RS_EVAL_RECORDING_TAIL=frozen` keeps it frozen). (Since
snapshot-miss-speed: 6 workers, the tail frozen, the sweep on.)

| ~/code `build --nobuild //src/...`, main `081325db` | walk | eval |
|---|---|---|
| snapshot on, a miss | 61.7 / 58.2 s, 9.71 / 9.81 GB | 46.9 / 45.8 s, 9.90 / 9.91 GB |
| `BAZEL_RS_SNAPSHOT=record` | 59.3 / 58.3 s, 9.58 / 9.44 GB | 46.5 / 45.2 s, 9.61 / 9.62 GB |
| snapshot off | 44.3 / 43.8 s, 8.93 / 8.85 GB | 21.3 / 20.9 s, 9.73 / 9.79 GB |

`--profile` still plans with the walk (until eval-profile).
### The sweep while recording: one rewritten group per tree (eval-t3)

The walk expands a tool's runfiles tree once per build (the memo
`input_groups`, by the tree's identity) over the canonical producers, and
every action using the tool holds that one `Arc<InputGroup>`; a snapshot
encodes the shared groups by pointer (`codec::group_table`), so the
sharing is part of the saved plan. A worker that fills the group over a
loser's provisional result names the loser's action; the sweep rewrote
that group once *per delta* (its cache lived in each `Rewrite`), so every
rewritten user held its own copy, and later users whose memo lookup found
the fill stale filled it again — one more copy. Which users were rewritten
depends on timing: 107/108 shared groups against the walk's 105/106.

Now (`sweep::Rewrite::rewritten_group`): a worker's fill from provisional
reads is noted with its tree identity (`InputGroups::note_provisional`); a
group naming a mapped id is rewritten once for the build (by the
original's address, `InputGroups::rewritten`: the ids a group names map
alike in every delta that holds it — canonical entries never change, and
every read is stamped before the reader), and the memo settles on one
value (`SingleFlight::settle`, waiting for a fill in progress): the memo's
group when it is the same as the rewrite (filled again over the canonical
producers since), else the rewrite, kept with its reads rewritten (later
users hold it, and their staleness check passes). So every holder — the
rewritten deltas, the earlier refills, the later fills — holds one group
per tree as in the walk. Test:
`eval_buffer::a_rewritten_tool_runfiles_group_stays_shared` (a tool whose
runfiles hold a shared output whose loser published first, six users:
PERF-GROUPS `distinct=1`, 6 before the fix). `sweep::enabled()` no longer
excludes the recording; the frozen walk keeps its 4 workers there, and the
T3 buffer keeps no analysis beside a sweep-merged delta while recording
(a fallback computes it again; ~/code none) for the peak. (Since made
opt-in while recording, below.)

**Verified** (~/code `80d6724f3a` private clone, LTO release `t3-bin-g1`/
`-g2`, `build --nobuild //src/...`): the encoded plan
(`BAZEL_RS_SNAPSHOT_PLAN_OUT`) of a snapshot miss is byte-identical walk
vs eval (467,616,675 bytes, 105 shared groups); PERF-GROUPS `distinct=106`
in all seven eval runs (walk 106; 1 group rewritten, 6 under
`PARITY_REVERSE`); a miss → `BAZEL_RS_SNAPSHOT=verify` strict → hit cycle
clean for walk/eval, eval/walk, eval/eval, walk/walk (verify.log empty);
the record mode's dump identical walk vs eval (SUMMARY timings aside); the
action dump 85ae7ead3db2 for every run (miss, verify, hit, off, REVERSE,
PARITY_VERIFY+REVERSE also under a miss: 490 rewrites compared), `test
--nobuild` 941d72967f5c; `VERIFY_DELTA`+`VERIFY_ARTIFACTS`, `EVAL_VERIFY`
(off and a miss) clean.

| ~/code eval, snapshot on, a miss (no dump) | sweep off (`BAZEL_RS_EVAL_SWEEP=0`, = before) | sweep on |
|---|---|---|
| `INFO: Elapsed time` | 46.7 / 46.4 / 46.3 / 45.6 s | 45.8 / 46.1 / 47.0 / 46.2 s |
| max RSS | 9.91 / 9.91 / 9.89 / 9.91 GB | 9.94 / 10.00 / 9.99 GB (analysis kept too: 10.01–10.03) |

No measurable gain while recording (4 workers; the rebuilds were ~0.3 s of
the cursor), +0.05–0.1 GB at the deferred walk's end (the losers'
published results and the readers' deltas wait for their merge). So the
sweep while recording is **opt-in** (`BAZEL_RS_EVAL_SWEEP_RECORDING=1`;
by default such deltas are built again at the merge there, as before);
the sharing fix applies wherever the sweep runs. Snapshot
off: 19.8 / 21.8 s, 9.65 / 9.62 GB; the record mode 48.2 s, 9.70 GB (walk
60.9 s, 9.46 GB).

### Genuine parity, task B round 4: the cursor and the chains (eval-t3)

A profile of the cursor (pprof, ~/code big walk, 16 workers) ranked its
CPU: aspect placements 22% (half of it `ConcurrentArtifactIndex` lookups
of the applications' inputs), Starlark merges 17%, natives committed at
their turn 16%, the loop itself 9%, published natives' merges 9%,
lowerings 5%, declarations 4%. But the walk was gated by chains too
(`BAZEL_RS_T3_DEBUG`'s waits), each fixed here:

- **Source lookups on the workers.** A symlinked source file's lookup is
  never memoized (`Engine::target`: its path may change), so a Starlark
  job meeting one aborted (`target_lookup`) and was prepared at its turn:
  its dependents waited for the cursor (~/code: 10 jobs — rules_python's
  `libpython` and `py3_runtime`, rules_multitool's toolchain infos —; the
  chain `libpython` → `_sandbox_native.so` → `//src/python:web` waited
  0.5 s). A buffered job now resolves the source files its prepare looks
  up (`SharedPrepare::resolve_sources`, as native and aspect jobs did) and
  its merge applies the lookups (missing sources, source directories,
  stable paths memoized; a fallback at its turn looks them up again to the
  same effect). Test `eval_buffer::symlinked_sources_resolve_on_the_workers`.
- **Classifier threads.** The classification chunks ran as jobs in plan
  order among the others: with the workers saturated, the last chunks
  were classified at ~3.4 s, so their ready entries (and the dependents'
  chains) started late. Two threads of their own classify the walk in plan
  order beside the workers (`BAZEL_RS_T3_CLASSIFIERS`, default 2; `0` the
  old jobs): classified at 0.75 s.
- **Aliases and output-group filegroups merged from their published
  results** (`merge_published_native`): an alias-like target (`alias`,
  `label_flag`, `label_setting`) takes its actual's providers and runfiles
  as committed (what its commit copies; its worker published the actual's
  published ones), a filegroup with an `output_group` the files its worker
  selected from its `srcs`' published views. Natives committed at their
  turn: 11,020 aliases + 163 filegroups + 27 label flags → only the 936
  genrules (their action node and output registration are the commit's).
  With the tracker these merges are off like every fast native merge
  (task E: committed at the turn, in their planning frame).
- **Placements**: an application's input check remembers the Files found
  registered, by identity, for the rest of the placement (an entry visible
  at a turn stays so); the aspect table's key hashes a base view's Files
  by path (their whole data was most of the lookups), `SingleFlight`
  shards are FxHash maps.
- `BAZEL_RS_TIMING`: the cursor line gains `classified=` (when the last
  chunk was classified) and `fill_wait=` (threads waiting for another's
  `SingleFlight` fill: ~0.2 s, not a bound). `BAZEL_RS_T3_DEBUG` names the
  aborted and unpublished jobs with their reason.
  `BAZEL_RS_T3_ASPECT_WEIGHT=<links>` (default 1) weighs a rule with
  attribute aspects in its dependencies' chains: 64 or 1,000 moved
  `server_clippy`'s wait but not the walk (below).

- **After the review**: an alias merged from its published results whose
  actual committed other values (by identity: computed again at its
  merge) is published again and checked as a commit
  (`forwarded_republished=`; hidden hook
  `BAZEL_RS_TEST_RECOMPUTE_AT_MERGE`, test `eval_buffer::
  an_alias_whose_actual_commits_new_values_is_published_again`); the
  classifier threads are analysis workers (`enter_worker_thread`: their
  panics raised located at the entry's turn, the coordinator's arena); a
  worker's symlinked source lookup asserts (debug builds) that no
  repository root materialized since the walk froze. Not done: an
  output-group filegroup reading a source republished over its worker's
  results still merges from what its worker selected (the same Files).

Measured: see the §7 table in the round's report (cursor split before and
after, `INFO: Elapsed time`). What bounds the walk now: its last job
(`last_job` within 0.3 s of the end) — `server_clippy`'s job (1.4–1.5 s,
its closure's applications analyzed in one job) starts only once its
last dependency is published (~3.2 s: the queue is saturated from ~1 s to
~3 s, a chain readied by classification at ~1.1 s waits ~1.9 s for a
worker); more workers (24, 32) or a heavier aspect weight do not move it.
Next: the applications of one large closure analyzed in parallel (their
own jobs, single-flight, readied by their bases), genrules as worker
native deltas (`DeltaBuilder` + `sweep::adopt`, the at-turn commit as the
conflict fallback), and the cursor's remaining merges (Starlark deltas'
`sweep::adopt`/`merge_ops`, ~0.6 s).

### Genuine parity, task D: phase 2 inside phase 1 (eval-task-d, in progress)

Goal: a configured target's phase 2 (its frozen-walk job: prepare, compute,
delta; a native rule's results) runs during phase 1 instead of after it.
What is built (`BAZEL_RS_EVAL_EARLY_CT2=1`, **off** by default:
`parallel/buffer.rs` `EarlyCt2`, `frozen.rs` `freeze_early`, the driver's
`Coord::early_ct2`):

- **Admission = the entry's plan position** (design §3's conservative
  half). After each requested target's linearization the plan entries
  pass 1 placed are final: their configured targets are published, and an
  entry before phase 1's last flush has every pass-2 op of its position
  known. An entry after the last flush runs early only when its target
  platform is resolved already (published or scheduled: first-wins, it
  cannot change; `Frozen::platform_resolved`), since a later flush's ops
  apply at that flush's start. Not early: rules with attribute aspects
  (their applications' table is the walk's), entries at their turn, and
  what waits for those (delegated keys are the cursor's).
- **Early boards**: each covers the entries placed since the last one
  (`BAZEL_RS_EVAL_EARLY_CT2_MIN`, 4,096; `_GROWTH`, 50% of what is
  covered): the merge buffer's classification and jobs, no cursor, over a
  fork of the engine as phase 1 published it (forked inside `with_engine`:
  the evaluation's configurations swapped in), the platforms of the pending
  ops as the schedule. Boards are chained: a publication readies the later
  boards' waiting entries. The results (`PlannedResults`), the memos
  (`BatchMemos`, an `Arc` now: one `Target` value per key), the artifact
  index and the delta view are the walk's own.
- **Handover** (`EarlyCt2::hand_over`, before the walk's classifiers): the
  boards stop, their running jobs finish, every finished job becomes the
  walk's entry at the same plan index (checked key by key: a different key
  is an internal error naming `BAZEL_RS_EVAL_EARLY_CT2=0`); its merge is any
  job's (`commit_turn`, the sweep, effects in plan order). Jobs of entries
  after the walk's end (after phase 1's last flush: the planning tail's
  walk) stay for the next walk; a walk's end checks only its own entries'
  provisional index entries (`first_provisional(limit)`, `check_ids`). A
  walk with early boards is a buffered frozen walk whatever its length.
  Not with `--keep_going`, the tracker, a recording, `BAZEL_RS_EVAL_PLATFORM_WALKS=1`
  (no early entries after the last flush there).
- **Provisional reads once per delta** (default path too): a worker's delta
  recorded a read for every lookup of a provisional artifact, and each use
  of a memo value copied its fill's reads again; jobs running ahead of their
  dependencies' merges (early boards; also a natives-first schedule) made
  the sweep's read checks 2.2–2.6 s of the cursor (~100 M reads). Exact
  duplicates (same entry, stamp and File) are dropped at the delta's
  finish: the check of a duplicate is the same (0.2 s again).
- Not built: speculation before pass 1 places an entry (toolchain claims
  verified at the merge), the flag's own `Ct2` replacing the scratch-engine
  FeatureFlagInfo speculation, aspect rules early, the tracker/recording
  under early boards.

**Measured** (2026-11-12, ~/code `80d6724f3a` private clone, non-LTO
release, warm, snapshot off, `build --nobuild //src/...`, host load 8–18;
`=0` the same binary without early boards):

| | `=0` | `=1` (6 boards) | `=1`, `_GROWTH=300` (3 boards) |
|---|---|---|---|
| `INFO: Elapsed time` | 20.9–21.3 s | 23.2 s | 23.6 s |
| graph dropped (plan.start-relative) | 8.3–8.4 s | 9.6 s | 9.2 s |
| early entries / jobs taken by the walks | – | 129,744 / 117,340 | 120,696 / 66,151 |
| deferred walk / its cursor's CPU / cursor waits | 5.1 / 3.3–3.4 / 2.0 s | 4.6 / 4.0 / 0.6 s | 5.8 / 3.7 s |
| max RSS | 9.6 GB | 12.1 GB | 9.7 GB |

Identical: the action dump of `build --nobuild //src/...` (85ae7ead3db2)
with and without early boards; with early boards `BAZEL_RS_PARITY_VERIFY=1
BAZEL_RS_PARITY_REVERSE=1` (1,018 rewritten deltas compared) and
`BAZEL_RS_VERIFY_DELTA=1 BAZEL_RS_VERIFY_ARTIFACTS=1` clean. Tests:
`eval_buffer::early_boards_run_the_flushed_entries_during_phase_one` (a
toolchain-resolving target first and `--platforms`: otherwise every flush
of a small workspace walks at once — its platform is unresolved — and no
board starts; three flags, a flush per requested target) and four early
runs in every `eval_buffer` matrix (REVERSE + PARITY_VERIFY, jitter and
restarts, VERIFY_DELTA).

**Why it does not pay yet**: (1) with the jobs done, the walk is bound by
its cursor (merges in plan order on the engine: 3.3–4.0 s of CPU), which
can only start when phase 1 ends; the gain is at most the cursor's waits
(~2 s), not the walk. (2) Phase 1 slows by 0.9–1.3 s: every fork makes
phase 1's next publication copy the engine's shared phase-1 tables
(`Shared<…>` copy-on-write: ~100 ms per fork; publication 0.82 → 1.2 s
with 3 boards) and the early jobs compete with the pool and the
sequential thread. (3) Memory: the early deltas are held while phase 1's
graph is alive (12.1 GB with 6 boards). Next, in order: the merges inside
phase 1 (a walk of the flushed prefix whose jobs are done, on the
sequential thread while it waits for the pool — today's in-phase walks
already take early jobs), the phase-1 tables forked without copies
(layered maps: a frozen layer per fork, the coordinator writing a small
top layer), a memory bound on early results (RSS), then speculation before
placement.

### Phase 1's end and the planning tail, measured and cut (eval-speed)

`BAZEL_RS_EVAL_TIMELINE=1` on ~/code (`build --nobuild //src/...`, snapshot
off, main `8c685f13`, plan.start-relative): requested #0
(`//src/ansible:ansible`) is evaluated at ~4.7 s, and nothing is planned
before it; from 3.0 to 5.5 s 15–38 pool threads wait on the CsMatch
speculations (2 scratch engines; four Python `include_*` flags plan 54–61
entries each for 250–700 ms on a scratch engine; more scratch engines do not
help: the coordinator's lock at `speculate.rs:228` serializes them); the
pool is done at ~6.3 s, the linearizer works on one core until ~7.7 s
(pass 1 1.4 s, tape 0.45 s, publication 0.8 s, all serial); the graph is
dropped at ~8.0 s. After the deferred walk (5.5 s, cursor-bound): thaw
0.4 s (`apply_memos` 0.32 s), phase 1 done +0.3 s, the planning tail's walk
of the 14k entries after the last flush 1.4–1.5 s, then ~2.2 s serial
(`plan.tail.*` marks under `BAZEL_RS_TIMING`; that switch itself adds the
`plan_timings` report's ~0.4 s): top-level artifacts 0.34 s, the
reachability prune 0.40 s, owners 0.09 s, source directories 0.21 s, the
failing-input check 0.56 s, the rest to `plan.built` 0.17 s.

What changed:

- **Drops and purges off the critical path**: the evaluator's graph
  (`Evaluator::into_graph`), the scratch engines, the released transcripts
  and carries, and the prepares' memos of the planning tail go to the
  planning dropper thread (`drop_elsewhere`), and the arena purges at
  phase 1's end and before the reachable plan run there after them
  (`purge_elsewhere`). Graph dropped → the deferred walk's freeze
  0.26 → 0.12 s; the tail's purge (0.25 s) off the path. (The thaw's
  `Frozen` is not dropped there: its engine fork alive would make the next
  writes copy the `Shared` tables.)
- **The planning tail**: the reachability prune by reference (ids as `&str`,
  a keep mask, `Vec::extract_if`; no id cloned, no partition regrowth)
  0.40 → 0.21 s; the failing-input check lists only the paths that may fail
  (`SourceInputs::listed_where`: filtered before the deduplication, the
  same paths in order) and maps the plan's rules by owner only at the first
  failing action, 0.56 → 0.28 s.
- **The linearizer**: pass 1 reads the done CT1 values by node
  (`Coord::ct1_by_node`), a variant's observable check compares Debug text
  as written (`debug_eq`), the configured targets' map is reserved for the
  values done before a publication (its rehashes moved the large nodes),
  the tape's buffer is kept between resumes: pass 1 1.54 → 1.19 s,
  publication 0.81 → 0.59 s.

Measured (2026-11-12, ~/code `80d6724f3a` private clone, non-LTO release
of main `191e4ee8` and of the branch rebased on it, warm, snapshot off,
`build --nobuild //src/...` without diagnostics, alternating, host load
20–25): `INFO: Elapsed time` main 20.0 / 20.7 / 20.3 / 20.3 s, branch
18.0 / 18.5 / 18.6 / 19.2 s (LTO 18.4–18.9 s); max RSS 9.5–9.7 GB both. The
snapshot miss: main 50.2 / 50.2 s, branch 48.9 / 46.6 s (RSS 9.98–10.03 GB
both). Identical: the action dumps of `build` and `test --nobuild`, the
record mode's dump (timings aside); `BAZEL_RS_PARITY_VERIFY=1
BAZEL_RS_PARITY_REVERSE=1`, `BAZEL_RS_VERIFY_DELTA=1
BAZEL_RS_VERIFY_ARTIFACTS=1`, `BAZEL_RS_EVAL_VERIFY=1`
(`--memory-limit=40000`) clean.

Tried and not kept: **the tail's entries in the deferred walk** (the end of
phase 1's publications as ops at the last flush's position, one walk to the
plan's end): the walk is cursor-bound, so it saved ~0.3 s, but the tail's
jobs ran while phase 1's structures were alive: RSS 9.7 → 11.0 GB.

What bounds phase 1 now: the pool until ~6 s (requested #0 at ~4.4–4.7 s:
the speculations' scratch engines and the coordinator's lock from 3 to
5.5 s), then the linearizer alone (~2.3 s of CPU, most of it after the
pool is done: pass 1 waits for nodes in plan order while the pool finishes
others). Next, in order: (1) the speculations — their subtree and
publication outside the coordinator's lock, and the slow Python flag phase
2s (first-time costs on a scratch engine); (2) the pool's order follows
pass 1's frontier more closely (the linearizer's backlog at the pool's end);
(3) the in-phase walk of task D only once the sequential thread has idle
time (it has none after ~5.5 s); (4) the thaw's `apply_memos` (0.32 s) and
the top-level artifacts (0.34 s).

### Genuine parity, task C: `BAZEL_RS_ANALYSIS_ORDER` (eval-t3)

The two relaxations genuine Bazel's parallel analysis has and the walk's
oracle order does not (design: plans/genuine-parity-design.md "Relaxed
only"), opt-in:

| `BAZEL_RS_ANALYSIS_ORDER` | Behaviour |
|---|---|
| unset, empty, `exact` (the default) | today's: every console write in the sequential walk's order, the first error in plan order (byte-identical to the walk) |
| `genuine` | console blocks as targets finish, fail fast on the first confirmed error (below) |
| anything else | an error at the start of planning naming the two values |

A test-suite binary built with `BAZEL_RS_DEFAULT_ANALYSIS_ORDER=genuine`
has it as its default (the genuine suite run). An order other than the
binary's default — `genuine` asked of an exact binary, the only case
outside the suite — is never read from or saved as an analysis snapshot
or cquery history (`snapshot::key::test_hook` names it,
`BAZEL_RS_SNAPSHOT=record` taints the recording `test-hook`;
`eval::order_is_default`): a snapshot's key names its binary, and the
console a snapshot keeps and a hit replays is the binary's default order
(the sequential one for every released binary). A genuine-default binary
saves and hits genuine-ordered snapshots (a hit replays the recorded
blocks byte for byte), so the genuine suite run covers the snapshot paths
too. (An invalid value also keeps the snapshot off until planning reports
it.)

**Console blocks** (phase 2, the T3 buffer's jobs: `buffer::stream`,
called by `Board::run_job` when a Starlark job finishes, unless the walk
has stopped). A job whose outcome is *final* (`final_outcome`: no
abort, no attribute-aspect record, not a sentinel, no analysis error its
commit retries — the deferred target platform's, the no-demand guard's —
and, where its merge may still prepare and compute it again (its target
platform deferred and possibly resolved by then; the hidden
`BAZEL_RS_TEST_RECOMPUTE_AT_MERGE`), an implementation that read no
target platform and wrote nothing but its prints) writes its prepare's
console, its compute's and the implementation's `print()` lines (in the
order its merge writes them) as one block under the stderr lock
(`ui::write_block`, past any deferred console of the thread), and marks
itself streamed (`FrozenOutcome::streamed`, `ComputeOutcome::streamed`):
its merge writes none of it (the commit only tracks the prints for the
incremental tracker, `Engine::track_analysis_print`); a redo at its turn
runs with `Engine::streamed_redo` naming the entry, whose commit tracks
the redo's prints instead of writing them (the same lines: no platform
read). Everything else keeps its place in the sequential order and is
written at its merge — still one block per target: entries at their turn,
native rules, aspect jobs (their applications' prints are the
coordinator's), outcomes that are not final; phase 1 (BUILD files' and
`.bzl` modules' top-level prints) keeps the tape's order. Walks without
the buffer (the T2 pipeline, `BAZEL_RS_EVAL_NO_BUFFER=1`; the walk
engine) are exact either way.

**Fail fast** (`Board::fail_fast`: genuine, not `--keep_going`, the
walk's board). A finished job's *confirmed* error
(`Finished::confirmed_error`: a streamed job's prepare error, or its
implementation's analysis error — `commit_custom_target` returns it before
anything else of the commit, and a streamed outcome has no redo that could
change it) sets `Board::failed` (the lowest such plan index) and `stop`
(queued jobs skip) and wakes the cursor (`Board::note_failure`, also for
the jobs an early board hands over). The cursor checks it at the top of
each turn and of each round of its claim, and while it waits for its
entry's job — before it takes that job's finished result, so a job
finishing after the error is never merged (`Claimed::Failed`); in
the genuine order it never steals its entry's queued job (it would
compute it unwoken: it waits on the condvar for a worker to run it), and a
ready job is queued straight from its classification (`CLASSIFYING` to
`QUEUED`, `Board::dispatch_from`: idle in between, the cursor took it to
its turn, computing it blind to a later job's confirmed error — the
`eval_buffer` flake of 0.5.28, where the heavy first target printed before
the error under host load). It
then returns that entry's error (`Engine::fail_fast`) — the text its merge
would return, so the exit code and the error are the walk's or one of its
keep-going errors — and the analysis pool stops without joining the jobs
still computing (`AnalysisPool::abandon`, `Engine::abandon_analysis_workers`:
their threads are detached; nothing they finish is written — a job that
finishes after the walk stopped streams nothing: `Board::stream_gate` is
held while `note_failure` stops the walk and while a finished job checks
`stopped` and writes its block). Not confirmed, merged at
their turn as before: errors at the merge (output conflicts, the
restricted-to and transition-allowlist checks, delta errors), errors of
outcomes that are not final, entries at their turn, native rules, panics.
A dependency failing at its merge after its job published (those merge
checks) could let a dependent's confirmed error be reported that the
keep-going walk would never reach (none in the suites; the merge checks
do not depend on the dependents).

**The genuine suite run**: the whole suite with a binary (and test
binaries) built with `BAZEL_RS_DEFAULT_ANALYSIS_ORDER=genuine`
(`BAZEL_RS_DEFAULT_ANALYSIS_ORDER=genuine python3 ptest.py`). The
comparisons of an evaluated build's output with the walk's
(`tests/support/analysis_order.rs`, included by `eval_buffer` and
`eval_pass2`: `genuine_default()`, `canonical`, `assert_genuine_same`)
canonicalize there; everything else is unchanged. First run (before the
snapshot rule above was the binary's default order): 223 failures, every
one a snapshot, cquery-history or incremental-index test (snapshots off)
or an ordering comparison of `eval_buffer`/`eval_pass2`; with the rule
and the canonicalizing comparisons: 3,771 passed, 0 failed (one
`eval_pass2` recording comparison fixed after the run and rerun alone).

**~/code** (private clone `80d6724f`, release build, `build --nobuild
//src/...`, snapshot off, eval): exact and genuine stderr with the action
dump byte-identical (`85ae7ead3db2`, 6,486,165 lines; the console's 6
events — three rules_python implementation prints, DEBUG + WARNING each —
come out in the same order: 38,734 of 38,757 jobs streamed, the printing
ones finish in plan order), so the console multiset is equal too; walls
26.8 / 23.1 s (noise). Time to the first error with an injected `fail()`
(a new last package `//src/zz_genuine_fail:boom`, in a `cp -a` copy):
exact 19.9 s, genuine 19.1 / 19.2 s (`failed_fast=1`). The gain is small
there: the failing entry is in the planning tail's walk, which starts
only after phase 1 (15.3 s), and its job is queued by plan index (the
lowest first), so it runs near the end of that walk's 1 s anyway; the
merge cursor trails the jobs by ~0.3 s.

**BEP**: unaffected — the stream is written from the plan (bazel-rs's
progress events carry no console output);
`the_genuine_order_writes_each_targets_lines_as_one_block` checks the
per-target events (configured, completed, configuration, pattern) as a
set against the walk's.

**Not done**: phase 1's console (BUILD files' and `.bzl` modules'
top-level prints, phase-1 warnings) keeps the tape's order in the genuine
order too: streaming it needs each node's final attempt's writes at its
commit (speculation and restarts discard attempts; nodes/speculate.rs,
loading.rs, linearize/driver.rs). The genuine order's phase 2 covers the
T3 buffer only (the P3/T2 pipelines and the walk engine are exact).

Measured (`eval_buffer::the_genuine_order_fails_fast_on_the_first_confirmed_error`'s
shape, debug build, 8 threads, frozen walk: 24 `w` targets, the first
computing ~9 s, the 21st failing): the error after 8.7 s exact, 0.07 s
genuine (whole process 8.73 s vs 0.08 s).

Tests: `tests/eval_buffer.rs` `compare` runs the genuine order in 7
configurations (2/8/32 threads, jitter, reverse + parity verify, early
boards, the default prepares) beside its exact runs: a success's stdout
the same, its stderr the same once canonicalized (`canonical`: the
`DEBUG:`/`WARNING:` events, with their continuation lines, as a sorted
multiset; every other line in order); a failure's error the walk's or one
of the walk's `--keep_going` errors (both print `ERROR: <error>`,
docs/PROGRESS.md "Failed builds"). `the_genuine_order_fails_fast_on_the_first_confirmed_error`:
a first entry still computing, a failing 21st: the error is the walk's,
the first target never prints, `failed_fast=1`, `at_turn=0` (also with
the classification jitter); with a second failure the error is in the
keep-going set. The first entry's job is held until the walk stops
(`BAZEL_RS_TEST_HOLD_JOB=<target name>`, a hidden test hook: the job of
that name, on a fail-fast board, finishes only once `stop` is set, at
most 120 s), not made heavy: its compute time against the failing job's
was a timing assumption the host's load broke. `the_genuine_order_writes_each_targets_lines_as_one_block`:
three prints per target, heavy targets first in plan order printing last,
each target's lines adjacent, a redo at the merge printing once, an
invalid value's error.

### Phase 1's linearizer and the pool's order (eval-speed, round 3)

`BAZEL_RS_EVAL_TIMELINE` now splits a linearizer step of 5 ms or more into
pass 1 / tape / publication, shows the coordinator's lock waits and holds as
occupancy, and names the call site a speculation waited behind. On ~/code
(`build --nobuild //src/...`, snapshot off) the speculations' 2.4–2.6 s of
lock waits were behind the sequential thread's linearize steps (pass 1 ~60 %
of a step), and the linearizer's backlog came from the pool finishing the
requested targets' subtrees in spawn order.

What changed:

- **The steps yield to the speculations** (`PriorityWait`,
  `BAZEL_RS_EVAL_YIELD=0` off): a speculation waiting for the lock pauses
  pass 1 at its next 512-event check and the tape between ops (the rest
  kept for the next step), the sequential loop lets it take the lock before
  its next step (the lock is not fair), idle steps skip, and the requested
  target's compatibility check linearizes in steps first. Speculation lock
  waits 2.6 → 0.8–1.4 s, scratch engines held 7.2 → 4.7 s.
- **Ranked pool scheduling** (`BAZEL_RS_EVAL_RANKED=0` off): `Evaluator::start`
  ranks the requested targets in order (`graph::Entry::rank`), a node's
  needs, parks and hints inherit the higher rank, and ranked nodes queued
  for the pool go to the boost heap behind the explicit boosts (newest first
  within a rank): every job runs the best one before its own. Requested #0
  is evaluated at 2.0–2.2 s instead of 3.7–3.9 s.
- **Pass 1 and the tape**: canonical nodes by node id
  (`Pass1::index_by_node`), one key lookup per reach, a variant's observable
  check remembered by node, the visited map reserved, the plan on the tape
  only (`plan_on_tape`), `TapeOp::Reach` without key and parent,
  `TapeOp::Plan` with its node (the rule read by node). Publication:
  `Arc<ConfiguredNode>` in the configured map and `Ct1Ok` (848-byte nodes
  were copied, ~1 KB table slots). Pass 1 1.25 → 0.75 s, tape 0.52 → 0.35 s,
  publication 0.58 → 0.36 s.
- **Planning tail**: the thaw's `apply_memos` moves memo values out when it
  holds the last reference; the top-level loop's per-target runfiles sets
  are dropped on the dropper thread.

Measured (2026-11-13, ~/code `80d6724f3a` private clone, non-LTO release,
host load 35–50, plan.start-relative): the graph dropped 7.6–7.7 → 6.3–6.6 s;
the deferred walk then takes ~1 s longer (CPU-bound on a loaded host:
~80 core-s), so `plan.built` moved 16.9/18.3 → 16.8/17.1 s and `INFO: Elapsed
time` 18.3–19.7 → 17.5–18.3 s (one outlier 21.5 s), RSS 9.6 → 9.5 GB.
Identical: action dumps of `build` and `test --nobuild` (vs main's walk),
the record mode's dump (timings aside); `PARITY_VERIFY`+`REVERSE`,
`VERIFY_DELTA`/`ARTIFACTS`, `EVAL_VERIFY` (`--memory-limit=40000`) clean.

Tried, not kept: the configured targets published on a helper thread beside
pass 1 (publication −0.2 s, pass 1 +0.12 s: memory contention); 4 scratch
engines instead of 2 (no gain).

What bounds phase 1 now: the pool (~5 s on a loaded host), then ~1 s of
linearizer alone (per requested target: pass 1, tape, compatibility); after
it the deferred walk is the largest serial-start item (the in-phase walk of
task D: the sequential thread is idle for much of 2–5 s now).

### eval-coverage: the walk fallbacks onto the evaluator

`eval::select`'s coverage fallbacks, removed one by one; each plans with
the walk's output byte for byte (stdout, stderr, exit code, the action
dump).

**`--keep_going` / `-k`** (step 1). The evaluator runs without its
frontier-only mode (every requested target is evaluated). The tape feeds
the walk's keep-going bookkeeping (`keep_going::State`) in its order
(`driver::KeepGoing`): each `Reach`'s edge (the walk's
`record_keep_going_edge`), each requested label's first computed key, and
a failed requested label's root-cause error where its segment ends
(`pass2::Op::KeepGoingFailure`: after the phase 2 of the flushes before
it; the dependency flag from pass 1's active chain at the segment's end).
A config_setting with Starlark `flag_values` fails under `--keep_going`
only when one of its own flag keys failed (genuine Bazel 9.3.1:
ConfigSetting depends on the flag's ConfiguredTargetValue;
`tests/keep_going_flag_flush.rs`, docs/KEEP_GOING.md) — not, as the walk
did before (the eval-coverage parity series), whenever any target of its
flush failed. The flag's failure is the config_setting body's own
(`keep_going::State::failure_of`, the walk's `plan_pending`; the
evaluator's `flush_pending`: a pooled attempt needs its flags' `Ct2`
values, which exist only for flags whose phase 2 succeeded — planned or
speculated —, else the sequential pass walks the deferred flushes and
reads the flag's failure), so the evaluator memoizes it like any error
and keeps deferring flushes under `--keep_going`. A requested target whose
own select() keys fail is the target's own failure (no `Analysis
failed`), also genuine's.

Also reproduced:

- a body failing past its `Done` (its attribute aspects fail after the
  configured node is published): the walk unpublishes the node
  (`Host::unpublish_node`; before, a later `-k` reach was a memo hit of a
  node never planned and phase 2 failed with `internal analysis order
  error`), pass 1 likewise at the body's `Error` past its `Done`.
- an error whose text names the walk's path (a dependency cycle) of a
  node memoized from an earlier requested target: the walk's re-analysis
  words it (`Coord::keep_going_reanalysis`, errors with an open chain
  payload only).

Measured (~/code `80d6724f3a` private clone, fast release build, 48
threads, warm, host load ~15–20; `build --nobuild -k //src/...`):

| | walk | eval |
|---|---|---|
| clean tree | 69.2 s, 9.04 GB | 60.1 s, 9.65 GB |
| a phase-2 failure in `//src/beyondwork.ai/utils/bwerrors` (287 direct dependents) and a phase-1 one in `utils/ptr` | 63.9 s, 8.53 GB | 57.5 s, 9.07 GB |

Identical: the stderr with the action dump (4,857,248 lines) of the
injected run. The evaluator's phase 1 is done at 10.6 s (all 2,357
flushes deferred); the deferred walks' phase 2 then takes 38 s: under
`--keep_going` phase 2 neither commits ahead (P4) nor runs frozen walks
(a failure must skip its dependents at its turn), on either engine — done
since on the evaluator ("eval-keepgoing-speed" below).

**cquery** (step 2). Every capture write of phase 1 is a body's op
(`Event::CqueryEdge`, `Event::Cquery`: rules and incompatible targets,
aspect applications, requests, aspect targets and propagation, an aspect's
toolchain-context targets), applied to the engine's capture as a tape
effect (in the walk's order, after the deferred flushes before it). The
capture's ids are assigned in the walk's order, so a body gets symbols
(`cquery_ops::Symbols`, interned by content: an application by its base,
descriptor and required applications; a toolchain context by its
configuration, aspect and candidates) that the replay maps to the ids
where the op making them is applied (`cquery_ops::Replay`). A toolchain
context's candidates are computed in the body (the registered execution
platforms peeked: its resolution needed them just before); the replay
keeps the captured rules among them, as the walk does then. The cquery
root checkpoint (`BAZEL_RS_CQUERY_ROOT_CHECKPOINT`, experimental, serial
only: `root_cut` declines with more than one loading thread) is the
driver's: after each completed requested target, the walk's `root_cut`
with pass 1's first successful registration collection
(`Pass1::first_toolchains`); an accepted query drops the partial phase 1.

Measured (~/code, as above): `cquery --output=X 'deps(//src/rust/...)'`
for label, label_kind, jsonproto, proto, textproto, build, graph,
transitions, files, starlark: stdout and stderr identical, 13–17 s on both
engines (pre-analysis dominates); `cquery 'deps(//src/...)'` (263,240
lines, identical): walk 114.5 s, eval 116.3 s — the evaluator's phase 1
ends at 16 s, then cquery's semantic phase 2 (73 s) runs without commits
ahead or frozen walks on either engine (`semantic_only`). A failing
cquery (`deps(//src/beyondwork.ai/bworker/...)` with a missing package):
walk 3.6 s, eval 13.5 s (the evaluator does not stop at the first error
fast; pre-existing for every failing request).

**aquery / print_action** (step 3). The action capture is phase 2's
(`aquery_owner` at every commit, the planned nodes and top-level files
after the walk): the engine's code on either engine. With cquery's
capture on the evaluator, nothing was left: the fallback is removed.
Measured (~/code): `aquery //src/rust/graphlake/...` (text, jsonproto),
`--output=summary 'deps(//src/rust/graphlake/...)'`, `--output=textproto
//src/beyondwork.ai/utils/...`, `print_action`: identical stdout/stderr,
8–21 s on both engines (an aquery's phase 2 has no commits ahead or frozen
walks either: its capture is the coordinator's).

**`--profile`** (step 5, done in eval-profile: "eval-profile: `--profile`
on the evaluator" below). Before it, under
`BAZEL_RS_ANALYSIS=eval` the evaluator plans it with ordered flushes and
no speculative flag phase 2s. On a small workspace the profile's events
are the walk's but for the package-loading lane (`eval-N` threads instead
of `bazel-rs-prefetch`: which worker loads a package is scheduling either
way). On ~/code (`build --nobuild --profile //src/...`) it is slower than
the walk (49.0 s against 46.6 s) and the event multiset differs: the
pool's package loads add `package creation` spans the walk's prefetch
does not have (and lack some it has: its loads that phase 2 needed), a
few `configured target` spans recur, 32 more lanes. Canonical spans would
need the evaluator's loads and phase-2 spans emitted at their tape
positions (the deferral's ordering problem) — left with the fallback.

**Top-level aspects** (step 4: `--aspects`, the validation aspect of
`--experimental_use_validation_aspect`). The evaluator plans the
requested targets; the aspects' phase 1 (`analyze_aspect_applications`
on each requested target that analyzed: the applications' own attribute
dependencies and propagation) is then the walk's, on the state the
evaluator's phase 1 left (`Engine::analyze_top_level_aspects`, the tail of
`analyze_requested`): published configured targets, memos, plan, tracker
and keep-going state are the walk's at that point, the deferred flushes
all walked. Their phase 2 (`plan_aspect_dependency`) is the common
planning code. Measured (~/code): `build --nobuild
--experimental_use_validation_aspect //src/...`: walk 47.2 s / 8.96 GB,
eval 21.0 s / 9.66 GB, the action dump (6,486,168 stderr lines) identical;
`build --nobuild --aspects=@rules_rust//rust:defs.bzl%rust_clippy_aspect
--output_groups=clippy_checks //src/rust/...`: 8.3 / 8.0 s, identical.

### eval-keepgoing-speed: `--keep_going`'s phase 2 through the merge buffer

Under `--keep_going` the evaluator's pass-2 walks are frozen walks through
the T3 merge buffer like any other (`Engine::keep_going_buffered`;
`BAZEL_RS_EVAL_KEEP_GOING_FROZEN=0` walks on the pipeline at the turn, as
before and as the walk engine does). The buffer never commits ahead of the
turn — it merges in plan order —, so every keep-going decision is the
cursor's, at the entry's turn, exactly where the walk makes it:

- **Skips.** Before it classifies or claims entry `i`, the cursor asks
  `keep_going_state.dependency_failed(key)` (the phase-1 edges; every
  dependency merged or failed before, the plan being a post-order). A
  skipped entry's job never runs if it is still idle or queued
  (`Board::claim_skipped`: `IDLE`/`QUEUED -> CLAIMED`); a running one is
  waited for. Its held console and effects are dropped (the walk never runs
  a skipped implementation), its classification's lookups applied as an
  at-turn entry's are. Its dependents are never readied by it (it publishes
  nothing), so they come to their turns without jobs and are skipped there.
- **Failures.** A merge's error (a prepare or implementation error a job
  returned; a conflict, partial share or lowering failure found by the
  cursor's rebuild of the delta — the walk's own commit code, so the walk's
  partial state) is recorded as the entry's own (`fail_own`) and the walk
  goes on; a success is `planned`. Errors are listed in that order, as the
  walk's.
- **Withdrawal.** A job may have published results before its entry fails
  at its merge (a conflict found only there) or is skipped (a running job
  waited for): its `PlannedResults` entry and the provisional index entries
  stamped with its plan index are withdrawn (`PlannedResults::withdraw`,
  `ConcurrentArtifactIndex::withdraw`). The walk never registers a failed
  target's outputs, so a later entry sharing such an output registers it
  as its own: its delta's shared outputs are localized by the sweep against
  the producers (New, not Shared), a read of a withdrawn provisional entry
  differs at its merge and is built again. What the walk filled from its
  results goes too: the dependency views, `Target` identities and native
  output groups of its label and output labels (in its configuration or
  one delegating to it) and its published output-file declarations (the
  planning state's again), so no later prepare — a job's or one at its
  turn — reads them. The walk-end check that no provisional entry is left
  holds; a provisional source entry another publication's stamp lowered is
  kept.
- **Who read it.** A job's requirements (the keys its prepare reads) are
  phase-1 edges of its entry, so a reader is skipped at its turn (debug
  builds check it at each withdrawal and each merge of a job under
  `--keep_going`). An attribute aspect's own dependencies (its label
  attributes, toolchains) are **not** edges of the rule carrying it (phase 1
  pops the rule before it analyzes them), so an aspect job records every
  key whose published results its applications read
  (`AspectRecord::reads`); if one failed at its merge, the placement is
  left to the rule's turn (`place_aspects` → prepared there, reading what
  the walk reads). Test:
  `eval_buffer::keep_going_an_aspect_dependency_failing_at_its_merge`
  (an aspect's `_cfg` target conflicting at its merge after publishing;
  each of the two fixes alone fails it).
- **Lowerings** stay undeferred under `--keep_going` (a failing lowering
  fails its entry at its turn): the workers' deltas lower their actions in
  their jobs (no lowering pool in `SharedView`), the cursor's own commits
  inline; the walks get a quarter more workers for it (16 → 20,
  `frozen_workers`).
- **Genuine order**: fail fast stays off under `--keep_going`, and the
  buffer streams no job's console there (`Board::streams`): an entry
  skipped at its turn whose job ran never prints; the console keeps the
  plan order.

Also: `keep_going::State`'s sets are FxHash-ed and `dependency_failed`
answers at once while nothing failed; the plan tail's per-target action
ids (`KeepGoingPlan::targets`, 6M top-level artifacts on ~/code) are sorted
once per label instead of a `BTreeSet` per label (0.55 → 0.09 s, both
engines).

Tests: `eval_buffer::keep_going_skips_and_failures_are_decided_at_the_cursor`
(a heavy phase-2 failure shared by several requested targets, a phase-1
failure, a conflict whose loser has a reader, an entry failing at its merge
after its job published an output a later entry shares, and a dependent
whose job ran on it) and `keep_going_with_a_failing_aspect_through_the_merge_buffer`,
each against the walk at 1/2/8/32 threads, with jitter, restarts, a window
of 3, classification jitter, `VERIFY_DELTA`, `PARITY_VERIFY`/`REVERSE`, the
sweep off, aspect jobs, the genuine order, a snapshot miss recording, and
the switch off; `eval_keep_going` compares every case with all pass-2 walks
frozen too. Found on the way and fixed on both engines (`Engine::merge_delta`
under `--keep_going`): a conflict on an entry's *second* output left its
first registered (the failed commit's partial state), and a later entry
sharing that first output failed planning with `missing producing action`;
a failed commit now registers nothing (genuine-captured
`tests/keep_going_conflict.rs`). And an attribute aspect's own
dependencies are its rule's keep-going edges on both engines (the rule is
skipped when one fails, genuine-captured
`tests/keep_going_aspect_dependency.rs`; before, its prepare failed with
`internal analysis order error`).

Measured (2026-11-13, ~/code `80d6724f3a` private clone, non-LTO release
on main 891a1d43, 48 threads, warm, snapshot off, host load ~25–28,
alternating; `build --nobuild`):

| | `BAZEL_RS_EVAL_KEEP_GOING_FROZEN=0` (= before) | after |
|---|---|---|
| `-k //src/...`, clean tree | 56.0 s, 9.50 GB | 17.7–18.9 s, 9.63–9.66 GB |
| without `-k` (same session) | 17.1–17.7 s, 9.40–9.51 GB | unchanged |
| `-k`, injected phase-1 (`utils/ptr`) + phase-2 (`utils/bwerrors`) failures | walk 61–71 s | 18.2 s, 9.07 GB |
| `-k`, snapshot `record` (a clean plan is recorded) | walk 74.8 s | 49.7 s, 9.68 GB |

Identical walk vs eval: stderr with the action dump of `-k` on the clean
tree (6,486,165 lines), with the injected phase-1 + phase-2 failures
(4,857,255 lines: 2 root causes, 926 requested targets not analyzed) and
with an injected merge-time conflict (`utils/collections`, 6,486,679
lines: the loser and its dependent skipped after its job ran); the encoded
plan of `-k` under `BAZEL_RS_SNAPSHOT=record` (`BAZEL_RS_SNAPSHOT_PLAN_OUT`,
480,544,875 bytes) and its stderr. (Max RSS with the action dump: 11.4 GB
eval, 11.0–11.2 GB walk — the dump's own; without it ≤ 9.7 GB.)

Again after the review fixes, on main 1b699a58 (same clone, host load
~11–16): `-k` 17.8–18.3 s / 9.68–9.79 GB against 17.2–17.7 s / 9.46–9.52 GB
without; injected phase-1 + phase-2 failures 18.9 s / 9.25 GB, the
merge-time conflict 18.3 s / 9.73 GB; `record` eval 51.8 s, walk 76.2 s.
The stderr with the action dump is identical walk vs eval on the clean
tree, the injected failures and the merge-time conflict, as is the encoded
`record` plan.

Not done: the pipeline's commit ahead under `--keep_going` (walks shorter
than `BAZEL_RS_EVAL_FROZEN_PREPARES`' 2,048 entries, and the walk engine,
still plan at the turn there); lowerings deferred under `--keep_going`.

### Task D, the in-phase walks (eval-speed, round 4): measured, off

The merges of phase 2 inside phase 1: while the sequential thread waits
for the pool (`Bodies::idle`, a linearizer step with nothing left), it
walks the deferred segments (`Coord::in_phase_walk`, `catch_up` to the
first segment end at least `BAZEL_RS_EVAL_INPHASE_MIN` entries on, 8,192 by
default; the segments' ops are known, a walk ends at a segment end). With
early boards (`BAZEL_RS_EVAL_EARLY_CT2=1`) a walk waits until the boards up
to its end have finished their jobs but `BAZEL_RS_EVAL_INPHASE_PERCENT`
(15) of their entries; it takes those jobs (`EarlyCt2::hand_over`) and the
boards reaching past its end go on: their entries before it are fenced off
(`Board::fence`: no job below it starts any more; the running ones are
waited for; `SeqCst` on both sides), and the walk board's publications
ready their waiting entries (`Board::next`). New early boards stop above
`BAZEL_RS_EVAL_EARLY_CT2_RSS_MB` (7,000) of RSS while in-phase walks run.
Off with `--keep_going`, the tracker, a recording (as early boards);
`BAZEL_RS_EVAL_INPHASE_WALK=always` also walks after each requested target
(the tests' hook: a small workspace's pool finishes in round 1, the
sequential thread never waits).

Measured (2026-11-13, ~/code `80d6724f3a` private clone, non-LTO release,
`build --nobuild //src/...`, snapshot off, host load 15–37,
plan.start-relative, alternating; `A` main `b34c5ac6`):

| | A | in-phase, own jobs, gated (8,192) | gated, `_MIN=2048` | ungated (8,192) | early boards | early + in-phase |
|---|---|---|---|---|---|---|
| `INFO: Elapsed time` | 17.2–18.4 s | 17.6–18.0 s | 17.6–18.0 s | 17.4–18.4 s | 19.8–21.0 s | 17.8–21.3 s |
| graph dropped | 5.9–6.9 s | 7.0–7.3 s | 7.2–7.7 s | 6.9–7.4 s | 6.9–7.2 s | 6.9–7.4 s |
| deferred walk ([n, 119,091)) | 5.6–5.8 s | 4.9–5.1 s | 4.6–5.0 s | 4.8–5.1 s | 7.1–7.6 s | 5.5–8.1 s |
| max RSS | 9.4–9.6 GB | 9.4–9.5 GB | 9.4–9.5 GB | 9.5 GB | 9.5 GB | 10.3–10.4 GB |

(Gated: not inside a sequential attempt, the repository lane quiet for
`BAZEL_RS_EVAL_INPHASE_QUIET_MS`, 200 ms by default.)

Identical with in-phase walks (own jobs and early boards): the action
dumps of `build` and `test --nobuild` (vs main's walk);
`PARITY_VERIFY`+`REVERSE`, `VERIFY_DELTA`/`ARTIFACTS`, `EVAL_VERIFY`
(`--memory-limit=40000`) clean. A recording never walks in phase (the
snapshot miss and the record dump are main's path).

**Why it does not pay** (the timeline, `BAZEL_RS_EVAL_TIMELINE=1`):

1. **Little of the plan is final while the sequential thread waits.** The
   plan is 22k entries at ~2.5 s, 28k at 4 s, 37k at 5 s, then 37k → 133k
   between 5.0 and 5.9 s (the bulk of the requested targets linearized one
   after the other once the pool is done). The idle window can walk ~30% of
   the deferred walk's entries; their share of the walk's time is ~1.7 s at
   most (the walk's progress marks: 30% at 1.7 s).
2. **The sequential thread is not idle: it is the repository lane and the
   coordinator.** A walk holds the coordinator's lock (it walks on
   `Coord::engine`): the CsMatch speculations wait (lock waits 0.85 →
   1.4–1.9 s); and the lane's repository fetches (`Evaluator::lane_work`,
   only this thread, never under the coordinator's lock) wait for the walk:
   "a probe claim waited for" 5.3 → 7.5 s, probes going on until 3.6 s
   instead of 2.0 s. Gated (lane quiet, no attempt open) the probe waits are
   main's again, but the lock waits stay (0.8 → 2.2 s: a walk whose jobs are
   not done holds the lock 150–250 ms), requested #75 is evaluated 0.6–0.8 s
   later; the gain in the deferred walk (−0.7 s) goes into phase 1
   (+0.5–0.8 s).
3. **Early jobs do not shorten the deferred walk.** With early boards the
   walk took 79k of 119k jobs and still ran 5.2 s (`BAZEL_RS_TIMING`:
   cursor CPU 3.55 s, claim waits 2.09 s vs 3.61 / 1.94 s without): what
   early boards leave (attribute-aspect rules, entries at their turn such
   as `cc_build_info`) and everything that depends on them are run by the
   walk anyway, in a chain behind the cursor. Their cost is phase 1's:
   configured-target publication 0.45 → 0.81 s (each board's fork makes the
   next publication copy the `Shared` tables), the pool slower, RSS +0.9 GB.

What it would take (in order): aspect jobs on early boards (a shared
`AspectTable`) so that the early prefix is complete; a walk that does not
hold the coordinator's lock and lets the lane run (the planning state and
the phase-1 tables apart from `Coord`, or the lane served from the
cursor's waits); forks without copies (layered phase-1 tables). Until then
the deferred walk is bound by its cursor's CPU (~3.5 s) and the chains
behind entries the early boards cannot run.

### Task B, round 5: aspect walks on the workers (eval-speed, round 6)

After the sharded tables (round 5) the deferred walk was bound by its claim
waits, the largest `//src/rust/graphlake/server:server_clippy` (0.6–0.8 s):
one aspect job analysing the clippy aspect over its whole closure (its
`deps` are the crate's library, tests, benches and binaries) on one worker,
~2 s, readied 1.4 s before the cursor reached it.

- **Walks handed out** (`BAZEL_RS_T3_ASPECT_HELPERS`, on; `0` off; `all`
  also for aspects whose analyses are cheap, the tests' setting): an aspect
  job's prepare hands the aspect-applied edges after its first to the
  walk's workers (`PrepareCx::spread_edges`, before `prepare_custom`'s edge
  loop), and so does each application it plans with the base rule's edges
  (`AspectCx::spread`, before `plan_application`'s edge loop). Each such
  dependency is walked ahead once per walk (`Board::spread`, at the job's
  queue priority; one that stops short — an unpublished dependency, an
  error — may be handed out again by the job's next run) by
  `aspect_jobs::helper_walk`: the coordinator's recursion over a throwaway
  `FrozenAspects` at the job's plan index (so the ranges its reads narrow
  are the job's), whose analyses fill the walk's `AspectTable`
  (single-flight; a walk ahead handing out its own edges in turn). Its
  lookups, records, sources and effects are dropped (isolated). The job
  walks on as before: an application in the table is a memo hit, one being
  analyzed is waited for, one not started is analyzed by the job. Its
  record (placements, subs, `Target` values, ranges) and its placement do
  not change: an entry filled by a walk ahead is what another job filling
  it first gives (the table's sharing between jobs, as before). Not while
  the tracker runs or the snapshot records (a walk ahead's lookups would be
  dropped while the view memos it fills hold them), nor for aspects whose
  analyses average < 1 ms (`parallel::aspects::cheap`: rustfmt; their walk
  costs more than their analyses — `all` on ~/code: no gain). ~/code: ~210
  walks ahead per build, `server_clippy`'s wait gone.
- **After the review**: a queued walk ahead holds the board weakly (one
  still queued when the walk ends keeps neither the board nor the frozen
  view: `Engine::thaw` takes the view back whole; debug builds assert that
  a finished walk's view is held by the board and the engine only), and a
  running one stops at its next dependency walk or analysis once the walk
  ends. A walk ahead has no effect (`isolation.finish()`: no console, no
  repository roots, no sentinel — debug builds assert it,
  `helper_effects=` counts it). The source files a walk ahead resolved are
  applied at its job's merge beside the job's own (`AspectTable::helper_sources`,
  idempotent). **The invariant that makes this insurance only**: a job
  never needs a source lookup inside a subtree it answers from the table
  (a memo hit) — `dependency_walk` looks up only the labels of base rules,
  their alias chains' ends and toolchain implementations, each the label of
  a configured target analyzed (and its lookups applied) at that target's
  own merge, earlier in plan order than the job (a post-order); the same
  already held for an entry another job filled first.
- **The cursor**: `SingleFlight` keys are hashed once (a
  `hashbrown::HashTable` of entries with their hash, the shard picked by the
  same hash: every memo of the walk); a placement places or checks each
  table entry once (met again through another application's subs: nothing
  to do; profile: the table lookups of `place_aspects` 68 → 44 samples); a
  shared action's dropped lowering (its lowered nodes) is freed on the
  planning dropper thread, not at the cursor's adoption.
- Tried, not kept: the job queue's chain priority shifted (no tie at 0 for
  long chains early in the plan) with `BAZEL_RS_T3_CHAIN_WEIGHT=4096`
  (the `//src/python:web` chain's wait gone, the walk unchanged: −0.05 s,
  noise); 24 frozen-walk workers (walk −0.15 s, Elapsed unchanged, +0.2 GB);
  `BAZEL_RS_T3_ASPECT_HELPERS=all`.

What bounds the walk now: work ≈ 16 workers' throughput (`last_job` 0.25 s
before the end), the cursor's CPU 3.0–3.2 s, waits ~1 s in many short
chains (python `:web` 0.15–0.2 s: its own compute ~0.4 s readied late by
pip packages queued 1.2 s; `@ansible…//:srcs` 0.09 s).

Measured (2026-11-13, ~/code `80d6724f3a` private clone, LTO release,
`build --nobuild //src/...`, snapshot off, alternating, host load 32–63;
before = main `891a1d43`):

| | before | aspect walks + cursor |
|---|---|---|
| big deferred walk (119,091 entries) | 4.83–5.38 s | 4.11–4.21 s |
| its cursor's CPU | 3.20–3.41 s | 2.82–3.02 s |
| `INFO: Elapsed time` (no diagnostics) | 17.10–17.47 s | 16.57–16.71 s (one 20.5 s under load) |
| max RSS | 9.41–9.54 GB | 9.47–9.66 GB |

Snapshot miss (no dump, non-LTO): 9.75 GB before, 9.79 GB after. Identical:
the action dumps of `build` (also under `BAZEL_RS_PARITY_REVERSE=1`, and
on a snapshot miss) and `test --nobuild` (vs main); `BAZEL_RS_T3_ASPECT_JOBS=verify`
+ `BAZEL_RS_VERIFY_DELTA` (`coordinator_rejects=4`, as main), `PARITY_VERIFY`
+ `REVERSE`, `VERIFY_DELTA` + `VERIFY_ARTIFACTS`, `EVAL_VERIFY`
(`--memory-limit=40000`) clean. `tests/eval_buffer.rs`: two matrix runs
with `BAZEL_RS_T3_ASPECT_HELPERS=all` (jitter, restarts; reverse with
`PARITY_VERIFY`) and the walks ahead counted in
`attribute_aspect_applications_analyzed_ahead_replay_in_order`.

### Round 7: drops, the tail, link policies, publication (eval-speed)

A fresh profile of `build --nobuild //src/...` (~/code, snapshot off;
`pprof` with a per-thread wall-clock sampler of the sequential thread and
the cursor) found the time in serial drops and a few quadratic or
per-call costs rather than in one large stage:

- **Publication of a job's shared outputs** (`publish_starlark_results`):
  each output meeting an earlier entry's scanned the delta's ops for its
  own artifact (`Path` equality): quadratic in large deltas (a third of
  the walk workers' samples). The delta's artifacts are indexed by exec
  path once per publication (the first in op order wins, as the scan's).
- **Drops off the critical path** (the planning dropper thread): phase
  1's coordinator store, CT1 tables and transition inputs (walk end →
  phase 1 done 0.2 → 0.02 s), the node keys and published memo prefix at
  the deferred walk's start, the frozen walks' results, sweep reads and
  input memos at the tail's end, the top-level deduplication set,
  `--nobuild`'s planned nodes (0.25 s in `execute`), and at each Starlark
  merge the worker's kept analysis and the exec groups' table (~8 % of the
  cursor).
- **The planning tail**: the prune marks an id reached by its last node
  (one lookup per edge) and looks the roots' and dependencies' positions
  up on workers (`reachable_positions`; by id, as before, when one is
  missing, for the same error); the executed runfiles manifests are found
  there; the input checks prefilter paths by their last component
  (`PathFilter`: 8 bytes of the last component, no full normal-form
  hash); the hidden owners are a mask; `Runfiles::all_artifacts`
  deduplicates by hash (a `BTreeSet` of `File`s before).
- **Link policies** (`RepositorySet::link_policy`, one per package load
  with a glob): the canonical materialized roots were listed and looked up
  again whenever a root began to count (thousands of roots, all through
  phase 1: 11 % of phase 1's samples). Only the roots new since are
  listed and canonicalized, as the next chunk of the shared `RootList`; a
  policy's roots are those of the latest visit (roots only begin to
  count, so that is a snapshot of them). This also cut the speculations'
  flag phase 2s on the scratch engines (their native commits'
  `source_target`): phase 2 2.5 → 0.9 s in all, the slowest 1.0 → 0.26 s.
- **Declared outputs** (`validate_declared_outputs`, on the workers): the
  source directories on the outputs' ways are classified once per target
  (`copy_to_bin` of thousands of files stat'ed every directory for every
  file; ~20 % of the walk workers' samples), not while the analysis
  snapshot records (each lookup is an observation there).
- **The linearizer's publication**: `source_targets` (SipHash),
  `deferred_duplicates` and `configured_rules` (BTreeMaps) are FxHash
  maps; the interner hashes a key once (256 shards).

Measured (2026-11-14, ~/code `80d6724f3a` private clone, non-LTO release,
`build --nobuild //src/...`, snapshot off, warm, alternating, host load
12–19; main = `f8a74027`):

| | main | round 7 |
|---|---|---|
| `INFO: Elapsed time` | 16.80–17.40 s | 14.48–14.92 s |
| graph dropped (plan.start-relative) | 6.55–6.69 s | 5.70–5.90 s |
| walk end → phase 1 done | 0.21–0.25 s | 0.02 s |
| tail walk (`BAZEL_RS_TIMING`) | 1.3 s | 1.0 s |
| `plan.tail.status` → `execute.end` (`BAZEL_RS_TIMING`) | 1.48–1.63 s | 0.69 s |
| max RSS | 9.48–9.57 GB | 9.66–9.74 GB |
| snapshot miss (`on`, store emptied) | 46.5 / 47.0 s, 9.76–9.77 GB | 44.9 / 46.1 s, 9.76–9.79 GB |

(RSS +0.15 GB: the tail walk starts while the dropper thread still frees
phase 1's tables.) Identical: the action dumps of `build` and `test
--nobuild` (vs main's walk), the record mode's dump (timings aside);
`PARITY_VERIFY`+`REVERSE`, `VERIFY_DELTA`/`ARTIFACTS`, `EVAL_VERIFY`
(`--memory-limit=40000`) clean.

Not changed, measured: the deferred walk (~5 s) did not move with the
workers' CPU cut above (its cursor's merges, `sweep::adopt` ~25 % and
`merge_ops` ~13 % of the cursor, and the chains: `//src/python:web`'s
~0.4 s job, `server_rustfmt`'s ~0.85 s aspect job); 24 walk workers
−0.2 s at +0.2 GB. Left: the linearizer alone after the pool (~1 s:
pass 1, `publish_ct1`'s `UnloadedToolchainContext` clones, the tape),
the repository store's per-invocation tree verification on the
sequential thread (`materialize_registry`/`tree_matches`, its file lock),
the top-level runfiles listing (bound by the largest target, ~0.17 s).

### Round 8: the thaw, workers per walk, view registrations (eval-speed)

Measured first (~/code `build --nobuild //src/...`, snapshot off, main
`a8062a5e`): the deferred walk (~4.4 s) is bound by its jobs, not the
cursor (`last_job` ≈ `total`; a faster cursor only waits longer on
claims, e.g. with selective lowering drains or more lowering workers);
some stretches are throughput-bound (24 workers −0.3 s), the rest
dependency chains. The workers spent ~12 % re-registering a dependency
view's artifacts on every hit (a write lock per artifact). The thaw
applied every memo on one thread (0.4 s); the tail's freeze looked up
130k keys on one. Phase 1's linearizer alone ~0.6–0.9 s after the pool.

What changed:

- **Workers per walk**: the pool's job queue bounds the jobs running at
  once; the deferred walk runs on 24 workers, the planning tail on 14
  (its jobs — the requested tests and binaries — set the resident peak:
  16 workers 9.7 GB, 14 9.6 GB for +0.15 s, 12 9.45 GB for +0.3 s),
  others on the frozen walks' cap.
- **View registrations**: an already canonical entry visible to a worker
  prepare is checked under the read lock; a view whose artifacts were all
  found so at an earlier plan index registers none again in that walk
  (canonical entries are never withdrawn, their stamps only lower).
  Deferred walk 4.1 → 3.8–3.9 s, its CPU −10 core-s.
- **Thaw and freeze**: the memo tables applied on scoped threads, the
  walk-end view artifacts and the walk's aspect table to the dropper
  (thaw 0.40 → 0.16 s); `PlannedResults::catch_up` on scoped threads.
- **SipHash off hot order-free maps** (the board's plan index built at
  each walk's start, `analyzed_sources` in the pass-2 ops, console
  owners, loaded functions, package-load label memos), toolchain contexts
  behind `Arc` (publication), quadratic scans as sets (a rule's orphan
  check, cc compile inputs over a toolchain's `all_files`), the repo
  mapping manifests' owner repositories memoized.

Measured (2026-11-14, non-LTO, alternating, host load 22–33): `INFO:
Elapsed time` main 14.29–14.56 s, round 8 (before the tail's 14 workers)
13.44–13.75 s; the deferred walk 4.9–5.0 → 4.0–4.2 s (timeline,
graph dropped → walk end). Max RSS 9.62–9.72 → 9.57–9.58 GB with the
tail's 14 workers. Identical: the action dumps of `build` (also
`PARITY_REVERSE`) and `test --nobuild`, the snapshot miss's dump;
`PARITY_VERIFY`+`REVERSE`, `VERIFY_DELTA`/`ARTIFACTS`, `EVAL_VERIFY`
(`--memory-limit=40000`) clean.

Tried, not kept: draining the lowerings before pass-2 ops only when an
op is ordered with them (no gain: the cursor waits on claims instead); a
drop barrier before the tail (0.2 s, peak unchanged); a second dropper
lane for the cursor's per-entry drops, jemalloc decay settings, a tail
window of 1–4k entries (peak unchanged or the tail slower).

Left: the `cc_build_info` entries' deltas fall back (`delta_workspace_status`)
so their results are not published and their dependents' chains wait at
the cursor (~0.1 s); the `zig_config` package load (~0.6 s on one pool
thread, the pool idle behind it at 1.0–1.6 s); the select phase's
pattern loading (~1.5 s, the main thread loads and commits); the
linearizer alone after the pool (pass 1 ~0.4 s, tape ~0.2 s).

### Round 9: the select phase's `.bzl` fan-outs, the registered toolchains (eval-speed)

Measured first (~/code `build --nobuild //src/...`, snapshot off, main
`198236c5`, non-LTO): `select.loaded` 2.4 s. Its critical path was
`//src/ts` on one pattern worker (0.88 s: `@npm//:defs.bzl` loads 1,936
`__links//:defs.bzl` files, each in its own repository — root, ignored
subdirectories, read, parse, evaluation ~0.5 ms each, one after
another), `//src/ts/bport` and `//src/ts/devenv-ui` walking the same
graph at once (0.58 s each), then `//src/website3` (its own hub, 0.84 s)
in a later wave. In phase 1 the pool was idle 0.4–0.9 s and again
1.2–1.5 s: the RegToolchains body expands the registered patterns one
after another (local_jdk, ~45 `toolchain_config_repo` local rules, the
extension groups' commits), and only then analyzes the registered
toolchains; ~/code's first ones (the root module's zig toolchains) pull
the 15,185-file `@zig_config` package (0.6 s of BUILD evaluation on one
thread), which every requested target's toolchain resolution waits for.

What changed:

- **`.bzl` helpers** (`loading::bzl_helpers`, `BAZEL_RS_BZL_HELPERS`, 8
  per unit, `0` off): when a pattern unit's traversal enters a module
  with at least 32 loads the shared cache does not hold, they are handed
  to helper threads (scoped to the unit's load) that load them, last
  first, into the repository set's shared `BzlCache`; the unit's own
  traversal goes on from the first, in order, and finds them there. A
  helper is another pattern worker loading one `.bzl` of a committed unit
  (the same no-demand, reuse-only, committed-unit guards, a BUILD-phase
  loader, its own print sink, roots and observation frame, all
  discarded): whoever evaluates a label first, the entry is the same (the
  cache's invariant), and a module's prints, root and observations are
  stored with it and replayed where the unit's traversal reaches it, as
  for a module another unit evaluated. Sentinels, cycles and depth errors
  are never published; the unit still visits every module itself with its
  cycle, depth and visibility checks. A label one unit's helper took is
  left to it by other units' helpers (`BzlCache::helped`).
- **Registered toolchains hinted as found** (`RegistrationLoader::found`,
  `BAZEL_RS_EVAL_REGISTRATION_HINTS`, `0` off): each pattern's toolchains
  are scheduled on the pool as soon as the expansion finds them (not
  waited for; the body's own hint after the expansion is). `@zig_config`
  now loads from phase 1's start, beside the expansion's chain: done at
  ~0.65 s instead of ~1.55 s.

Measured (2026-11-14, ~/code `80d6724f3a` private clone, snapshot off,
alternating; the host's load 12–60, so single runs vary by ±0.5 s):

| | main `198236c5` | round 9 |
|---|---|---|
| `select.loaded` (non-LTO, `BAZEL_RS_TIMING`) | 2.42 s | 1.46–1.63 s |
| `@zig_config` loaded (plan.start-relative) | 1.53–1.59 s | 0.62–0.72 s |
| `INFO: Elapsed time` (LTO, `BAZEL_RS_TIMING`+timeline, load 12–20) | 13.79–14.51 s | 13.04–13.51 s |
| max RSS | 9.65–9.66 GB | 9.64–9.70 GB |

Identical: the action dumps of `build` (also `PARITY_REVERSE`) and `test
--nobuild` (vs main's walk), the record mode's dump (timings aside);
`PARITY_VERIFY`+`REVERSE`, `VERIFY_DELTA`/`ARTIFACTS`, `EVAL_VERIFY`
(`--memory-limit=40000`) clean; the private lockfile and the hidden
lockfile untouched.

Tried, not kept (no measurable gain at this host's noise): a first wave
of 64 for the re-run batches (more units walk the same graph at once);
the lane requesting every queued blocker's extension group and local
rule ahead plus the registration packages hinted as `Pkg` nodes (the
RegToolchains chain done at 0.88 s instead of ~1.2 s in one run, but the
requested targets' timeline did not move; es-out/lane-ahead-pkg-hints.patch
in the worker notes); 4 or 16 helpers instead of 8.

Left: the RegToolchains chain (the `toolchain_config_repo` local rules
execute one after another, ~5 ms each, ~0.2 s); `//src/ts`'s BUILD
evaluation (0.25 s, `npm_link_all_packages`) and the coordinator's commits
up to the `npm` demand (~0.8 s of `select.loaded`); `java_call_stack` per
rule instantiation (~14 % of BUILD evaluation: a per-file path memo);
`LinkPolicy::anchor` scanning every materialized root per symlink in a
glob (~10 % of `@zig_config`); the linearizer alone after the pool and
the `cc_build_info` fallbacks as before.

### Round 10: the registered toolchains' local rules side by side (eval-speed)

Review follow-ups first: a `.bzl` helper's traversal stops before its
next module once its unit's own traversal is done (`Loader::stop`, an
unpublished sentinel), a label a helper abandoned (not published) or that
was evicted may be helped again, a published failure is never a sentinel
(debug assertion), `PERF-BZL-HELPERS` counts helper loads that ended in a
sentinel. Tests: a failing leaf, a cycle through the hub (unit, helpers
on/off), an unfetched leaf repository (tests/parallel_loading.rs, cold and
warm), an invalid registration after a valid one (tests/toolchains.rs,
hints on/off).

Measured first: the ~45 `toolchain_config_repo` local rules of
rules_java's registrations executed one after another (~5 ms each, 0.45
→ 0.8 s of phase 1) — not on the lane (its queue held one blocker at a
time) but because each was requested only when the sequential pass
reached its package (`wait_eval_local` from the inline driver).

What changed:

- **Parked loads request their blocker at once**
  (`BAZEL_RS_EVAL_LANE_AHEAD`, `0` off): a pool package load parked on an
  extension group or a local repository rule requests that group's
  speculative preparation (the rule's speculative execution) right away;
  the lane and the sequential pass wait for it as before and commit it
  where they did. With the registration packages hinted as `Pkg` nodes
  at the expansion's start, the local rules execute side by side at
  ~0.45 s. local_jdk (it calls `execute()`, never speculated) stays the
  sequential pass's (~0.09 s after round 1). Repository order: only the
  speculations' start moves (they were requested by the same waits a few
  hundred ms later). A rule requested ahead is kept apart from the lane's
  (`eval_local_ahead`): a later pool load parked on it still waits for it
  on the lane, not on the sequential pass. Residuals (review): local
  speculation's stale workspace reads are wider now — the rules start at
  the expansion's start, possibly before a repository earlier in the
  walk's order runs (local rule A `execute()`s and writes `//gen:cfg`,
  local rule B reads it: B's speculation may read the old file; the
  commit does not re-check workspace reads, as for every local
  speculation); and the lane ahead may execute local rules or fetch
  non-local repositories of a group the sequential run would not reach
  (an invalid registration before a valid one without `--keep_going`):
  invisible in the output, the lockfile and the recording (the
  speculation is never committed), like genuine Bazel's batched
  expansion. `BAZEL_RS_EVAL_LANE_AHEAD=0` turns off both the parked
  loads' requests and the registration packages' hints;
  tests/eval_lane_ahead.rs compares on and off.
- **`LinkPolicy::anchor`** finds the longest materialized root containing
  a link target by its ancestors in an index of the roots (it compared
  every root, ~4,000, per symlink): `@zig_config` −30 ms.
- **`java_call_stack`** resolves each module's displayed path once per
  package evaluation: `//src/ts`'s BUILD evaluation 0.25 → 0.22 s.

Measured (2026-11-15, non-LTO, alternating, load 14–20, main + the
follow-ups vs round 10): requested #0 1.58–1.70 → 1.23–1.38 s, graph
dropped 4.98–5.25 → 4.59–4.93 s, `INFO: Elapsed time` (with
`BAZEL_RS_TIMING`) 13.52–13.71 → 12.91–13.19 s; RSS unchanged. Identical:
the action dumps (`build`, `PARITY_REVERSE`, `test --nobuild`), the
record dump, the miss dump; the verify modes clean; the lockfiles
untouched (warm). Cold (fresh cache, a fresh clone and a private copy of
its `MODULE.bazel.lock`, main's installed binary vs round 10, action dump
and record mode): the hidden lockfile and the private lockfile identical
(the private one unchanged), stderr and the action dump identical but for
the rules_python toolchain's store tree hash (its fetch compiles `.pyc`
files with timestamps: a new hash on every cold fetch) and the record
summary's timing and racy counts; the record dump identical with tree
hashes, stat keys and the fetch's random `/tmp/rules_python_pycache/<n>`
directory masked; cold wall 226.8 s (main) vs 229.1 s.

Left: round 1 ends with `@zig_config` (~0.55 s of BUILD evaluation: label
conversion and globs); the linearizer alone after the pool (~1 s: pass 1's
lookups in the store's hash maps, tape growth); the deferred walk's last
~1.5 s on the cursor's CPU (`merge_starlark`); `cc_build_info`'s fallbacks.

### Round 12: the linearizer's lookups, plain label texts (eval-speed)

Measured first (~/code `build --nobuild //src/...`, snapshot off, main
`84ec336d`, non-LTO): after the pool ends (~3.3 s of phase 1) the
linearizer runs alone for ~1–1.3 s on one core (pass 1, the tape,
publication: ~0.73, ~0.35, ~0.39 s over the whole phase); round 1 ends
with `@zig_config`'s BUILD evaluation (~0.55 s on one pool thread, the
pool idle behind it), most of it converting the label texts of its
filegroups' globs (each file's text in several filegroups).

What changed:

- **Pass 1's lookups**: the store's tables by node (keys, transcripts,
  memo results, carried events, the released and replayed sets) and the
  CT1 values by node are vectors indexed by node id (ids are dense: the
  interner's arena), not hash maps. A configured key is hashed once per
  first visit (looked up at its first reach, inserted at its `Done` with
  the same hash), a canonical node is cached by node at its `Done`, the
  memo set is a bit set, the toolchain implementations are looked up in a
  hashed copy of the ordered output map, the chain is scanned for a cycle
  only when the reached node has no transcript yet, and the tape's buffer
  keeps its capacity across steps that yield. A failure past a body's
  `Done` that unpublishes its key also clears the canonical cache (a
  variant that cached the key's node looks it up again).
- **Plain label texts**: the native converter resolves a plain relative
  target name (`lib/std/a.zig`: no `@`, `:`, `//` or `/.`, ASCII letters,
  digits and `_-.+/=,~#`, not starting with `/` or `.`, not ending with
  `/` or `.`) in its package directly — the canonical text and the
  resolution size bound the full parse gives (tested against it over a
  corpus of edge cases and 20,000 random texts) — without the per-package
  memo and the repository mapping (`BAZEL_RS_PLAIN_LABELS=0` off).

Measured (2026-11-15, non-LTO, alternating, host load 14–26): pass 1's
total 704–731 → 421–471 ms; graph dropped 4.37–4.70 → 3.96–4.27 s;
`@zig_config`'s BUILD evaluation 518–607 → 452–497 ms. Identical: the
action dumps (`build`, `PARITY_REVERSE`, `test --nobuild`), the warm
record dump, the snapshot miss's dump; `PARITY_VERIFY`+`REVERSE`,
`VERIFY_DELTA`/`ARTIFACTS`, `EVAL_VERIFY` (`--memory-limit=40000`) clean.

Tried, not kept: publishing a large batch's configured targets table by
table on scoped threads (configured-target publication 256 → 237 ms).

Left: the deferred walk ends at its last job (the cursor is not its
bound); its cursor still commits the 936 genrules at their turn (~0.45 s
of its CPU: the tools' runfiles trees and their input groups);
`cc_build_info`'s deltas fall back (`delta_workspace_status`, then its
build-info actions) and the chains through `cc-compiler-k8` wait for its
merge (~0.14 s of the cursor's 0.39 s of waits); `@zig_config`'s store
verification (~12 % of its load) and the canonical label parses of its
targets' inputs (~19 %).

### Effort

| Step | Work | Estimate |
|---|---|---|
| T2a | `Ct2` body on the pool over node reads (`PlanReads` over needed values, output-file edges, phase-1 values from `Ct1`), the stamp-free provisional index | 1 week |
| T2b | natives as delta builders (`DeltaBuilder::native_target`, `Validation` op), verified op-for-op with `BAZEL_RS_VERIFY_DELTA` | 1 week |
| T2c | `Aspect` nodes from `plan_aspect_collection` (1,777 applications on ~/code) | 1 week |
| T3 | merge buffer, alias map, loser rebuild without recompute, contested-reader canonicalization, fail-fast, cap, boost; delete `Pipeline` (unsettled, commit ahead, barriers), `PathHashes`, the artifact stamps | 1.5–2 weeks |
| verify | thread matrix + jitter + `BAZEL_RS_EVAL_RESTARTS` on the suites, ~/code dumps, `BAZEL_RS_ORDER_AUDIT` as a regression report | 0.5–1 week |

Risks: a File reaching a target outside its dependency closure (none found:
Files flow through providers and views; a lookup that misses is today's
"input has no declared artifact" error, then at the merge); the
same-label cross-configuration File (one index entry for two owners: both
ids canonical at the merge); memory of buffered results (cap); pass-1
decisions (`empty_configuration_rules`, `forced_exec`) needed before a
`Ct2` can start — pass 1 streams ahead of phase 2, or the merge checks the
variant.

## eval-profile: `--profile` on the evaluator

The last fallback is gone: `--profile` plans with the evaluator, which
schedules exactly as without it (flushes deferred, flag phase 2s
speculated, plain natives merged). The spans are recorded per thread
(`crate::profile`'s buffers), so nothing needs the walk's order; what the
profile must contain is defined as sets (docs/PROFILE.md "Parity", from a
genuine 9.3.1 capture: genuine's own spans come from many threads in a
nondeterministic order, restarted SkyFunctions repeat theirs, and it has
no per-target analysis spans by default).

Why the evaluator was slower with `--profile` (main: 45.4–46.4 s vs the
walk's 44.6–46.4 s, and ~16 s without the profile): `--profile` turned off
three of its speedups — the deferral of flushes (`lin.defer`: every flush
walked at once, in order), the speculative flag phase 2s (left to the
sequential pass) and the fast native merges — to keep the spans in the
walk's order. None is needed: the writer never flushed in order.

Exact span sets: one `configured target` span per plan entry (the loops'
`profile::TargetSpan`, whatever path planned it: a commit at its turn, a
commit ahead of it, a merge of a worker's published results, a delta);
one `package creation` span per committed load (`profile::PendingSpan`
in the `LoadUnit`, committed by `settle_load_unit`), genuine's
`PackageIdentifier.toString()` name. The walk had gaps the evaluator
inherited: main's walk profile of ~/code held 99,955 `configured target`
spans over only 12,845 of the 29,497 (label, rule) pairs (merged and
committed-ahead entries had none, some had two) and 12,832
`package creation` spans over 11,697 names (the prefetch's unused loads,
attempts aborted for their inline re-run) for 10,264 packages loaded.

Measured (2026-11-14, ~/code `80d6724f3a` private clone, non-LTO release
builds, warm repositories, host load 14–38; `build --nobuild //src/...`,
two alternating rounds):

| | main `f8a74027` | eval-profile |
|---|---|---|
| default, `--profile` | 44.6 / 46.4 s (walk, fallback), 8.82 GB | 18.6 / 17.0 s (eval), 9.55–9.74 GB |
| `BAZEL_RS_ANALYSIS=eval`, `--profile` | 46.4 / 45.4 s, 9.16–9.19 GB | (the default) |
| `BAZEL_RS_ANALYSIS=walk`, `--profile` | (the default) | 43.1 / 45.6 s, 8.72–8.79 GB |
| default, no profile | — | 15.9 / 16.1 s, 9.46–9.49 GB |

Profile content, walk vs eval (eval-profile): 133,156 `configured target`
spans each (= `133156 targets configured`), the same (label, rule)
multiset (29,497 pairs); 10,264 `package creation` spans each
(= `10264 packages loaded`), the same names; stderr and stdout identical.
The evaluator's profile adds its `skyframe evaluator` / `evaluator
deferred walks` spans and its lanes (98 vs 66). The profile costs the
evaluator ~1–2 s (133k spans on the planning thread, 10k on the pool,
writing ~27 MB of JSON).

Tests: `tests/eval_pass2.rs::the_profile_has_the_walks_targets_and_packages`
(deferral and speculation happen with `--profile`; the walk's span
multisets at 1, 8 and 32 threads, jitter, restarts, the workers'
prepares), `tests/eval_default.rs::the_profile_plans_with_the_evaluator`.

## snapshot-miss-speed: an analysis-snapshot miss on the evaluator

A miss (the default `BAZEL_RS_SNAPSHOT=on` records, tracks and saves) took
~46 s on ~/code (`80d6724f3a` private clone, `build --nobuild //src/...`)
against ~17 s with the snapshot off. Where the ~29 s went (main `60720c18`,
`BAZEL_RS_TIMING` marks, pprof of every thread, jemalloc heap profiles at
the marks):

| part | off | miss (before) | what | now |
|---|---|---|---|---|
| phase 1 (to the graph's drop) | 7.0 s | 11.3 s | the tracker's tape ops (pass 1 2.1 s vs 0.7, tape 2.4 s vs 0.4) | ~10.5 s (Fx tables, keys interned by reference) |
| graph dropped → deferred walk | 0.14 s | 2.1 s | waiting for the recorder's background commits: every tree claim scanned every REPO record (8.9k × 8.8k path comparisons) | 0.4 s |
| deferred frozen walk | 5.2 s | 14.5 s | 4 workers; natives committed at their turn (fast merges off with the tracker; a native whose worker observed was not published); 22 aspect jobs prepared at their turn (they observed); deltas built again (no sweep) | ~8.5 s |
| planning tail | 1.5 s | 7.4 s | on the pipeline while recording | ~2.3 s (frozen, sweep) |
| end of planning → exit | 0.4 s | 5.8 s | plan encoding on 8 threads; INPUTS, INDEX (one deflate thread) and DERIVE encoded after it on the writer, waited for at exit; derive coverage's `Path` comparisons; the index's label parsing | ~3 s |
| peak RSS | 9.4 GB | 9.86 GB | the tracker's transcripts (phase 1), the recorder (+0.4 GB), REPO records held twice (frames' claims), the tracker (+0.25 GB) | 9.8-9.9 GB |

What changed (each behind a diagnostics switch restoring the old path):

- **Natives and observing jobs merge as published.** A native rule whose
  frozen job observed something (source lookups while recording) is
  published with its observations (committed at its merge; as discarded
  work's, without its registrations, when its turn commits it again;
  `BAZEL_RS_T3_OBSERVED=0|aspects|natives`). With the incremental tracker
  a published native rule is merged too: the accesses its worker's run
  recorded (`SharedRecord::accesses`) are replayed in its planning frame
  (`BAZEL_RS_T3_TRACKED_NATIVES=0`; `BAZEL_RS_T3_VERIFY_NATIVE_ACCESSES=1`
  commits it at its turn and checks the distinct accesses, in order,
  against the commit's: clean on ~/code and the eval suites). An aspect
  job whose prepare made only plain observations is placed without the
  tracker; with it, it stays at its turn: a worker's aspect planning walks
  applications the turn finds memoized (an earlier entry committed them),
  so its accesses and `applying` keys are a superset of the turn's (tried,
  the index differed: open).
- **Registrations count once.** A worker's delta built again at its
  commit (`stale`, `meets_producer`, `Consumed`) recomputes the target;
  the worker's compute's registrations were already applied with its
  effects, so the recompute's are dropped (`observed_fs::redone`). Before,
  `map-each-deferred` could count 12 for 11 (now on ~/code whenever the
  filegroups publish).
- **The recorder.** REPO records indexed by root (a claim was a scan of
  every record), Fx-hashed shards, a replayed set's observations compared
  by reference; a captured set's events are dropped once they reached the
  recorder (a replay after that is a no-op; kept while dropped frames are
  audited: −0.25 GB at the peak — the frames' claims held their walked
  REPO records a second time).
- **The tracker.** Fx tables; the tape's key identities interned and
  reached by reference (no clone per reach).
- **While recording**: frozen walks on 6 workers (was 4; since round 8
  the deferred walk on 12), the planning
  tail frozen too (`BAZEL_RS_EVAL_RECORDING_TAIL=pipeline`), the sweep on
  (`BAZEL_RS_EVAL_SWEEP_RECORDING=0`). Peaks of the frozen tail measured
  (on main `60720c18`): 4 workers 9.68 GB, 8 → 9.87, 12 → 10.36, 16 →
  10.60 GB; rebased on main `a8062a5e` (whose snapshot-off peak is 9.72
  GB): 6 → 9.78 GB, 8 → 9.97 GB and ~2 s faster (`BAZEL_RS_T3_WORKERS=8`).
- **The save**: INPUTS, INDEX and DERIVE encode on threads of their own
  from the start of the save, beside the plan's encoding (now on up to 16
  threads; decoding keeps 8) and the actions; the INDEX and DERIVE frames
  deflate in parallel (the same bytes: `compress_plan`). `PERF-SNAPSHOT
  save` (`BAZEL_RS_TIMING`) times them.

Measured (fast non-LTO release builds, interleaved, host load 11–22):

| `build --nobuild //src/...` | main `60720c18` | snapshot-miss-speed |
|---|---|---|
| miss (records, tracks, saves) | 45.4 / 46.8 s, 9.75 / 9.79 GB | 31.4 / 31.1 s, 9.81 / 9.90 GB |
| `BAZEL_RS_SNAPSHOT=record` | 44.0 s, 9.47 GB | 31.7 s, 9.55 GB |
| snapshot off | 17.1 s, 9.40 GB | 16.5 s, 9.49 GB |
| hit | — | 0.85 s |

Rebased on main `a8062a5e`, LTO release: miss 31.2 s / 9.78 GB with 6
workers (8 workers: 29.1 / 28.96 s, 9.99 / 9.97 GB); snapshot off 13.8 s,
9.72 GB.

Rebased on main `198236c5` (round 8: walk-specific worker counts), LTO
release, interleaved with main's: miss 29.2 / 27.2 s, 9.85 / 9.89 GB
(main 42.0 / 42.4 s, 9.78 / 9.82 GB); snapshot off 13.46 / 13.50 s, 9.58 /
9.52 GB (main 13.44 / 13.07 s, 9.54 / 9.58 GB). While recording the
deferred walk runs on 12 workers (`BAZEL_RS_T3_DEFERRED_WORKERS`; its peak
9.70–9.77 GB) and the frozen tail on the recording's 6 (the miss's peak).

**Memory margin.** A miss peaks at 9.78–9.90 GB against the 10 GB line
(0.1–0.2 GB, in the planning tail's frozen walk). Fallbacks, each lowering
the peak at a cost in time: `BAZEL_RS_EVAL_SWEEP_RECORDING=0` (deltas built
again at the merge, ~−0.05 GB, +1.5 s), `BAZEL_RS_T3_WORKERS=4` (every
frozen walk on 4 workers: ~9.7 GB, +3–5 s), and
`BAZEL_RS_EVAL_RECORDING_TAIL=pipeline` (the tail on the pipeline, +3 s).
Anything that raises the snapshot-off peak raises the miss's with it.

Identical to main: the record mode's dump (520,098 observations; timings
aside) walk and eval, the incremental index (`BAZEL_RS_SNAPSHOT_INDEX_DUMP`)
walk and eval, the saved plan (`BAZEL_RS_SNAPSHOT_PLAN_OUT`, 469,253,848
bytes) walk and eval, stderr with the action dump; a miss → strict verify →
hit cycle clean for walk/eval, eval/walk, eval/eval, walk/walk.

Left (by size): the tracker's events in phase 1's transcripts (an
`Access(Label)` per lookup, cloned into the tape and interned there: ~2–3 s
and ~1 GB at phase 1's end — interning them where they are recorded would
cut both); the 22 aspect jobs at their turn under the tracker (~2.5 s of the
cursor); the end of planning (the incremental index 0.6 s, the plan
encoding ~0.8 s, `note_hidden_lockfile` 0.25 s on the main thread); the
kernel time of a miss (~140 s against ~60 s off, not on the critical path).

## snapshot-miss2: an analysis-snapshot miss, round 2

Measured first (~/code `80d6724f3a` private clone, `build --nobuild
//src/...`, main `c0ee3f47`, non-LTO, `BAZEL_RS_EVAL_TIMELINE`, pprof):
a miss 26.9–27.9 s against 12.5–12.7 s with the snapshot off, peak
9.86 GB. Phase 1's pool ran to ~6.1 s (off ~3.3 s: the recording's tree
walks), the linearizer alone after it ~3.3 s (pass 1 1.50 s against 0.46,
the tape 1.85 s against 0.41: the tracker's `Access` labels cloned into
the tape and interned there), the deferred walk 7.2 s against 4.0 (its
last ~3.5 s on the cursor: the 22 aspect jobs prepared at their turn,
the tracker's replays), the tail 2.6 s against 1.4, then the end of
planning (top-level derive roots ~1 s, `incremental_index` ~0.55 s, run
plans ~0.3 s) and the save (~1.2 s on the main thread, INPUTS 1.2 s on
its own).

What changed:

- **`Access` by node.** A body's target lookup emits `Access(Node(id))`
  of its `Tgt` node (interned anyway for its `need`), not a cloned
  label; the tape's compaction finds the label through the graph's
  interner (shared with the linearizer's store while the graph lives,
  else the store's keys) and keeps the tracker's label and key ids by
  node (dense: no hashing per op, a label interned once per node). The
  tracker's own access finds its package and label access by reference
  (`hashbrown::Equivalent` over the label's parts: no `PackageId` or
  name cloned per access); a merged job's accesses are applied in place.
  Pass 1 1.50 → 0.70 s, the tape 1.85 → 1.15 s, phase 1's end −0.4 GB.
- **Aspect jobs with the tracker** (`BAZEL_RS_T3_TRACKED_ASPECT_JOBS=0`
  restores the turn): a job that observed is placed as without the
  tracker. Its worker records the tracker's events of its prepare with
  marks (`aspect_jobs::AspectTrack`): where its recursion met an
  application (`applying`), the planning of each one it planned itself
  (`Mark::Planned`: that planning's own events, also kept in the walk's
  table by application and context), and each dependency walk
  (`Mark::Walk`; the job walks a dependency once, the turn every time).
  At the merge, in the rule's planning frame and before the placement,
  `replay_aspect_accesses` derives the turn's events with the turn's
  aspect memo: an application committed by an earlier entry is met, not
  planned (its planning skipped); one the job found in the table (another
  job planned it) replays that planning's events where the turn plans
  it; a walk replayed once is not replayed again (its applications are
  memoized by then: nothing new); an application without recorded events
  sends the rule to its turn (`track_fallbacks`). A planning reaches the
  table only when complete (it ended Ok and its job did not abort, miss a
  read or meet an unready dependency: a trivial application can end Ok
  with a miss still pending); `track_table_replays` counts the replays
  from it. `BAZEL_RS_T3_TRACKED_ASPECT_JOBS=0` sends every aspect job to
  its turn while tracking.
  `BAZEL_RS_T3_VERIFY_ASPECT_ACCESSES=1` prepares every such rule at its
  turn and compares (the lookups' first occurrences in order, the
  applications): clean on ~/code (22 jobs) and in
  `eval_pass2::an_aspect_jobs_tracker_events_are_its_turns` (at 2–16
  workers, every run with applications replayed from the table). Deferred
  walk 7.2 → 5.7 s.
- **Tree walks once.** A claim of a store tree inside a frame waits for
  another thread's walk of the same root instead of walking it too
  (`Recorder::walked` single-flight: dozens of warm probes claimed one
  large tree at once): the repository store's `recorded_check` 124 s →
  40 s summed, the pool's end ~6.1 → ~5.0 s.
- **The end of planning.** The derive roots by owner slot (no `Label`
  hash per hidden artifact, ids cloned once, consecutive producers
  skipped), the incremental demand deduplicated before its ids are cloned,
  `rule_modules`, the run plans' conversion and the per-tree selection
  of the INPUTS on threads (in order), the save's purge on the dropper
  thread, and the incremental index made on a thread of its own: the
  tracker moves there at the point the index was made (an empty one is
  left; nothing recorded after it reached the index before either), and
  the save's INDEX encoding waits for it (`BAZEL_RS_EVAL_SYNC_INDEX=1`
  makes it in place; `BAZEL_RS_SNAPSHOT_INDEX_DUMP` waits for it at the
  end of planning). The tracker left behind is marked taken: an index of
  it (a second plan on the same engine) is an internal error. The graph's
  interner stays with the linearizer's store until `linearize_all`'s
  first linearization. Top-level runfiles → `plan.tail.toplevel` 1.0 →
  0.65 s, `plan.built` → `plan.end` 1.5 → 0.8 s.
  `BAZEL_RS_SNAPSHOT_DERIVE_DUMP=<file>` (hidden) dumps the DERIVE
  coverage.
- `BAZEL_RS_T3_RECORDING_TAIL_WORKERS=<n>`: the recording's frozen tail
  workers (default: the recording's cap, 6). 8 workers −0.6 s, 10 −0.95 s
  on the tail, at its peak +0.06–0.3 GB (noisy): left at 6 for the margin.

Identical to main: the incremental index (`BAZEL_RS_SNAPSHOT_INDEX_DUMP`),
the saved plan (`BAZEL_RS_SNAPSHOT_PLAN_OUT`, 468,167,650 bytes), the DERIVE
coverage, stderr with the action dump, walk and eval; the record mode's
dump (954,241 lines; timings aside) walk and eval; a miss → strict
verify → hit cycle clean for walk/eval, eval/walk, eval/eval, walk/walk.

Measured (2026-11-16, LTO release, interleaved, host load 10–19; main =
the installed 0.4.22):

| `build --nobuild //src/...` | main | snapshot-miss2 |
|---|---|---|
| miss (records, tracks, saves) | 26.87 / 26.47 / 26.38 s, 9.91 / 9.86 / 9.90 GB | 21.46 / 21.48 / 21.29 s, 9.79 / 9.86 / 9.87 GB |
| snapshot off | 12.33 / 11.82 s, 9.71 / 9.57 GB | 11.91 / 12.32 s, 9.66 / 9.70 GB |
| hit | — | 0.72 s |

The peak is now the deferred walk's thaw (~9.8 GB; the tail ~9.65 GB).
Left (by size): the pool's tree walks for the recording (each reused
store tree walked once more for its INTEGRITY entries, beside the
store's own verification walk: ~25 % of the pool's CPU while recording;
the pool ends ~1.7 s after the snapshot-off pool), the deferred walk
(5.7 s against 4.0: the tracker's op replay, the cursor), the tail on 6
workers (2.6 s against 1.4; 8 workers −0.6 s when the margin allows: the
recorder's and the tracker's residency), the linearizer's remaining
tracker work (~0.7 s), the save (plan encoding ~0.8 s, INPUTS ~1 s).

## cold-eval: the pool ahead of the sequential pass on a cold run (P4a/P4b)

Branch `cold-eval` (main 97611a75). docs/OSS_CORPUS.md P4a/P4b: on a cold
OpenROAD `build --nobuild //...` the process sat at ~0 cores for most of
phase 1, every discovery waiting for the sequential pass: a pool load
needing an extension group left to it (`INLINE`: no lockfile entry, so no
speculation), or a direct/generated repository whose speculation started
but whose load waited for the requested target's sequential evaluation;
the registered toolchains' `/...` patterns expanded one repository after
another; the lane materialized module roots one at a time on the
sequential pass's thread. What changed (all scheduling; every commit stays
where the walk makes it):

- **Extensions evaluated ahead** (docs/COLD_ANALYSIS.md "Module
  extensions evaluated ahead"): a group a pool load waits for is
  evaluated on the speculation workers and committed at its sequential
  position after the sequential engine's own lockfile check; the pool
  adopts the finished evaluation as it adopted reusable ones
  (`eval_adopt_group`, `eval_adoption_check` with the evaluated check).
- **Repositories ahead** (`\u{2}fetch:` blocker,
  `RepositorySet::eval_fetch_blocker`): a pool load blocked on a non-local
  direct or generated repository whose group is prepared waits for that
  repository's speculation instead of the sequential pass, while it may
  still publish (not when it printed, failed or is blocked); a published
  root serves the load's reuse-only probe as any speculation's and counts
  where the tape replays the load (unchanged rules). A non-local
  repository of a group the pool uses speculatively is executed with that
  preparation as local-rule blockers are (`eval_local_blocker`), now also
  while local executions are captured for replay (nothing of a non-local
  rule is replayed; local rules still never run ahead then).
- **What a speculation is blocked on is prepared ahead too**
  (`request_blocker_ahead`): another group's evaluation, a repository's
  speculation (with its group's speculative preparation when the group is
  only speculated), a registry module root warmed; a blocked repository
  speculation also requests every repository its rule's label attributes
  name (Bazel resolves them all when a fetch starts,
  StarlarkRepositoryContext.enforceLabelAttributes), so a chain such as
  pycross_internal → python_3_12_host → its wheel repositories is fetched
  side by side instead of one per attempt. A speculation of a repository
  of a group the coordinator has not prepared that adopted the group's
  speculative preparation is retried once its root is published there
  (`speculated_root_ready`).
- **A speculation waits for a dependency instead of running again**
  (`published_after_requested_speculation`, `published_after_speculation`,
  `DEPENDENCY_WAIT` 10 s): a repository speculation (or an extension
  evaluated ahead) whose probe of a direct or generated repository misses
  requests it ahead, re-queues its blocked speculation and waits while it
  is queued or runs, or while the coordinator evaluates that root; then it
  takes the published root. Bazel's fetch blocks on a dependency the same
  way (worker threads, no restart); aborting and running again ran a
  rule's `execute()` calls twice (tests/repo_mapping_key.rs counts them).
  A registry or built-in module root is not waited for: the rule's first
  use (`bind_builtin_tools_slot`) blocks before any side effect, and the
  lane materializes it (a wait there would hold the lane's blocker while
  the sequential pass waits for it). All the requests ahead (evaluations,
  chains, label attributes, dependency waits) are active only while the
  evaluator's phase 1 runs on its pool (`RepositorySet::ahead_scope`); the
  target pattern phase's speculations behave as before.
- **Registered toolchains' repositories ahead**
  (`prepare_registrations_ahead`, from the RegToolchains body's
  `warm_toolchain_patterns`, once per pattern list): every pattern's
  repository — a `/...` pattern's too, which the expansion demands for its
  directory walk — is requested: its group evaluated ahead and the
  repository executed with that preparation, or its speculation. The
  `@r//...` patterns now name `@r//` (they parsed as `@r/` before, here and
  in `warm_registrations`).
- **The lane never waits for a speculation** (`Bodies::lane_ready`,
  `nodes::loading::lane_ready`): the serving pool's coordinator holds a
  lane blocker whose extension speculation, repository speculation or
  module-root warm-up is queued or runs, and queues it for the lane once
  it is not (polled each idle tick); the lane's waits then return at once,
  and the sequential pass's thread fetches the other demands meanwhile.
  What a lane fetch writes and observes stays keyed by its blocker, so the
  output is the same whenever the lane takes it. A node waiting on a held
  blocker is waited for by the sequential pass as for any lane blocker
  (its speculation finishes; the 300 s stall bound is unchanged). Rounds
  (not serving) fetch as before.
- **A latent ordering bug fixed**: the lane's statistics lookup in
  `wait_eval_local` (and now `eval_fetch_blocker`) took the repository's
  slot through `speculation_slot`, which prepares the group — on the
  lane's thread, which may demand — so a group the pool used speculatively
  was prepared (committed) when the lane ran, not where the walk prepares
  it: an input a local rule rewrote in between was missed (found by
  `cold_evaluations_ahead_keep_the_walks_output_when_inputs_change_or_fail`,
  `//dropped:all`). Both now look the slot up without preparing anything.

Diagnostics: `BAZEL_RS_EVAL_AHEAD_DEBUG=1` names each speculation ahead
(evaluable or not, blocked on what, published, kept or not, the commits'
checks); `PERF-EXTENSION` counts `ineligible`; the timeline spans of an
evaluable extension speculation say `(may evaluate)`.

Measured: docs/OSS_CORPUS.md "Findings and fixes (branch cold-eval)".


## cold-p7: speculations that wait for the group they need (P7)

Branch `cold-p7` (main 8e07b14b, v0.5.4). docs/OSS_CORPUS.md P7: a cold
`build --nobuild` was slower than genuine while using less CPU — the
sequential pass waited for one repository after another (rules_lint-python:
the `pip` extension, then its wheels, then gazelle's `errorformat` chain,
reached only at +29 s). The causes, from `BAZEL_RS_EVAL_AHEAD_DEBUG`
(now with timestamps) and `BAZEL_RS_EVAL_TIMELINE`:

1. `pip`'s evaluation ahead was never kept: a module of a repository of
   `python` (prepared only speculatively) came from the shared `.bzl`
   cache, and `note_obtained` raised a swallowed sentinel instead of
   adopting the group as the extension's own load of the same module
   does.
2. `errorformat` (go_deps) needs `@bazel_gazelle_go_repository_cache`
   and `@bazel_gazelle_go_repository_tools` (non_module_deps): its
   speculation was blocked on `non_module_deps`' preparation, and nothing
   retried it until the walk committed that group (+27 s); the pool load
   needing it was left to the sequential pass, which then executed the
   chain (8.8 s + 9.4 s) itself. `go_repository_tools` in turn watches a
   file of the registry module `gazelle+`, which nothing materializes
   before the walk's commit of `go_deps`.
3. The lane (the sequential pass's thread) re-queued a blocked local
   blocker's speculation itself and waited for it (`wait_eval_local`),
   one wheel after another.
4. `eval_adopt_group` cached a final `false` verdict when another load
   re-queued an ineligible group between its two looks (a race: `pip`
   then stayed unadoptable for the whole command).

### What changed (scheduling; every commit stays where the walk makes it)

- **Extensions adopt on memo hits** (1): `note_obtained` asks
  `adopt_speculated_group`, which on an extension's speculative
  preparation records the group as a chained speculation's use (its
  commit prepares the group first and keeps the outcome only when that is
  the very preparation, as before).
- **Blocked repository speculations adopt the group they wait for** (2,
  `adopting_ahead`, `BAZEL_RS_EVAL_ADOPT_AHEAD=0` off). A repository
  speculation blocked on an extension group's preparation while phase 1
  runs on its pool (`ahead_scope`) is noted (`note_blocked_on_group`);
  its next attempts run with `EvalAdoption` and wait (parked, at most
  `DEPENDENCY_WAIT`) for that group's speculative preparation, evaluated
  ahead (`wait_for_group_ahead`); it is queued again when that
  preparation finishes or a root is published into it
  (`retry_adopting_speculations`; also on every `retry_speculations`).
  A pool load left to the sequential pass requests what it waits for once
  more (`request_left_ahead`).
- **Such an outcome is never published.** A speculation that used any
  group other than its own (whose speculative preparation holds its root
  slot) keeps its outcome for the coordinator (`Finished::Done`), with
  every group it used — its own included — as `EVAL_GROUP_KEY` keys first
  in its obtained roots; one that printed is not kept (its output would
  precede those groups' in the walk's order) and its tree's store pointer
  is withdrawn, so the coordinator executes the rule and prints where the
  walk prints instead of reusing the tree. Every held outcome (also a
  printing one, as before) now carries its groups, its withdrawal —
  computed right after the materialization, while the adoption is active
  (the spec key of the group preparation it used; outside an adoption
  `speculation_withdrawal` falls back to the own group's speculative
  preparation) — and its held download warnings; a drop (at the demand,
  or unused when phase 1's pool stops) withdraws the tree and releases
  the warnings for the next cache hit of their keys
  (`Outcome::discard`), as an extension's dropped speculation does.
- **Commit at the demand** (`commit_adopting`, where the coordinator takes
  a speculation's outcome): each group the outcome used is prepared there
  (`evaluate_ordinary_group`: the speculation's commit with its lockfile
  checks, or the coordinator's own preparation) and must be the very
  preparation the speculation used (pointer equality); otherwise the
  outcome is dropped (its store publication withdrawn) and the rule
  executes on the coordinator. Then `commit_speculation` as before:
  observations replayed, `note_committed_roots` (the groups' commit is
  idempotent now, their roots counting after them), output written.
- **Keys formed with adopted roots** (`adopted_root_slot`): in
  `speculative_friendly_repository`, the roots a speculation obtained from
  a group it uses speculatively count (they count where its outcome
  counts: the commit commits the group first). Before, such a path was in
  the store but in no counting root — an order-dependent decision, never
  kept.
- **Registry roots at the end of a chain** (`chained_module_root_blocker`):
  a pool load left on a repository whose speculation is blocked on
  another's … blocked on an unmaterialized registry module root has the
  lane materialize that root for the load (`lane_root`'s path: what it
  writes and observes is the load's) and runs again; the registry root's
  materialization retries the repository speculations blocked on it.
- **The lane re-queues, it does not wait** (3): `lane_ready` of a local
  blocker whose speculation is blocked with attempts left on what is
  ready now (a group prepared, also speculatively, a root published:
  `extension_sentinel_ready`) queues it again (`requeue_blocked_local`)
  and takes the blocker once it settled; one blocked on what is not there
  keeps its attempts.
- **A repository speculation is no pool load in flight.**
  `eval_adopt_group` counts a pool load using a group's speculative
  preparation as in flight: the group prepared otherwise meanwhile is the
  fail-closed mismatch, because the load may fill the shared caches (the
  `.bzl` cache, the ignored subdirectories) after their eviction. A
  repository rule's execution loads no `.bzl` (rules cannot `load`; its
  definition was loaded by its group's preparation) and, on a speculation
  that may adopt, the ignored subdirectories it computes (label paths,
  `rctx.delete`) are not shared (`ignored_subdirectories`, as for an
  extension's speculation). So a repository speculation is not counted:
  a group prepared otherwise while it runs only drops its outcome at the
  demand (`commit_adopting`), and the command succeeds as the walk does.
- **The verdict race** (4): `Some(false)` from `finished` while the group
  is in flight again is no verdict.

### Soundness (for review)

The invariant is the cold-eval one: whatever a speculation computed counts
only where the sequential engine computes it, after that engine's own
checks, and anything it would have written is written there, in order.

- *Order of group preparation.* The walk's execution of repository R
  demands group G' where R's rule first resolves a label of a G'
  repository (`rctx.path`, `rctx.read`, label attributes). With the
  outcome held, G' is prepared at R's demand, before R's root counts —
  the same point up to R's own work before that label, which printed
  nothing (a printing adopting outcome is not kept) and computed nothing
  else visible (R's recorded inputs are R's marker, written with R). If
  G' was prepared earlier by something else, it is prepared already and
  the check is the pointer comparison only.
- *Same preparation.* G''s preparation at the demand is the speculation's
  commit (its lockfile check, the evaluated-ahead check of cold-eval: the
  same lockfile state, every recorded input unchanged) or the
  coordinator's own; only the very `Arc` the speculation used keeps R's
  outcome. Any other preparation (an input changed: `touch` in the test)
  drops R's outcome and the coordinator executes R with the walk's G'. The
  over-approximation on a drop is G''s preparation moved before R's own
  pre-label work; both print nothing visible in between unless R prints
  before resolving the label, and then G''s output (an evaluation's
  prints) precedes R's — the residual of every dropped speculation
  (docs/COLD_ANALYSIS.md "Module extensions prepared ahead": what the
  commit did up to the drop is what the sequential engine does first, or
  an over-approximation of it). Not reached by any corpus project or test.
- *Own group.* An outcome computed on a speculative preparation of R's
  own group G is now kept only when G's commit at the demand is that very
  preparation (before, a printing outcome of a dropped G was committed
  regardless: a latent hole closed here).
- *Recorded-input keys.* A key formed with a root of an adopted group is
  the key the walk forms: at R's execution the walk has demanded that
  root (R obtained it), and the root it publishes in G' is the one G''s
  committed preparation holds. The order-dependence check
  (`speculative_friendly_repository`) adds those roots on both sides, so a
  path that a root counting later would key differently is still noted
  and the speculation not kept.
- *Registry root on the lane.* Materializing a registry module root for a
  pool load whose chain ends at it is what the existing lane does for a
  load (or a local rule it waits for) blocked on one directly: the walk's
  load of that package demands the chain's repositories, and their rules
  demand the root before any side effect (`bind_builtin_tools_slot`'s
  argument); its writes and observations are keyed to the load. Residual:
  the root counts from the lane's materialization on, which precedes the
  walk's position (as for direct module-root blockers since S2).
- *Chained registry root: write order.* The lane materializes the root M
  at the end of a chain R1 → R2 → … → M for the pool load L that needs
  R1. The walk's load of L executes R1, which may print before it
  demands R2, which may print before it demands M; M's materialization
  writes (mirror-failure download warnings) are then interleaved after
  those prints. Here the lane's writes for M are keyed to L and written
  where L commits, before the output of R1 and R2's executions (written
  where the walk demands them, by their commits). A warm M (the usual
  case: the module-root warmer published it) writes nothing; a cold M
  whose download hits failing mirrors moves its warnings before R1's and
  R2's prints. Bounded to such warnings; no corpus project shows one.
- *Unrecorded inputs* (downloads, `execute()`, the network) are read at
  the speculation's time, the residual of every speculation since
  parallel-fetch.
- *Memory.* A held outcome is its root path, output bytes (empty here) and
  obtained keys and observations; groups are the speculative
  preparations the pool holds anyway. Nothing grows beyond one outcome per
  repository the command requests.

Evidence: tests/eval_adopt_ahead.rs (walk vs eval at 1/2/8/32 threads,
jitter, `BAZEL_RS_EVAL_RESTARTS=7`, the adoption off; the adoption
committed; the drop when a local rule rewrites `tools`' input; after the
review: a rule that prints before reading the other group's repository —
not kept, withdrawn, printed by the coordinator; a printing outcome on its
own group's speculative preparation dropped there; a speculation still
running when its adopted group is prepared otherwise; an adopted group
that fails); the
eval_*/repository programs with `BAZEL_RS_EVAL_RESTARTS=7
BAZEL_RS_EVAL_FROZEN_PREPARES=1` and the default suite; the corpus
measurements in docs/OSS_CORPUS.md "Findings and fixes (branch cold-p7)"
(stdout, stderr, both lockfiles and the action dumps identical to main's).

### cold-p7-fix: published adopting roots (~/code's cold regression)

The canary (cn-out17) measured ~/code's cold `build --nobuild //src/...`
at 182–318 s on main against 127–147 s before P7 (outputs identical).
`BAZEL_RS_EVAL_ADOPT_AHEAD=0` did not help (182–190 s): the pre-P7
eval_local path (a repository a pool load waits for, executed with its
group's speculative preparation) adopts foreign groups too, and P7 held
every such outcome for the coordinator's demand. On ~/code those were all
169 go_deps `go_repository` speculations (they read non_module_deps'
`bazel_gazelle_go_repository_cache` and `_tools`): `PERF-FETCH done=171`
held, so the pool could load none of their packages (3,371 unit probes
found them hidden, 106 timed out) until the walk reached them at +133 s.
Before P7 they were published — with the foreign group never committed
before them: a root computed on a group preparation that an input change
later replaced counted silently (stale).

Now:

- **Published with its groups.** A repository speculation that used a
  group other than its own publishes its root when it printed nothing and
  every such group is still only speculated or committed as that very
  preparation (`groups_still_speculated`); the foreign groups go first
  among the slot's obtained keys (`EVAL_GROUP_KEY`). Otherwise it is held
  or withdrawn as before (`commit_adopting`).
- **The groups commit where the root counts** (`count_root`, at every
  count on the coordinator: the root's demand — a filled slot's demand
  marks it first, so not only when it begins to count — and a load
  unit's commit): `commit_eval_group`, i.e. the speculation's commit with
  its lockfile checks or the coordinator's own preparation, which must be
  that very preparation; otherwise the command fails closed naming the
  input that changed (`check_eval_group`, the contract of a pool load
  that used a group's speculative preparation). `UnitRoots::note` lifts a
  published root's groups into the unit that obtained it, so a pool
  load's commit (or an extension speculation's, or a probe's publication)
  commits them with its own groups, before its output.
- **Soundness.** The group is prepared where the walk's execution of the
  rule demands it (the root's first count is its demand, or the commit of
  the load that obtained it, which the walk's load demands at that
  point); a root used before then is valid only if that preparation is the
  very one — checked, fail closed. What changes against the reviewed
  cold-p7: an input of the foreign group rewritten during the command
  after the root was published (a local rule, a concurrent edit) fails the
  command closed ("rerun the command") instead of the held outcome being
  dropped and the walk's output shown — the existing contract for pool
  uses of speculative preparations (tests/extension_speculation.rs
  `an_input_rewritten_in_phase_one_after_the_pools_use_fails_the_command`).
  A speculation still running when the group is prepared otherwise is held
  (no failure). Residual: several foreign groups of one unit commit in id
  order, not first-use order (output order only when two of them print at
  their commit).
- **The accepted exception (lead decision, review of cold-p7-fix).** A
  root published on group G′'s speculative preparation counts only with
  G′ committed as that very preparation. When a recorded input of G′
  changes during the command after the publication (a local repository
  rule rewriting it, a concurrent edit), the coordinator prepares G′ anew
  and the root's count fails the command closed with "a recorded input of
  the module extension <G′> (<the input>) changed during the command after
  the analysis had used the extension's result; rerun the command" (exit
  code of a failed build; output written before the failure may show the
  stale root's effects, the command's result is the failure). The walk,
  which evaluates G′ only at its demand, succeeds there with the new
  input: this is timing-dependent (the publication must precede the
  rewrite), the same contract pool loads using a group's speculative
  preparation have had since cold-eval (genuine's evaluation order is
  unspecified there too). In particular finding 3's original scenario of
  the cold-p7 review (every `dep` sleeping after reading `@tool`, `//rwt`
  after `//a`: `//top:rwt_all`) now shows the walk's output or this
  failure depending on timing; the narrowed scenario (`//top:rwt`, every
  `dep` still running at the drop) keeps the walk's output.
- **Check and publish under one lock.** `groups_still_speculated` and
  `publish_speculated` run under the `eval_group_flight` lock; a group the
  coordinator prepared otherwise before is seen (its slot, or `dropped`).
  A closed failure from that race remains possible only when the
  coordinator fills the group's slot in the instant between the check and
  the publication (the slot is filled before `dropped` is recorded, outside
  that lock).
- **Lifted groups are foreign groups** (review of cold-p7-fix): a
  repository speculation's foreign groups include the group keys lifted
  from published roots it obtained, so one that printed is not kept (their
  commit would precede its output); an extension's speculative preparation
  lifting groups after a held write is not kept either (`ADOPTED.1`, as
  for a group it adopts itself). When the coordinator evaluates the slot
  meanwhile, only the keys spliced in front come off again. `count_root`
  skips a group whose slot already holds that very preparation.

tests/eval_adopt_ahead.rs: `adopting_speculations_keep_the_walks_output`
asserts publication; `an_input_rewritten_before_the_commit_drops_or_fails_closed`
accepts the walk's output or the closed failure (never another output, no
internal error) and asserts the closed path is taken at least once;
`a_speculation_running_when_its_group_is_dropped_is_no_mismatch` keeps
every adopting speculation running at the drop (walk-identical);
`the_original_running_scenario_shows_the_walks_output_or_fails_closed`
(`//top:rwt_all`); `a_dropped_group_that_then_fails_never_succeeds`;
`a_printing_speculation_with_a_lifted_group_is_not_kept`;
`an_extension_that_wrote_before_a_lifted_group_is_not_kept`.
Measured: docs/OSS_CORPUS.md "cold-p7-fix".

### cold-p7-v2: the bimodal cold, and a receipt left out of a snapshot

P7 (with cold-p7-fix) was reverted on main (1d7b2912) after the 0.5.6
canary (cn-out18): ~/code's cold `build --nobuild //src/...` was bimodal —
127–133 s (planning 88–97 s; 0.5.5: 153–168 s) or 258–288 s (planning
194–239 s) in 5 of 13 runs — and one `BAZEL_RS_SNAPSHOT=verify` reported
"publication selections differ from the snapshot's: publication selection
`@@rules_python++config+pypi__more_itertools`". Branch `cold-p7-v2` (the
reverted commits plus the two fixes below).

**The verify mismatch is not P7's** (repository_store, pre-existing in
0.5.5). The set-aside snapshot (decoded: INPUTS) holds the `SelectionRead`
observation of the repository's specification pointer and its REPO record
(tree `03b434ab…`), but no receipt: `record_publication` ran and
`selection_receipt` answered `None`. Its only timing-dependent step read the
tree's manifest with `read_stable`, which a rename over the path tears
("changed while reading"). The snapshot was saved by the first warm run
after the cold one; a fresh tree's files are younger than the racy margin
when its manifest is written, so they carry no stat fingerprints and every
warm probe of the tree refreshes them (`refresh_manifest`: a refreshed copy
renamed over the manifest). Several probes of one tree run at once
(nested probes, a speculation and a probe), and the one whose value the
slot kept had read the manifest torn — no receipt in its observations. The
verify's full analysis (trees carried, no refresh) recorded the receipt.
The warm probe itself was fixed for the same tear before
(`probes_read_manifests_that_are_renamed_over_meanwhile`); the receipt, the
slot class and the hit's tree checks still used `read_stable`. Now every
manifest read that only looks at a published manifest uses `read_manifest`
(`read_published`: the opened file, complete whatever is renamed over its
path; a republication's brief absence waited for). Test
`receipts_read_manifests_that_are_renamed_over_meanwhile` (a thread renaming
identical manifest bytes over the path while 2,000 receipts and slot classes
are computed): before 853 and 739 of 2,000 missed, now none. Independent
of the cold mode: it can hit the first warm run after any cold one, with or
without P7.

**The slow mode** (`BAZEL_RS_EVAL_AHEAD_DEBUG` of a slow ~/code cold: 274.8
s, planning 236 s, the only slow one of 9 colds with c33a3bf9's scheduling
(and the receipt fix), the others 125–158 s): the go SDK
(`rules_go++go_sdk+main___download_0_linux_amd64`) was published at 87.5 s
instead of ~39 s (the download, here with a concurrent compile on the
host). `go_repository_cache`'s speculation (non_module_deps, on its group's
speculative preparation) stopped at the SDK at 53.4 s, and ~170 `go_deps`
speculations that the pool's lane had asked for (`eval_local_requested`:
they use `go_deps`' and non_module_deps' speculative preparations from
their first attempt, never stopping at a group's preparation) stopped at
`go_repository_cache`'s root — the 171 "running" waits on it, ~7 s each,
never served. When the SDK and then `go_repository_cache` were published
(87.5 s, into non_module_deps' speculative preparation), nothing queued
those `go_deps` again: `retry_adopting_speculations` retries only
speculations noted by `note_blocked_on_group`, which noted a stop at a
*group's preparation* only, and the generic retry (`sentinel_ready`) looks
at the coordinator's slots, which the group (prepared only speculatively)
had none of. So each waited until the lane asked for it: 223 published one
after another, ~0.5 s apart, from 96 s to ~200 s. In the fast mode the
`go_deps` speculations were asked for before that (by the generic request:
no adoption), stopped at `go_deps`' preparation, were noted, and later
waited on `go_repository_cache`/`_tools` while those ran (served). Which
request comes first, and whether the SDK is there when the `go_deps` run,
is timing. Reproduced at will by slowing the SDK's download (a
forwarding proxy in front of the host's, `dl.google.com` at 1.5 MB/s, the
SDK ~47 s late): colds with c33a3bf9's scheduling took 258.8 and 263.8 s
(planning 222 / 226 s, "running" waits served 57 of 227 and 55 of 222),
0.5.5's 161.2 s; with the fix 165.2 and 177.7 s (the SDK itself late).

Fix (`note_blocked_on_group`): a speculation that stopped at a root of a
group that is prepared speculatively — only an attempt that used that
preparation can, and the root will be published into it — is noted too, so
`retry_adopting_speculations` queues it again once that root is published
there (`speculated_root_ready`), as it did for a stop at the group's
preparation. Scheduling only: what such an attempt computes and how its
outcome counts is unchanged (cold-p7, cold-p7-fix), and the attempt that
stopped there already used the speculative preparation (it was asked for
by the lane), so being noted changes no attempt's adoption, only when it
is queued again. Test
`speculations_stopped_at_a_root_of_a_speculated_group_go_on_once_it_is_published`
(`tool` sleeps 12 s, more than a dependency wait; `//p*` load `@gate`
first, so the lane asks for the `dep`s once the groups are prepared ahead
and their first attempts stop at `tool`'s root): in a run where two or
more `dep`s stopped there, all but the one the lane may hold are queued
again by `tool`'s publication and every such `dep` is published by its
speculation within 8 s of `tool` (3 s of work each, side by side). Red on
the earlier code (none of the stopped `dep`s queued again; in one run the
lane got two of three published 3 and 6 s after `tool`, one after the
other, and the walk executed the third). The walk's output either way.

The ahead-debug log opens its file once and writes each line with one
`write` (it opened the file per line, which shifted the races it traced,
and interleaved concurrent lines).

Measured: docs/OSS_CORPUS.md "cold-p7-v2".
