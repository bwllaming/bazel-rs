# Analysis snapshot: the store, the hit path and verify mode (L2-W5, L2-W6, L2-W5f, L2-W5g, L2-W5h, L2-W7)

Design: PLAN-L2 §1a–§1e, §5, §6 and PLAN-L2 update 1 (§(a) pinned replay,
§(b) printing protocol v1, decision (1) per-tree validation). Builds on the
recording layer and the local-repository replay
(docs/ANALYSIS_SNAPSHOT_RECORDING.md) and on the planned request
(docs/PLANNED_REQUEST.md). Code: `src/snapshot/` (`key`, `exe_id`,
`format`, `store`, `hit`, `save`, `capture`, `diag`, `telemetry`, plus
`validate`, `replay`, `codec`, `record`), wired in `src/main.rs`.

**Where.** `<state>` below is the workspace's state directory in the cache,
`<cache>/worktrees/<name>-<hash>/` (docs/WORKTREES.md): the git worktrees
sharing one cache each keep their own store, logs and budget, and the
snapshot key G names the workspace anyway (a snapshot is never portable
between worktrees). Before per-worktree state the store was
`<cache>/snapshots/`; a cache of that layout is not migrated (its snapshots
are simply never looked up again; delete the directory).

**On by default (L2-W7).** With `BAZEL_RS_SNAPSHOT` unset or empty (or
`=on`, `=1`, `=true`) every `build`, `test` and `run` reads and writes
snapshots: an unchanged re-run is a hit, anything else runs the full
analysis and saves it. `query` and `mod` never use it. The other values:

| `BAZEL_RS_SNAPSHOT` | |
|---|---|
| unset, empty, `on`, `1`, `true` | the default: look up, hit or run the full analysis and save it |
| `off`, `0`, `false` | **the escape hatch**: nothing snapshot-related at all — no lookup, no recording window, no stderr capture, no store write (not even `<state>/snapshots/`); every command runs the full analysis, exactly as before the snapshot existed |
| `verify` | a debugging tool for when a hit is suspected of a stale result: `on`, plus a shadow full analysis on every hit, compared with the hit before it executes (see "Verify mode" below, L2-W6); a difference is logged to `<state>/snapshots/verify.log` (every detail to `verify-details.log`, the snapshot set aside in `mismatched/`, L2-W5i) and the full analysis's plan executes, so the command's result is the snapshot-less one |
| `record` | the recording-only report (docs/ANALYSIS_SNAPSHOT_RECORDING.md); never reads or writes snapshots |
| anything else | reported on the diagnostics stream (`ignoring BAZEL_RS_SNAPSHOT=...`) and ignored: the default |

When a result looks stale, run the command once with
`BAZEL_RS_SNAPSHOT=verify`: it runs the full analysis beside the hit, names
any difference on stderr, in `verify.log` and in `verify-details.log`, sets
that snapshot aside in `<state>/snapshots/mismatched/` and gives the full
analysis's result (the next run analyzes and saves anew) — please report
such a mismatch ("Diagnosing a suspected stale result" below). `=off` gives the
full analysis's result without touching the store (a later default run
still uses the snapshot; the off run did repair any tampered repository
tree, see "Repository tree files on a hit"); deleting `<state>/snapshots/`
drops every snapshot and log. `BAZEL_RS_SNAPSHOT_EXPLAIN=1` says, on the
diagnostics stream (`bazel-rs-snapshot:` lines), why a lookup missed (the
first failing input), what a hit validated and replayed, and why a run was
or was not saved. `BAZEL_RS_TIMING=1` adds a `PERF-SNAPSHOT` line (key,
inputs, validation, replay, local trees, decode, status and attempt
times). Without them the snapshot prints nothing but the one line of a
failed hit that removes its snapshot (step 6 below).

## Failed builds (SURVEY3 S2)

A run whose analysis completed but whose execution failed (an action
failed, with or without `--keep_going`; for `test` and `run` in the build
part) is saved like a successful one: the plan does not depend on what
execution did, and a failed action has no cache entry, so the next run hits,
executes the failed action again and reports the same failure — its output
is the snapshot-less run's (Bazel's Skyframe likewise keeps an analysis
whatever its execution did). A failed hit still verifies its trees (step 6)
and keeps the snapshot when they verify (`heal-kept`).

**`--keep_going` analysis failures (small-items-1).** A `--keep_going` plan
that skipped what failed to analyze — a dependency that is no target of its
package, a package that does not exist, a rule's analysis error, a missing
input file — is saved too: the analysis evaluated every requested target,
each failure after reading the inputs that decided it, which the window
recorded like any other (the BUILD file that lacks the target, the absence
of the package's BUILD file, the absence of the input), and the plan carries
everything reporting reads of the failures (KeepGoingPlan: the root-cause
errors, the failed and unbuilt targets, the input errors, and — codec
format 15, B123's review S1 — the failures' root causes for the build
events: each cause once and each failed target's own, in a canonical order,
recorded whether or not the command streams build events, since their
options are no part of the key; tests/snapshot.rs
`keep_going_root_causes_stream_alike_on_a_hit`). So a hit reports
the same failures, builds the rest, and fails the same way, and declaring
the target, creating the package or the input misses. Before, every such
run was `taint errors: --keep_going analysis failures` and the next command
analyzed cold (the corpus's warm `build --nobuild --keep_going //...` of
projects with a failing target; which of them now hit was not measured:
several also fail in the target pattern phase or in a repository rule,
below).

Never saved: an analysis or loading error without `--keep_going` (the
planning fails: no plan; designing a saved failure, below), a `--keep_going`
failure of a host preparation budget (`... limit exceeded`: its ceilings
follow the memory cap, which is no part of the key), errors of the target
pattern phase (`Skipping '//x': …`, test-suite expansions: the phase a hit
skips reports them, `pattern_phase_failure`), and whatever else taints the
run. In particular **a failed repository fetch**, local or not: Bazel
never caches one (RepositoryFetchFunction throws EvalException and
IOException failures as TRANSIENT, RepositoryFetchFunction.java:709-724),
so the next command fetches again and may succeed (an `execute()`
result, a timeout, a host tool, the network). crate::repository_store's
`FailedTaint` is armed before a materialization does anything and
disarmed only by its success; any error — the cache or slot before the
execution, the execution, the publication — or a panic records
`repository-rule-executed: <repository> failed`. A success taints as
before (`ExecutedTaint`, settled by the re-probe; a local rule's replay
record). Before the review of small-items-1 a failing `local = True`
rule took neither path (its caller records only successes for replay,
and no `ExecutedTaint` exists for a local probe), nor did a non-local
rule failing before its execution (the slot's `unmark`/`fresh`): with
`--keep_going` such a failure was saved and replayed after its cause was
gone. protobuf's and rules_cc's warm corpus runs (a failing download, a
failing local rule) stay unsaved for this reason. The other failures
such a plan may now carry, audited for causes nothing records: a module
extension's failure taints (`extension-evaluated`: its EvaluatedTaint is
dropped unsettled, also an evaluation ahead whose failure is committed);
downloads taint with their execution or evaluation (`network`, its sink
unsettled); a registry archive's, Git override's or `@bazel_tools`'
failed materialization taints (its HeldTaint, `repository-materialized`);
a registry file's failure fails the module resolution (no plan); a host
budget's failure is refused above; a missing input or a source
directory's traversal error is a recorded observation (the absent
STAT, the errno of the failed read or listing), so its cause going away
misses. Pinned by `tests/snapshot.rs`
`action_failures_and_keep_going_analysis_failures_save` and
`a_failing_local_repository_rule_is_never_saved` (both also in verify
mode).

**Not done (design).** *A failed analysis without `--keep_going`*: saving
it would store the failure instead of a plan — the error the planning
returned, its exit code and everything printed after planning (the error
lines, `INFO: 0 processes.`, `Build did NOT complete successfully`, BEP
aborted events) — and a hit would replay the window and feed the stored
error into the same post-planning path; the recorded inputs are those the
evaluation read up to the failure (sound for the reported error: while
they are unchanged the same evaluation fails the same way). It needs a
codec section and a failure path in every command's tail (build, test,
run, the BEP's analysis-failure events), more than this change.
*`--lockfile_mode=off`*: such a run fetches its registry files and
evaluates its module extensions every time (no lockfile to reuse them),
so it is tainted `network` and `extension-evaluated`; genuine re-fetches
them too in `--batch` (its server keeps them in Skyframe). A sound
snapshot would record each fetched registry file's URL and digest and each
evaluated extension's downloads, and a hit would fetch them all again and
compare — network on every hit, but no analysis — plus the extension
results under a key of their inputs; also more than this change
(rules_zig 11.3 s, rules_rust-sys 7.7 s warm in the corpus).

## What a hit does

A `build`, `test` or `run` whose every recorded input is unchanged skips
module resolution, loading and analysis — no Starlark but the local
repository rules' replay and the defining modules of the plan's Args
`map_each` functions ("Args map_each functions" below) — and executes the
saved plan:

```text
full analysis: check point -> registry, modules, loading, analysis -> PlannedRequest -> finalize -> execute -> report
hit:           check point -> G -> snapshot validated ∥ replayed ∥ decoded -> window stderr -> finalize -> execute -> report
```

1. **Key G** (`snapshot::key`), computed at the check point (after the rc
   files, option parsing and the other bootstrap values; before the
   registry session opens): blake3 of the postcard encoding of the snapshot
   format and `CARGO_PKG_VERSION`; the **binary identity** (blake3 of
   `/proc/self/exe`, cached in `<state>/snapshots/exe.id` by the binary's
   stat key and written only for a binary settled two seconds before it was
   hashed); the command; the canonical workspace root and cache dir, the
   working directory, its package and its directory below the root; the
   startup options; the option units after rc and `--config` expansion,
   minus the execution-only list below; the targets (for `run` the target
   only: its arguments are used after execution); `BZLMOD_ALLOW_YANKED_VERSIONS`;
   and the validation policy. Including too much only costs misses: an
   option is left out only when its value was traced to execution,
   reporting or the code before the check point —
   `--jobs`, `--loading_phase_threads`, `--memory-limit`, `--show_result`,
   `--announce_rc`, the test execution options (`--test_output`,
   `--test_summary`, `--[no]cache_test_results`, `--test_arg`,
   `--test_filter`, `--test_timeout`, `--flaky_test_attempts`,
   `--runs_per_test`, `--test_sharding_strategy`, ...), the run options
   (`--script_path`, `--run_env`, `--[no]run`, `--run_in_cwd`,
   `--omit_run_args`), spawn strategies and sandbox paths, the remote cache,
   credential helpers, `--native-action-dump` and the UI options of the
   progress display (`--curses`, `--color`, `--[no]show_progress`,
   `--show_progress_rate_limit`, `--[no]progress_in_terminal_title`,
   `--ui_actions_shown`; docs/PROGRESS.md) (`snapshot::key::EXCLUDED`
   lists them with the reason). The test filters, `--build_tests_only`,
   `--[no]expand_test_suites` (the target pattern phase selects the targets
   and tests before planning, and the planned request carries its expanded
   sets) and `--run_under` (a label adds the late-bound run_under edge to
   every test rule and the runner's runfiles to its tree; the test runner
   reads the prefix too) stay in G. `--target_pattern_file` stays as given;
   the patterns read from the file are the key's targets.
   Test and debug hooks (`BAZEL_RS_LOADING_JITTER`,
   `BAZEL_RS_LOADING_NO_DEMAND`, `BAZEL_RS_VERIFY_VIEWS`,
   `BAZEL_RS_VERIFY_ARTIFACTS`, `BAZEL_RS_DIGEST_MEMO`,
   `BAZEL_RS_TIMING_ALLOC`, every `BAZEL_RS_DEBUG_*`) turn snapshots off
   for the command: neither read nor written.
2. **Lookup**: `<state>/snapshots/v1/<first 16 bytes of G in hex>.snap`;
   the header must carry this format, this binary identity and the full G.
   The INPUTS and EVENTS sections are read by offset and checked against
   their checksums.
3. **In parallel**, with file descriptor 2 captured and discarded (a
   replayed definition's `.bzl` closure may `print()`; that print is
   already part of the recorded window bytes — with replay records, a
   capture that cannot start is a miss; a panic restores stderr first, so
   its message is seen; L2-W5f review F5, F6). The first of the three to
   fail cancels what the others have not started yet — the replay's
   remaining definition loads and executions, the plan's remaining chunks
   (F7) — so a miss's full analysis need not wait for the ~0.1 s replay;
   under EXPLAIN everything runs to completion to name every mismatching
   local repository:
   * **validation** (`snapshot::validate::validate_for_hit`, stopping at the
     first mismatch, which EXPLAIN names): per tree by default — the
     observations outside verified repository trees and those at or below a
     tree's symlinks, the environment digests, and each tree's root,
     manifest and directories (L2-W5f review F3: any file added, deleted or
     renamed in a tree moves a directory's key, a miss); everything under
     `--verify_repo_tampering` / `BAZEL_RS_VERIFY_REPOS=full` (the policy is
     part of G). The environment digests are compared with **this command's
     repository environment** — the client environment with `--repo_env`
     applied in order, the very map the full analysis reads (L2-W5f review
     F1: `--repo_env=X=v --repo_env=X` makes `X` follow the client again;
     such names were once skipped as "fixed", a reproduced false hit). Settled stat
     keys are trusted; racy or changed READ / READDIR observations are
     re-read and compared by content; a changed integrity entry misses; a
     racy one (a tree published, or its manifest refreshed, less than two
     seconds before the recording) verifies its tree against its manifest,
     and so does a manifest rewritten since the recording (L2-W6: the warm
     probe of any later full analysis — of another target, or verify
     mode's shadow — refreshes a settled tree's stat fingerprints into its
     manifest; it still describes the same content-addressed tree, so that
     is no miss). Such a tree is verified the way its store's warm check
     verifies it before reuse — trusted by the manifest's settled stat
     fingerprints, every file read under `--verify_repo_tampering` — and
     only when that fails by reading every file against the manifest's
     content (always reading cost the first derived hit after `bazel-rs
     affected`, whose analyses refresh the manifests, a re-read of every
     repository tree: 11.6 s for 5,007 trees locally). A derived hit takes
     the INPUTS its candidate's prevalidation decoded and validated instead
     of doing both again, and reads its family's candidates only until one
     serves (`PERF-SNAPSHOT derive` under `BAZEL_RS_TIMING`). Below 4,000
     checks one thread runs them; on more threads
     the reported mismatch is still the first failing check in path order
     (a changed discovery listing, decided last, yields to any other
     mismatch). **Discovery listings** (incr-newdir): a changed
     READDIR[dirs] listing of package discovery is decided after every
     other check passed, and *excused* when it changed only by directories
     that hold no package — a test's `__pycache__`, an editor's or a tool's
     cache directory written beside sources under `//src/...` used to miss
     and, a listing of the target patterns, re-analyze everything. The
     recorded listing must digest to exactly the directories the recording
     saw below it (a discovery listing of each, or the LSTAT discovery now
     records of each subdirectory it skips: reserved and invalid names,
     ignored paths, store prefixes — or that without LSTAT-only ones with
     observations below them, a glob's), with their type now; then those it
     lists now that are not among them are *added* and must each be a
     directory whose tree, walked now like discovery walks but into every
     subdirectory (not following links; at most 10,000 directories per
     validation), has no `BUILD.bazel` / `BUILD` in any directory
     (any entry of that name that resolves refuses, a directory named BUILD
     included; a dangling link is no package, as for discovery), every directory listable and every entry's type readable;
     those among them it no longer lists are *removed* and must be gone
     (lstat ENOENT), and the discovery listings at or below them are
     excused too (a removed package misses by its BUILD file's STAT; a
     directory replaced by a link misses). Then discovery finds the same
     packages and no error, given the other observations, which hold. No
     other reader uses these listings: a glob records its own projection
     (a new directory a `**` pattern descends into misses, and incremental
     analysis attributes it to the globbing package); `.bazelignore`,
     REPO.bazel and `--deleted_packages` are READs and the key. An excused
     listing keeps its recorded digest and key (no refresh), so every later
     lookup checks it again — a BUILD file added in the new directory later
     is a miss then. The hit's EXPLAIN line counts them (`N discovery
     listing(s) changed only by directories without packages (A added, W
     directories checked; R removed)`); incremental analysis's changed
     observations leave them out (`validate::changed_observations`); verify
     mode's shadow full analysis may record another outcome for an excused
     listing and, below an added directory, the discovery listings, absent
     BUILD-file STATs and skipped-directory LSTATs of its walk (a note, not
     a mismatch: `verify::compare_recordings`). The record mode's dry run
     still counts every changed listing.
   * **replay** of every `local = True` repository rule the recorded run
     executed (`snapshot::replay`), against the pinned repository set,
     with **this command line's** resolver options and repository
     environment: every replay must reproduce its identity inputs and tree
     and print nothing.
   * **local trees** (L2-W5h), beside the replay: each such repository's
     published tree — the one the build reads — must still hold what its
     execution produced (crate::repository_store::verify_local_publication:
     the manifest beside it records the execution's identity and tree
     digest, and the tree verifies against it — content, modes and links,
     trusted by stat outside the racy window, every file read under
     `--verify_repo_tampering`), on up to 4 threads; a difference is a miss
     naming the first differing entry (`local repository <name>: its
     published tree differs from its manifest: <entry> <path>`, events.log
     reason `local-tree`), and the full analysis repairs the tree.
   * **plan**: the PLAN section read, checked and decoded
     (`snapshot::codec`, chunks decoded on threads for large plans), then
     its Args `map_each` functions resolved from their portable
     descriptions (`snapshot::mapper::resolve_request`: each defining
     module loaded once against a repository set pinned to the snapshot's
     tables; a failure is a miss, `the plan's map_each functions do not
     resolve: ...`).
   * **warm-up**: the digest table (crate::digest_memo) is loaded for the
     execution tail.
4. The workspace status of the plan's status placeholders — or of a plan
   whose planning computed it without any (`--nobuild` with a consumer of
   `ctx.info_file`: the command still ran; the INPUTS section records it,
   L2-W5f review F2) — is computed (quietly): a status command that now
   writes to stderr is a miss (a full analysis would print it during
   planning, inside the window, and never save the run) and the snapshot is
   removed, so later runs run the command once again, in their full
   analysis (this miss ran it twice).
5. Nothing has printed so far: any mismatch, error or panic (caught) is a
   miss, and the command continues as a full analysis exactly as if no
   snapshot existed. EXPLAIN names the first failing check and, when their
   replay differs too, the mismatching local repositories (`miss <key>:
   ENV W5_LOCAL: value changed; and local repository +local_rule+localrepo:
   the identity inputs differ`; several are named with a count). On a hit the window's stderr bytes are written, then
   the decoded request is finalized (status, inherited environment) and
   executed by the same code as a planned one (`build_tail`, `test_tail`,
   `run_tail` in src/main.rs).
6. After a hit: keys a content check found settled are written back — the
   snapshot is rewritten in the background with the refreshed INPUTS, and
   renamed over the file the hit read only while its path still names
   that file (L2-W5h: its device and inode, checked right before the
   rename; L2-W5i: the hit keeps that file open until after the rename, so
   a newer file cannot reuse its inode number and pass the check) — and the
   file's modification time is set (LRU). A snapshot healed, set aside by a
   verify mismatch, evicted or saved anew before the check stays so. The
   check and the rename are two steps, though, not one atomic step: a
   removal or a save in the instant between them is overwritten by the
   refresh. The precise guarantee: at worst one lost newer snapshot (that
   command's next run misses and saves again) or one snapshot a heal or a
   verify mismatch had just removed coming back once (its next hit fails
   and heals again, or under verify mismatches again) — never a false hit:
   the refreshed file holds the recorded inputs of the file the hit read
   (with the stat keys a content check settled) and is validated on every
   lookup like any other, so it can only hit where that file could have. When the command fails — in
   the build part, in the tests (`test` before it exits 3) or after the
   build part (`test`'s test runner staging a runfile, `run`'s
   preparation) — the hit may have trusted a damaged tree (per tree, a
   store tree file's own bytes and mode are not validated, and execution
   itself may have changed a local repository's tree checked before it;
   the full analysis repairs both), so the snapshot is removed, and one
   line says so, when
   * the tree containing a repository-store path the error names —
     quoted or not, existing or not, as given or canonical (L2-W5f review
     F4) — no longer verifies; L2-W5h: that tree is checked first instead
     of removing the snapshot outright, so a failure that merely mentions
     an intact store path keeps it (`bazel-rs: removed the analysis
     snapshot of this build: its failure involves <path> in the repository
     store, whose tree <root> no longer matches what the analysis recorded
     (<entry>); the next build re-analyzes and repairs it`); or
   * a tree of the snapshot no longer verifies (L2-W5g, verification-based
     healing): each verified store tree once — an owner's tree as its
     store's warm check does before reusing it (content, modes and links,
     trusted by stat outside the racy window, every file read under
     `--verify_repo_tampering`), a tree only a link crossed into as the
     crossing did (content only, L2-W5h) — and each local repository's
     published tree against its manifest, which must record the replayed
     execution's identity and tree digest (`bazel-rs: removed the analysis
     snapshot of this build: it failed, and the repository tree <root> no
     longer matches what the analysis recorded (<entry>); the next build
     re-analyzes and repairs it`, the entry being the first that differs,
     L2-W5h: `extra`, `missing`, `kind`, `mode`, `content` or `link` with
     its path below the root — or `manifest`, `unreadable`, `other`).
     Under the full policy the store trees are left out (L2-W5h: the
     lookup validated every file's INTEGRITY entry already).

   The failure happens once: the next run's full analysis repairs the tree
   (the hit does not: re-executing a repository rule needs the analysis).
   A failure with intact trees keeps the snapshot — the check walks the
   trees (`PERF-SNAPSHOT heal trees=<n> healed=<bool> ms=<t>` under
   `BAZEL_RS_TIMING=1`). Each removal appends a `kind=healed` line to the
   event log (below), whose reason is `<rule>:<entry>` (`store-path` or
   `tree`) and whose path is the differing entry's; each failure that kept
   the snapshot a `kind=heal-kept` line (L2-W5i: the trees it checked and
   what that cost — a failure the snapshot had no part in, such as a
   compile error or a failing test).

**Repository tree files on a hit (an accepted deviation, L2-W5f lead
decision on review F3; corrected and narrowed by L2-W5g and L2-W5h).**
Per tree, a hit validates a store tree's root, manifest and directories,
not its files: a file added, deleted or renamed anywhere in a tree is a
miss (its directory's lstat key moved; the full analysis repairs the tree,
`a_file_or_directory_deleted_from_a_repository_tree_misses`), but an
in-place edit of a file's bytes or mode keeps every directory key. So **a
hit does not see byte or mode tampering of a file in a store tree that
execution uses** (an action input, a tool, a test's or `run`'s runfile):
it executes with the tampered file, where a run without the snapshot
repairs the tree first (its warm probe sees the mode, size or change time
differ, re-executes the rule and republishes the tree). A local (`local =
True`) repository's published tree no longer belongs here (L2-W5h): every
hit checks it against the replayed execution (step 3, *local trees*), so
its tampering is a miss and the full analysis repairs it
(`a_tampered_local_repository_misses`, the reviewer's chmod and in-place
cases in both modes). Such a tree's manifest carries no stat fingerprints
(its files are younger than the racy window when it is published, and a
local tree is never reused), so the check hashes its files: on ~/code 45
trees, 151 entries, 68 KB, 3–12 ms on up to 4 threads beside a replay of
120–150 ms — the attempt did not get slower (oauth2token build 144.5 →
144.1 ms, B2 `--nobuild` 141.4 → 141.5 ms, means of 6 hits each). No
always-miss: after executing all 689 oauth2token actions sandboxed and
again unsandboxed (`--spawn_strategy=standalone`, action cache emptied)
and its test unsandboxed with `--nocache_test_results`, every later lookup
hit. The L2-W5f re-review reproduced the store-tree consequence before
L2-W5g: `chmod 644` on a store-tree tool failed its genrule with
`Permission denied` (exit 1) on every `on` run while the snapshot-less run
repaired the tree and exited 0; an in-place edit of a test's store
runfile failed the test on every `on` run (the same in a `local = True`
repository's published tree, which L2-W5h turned into a miss) — only
failures whose error named an absolute store path healed. Since L2-W5g a
failed hit verifies the snapshot's trees (step 6): such a failure happens
once, the snapshot goes, and the next run's full analysis repairs the tree
and succeeds (`a_failed_hit_on_a_tampered_store_tree_heals`). **What
persists under `on` is store-tree tampering that does not fail the
command**: the execution
phase hashes every action input — crate::digest_memo keys the files of the
tree stores by their *change time*, so an edit that keeps the size and
restores the modification time is still re-hashed — so the action runs
again with the edited bytes and may produce a different output
(`a_hit_hashes_an_edited_tree_file_by_its_change_time`; never a stale
cache hit); a test that still passes runs on the edited runfile; and the
program `run` starts replaces bazel-rs's process, so its failure is never
seen. `BAZEL_RS_SNAPSHOT=verify` avoids it: the shadow full analysis
repairs the tree before the hit executes — a mismatch (`first=taint`, the
full analysis's plan executes). `--verify_repo_tampering` /
`BAZEL_RS_VERIFY_REPOS=full` avoids it too (every INTEGRITY entry
validated: the tampered file is a miss, which repairs the tree). The directory
entries cost the hit more checks — on ~/code 10,313 instead of 1,009
(oauth2token) and 16,605 instead of 3,035 (B2), validated on 16 threads in
35–62 ms on the loaded shared machine, beside a replay of 200–300 ms there —
and INPUTS grows from 265 to 651 KB (oauth2token) and 389 to 953 KB (B2): the
hit's wall stayed within the noise (0.60–0.70 s vs 0.60–0.78 s; B2
0.34–0.48 s vs 0.33–0.39 s).

*How genuine Bazel 9.3 compares* (L2-W5h; /tmp/opencode/bazel-9.3-reference).
A **live server** re-checks, before every command, the files of external
repositories that are in its Skyframe graph:
`--experimental_check_external_repository_files` (default true,
RepositoryOptions.java ~322; natively accepted without effect,
docs/RC_OPTIONS.md) makes
SkyframeExecutor.handleDiffsWithMissingDiffInformation
(SkyframeExecutor.java ~3938–4033) check the `EXTERNAL_REPO` file states,
and a file whose type, size, digest (where the file system supplies one),
inode or modification time changed re-fetches its repository with a
warning (FileStateValue.compareContents ~249–285,
DirtinessCheckerUtils.java ~154–166, ExternalFilesHelper.java ~392–413:
`Repository '...' will be fetched again since the file '...' has been
modified externally`). A change of the change time alone — a `chmod`, or
a same-size edit that restores the modification time on the same inode —
is `SAME_EXCEPT_CHANGE_TIME`: the node is re-evaluated, the repository is
not re-fetched, and the tampering persists. A **fresh server** —
`--batch`, which is what every bazel-rs process corresponds to (no
daemon) — reuses a non-local repository whose marker file is up to date
(RepositoryFetchFunction.java ~252–256), and the marker records only what
the rule read (DigestWriter.java ~104–130: its recorded inputs), never the
repository's own files, so any edit of them persists; `local = True`
repositories are always re-fetched (RepositoryFetchFunction.java
~502–509). With the snapshot **off**, bazel-rs is stricter than both: its
warm probe verifies every reused tree against its manifest — mode, size
and the stat fingerprint, change time included, hashing a file on any
difference; every file under `--verify_repo_tampering` — and re-executes
the rule on a difference, and it re-executes every local rule. A hit
under `on` is as strict as a fresh Bazel server for a store tree's files
(stricter for additions, deletions and renames, which are misses) and as
strict as the snapshot-less run for a local repository's tree (L2-W5h).

*Recovering from a tampered store tree*: one run with
`BAZEL_RS_SNAPSHOT=off` repairs it — its warm probe sees the
file differ, re-executes the rule and republishes the tree, a new
directory — and the snapshot then misses on the renamed or changed
directories (`integrity` with the tree's path in events.log) and saves
anew; `BAZEL_RS_SNAPSHOT=verify` repairs it too (the shadow analysis), and
removing `<state>/snapshots/v1/` drops every snapshot. A local
repository's tree needs nothing (every hit checks it).

*Exits that never heal*: the healing check runs only when bazel-rs itself
sees the command fail after a hit, so these leave a damaged store tree in
place until a full analysis runs: Ctrl-C, SIGTERM and SIGKILL (the process
ends before any check); the memory watchdog's exit (code 33); an uncaught
panic (the process ends with its message, code 101); `run` whose program fails
after the exec (bazel-rs's process is the program then); `run
--script_path` (the script runs later, outside bazel-rs); and tests that
still pass on the damaged runfile.

## Derived hits (ci-pipeline-perf)

Code: `src/snapshot/derive.rs`, the recording in `Engine::plan_build`
(`DeriveRoots`) and `Engine::derive_coverage`, the lookup `derived_hit` in
`src/main.rs`. Tests: `tests/snapshot_derive.rs`, `tests/affected.rs`
`the_build_and_test_after_affected_derive_their_plans`.

An exact hit needs the same command and the same patterns. ~/code's CI runs
`build --keep_going --target_pattern_file F1` and then `test --keep_going
--test_output=errors --test_summary=terse --local_test_jobs=4
--test_tag_filters=-nightly --target_pattern_file F2` of the test rules
among F1's labels: the test paid the build's analysis again (~110–165 s),
where genuine Bazel's one server configures nothing again (`INFO: Analyzed
155 targets (0 packages loaded, 0 targets configured)`). A **derived hit**
serves a `build` or `test` whose labels are a subset of a saved snapshot's
with the snapshot's plan restricted to them.

* **Family key F** (`snapshot::key::family`): G without the command (`build`
  and `test` alike; with `--output_groups` the command stays, since `test`
  keeps the `default` group), without the targets and without the options
  that only select targets or say whether to execute
  (`snapshot::key::FAMILY_EXCLUDED`: `--keep_going`/`-k`, `--[no]build`,
  `--target_pattern_file`, the four test filters, `--build_tests_only`,
  `--build_tag_filters`, `--expand_test_suites`). Every other option of G is
  in F (`--define`, `--test_env`, ...): one family plans each configured
  target alike.
* **Recording** (the DERIVE section, compressed like the plan; a hit never
  reads it): a full analysis of a `build` or `test` that saves records per
  requested label the producers of what *building* it builds (its requested
  and hidden top-level artifacts as a target that is not run) and, per test
  rule, what *running* it in a `test` builds with its run plan — the one the
  `test` planned, or one planned on the side (`trees` false, never added to
  the build's own reachability roots: the build's plan is byte-identical,
  checked on ~/code: 15,220 actions) for a test rule only built. A marker
  `<state>/snapshots/derive/<F>/<G>` names the snapshot. Not recorded:
  `run`, top-level aspects, skipped incompatible targets, analysis errors,
  coverage (no snapshot), an incremental save's spliced plan.
* **Lookup**, after the target pattern phase (which selects the labels,
  expands test suites and applies the filters exactly as before): when the
  request has no snapshot of its own (one that missed has changed inputs:
  the family's would miss too, and the full analysis saves as before), the
  most recent snapshot of the family whose labels cover the
  request's (and whose run plans cover its tests with the same `trees`) is
  validated like an exact hit — every recorded input unchanged, local
  repositories replayed — and its decoded plan is **derived**: the actions
  reachable from the requested labels' roots (and the workspace status
  actions of an executing build), in the saved order; the requested
  artifacts, results, build events (`--build_event_json_file`), run plans
  and test properties of the requested labels, in request order; a
  `--keep_going` plan without failures. A `--nobuild` snapshot serves an
  executing build only when no derived action reads the workspace status
  (its consumers have no producer there) or a source directory (never
  traversed there; the recording lists the roots reaching such actions, so
  the candidate is passed over before anything is given up); the status
  placeholders are added.
* **What it prints**: `INFO: Analyzed N targets (P packages loaded, 0
  targets configured).` (P: what the target pattern phase loaded) and the
  `Found` line, like a warm Bazel server, which does not replay the
  `print()`s and warnings of the configured targets it already has either.
  The loading-phase prints of the pattern phase are printed as always.
  Otherwise the derived plan is the full analysis's but for two things the
  saved analysis decided: the plan order, and the owner of a shared action
  (two targets declaring the same output: the first planned owns it). On
  ~/code (the CI `test` of 152 labels from the `build` of 480) the derived
  plan equals a full analysis's in its 13,392 actions but for the 54
  actions `message-core/web:build_copy_srcs_to_bin` owns instead of
  `message-core/web:check_types` and the 4 runfiles actions naming them.
* A derived run is **not saved** (its own key keeps missing; the family
  serves it). The candidate's recorded inputs are validated first, while
  the command can still save its own analysis: a candidate whose inputs
  changed leaves its family (`derive G: not from S: <the change>`), the
  next candidate is tried, and without one the full analysis is saved as
  before. Only a candidate that
  validated but whose hit then fails (its replay, its local trees, its
  plan) leaves an unsaved full analysis. `BAZEL_RS_SNAPSHOT_DERIVE=0` turns
  recording and lookups off; verify mode and `bazel-rs affected`'s
  plannings never derive. EXPLAIN says `derived G from S: N target(s), M
  action(s); hit S: ...` or why a candidate did not cover the request.
* **Source directories** (affected-cold-speed). The `--nobuild` planning
  `bazel-rs affected` saves for derivation (crate::affected::SAVE_VAR)
  traverses every source directory an executing build of its plan would
  (requested artifacts and action inputs, crate::source_directories),
  without failing: when none fails (the traversals' reads are recorded
  inputs), the DERIVE record says so (`Coverage::source_directories_checked`)
  and its actions reading a source directory may serve an executing build.
  A failed traversal keeps the rule above.
* **Limits.** A snapshot is stale once anything it read changed. ~/code's
  CI `build` used to analyze in full after `affected` for two reasons, both
  gone: the `query` between them rewrote the hidden lockfile `affected`'s
  head planning read (now recorded by the entries it used, "The hidden
  lockfile" above), and the head's `test --nobuild` plan reaches a source
  directory (rules_js `sharp@…/lc`; now traversed, above). Since
  affected-reuse-cold a head planning that evaluated module extensions or
  downloaded registry files is saved too ("A cold run is saved as the warm
  run would be" below); on a cold ~/code cache the build still analyzes in
  full because the `query` between them changes a published tree
  (docs/AFFECTED_TARGETS.md §8.10).

| ~/code CI (PR 13252), cache of the steps before | before | derived |
|---|---|---|
| `test --nobuild` of the 152 test labels after `build --nobuild` of the 480 | 113 s | 7 s |
| `build` of the 480 after `affected` and `query` (warm cache; affected-cold-speed) | 128 s (115 s analysis) | 30 s (16 s) |

## Verify mode (L2-W6)

`BAZEL_RS_SNAPSHOT=verify` is `on` (a miss saves exactly the same way),
and every hit also runs the full analysis in its shadow
(`snapshot::verify`, PLAN-L2 §1b layer 3, update 1 row W6) before the hit
executes. With the snapshot on by default (L2-W7) it is the debugging tool
for a suspected stale result: a verified hit costs a full analysis (plus
the comparison, ~0.1 s on ~/code), so it is meant for a command or a
session, not as a permanent setting:

```text
hit (validated ∥ replayed ∥ decoded, nothing printed; refreshed keys held back)
  -> recording window + replay capture + stderr captured (capture::Mode::Shadow: kept, never printed)
  -> the full analysis, exactly as a miss runs it -> at the end of planning (plan_request), compare:
       the planned request   its encoding must be the PLAN section's bytes (deterministic encoding); the
                             post-planning warnings and errors are named apart, the outline field by field,
                             the first differing actions as a line diff of their Debug form
       what planning printed the captured bytes must be the EVENTS section's (a line diff)
       the recording         under the snapshot's policy: an observation (path and operation), environment
                             variable or verified tree recorded now but not in the snapshot = incomplete
                             recording; an outcome now different from the snapshot's (contents, listing,
                             type, target — stat keys and racy flags aside) = mismatch
       local repositories    each execution of the full analysis against its replay record: identity
                             inputs and tree digests, identity, published root, definition, bound
                             attributes, output, host facilities (the mismatching repository is named)
       saveable              no taint, no pending lockfile write, a complete capture, planning succeeded
        status                the full analysis computed the workspace status exactly when the snapshot did
  -> match: the hit's own window bytes print and the snapshot's plan executes (what `on` would run);
            the refreshed keys are written back
     mismatch: every difference on the diagnostics stream (`bazel-rs-snapshot: verify ...`), one line
            appended to <state>/snapshots/verify.log and that line with every difference to
            verify-details.log (L2-W5i), the snapshot set aside in <state>/snapshots/mismatched/
            (L2-W5i; before, deleted — either way the next run analyzes and saves anew), nothing
            saved; then (the default, L2-W5f) what the full analysis printed while planning prints
            and the FULL ANALYSIS's plan executes — the command's output and exit code are those of
            a run without the snapshot; with BAZEL_RS_SNAPSHOT_VERIFY_STRICT=1 (tests, CI) nothing
            executes and the command exits 70
```

Verify mode's shadow capture (`capture::Mode::Shadow`) keeps what
the full analysis prints without printing it — the hit prints its own
bytes. When those bytes can no longer be compared it forwards them
instead (L2-W5g; before, they were lost): on more than 16 MiB
(`capture::LIMIT`) the kept bytes go to stderr at once and every later byte
follows; a panic or the memory watchdog's exit that ends the capture early
writes the kept bytes before the panic message (or the exit); and a stop
while a process still holds the pipe (a lingering child) writes the kept
bytes, after which the detached reader forwards what still arrives. Each
of these is a mismatch (`window`) or the end of the process, whose output
is the full analysis's; the mismatch path then does not print the bytes a
second time.

`<state>/snapshots/verify.log` (binary-safe: every field one token,
`\xNN`-escaped, `-` when absent) holds one line per mismatch:
`<UTC time> <unix seconds> key=<short G> command=<command> first=<class> differences=<n> taint=<first taint> path=<first differing path> targets=<patterns>`,
the class of the first difference being one of `plan`, `window`, `taint`,
`recording`, `env`, `replay`, `lockfile`, `status`, `analysis-failed`,
`abandoned` or `cannot-verify` (a session that could not start: logged, the
snapshot kept, the full analysis runs unverified; strict: exit 70). L2-W5g
added `taint` — the name of the full analysis's first taint
(`repository-rule-executed` for a tree the full analysis repaired) — and
`path` — the first path a difference names (an observation recorded now
but not in the snapshot, or with another outcome; a tree verified now but
not in the snapshot; a local repository's published root), in the order
the differences are reported. To check a command or a series of commands:
`BAZEL_RS_SNAPSHOT=verify` (plus `BAZEL_RS_SNAPSHOT_EXPLAIN=1` for the
`verified` lines), then read the log — and the event log below
(`scripts/snapshot_soak_report.py <cache>` summarizes them; "Diagnosing a
suspected stale result" below is the guide). The test suite runs the same
way (L2-W7): `BAZEL_RS_SNAPSHOT=verify BAZEL_RS_SNAPSHOT_VERIFY_STRICT=1
cargo test` verifies every hit of the CLI tests and fails a disagreeing one
with exit 70 (the harnesses that clear the environment forward both
variables, tests/support/verify_env.rs; those that pin their environment or
set the mode themselves — tests/snapshot.rs — do not).

**What a mismatch leaves behind (L2-W5i).** A `first=plan` line alone is
not actionable, and the differences used to reach stderr only while the
snapshot was deleted. Now each mismatch also appends a block to
`<state>/snapshots/verify-details.log` — its `verify.log` line, then
`snapshot: set aside as <path>` (or `removed`, `kept` for `cannot-verify`,
`gone already`) and every `verify mismatch:`, `verify   <detail>` and
`verify note:` line the diagnostics stream shows (indented by two spaces;
a detail's own newlines become further indented lines, control
characters `\xNN`; at most 4 KiB per line and about 64 KiB per block, the
rest counted) — bounded and rotated like the other logs (1 MiB plus one
`.1`). The mismatching snapshot is **moved** to
`<state>/snapshots/mismatched/<UTC time>-<key>-<pid>.snap` instead of being
deleted (crate::snapshot::store::set_aside; a move that fails deletes it,
and the block says so). The next lookup misses (`absent`) as before. The
directory keeps the **3 newest** files; it is outside `v1/`, so lookups
never read it and the garbage collection neither counts it against its 64
snapshots and byte budget nor removes it — its own bound is those 3 files (at most
3 × 512 MiB, in practice 3 × the size of the largest snapshot, tens of MB
on ~/code).

**The event log (L2-W5g `miss.log`, renamed and completed by L2-W5h).**
`<state>/snapshots/events.log` (the same encoding) holds one line per
snapshot event of every command with the snapshot on — in `on` and
`verify` mode alike, plus `record`'s report — so the logs have a
denominator: every lookup's hit or miss with the attempt's wall time, every
save, every full analysis that was not saved, verify mode's outcome of
every hit (`verified`, or `mismatch` with verify.log and, L2-W5i,
verify-details.log holding the details), every failed hit that removed its
snapshot (`healed`, step 6) or kept it (`heal-kept`, L2-W5i) and every
snapshot garbage collection evicted (`evicted`: an `absent` miss of an
evicted key is no snapshot that was never saved). A reason that repeats
shows without EXPLAIN — a tool that writes into a store tree's directory
(an older binary's tree; published trees are sealed now,
docs/REPOSITORY_SLOTS.md), say, makes every lookup miss on that directory's
INTEGRITY entry. Every
line has the same fields:

```text
<UTC time> <unix seconds> kind=<kind> mode=<on|verify|record> key=<short G> command=<command> reason=<class> path=<path> ms=<wall ms> detail=<text> targets=<patterns>
```

| kind | logged | reason | ms |
|---|---|---|---|
| `hit` | a lookup hit (in verify mode before its shadow analysis); `detail` splits the time (key, inputs, validate, replay, local, decode, status) | - | the attempt, key included |
| `miss` | a lookup missed; `detail` is the reason EXPLAIN prints | its class (below) | the attempt |
| `saved` | a full analysis was saved; `detail`: bytes, actions, replays, binary (the first 8 bytes of the binary identity, L2-W5i: the soak report sees an upgrade) | - | check point to rename |
| `not-saved` | a full analysis was not saved | its class (below) | - |
| `verified` | verify mode: the shadow analysis agreed | - | analysis and comparison |
| `mismatch` | verify mode: it disagreed (`path`: the first differing path; verify.log and verify-details.log hold the rest) | the first difference's class | - |
| `healed` | a failed hit removed its snapshot (`path`: the first differing entry) | `<store-path\|tree>:<entry>` | the trees' check |
| `heal-kept` | a failed hit kept its snapshot: every tree verified (L2-W5i; `path`: the store path its error named, if any; `detail`: `trees:<n>`) | - | the trees' check |
| `evicted` | garbage collection removed the snapshot of `key` (`command=-` and no targets: those of the evicted snapshot are not known there); `detail` names the save that collected it | `count` or `bytes` | - |
| `recorded` | `BAZEL_RS_SNAPSHOT=record` reported (no key) | eligible: `yes`, `no`, `unless-pruned` | - |

`scripts/snapshot_soak_report.py <cache dir>` (`--json` for a JSON object;
`--workspace <dir>` names the cache's workspace when the cache is not its
`bazel-rs-out`; `--archive <dir>`, L2-W5i, first appends the cache's log
lines the directory does not hold yet — counted, so an event logged twice
is kept twice; a line being written is left for the next run — and
reports over the whole archive) prints the counts per mode and kind, misses and unsaved
runs by reason, the number of keys (those seen only in an eviction counted
apart), the hit rate on unchanged re-runs over all keys and per key (hits
over the lookups once a snapshot of the key exists — saved, hit, or read by
a lookup that missed on an input — that hit or missed for no input:
`absent` right after a save with no removal since, `unreadable`, `capture`,
`panic`, `other`; a miss naming a changed input, an `absent` miss after an
eviction, heal or verify mismatch, and an `absent` miss while none is saved
are counted apart), the keys never saved (L2-W5i: no save, hit or snapshot
read; with their not-saved reasons — expected when every run was tainted,
`network` say, or failed; `capture`, `too-large`, `incomplete`, `other` or
no not-saved event at all are worth reporting), verified hits by command
and verify-mode hits by outcome (L2-W5i: `verified`, hit then mismatch by
class — no clean hit: counted apart from a key's hits and out of the hit
rates — or not concluded), always-miss patterns, heals by reason, every
verify.log line verbatim with its verify-details.log block, the hit
latency's p50 and p95 per mode and command, the local-tree check of the
hits with local repositories (L2-W5i, from the hit's `local:` and
`replay:` times: p50, p95, max, and on how many hits the check took longer
than the replay it runs beside — then it is on the attempt's critical
path), the store's size (and what `mismatched/` holds), and the soak exit
check (the thresholds L2-W5i set for switching the default on after a
soak; informational since L2-W7, see "Diagnosing a suspected stale result"
below).

An **always-miss pattern** is at least three consecutive misses of one key
with the same reason and path and no hit between them. L2-W5i (the W5h
review's F2): a save ends the run when the misses name an input you may
have changed — a workspace or host path, or an input without a path (`env`,
`replay`): the save took the change in and the next miss is the next
change, so editing one BUILD file three times (miss, save, three times) is
no pattern — but not when they name a path in the cache or an output tree,
or no input at all (`absent` after every save, `unreadable`, ...): such a
miss coming back after every save is the command's own doing (a tool
writing into a repository tree's directory), the case these patterns
watch for. Each pattern is **SUSPECT** — a path below the cache (as given or
canonical), in an output tree (a `bazel-*` entry of the workspace: Bazel's
convenience links, `bazel-rs-out`; any path through `bazel-out`,
`bazel-bin`, `bazel-testlogs`, `bazel-genfiles` or genuine Bazel's output
user root `_bazel_<user>`), or no path — or **likely your edits** (a
workspace or host path with no save between: a BUILD file edited while the
command kept failing). The report prints each with its place, the saves
between, its first and last time and the last miss's reason.

A miss's class is `absent` (no snapshot for the key), `unreadable`, `env`,
the failing check's operation (`read`, `readdir`, `stat`, `lstat`, `canon`,
`readlink` or `integrity`, with the path it names), `tree` (a racy tree
that no longer matches its manifest), `replay`, `local-tree` (a local
repository's published tree differs from its manifest; the path of its
first differing entry), `status-stderr`, `capture`, `panic` or `other`;
`detail` holds the reason EXPLAIN prints (its first 240 bytes; without
EXPLAIN a replay cancelled by the first failure is not named).
A not-saved run's class is the first taint's name (`repository-rule-executed`,
`network`, `extension-evaluated`, `lockfile-write-pending`, `errors`, ...),
`failed` (the command failed before its plan was complete: an analysis
error; a build that analyzed completely and failed only in execution is
saved, SURVEY3 S2), `capture`, `too-large`, `incomplete` or
`other`. A heal's entry is the first differing entry's class
(crate::repository_store::TreeMismatch: `extra`, `missing`, `kind`,
`mode`, `content`, `link`, `manifest`, `unreadable`, `other`). Each line
(and each verify-details.log block) is one `write` (O_APPEND); every log
rotates at 1 MiB to `<name>.1`, keeping one previous generation (best
effort: two commands rotating at once may drop one).

A full analysis that ends before planning completed (an error after the
check point that the hit skipped) is a mismatch too (main reports and logs
it; the full analysis's own error is the command's, or exit 70 when
strict).
Observations or local repositories the snapshot holds but the full
analysis did not make are reported as notes under EXPLAIN (a hit checks
them needlessly; no failure). `BAZEL_RS_SNAPSHOT_EXPLAIN=1` adds a
`verified <key>: ...` line with the full analysis's and the comparison's
time; `BAZEL_RS_TIMING=1` a `PERF-SNAPSHOT verify analysis_ms=...
compare_ms=...` line.

The documented trade-offs of the per-tree validation show as mismatches
in verify mode, as they should: an in-place edit of a tree file's bytes or
mode (the full analysis re-executes the repository rule to repair the tree:
`taint repository-rule-executed`; by default the full analysis's plan then
executes, `verify_mismatches_execute_the_full_analysis_by_default`). A file
deleted from a tree is a miss since L2-W5f.

## Diagnosing a suspected stale result (L2-W5h, L2-W5i, L2-W7; formerly "Soak")

The snapshot is on by default (L2-W7). L2-W5i wrote this section as the
guide of a user soak in verify mode with exit thresholds for switching the
default on; the user decided against a soak period (the snapshot is new:
problems are fixed as they appear), so nothing below gates anything. When
a command's result looks stale — a hit seems to have built, tested or run
something a full analysis would not have — or an unchanged re-run keeps
missing, per workspace (each worktree sharing a cache has its own store
and logs):

1. **Re-run the command with `BAZEL_RS_SNAPSHOT=verify`** (per command, or
   `export BAZEL_RS_SNAPSHOT=verify` for a session; optionally
   `BAZEL_RS_SNAPSHOT_EXPLAIN=1`, which adds `bazel-rs-snapshot: …` lines on
   stderr: why a lookup missed, `verified …`). A hit then also runs the full
   analysis in its shadow and compares the two before anything executes
   ("Verify mode" above). Do **not** set `BAZEL_RS_SNAPSHOT_VERIFY_STRICT`
   for this: by default a mismatch is logged and the full analysis's plan
   executes, so the command's output and exit code are those of a run
   without the snapshot. A verified hit costs a full analysis (measured on
   ~/code: oauth2token build 8.4 s vs 7.1 s without the snapshot, B2
   `--nobuild` 13.1 vs 12.3 s — measured while recording still turned the
   phase-1 prefetch off; the shadow analysis records, with the prefetch
   since W6R); a miss saves like `on`. Unset the variable again
   afterwards: the default gives hits of a few tenths of a second.
2. **What it leaves behind**, in `<state>/snapshots/` (the workspace's
   state directory `<cache>/worktrees/<name>-<hash>/`; `<cache>` is
   `--cache-dir`, default `<workspace>/bazel-rs-out` or, in a linked git
   worktree, the main checkout's — e.g.
   `~/code/bazel-rs-out/worktrees/code-<hash>/snapshots/`;
   `scripts/snapshot_soak_report.py --workspace DIR CACHE` finds it): a mismatch prints a
   `bazel-rs-snapshot: verify … MISMATCH` line on stderr (it names the first
   difference, where the snapshot went and where the details were logged),
   appends one line to `verify.log` and that line with every difference to
   `verify-details.log`, and sets the snapshot aside in `mismatched/` (the 3
   newest are kept: copy one out if more mismatches follow). `events.log`
   holds every snapshot event of every command (each lookup's hit or miss
   with its reason and path, saves, unsaved runs, verified hits, mismatches,
   heals). Each log keeps at most 1 MiB plus one rotated `<name>.1`; the two
   generations of `events.log` hold about 7,500 events (≈ 280 bytes each; a
   command logs one to three, plus evictions).
3. **Summarize** (Python ≥ 3.9; it only reads the cache):
   `python3 <bazel-rs checkout>/scripts/snapshot_soak_report.py <cache>` —
   the hit rate on unchanged re-runs per key, misses and unsaved runs by
   reason, always-miss patterns (SUSPECT or likely your edits), heals, every
   verify.log line with its verify-details.log block, hit latency, the
   store's size. `--archive <dir>` first appends the cache's new log lines to
   that directory (one file per log, never rotated) and reports over the
   whole archive, so a series of commands longer than the logs' window is
   counted completely; `--workspace <dir>` names the workspace whose store
   to read — needed for a linked git worktree, whose store is in its main
   checkout's cache, and for any cache that is not `<workspace>/bazel-rs-out`
   (its `bazel-*` entries are output trees for the SUSPECT classification);
   `--json` prints the report as JSON. One report per workspace: another
   worktree or `--cache-dir` has its own logs. The
   report ends with a "soak exit check": the thresholds L2-W5i proposed for
   the default flip (verified hits, days, hit rate ≥ 90 % on unchanged
   re-runs, hit p95 ≤ 1 s, store ≤ 4 GiB (1 GiB before P3), no mismatch, heal or SUSPECT
   pattern). They gate nothing now; read their values as a summary of the
   cache's health.
4. **What is a problem** — please report it with the MISMATCH line, the
   verify-details.log block, the set-aside snapshot from `mismatched/` (or
   the logs, rotated `.1` files included, or the `--archive` directory) and
   what you did just before (an edit, a branch switch, a fetch, something
   under `<cache>/repositories`):
   * any verify mismatch (`kind=mismatch` event, verify.log line) — the
     snapshot planned something else than a full analysis — except
     `first=taint taint=repository-rule-executed` right after you edited
     files under `<cache>/repositories` yourself (the per-tree trade-off
     above); and any `cannot-verify`;
   * a **SUSPECT** always-miss pattern in the report (a command that keeps
     missing on a path in the cache or an output tree, or on no input; the
     reason and path say why, e.g. a tool writing into a repository tree),
     and `kind=miss reason=local-tree` repeating on one path;
   * misses of a command you re-ran unchanged that the report counts
     `unexplained` (`absent` right after a save with no eviction, heal or
     mismatch, `unreadable`, `capture`, `panic`, `other`);
   * a key the report marks "please report" among the keys never saved
     (`capture`, `too-large`, `incomplete`, `other`, no not-saved event);
   * any `kind=healed` you did not cause by touching `<cache>/repositories`;
   * a command whose output or exit code differs from the same command with
     `BAZEL_RS_SNAPSHOT=off`.

   **Not** problems: misses naming what you just changed (`read`,
   `readdir`, `stat`, `env`, …; the report's "likely your edits" patterns),
   `absent` after an `evicted` (the store keeps 64 snapshots within its
   byte budget, see "The file"),
   `not-saved` for `lockfile-write-pending` (the run after a lockfile
   change), `repository-rule-executed` (after a fetch that printed or
   whose re-probe failed), `network` or
   another taint, `failed` (analysis failures are never saved; execution
   failures are, see "Failed builds"), keys never
   saved for those reasons, and `heal-kept` (a failed hit whose trees all
   verified: the failure was the build's own).
5. **On a mismatch** nothing is needed for the command itself: its output
   and exit code are those of the full analysis, and the next run analyzes
   and saves anew.
6. **Escape hatch**: `BAZEL_RS_SNAPSHOT=off` — exactly the behaviour
   without the snapshot (nothing snapshot-related at all); deleting
   `<state>/snapshots/` drops every snapshot and log; one run with the
   snapshot off (or in verify mode) repairs a tampered repository tree.

## Syscall audit of the hit path (L2-W6, L2-W5g)

`scripts/snapshot_fs_audit.py --hit` (PLAN-L2 §1b layer 2 for the hit
path) runs each command with `BAZEL_RS_SNAPSHOT=on` until a run saved,
then once more under `strace -f`; that run must be a hit, and with
`BAZEL_RS_SNAPSHOT_DUMP=<file>` the hit writes the INPUTS it validates and
replays (the record mode's dump format). Audited: from the check point
(`/.bazel-rs-snapshot-marker/hit-begin`, before the key) to the hit's
execution (`.../hit-end`, before the window bytes print; after it the
actions execute, which is execution). Every path touched there outside
the cache directory, `/proc` and the other process paths must be covered
by the hit's INPUTS — an observation (a READ for a file opened for
reading), a listed directory, a CANON record's resolution chain, a path
inside a verified tree (not below its links) or a pinned root (the
replay's definition loads) — except inside the executions of the replayed
impure local rules and in the processes started there (a replayed
`execute`, the workspace status). Clean (L2-W6): the default fixture
(`build --nobuild //...`, `build //...`: 173 touches each), the snapshot
fixture with a replayed local rule (118 touches, 1 replay), and ~/code
oauth2token/... build (3,767 touches, 45 replayed executions, 1 process)
and B2 `--nobuild` (5,623 touches).

Inside the cache directory (L2-W5g: it used to be ignored wholesale) each
touch must fall into a class that is safe by construction, or be covered
by the INPUTS like any workspace path, or it is reported (`CACHE <path>`):

| class | paths | why it is safe |
|---|---|---|
| `cache-root`, `store-directories` | the cache dir; `repositories` and its areas (`trees`, `direct`, `git`, `builtins`, with their `trees` and `manifests`), `direct/locks`, `direct/slots`, `external`, the legacy `direct/stages` | created, stat'ed or readlink'ed on realpath chains; no content is read — L2-W5h: any other call there (an open, a listing) is reported (`CACHE <path> [<call> in <class>]`) |
| `state-directories` | `worktrees/` and a workspace's state directory `worktrees/<name>-<hash>` (docs/WORKTREES.md) | created or stat'ed; no content is read |
| `snapshot-store` | `worktrees/<name>-<hash>/snapshots/` (`snapshots/` in the flat layout) | the hit's own file (header, sections and their checksums verified; its mtime set for LRU), `exe.id` (keyed by the binary's stat), the store directory, the refresh's temporary file, the event log the hit appends to (written, never read) |
| `digest-table` | `digests/` | crate::digest_memo: a record holds a file's stat key with its digest and is used only while the file's current stat matches it |
| `replay-slot` | a replayed local rule's repository directory `repositories/external/<name>` (and the temporary links `.bind-*` that re-bind it), `repositories/direct/locks/slot-<slug>{,.gate}`, its marker `repositories/direct/slots/<slug>` (docs/REPOSITORY_SLOTS.md); the legacy `direct/stages/<slug>` and `locks/stage-<slug>` | created fresh under the writer lock, compared (identity inputs and tree digests) and restored for the recorded tree (its link, or a self-referencing repository's marked directory): nothing in it is trusted; slots are never inputs (the INPUTS name trees only). Until the slots it was `replay-stage` (the private stage `direct/stages/<slug>`, created and removed); the counts below are of that class |
| `verified-tree` | published store trees and manifests the INPUTS cover (REPO roots and manifests, INTEGRITY entries, paths inside a verified tree not below its links) | the per-tree validation's subject (a racy tree is verified against its manifest) |
| `local-tree` | a replayed local repository's published tree (REPLAY `root:` and below) and its manifest (`repositories/direct/manifests/<identity>.json`) | the subject of the hit's local tree check (L2-W5h; `local-root` before: the root's existence only): read and compared with the replayed execution, a difference is a miss |
| `covered-input` | any other cache path the INPUTS cover | an input like a workspace file: the hidden lockfile (`worktrees/<name>-<hash>/MODULE.bazel.lock`; `hidden-lockfiles/<hash>/` in the flat layout), a specification pointer (`repositories/direct/specs/<spec>`, or a workspace's own `<spec>.ws-<hash>`, docs/WORKTREES.md), a READ observation a racy hit re-reads |

The `--hit` report prints the counts per class (`inside the cache: N
touches (...)`). Clean (L2-W5g, nothing unclassified or uncovered): the
default fixture (11–12 cache touches: `snapshot-store` 6, `cache-root` 2,
`digest-table` 1–2, `store-directories` 1, the hidden lockfile as a
`covered-input`), the snapshot fixture with a replayed local rule and a
store tree (`build //:all_inputs`: 161 — `replay-stage` 61,
`verified-tree` 34, `store-directories` 34, `cache-root` 15, `local-root`
5, ...) and ~/code oauth2token/... build (3,762 touches outside the cache,
45 replayed executions; 17,940 inside: `verified-tree` 12,169,
`replay-stage` 2,265, `store-directories` 2,236, `cache-root` 921,
`local-root` 262, `covered-input` 79, `snapshot-store` 6, `digest-table`
2). The first ~/code run found three store directories on realpath chains
(`repositories/trees`, `repositories/builtins`, `.../builtins/trees`) the
class list had missed: added to `store-directories`. L2-W5h (the local
tree check, the event log): clean again — the default fixture 15–16 cache
touches (`snapshot-store` 10 with the event log's append), the fixture
with a local rule 192 (`local-tree` 45, `replay-stage` 61, `verified-tree`
21, ...; 96 outside), ~/code oauth2token/... build 18,949 (`local-tree`
1,653, `verified-tree` 11,783, `replay-stage` 2,265, `store-directories`
2,236, `cache-root` 921, `covered-input` 79, `snapshot-store` 10,
`digest-table` 2; 3,764 outside, 45 replayed executions, 1 process); and
with the metadata-only assertion on `cache-root` and `store-directories`
(the last L2-W5h commit): the fixtures alike, ~/code 18,943 (`cache-root`
920 and `store-directories` 2,235 touches, every one a stat, readlink or
mkdir).

## What is saved, and when

(A `build` miss whose changed inputs lie inside main-repository packages is
first attempted as an incremental analysis: docs/INCREMENTAL_ANALYSIS.md
§4. It saves like a full analysis, with INPUTS merged from the partial
analysis and the missed snapshot, the missed snapshot's window and the
spliced plan; whatever it cannot handle runs the full analysis described
here.)

On a miss (`snapshot::save`), the check point opens the recording window
(crate::observed_fs), installs the replay capture and redirects file
descriptor 2 into a **tee capture** (`snapshot::capture`: `dup2` into a
pipe whose reader thread keeps every byte and forwards it to the original
stderr whole lines at a time — L2-W5h: a partial line at its newline, the
end of the pipe or, L2-W5i, once it holds 64 KiB). When planning returns,
the capture stops: stderr is restored first, then the reader drains the
pipe (bounded); a process that still holds the pipe makes the capture
incomplete — the stop then forwards the partial line the reader holds
back at once, and the detached reader forwards what still arrives as it
arrives (L2-W5i; before, a partial line waited for its newline or the end
of the pipe, and was lost when the process ended first). A panic during the
window restores stderr before its message prints; the memory watchdog
does the same before it exits.

The run is saved only when nothing taints it (crate::observed_fs::Taint:
network, an executed non-local repository rule — unless re-probed, see
below —, a printing local or non-local repository rule — v1 of the
printing protocol —, an evaluated extension, a
(re)published tree, a symlink into a live repository root, build-info
callbacks or a `map_each` of a planned action without a portable
description — see "Args map_each functions" —, Unstable, and the new
`workspace-status-stderr`: a status command that wrote to stderr would
print twice on a hit), no workspace lockfile write is pending that cannot
be recorded as written (see "The workspace lockfile as written" below; a
pending hidden lockfile write does not keep a run from saving: see "The
hidden lockfile" below), the
request has no analysis error (a `--keep_going` plan's skipped failures
excepted, but for a host budget's: "Failed builds" above), the target pattern phase reported no
test-suite expansion error (integration-21: such a `build`, `test` or `run`
fails after its build with `command succeeded, but there were ... errors`,
which a hit — it skips the phase and replays what the phase printed —
could not reproduce; the phase taints the run with `errors`), the capture
is complete and below 16 MiB, and the snapshot stays below 512 MiB.

**The hidden lockfile** (affected-cold-speed) is not recorded by its bytes:
reading it is not observed, and every save path (the snapshot's save, the
record report, a cquery graph's save, a verify shadow;
crate::registry_session::RegistrySession::note_hidden_lockfile) records a
`LOCKFILE_ENTRIES` observation of its path instead
(crate::observed_fs::Op::LockfileEntries): the module extensions the
command resolved or whose entry or facts it consulted (in every lockfile
mode) and the digest of their `moduleExtensions`, `facts` and
`factsVersions` members exactly as parsed — in the hidden lockfile as it
stands once the command wrote it (its serialized form parsed again,
exactly what a later reader parses; always parsed on validation), else as
the command read it (with that read's stat key). A hit parses the file
(absent or unreadable: empty) and compares that digest. A hidden lockfile
read from a seed (docs/WORKTREES.md) and not written is recorded as the
seed's READ with its own path absent (STAT); a publication proof's private
session reads it observed, as before. So the run that writes the hidden lockfile is
saved (a later run reads the entries it wrote and resolves the same
extensions alike), another command's entries for other extensions (~/code's
CI: the `query` between `affected` and `build` evaluates the extensions of
every `select()` branch) keep the snapshot valid, and a change of a used
entry misses. Before, any write tainted the run `lockfile-write-pending`
and any change of the file missed.

**The workspace lockfile as written** (corpus-perf, P1 of docs/OSS_CORPUS.md:
the cold run of every project without a committed lockfile used to be
`lockfile-write-pending`, so the first repeat analysed again — abseil-cpp
3.2–3.6 s instead of 0.2–0.3 s). When the command writes MODULE.bazel.lock
at its end (crate::registry_session::RegistrySession::finish) to the very
path it read it from, every save path
(`RegistrySession::note_written_lockfile`, in the snapshot's save and the
record report) replaces what the window recorded for that path — the READ
of the old bytes, or of their absence — by a READ of the bytes the command
writes (`lockfile.serialize()` of `updated_lockfile()`, the bytes `finish`
writes), with no trusted stat key: a validation always reads and hashes the
file (crate::observed_fs::note_written_lockfile). Why the next run's
analysis is this run's: the write adds only this run's own results — the
registry files' hashes it fetched, the selected yanked versions, its
module extensions' entries and facts — and an evaluated extension whose
entry the next run would not reuse as written keeps its provisional
`extension-evaluated` taint (`confirm_settled_extensions` checks the
workspace lockfile as written first). A failed write, or other bytes there,
make the READ a miss. Not recorded so (still `lockfile-write-pending`): a
`--native-lockfile=<path>` read from the workspace lockfile because the
path does not exist yet, and `readonly` (it never writes). With it the
registry downloads of such a run settle too:

* a registry file fetched with no checksum in the lockfile it read (or
  found absent): its transfer's `network` taints become *provisional*
  under the key `registry file <url> sha256:<hash>` (`absent`)
  (crate::observed_fs::HeldTaint::provisional; unconfirmed, every view of
  the taints lists them as `network … (unconfirmed)`), and
  `note_written_lockfile` confirms each whose URL and hash (or absence) the
  written lockfile records — the next run reads it from the
  content-addressed cache this run filled (or knows it absent) and never
  transfers it. Only where that holds: the bytes are in the native or the
  shared (`--repository_cache`) content-addressed cache after this run's
  put (`cas_put` reports it; a session without a cache settles nothing),
  not a local registry or `off` (hashes ignored), not a `file:` URL (not
  recorded), not an absence under `refresh` (asked again);
* a `metadata.json` read for the yanked status of selected versions: its
  taints become provisional under `registry metadata <url>`, confirmed when
  the written lockfile, for every selected version it was read for, lists
  it as yanked or names its `source.json` hash — what `yanked_lookup` takes
  instead of reading it (not under `refresh`, which always reads it).

`BAZEL_RS_SNAPSHOT=verify` (strict) verified the abseil-cpp hit after such a
cold run; tests/snapshot.rs (fixtures 9 and 17, the `test` and extension
fixtures, `a_cold_cache_with_locked_registry_hashes_saves`; each also under
verify mode; fixtures 9 and 17 also check that a real analysis after the
cold run — the snapshot-off side, and a forced miss on the snapshot side —
leaves the very lockfile bytes the cold run wrote) and
`registry_session::tests::unlocked_registry_downloads_settle_only_with_a_cache`.

**An executed non-local repository rule is re-probed** (snapshot-real-hits):
once its publication is complete (tree, manifest, specification pointer),
crate::repository_store runs the warm probe again — exactly the probe the
next invocation's full analysis runs: the pointer read (its outcome before
the publication is forgotten, crate::observed_fs::supersede: this process
replaced the file), the manifest's recorded inputs revalidated through the
recording facade, the verified tree claimed (REPO). When that probe reuses
the tree just published, the execution stands as that reuse and does not
taint: a snapshot saved from the run validates the same pointer, inputs
and tree, so a later hit is valid exactly when the next full analysis
would reuse the publication. What the execution itself read only shaped
the tree and its recorded inputs, both validated through the probe; what
it printed taints (`repository-rule-executed`, "printed N bytes": the next
invocation would reuse the publication and print nothing). What it
downloaded is such a read too (affected-cold-speed): the execution's
`network` taints (its `ctx.download`s, also the non-blocking ones, whose
worker threads carry them) go to a crate::observed_fs::NetworkSink that the
re-probe settles with the execution; any other outcome records them (also
while one of its downloads still transfers). Registry, module extension
and Git downloads taint as before. A failed probe,
a verify shadow (crate::observed_fs::mark_shadow_window: an execution is a
difference from the hit, which executed none), or a run already tainted
otherwise keeps the taint. On ~/code this is the run after every
MODULE.bazel.lock change: `aspect_tools_telemetry_report` reads
MODULE.bazel.lock (a watched workspace file, exactly as in Bazel 9.3), so
the run after a lockfile write re-executes it — it now saves, and the next
run hits (before: one more full analysis, then the save).

**A cold run is saved as the warm run would be** (affected-reuse-cold).
Every piece of work a cold or lukewarm cache does that a warm run does not —
evaluating a module extension, fetching registry files, materializing a
registry module's source archive, a Git override or `@bazel_tools` —
taints only until its result is published, then the very check the next
run uses to reuse it runs in this run and is recorded instead:

* *An evaluated module extension* (crate::repository's `EvaluatedTaint`):
  once its result is recorded (`record_extension_lock`), and when the lockfile
  mode writes the hidden lockfile (`update`, `refresh`; never `error`, `off`,
  `--native-lockfile=readonly`) and the window may be saved (not a verify
  shadow), the next run's reuse check runs: the entry as the next run parses
  it (serialized, parsed again) has this run's digests, its recorded inputs
  are up to date (revalidated through the recording facade, so they are
  recorded exactly as a reuse records them), and binding it gives exactly the
  repositories (definitions, bound attributes, names, order) and metadata
  (without its facts) the evaluation bound. Its taint then becomes
  *provisional* (crate::observed_fs::provisional_taint: every view of the
  taints still lists it, `extension-evaluated … (unconfirmed)`), and every save
  path's `note_hidden_lockfile` confirms it only when the lockfiles as the
  command leaves them hold that entry where the next run reads it (the
  workspace lockfile's first, then the hidden one's, for these factors) and
  their facts let it be reused (SingleExtensionEvalFunction's facts check):
  fail-closed, a path that never confirms keeps it. The evaluation's
  downloads (crate::observed_fs::NetworkSink) settle with it, unless one
  still transfers. Why a re-probe failed is the taint's detail (`(not
  re-probed: …)`). A run whose evaluation printed (rules_python's `pip`:
  `The PyPI hub name 'pypi' is reserved`) is confirmed too but tainted
  `extension-output`: the next run prints nothing, so only a snapshot that
  serves derived hits alone — `bazel-rs affected`'s scoped planning, never
  looked up by its key; derived hits never replay the window — ignores it
  (crate::snapshot::save::Save::set_derive_only).
* *A registry file* fetched over the network whose bytes match the checksum
  MODULE.bazel.lock names: the next run reads those bytes from the
  content-addressed cache (unrecorded, checked against the hash) and records
  the same URL and hash, so the download settles (also the module-root
  warm-up's). An unknown checksum is settled by the lockfile this run
  writes ("The workspace lockfile as written" above). Registry transfers use their own sink
  (crate::observed_fs::with_registry_sink), never a repository rule's.
* *A published registry source tree, Git tree or `@bazel_tools`*: the warm
  check runs again after the publication and records its REPO + INTEGRITY
  entries; `repository-materialized` and the archive's or fetch's `network`
  settle (crate::observed_fs::HeldTaint).
* *A specification pointer's absence* observed before its publication —
  by this process, or by another one (the concurrent base planning of
  `bazel-rs affected`) whose publication this process then read under the
  writer lock — is superseded by that read in whatever order the events reach
  the recorder (a probe's captured set replayed after the publication's
  supersede); before, such an absence stayed recorded and the snapshot could
  never validate.

On ~/code a cold head planning now records what a warm one records (5,369
pointer reads, 5,409 trees, no taint but `extension-output`), and a
lukewarm one is saved; the build after `affected` derives from it
(docs/AFFECTED_TARGETS.md §8.10). On a cold cache too, since published
trees are sealed (docs/REPOSITORY_SLOTS.md, "Sealed trees"): the `query`
in between no longer writes `pip/__pycache__` into the `pypi__pip` tree
the planning verified, and the cold build derives (137 s → 52 s).

*Refresh keeps DERIVE.* A hit that settled racy keys rewrites its snapshot
with the refreshed INPUTS (step 6); the rewrite dropped the DERIVE section,
so the next derived lookup dropped the family marker — the `test` after a
`build` that derived from `affected`'s head analyzed in full (~86 s on
~/code). The rewrite copies DERIVE now (`tests/snapshot_derive.rs`
`a_refreshed_snapshot_keeps_serving_derived_hits`).

The plan is encoded on the main
thread before execution (its chunks on up to 16 threads); the recording is
taken, selected by the policy and encoded, and the INDEX and DERIVE
sections encoded, on threads of their own started before it
(snapshot-miss-speed: on ~/code they ran after the plan's encoding on the
writer, and a `--nobuild` miss waited ~2.5 s for them at its exit); the
writer thread joins them and writes a temporary file while the actions
run. Only when the command (for `test` and `run`: its build part)
succeeded is the file renamed into place. Failures are never saved.

**A miss runs with the phase-1 prefetch** (W6R): the recording window is
open while it plans (`on` saving, `verify`'s shadow analysis), and W6's
prefetch workers run beside it. What a worker observes reaches the
recording only where the sequential engine would have observed it — with
its load unit's commit, at a hit of a memo it filled, when a root it
probed begins to count (docs/ANALYSIS_SNAPSHOT_RECORDING.md, "Recording
with phase-1 prefetch") — so a miss saves the recording the threads-1 run
makes, at any `--loading_phase_threads` (which is not in G: a snapshot
saved at threads 8 hits, and verifies strictly, at threads 1 and 32).
Integration-21 had turned prefetch off while recording, so a miss paid
phase 1's sequential loading; and the definition `.bzl` cache (W6) stays
on while local repository rules are captured for replay now (a reused
module repeats the root/mapping lookups its first evaluation pinned,
crate::snapshot::replay::lookups). Measured on ~/code (warm, update-mode
recipe, a miss forced by deleting the private cache's `snapshots/`,
interleaved rounds at load 8–15; stage 2 = ca7e18b; "prefetch only" =
the W6R series without the definition cache, 955783a):

| | stage 2 | prefetch only | **W6R** | W6R, `BAZEL_RS_SNAPSHOT_PREFETCH=0` | snapshot off |
|---|---|---|---|---|---|
| oauth2token:all `--nobuild` miss, 5 rounds, median (range) | 6.18 s (5.71–6.41) | 5.02 s (4.66–5.24) | **4.49 s** (4.30–4.87) | 5.40 s | 3.92–3.97 s |
| B2 `--nobuild` miss, 3 rounds | 11.13 s (11.06–11.38) | 8.95 s (8.87–9.14) | **8.44 s** (8.29–8.53) | 10.75 s | 7.98–8.09 s |
| peak RSS of a miss (oauth2token / B2) | 1.34 / 2.07 GB | 1.39 / 2.16 GB | 1.21–1.23 / 1.97–1.98 GB | 1.16 / 1.88 GB | 1.16 / 1.81 GB |

A hit: 0.16 s / 0.17 s. The rest of the gap to a run without the snapshot
is the recording and the tee capture. `BAZEL_RS_SNAPSHOT_PREFETCH=0` keeps
prefetch off while recording (a diagnostics switch, not part of G; it is
not a test hook, snapshots stay on). Hits are unaffected.

**Diagnostics bypass the capture** (`snapshot::diag`; L2-W5h: never
inside a forwarded line, which goes out whole under the same order lock): the PERF marks,
`PERF-STAGE`, `PERF-PLAN`, the memory watchdog's lines and the
`bazel-rs-snapshot:` lines write to the original stderr while a capture
holds file descriptor 2; they are never part of the replayed bytes.

## Args map_each functions (P1)

An action whose Args expand a tree artifact at execution time keeps its
`map_each` callable: Bazel calls it with each file of the tree
(StarlarkCustomCommandLine.applyMapEach), and the tree's files exist only
once its producing action ran — on a hit as on a full analysis. Before P1
such a plan was never saved (`not-saved reason=map-each-deferred`): every
warm `//src/ts/...` build on ~/code (rules_js `js_image_layer`, whose
`map_entry` closure maps the runfiles of an image layer) ran the full
analysis, 36–49 s and 4.7 GB.

**The sound option, chosen**: the snapshot stores a *description* of each
function (`snapshot::mapper::MapperRef`, in the plan's encoding, codec format
3) from which the hit builds the very same function again before anything
executes:

* the canonical label of the `.bzl` module whose evaluation created the
  function (its code map name);
* a top-level function: the module's binding of that name (the binding must
  be the function itself); any other `def` or `lambda` (a closure passed with
  `allow_closure = True`): its code by name and identifier span in that file,
  plus what its `def` statement evaluated when it ran — the parameter
  defaults and the captured variables of the enclosing function — as plain
  data: None, bool, int, string, list, tuple, dict, set, `struct()`, a
  Starlark provider instance, `Label`, `File`, a rule's
  FilesToRunProvider (as execution observes it, below), and other functions
  described the same way (8 levels deep at most; containers 128 deep, at
  most 2^20 values counted as a tree). The vendored
  interpreter takes a frozen function apart and instantiates it again from
  the `DefInfo` the module compiled at that span (docs/STARLARK_VENDOR.md,
  "Portable def and lambda values").

Why it is sound: the module's source files and everything its evaluation
read are inputs the snapshot validates (the analysis loaded the module, and
the save's checks load it again inside the recording window), and a `.bzl`
module's evaluation is a deterministic function of them (no I/O, clock or
configuration). Evaluated again from the same sources it compiles the same
code at the same spans and binds the same globals; the function instantiated
from the description runs that code against them with equal defaults and
captured values — the same function, called by the same expansion code
(crate::command_line) with the tree's files of this execution. Recording the
*results* instead would need the trees' contents at analysis time, which do
not exist yet (a directory expander lists them at execution); it is not an
option. A function that cannot be described (a captured depset, target,
`ctx`, native provider such as `DefaultInfo`, or a container holding one; a
built-in such as `str`; type annotations) keeps the plan unsaved exactly as
before, and EXPLAIN names the first one and why (`map_each of action '...'
is not portable (k of n portable): ...`).

**Structs, provider instances, sets and Labels (P8, codec format 14).**
rules_py's `py_image_layer` closures (`_make_glob_map_each`, the `pkg_map`
lambdas) capture its `PyLayerTierInfo` provider instance — a dict of codec
structs, a `set` of group names, strings —, which kept every rules_py plan
unsaved (`a captured or default value of type 'struct' has no portable
form`). These are now portable:

* what is captured: a `struct()` as its fields in its own order; a Starlark
  provider instance (crate::providers) as its provider key
  (`<.bzl label>%<name>`, the instance's identity for `==`), name and fields
  sorted by name; a `set` as its elements in insertion order; a `Label` as
  its repository, package and name. A provider instance's creation location
  (Info.getCreationLocation) is not kept: only crate::cc_features prints it,
  in toolchain-config errors of an analysis-time API (`ctx`-taking
  `cc_common` calls) that a `map_each` running at execution cannot reach.
  A rule's FilesToRunProvider (rules_py's custom-compressor codecs hold
  one) is kept as what a value at execution can observe of it
  (`runfiles::FilesToRunView`): its `executable`, `runfiles_manifest` and
  `repo_mapping_manifest` Files (attributes, `dir`, debug print; its repr
  and `type()` follow from its kind, always FullFilesToRunProvider). `==`
  compares providers by identity; a rule's provider is the one provider of
  its executable artifact (created by that configured target), so the
  description itself is the identity: a hit allocates one provider per
  description for the whole plan (across sections and splices), and
  planning refuses two providers of one description in a save (`two
  FilesToRunProviders with the same executable ...`), as it refuses a file
  target's (a new provider on each read) and one without an executable
  (they would all share one description). Its runfiles and files to run
  are not kept: only analysis-time APIs read them (`ctx.actions.run(tools
  = ...)`), which a `map_each` at execution cannot reach. Depsets, targets,
  native providers such as `DefaultInfo` and runfiles stay unportable: a
  depset is compared by identity and its contents can be large.
  Across an incremental splice (`snapshot::incremental::splice`) the saved
  and the re-analyzed actions' descriptions come from two saves, so the
  refusal above does not see both; this is not checked, by the following
  argument (P8 review F3). Identity is observable only between values one
  function can reach: each `map_each` function's description, with every
  value and function it captures, is made by one save in one process (a
  splice replaces whole actions, never part of a description), where the
  refusal applies. Two descriptions of one executable in different actions'
  functions resolve to one provider on a hit, but no function holds both
  (a `map_each` receives only a File and the expander, returns strings,
  and module globals are frozen), so no `==` can tell one provider from
  two. Within one analysis a rule's executable artifact belongs to one
  configured target's provider anyway.
* identity and sharing: every function-free container (list, tuple, dict,
  set, struct, provider instance) is a shared value
  (`snapshot::mapper::SharedValue`, an `Arc` with its contents' hash):
  hash-consed across all descriptions one save makes, so a provider
  instance captured by many closures of many actions is one value; written
  once per plan section (`codec::shared_value`: later occurrences are an
  index; indices are given after a value's contents, so nested values are
  numbered as decoding meets them, and depend only on contents, so the
  encoding is deterministic however memory shared them) and decoded to one
  `Arc` per section; and allocated once per decoded value — once per plan
  section, the allocation cache is keyed by the decoded `Arc` — on a frozen
  heap of its own that every function resolved from that section
  references. All of these are immutable in
  Bazel (frozen with the closure) and compared by contents (StructImpl,
  StarlarkInfo, StarlarkList/Tuple, Dict, StarlarkSet equals; Starlark has
  no identity operation), so one shared frozen value is observably the same
  as the distinct equal values the analysis held. A container holding a
  function (functions compare by identity) is never shared, and a
  function met twice in one description (`a = struct(f = g)`, `b =
  struct(f = g)`, or `g` captured by a closure and by a function it
  captures) is refused (`function g is captured twice`): a hit
  instantiates a function once per occurrence, so `a == b` would turn
  False. A module global may occur twice: it resolves to the module's one
  binding (P8 review F2).
* bounds: every container and function on the way down counts towards the
  128 levels, including a value reused from earlier in the description
  (its height is kept with it and checked where it is met again: a list
  reused ~100 levels below each previous use would otherwise nest
  ~13,000 levels within the 2^20-values size cap and overflow the stack of
  whatever walks the description — the save's checks, the encoder, a hit's
  decoding thread; P8 review F1). A container holding a function is
  described again at every occurrence (so the 8-level function bound and
  the captured-twice check see each).
* why a hit is equivalent: the description is checked as for any captured
  value (instantiated in the creating module to the same code and the same
  description; loaded again as a hit loads it to the same description), the
  values are rebuilt by the same constructors the analysis used (starlark's
  `Struct`, crate::providers' instance with the same key and sorted fields,
  `set()` over the same elements in order, the same Label components), so
  their repr, `==`, hashing, field access and iteration order are the
  analysis's; and the values were computed by analysis whose inputs the
  snapshot validates (an edit of the provider's rule attributes or the
  module computing them is a miss), so on a hit they are what a re-analysis
  would compute. Verify mode compares the plan's encoding (descriptions
  included) with the full analysis's.

**Checks before a description is recorded** (`snapshot::mapper::settle`, at
the end of planning, inside the recording window, while the snapshot records):

1. the function's globals are those of the module the invocation evaluated
   for that label (its BUILD-phase `.bzl` cache entry);
2. instantiated against that module, the description gives a function of the
   same code and module with the same description (a round trip of
   everything the instantiation takes);
3. the module loads again — once inside a replay scope over the real
   repository set, which pins the repository roots and mappings its loads
   consult into the snapshot's pinned tables (`snapshot::replay`; their
   context is now recorded even without local repository rules), and once
   against a set pinned to those tables, exactly as a hit loads it — and the
   description resolves there to a function with the same description.

A mapper failing any check keeps no description: the plan's
`map-each-deferred` blocker, unchanged. **On a hit** the plan thread resolves
the descriptions after decoding (`resolve_request`, beside the validation:
when the validation fails the resolved functions are discarded with the
plan); the module's `print()` lines are dropped (the recorded window already
holds what the analysis printed). Verify mode compares the plan's bytes,
descriptions included, with the full analysis's; the round-trip switch
(`BAZEL_RS_SNAPSHOT_ROUNDTRIP=1`) hands the planned functions to the decoded
request. With the snapshot off nothing is described (the request stays
unencodable, as before). `BAZEL_RS_TIMING=1` prints `PERF-SNAPSHOT map_each
settle mappers=… portable=… modules=… ms=…` on a miss and `map_each_ms=` in
the hit's line.

Measured on ~/code (`build //src/ts/...`, 24,610 actions, 7 `js_image_layer`
write actions with the `map_entry` closure; release binary, private cache,
update-mode recipe; the machine shared): the miss's checks take 17 ms
(7 mappers, 1 module); the hit resolves the 7 functions in ~10 ms and the
whole hit attempt takes 0.31–0.33 s; the warm build goes from 37–49 s and
4.73 GB (full analysis, not saved) to **7.5–8.7 s and 1.30–1.34 GB** — the
rest is the execution tail's 24,608 action-cache checks.

Tests: `tests/snapshot.rs::map_each_plans_save_and_hit` (and its verify-mode
twin): a top-level function, closures and lambdas capturing strings, ints,
lists, tuples, dicts, a `File` and another closure, a parameter default, in
a spawn's arguments and an `actions.write`: saved, hit, a source edit that
changes the tree's files is a hit whose expansion maps the new files, an
edit of a module the functions read misses; a captured depset keeps the plan
unsaved; `map_each_closures_capturing_structs_save_and_hit` (and its
verify twin): closures of two targets capturing one provider instance (a
dict of one struct twice, a set, Labels, a list of Files, nested structs)
and a struct around it save, hit, map new tree files on a hit, miss on an
edit of the module computing the captured struct and of the provider
rule's attribute; a struct holding a depset stays unsaved, and so do a
captured list reused ~100 levels below each previous use and a function
captured twice (refused cleanly, the build succeeds; P8 review F1, F2). The mutation
fuzz builds the same rule (`//mapped:m`, command 11)
under four more mutations (the tree's files, a global of the functions, the
functions moved in their file, a captured value). Unit tests
(`snapshot::mapper::tests`) resolve descriptions in another evaluation of the
same source and refuse unportable captures, functions of another evaluation
and moved code, describe and resolve structs, provider instances, sets
and Labels with the shared values allocated once
(`structs_provider_instances_sets_and_labels_are_portable_and_shared`),
check reused values' heights and refuse functions captured twice
(`reused_values_count_their_height_where_they_are_met_again`,
`a_function_captured_twice_is_refused_unless_global`);
`codec::tests::shared_captured_values_are_written_once_per_section`;
tests/planned_request.rs round-trips the encoded request.

## The file

`<state>/snapshots/v1/<hex(G)[..32]>.snap`, binary (postcard and
fixed-width fields; no JSON):

| Offset | Content |
|---|---|
| 0 | header, 352 bytes, little-endian: magic `BZRSSNP1`, format (u32), flags (u32), binary identity (32), G (32), created (i64 ns), section count (u32), reserved (u32), six section slots of kind (u32), reserved (u32), offset (u64), length (u64), blake3-128 of the section; blake3-128 of the header |
| INPUTS | window start; paths sorted and front-coded (u16 shared prefix, suffix bytes); observations by path index; environment digests (of the repository environment's values); repository trees with the integrity entries the policy validates (per tree: root, manifest, directories); replay records (definition, bound attributes, names, identity digests, recorded output); the pinned tables; whether planning computed the workspace status (format 2, L2-W5f) |
| EVENTS | the window's stderr bytes |
| PLAN | the planned request (docs/PLANNED_REQUEST.md), stored compressed (P3, format 3): magic `BZRSPZ01`, the frame count, per frame its plan and stored sizes, then independent deflate frames of 4 MiB of plan (fastest level), compressed on the writer thread and inflated on up to 8 threads by the hit's plan thread before the decode; the same plan always gives the same bytes |
| STATS | counts, sizes and times (diagnostics; a hit does not read it) |
| INDEX | `build` only: the dependency index of incremental analysis (docs/INCREMENTAL_ANALYSIS.md §4: configured targets, edges, lookups, shared and printing targets, aspect applications, repository inputs, package fingerprints), postcard compressed like the plan; a hit does not read it, a miss reads it to attempt an incremental analysis, a refresh copies it |

Rules: a different format or binary identity reads as absent; a damaged
header or section (a torn write: no fsync) is a miss; writers use a
temporary file in the same directory and a rename, so several writers of
one key all write valid files and the last rename wins; readers never lock.
Garbage collection after each save keeps at most 64 snapshots and the
store's byte budget per store (per workspace: every worktree sharing a cache
has its own budget), least recently used first — a hit sets its file's
modification time, so the order is that of the last hit or save — and
removes temporary files older than an hour. The **byte budget** (P3,
crate::snapshot::store::budget) is 10 % of what the store's file system has
available plus the store's own bytes, at least 512 MiB (one snapshot of the
largest size written) and at most 4 GiB; until P3 it was 1 GiB and 16
snapshots whatever the disk, and on ~/code three large trees (rust 331 MB,
bworker 344 MB, ts 233 MB) evicted everything else — every first warm run of
the survey missed on an eviction (`kind=evicted reason=bytes`). P3 also
compresses the PLAN section (the table above), which shrinks the large
snapshots about tenfold; the snapshots a verify mismatch set aside in `snapshots/mismatched/`
are neither counted nor collected (their own bound: the 3 newest, L2-W5i).
The cquery and aquery history slots (`-cq0`/`-cq1`, `-aq0`/`-aq1`,
docs/CQUERY.md, docs/AQUERY.md "Snapshot") are `.snap` files of the same
store: one LRU and one budget for all of them, so a large aquery entry
(~/code `kind("cc_.*", //src/...)`: 83 MB) competes with the build
snapshots; an aquery entry larger than the store's current budget is not
saved. `exe.id` is a fixed 104-byte record (magic `BZRSEXID`, the stat key,
the identity, a checksum).

**P3 measured on ~/code** (release binary, private cache, update-mode recipe,
the machine shared). The compressed PLAN instead of an interned path table in
the codec: the repetition is not only input paths but arguments, ids and
groups, and deflate frames take all of it without touching the in-memory
types or the codec's determinism gate (the encoding itself is unchanged):

| tree | plan | snapshot file before → after | compress (writer) | hit's PLAN read + inflate + decode |
|---|---|---|---|---|
| `build //src/ts/...` (24,610 actions) | 230.0 MB | 232.7 MB → 21.9 MB | 54 ms | 275–282 ms → 148–165 ms |
| `build //src/rust/...` (2,003 actions) | 352.6 MB | ~355 MB → 28.4 MB | — | — |
| `build //src/beyondwork.ai/bworker/...` minus docsfilter_test (9,855 actions) | 353.5 MB | ~357 MB → 31.0 MB | — | — |

With the three saved, `ts`, `rust` and `bworker` builds alternated keep
hitting (rounds of all three, each a hit after the first round's one miss on
the hidden lockfile the cold builds had changed): ts 7.7–10.9 s / 1.30–1.36 GB
(attempt 0.19–0.21 s; the rest is the execution tail's 24,608 action-cache
checks), rust 1.55–2.19 s / 0.86 GB, bworker 3.4–9.2 s / 0.92–1.0 GB; the
store held 4 snapshots, 314 MB, no eviction.

## Measured on ~/code (L2-W5, warm, update-mode recipe, release binary)

`build //src/beyondwork.ai/tools/oauth2token/...` (691 planned actions, all
cache hits), without the action dump:

| | full analysis (base 95bda96) | snapshot hit |
|---|---|---|
| wall | 7.4 s | 0.31–0.33 s |
| peak RSS | 1.34 GB | 68–71 MB |

Hit breakdown: G 0.06 ms; INPUTS 1.0 ms; validation 3.0 ms (1,009 checks,
one thread); replay of the 45 local repository rules 123–140 ms (the
critical path: `local_jdk`'s definition load and `java`); plan decode
21–25 ms (10.76 MB, in parallel); status 0.1 ms; execution tail 0.18 s.
B2 `build --nobuild` (3,615 actions): 0.12–0.21 s and 153–157 MB against
11.9 s and 2.0 GB; validation 7–18 ms (3,035 checks), replay 103–128 ms,
decode 47–56 ms (44.7 MB).

The save costs a miss 20 ms (oauth2token) to 50 ms (B2) on the main thread
(the checks and the plan encoding) plus the writer thread's 45–80 ms
(the recording's selection and encoding) and the file write, which
overlap execution. A/B against the base binary (exit code, stdout, stderr
without diagnostics, `BAZEL_RS_DUMP_ACTIONS`): byte-identical for
oauth2token:all `--nobuild`, oauth2token/... build and B2 `--nobuild`, the
compared run being the hit.

**With the default on (L2-W7**, integration-21 stage 2 + L2-W7, release
binary, private caches and lockfile, update-mode recipe, load 17–36 on the
shared machine; wall and peak RSS by `wait4`, rounds interleaved):

| | installed i20 (no snapshot) | snapshot off | miss (records, saves) | hit | snapshot file |
|---|---|---|---|---|---|
| oauth2token:all `--nobuild` | 6.6–9.0 s, 1.31 GB | 4.4–5.4 s, 1.16 GB | 7.5–7.8 s, 1.34 GB | 0.23–0.29 s, 66 MB | 10.7 MiB |
| oauth2token/... build (689 cache hits) | 7.0–7.5 s, 1.31 GB | 4.3–5.7 s, 1.16 GB | 7.1–7.2 s, 1.32 GB | 0.31–0.34 s, 73–76 MB | 10.7 MiB |
| B2 `--nobuild` | 11.2–13.7 s, 1.96 GB | 8.0–9.3 s, 1.81 GB | 11.3–14.0 s, 2.07 GB | 0.15–0.16 s, 155–160 MB | 43.0 MiB |
| tools/... `--nobuild` (`--memory-limit=20000`) | exit 1 (`overlapping output paths`) | 13.4–14.1 s, 2.75 GB | 17.2–17.8 s, 3.11 GB | 0.16–0.19 s, 257–261 MB | 80.7 MiB |

On a fresh cache the first command fetches and executes repository rules
(not saved: `network`, `lockfile-write-pending`), the second saves, the third
hits; the first hit after a save verifies the racy trees (0.37–0.71 s). A
miss costs 2.4–4.6 s and 160–360 MB over the snapshot-off run (the recording,
then without the phase-1 prefetch, and the save; W6R runs a miss with the
prefetch: "What is saved, and when"). A/B against the
installed i20 (exit code, stdout, stderr without diagnostics, the action
dump), every run compared — the first (miss and save) and the later ones
(hits): identical for oauth2token:all `--nobuild` (3 runs), oauth2token/...
build (3), B2 `--nobuild` (3) and `test //src/beyondwork.ai/tools/oauth2token:oauth2token_test` (2).
Two processes running the same command on one cache at once (oauth2token/...
build, B2 `--nobuild`) both missed and saved the same bytes, printed what
the snapshot-off run prints, left one snapshot and no temporary file; the
next run hit and a verify run agreed.

## Tests

`tests/snapshot.rs` (PLAN-L2 §7 fixtures 1–18 and the update-1 W5
fixtures): every step runs with the snapshot on and off on twin copies of
one workspace renamed into one path, byte-identical outside the
diagnostics — no-op hits replaying prints; a source edit hits and re-runs
its action; BUILD and `.bzl` edits miss then hit; glob-matching files miss,
swap files hit; new `.go` files under `//...` hit, new packages miss;
new and removed directories without packages under `//...` hit, a BUILD
file deep in one misses and a glob descending into one runs incremental
analysis;
watched variables miss, inherited `--action_env` values re-key; options
select their own snapshot; racy and mtime-restoring edits miss; lockfile and
MODULE.bazel edits miss, lockfile writes do not save; a file or a
directory deleted from a repository tree misses (per tree through the
tree's directories, L2-W5f; full through the entry); another binary misses; damaged files miss and are replaced;
concurrent saves; `--nobuild`, `test` and `run --script_path` hit; symlink
retargets and `.bazelignore` edits miss; status command changes hit and
re-run the consumer, a status command writing to stderr does not save;
network (a remote registry's cold run, `--lockfile_mode=off`) and printing
local repositories never save; failed analyses never save (but `--keep_going` ones: saved, hit, and miss when the failure is fixed); `local_jdk`-shaped
repositories miss on a changed `JAVA_HOME`, a `swiftc` on `PATH` or a file
added to the host directory a glob reads through their link; cross-repository
store-tree links hit; an edited tree file is hashed by its change time.
Unit tests cover the key, the exe.id record, the format (round trips,
damage), the store (read back, damage, GC, uncommitted writes, a reader
surviving its collection), the hit's validation and refresh, the
environment digests against the repository environment, the per-tree
directories, the cancelled replay, the verify log and the self-healing
rule.

L2-W5f (the W5 review's follow-ups and test gaps): a `--repo_env` name set
and then inherited again follows the client (F1, the reproduced false hit);
a `--nobuild` consumer of `ctx.info_file` runs the status command on a hit
and a noisy one misses and removes the snapshot (F2); a reused non-local
rule misses on its `environ` variable and its watched workspace file; a
reused extension on its environment variable and its file input; a
`print()` in MODULE.bazel replays on a hit; `local_path_override` module
and `file://` registry edits (BUILD, MODULE.bazel, the `local_path` source)
miss; a new BUILD file in a globbed subdirectory misses; REPO.bazel
`ignore_directories` edits miss; a store-tree runfile the test runner
cannot read heals (F4); hit refreshes racing a concurrent save of the same
key, and garbage collection during a hit, keep the store valid; verify
mode's default executes the full analysis's plan on a mismatch and logs it.

L2-W5g: the event log (L2-W5h; `miss.log` before) names each lookup's
outcome (a miss's class and path), each save and each unsaved run with
the mode and wall time (`the_event_log_names_each_outcome`), the verify
log the first taint and differing path; unit tests cover the reason
classes, every event kind, the evictions, the binary-safe lines and the
rotation, the first differing entry of each store's trees (registry, Git,
builtin; direct and local in the healing test), the soak report
(tests/test_snapshot_soak_report.py), and the shadow capture's
forwarding (an overflow, an early end, an incomplete stop: the capture's
reader and stop driven on a private pipe — a deterministic end-to-end case
would need a full analysis that prints differently from its own snapshot).
Verification-based healing (L2-W5g): the reviewer's cases — a tool made
non-executable (`chmod 644`) and a test's runfile edited in place in a
store tree — fail the hit once, remove the snapshot (one line naming the
first differing entry, a `kind=healed` log line), and the next run
repairs the tree and succeeds like the run without the snapshot
(`a_failed_hit_on_a_tampered_store_tree_heals`; under verify a mismatch);
in a local repository's published tree the same cases are a miss of the
lookup since L2-W5h, in both modes (`a_tampered_local_repository_misses`:
the miss names the entry, events.log `reason=local-tree`, no heal); a
unit test drives the healing check on real publications (intact trees
keep the snapshot).

**Mutation fuzz** (`tests/snapshot.rs::mutation_fuzz`, L2-W5f, extended
by L2-W5g, L2-W5h and incremental analysis — an `incr/` package's
attribute, comment, dependency, target, print, deprecation, visibility,
source and `.bzl` edits, docs/INCREMENTAL_ANALYSIS.md §4): random sequences over a catalogue of 51 mutations (sources —
same-size, mtime-restoring, future-stamped and backdated edits —,
glob-matching and swap files, BUILD and `.bzl` edits, new and removed
packages, `.go` files, symlink retargets and swaps of a package directory,
a BUILD file and a `.bzl` file, `.bazelignore`, REPO.bazel, a local rule's
environment, the module extension's `getenv` and watched file,
`--action_env` inherited and set, `--repo_env` re-inherited and pinned,
`--test_env`, `--incompatible_strict_action_env` and `PATH`, `--define`,
`.bazelrc`, semantic MODULE.bazel edits (the generated repository's
attribute) and lockfile edits (the extension repository's recorded
attribute), corrupt and deleted lockfiles, `--lockfile_mode`, store-tree
deletions and additions, the status command's output and stderr, damaged
and deleted snapshots, concurrent runs of one command and of two
different ones with stand-in snapshots that make a save collect (GC and
refresh races), the `local_path_override` module's BUILD, `.bzl` and
MODULE.bazel, failing builds and tests, a 2 s settle, — in non-strict
verify mode only — byte and mode tampering of a store-tree file, which a
hit must log as `first=taint` with `taint=repository-rule-executed`, and
— under `on`, L2-W5h — the generated repository's tool made
non-executable after its consumer was warmed: when the lookup hits,
exactly that step differs (the hit fails, the run without the snapshot
repairs the tree), with exactly one heal naming `tree:mode` and the tool,
and the next run is equal again) and 11 commands (`build` including a
consumer of the generated repository's `glob(["sub/**"])` and one of its
tool, `--nobuild //...`, `test --test_output=all`, `run --script_path`,
the `--action_env`, status, `--repo_env` and override targets, a relative
pattern run from a subpackage, the symlink swaps), the snapshot side in
`on` or (30%) strict `verify` mode: every step byte-identical, built
outputs and MODULE.bazel.lock included — a heal line is a difference
(L2-W5h: before, it was dropped from every step), and no step may log a
`healed` event but the tamper class's. About half the steps run without `BAZEL_RS_SNAPSHOT_EXPLAIN`
— the production path, where the first failing check cancels the rest of
the attempt — and take the outcome from the `PERF-SNAPSHOT` lines. 50
steps in the gate (`BAZEL_RS_SNAPSHOT_FUZZ_STEPS`;
`BAZEL_RS_SNAPSHOT_FUZZ_SEED` replays a sequence; the seed is printed, and
a failure prints the seed and the steps). L2-W5h offline: 16 runs, 3,600
steps (seeds 5202 5404 5505 5606 5707 5808 5909 6010 6111 6212 6313 6414
× 250, and 7101 7202 7303 7404 × 150 restricted to the tamper, failing,
concurrent, damage and settle classes), all identical, 74 failing hits of
the tamper class each healed once, no other heal. Its first batch found a
real defect: under a Tee capture a diagnostics line (a `PERF` mark) could
land between a forwarded `print`'s text and its newline — the print wrote
them into the pipe as two pieces, the reader forwarded them as two chunks,
and diagnostics write to the original stderr directly. Fixed: forwarded
bytes go out whole lines at a time under the diagnostics stream's order
lock (crate::snapshot::diag::ORDER; a partial line waits for its newline
or the end of the pipe), and the reader never writes while holding the
drain lock.

Fixture 19 (L2-W6, module `verify_mode` of tests/snapshot.rs): every
fixture again with `BAZEL_RS_SNAPSHOT=verify` (and
`BAZEL_RS_SNAPSHOT_VERIFY_STRICT=1`) on the snapshot side — every hit must
also print its `verified` line; the per-tree trade-offs above expect their
mismatch (exit 70), the next run re-saves. L2-W6 also adds
fixtures for the W4 review: a failing `--workspace_status_command` on a hit
of `build`, `test` and `run` (the failure layout of the decoded request);
post-planning warnings printed by a hit; plans with analysis errors and
`map_each` plans never saved (P1: saved and hit since, see "Args map_each
functions"); and `test` writing the lockfile, so its next
run saves (genuine Bazel 9.3 writes MODULE.bazel.lock for `test`, `run` and
a failing `query` too; the native commands that end the process
themselves now write it first).

Integration-21 (parity-next's target pattern phase): `test` of explicit,
implicit and nested test suites hits with exactly the tests the full
analysis selected (the summaries compared), `--test_size_filters` and
`--noexpand_test_suites` select their own snapshots, `build` of a suite and
`run` of a suite of one test hit
(`test_suites_hit_with_what_the_full_analysis_selected`); a suite with a
non-test member fails `test`, `build` and `run` and is never saved, and a
suite edited into that state misses, is not saved and hits its earlier
snapshot once reverted (`failing_test_suite_expansions_are_never_saved`);
both also in `verify_mode`.

L2-W7 (on by default): the twins' reference side sets `BAZEL_RS_SNAPSHOT=off`
explicitly; `the_snapshot_is_on_by_default_and_off_turns_everything_off`
(unset, empty and unknown values save and hit like `on`, byte-identical
with `off`; `off`, `0` and `false` leave a fresh cache without
`snapshots/` and say nothing under EXPLAIN); a unit test of the values. Every
other CLI test runs with the default. Those whose subject the snapshot
legitimately changes turn it off for the commands concerned
(`SNAPSHOT_OFF`, tests/support/snapshot_off.rs; the reason at each call
site): no cache directory after a failed analysis — the store is set up at
the check point — (tests/custom_rules.rs, loading.rs, native.rs,
parallel_cli.rs, repositories.rs: 9 tests); no file in the cache under
`--nobuild`, which now saves a snapshot (nobuild.rs: 4); the full analysis's
own output on re-runs, which hits skip — PERF-STAGE rows
(plan_timings.rs: 2) and `BAZEL_RS_SNAPSHOT_PLAN_OUT`
(`encoded_requests_are_identical_across_threads_and_loading_jitter`); and
the warm probe repairing a tree file edited in place, which a hit does not
look into (`edited_repository_tree_files_are_caught_by_the_next_command`, the
per-tree trade-off above: on a hit the build failed once with
`conflicting duplicate input destination` — the edited `genrule-setup.sh`
against the genrule's embedded copy — and healed). The whole suite under
`BAZEL_RS_SNAPSHOT=verify BAZEL_RS_SNAPSHOT_VERIFY_STRICT=1` passes: 119
verified hits outside tests/snapshot.rs, no mismatch.

W6R (phase-1 prefetch while recording, `tests/snapshot_prefetch.rs`): the
record mode's recording — its `INPUTS-CANONICAL` digest and every
comparable dump line — equals threads 1's at threads 2/8/32 and under
worker jitter on a workspace with the phase-1 prefetch shapes, store-tree
links, ignored directories, recorded inputs in other repositories, a
declared environment and a local repository, with prefetch loading units
in every threaded run; eight targeted fixtures each fail with the hook
they need switched off (`BAZEL_RS_DEBUG_W6R_OFF`); a snapshot saved at
threads 1 verifies strictly at 8 and 32 and one saved at 8 at 1 and 32, and
an `on` snapshot saved at threads 8 hits at 1 and 32 without replaying
`PERF-PREFETCH` (docs/ANALYSIS_SNAPSHOT_RECORDING.md, "Recording with
phase-1 prefetch").
