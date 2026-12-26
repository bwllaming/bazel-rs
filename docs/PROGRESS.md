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
  `--keep_going`; without the completion line); another failure ends with
  its own `ERROR:` lines; the display prints them for every exit. The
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
