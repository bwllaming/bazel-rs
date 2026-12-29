# Build Event Protocol file outputs

`build`, `test` and `run` write Bazel 9.3's Build Event Protocol
(`src/main/java/com/google/devtools/build/lib/buildeventstream/proto/build_event_stream.proto`)
to local files. Implementation: `src/bep/` (`mod.rs` the streamer and the
events, `proto.rs` the encodings, `plan.rs` what the planned request carries).
Tests: `tests/bep.rs` against the genuine captures in `tests/fixtures/bep/`
(receipt `reference_receipt.json`, 7/7 scenarios structurally equal).

## Options

| option | behaviour |
|---|---|
| `--build_event_json_file=F` | one `JsonFormat.printer().omittingInsignificantWhitespace()` event per line (JsonFormatFileTransport): lowerCamelCase names, int64 as strings, enums by name, Gson's HTML-safe escaping (`=` is `\u003d`) |
| `--build_event_binary_file=F` | length-delimited `BuildEvent` protos (`writeDelimitedTo`, BinaryFormatFileTransport) |
| `--build_event_text_file=F` | `event {\n<TextFormat>}\n\n` blocks (TextFormatFileTransport; octal escapes of non-ASCII bytes) |
| `--build_event_publish_all_actions` | every executed action posts ActionExecuted (cache hits never), not only failed ones |
| `--build_metadata=K=V` | the BuildMetadata event's map |
| `--[no]build_event_{json,binary,text}_file_path_conversion` (and `experimental_` names), `--build_event_*_upload_mode`, `--build_event_max_named_set_of_file_entries` | accepted, validated; without a Build Event Service both path conversions produce `file://` URIs (BuildEventServiceModule.java:830-910), so they change nothing |
| `--bes_backend=[grpc://\|grpcs://]HOST[:PORT]` (or `unix:PATH`) and the `--bes_*` options | the Build Event Service upload (below); `--bes_proxy` is an explicit error (exit 2) |

Relative file names resolve against the working directory. All files are
opened when the command starts (an unwritable path fails the command, exit 2)
and closed when it ends, followed by `INFO: Build Event Protocol files produced
successfully.` like Bazel. Without these options (or `--bes_backend`) nothing here runs: every hook
is one relaxed atomic load, nothing is recorded, the output is unchanged.

## The Build Event Service

`--bes_backend` (crate::bep::bes) uploads the same stream over
`google.devtools.build.v1.PublishBuildEvent`, like BuildEventServiceModule
/ BuildEventServiceUploader (`buildeventservice/` in the pinned source):

* **Lifecycle** (`--[no]bes_lifecycle_events`, default on):
  PublishLifecycleEvent `BuildEnqueued` (command start time) and
  `InvocationAttemptStarted` (attempt 1) before the stream,
  `InvocationAttemptFinished` and `BuildFinished` (COMMAND_SUCCEEDED or
  COMMAND_FAILED from the BuildFinished event's exit code) after it;
  service level INTERACTIVE, StreamId CONTROLLER (the invocation id on
  the attempt events only), keywords on all but InvocationAttemptFinished,
  a 15 s deadline.
* **Stream**: one PublishBuildToolEventStream call; every BuildEvent as a
  `bazel_event` Any (`type.googleapis.com/build_event_stream.BuildEvent`,
  the exact bytes the binary file transport writes), sequence numbers from
  1, StreamId TOOL with the build request id and invocation id, the keywords
  (`protocol_name=BEP`, `command_name=…`, `--bes_system_keywords`,
  `user_keyword=…` per `--bes_keywords`) and
  `--bes_check_preceding_lifecycle_events` on the first request,
  `--bes_instance_name` (old `--project_id`) as `project_id` everywhere,
  then `component_stream_finished` (FINISHED) and the half-close. Events
  are sent while the build runs and ACKs are read as they arrive
  (`grpc_channel::Channel::bidi_streaming`); an ACK out of order aborts the
  stream with FAILED_PRECONDITION.
* **Retries**: every status but INVALID_ARGUMENT and PERMISSION_DENIED is
  retried (FAILED_PRECONDITION is not: a new invocation would be needed)
  after `--experimental_build_event_upload_retry_minimum_delay` (1s) ×
  1.6^attempt, at most `--build_event_upload_max_retries` (4) times, the
  counter starting over once the server acknowledged an event; a retried
  stream resends the unacknowledged events first.
* **Failures** print `ERROR: The Build Event Protocol upload failed: …`
  with Bazel's texts (`Not retrying publishBuildEvents: status='Status{…}'
  …`, `… no more attempts left …`, `Not retrying publishLifecycleEvent:
  …`, `All N retry attempts failed.`, the OK-but-incomplete stream texts)
  and replace the command's exit code unless it is an infrastructure
  failure: 45 (persistent) or 38 (transient, also a `--bes_timeout`
  timeout).
* **Upload modes**: `wait_for_upload_complete` (default) waits at the end
  of the command (at most `--bes_timeout`); `nowait_for_upload_complete`
  and `fully_async` behave like a `--batch` Bazel, whose next invocation
  never comes: the shutdown waits at most 5 s and ignores failures.
* `--bes_results_url`: `INFO: Streaming build results to: URL/INVOCATION_ID`
  when the transport starts and after a successful close; with a backend
  the files' `produced successfully` line is not printed.
* `--bes_header` (the last value of a name), RequestMetadata
  (`publish_lifecycle_event` / `publish_build_tool_event_stream` action
  ids, the invocation and build request ids, which the REAPI calls now
  share), and the credential helper's headers for
  `https://AUTHORITY/google.devtools.build.v1.PublishBuildEvent`.
  `--bes_outerr_*` and `--bes_oom_finish_upload_timeout` are accepted.

Evidence: `tests/bes_upload.rs` against the in-process server
(tests/support/grpc_cache_server.rs records every lifecycle request and
stream; scripted stream failures): the stream's payloads equal the binary
file's events, ids, keywords, headers, helper URI, retries with resent
events, exit codes 45/38, nowait. Paired check (ignored,
`BAZEL_RS_GENUINE_BAZEL=<ELF> cargo test --test bes_upload -- --ignored`,
receipt `tests/fixtures/bes/receipt.json`): genuine 9.3.0 and native
against fresh in-process servers send identical lifecycle requests
(kinds, sequence numbers, components, ids present, keywords, field order,
results), identical stream envelopes (first request's fields and
keywords, contiguous sequence numbers, TOOL, type URL, final
component_stream_finished, one stream), the same results-URL lines, and
for a non-retryable stream failure the same exit code (45) and the same
error line. The streamed event kinds differ as declared below (genuine
also posts a Fetch event, hence one more progress event).

Remote-only outputs (Build without the Bytes, docs/REMOTE_CACHE.md) are
named by `bytestream://AUTHORITY/[INSTANCE/]blobs/HASH/SIZE` in every
transport, with their digest and length.

Divergences: the BES transport converts local files to `file://` URIs;
with a remote cache genuine uploads referenced files and uses
`bytestream://` URIs (ByteStreamBuildEventArtifactUploader). Progress
events carry no console output (as in the files). The timeout's message
text after `The Build Event Protocol upload timed out.` is not genuine's
(not captured). Only build, test and run stream (genuine also query,
cquery, aquery, fetch).

## The completion bar

Genuine prints a bare `FAILED: ` line after `ERROR: Build did NOT complete
successfully` — and a bare `INFO: ` after `INFO: Build completed …` — when
the command has a build event file or service: its UI keeps running after
BuildCompleteEvent while a build event transport is open (UiStateTracker
.hasActivities counts the open transports; UiEventHandler.buildComplete,
runtime/UiEventHandler.java:715-736) and refreshes at once
(ignoreRefreshLimitOnce). The bar of a completed build is
SkymeldUiStateTracker.writeProgressBar's BUILD_COMPLETED case
(SkymeldUiStateTracker.java:111-113): `writeBaseProgress(ok ? "INFO" :
"FAILED", additionalMessage)`, the message emptied by
UiStateTracker.buildComplete (:481-510; `ok` is false only for a failed
build, so failed tests still show `INFO: `). Without cursor control
(`clearProgressBar` does nothing, :1122-1132) the line stays; on a terminal
the bar is erased when the transports close, so nothing remains. Genuine
9.3.1 capture (tests/fixtures/bep_failed_line, 31 rows; test
tests/bep_failed_line.rs):

* every transport (JSON, binary, text, several at once), `build`, `test`
  (also `INFO: ` after `Build completed, 1 test FAILED`) and `run`; an
  execution, analysis or loading failure, `--keep_going` too;
* the place: right after the completion line, before `run`'s `ERROR: Build
  failed. Not running target` and `test`'s `ERROR: No test targets were
  found…`, before `INFO: Build Event Protocol files produced successfully.`;
  `run`'s `INFO: Running command line: …` follows it;
* `--color=yes`: `ESC[31mESC[1mFAILED:ESC[0m ` and `ESC[32mINFO:ESC[0m `
  (the attributes reset before the space, unlike event lines);
* not without a build event file, not with `--noshow_progress` (nor under
  the startup option `--quiet`: addProgressBar returns early);
* without an execution phase (`--nobuild`; also `--explain`, which native
  does not support) the tracker is UiStateTracker (SkymeldModule): the bar
  is an empty line, or `Loading: N packages loaded` when the analysis never
  completed (its package progress receiver is still set).

Native (crate::progress::completion_bar): the plain progress lines draw it
when a build event file or service is active, after the completion line —
`build_did_not_complete` in main for every `Build did NOT complete
successfully`, the plain summary's `Build completed …` for a success —
with `--show_timestamps` after the time. Like every plain line it is off
with `--noshow_progress`, `--quiet` and `BAZEL_RS_PROGRESS=0` (the test
suite's default, .cargo/config.toml) and with the display on a terminal.
A target pattern phase or analysis failure without `--keep_going` and
`run`'s not-executable target print the completion line and the bar too
(B106, docs/PROGRESS.md "Failed builds"). The capture also found `run` of
a target whose build failed reporting `Cannot run target …: Not
executable` (exit 2); it now fails like genuine (`Build failed. Not
running target`, exit 1).

## Failed builds

A build that fails before it executes (B106, `bep::failed_before_execution`;
genuine capture tests/fixtures/fatal_console) posts what genuine posts
before the failure — the workspace, the canonical command line, the
workspace status — and then: a loading failure aborts the Pattern id
`LOADING_FAILURE` with the message as its description (genuine's `test`
aborts it without a reason when its determineTests reported no `Skipping`
line, docs/PROGRESS.md "Failed builds"; a pattern that does not parse is a
`target_patterns` LABEL_SYNTAX_ERROR); an analysis failure posts the
Pattern expanded with the requested targets' TargetConfigured ids as
children — the one whose analysis failed aborted `ANALYSIS_FAILURE`, the
others configured (`bep::failed_compatibility`: Skymeld finished analyzing
them; their TargetComplete aborted `INCOMPLETE` by `build`, without a
reason by `test` and `run`; none after a missing dependency, B120: a
package or repository that does not resolve, a missing target, a target of
a package with errors fails while Skymeld resolves the dependency, so the
others stay announced and the end aborts their TargetConfigured,
`INCOMPLETE` by `build`, without a reason by `test`), an incompatible one configured too, its
TargetConfigured also aborted `ANALYSIS_FAILURE` beside an execution phase
— and BuildFinished's exit code is `PARSING_FAILURE` (code 1); missing
inputs abort the requested targets' TargetConfigured `INCOMPLETE`; `run`'s
rejected target without a reason. BuildFinished's failure detail is
genuine's for `build` (`test` and `run` report none): the message
(`Analysis of target 'L' failed; build aborted: CAUSE`, CAUSE the target's
own ConfiguredTargetFunction event or a dependency's first event, a
cycle's `… due to cycle`) with its category (`package_loading` TARGET_MISSING /
IMPORT_STARLARK_FILE_ERROR — also a `.bzl` file that does not compile —,
`target_patterns` PACKAGE_NOT_FOUND for a wildcard over a BUILD file that
does not compile (B107; the Pattern's description and the detail are the
pattern's own message, not the file's syntax errors), `analysis` CONFIGURED_VALUE_CREATION_FAILED /
CYCLE / INCOMPATIBLE_TARGET_REQUESTED, `toolchain` NO_MATCHING_TOOLCHAIN,
`execution` SOURCE_INPUT_MISSING). A failed `--keep_going` build reports
BuildView's detail (`target_patterns` TARGET_PATTERN_PARSE_FAILURE,
`analysis` GENERIC_LOADING_PHASE_FAILURE / NOT_ALL_TARGETS_ANALYZED) and
aborts its failed targets' TargetConfigured `ANALYSIS_FAILURE`. The
failed targets' TargetConfigured aborts post before BuildFinished
(AnalysisFailureEvent, B117: `bep::post_analysis_failures`), each with its
own root causes as children (`bep::note_root_cause`, recorded where phase 1
reports a missing dependency edge, with the edge's event; a `--keep_going`
target's are the recorded causes whose edge events its error reports,
`bep::note_failed_target`, so a cause several targets share is named under
each of them, as genuine does, and the stream grows with the targets and
their own causes, never with their product: tests/bep_root_causes.rs): a
dependency whose package or repository does not resolve is an
AnalysisFailedCause, its `configuredLabel` (in the referencing rule's
configuration) aborted `ANALYSIS_FAILURE` with the NoSuchPackage message as
description, once, only when a posted TargetConfigured names it, and before
the TargetConfigured events (genuine's AnalysisRootCauseEvent precedes the
AnalysisFailureEvent); a missing target, or one of a package with errors,
is a LoadingFailedCause, its `unconfiguredLabel` only announced and aborted
at the end (`INCOMPLETE` by a `build` without `--keep_going`, no reason
otherwise; genuine capture tests/fixtures/unresolved_repo_deps, its
`bep_order` and `children` rows; the replay compares root-cause events and
each failed target's children where a receipt records them). Under
`--keep_going` a rule names every missing dependency of its own (B121). A
rule's own analysis failure in phase 2 (its implementation's error) is an
AnalysisFailedCause too, the failing target itself in its configuration
with the error as description (B123, `bep::note_rule_failure`, from the
keep-going bookkeeping's `fail_own` and the fail-fast plan loops): a
`--keep_going` target names the failing rules its failure comes from
(`keep_going::State::own_causes`, memoized per key, so a failed subgraph
many targets share is walked once — a key shares its largest dependency's
cause set when that covers the union, else holds its own: O(failed
ancestors × distinct failing rules) in the worst case;
`bep::note_failed_target_rules`). A `--keep_going` build's causes are taken
into its plan at the end of planning (`bep::take_keep_going_root_causes`,
KeepGoingPlan::root_causes, canonical: in the order the failed targets
name them), recorded also without build events, so a snapshot hit streams
the miss's root-cause events (S1; tests/snapshot.rs).
Declared: the description of a rule error's cause is native's error text
(a starlark-rust traceback); a phase-1 error of the rule's own (a
visibility error, an attribute's) names no root cause natively; a `--keep_going` pattern failure's aborted Pattern (native: expanded), the
TargetConfigured/TargetComplete events of missing inputs, and which other
requested targets count as configured (a race in genuine: native counts
all of them).

A build an action failure stopped (B108; genuine capture
tests/fixtures/test_dep_failure): a requested target whose completion
needed the failed action (its own, a `data` or runfiles-only dependency's,
a dependency's dependency's: `bep::target_outcomes`) posts its
TargetComplete failed with that action's failure detail (the spawn's
message without native's `PROGRESS failed: (Exit N): ` prefix, as the
ActionExecuted event's) and, for a test, no TestSummary; the targets the
failure stopped before they completed abort theirs (`INCOMPLETE` by
`build`, without a reason by `test`). BuildFinished carries the failed
action's detail for `build`, with or without `--keep_going`, none for
`test`.

A test that built but did not run (B111: the failure stopped the build
before its test action, the summary's NO STATUS) completes like a passing
one — TargetComplete successful, its output groups — and announces its
attempts as children: each run's (`--runs_per_test`) and shard's first
TestResult id, then its TestSummary id (`bep::test_plan`, recorded by
`test`); the end aborts them without a reason. Only a test the command
runs (TargetCompletor: `willTest()`): one the test filters exclude
(`--test_tag_filters`, `--test_size_filters`, `--test_timeout_filters`,
`--test_lang_filters`) builds, completes successful and announces
nothing (genuine tests/fixtures/test_dep_failure `test_tag_filtered`). A failed TargetComplete
lists the files of the target that built (a test's executable: its
`default` group; a failed genrule's none) and names the failed action as
its child, also when another target already did (each target the failure
stopped). `test` and `run` post BuildToolLogs right after BuildFinished,
before the final progress and the aborted events; `build` after them
(genuine tests/fixtures/bep, tests/fixtures/test_dep_failure's
`bep_order`). Declared: the order of the aborted events themselves —
genuine posts them in its HashSet's order, which varies run to run
(captured twice); natively in id order.

The execution's events follow genuine's timing (B123, `post_execution`):
genuine posts a failed action's ActionExecuted when the action ends and a
target's TargetComplete when Skyframe completes it, after the last action
it waited for — so two actions failing together both precede the
targets' completions, while a failure four seconds later follows the
completions before it (genuine 9.3.1, captured twice each:
tests/fixtures/test_dep_failure `build_two_fail_kg`,
`build_late_fail_kg`; native posted each failed action with its target
and every successful TargetComplete in plan order). Natively the events
are posted after execution, ordered by the actions' recorded end times on
the monotonic clock (a clock step cannot reorder them): a published
action's ActionExecuted at its end — a failed one's, and with
`--build_event_publish_all_actions` every executed one's (genuine
`build_publish_all_kg`: each before its target's completion, a slow one's
after the completions before it) —, a target's chunk (its
NamedSetOfFiles and TargetComplete) at its last producer's end plus
`COMPLETION_DELAY` (1 s: genuine's Skyframe latency is tens of
milliseconds, the wider window keeps actions that fail together — a
scheduling jitter apart — before the completions under load), and a test
attempt's TestResult at its end in the same window, never before its
target's completion, its TestSummary with the last attempt (genuine
`test_order`: both tests' completions, then each test's result and
summary as it ends, a slower build's completion after them). The replay
compares the order with each run of one kind sorted (which of two actions
failing together ends first is a race in both).

## The stream

`Streamer::post` is BuildEventStreamer.post (runtime/BuildEventStreamer.java
:284-389): each event announces its `children`; an event that was not
announced is linked by a Progress event (`progress {opaque_count: N}`, children
`[progress N+1, the event]`); the event that posts the last announced id has
`last_message`; announced ids that never post are closed with `aborted`
(`NO_BUILD` under `--nobuild`, `INCOMPLETE` after a failed build,
`LOADING_FAILURE` before planning). The final progress event follows
BuildFinished (ProgressEvent.finalProgressUpdate).

| when | events |
|---|---|
| command start (`bep::install`, from main after option parsing) | BuildStarted (children: progress, the command lines, BuildMetadata, OptionsParsed, WorkspaceStatus, Pattern, BuildFinished), BuildMetadata, UnstructuredCommandLine, OptionsParsed, StructuredCommandLine `original` and `tool` |
| after finalize (`bep::planned`, crate::request::execute_with_tests: build, test and run, miss and hit alike) | Pattern (expanded; children the TargetConfigured ids), WorkspaceConfig, StructuredCommandLine `canonical`, Configuration (the top-level one first, then the trimmed one of non-test targets, like TestTrimmingTransition), WorkspaceStatus (the stable and volatile keys, sorted), TargetConfigured per requested target (`target_kind`, `test_size`, `tag`; children its TargetComplete id) |
| command end (`bep::finish`, from main's exit funnel; `run` before it execs the target) | ActionExecuted (failed actions; with publish_all every executed one; a `none` Configuration event before the workspace status action), NamedSetOfFiles and TargetComplete per target (`output_group` per reported group, rule tags, test timeout; a failed target names its failed actions as children and carries the failure detail), TestResult per test attempt and TestSummary (`test`), ConvenienceSymlinksIdentified, BuildFinished (exit code name/number, failure detail), final Progress, Aborted, BuildToolLogs (`elapsed time`, `critical path`, `process stats`, `command.profile.gz` with `--profile`), ExecRequestConstructed (`run`), BuildMetrics |

The scheduler's worker hook (`bep::action_done`, crate::scheduler::run_job)
records every finished action: outputs of the successful ones (TargetComplete's
files: each requested artifact at its place in the output tree below the
execution root, digest and length of the file), failures with their argv and
stderr (saved as `bazel-out/_tmp/actions/stderr-N` for ActionExecuted.stderr).
A target succeeded when every producer of its reported files did; one whose
producer never ran (a failure elsewhere stopped the build) is aborted.

A reported file's digest is, like Bazel's (the output's metadata from the
action cache), the one the executor already knows when it knows that very
inode state (`crate::action::known_file_digest`: an output it produced, took
from a cache or validated in a cache check — the output-tree link is one inode
with the action entry's file — or a record of the persistent digest memo);
only the other files are read, on up to 8 threads (`bep::resolve_files`). A
CI build of 550 targets after `affected` spent 66–124 s re-reading tens of GB
of outputs here; `BAZEL_RS_TIMING` prints `PERF-BEP files= known= read=`.

### The analysis snapshot

TargetConfigured/NamedSetOfFiles need analysis data a snapshot hit does not
recompute, so planning always records the build event plan
(`PlannedRequest::bep`, crate::bep::plan): per requested target its label, kind,
tags, test size/timeout, configuration index and reported output groups (indices
into `requested`), plus the configurations' payloads. It is a few strings per
top-level target (codec FORMAT 4). The BEP, profile and execution log options
are in crate::snapshot::key::EXCLUDED, so turning them on neither misses nor
invalidates a snapshot; `tests/bep.rs` checks a hit streams the miss's events.

## Structural parity

The capture (`/tmp/opencode/perf-research/bep-capture.py`, genuine `--batch`
with private output bases, the stubbed builtin closure of the keep-going
captures) compares per scenario the normalized event multiset: configuration
checksums renamed by first appearance (`none`/`system` kept), named sets by
their file names, children sorted, progress links as one set, payloads reduced
to their structural fields (kinds, tags, sizes; file names, prefixes, digests,
lengths; statuses, exit codes, aborted reasons; ActionExecuted type, label,
argv, stderr presence, spawn failure code: `NON_ZERO_EXIT` with the exit
code, `NO_USABLE_STRATEGY_FOUND` with SpawnStrategyResolver's message and its
trailing newline for a spawn no requested strategy can execute, B104,
tests/fixtures/strategy_refusal), the progress count, `last_message`
and the announcement invariant. Scenarios: build with all three transports,
test with a failing test, an action failure, `-k` with
`--build_event_publish_all_actions`, `--nobuild`, `run` of a test target, the
compact execution log.

Declared differences (normalized away, by design or not modelled):

* Event order within the stream: Bazel's skymeld interleaves analysis and
  execution, the native plan analyzes everything first; the announcement
  structure and the event set are the same.
* Progress events carry no stdout/stderr (the console is not captured).
* Configuration ids are the native configuration checksums, not Bazel's.
* Command line events list the native option set: no launcher-generated
  options (`--rc_source`, `--client_env`, `--default_override`), no effect or
  metadata tags; `optionsDescription` is the rc-expanded option list.
* `buildToolVersion` is `9.3.0` (the compatibility target).
* NamedSetOfFiles: one flat set per (target, output group) instead of the
  nested-set DAG (consumers flatten either the same way).
* BuildMetrics: action summary per mnemonic, target counts, timing
  (wall, CPU from /proc, analysis/execution phases, critical path), cumulative
  counts; the JVM, Skyframe, network and worker metrics are left out.
* BuildToolLogs: native process stats and critical path wording; Bazel always
  lists its default `command.profile.gz`, native only with `--profile`.
* ConvenienceSymlinksIdentified lists the convenience symlinks as genuine
  (CREATE with the target relative to the output base, DELETE; empty for
  `--symlink_prefix=/` and `--experimental_convenience_symlinks=ignore`; not
  posted with `--noexperimental_convenience_symlinks_bep_event`;
  docs/COMMANDS.md "Convenience symlinks"). It is posted after the targets'
  completion (genuine: when the links are updated).
* Not posted: Fetch, TestProgress, TargetSummary, aspect TargetComplete
  events, analysis-failure TargetComplete events under `--keep_going` (their
  TargetConfigured ids are announced and aborted).
