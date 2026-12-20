# The action scheduler's ready order

> **Status: not in any release; reverted before 0.5.25.** The estimated-chain
> order below helped examples-frontend (38.9 → 31.1 s) but not
> bwllaming/code: its full `build //src/... --jobs=16` was 4.4 / 7.2 / 4.0 %
> slower and 0.3 % faster in four alternating pairs against 0.5.24 (critical
> path longer in three; host load 30–40), so the ready order is the chain
> length again (0.5.24's scheduler, byte-identical). To come back, the order
> must be neutral or better on bwllaming/code's own trace (replayed, and in
> a quiet A/B).


`crate::scheduler` executes the planned action graph: it validates the
graph, then runs ready actions (every input produced) on a pool of at most
`--jobs` workers, `bazel test`'s test actions as leaves of the same graph
(docs/TEST_COMMAND.md). Outputs, action keys and console lines do not
depend on the order in which ready actions start; only the wall time does.
This page is about that order.

## History

- **Ids.** Ready actions started in action id order.
- **Chain length (P2, docs/OSS_CORPUS.md).** bazel-gazelle's `GoStdlib`
  waited 17 s behind ready C++ compilations that came first by id. With
  more than one job, the ready action heading the longest chain of
  dependent actions (counted in actions, `Graph::levels`) went first.
- **Estimated chain time (P10, below).** The chain length counts a cheap
  action like an expensive one: examples-frontend's next.js build waited
  behind long chains of 0.3 s npm lifecycle hooks. The key is now an
  estimate of the chain's time.

With one job the order cannot change the wall time and stays by id.

## Genuine 9.3.1

Bazel 9.3.1 has no priority for ready actions (the scheduler's comment used
to cite a `PriorityTracker`; 9.3.1 has none). Analysis and execution run
merged on `QuiescingExecutorsImpl.getMergedAnalysisAndExecutionExecutor`, a
`MultiExecutorQueueVisitor` with three pools; `NodeEntryVisitor.innerEnqueueEvaluation`
sends every `ExecutionPhaseSkyKey` (`ActionLookupData`,
`ArtifactNestedSetKey`, the top-level keys) to the execution pool,
`AbstractQueueVisitor.createExecutorService(--jobs, "skyframe-evaluator-execution")`:
a `NamedForkJoinPool` with `asyncMode = false`. A spawn blocks its pool
thread; the `ResourceManager` does not limit a host with more CPUs than
`--jobs`; `--experimental_async_execution` (virtual threads) is off.

So when an action completes, the evaluation of a consumer it readied is
pushed on that worker's own deque, and the worker pops its newest task
next (LIFO): a chain is handed from producer to consumer on one thread. A
worker with an empty deque steals the oldest task of another. The first
actions are found top-down from the top-level targets (each action
requests its inputs), in no particular order. In examples-frontend's
profile the next.js chain shows the hand-off: `TsProject pages` starts
0.01 s after `TsProject api` ends, the next.js `JsRunBinary` 0.00 s after
`pages`.

## P10: examples-frontend's build

corpus-rerun5 A/B (`build //...` right after a cold `build --nobuild`,
`--jobs=8`, fresh states): bazel-rs 0.5.20 38.6 s, genuine 26.9 s, the same
9,445 actions. Measured again for this change (scratch tooling below),
with a per-action timeline of each tool (genuine `--noslim_profile`, both
`--execution_log_json_file`; bazel-rs a scheduler trace with each action's
ready, start and end times and the phases of `action::execute`):

- **The critical path waits.** The next.js chain is
  `NpmPackageExtract next` → `TsProject api` → `TsProject pages` →
  `JsRunBinary next.js/.next` (one 12–15 s action). bazel-rs started the
  extraction 6.8 s after execution began (level 7: hundreds of ready
  extractions and hooks head longer chains, up to 11 actions) and each
  next step 2.8–3.0 s after its input was done: 15.4 s of waiting. The 8
  slots were busy with `NpmLifecycleHook` (304, chains of up to 8 hooks)
  and `NpmPackageExtract` (2,554) actions, which head longer chains.
- **The actions hold their jobs longer.** The actions' summed time is
  201 s in bazel-rs against 118 s in genuine (hooks 102 against 48 s,
  extractions 31 against 22, AstroBuild 6.8/2.9, ESLint 5.7/2.7, Webpack
  5.4/1.3), while their processes take about as long (the execution logs'
  wall times: hooks 35.9 against 32.9 s; the next.js process 8.3 against
  11.6 s). The difference is input staging: summed over the build, staging
  (`staged`: reuse reconciliation, store links and checks) 35 s for the
  hooks (~8,900 inputs each, 0.12 s per hook) and 8.7 s for the next.js
  action alone (18,360 inputs; its whole span 14.9 s around an 8.3 s
  process), the action key over the inputs 9.4 s for the hooks; genuine's
  sandbox setup of the next.js action is about 1 s. The next.js action is
  slower because of its staging, not CPU contention: its process ran
  faster than genuine's.
- **What each part costs.** A replay of the measured graph and action
  times on 8 slots reproduces the measured execution (33.10 s) exactly for
  the chain-length order; the best order with the actual times (the
  oracle) needs 25.2 s, the slot time alone (201.9 s / 8) 25.2 s. With
  staging at a tenth, the chain-length order would need 26.8 s instead of
  39.4 s (a slower run of the same build), the oracle 17.4 s: staging is
  the larger part of the gap, the order the other.

Orders compared by replay on the traces of five builds (examples-frontend
twice, googletest, bazel-gazelle, rules_kotlin; makespan in s, the
chain-length order equal to the measured run):

| order | frontend (1) | frontend (2) | googletest | bazel-gazelle | rules_kotlin |
|---|---|---|---|---|---|
| chain length (before) | 33.10 | 39.42 | 43.89 | 92.57 | 54.00 |
| global LIFO (newest ready first) | 30.85 | 36.85 | 44.24 | 95.56 | 59.68 |
| hand-off (a finished job takes its best readied consumer) | 31.02 | 36.99 | 44.19 | 95.74 | 54.89 |
| genuine-like work stealing (own deque LIFO, steal oldest) | 30.46 | 36.91 | 44.21 | 98.98 | 57.75 |
| chain of per-mnemonic mean times only | 27.13 | 29.55 | 43.93 | 92.67 | 62.70 |
| **estimated chain time (this change)** | **27.92** | **33.79** | **43.89** | **92.57** | **54.75** |
| oracle (actual times) | 25.24 | 25.86 | 29.93 | 92.33 | 53.83 |

OpenROAD's `//:openroad` (13,462 actions) is work-bound: chain length
1,263.5 s, this change 1,263.5, the oracle 1,262.5, global LIFO 1,284.1.

LIFO and hand-off move the next.js chain but starve an extraction that is
ready from the start, and lose 3–6 s on bazel-gazelle (fully
work-bound) and rules_kotlin (whose critical path is the longest chain:
the chain length is nearly optimal there). Mean times alone put
rules_kotlin's `Javac libcore.jar` (4.0 s; the mnemonic's mean 0.35 s)
last. The change keeps the chain length as a floor.

## The order

`Graph::ready_key`: the ready action with the largest urgency first, then
by id. The urgency of an action is the larger of

- its **estimated chain**: the estimates of the actions on the longest
  chain from it to an action nothing consumes, its own included, where an
  action's estimate is the mean time the executed actions of its mnemonic
  (`crate::profile::mnemonic`) held their job in this graph so far; an
  unseen mnemonic is 1 s for a process action and 0 for a native write or
  transform; and
- its **chain length** in actions (`Graph::levels`, as before) times the
  mean time of the executed process actions (1 s before any).

Before any execution both terms order like the chain length (the length is
at least the number of process actions on the chain), so P2 keeps its
order. As actions execute, a chain of a few slow actions (next.js's
`TsProject`s and `JsRunBinary`) passes a longer chain of fast ones (the
hooks). Local action-cache hits teach nothing (their time is not an
execution's); a remote or disk cache hit teaches its fetch time (how long it
held the job, as the critical path counts it). A build whose every action
hits the local action cache keeps the chain-length order. Actions are
classed by mnemonic and kind (native or process).

`Estimates` (per node: the mnemonic's class, the estimated chain; per
class: the measured total and count). A completion of an executed action
adds its time (`Completion::executed`, the job's time from its start) to its
mnemonic. The chains are recomputed (`Graph::reprioritize`: the
undispatched nodes, consumers first, and the ready set re-keyed) when an
estimate in use moved by 1.5× and 10 ms, at most once per `n / 512`
completions of an `n`-action graph, so a graph is walked at most about 512
times (24–100 in the five builds). Memory: 20 bytes per action.

The order is deterministic for a given sequence of completions and their
measured times (the start order already depended on the completion order).
Outputs and the content of console lines do not depend on it; the order of
those lines, and which actions ran before a fail-fast failure, do, as
before. With one job the order is the planned id order. No pass runs after
a fail-fast failure. `BAZEL_RS_TIMING` prints `PERF-STAGE reprioritize`
(passes, their total and longest time).

## Measured

Builds right after a cold `build --nobuild` (the corpus order), `--jobs=8`,
fresh states, 3 alternating rounds, non-LTO release builds of `main`
(before) and this change (after); wall (min / median), CPU and peak RSS
medians:

| build | before | after | genuine |
|---|---|---|---|
| examples-frontend `//...` | 37.2 / 38.9 s, 236.6 s CPU, 1,323 MB | 29.7 / 31.1 s, 234.8 s, 1,319 MB | 27.3 / 28.0 s, 271.5 s, 1,418 MB |
| googletest `//...` | 43.2 / 43.6 s, 239.2 s, 165 MB | 43.6 / 43.9 s, 239.9 s, 160 MB | |
| bazel-gazelle `//...` | 94.2 / 94.2 s, 965.7 s, 349 MB | 92.6 / 93.8 s, 950.6 s, 356 MB | |
| rules_kotlin `//...` | 61.8 / 64.7 s, 1,674 s, 1,195 MB | 62.8 / 65.3 s, 1,663 s, 1,189 MB | |

googletest, bazel-gazelle and rules_kotlin are within their runs' spread
(rules_kotlin's before: 61.8–74.7 s; the replay predicted +0.75 s there,
0 for the other two). examples-frontend: the gap to genuine 10.9 → 3.1 s. The next.js chain is
handed on without waiting (`TsProject api` → `pages` 0.0 s), the next.js
`JsRunBinary` starts at 14.7–16.1 s instead of 20.9–21.4. Every run of
either binary has the same 215,808 files below `bazel-bin`; any two runs
differ in the same 18 files below `next.js/.next` (next.js's per-build id,
its caches and trace: C7), one run also in `pages-manifest.json` (C11);
stdout differs only in webpack's own "compiled in N ms". In one state path
the two binaries' 9,400 action keys differ in 3, as two runs of the same
binary do (consumers of the `.next` tree); the action dumps
(`BAZEL_RS_DUMP_ACTIONS`, two state paths) are identical but for the
state path. googletest in one state path: stdout identical, the dumps
identical but for the rules_python interpreter repository's tree hash,
which changes with every fresh fetch of either binary (so do the keys of
its 53 consumers).

## Limits

- The estimates are per mnemonic: one slow action among many fast ones of
  its mnemonic (a large Javac compilation) is underestimated; the chain
  length keeps it from being starved but not from waiting.
- Nothing is learnt across builds (genuine has no history either); a
  history of action times in the cache (as ninja keeps `.ninja_log`) would
  order a repeated build like the oracle.
- The staging cost (above) is untouched: examples-frontend's actions
  still hold their jobs about 1.7× as long as genuine's.
