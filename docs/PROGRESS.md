# The interactive progress display

On a terminal, `bazel-rs build`, `test` and `run` keep a status area at the
bottom of the screen, like Bazel's curses mode (runtime/UiEventHandler.java,
UiStateTracker.java). Everything else prints exactly as before, above it.
Off a terminal they print Bazel's plain progress lines instead ([Without a
terminal](#without-a-terminal)). Implementation: `src/progress.rs` (hooks,
counters, options), `src/progress/render.rs` (the text),
`src/progress/terminal.rs` (the thread that owns the terminal),
`src/progress/plain.rs` (the plain lines).

## What it shows

```
INFO: Analyzed target //:top (1 packages loaded, 2 targets configured).
[2 / 4] Genrule slow.txt; 1s linux-sandbox
```

| phase | status line (Bazel's wording) |
| --- | --- |
| module resolution, extensions, the snapshot check | `Computing main repo mapping:` |
| target pattern expansion | `Loading: N packages loaded` |
| analysis | `Analyzing: N targets (P packages loaded, T targets configured)`; once phase 1 ended `T / D targets configured` (D: the targets phase 2 configures) |
| analysis snapshot hit | `Analysis snapshot hit: preparing the saved plan` |
| execution | `[done / total]` then `N / M tests, F failed;` (test), then the running action (`<mnemonic> <primary output>; Ns <strategy>`), or `K actions, R running` with up to `--ui_actions_shown` (default 3) running actions below, `checking cached actions` when none has started a process, `no actions running` |

Below any phase: `    Fetching repository @@name; Ns`, `    Fetching module
extension @@m+//:ext.bzl%name; Ns`, `    Fetching <url>; 3.3 MiB 2s` for
in-flight repository rules, extension evaluations and downloads (at most
`--ui_actions_shown`, then `... (N fetches)`). Each line is cut to the
terminal's width (TIOCGWINSZ, re-read at every refresh; `$COLUMNS`/80 when
there is none). The leads are green (red with failed tests) unless
`--color=no` or `NO_COLOR` is set.

Bazel's console lines, printed in every UI mode (also without the display,
`--curses=no` or stderr not a terminal), dropped under the startup option
`--quiet` (crate::ui notes; genuine captures in tests/fixtures/console_text,
tests/console_text.rs):
* at the end of a successful `build`/`test`/`run` analysis (also
  `--nobuild`, `fetch TARGET…`): `INFO: Analyzed target //x (P packages
  loaded, T targets configured).` (`Analyzed N targets (…)` for several;
  `packages` whatever P, PackageProgressReceiver) and `INFO: Found N
  targets...` (`test`: `Found N test targets...` / `Found N targets and M
  test targets...`). They are written while planning's stderr is captured,
  so an analysis snapshot hit replays them byte for byte (the counts of the
  analysis it saved; a warm genuine server says `0 packages loaded` on a
  no-op instead). P counts the packages committed, T the targets planning
  configured, then `, N aspect applications` when aspects were applied
  (every analysis is a fresh one natively; a warm genuine server counts only
  the newly configured ones).
* the build results (crate::build_results, BuildResultPrinter; genuine
  captures in tests/fixtures/build_results), after an execution phase only:
  `Target //x up-to-date:` with the artifacts' paths, `Target //x
  up-to-date (nothing to build)`, `Target //x failed to build`
  (`--keep_going`), `Aspect A of //x up-to-date:`, budgeted by
  `--show_result` (default 1), then `Use --verbose_failures to see the
  command lines of failed build steps.` after a failure. The paths are the
  output tree's (`$(bazel-rs info bazel-bin)/…`) through the convenience
  symlinks the command created, relative to the working directory
  (PathPrettyPrinter: `bazel-bin/pkg/out.txt`, `../bazel-bin/…` from a
  subdirectory, `bazel-out/…` or `bazel-<workspace>/…` when only those
  exist; docs/COMMANDS.md "Convenience symlinks"); absolute without them
  (`--symlink_prefix=/`, `--experimental_convenience_symlinks=ignore` or
  `clean`). The targets print in the request's order (genuine's
  is a hash set's). The earlier native lines, `LABEL<TAB>PATH` per artifact
  at its executed path in the action cache, every artifact whatever
  `--show_result`, are printed too when `BAZEL_RS_RESULT_LINES=1` (stdout
  for `build`, stderr for `test` and `run`); the test suite sets it
  (.cargo/config.toml), like scripts/ab_bench.py and the validate scripts.
* at the end of a command that analyzed (or hit): `INFO: Elapsed time:
  X.XXXs, Critical Path: Y.YYs`, `INFO: N processes: …` and `INFO: Build
  completed successfully, N total actions` (exit 0) or `INFO: Build
  completed, K tests FAILED, N total actions` (exit 3) (crate::spawn_stats,
  BuildSummaryStatsModule, SpawnStats): N counts the completed actions —
  executed, with or without a process (`internal`: writes, native transforms,
  the workspace status action, a failed spawn — one whose outputs are
  missing counts under its runner —, and a runfiles tree's node twice:
  Bazel's SymlinkTreeAction and RunfilesTreeAction, beside the tree's
  SourceManifestAction and repository mapping manifest — four per
  executable and configuration however many actions stage the tree,
  tests/fixtures/runfiles_tree_tally), not the action cache hits
  (`M action cache hit`) — then the spawns by runner name (`remote cache
  hit`, then alphabetically `linux-sandbox` for the Landlock sandbox,
  `local`, `processwrapper-sandbox`, `remote`, `worker`; a test action counts
  its attempts and its test.xml generation). The critical path is the
  longest chain of action execution times (a cache hit adds nothing; tests
  are not on it; a failed or interrupted action is, with the time it ran:
  CriticalPathComputer finalizes every ActionCompletionEvent). No thousands separator (UiStateTracker). Without the
  display they are printed for exits 0 and 3, and before the `ERROR: Build
  did NOT complete successfully` of a failed action (with or without
  `--keep_going`; without the completion line) or of a target pattern
  phase or analysis failure ([Failed builds](#failed-builds)); the display
  prints them for every exit. The
  native `bazel-rs: N actions executed, M cache hits …` line stays. The
  counts are a cold server's: genuine with `--batch` (or after `shutdown`)
  reports an unchanged rebuild as `1 process: N action cache hit, 1
  internal.` like bazel-rs, a warm genuine server checks no unchanged action
  (Skyframe) and reports only the status action.
* `print()` everywhere but MODULE.bazel files (crate::bzlmod's own) goes
  through crate::debug_print: `DEBUG: FILE:LINE:COL: TEXT` at the call's
  left parenthesis, FILE a BUILD file's path or a `.bzl` file's path:
  the main repository's below the workspace, another repository's where
  its tree is (Bazel: `<output_base>/external/<repo>/…`; bazel-rs has no
  `external/` directory). Covered: BUILD files, `.bzl` top levels and
  macros, rule, aspect and transition implementations, repository rules,
  module extensions. A `map_each` callback of `Args` or a TemplateDict
  prints nothing (StarlarkCustomCommandLine.applyMapEach drops the text;
  genuine capture tests/fixtures/print_locations).

Interactive-only: `INFO: Analysis snapshot hit: loading and analysis
skipped.` on a hit.

## Action output and failures

Executed actions report like Bazel 9.3.1 (crate::action_console;
SkyframeActionExecutor, UiEventHandler, CommandFailureUtils; genuine
captures in tests/fixtures/console_action_output, tests/console_action_output.rs):

* A successful action that printed: `INFO: From DESCRIPTION:`, then its
  stderr on stderr and its stdout on stdout (UiEventHandler.handleLocked; a
  last line without its newline is ended on stderr). Remote and disk cache
  hits and workers' responses alike. `--output_filter` /
  `--auto_output_filter` decide by the owner's label;
  `--experimental_ui_max_stdouterr_bytes` (default 1 MiB) replaces a larger
  stream by `stdout (PATH) N exceeds maximum size of
  --experimental_ui_max_stdouterr_bytes=M bytes; skipping` without reading
  it (PATH: a copy below `execroot/_main/bazel-out/_tmp/actions`). Dropped
  with the INFO event under `--quiet`. Without color (`--color=no`, or
  `auto` off a terminal) the ANSI control codes are stripped
  (AnsiStrippingOutputStream).
* A failed spawn: `ERROR: LOCATION: DESCRIPTION failed: (Exit N): ARGV0
  failed: error executing MNEMONIC command (from KIND rule target L)
  COMMAND`, the sandbox strategies' `Use --sandbox_debug …` suggestion, then
  its output. A signal is its strsignal name (`(Killed)`, a raw status 128
  + N). COMMAND is abbreviated (`... (remaining N arguments skipped)` past
  200 characters); `--verbose_failures` prints it complete: `(cd EXECROOT
  && \ exec env - \ VARS ARGV)`, `# Configuration: C` (the native
  ConfigId) and `# Execution platform: P`. Missing outputs: `LOCATION:
  output 'P' was not created` (a genrule's `declared output 'P' was not
  created by genrule. This is probably because …`) per output, then
  `DESCRIPTION failed: not all outputs were created or valid`.
* The build then reports what it built: the results (`Target L failed to
  build` for each requested target with an unbuilt action, `Use
  --verbose_failures …`), `INFO: Elapsed time: …`, `INFO: N processes: …`,
  `ERROR: Build did NOT complete successfully`, exit 1. Without
  `--keep_going` only the first failure prints, and no later action output
  (SkyframeActionExecutor.isBuilderAborting).
* DESCRIPTION is AbstractAction.describe(): `progress_message` (Starlark;
  `%{label}`, `%{output}`, `%{input}`), a genrule's `MESSAGE LABEL` or
  `Executing genrule LABEL`, `Compiling SOURCE` (a header-parsing action's
  header), else `MNEMONIC OUTPUT`; ` [for tool]` in an exec configuration,
  except for actions without a raw message (SolibSymlink, RunfilesTree). The
  owner (label, BUILD location, rule kind, aspects, configuration,
  execution platform) is recorded per configured target by planning and
  kept in the analysis snapshot (interned; snapshot format 9).

Declared differences: genuine's merged analysis and execution prints
`INFO: Found N targets...` after the actions (bazel-rs before them), the
execution root of `cd` is the action's private one, and the configuration
checksum is the native ConfigId.

## Failed builds

A `build`, `test`, `run` or `cquery` whose target pattern phase or analysis
fails without `--keep_going` ends like Bazel 9.3.1, not with native's fatal
`bazel-rs: <error>` report (B106; crate::failure_console, main's
`fail_loading`, `fail_analysis` and `fail_inputs`; genuine capture
tests/fixtures/fatal_console, tests/fatal_console.rs):

* **Loading** (TargetPatternPhaseFunction, BuildTool's
  TargetParsingException): a package's error events first, then `WARNING:
  Target pattern parsing failed.`, `ERROR: Skipping 'P': MESSAGE`, `ERROR:
  MESSAGE`. `test` prints no warning for a pattern that failed to expand:
  its determineTests leaves the phase unfinished (Skymeld's scheduling
  decides what is reported: genuine's captures print the `Skipping` line in
  three of five cases, the warning in none); a pattern that does not parse
  prints both. A pattern naming a package whose BUILD file's loads fail
  says BuildFileContainsErrorsException's `error loading package 'P':
  MESSAGE` (also under `--keep_going`).
* **Analysis** (SkyframeErrorProcessor, ViewCreationFailedException):
  Skymeld's empty progress line, then the root cause's events, one `ERROR:`
  line each (native errors join events with a newline; an event starts at a
  line located at a build file: a missing dependency's lookup error and
  its edge are two), a rule error's ConfiguredTargetFunction event `LOC:
  Analysis of target 'L' (config: C) failed` (a visibility, prerequisite or
  native rule factory error; C is the native ConfigId's short id), then
  `ERROR: Analysis of target 'L' failed; build aborted`, with `: Analysis
  failed` when a dependency failed or is missing, nothing for the target's
  own error or a cycle. L is the requested target whose analysis failed:
  the engine records the one phase 1 was analyzing, or, for phase 2's
  failure, the one whose phase 1 planned the failing target (the first
  requested target that reaches a shared dependency); else the first
  requested target the error names, else the first requested. Skymeld
  analyzes the requested targets together: the others that finished are
  configured, `Target L failed to build` (within the `--show_result`
  budget) and the `--verbose_failures` hint print before the abort
  message; native counts every other requested target finished (captures
  `build_two_dep_fail`, `build_two_visibility`, `build_two_fail_first`).
  An incompatible target requested explicitly: `Target L failed to build`
  and the `--verbose_failures` hint first; under `--nobuild` its own
  message without the abort prefix. The failing
  target is the last event's that names one: a select() key's failure is
  the requested target's own (`errors encountered resolving select() keys
  for L`), as are a select() that matches no condition and a condition
  that is no config_setting. A target platform's rule errors print without
  the ConfiguredTargetFunction event (InvalidPlatformException wraps it).
* **Missing inputs** (an execution failure planning finds): the events,
  `Target L failed to build` per requested target (BuildResultPrinter:
  none past the `--show_result` budget), the hint, then
  BuildFailedException's `LOC DESCRIPTION failed: N input file(s) do not
  exist` (`test`: the tests that need the failing input `FAILED TO BUILD`,
  the others `NO STATUS`). `--nobuild` reads no input: the build succeeds.
* **Relative locations** (`--attempt_to_print_relative_paths=true`): the
  error's events are split at their absolute locations, then each prints
  with its location relative to the workspace (paths inside a message stay
  absolute, as does BuildFailedException's `LOC DESCRIPTION failed: …`,
  part of its message; captures `build_rel_*`).
* **`run` of a target that cannot run** (RunCommand.validateTargets):
  `ERROR: Cannot run target //x: Not executable` (or the other validation
  errors), then the tail, exit 2; with `--keep_going` after the build's
  successful summary and completion bar.
* **The tail**: `INFO: Elapsed time: …`, `INFO: N processes.` —
  `1 process: 1 internal.` after an analysis failure with an execution
  phase (Skymeld ran the workspace status action beside the analysis),
  `0 processes.` after a loading failure, under `--nobuild` and for
  `cquery` —, `ERROR: Build did NOT complete successfully` with its
  completion bar, and the command's own line: `test` `ERROR: Couldn't
  start the build. Unable to run tests` (loading, `--nobuild`) or `ERROR:
  No test targets were found, yet testing was requested` (no test summary);
  `run` `ERROR: Build failed. Not running target`. Exit 1.
* **Build events** (docs/BEP.md "Failed builds"): BuildFinished with
  `PARSING_FAILURE` for an analysis failure and genuine's failure detail
  (`build` only: `test` and `run` report none), the Pattern aborted
  `LOADING_FAILURE` with the message, or expanded with the failed requested
  target's TargetConfigured aborted `ANALYSIS_FAILURE`, the others'
  configured, their TargetComplete aborted `INCOMPLETE` (`build`; without a
  reason for `test` and `run`). An incompatible target requested
  explicitly is configured, its TargetConfigured aborted `ANALYSIS_FAILURE`
  only beside an execution phase (not under `--nobuild`).
* **Kept native** (`bazel-rs: <error>`): native limitations (`… not
  implemented in the native profile`, the explicit-module profile's limits,
  internal errors, host budgets: native's own words in an event's first
  line, never a rule's fail() text below a traceback's,
  crate::failure_console::native_report), failures with an exit path of their own
  (module resolution, the main repository mapping, a recorded exit code,
  `fetch TARGET...`), and an analysis failure that names no target: a
  target platform that fails to resolve (genuine's
  InvalidConfigurationException, exit 2: `--platforms=//p:missing`,
  captured; `--host_platform` not).

A BUILD or `.bzl` file with a syntax error prints Bazel's errors, each at
its line and column, and Bazel's follow-up lines (`no such target …`,
`package contains errors: …`, `error loading package 'P': compilation of
module 'P/defs.bzl' failed`), for `build` and `query` (B107,
docs/STARLARK_VENDOR.md "Syntax errors"). Through every pattern form
(B110; genuine capture tests/fixtures/syntax_errors, `build`, `test` and
`query` of `//pkg:all`, `//pkg:x` and `//pkg/...` with and without
`--keep_going`): a package whose BUILD file does not compile reports
`package contains errors: PKG: FIRST ERROR` (a wildcard over its directory
`package contains errors: PKG` first) and fails the pattern with `Error
evaluating 'P': error loading package 'PKG': Package 'PKG' contains
errors` — no `while parsing 'P':` prefix, which belongs to a `:all`
pattern's own message after a loaded `.bzl` file's errors (`while parsing
'//pkg:all': error loading package 'pkg': compilation of module …
failed`); a package of a directory pattern that fails to load says
`error loading package under directory 'DIR': …`, DIR the pattern's
directory (RecursivePackageProviderBackedTargetPatternResolver:227: `''`
for `//...`, `n_nested` for a failing `n_nested/sub`); `query` of a
directory with a package with errors fails with `Error evaluating '…'`
(exit 7); a package whose `load()` fails is a missing package to `query`
too (`error loading package 'P': cannot load …`, skipped under
`--keep_going`, exit 3/7; genuine tests/fixtures/package_errors).
A file nested deeper than the parser follows reports Bazel's `internal
error: stack overflow in Starlark parser…` with the same follow-up lines
(B109, docs/STARLARK_VENDOR.md "Deep nesting"). Declared: genuine `test`
prints the failed pattern's `Skipping` line in some runs only (Skymeld's
scheduling; natively always).

A test whose dependency failed to build — a `data` dependency's action, a
runfiles-only dependency's, a dependency's dependency's — is `FAILED TO
BUILD` (B108; genuine capture tests/fixtures/test_dep_failure,
tests/test_dep_failure.rs): the scheduler records which failed action kept
each action from running (`KeepGoingOutcome::blocked`), a requested target
whose completion needed such an action failed to build
(`BuildSummary::failed_to_build`); the other tests the failure stopped are
`NO STATUS` (`Executed 0 out of 3 tests: 1 fails to build and 2 were
skipped.`). Its TargetComplete fails with the failed action's failure
detail and it posts no TestSummary (docs/BEP.md "Failed builds").
Declared: without `--keep_going`, of two tests sharing the failing
dependency genuine marks one (a race, the capture's `t_share2`), native
both; the internal process counts genuine's interruption leaves.

The same capture pinned three `--keep_going` details (docs/KEEP_GOING.md):
a missing dependency is a loading error, a cycle is the target's own, and
a build whose every target failed still counts the workspace status
action. The analysis snapshot saves nothing more: a failed planning was
and is never saved, a target pattern phase failure ends its scope failed.

Declared differences (tests/fatal_console.rs compares around them):

* Starlark texts: the tracebacks of rule implementations (`analysis of L:
  Traceback …`, so no ConfiguredTargetFunction event; genuine: `LOC: in
  KIND rule L: \nTraceback … Error in fail: …`) and of macros (syntax
  errors are genuine's since B107, docs/STARLARK_VENDOR.md "Syntax
  errors").
* A package whose BUILD file fails while it runs (a fail(), an unknown
  name): native reports its error as the pattern's; genuine reports the
  error event, then `no such target` (a target the file did not declare
  before the error) or `Error evaluating 'P': error loading package 'PKG':
  Package 'PKG' contains errors` for the pattern (docs/KEEP_GOING.md; a
  BUILD file that does not compile reports this since B107); a label twice
  in an attribute after a select() is such a package error in genuine, an
  analysis error natively.
* A missing `--platforms` target: native keeps its fatal report, exit 1
  (genuine: exit 2, `INFO: 0 processes.`, the completion).
* Process counts of the internal actions genuine ran before the failure
  interrupted it (`test`/`run` of a target with runfiles and a missing
  input: 5 against 1), and a runfiles tree's internal count (6 against 4).
* The `    currently loading: P` line under `--nobuild`'s `Loading:` bar,
  and the number of Skymeld's empty progress lines (one per `Analyzing:`
  line: the analysis's duration).
* Build events: the root-cause ids genuine aborts (`configuredLabel`,
  `unconfiguredLabel`), a `--keep_going` pattern failure's aborted Pattern
  (native: expanded), the TargetConfigured and TargetComplete events of
  missing inputs.
* Which other requested targets genuine's Skymeld finished analyzing
  before the failure is a race: native counts all of them configured, where
  genuine was still analyzing a test target (`test_two_impl_fail`: no
  `Target //:pass_test failed to build`, its TargetConfigured aborted).
* A lockfile that cannot be written: native warns (`WARNING: Error while
  updating MODULE.bazel.lock file: …`) after the completion and the
  command's tail, where genuine's BazelLockFileModule.afterCommand runs;
  genuine only logs it (java.log), printing nothing.
* `--color=yes` without a terminal: native colors no event line (the bar
  is colored) and does not reset the attributes at the end.
* Successful commands keep their console: an empty build counts no
  workspace status action (genuine: `1 process: 1 internal.`), `cquery`
  prints no build summary; `cquery --keep_going` is unsupported.

## When it runs

`build`, `test` and `run` only (not `query`, `mod`, `info`), and only when
* `--curses=auto` (the default) and stdout and stderr are both a terminal with
  a real `TERM` (Bazel's client `--isatty`, IsStandardTerminal: not `dumb`,
  not emacs) and `CI` is unset (or `false`/`0`), or `--curses=yes`;
* not `--curses=no`, `--noshow_progress`, the startup option `--quiet`
  (UiVerbosity.QUIET: UiEventHandler.addProgressBar shows no progress bar), or
  `BAZEL_RS_PROGRESS=0`/`off` — these win over `--curses=yes`.

Off, nothing of the display runs; the plain lines below print instead,
unless `--noshow_progress`, the startup option `--quiet` or
`BAZEL_RS_PROGRESS=0` — then nothing of either runs: the engine hooks only
bump relaxed atomic counters (for the `INFO:` lines above), and the output
is byte for byte the plain one (tests/progress_ui.rs checks it on a
pseudo-terminal with `--curses=no`, `--noshow_progress` and `CI`). Tests and
A/B comparisons that compare whole stderr streams normalize the `INFO:
Elapsed time:` value (tests/support/console.rs); the test suite
(`.cargo/config.toml`) and scripts/ab_bench.py set `BAZEL_RS_PROGRESS=0`, as
the plain lines follow the clock.

UI options (UiOptions.java; before, they were rejected as unsupported):
`--curses=yes|no|auto`, `--color=yes|no|auto`, `--[no]show_progress`,
`--show_progress_rate_limit=<seconds>` (default 0.2, never below 0.1),
`--[no]progress_in_terminal_title` (the status line in the title),
`--ui_actions_shown=N` (`--experimental_ui_actions_shown`). They are left
out of the analysis snapshot key (`snapshot::key::EXCLUDED`).

## Without a terminal

When the display does not run — stderr or stdout is not a terminal (a pipe,
a file, a wrapper that tees stderr), `--curses=no`, `CI` — `build`, `test`
and `run` print Bazel's progress bar one plain line at a time on stderr, as
genuine Bazel does without cursor control (UiEventHandler with
`cursorControl` false: `writeProgressBar(…, shortVersion = true)`; genuine
captures in tests/fixtures/progress_lines, tests/progress_lines.rs). Bazel
has no CI rule of its own: its non-curses output in CI is this one.

```
Computing main repo mapping: 
Loading: 
Loading: 0 packages loaded
WARNING: The target pattern '//:all' is ambiguous: …
Analyzing: target //:all (1 packages loaded, 0 targets configured)
Analyzing: target //:all (22 packages loaded, 26 targets configured)

INFO: Analyzed target //:all (22 packages loaded, 26 targets configured).
INFO: Found 1 target...
[23 / 27] Executing genrule //:slow0; 1s processwrapper-sandbox ... (3 actions running)
[24 / 27] Executing genrule //:slow1; 2s processwrapper-sandbox ... (3 actions running)
[25 / 27] Executing genrule //:slow2; 3s processwrapper-sandbox ... (2 actions running)
Target //:all up-to-date:
…
```

* **When.** A phase start prints at once, whatever the rate
  (ignoreRefreshLimitOnce): `Computing main repo mapping: ` when the command
  starts, `Loading: ` and `Loading: N packages loaded` when target patterns
  are evaluated, `Analyzing: …` when analysis starts. The next analysis line
  also ignores the rate, followed by an empty line (Skymeld's
  ANALYSIS_AND_EXECUTION state once the execution progress receiver is
  announced), at the latest just before `INFO: Analyzed …`. After that, at
  most one line per `max(--show_progress_rate_limit, 1s)`
  (NO_CURSES_MINIMAL_PROGRESS_RATE_LIMIT), only when something happened —
  no time-based refresh: an event that starts something (a package, a
  configured target, an action starting or starting its spawn, a fetch in
  flight) prints at once if the rate allows, a completion waits for the
  update thread's next wake (every rate interval from the start;
  refreshSoon). The inactivity watchdog (ActionExecutionInactivityWatchdog)
  adds a line when no action completed for 11 s, then 30 s more, then
  every 60 s: a single long action shows `…; 1s …` and `…; 11s …`. No line
  after analysis while nothing runs, none once the command prints its
  results.
* **What.** `STATUS: MESSAGE` (writeBaseProgress); analysis counts as
  AnalysisProgressReceiver says them (`N targets configured`, `, N aspect
  applications`), `target //x` for one requested target else `N targets`.
  Execution: `[done / total]` (thousands separators; the test actions
  count), `N / M tests[, F failed];` once a test completed, then the oldest
  running action — else the oldest one — by its progress message
  (AbstractAction.getProgressMessage, crate::action_console::describe:
  `Executing genrule //x`, `Compiling a.cc`, `Testing //x:t`), `[Prepa] `
  before its spawn started, `; Ns STRATEGY` once it did (the time alone past
  3 s), never cut; with several, ` ... (N actions running)` or ` ... (N
  actions, R running)`. No `Fetching …` lines (the short bar has none: a
  fetch only repeats the phase's line every rate interval). The leads are
  green with `--color=yes` (or `auto` on a terminal with `--curses=no`).
* **Where.** Through the diagnostics stream (crate::snapshot::diag): never
  part of an analysis snapshot's window, so a hit replays exactly what it
  replayed before. A line written while planning's stderr is captured
  first lets the capture forward the whole lines it holds (bounded,
  crate::snapshot::capture::settle), so it keeps its place after them. An
  analysis snapshot hit prints no `Analyzing:` line (nothing is analyzed).
* **Without an execution phase** (`--nobuild`, `fetch TARGET...`) Bazel does
  not merge analysis and execution (SkymeldModule
  .determineIfMergingAnalysisExecution) and its UI is UiStateTracker, not
  SkymeldUiStateTracker: the analysis prints its one `Analyzing:` line, no
  second one and no empty line before `INFO: Analyzed …` (genuine capture
  tests/fixtures/bep_failed_line, `nobuild_ok_*`).
* **The completion bar.** With a build event file (or service) open, the
  build's completion line is followed by the bar once more: `FAILED: `,
  `INFO: `, or under UiStateTracker an empty line (`Loading: N packages
  loaded` when the analysis never completed); docs/BEP.md "The completion
  bar".
* **Off** with `--noshow_progress`, the startup option `--quiet` or
  `BAZEL_RS_PROGRESS=0`; `query`, `cquery`, `fetch`, `mod` and the other
  commands print none (genuine `query` prints `Loading:` lines: a declared
  difference).
* **Cost.** The hooks of the display (relaxed atomics, the running-action
  slots, whose description is the progress message here); one thread
  sampling them every 50 ms.

## How

* **One owner of the terminal.** `progress::start` saves the terminal
  (a duplicate of fd 2), then redirects fd 2 — and fd 1 when it is the same
  terminal, so stdout keeps its place — into a pipe. The `progress` thread
  reads the pipe and forwards whole lines: erase the status area
  (`\r`, cursor up, `ESC[J`), write the lines, draw the area again, in one
  `write`. Every printer is covered by construction: `eprintln!`, Starlark
  `print`, child processes that inherited the descriptor, the diagnostics
  stream. A partial line waits for its newline at most 0.5 s (or 64 KiB),
  then goes out as it is and the area stays hidden until a line ends.
* **Refresh.** At most every `--show_progress_rate_limit` the thread samples
  the counters and redraws the area in place (line by line with `ESC[K`, no
  blank frame); an identical frame is not written. Forwarded output redraws
  it with a fresh sample.
* **No cost on hot paths.** Counters are relaxed atomics (packages committed,
  targets configured, actions done, tests). A running action holds one of 64
  slots, claimed with a compare-and-swap, its description (mnemonic and
  primary output, at most 192 bytes) written under a sequence lock that the
  sampler reads without blocking; the strategy is one atomic store when the
  spawn starts. No lock and no allocation per action. Fetches and downloads
  (rare) register in a mutexed list; a download adds its bytes to an atomic.
* **The analysis snapshot.** Its capture of planning's stderr
  (crate::snapshot::capture) nests inside: the capture's "original stderr" is
  the display's pipe, the status area is written to the saved terminal and
  never to fd 2, and the `INFO:` lines go through the diagnostics stream
  (crate::snapshot::diag) — none of it can enter a snapshot window, and a hit
  replays exactly what it replayed before.
* **The end.** Every exit path of the CLI (`exit`, the end of `main`, a panic
  unwinding out of `main`, the memory watchdog's exit, a strict verify
  mismatch, and `run` before it executes its target) calls
  `progress::finish`/`abandon`: restore fd 1 and 2, let the thread forward
  what is still in the pipe (bounded), erase the area, print the summary. A
  process that still holds the pipe (a lingering child) is forwarded
  directly afterwards. SIGINT, SIGTERM and SIGHUP erase the area from the
  signal handler (one `write`), then end the process by the same signal, as
  before. The cursor is never hidden, so nothing needs restoring.

## Overhead

Measured on ~/code with the release binary, on a pseudo-terminal (display
on) and with `--curses=no` on the same pseudo-terminal (off); see the
progress-ui worker report for the numbers. The display costs one thread
waking at most 5 times a second and a few hundred bytes per refresh.
