# rc-file evaluation (N31)

`bazel-rs` evaluates rc files like Bazel 9.3.0 for `build`, `query` and `mod`.
`version`, `help` and `capabilities` are native-only and read no rc files.
Implementation: `src/bazelrc.rs` (client and server halves), the call sites in
`src/main.rs`, and the per-command option data in `src/command_options.rs`.
Pinned source: `/tmp/opencode/bazel-9.3-reference` (e89755b). Client paths below
are relative to `src/main/cpp/`, server paths to
`src/main/java/com/google/devtools/build/lib/`.

## Client: startup options and rc files

Native-only `--native-lockfile=workspace|readonly|/absolute/path` is also accepted
before the command, like the native `--cache-dir=PATH` control. It remains
CLI-only, not a genuine Bazel startup option and never allowed in rc files.
Command-level values override the startup default; see
[lockfile isolation](REGISTRY_LOCKFILE.md#native-only---native-lockfileworkspacereadonlyabsolutepath).

* **Command line split** (`option_processor.cc:80-172`). The leading `-`
  arguments, up to the command, are startup options. Bazel's nullary and unary
  startup flags (`startup_options.cc:121-166`, `bazel_startup_options.cc:29-39`)
  are recognized; `--bazelrc VALUE` becomes `--bazelrc=VALUE`. Unknown flags,
  values given to nullary flags and missing unary values fail with Bazel's texts.
  The native-only `--cache-dir=PATH` and the native `--version` command are
  still accepted.
* **Modelled startup options**: `--[no]system_rc`, `--[no]workspace_rc`,
  `--[no]home_rc`, `--[no]ignore_all_rc_files`, `--[no]quiet`
  ([`STARTUP_QUIET.md`](STARTUP_QUIET.md)), `--[no]batch` ("Batch mode"
  below), `--bazelrc`, `--output_base`,
  `--[no]experimental_remote_repo_contents_cache`,
  `--[no]autodetect_server_javabase` ("Server JVM options" below), and,
  accepted without effect, `--host_jvm_args` (but
  `-DBAZEL_TRACK_SOURCE_DIRECTORIES=0`) and `--[no]windows_enable_symlinks`
  ([`RC_OPTIONS.md`](RC_OPTIONS.md), "Options of the OSS corpus"). Any other valid
  startup option fails explicitly, also when it comes from a `startup` or
  `startup:linux` rc line (the error names the rc file:line).
* **rc file order** (`option_processor.cc:374-490`): `/etc/bazel.bazelrc`,
  `%workspace%/.bazelrc`, `$HOME/.bazelrc`, the comma-separated `$BAZELRC` files,
  then the `--bazelrc` values in order. Values after `--bazelrc=/dev/null` are
  ignored (`blaze_util.cc:82-114`). `$BAZELRC` and `--bazelrc` files must be
  readable (`Error: Unable to read .bazelrc file '…'.`). Files are deduplicated
  by canonical path (nonexistent ones drop out), and Bazel's
  `Duplicate rc file: …` warnings (`:307-340`) and the
  `The following rc files are no longer being read…` warning (`:203-243`,
  `:342-354`, `:467-487`) are printed.
* **Parsing** (`rc_file.cc:85-249`). `\` line continuations are removed first
  (also inside comments). Then each line is whitespace-stripped and tokenized
  with quotes, `\` escapes and `#` comments (`util/strings.cc:181-242`). The
  first word is the command key (`build`, `build:NAME`, `common`, `always`,
  `startup`…). `import`, `try-import` and `try-import-if-bazel-version OP VERSION`
  (evaluated against 9.3.0 with SemVer semantics, `sem_ver.cc`) handle
  `%workspace%/` paths, missing optional imports, loop detection and the
  invalid-declaration or condition errors, all with Bazel's texts. A line without
  options defines nothing, so `build:x` alone leaves config `x` undefined. Every
  option keeps the physical line of its first byte.
* `--ignore_all_rc_files` warns about ignored `--bazelrc`/explicit `--*_rc`
  values (`bazel_startup_options.cc:56-77`).

### Batch mode

`--[no]batch` (StartupOptions.batch, `startup_options.cc:120`; the last value
wins, `startup` rc lines included) selects whether genuine's client starts a
server or execs the server JVM for this one command (`blaze.cc:752-806`).
bazel-rs never runs a server, so the command does what it does without the
option, but for what genuine 9.3.1 does differently in batch mode (capture:
`tests/fixtures/startup_batch/`, replayed by `tests/startup_batch.rs`):

* In batch mode the JVM's stderr is the console, and the server JVM always
  gets `-Xverify:none` (`blaze.cc:392`), which the bundled JDK reports:
  `OpenJDK 64-Bit Server VM warning: Options -Xverify:none and -noverify were
  deprecated in JDK 13 and will likely be removed in a future release.`
  bazel-rs prints this line where genuine does: after the client's own
  messages (the `--ignore_all_rc_files` warnings above, rc-file warnings),
  before anything else the command prints, `--quiet` or not. A failure of
  the client (an unknown or unsupported startup option, an unreadable rc
  file) comes before it and prints no such line. Genuine has no deprecation
  warning of its own for `--batch`.
* `--quiet` stops at the client: the batch server prints everything
  (the client sends `--quiet` only with a request to a running server,
  `blaze.cc:2041`), so `--batch --quiet` prints like a loud command, except
  for the client's own warnings, which `--quiet` still drops.
* `run` (and `run` of a test): the batch server runs the target itself
  (BlazeRuntime.batchMain, `BlazeRuntime.java:1137-1180`) and runs every
  request it gets, so `--norun` runs the target too, after `Runnable command
  line`; and RunCommand puts the whole client environment over the run
  environment (`RunCommand.java:299-308`): a client value wins over
  `--run_env` and the target's RunEnvironmentInfo, and a cleared variable
  the client has (`RUNFILES_DIR`, `--run_env==NAME`) is back. The build event
  protocol's exec request carries that environment. `--script_path` is
  unchanged (its script holds the run environment in both modes). bazel-rs
  still replaces itself with the target (genuine's batch server waits for
  it as a child).
* `shutdown` in batch mode first prints RunBatchMode's warning
  (`blaze.cc:776-784`; a client message, dropped by `--quiet`):
  `WARNING: Running command "shutdown" in batch mode.  Batch mode is
  triggered` / `when not running Bazel within a workspace. …`.
* `version`, `help`, `canonicalize-flags` and `dump`, which bazel-rs answers
  before reading rc files, print the line when the command line's
  `--[no]batch` says batch (a `startup --batch` rc line does not reach them).
  Their stdout stays bazel-rs's own.
* Not modelled (client lifecycle messages, like `Starting local Bazel
  server…`): `Extracting Bazel installation...`, the `Running Bazel server
  needs to be killed` warning when a server of the output base runs with
  other startup options, and the batch mode genuine implies for `version`
  and `help` outside a workspace.
* `--[no]batch` is no part of the analysis snapshot key (like `--[no]quiet`,
  docs/ANALYSIS_SNAPSHOT.md): a hit replays filtered by the command's own
  verbosity.

### Server JVM options

`--[no]autodetect_server_javabase` (StartupOptions.autodetect_server_javabase,
`startup_options.cc:75, 129-130`; default on, the last value wins, `startup`
rc lines included) lets genuine's client fall back to a system JDK when it has
no bundled or `--server_javabase` one (`startup_options.cc:458-487`). The
9.3.1 release always has its bundled JDK, so the option changes no build and
no output; bazel-rs, which has no JVM, accepts it (receipt:
`tests/fixtures/startup_javabase/`, replayed by `tests/startup_javabase.rs`).
Its one console effect is modelled: with autodetection on, GetServerExeArgs
hands the server the system JDK (`--default_system_javabase`,
`blaze.cc:515-517`), and GetSystemJavabase (`blaze_util_linux.cc:132-159`)
warns when `JAVA_HOME` is set (non-empty) but `$JAVA_HOME/bin/javac` is not
executable (`access(X_OK)`; a relative value is relative to the working
directory):

```
WARNING: Ignoring JAVA_HOME, because it must point to a JDK, not a JRE.
```

* It is a client message: after the startup option warnings (the ignored
  `--bazelrc` one), before the batch `shutdown` warning and the batch JVM
  line, dropped by `--quiet` (the batch server's loudness does not reach it).
  A startup option error comes first and prints no such line.
* Every command prints it (`version`, `help` and `query` too, batch or
  not), except a server-mode `shutdown`: genuine checks only when a server
  runs (`blaze.cc:1542-1548`), which natively never does.
* `version`, `help`, `canonicalize-flags` and `dump` answer before the rc
  files are read (see "Batch mode"): the command line's
  `--[no]autodetect_server_javabase` and `--[no]quiet` decide, so a
  `startup --noautodetect_server_javabase` rc line does not silence their
  warning (genuine's does).
* Not modelled: changing the value restarts a genuine server
  (`--default_system_javabase` is one of its arguments), with the `needs to
  be killed` warning of "Batch mode"; a relative `JAVA_HOME` that does name a
  JDK crashes genuine's server (`Paths must be absolute`, exit 37), while
  bazel-rs prints nothing.

## Server: groups, `--config` and notes

* **Structuring** (`runtime/BlazeOptionHandler.java:663-742`). Options are
  chunked per rc file. Unknown command names produce
  `while reading option defaults file '…': invalid command name '…'.` warnings.
  `--flag_alias` is restricted to `build`/`common`/`always`.
* **Groups** (`:199-251`, `:607-621`): `always`, `common`, then the command.
  `build`, `query` and `mod` inherit from no other command; `run` (N23f)
  inherits `build` (groups `always`, `common`, `build`, `run`;
  RunCommand's `inheritsOptionsFrom`). For `common` filtering `run` uses the
  option data's "other commands" bit, which also covers other non-build
  commands' options (an over-approximation). `common` options that
  the current command does not have, but some other Bazel 9.3 command does, are
  ignored and reported in the `Ignored as unsupported by '…'` note. Options
  unknown to every command are errors. The per-command option data comes from
  genuine Bazel's `help flags-as-proto`
  (`scripts/extract_command_options.py`). `always` options are never ignored.
* **`--config`** (`runtime/ConfigExpander.java:90-303`). Definitions are read from
  `always:NAME`, `common:NAME` and `<command>:NAME` in that order, rc order within
  each. Recursive configs expand in place. The cycle,
  `--config value`-in-a-definition and
  `Config value 'NAME' is not defined in any .rc file` errors, and the
  repeated-config and long-chain warnings, are Bazel's.
  `--enable_platform_specific_config` expands `linux`. Expanded options take the
  priority of their `--config` (`common/options/OptionsParserImpl.java:611-620`),
  so a later command-line option overrides an earlier `--config` and vice versa.
* **Order**. Errors are reported in Bazel's parse order: rc chunks, then the
  command line, then each expansion. Values are applied in priority order.
  Residue (targets, `mod` subcommands) is collected in parse-call order, so rc
  files can name targets. Starlark flags (`--//pkg:flag`, `--@repo//…`) from rc
  files reach the build-setting parser like command-line ones.
* **Notes**. `--announce_rc` prints the rc notes after the stored warnings. On an
  option error with an invalid argument (`ARG :: …`), the notes containing `ARG`
  are printed first (`runtime/BlazeCommandDispatcher.java:923-948`). `build` in a
  `MODULE.bazel` workspace defers `Unrecognized option` errors, without notes, to
  its second parsing round (`:738-755`, `:1022`).

## Native boundary

After expansion every option goes through the existing native parsers
(`src/main.rs` `NativeOptions`, `crate::configuration`, `crate::module_cli`).
Options those parsers do not model fail explicitly, for example:

    unsupported option "--binary_path=…" from rc file /ws/.bazelrc:3 ('build' options); options are never silently ignored
    unsupported option --sandbox_add_mount_pair from rc file /ws/.bazelrc:1 (config definition 'build:cross'): only identity mounts of an absolute path (PATH or PATH:PATH) are modelled …

The options of real rc files (`--repo_env`, `--attempt_to_print_relative_paths`,
`--incompatible_strict_action_env`, the Apple SDK versions, test, remote and
sandbox options, …) are modelled or fail explicitly as described in
[RC_OPTIONS.md](RC_OPTIONS.md) (N40). The value of `--repo_env` is never echoed
in errors.

Deliberate differences from Bazel:

* **Native-only options in rc files.** `--experimental-builtin-modules[=BOOL]`
  and `--cache-dir=PATH` (also as a `startup` line) are not Bazel options.
  Genuine Bazel reports them as unrecognized in an rc file, so native rejects
  them there too: `native-only option NAME from rc file FILE:LINE … is not a
  Bazel option and is rejected in rc files …; pass it on the command line`.
  Command-line use is unchanged. (The built-in modules are the default, so
  the switch only matters as `--experimental-builtin-modules=false`;
  docs/BUILTIN_MODULES.md.)
* **Redacted environment values in rc notes.** Bazel echoes rc arguments
  verbatim in `--announce_rc` and early-exit notes. Native shows the values of
  `--repo_env`, `--action_env`, `--host_action_env` and `--test_env` as
  `--repo_env=KEY=<redacted>`, also in the split `--repo_env KEY=VALUE` form.
  A bare `KEY`, which inherits from the environment, is shown as is. This keeps
  the native rule that such values are never printed.

Other known divergences:

* Exit codes are always 1, not Bazel's 2/7/37.
* Error lines are prefixed `bazel-rs: ` instead of `ERROR: ` or the client's log
  format.
* `--terminal_columns` in the client note comes from `$COLUMNS` or 80, because
  this crate forbids the `TIOCGWINSZ` ioctl.
* When an rc file is read twice, Bazel's chunk merging depends on its hash-map
  order. Native keeps the per-command order, which is the only order that
  affects option values.

The system rc path `/etc/bazel.bazelrc` is read but cannot be exercised in the
paired capture without root.

## Evidence

* Rust tests: `src/bazelrc.rs` unit tests and `tests/bazelrc.rs`.
* Per-command option data. `src/command_options.rs` records the genuine
  binary's SHA-256 (`d302d22e…f80eb8`) and the SHA-256 of its
  `help flags-as-proto` output (`42691ca1…fdfe5c0`) in its header. Regenerate
  it with:

      python3 scripts/extract_command_options.py \
        --bazel /home/coder/bazel/.direnv/reference/bazel-9.3.0-linux-x86_64 \
        --scratch /tmp/opencode > src/command_options.rs

  The script runs the binary with `--batch`, `--ignore_all_rc_files`, and a
  private HOME and output user root, all removed afterwards. It refuses to
  generate if the binary's or the output's SHA-256 differs from the pinned one.
  `--from-base64 FILE` regenerates from a saved output with the same check.
* Paired capture: `artifacts/bazelrc-capture.py`, which compares native and genuine
  Bazel 9.3.0 in fresh scratch workspaces with a private HOME. Its tracked
  receipt is `tests/fixtures/bazelrc/reference_receipt.json`, which no test
  reads. The receipt also records a native-only probe of the real `~/code` rc
  files. That probe ran without `BAZELRC`. Per the comment in
  `~/code/.bazelrc.coder`, `~/code`'s `.envrc` points `BAZELRC` at
  `.bazelrc.coder` when `CODER=true`; this work never sources that `.envrc`.
  Under direnv, Bazel and native therefore also read `.bazelrc.coder` (its
  `common --repo_env=…` lines) after the workspace rc. The first failure is
  unchanged, because the workspace rc's `common` options come first. It stopped at the first unmodelled option:
  `--credential_helper=…` from `/home/coder/code/.bazelrc:2` (`'common'`
  options), for both `build` and `query`. With N40 ([RC_OPTIONS.md](RC_OPTIONS.md)),
  N41 ([REMOTE_CACHE.md](REMOTE_CACHE.md): `--remote_cache`, `--credential_helper`)
  and N42 ([ACTION_ENV.md](ACTION_ENV.md): `--incompatible_strict_action_env`)
  those lines are modelled; for the remaining stops see [RC_OPTIONS.md](RC_OPTIONS.md).
