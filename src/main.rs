use bazel_rs::{bazelrc, engine::Engine, test_runner::label_print, workspace};
use std::path::{Path, PathBuf};
use std::sync::Arc;

// The process-wide Rust allocator: jemalloc (feature "jemalloc", on by
// default; docs/DEVELOPMENT.md "Global allocator"). No `unsafe` here: the GlobalAlloc impl
// lives in tikv-jemallocator, so unsafe_code stays "deny" (its one exception
// is the arena binding, src/alloc_arena.rs).
/// This file's `eprintln!`: an event line (`ERROR: `, `WARNING: `, `INFO: `,
/// …) gets the `--show_timestamps` prefix (crate::ui::event_line); every
/// line is one write.
macro_rules! eprintln {
    () => {
        bazel_rs::ui::eprint_line("")
    };
    ($($arg:tt)*) => {
        bazel_rs::ui::eprint_event(&::std::format!($($arg)*))
    };
}

#[cfg(feature = "jemalloc")]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

const HELP: &str = "bazel-rs — experimental native build engine (NOT full Bazel parity)

Usage:
  bazel-rs [STARTUP...] [--cache-dir=PATH] query [QUERY-OPTION...] EXPRESSION
  bazel-rs [STARTUP...] [--cache-dir=PATH] cquery [BUILD/QUERY OPTIONS...] EXPRESSION
  bazel-rs [STARTUP...] [--cache-dir=PATH] config --output=json --dump_all
  bazel-rs [STARTUP...] [--cache-dir=PATH] build [--jobs=N] [CONFIG...] TARGET...
  bazel-rs [STARTUP...] [--cache-dir=PATH] run [BUILD OPTIONS...] [RUN OPTIONS...] TARGET [-- ARGS...]
  bazel-rs [STARTUP...] [--cache-dir=PATH] test [BUILD OPTIONS...] [TEST OPTIONS...] TARGET...
  bazel-rs [STARTUP...] [--cache-dir=PATH] info [BUILD OPTIONS...] [--show_make_env] [KEY...]
  bazel-rs [STARTUP...] [--cache-dir=PATH] fetch [BUILD OPTIONS...] [TARGET... | --repo=@NAME... | --all | --configure] [--force]
  bazel-rs [STARTUP...] [--cache-dir=PATH] clean [--expunge] [--async | --expunge_async]
  bazel-rs [STARTUP...] shutdown [--iff_heap_size_greater_than=N]
  bazel-rs [STARTUP...] [--cache-dir=PATH] gc [--dry_run] [GC OPTIONS...]
  bazel-rs [STARTUP...] [--cache-dir=PATH] mod SUBCOMMAND [MOD OPTIONS...] [ARG...]
  bazel-rs [STARTUP...] canonicalize-flags [--for_command=COMMAND] -- FLAG...
  bazel-rs version | --version | capabilities | help [COMMAND|startup_options|target-syntax|info-keys|native]

Cache garbage collection (docs/CACHE_GC.md): every command ends with a bounded collection when
  the last one is --experimental_disk_cache_gc_idle_delay (default 1h) old and no other bazel-rs
  process uses the cache: entries unused for --experimental_disk_cache_gc_max_age (default 60d),
  repository trees unused for --repo_contents_cache_gc_max_age (default 14d), least recently used
  entries over --experimental_disk_cache_gc_max_size (default 10% of free disk, 10-64 GiB; 0: off),
  abandoned temporaries and deleted worktrees' state. `gc` collects now and reports;
  BAZEL_RS_CACHE_GC=off disables the automatic collection.
Startup: --[no]system_rc --[no]workspace_rc --[no]home_rc --[no]ignore_all_rc_files
  --[no]quiet (only errors and command output; docs/STARTUP_QUIET.md)
  --bazelrc=FILE --output_base=PATH; rc files are evaluated like Bazel 9.3 (--config, common/always,
  --announce_rc; docs/BAZELRC.md); unmodelled rc options fail naming file:line.
Patterns: //..., //package/..., //package:all, //package:*, //package:target, :target
Query: the Bazel 9.3 query language (deps, rdeps, allpaths, somepath, attr, filter,
  kind, labels, tests, buildfiles, loadfiles, siblings, some, visible, set, let,
  same_pkg_direct_rdeps, executables, union/+, intersect/^, except/-) with
  --output=label|label_kind|build|package|location|minrank|maxrank|graph,
  --order_output, --[no]implicit_deps, --[no]tool_deps, --[no]keep_going (docs/QUERY.md).
Cquery: configured/provider analysis without actions or workspace status; label,
  label_kind, proto, streamed_proto, jsonproto, textproto, starlark, files, graph;
  --transitions, --output_file, --universe_scope, deps/rdeps/kind/filter/attr/labels/
  some/set/let/config and set algebra. Config lists, shows and diffs the last
  successful cquery's native configurations (docs/CQUERY.md, docs/CQUERY_OUTPUT.md).
Info: the Bazel 9.3 items (bazel-bin, execution_root, output_base, ...) mapped to the
  native layout; built outputs are linked below <state>/execroot/_main, <state> the
  workspace's state directory (the output base, see Cache below; docs/INFO.md).
Fetch: materializes repositories like a build would (docs/COMMANDS.md): the repositories
  the targets' loading and analysis need (build --nobuild), the named --repo=@apparent /
  @@canonical ones, or every repository (--all, the default) / every configure=True one
  (--configure); --force executes their repository rules again.
Clean: deletes this workspace's output tree and per-workspace state below
  <cache>/worktrees/<name>-<hash>/ (not the hidden lockfile); --expunge deletes that whole
  directory. The shared store (repositories, action cache, test results) is never touched.
  Shutdown: no server exists, so it does nothing (docs/COMMANDS.md).
Build options: --jobs=N or --jobs N (positive integer; default: available CPUs, max 32)
Memory ceiling: --memory-limit=<MB> (build/run/test/query) or BAZEL_RS_MAX_MEMORY_MB
  caps bazel-rs's own RSS (watchdog only, exit 33 = Bazel's OOM; no RLIMIT_AS, so
  child actions keep host limits); flag wins over env; unset = the smaller of
  16 GB and 50% of RAM. Prefer the env var: --memory-limit in a shared .bazelrc
  breaks genuine Bazel (docs/MEMORY.md).
Repository verify: --verify-repo-tampering forces full re-hash of warm
  repository publications (default: stat-fingerprint trust, Bazel's model;
  env BAZEL_RS_VERIFY_REPOS=full is equivalent).
Cache: --cache-dir=PATH, else <workspace>/bazel-rs-out; in a linked git worktree
  the main checkout's (<main>/bazel-rs-out: repositories, actions, test results
  are shared). Each workspace's own state (analysis snapshots, test result index,
  hidden lockfile, `run` of tests) is <cache>/worktrees/<name>-<hash>/
  (docs/WORKTREES.md). --output_base replaces this state directory, not the shared cache.
Digest memo: settled files' SHA-256 by path and stat key persist in
  <cache>/digests/v2.dmemo across commands; BAZEL_RS_DIGEST_MEMO=off bypasses
  it while set (its records stay); deleting <cache>/digests/ drops them
  (docs/DIGEST_MEMO.md).
Analysis snapshot (on by default): a build/test/run saves its analysis in
  <state>/snapshots/ (the workspace's state directory above) and skips loading
  and analysis while every recorded input is unchanged. BAZEL_RS_SNAPSHOT=off
  (or 0, false) turns it off: no lookup, no recording, nothing written.
  BAZEL_RS_SNAPSHOT=verify (when a stale result is suspected) also runs the full
  analysis on every hit, logs a difference to <state>/snapshots/verify.log and
  then executes the full analysis's plan; BAZEL_RS_SNAPSHOT_EXPLAIN=1 says why
  it missed or was not saved (docs/ANALYSIS_SNAPSHOT.md).
Runfiles (build/run): --[no]build_runfile_links, --[no]build_runfile_manifests,
  --enable_runfiles=auto|yes|no, --[no]incompatible_compact_repo_mapping_manifest
  (runfiles trees, MANIFEST and _repo_mapping like Bazel 9.3; docs/RUNFILES_TREES.md).
Run options: --script_path=PATH, --[no]run, --run_env=NAME[=VALUE]|=NAME, --[no]run_in_cwd,
  --[no]omit_run_args, --run_under=COMMAND-PREFIX, --shell_executable=PATH.
Configuration (build): -c/--compilation_mode, --[no]stamp, --strip, --[no]force_pic,
  --define NAME=VALUE, --platforms, --host_platform, Starlark build settings
  --//pkg:flag=VALUE / --[no]//pkg:bool_flag (docs/CONFIGURATION.md).
Repository options: --registry=URL (file/http/https, repeatable; default https://bcr.bazel.build/),
  --ignore_dev_dependency
  --repository_disable_download[=BOOL] blocks uncached archive/overlay/patch acquisition.
  Verified caches, registry metadata and Git execution are unaffected (not an offline mode).
Built-in modules: like Bazel 9.3, @bazel_tools and its MODULE closure are always injected
  (query/build/run/test). Native-only --experimental-builtin-modules=false selects the explicit-module
  profile (no @bazel_tools); --experimental-builtin-modules[=true] is the default (a no-op).
  mod: graph, deps, all_paths, path, explain, show_repo, show_extension, dump_repo_mapping,
  tidy with Bazel 9.3's options (docs/MOD_COMMAND.md).
Lockfile: --lockfile_mode=update (default)|refresh|error|off reads/writes MODULE.bazel.lock
  (registryFileHashes, selectedYankedVersions; moduleExtensions/facts entries computed,
  reused and written with Bazel's digests since N52; docs/REGISTRY_LOCKFILE.md).
  --allow_yanked_versions=MODULE@VERSION,... (repeatable).
  Native-only --native-lockfile=workspace|readonly|/abs/path: readonly never writes a lockfile
  Accepted before or after the command; last command value overrides last startup value.
  Requires '=' syntax; CLI only (never in .bazelrc), not a genuine Bazel startup flag.
  (the hidden one included); a path is a private lockfile read instead of (seeded from) the
  workspace one and written instead.
  Fast warm probes of real workspaces: --native-lockfile=/private/MODULE.bazel.lock.
External sources: local_path_override, registry local_path entries and verified archives.
Native rules: filegroup(name, srcs), genrule(name, srcs, outs, cmd)
Loading: local .bzl legacy macros, glob, package defaults and exports_files.
Analysis: custom rules/attributes/providers, declared files, write/run/run_shell actions.
No upstream fallback. Repository rules and module extensions have bounded native profiles.
Test: bazel-rs test [BUILD OPTIONS...] [TEST OPTIONS...] TARGET... (local TestRunnerAction semantics;
  docs/TEST_COMMAND.md); run also runs test targets; coverage (docs/COVERAGE.md). No complete repository/extension APIs, execution platforms,
remote execution, sandbox, SkyQuery or xml/proto query output yet.
Builds execute trusted shell commands locally; this is not a security sandbox.
";

fn run() -> Result<(), String> {
    let mut argv = std::env::args_os();
    let path_to_binary = argv
        .next()
        .map(|arg| arg.to_string_lossy().into_owned())
        .unwrap_or_default();
    let args = argv.collect::<Vec<_>>();
    let args = args
        .into_iter()
        .map(|arg| {
            arg.into_string()
                .map_err(|_| "command-line arguments must be valid UTF-8".to_owned())
        })
        .collect::<Result<Vec<_>, _>>()?;
    bazel_rs::perf_mark("main.start");
    // A malformed startup option is the client's BAD_ARGV (exit 2, like an
    // rc-file one: blaze.cc:1275).
    let mut line = bazelrc::split_command_line(args).map_err(bazel_rs::exit_code::command_line)?;
    // Genuine canonicalizes its output base (blaze.cc:1317); on macOS the
    // usual temporary roots are symlinks (/tmp, /var -> /private/...), which
    // the caches' no-symlink checks refuse (crate::platform).
    line.cache_dir = line.cache_dir.map(|dir| {
        bazel_rs::platform::canonical_root(Path::new(&dir))
            .display()
            .to_string()
    });
    let cache = line.cache_dir.clone().map(PathBuf::from);
    let command = line.command.clone().unwrap_or_else(|| "help".into());
    let rest = line.command_args.clone();
    // Commands genuine runs on its server that answer here, before the rc
    // files are read (the native `--version` is a client answer in both).
    if matches!(
        command.as_str(),
        "help" | "version" | "canonicalize-flags" | "dump"
    ) {
        batch_command_line(&line);
    }
    match command.as_str() {
        // HelpCommand (crate::help); the native notes are `help native`.
        "help" | "--help" | "-h" => match bazel_rs::help::render(&rest, HELP) {
            Ok(text) => {
                print!("{text}");
                return Ok(());
            }
            Err(error) => fail_with(2, &error),
        },
        // VersionCommand with --[no]gnu_format (VersionOptions): `PRODUCT
        // VERSION`, the version being `info release`'s.
        "version" if !rest.is_empty() => {
            let mut gnu = false;
            for arg in &rest {
                match bazel_rs::configuration::boolean_option(arg, "gnu_format") {
                    Some(Ok(value)) => gnu = value,
                    Some(Err(error)) => fail_with(2, &error),
                    // Other (common) options of `version` are not modelled;
                    // the argument is not echoed (it may be a --repo_env value).
                    None => {
                        return Err(
                            "unsupported version option: only --[no]gnu_format is modelled; options are never silently ignored"
                                .to_owned(),
                        );
                    }
                }
            }
            if gnu {
                println!(
                    "bazel {}+bazel-rs.{}",
                    bazel_rs::COMPATIBILITY_VERSION,
                    env!("CARGO_PKG_VERSION")
                );
            } else {
                println!(
                    "bazel-rs {} (experimental; compatibility target Bazel {})",
                    env!("CARGO_PKG_VERSION"),
                    bazel_rs::COMPATIBILITY_VERSION,
                );
            }
            return Ok(());
        }
        "version" | "--version" if rest.is_empty() => {
            println!(
                "bazel-rs {} (experimental; compatibility target Bazel {})",
                env!("CARGO_PKG_VERSION"),
                bazel_rs::COMPATIBILITY_VERSION,
            );
            return Ok(());
        }
        "capabilities" if rest.is_empty() => {
            println!("{}", include_str!("../docs/capabilities.json"));
            return Ok(());
        }
        "shutdown" => return shutdown_command(&line, &path_to_binary),
        // Hidden: the affected targets between two revisions
        // (docs/AFFECTED_TARGETS.md), a target-determinator replacement.
        "affected" => {
            let binary = std::env::current_exe().map_err(|e| e.to_string())?;
            let mut startup = line.startup_args.clone();
            if let Some(cache) = &line.cache_dir {
                let cache = Path::new(cache);
                let cache = if cache.is_absolute() {
                    cache.to_path_buf()
                } else {
                    std::env::current_dir()
                        .map_err(|e| e.to_string())?
                        .join(cache)
                };
                startup.insert(0, format!("--cache-dir={}", cache.display()));
            }
            let code = bazel_rs::affected::run(&binary, &startup, &rest)?;
            std::process::exit(code);
        }
        // CanonicalizeCommand (crate::canonicalize); rc options do not
        // reach the flags to canonicalize.
        "canonicalize-flags" => match bazel_rs::canonicalize::run(&rest) {
            Ok(text) => {
                print!("{text}");
                return Ok(());
            }
            Err(error) => fail_with(2, &error),
        },
        "query" | "cquery" | "aquery" | "config" | "build" | "mod" | "run" | "test"
        | "coverage" | "info" | "clean" | "fetch" | "gc" | "print_action" => {}
        // DumpCommand (crate::dump_command): the batch-like server state.
        "dump" => {
            let code = bazel_rs::dump_command::run(&rest, line.cache_dir.as_deref())?;
            bazel_rs::digest_memo::finish();
            exit(code);
        }
        "vendor" => {
            return Err(
                "the vendor command is not implemented in the native profile (Bazel 9.3 `vendor --vendor_dir=DIR` copies the fetched repositories into DIR for later builds to read); `bazel-rs fetch` materializes repositories into the shared repository store"
                    .to_owned(),
            );
        }
        // BlazeCommandDispatcher: a name that is no Bazel command at all
        // (`sync` was removed with WORKSPACE support) — exit 2.
        _ if !command.starts_with('-') && !bazelrc::is_bazel_command(&command) => {
            eprintln!("Command '{command}' not found. Try 'bazel-rs help'.");
            exit(2);
        }
        _ => {
            return Err(format!(
                "unsupported command or startup option {command:?}; run --help for the native subset"
            ));
        }
    }
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let root = workspace::workspace_root(&cwd)?;
    // BlazeOptionHandler.checkCwdInWorkspace (:173-181): a workspace found
    // inside an output base's execution root (its symlink forest links the
    // workspace's MODULE.bazel; `cd bazel-<workspace>`) is refused,
    // IN_OUTPUT_DIRECTORY (exit 2).
    if let Some(message) = bazel_rs::execroot::output_directory_error(&root) {
        eprintln!("ERROR: {message}");
        exit(2);
    }
    // `gc` applies the policy a `build` of this workspace would: its rc
    // options are build's.
    let rc_command = if command == "gc" {
        "build"
    } else {
        command.as_str()
    };
    // An rc file's or `--config`'s error is a command-line error (exit 2).
    let options = evaluate_rc(&line, rc_command, &cwd, &root, &path_to_binary)
        .map_err(bazel_rs::exit_code::command_line)?;
    // The pre-analysis span's parts (docs/EVALUATOR.md "Measured: the
    // pre-analysis span"): rc files and --config expanded.
    bazel_rs::perf_mark("startup.rc");
    // CoverageCommand extends TestCommand (runtime/commands/CoverageCommand.java):
    // the `test` command with `--collect_code_coverage` required and the
    // coverage timeouts as computed defaults (docs/COVERAGE.md); its rc
    // options are `coverage`'s (inheriting `test`'s, above).
    let coverage_command = command == "coverage";
    let command = if coverage_command {
        "test".to_owned()
    } else {
        command
    };
    // PrintActionCommand inherits BuildCommand's options; natively it is
    // an aquery of the requested targets (crate::print_action).
    let print_action = command == "print_action";
    let command = if print_action {
        PRINT_ACTION.store(true, std::sync::atomic::Ordering::Relaxed);
        "aquery".to_owned()
    } else {
        command
    };
    if command == "config" {
        return config_command(&line, &options, &cwd, &root);
    }
    if command == "info" {
        return info_command(&line, &options, &cwd, root);
    }
    if command == "gc" {
        return gc_command(&line, &options, &cwd, &root);
    }
    if command == "clean" {
        return clean_command(&line, &options, &cwd, root);
    }
    // FetchCommand inherits the test (and so the build) options.
    let option_command = if command == "fetch" {
        "test"
    } else {
        command.as_str()
    };
    let mut fetch = FetchOptions::default();
    // --jobs default: available CPUs, max 32 (the "N26" bound — the
    // action worker pool never exceeds 32 however many CPUs the host
    // has; explicit --jobs=N is kept exactly). Memory-wise the action
    // workers are cheap beside loading: each runs child processes
    // (whose RSS the cap does not count) and holds only its action
    // record; the in-process heap pool is the loading workers, bounded
    // separately by the cap below.
    let mut jobs = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        .min(32);
    let loading_phase_threads: Option<usize>;
    let memory_limit_flag_mb: Option<u64>;
    let mut resolver_options;
    let repository_downloads_enabled;
    let configuration_options;
    let query_options;
    let cquery_options;
    let aquery_options;
    let lockfile_mode;
    let lockfile_target;
    let action_dump: Option<PathBuf>;
    let allowed_yanked_flags;
    let raw_registries;
    let credential_options;
    let remote_options;
    let mut spawn_options;
    let worker_options;
    let runfiles_options;
    let workspace_status;
    let mut no_build;
    let output_selection;
    let aspects;
    let aspects_parameters;
    let run_options;
    let test_options;
    let mut deferred = None;
    let execution_options;
    let ui_options;
    let bep_options;
    let profile_options;
    let exec_log_options;
    let mod_options;
    let target_pattern_file;
    let rc_options;
    let rest: Vec<String> = {
        let first_options = first_pass_flag_alias_options(&options, &command);
        // Errors in Bazel's parse order (rc options, the command line, then
        // each --config expansion), values in priority order (an expansion
        // takes the place of its --config).
        // A command that analyzes in a MODULE.bazel workspace ignores
        // unrecognized options in its first parsing round and reports them
        // when it reparses with the main repository mapping, after the rc
        // notes (OptionsParserImpl.java:811-815, BlazeCommandDispatcher.java:738-755, 1022).
        let second_round = analyzes(option_command) && root.join("MODULE.bazel").exists();
        for (step, position) in &first_options.steps {
            let result = match step {
                bazelrc::Step::Fail(error) => Err(error.clone()),
                bazelrc::Step::Unit(unit) => parse_command_option(
                    &mut NativeOptions::new(option_command),
                    &mut FetchOptions::default(),
                    &command,
                    unit,
                ),
            };
            if let Err(error) = result {
                let unit = match step {
                    bazelrc::Step::Unit(unit) => Some(unit),
                    _ => None,
                };
                let defer = second_round
                    && alias_candidate_error(&error, unit)
                        .map_err(|error| early_exit(&options, &error, *position))?;
                if defer {
                    deferred.get_or_insert((error, *position));
                } else {
                    return Err(early_exit(&options, &error, *position));
                }
            }
        }
        let mut native = NativeOptions::with_startup(option_command, &line);
        for unit in &first_options.priority {
            if let Err(error) = parse_command_option(&mut native, &mut fetch, &command, unit)
                && !(second_round && alias_candidate_error(&error, Some(unit))?)
            {
                return Err(bazel_rs::exit_code::command_line(error));
            }
        }
        // The client environment of the command (crate::client_env), before
        // anything reads it.
        bazel_rs::client_env::install(client_env_overrides(&first_options));
        // `--[no]incompatible_enable_proto_toolchain_resolution`, before any
        // `.bzl` globals are built (crate::language_modules).
        bazel_rs::language_modules::set_proto_toolchain_resolution(
            native.rc.proto_toolchain_resolution.unwrap_or(true),
        );
        if coverage_command {
            native.configuration.require_coverage();
            // TestTimeout.COVERAGE_CMD_TIMEOUT at COMPUTED_DEFAULT priority.
            if !native.test.timeouts_explicit {
                native.test.timeouts = [300, 600, 1200, 3600];
            }
        }
        if native.configuration.collects_coverage() {
            native.test.coverage.check_native()?;
        }
        bazel_rs::coverage::install(native.test.coverage.clone());
        if native.resolver.registries.is_empty() {
            // Bazel's default registry list (N37); any explicit --registry
            // replaces it.
            native
                .resolver
                .registries
                .push(bazel_rs::module_cli::registry_path(
                    bazel_rs::registry::DEFAULT_REGISTRY,
                )?);
            native
                .raw_registries
                .push(bazel_rs::registry::DEFAULT_REGISTRY.to_owned());
        }
        native.resolver.validate_registries()?;
        if native.lockfile_mode != bazel_rs::lockfile::LockfileMode::Off {
            for (raw, registry) in native
                .raw_registries
                .iter()
                .zip(&native.resolver.registries)
            {
                registry.check_lockfile_spelling(raw)?;
            }
        }
        memory_limit_flag_mb = native.memory_limit_mb;
        lockfile_mode = native.lockfile_mode;
        lockfile_target = native.lockfile_target;
        action_dump = native.action_dump;
        allowed_yanked_flags = native.allowed_yanked_flags;
        bazel_rs::ignored::set_deleted_packages(&root, &native.deleted_packages);
        raw_registries = native.raw_registries;
        jobs = native.jobs.unwrap_or(jobs);
        // `auto` in the native parser is the LOADING_AUTO marker: not
        // an explicit count (main bounds the auto expansion by the cap).
        loading_phase_threads = native
            .loading_phase_threads
            .filter(|threads| *threads != LOADING_AUTO);
        native.resolver.isolated_extension_usages = native.rc.isolated_extension_usages;
        resolver_options = native.resolver;
        repository_downloads_enabled = native.downloads;
        configuration_options = native.configuration;
        query_options = native.query;
        cquery_options = native.cquery;
        aquery_options = native.aquery;
        rc_options = native.rc;
        credential_options = native.credentials;
        remote_options = native.remote;
        spawn_options = native.spawn;
        worker_options = native.worker;
        runfiles_options = native.runfiles;
        workspace_status = native.workspace_status;
        no_build = native.no_build;
        ui_options = native.ui;
        execution_options = native.execution;
        bep_options = native.bep;
        profile_options = native.profile;
        exec_log_options = native.exec_log;
        output_selection = native.output.clone();
        aspects = native.aspects;
        aspects_parameters = native.aspects_parameters;
        bazel_rs::build_results::set_options(native.show_result, native.verbose_failures);
        // The test runner reads `--run_under` and the shell too.
        native.test.run_under = native.run.run_under.clone();
        native.test.shell = native.run.shell.clone();
        run_options = native.run;
        test_options = native.test;
        mod_options = native.module;
        target_pattern_file = native.target_pattern_file;
        options.residue.iter().map(|arg| arg.text.clone()).collect()
    };
    // ModOptions' converters fail the command before it runs (exit 2).
    if let Some(error) = mod_options.error() {
        fail_with(2, error);
    }
    // TargetPatternsHelper.readFrom (BuildCommand, TestCommand, FetchCommand):
    // the patterns of `--target_pattern_file` replace the residue; its
    // failures are the command's (exit 2).
    let rest = if bazel_rs::target_pattern_file::reads_patterns(&command) {
        match bazel_rs::target_pattern_file::read_from(target_pattern_file.as_deref(), rest, &cwd) {
            Ok(patterns) => patterns,
            Err(error) => fail_with(2, &error),
        }
    } else {
        rest
    };
    // FetchCommand.validateOptions, then the request: target patterns are
    // a `build --nobuild` (TargetFetcher), anything else fetches
    // repositories once the repository set exists (below).
    let fetch_mode = if command == "fetch" {
        if !fetch.fetch {
            fail_with(2, "You cannot run fetch with --nofetch");
        }
        let requested = [
            fetch.all,
            fetch.configure,
            !fetch.repos.is_empty(),
            !rest.is_empty(),
        ];
        if requested.iter().filter(|given| **given).count() > 1 {
            fail_with(2, "Only one fetch option can be provided for fetch command");
        }
        if fetch.force {
            bazel_rs::repository_store::set_force_fetch();
        }
        if rest.is_empty() {
            Some(FetchMode::Repositories)
        } else {
            no_build = true;
            FETCH_TARGETS.store(true, std::sync::atomic::Ordering::Relaxed);
            Some(FetchMode::Targets)
        }
    } else {
        None
    };
    let command = if fetch_mode == Some(FetchMode::Targets) {
        "build".to_owned()
    } else {
        command
    };
    // The interactive progress display (crate::progress, docs/PROGRESS.md):
    // `build`, `test` and `run` on a terminal (Bazel's curses mode), never
    // otherwise; `fetch TARGET...` is a `build` here (TargetFetcher), the
    // other `fetch` forms, `clean` and `shutdown` show none. Everything
    // printed from here on reaches the terminal through its thread; every
    // exit path below ends it ([`exit`]).
    let terminal_environment = bazel_rs::progress::TerminalEnvironment::from_process(
        is_standard_terminal(),
        usize::try_from(terminal_columns()).unwrap_or(80),
    );
    // UiOptions.useColor: without it Bazel strips the ANSI control codes
    // of what it prints (BlazeCommandDispatcher's AnsiStrippingOutputStream),
    // actions' output included (crate::ui::event_with_output).
    bazel_rs::ui::set_color(bazel_rs::progress::use_color(
        &ui_options,
        &terminal_environment,
    ));
    // --show_timestamps (crate::ui): the time prefix of every event line,
    // and the date first (UiEventHandler.maybeAddDate).
    bazel_rs::ui::set_show_timestamps(ui_options.show_timestamps);
    bazel_rs::ui::announce_date();
    if no_build {
        // No execution phase: Bazel's UI is not Skymeld's.
        bazel_rs::progress::set_no_execution_phase();
        NO_BUILD.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    if let Some(config) = bazel_rs::progress::decide(&command, &ui_options, &terminal_environment)
        && let Err(error) = bazel_rs::progress::start(config)
    {
        eprintln!("bazel-rs: warning: the progress display is off: {error}");
    } else if let Some(rate) =
        bazel_rs::progress::decide_lines(&command, &ui_options, &terminal_environment)
        && let Err(error) = bazel_rs::progress::start_lines(rate, bazel_rs::ui::color())
    {
        eprintln!("bazel-rs: warning: the progress lines are off: {error}");
    }
    // Memory ceiling (native-only safety valve, crate::memory_limit):
    // --memory-limit=<MB> wins over BAZEL_RS_MAX_MEMORY_MB (Bazel's
    // CLI-over-env convention). Unset both = the default cap (the
    // smaller of 16 GB and 50% of MemTotal), announced once below.
    // Installed before any heavy work.
    // Watchdog-only (no RLIMIT_AS, which would hard-cap every child):
    // exceeding the RSS cap kills live child groups and exits 33
    // (Bazel's OUT_OF_MEMORY) instead of an OOM kill of the host.
    // The env var is the recommended place to set this: --memory-limit
    // in a shared .bazelrc also reaches genuine Bazel, which rejects
    // the unknown option. The cap bounds bazel-rs itself, not child
    // actions (a JVM/node action keeps the host's limits).
    let explicit_mb = match memory_limit_flag_mb {
        Some(mb) => bazel_rs::memory_limit::validate_cap_mb(mb).map(Some)?,
        None => std::env::var("BAZEL_RS_MAX_MEMORY_MB").ok().map_or(Ok(None), |value| {
            if value.trim().is_empty() {
                return Ok(None);
            }
            match bazel_rs::memory_limit::parse_cap_mb(&value) {
                Some(mb) => bazel_rs::memory_limit::validate_cap_mb(mb).map(Some),
                None => {
                    bazel_rs::note!(
                        "bazel-rs: warning: ignoring invalid BAZEL_RS_MAX_MEMORY_MB={value:?} (want a positive integer number of MB)"
                    );
                    Ok(None)
                }
            }
        })?,
    };
    let (memory_limit_mb, default_capped) = match bazel_rs::memory_limit::effective_cap(explicit_mb)
    {
        Some((cap_mb, is_default)) => (Some(cap_mb), is_default),
        None => (None, false),
    };
    if let Some(cap_mb) = memory_limit_mb {
        if default_capped {
            bazel_rs::memory_limit::mark_default_cap();
            // Announce the exact policy that produced the cap.
            let description = bazel_rs::memory_limit::default_cap()
                .map(|(_, text)| text)
                .unwrap_or_else(|| format!("{cap_mb} MB"));
            bazel_rs::note!(
                "bazel-rs: memory limit defaulted to {description}; set BAZEL_RS_MAX_MEMORY_MB (recommended) or pass --memory-limit=<MB> to change it; the cap bounds bazel-rs itself, not child actions"
            );
        }
        bazel_rs::memory_limit::install_ceiling(cap_mb);
    }
    // The repository environment (client environment with --repo_env,
    // CommandEnvironment.java:342-416) and the downloader's proxies over it
    // (crate::download_proxy), fixed for the whole command.
    let repository_environment = bazel_rs::repo_env::repository_environment(
        bazel_rs::client_env::vars_os(),
        &rc_options.repo_env,
        root.to_str(),
    );
    bazel_rs::download_proxy::install(
        bazel_rs::download_proxy::ProxyEnvironment::from_environment(
            repository_environment
                .iter()
                .map(|(name, value)| (name.as_os_str(), value.as_os_str())),
        ),
    )?;
    // The downloader options (crate::download_options): HTTP attempts and
    // timeouts, the URL rewriter, distdirs and module mirrors
    // (CommandEnvironment.java:302-325, BazelRepositoryModule.beforeCommand
    // :432-495, 623-652); their failures end the command (exit 2).
    {
        let mut settings = bazel_rs::download_options::http_settings(
            rc_options.http_connector_attempts,
            rc_options.http_timeout_scaling,
        );
        settings.retries = rc_options.repository_downloader_retries;
        if let Some(config) = &rc_options.downloader_config {
            settings.rewriter = Some(
                bazel_rs::download_options::UrlRewriter::load(&root, config)
                    .map_err(bazel_rs::exit_code::command_line)?,
            );
        }
        settings.distdir = rc_options
            .distdir
            .iter()
            .map(|path| root.join(path))
            .collect();
        settings.module_mirrors =
            bazel_rs::download_options::module_mirrors(&raw_registries, &rc_options.module_mirrors)
                .map_err(bazel_rs::exit_code::command_line)?;
        bazel_rs::download_options::install(settings);
    }
    bazel_rs::repo_env::install(repository_environment.clone());
    // The cache root (crate::worktree, docs/WORKTREES.md): `--cache-dir`,
    // else found from the git metadata above the workspace — a linked git
    // worktree shares its main checkout's `bazel-rs-out`, anything else
    // keeps `<workspace>/bazel-rs-out`. The workspace's own state (analysis
    // snapshots, test result index, hidden lockfile, `run` execution roots
    // of tests) lives in `<cache>/worktrees/<name>-<hash>/` either way.
    let explicit_cache = cache.is_some();
    let layout = bazel_rs::worktree::detect(&root);
    let cache = cache.unwrap_or_else(|| layout.default_cache());
    let cache = if cache.is_absolute() {
        cache
    } else {
        cwd.join(cache)
    };
    bazel_rs::worktree::install(&root);
    // Globs skip the workspace's convenience links (and Bazel's).
    bazel_rs::convenience_symlinks::install_detection(
        &root,
        &bazel_rs::worktree::output_base_for(&cache, &root),
    );
    if !explicit_cache && let Some(note) = layout.legacy_cache_note(&cache) {
        bazel_rs::note!("{note}");
    }
    // The build event files, the profile and the execution log (all off by
    // default; docs/BEP.md, docs/PROFILE.md).
    if builds(&command) {
        install_reports(
            ReportContext {
                command: &command,
                line: &line,
                options: &options,
                cwd: &cwd,
                root: &root,
                cache: &cache,
            },
            &bep_options,
            &profile_options,
            &exec_log_options,
        );
    }
    // The output base lock, exclusive like Bazel's client (blaze.cc:95-102,
    // docs/COMMANDS.md): one command per workspace at a time; another one
    // (a build, a query, `clean`) waits for it, or exits with
    // --noblock_for_lock.
    hold_output_base_lock(&cache, &root, &command);
    // The persistent file-digest memo of this cache (crate::digest_memo),
    // saved by `digest_memo::finish` when the command ends.
    bazel_rs::digest_memo::install(&cache);
    // Garbage collection (crate::cache_gc, docs/CACHE_GC.md): the command
    // holds the cache's lock shared until it exits (a collection takes it
    // exclusively), records which worktree uses the cache, and collects at
    // its end under its options.
    bazel_rs::cache_gc::install(&cache);
    bazel_rs::cache_gc::record_workspace(&root);
    // The repository store (and so the cache root) exists before a
    // recording window opens: planning records its CANON at the end
    // (RepositorySet::record_link_anchors), and background workers may
    // create it at any moment of the window (crate::observed_fs::
    // create_with_window). Commands that never record create nothing.
    bazel_rs::observed_fs::create_with_window([cache.join("repositories")]);
    bazel_rs::cache_gc::set_options(&rc_options.gc);
    // --repository_cache, --repo_contents_cache and
    // --experimental_repository_cache_hardlinks (BazelRepositoryModule
    // .beforeCommand :309-401; crate::repository_cache).
    install_repository_cache(
        &rc_options,
        &root,
        &bazel_rs::worktree::output_base_for(&cache, &root),
        &repository_environment,
    )?;
    // print()'s DEBUG lines name main-repository `.bzl` files by path.
    bazel_rs::debug_print::set_workspace(&root);
    // A repository's BUILD file may link into the main repository (B89).
    bazel_rs::workspace::set_main_root(&root);
    // ... and other repositories' files below `<output_base>/external`.
    bazel_rs::debug_print::set_output_base(&bazel_rs::worktree::output_base_for(&cache, &root));
    // --attempt_to_print_relative_paths (LocationPrinter, crate::location_printer).
    bazel_rs::location_printer::set(bazel_rs::location_printer::LocationPrinter::new(
        rc_options.attempt_to_print_relative_paths,
        root.clone(),
        cache.clone(),
    ));
    announce(&options);
    if let Some((error, position)) = deferred
        && !analyzes(&command)
    {
        for warning in &options.warnings[..position.warnings.min(options.warnings.len())] {
            warn(warning);
        }
        return Err(bazel_rs::exit_code::command_line(error));
    }
    // RemoteModule.beforeCommand (:478-510): the output base must not be
    // inside the `--disk_cache` directory (its garbage collection).
    if let Some(disk) = bazel_rs::remote_cache::disk_cache_path(&remote_options.disk_cache, &cwd) {
        let resolve = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
        let output_base = resolve(&bazel_rs::worktree::output_base_for(&cache, &root));
        let disk = resolve(&disk);
        if output_base.starts_with(&disk) {
            return Err(bazel_rs::exit_code::command_line(format!(
                "The output base [{}] cannot be a subdirectory of the --disk_cache directory [{}]",
                output_base.display(),
                disk.display()
            )));
        }
    }
    // Credential helpers and the remote cache (N41) for every command.
    let remote_enabled = setup_credentials_and_remote(&root, &credential_options, &remote_options);
    // The Build Event Service upload asks the credential helpers too.
    bazel_rs::bep::bes::credentials_ready();
    let remote_enabled = remote_enabled?;
    // A `bazel-rs affected` remote cache helper (crate::affected::remote):
    // the remote cache is set up as this command's; perform the request
    // instead of the command.
    if let Some(request) = std::env::var_os(bazel_rs::affected::REMOTE_OP_VAR) {
        let code = bazel_rs::affected::remote_op(Path::new(&request));
        bazel_rs::progress::finish(code);
        std::process::exit(code);
    }
    // RemoteModule registers the `remote` strategy with any remote cache or
    // executor; only an executor makes it usable and the default.
    spawn_options.remote_registered = remote_enabled;
    spawn_options.remote_executor = !remote_options.executor.is_empty();
    // crate::execution_options: --check_up_to_date, the output filters,
    // --toolchain_resolution_debug, --modify_execution_info, the
    // convenience symlink modes and --local_resources.
    bazel_rs::action::set_check_up_to_date(execution_options.check_up_to_date);
    // --ui_event_filters: the note kinds the console drops (crate::ui).
    let hidden_kinds =
        bazel_rs::execution_options::filtered_event_kinds(&execution_options.ui_event_filters)?;
    if !hidden_kinds.is_empty() {
        bazel_rs::ui::set_hidden_kinds(&hidden_kinds);
    }
    bazel_rs::output_filter::install(
        &execution_options.output,
        bazel_rs::worktree::output_base_for(&cache, &root)
            .join("execroot/_main/bazel-out/_tmp/actions"),
    );
    bazel_rs::toolchains::set_debug_filter(
        execution_options
            .toolchain_resolution_debug
            .as_deref()
            .map(|filter| {
                bazel_rs::coverage::RegexFilter::parse(filter).expect("validated when parsed")
            }),
    );
    bazel_rs::execution_options::install_modifiers(
        execution_options.modify_execution_info.clone(),
        execution_options.modify_execution_info_additive,
    );
    bazel_rs::execution_options::install_modifier_strings(
        execution_options.modify_execution_info_raw.clone(),
    );
    // The convenience symlinks (crate::convenience_symlinks): updated by
    // build, test, run and coverage with an execution phase once planning
    // configured the top-level targets.
    bazel_rs::convenience_symlinks::install(bazel_rs::convenience_symlinks::Settings {
        workspace: root.clone(),
        relative_directory: relative_directory(&root, &cwd).unwrap_or_default(),
        prefix: execution_options.symlink_prefix().to_owned(),
        mode: execution_options.convenience_symlinks.unwrap_or_default(),
        bep_event: execution_options.convenience_symlinks_bep_event,
        skip_genfiles: execution_options.skip_genfiles_symlink,
        output_base: bazel_rs::worktree::output_base_for(&cache, &root),
        enabled: builds(&command) && !no_build,
    });
    if builds(&command) {
        // Local actions need 1 CPU and 250 MB each (ResourceManager);
        // remote executions are not bounded by local resources.
        if let Some(cap) = execution_options.local_action_cap()
            && remote_options.executor.is_empty()
        {
            jobs = jobs.min(cap);
        }
    }
    // The spawn strategy and sandbox options (N59) for every executing
    // command. Unknown strategy identifiers are rejected once here, at
    // startup, with Bazel's STRATEGY_NOT_FOUND text and exit code 2
    // (SpawnStrategyRegistry.toStrategy:718-727).
    // The roots the namespace sandbox keeps visible in its hermetic /tmp
    // (collectPathsToMountUnderHermeticTmp: the sandbox base and output base
    // — both below the cache here —, the package path, the repo contents
    // cache).
    spawn_options.known_roots = vec![
        cache.clone(),
        bazel_rs::worktree::output_base_for(&cache, &root),
        root.clone(),
    ];
    if let Some(contents) = rc_options
        .repo_contents_cache
        .as_deref()
        .and_then(|value| bazel_rs::repository_cache::resolve(value, &root))
    {
        spawn_options.known_roots.push(contents);
    }
    if let Err(error) = bazel_rs::sandbox::validate(&spawn_options) {
        eprintln!("ERROR: {error}");
        // The executor's initialization failure ends the build like the
        // --test_strategy one below (genuine 9.3.1 capture,
        // tests/fixtures/sandbox_backend).
        if builds(&command) {
            build_did_not_complete();
            match command.as_str() {
                "test" => eprintln!("ERROR: Couldn't start the build. Unable to run tests"),
                "run" => eprintln!("ERROR: Build failed. Not running target"),
                _ => {}
            }
        }
        exit(2);
    }
    bazel_rs::sandbox::install(spawn_options);
    // ExecutionTool's action context registry (ModuleActionContextRegistry
    // .Builder.build): an unknown `--test_strategy` fails every building
    // command before its execution phase, exit 2 (genuine 9.3 captures,
    // tests/fixtures/cli_test_options).
    if builds(&command)
        && let Some(error) = test_options.strategy_error()
    {
        eprintln!("ERROR: {error}");
        build_did_not_complete();
        match command.as_str() {
            "test" => eprintln!("ERROR: Couldn't start the build. Unable to run tests"),
            "run" => eprintln!("ERROR: Build failed. Not running target"),
            _ => {}
        }
        exit(2);
    }
    // Persistent workers (crate::worker): stopped when the command ends.
    bazel_rs::worker::install(worker_options);
    // Option parser warnings (deprecated options) once the native options
    // parsed (runtime/BlazeOptionHandler.java:536-539), after the rc notes.
    for warning in configuration_options.warnings() {
        warn(warning);
    }
    for warning in &rc_options.warnings {
        warn(warning);
    }
    // QueryOptionHelper.readQuery (runtime/commands/QueryOptionHelper.java:
    // 41-70), before any loading: the residue joined by spaces is the query
    // expression (else --query_file). Its failures ("missing query
    // expression. Type 'bazel help query' for syntax and help", ...) are the
    // command's failure detail without an event: exit 2, silent, like
    // genuine Bazel 9.3 (tests/fixtures/query_language, error.no_expression).
    if print_action && rest.is_empty() {
        bazel_rs::note!(
            "WARNING: Usage: bazel print_action <options> <targets>.\nInvoke `bazel help print_action` for full description of usage and options.\nYour request is correct, but requested an empty set of targets. Nothing will be built."
        );
        fail_with(1, "no actions to print were found");
    }
    let rest = if print_action {
        vec![bazel_rs::print_action::expression(&rest)]
    } else {
        rest
    };
    let rest = if command == "query" || command == "cquery" || command == "aquery" {
        let query = if command == "cquery" {
            &cquery_options.common
        } else if command == "aquery" {
            &aquery_options.query.common
        } else {
            &query_options
        };
        match bazel_rs::engine::query::read_query(&rest, query) {
            Some(query) => vec![query],
            None => exit(2),
        }
    } else {
        rest
    };
    // BuildTool.processRequest (buildtool/BuildTool.java): an empty target
    // list warns and builds nothing (`test` then finds no tests, exit 4;
    // genuine 9.3 captures, tests/fixtures/cli_test_options).
    if command == "build" && rest.is_empty() {
        bazel_rs::note!(
            "WARNING: Usage: bazel build <options> <targets>.\nInvoke `bazel help build` for full description of usage and options.\nYour request is correct, but requested an empty set of targets. Nothing will be built."
        );
    }
    // TestCommand.exec (runtime/commands/TestCommand.java:98-107).
    if command == "test" && test_options.output == bazel_rs::test_command::TestOutput::Streamed {
        bazel_rs::note!(
            "WARNING: Streamed test output requested. All tests will be run without sharding, one at a time"
        );
    }
    // RunCommand.exec (runtime/commands/RunCommand.java:254-262).
    if command == "run" && rest.is_empty() {
        // NO_TARGET_SPECIFIED: exit 2.
        return Err(bazel_rs::exit_code::command_line(
            "Must specify a target to run".into(),
        ));
    }
    // The command's arguments, for the Starlark options' `Did you mean` hint
    // (runtime/BlazeOptionHandler.java:428-440).
    let command_args = line.command_args.clone();
    // Bazel reads a workspace-root `platform_mappings` file by default
    // (PlatformOptions.java:172-187); platform mappings are not modelled.
    if analyzes(&command) && root.join("platform_mappings").exists() {
        return Err(format!(
            "platform mappings are not implemented in the native profile (found {})",
            root.join("platform_mappings").display()
        ));
    }
    let current_package = current_package(&root, &cwd)?;
    // BazelLockFileFunction/RegistryFunction: one registry session per
    // invocation; BazelLockFileModule.afterCommand writes the lockfile
    // after the command, also when it failed after resolution.
    let allowed_yanked = bazel_rs::registry_session::parse_allowed_yanked(
        std::env::var("BZLMOD_ALLOW_YANKED_VERSIONS")
            .ok()
            .as_deref(),
        &allowed_yanked_flags,
    )?;
    // The analysis-snapshot check point (PLAN-L2 §1a): everything above is
    // bootstrap (part of the snapshot key G). With BAZEL_RS_SNAPSHOT=record
    // the recording window opens here and closes at the end of planning;
    // with BAZEL_RS_SNAPSHOT=on — the default (L2-W7); `off` skips all of
    // this — (build, test, run) a snapshot whose inputs
    // are all unchanged is a hit — what planning printed is replayed and
    // the saved plan executes — and a miss records and captures this full
    // analysis to save it (crate::snapshot). BAZEL_RS_SNAPSHOT=verify is
    // `on`, and a hit also runs the full analysis below in its shadow, which
    // plan_request compares with the hit before the hit executes
    // (crate::snapshot::verify).
    let mut snapshot = bazel_rs::snapshot::Scope::default();
    // A miss that may continue as an incremental analysis
    // (crate::snapshot::incremental).
    let mut incremental_candidate: Option<Box<bazel_rs::snapshot::incremental::Candidate>> = None;
    // `fetch` neither looks up nor saves an analysis snapshot: it must
    // materialize the repositories (a hit would skip them).
    // Nor does a coverage build (docs/COVERAGE.md): its instrumentation
    // filter default and report are computed around planning.
    let snapshot_mode = if fetch_mode.is_some() || configuration_options.collects_coverage() {
        bazel_rs::snapshot::Mode::Off
    } else {
        bazel_rs::snapshot::Mode::from_env()
    };
    // A re-executed incremental fallback prints from here on (it printed
    // everything before, in its first process).
    bazel_rs::snapshot::incremental::restore_after_check_point();
    let cquery_expression = if command == "cquery" {
        Some(cquery_options.expression(&rest[0])?)
    } else {
        None
    };
    // AqueryCommand.exec: the expression with the aquery functions.
    // AqueryProcessor's action filters are built before the analysis.
    let aquery_expression = if command == "aquery" {
        let expression = aquery_options
            .expression(&rest[0])
            .map_err(bazel_rs::exit_code::command_line)?;
        let filters = bazel_rs::aquery::Filters::of(&expression)?;
        Some((expression, filters))
    } else {
        None
    };
    let cquery_current_loading = if cquery_expression.is_some() {
        bazel_rs::cquery_state::current_loading_enabled()
            .map_err(bazel_rs::exit_code::command_line)?
    } else {
        false
    };
    let cquery_root_budget = if cquery_expression.is_some() {
        bazel_rs::cquery_state::root_checkpoint_budget()
            .map_err(bazel_rs::exit_code::command_line)?
    } else {
        None
    };
    if cquery_current_loading && cquery_root_budget.is_some() {
        return Err(bazel_rs::exit_code::command_line(
            "select only one cquery current-loading or root-checkpoint profile".into(),
        ));
    }
    // Both full analysis and historical candidate proof open the current
    // lockfile choice through this factory. No pre-window frozen lock result
    // substitutes for the reads collected during private acceptance proof.
    let open_registry_session = || -> Result<bazel_rs::registry_session::SessionHandle, String> {
        Ok(bazel_rs::registry_session::SessionHandle::new(
            bazel_rs::registry_session::RegistrySession::open(
                &root,
                lockfile_mode,
                &lockfile_target,
                Some(cache.join("repositories")),
                allowed_yanked.clone(),
            )?
            .with_seeded_hidden_lockfile(
                bazel_rs::registry_session::hidden_lockfile_path(&cache, &root),
                &bazel_rs::worktree::hidden_lockfile_seeds(
                    &cache,
                    &layout,
                    bazel_rs::lockfile::LOCKFILE_NAME,
                    |workspace| {
                        bazel_rs::registry_session::legacy_hidden_lockfile_path(&cache, workspace)
                    },
                ),
            )
            .with_spellings(
                resolver_options
                    .registries
                    .iter()
                    .cloned()
                    .zip(raw_registries.iter().cloned()),
            ),
        ))
    };
    let mut cquery_session = None;
    if let Some(expression) = &cquery_expression {
        let patterns = cquery_options.universe(expression);
        let relative = relative_directory(&root, &cwd)?;
        let allow_yanked = std::env::var("BZLMOD_ALLOW_YANKED_VERSIONS").ok();
        let inputs = bazel_rs::snapshot::key::Inputs {
            command: "cquery",
            workspace: &root,
            cache: &cache,
            cwd: &cwd,
            relative_directory: &relative,
            current_package: &current_package,
            startup: &line.startup_args,
            options: &options.priority,
            targets: &patterns,
            allow_yanked: allow_yanked.as_deref(),
            full_validation: bazel_rs::repository_store::verify_mode()
                == bazel_rs::repository_store::VerifyMode::Full,
        };
        let replay = bazel_rs::snapshot::hit::ReplayInputs {
            options: resolver_options.clone(),
            environment: repository_environment.clone(),
            downloads_enabled: repository_downloads_enabled,
        };
        if cquery_root_budget.is_some() {
            cquery_session = bazel_rs::cquery_state::begin_root(inputs, replay)?;
        } else if cquery_current_loading {
            cquery_session = bazel_rs::cquery_state::begin(inputs, replay)?;
        } else {
            let started = bazel_rs::cquery_state::start(inputs, replay, &|| {
                let mut options = resolver_options.clone();
                options.registry_session = open_registry_session()?;
                Ok(
                    bazel_rs::repository::RepositorySet::with_options(root.clone(), options)
                        .with_source_cache(cache.join("repositories"))
                        .with_repository_downloads_enabled(false)
                        .with_repository_environment(repository_environment.clone()),
                )
            })?;
            cquery_session = started.session;
            if let Some(graph) = started.hit {
                return cquery_output(&graph, expression, &cquery_options, &relative, &cache);
            }
        }
    }
    // An aquery's snapshot (docs/AQUERY.md "Snapshot"): the configured
    // graph and every action's description of its universe, keyed like the
    // configured graph's (not print_action: it lists every input and
    // prints the requested targets' files).
    let mut aquery_session = None;
    if let Some((expression, filters)) = aquery_expression.as_ref().filter(|_| !print_action) {
        let patterns = aquery_options.universe(expression);
        let relative = relative_directory(&root, &cwd)?;
        let allow_yanked = std::env::var("BZLMOD_ALLOW_YANKED_VERSIONS").ok();
        let started = bazel_rs::cquery_state::start_aquery(
            bazel_rs::snapshot::key::Inputs {
                command: "aquery",
                workspace: &root,
                cache: &cache,
                cwd: &cwd,
                relative_directory: &relative,
                current_package: &current_package,
                startup: &line.startup_args,
                options: &options.priority,
                targets: &patterns,
                allow_yanked: allow_yanked.as_deref(),
                full_validation: bazel_rs::repository_store::verify_mode()
                    == bazel_rs::repository_store::VerifyMode::Full,
            },
            bazel_rs::snapshot::hit::ReplayInputs {
                options: resolver_options.clone(),
                environment: repository_environment.clone(),
                downloads_enabled: repository_downloads_enabled,
            },
            &|| {
                let mut options = resolver_options.clone();
                options.registry_session = open_registry_session()?;
                Ok(
                    bazel_rs::repository::RepositorySet::with_options(root.clone(), options)
                        .with_source_cache(cache.join("repositories"))
                        .with_repository_downloads_enabled(false)
                        .with_repository_environment(repository_environment.clone()),
                )
            },
        )?;
        aquery_session = started.session;
        if let Some(hit) = started.hit {
            return aquery_hit(
                hit,
                expression,
                filters,
                &aquery_options,
                &relative,
                loading_threads_for_report(
                    &command,
                    loading_phase_threads,
                    &query_options,
                    memory_limit_mb,
                ),
            );
        }
    }
    match snapshot_mode {
        bazel_rs::snapshot::Mode::Record => {
            snapshot.record = bazel_rs::snapshot::record::start(
                &command,
                &repository_environment,
                bazel_rs::snapshot::telemetry::Context {
                    cache: cache.clone(),
                    mode: bazel_rs::snapshot::telemetry::MODE_RECORD,
                    command: command.clone(),
                    targets: rest.clone(),
                },
            );
        }
        mode @ (bazel_rs::snapshot::Mode::On | bazel_rs::snapshot::Mode::Verify)
            if builds(&command) =>
        {
            let verify = mode == bazel_rs::snapshot::Mode::Verify;
            let targets = if command == "run" {
                &rest[..rest.len().min(1)]
            } else {
                &rest[..]
            };
            let canonical = |path: &Path| std::fs::canonicalize(path).unwrap_or(path.to_path_buf());
            let (key_root, key_cache) = (canonical(&root), canonical(&cache));
            let key_relative_directory = relative_directory(&root, &cwd).ok();
            let allow_yanked = std::env::var("BZLMOD_ALLOW_YANKED_VERSIONS").ok();
            match key_relative_directory {
                None => {}
                Some(key_relative_directory) => {
                    match bazel_rs::snapshot::check(bazel_rs::snapshot::CheckInputs {
                        key: bazel_rs::snapshot::key::Inputs {
                            command: &command,
                            workspace: &key_root,
                            cache: &key_cache,
                            cwd: &cwd,
                            relative_directory: &key_relative_directory,
                            current_package: &current_package,
                            startup: &line.startup_args,
                            options: &options.priority,
                            targets,
                            allow_yanked: allow_yanked.as_deref(),
                            full_validation: bazel_rs::repository_store::verify_mode()
                                == bazel_rs::repository_store::VerifyMode::Full,
                        },
                        cache: &cache,
                        replay: bazel_rs::snapshot::hit::ReplayInputs {
                            options: resolver_options.clone(),
                            environment: repository_environment.clone(),
                            downloads_enabled: repository_downloads_enabled,
                        },
                        workspace_status: workspace_status.clone(),
                        workspace: &root,
                        verify,
                        // `build`, `test` and `run`
                        // (docs/INCREMENTAL_ANALYSIS.md): no --keep_going
                        // plans, no top-level aspects.
                        incremental: builds(&command)
                            && !test_options.keep_going
                            && aspects.is_empty()
                            && aspects_parameters.is_empty(),
                    }) {
                        bazel_rs::snapshot::Checked::Hit(hit) if verify => {
                            // The full analysis runs below, in the hit's
                            // shadow; plan_request compares and hands the
                            // hit back for its own execution (or, on a
                            // mismatch, executes the full analysis's plan).
                            bazel_rs::perf_mark("snapshot.hit");
                            snapshot.verify = bazel_rs::snapshot::verify::start(
                                hit,
                                bazel_rs::snapshot::verify::Context {
                                    command: command.clone(),
                                    targets: targets.to_vec(),
                                    explain: bazel_rs::snapshot::explain(),
                                },
                            );
                        }
                        bazel_rs::snapshot::Checked::Hit(hit) => {
                            // The saved plan executes exactly like a planned
                            // one; first what planning printed.
                            bazel_rs::perf_mark("snapshot.hit");
                            bazel_rs::snapshot::marker(bazel_rs::snapshot::MARKER_HIT_END);
                            let mut snapshot = bazel_rs::snapshot::Scope::default();
                            let planned = planned_hit(hit, &mut snapshot);
                            let loading_threads = loading_threads_for_report(
                                &command,
                                loading_phase_threads,
                                &query_options,
                                memory_limit_mb,
                            );
                            return PlannedTails {
                                command: &command,
                                rest: &rest,
                                cache: &cache,
                                jobs,
                                root: &root,
                                cwd: &cwd,
                                runfiles: runfiles_options,
                                run_options: &run_options,
                                test_options: &test_options,
                                action_dump: action_dump.as_deref(),
                                remote_enabled,
                                loading_threads,
                                memory_limit_mb,
                            }
                            .finish(planned, snapshot);
                        }
                        bazel_rs::snapshot::Checked::Miss(save) => {
                            // A derived hit may serve the command once the
                            // target pattern phase selected its labels
                            // (crate::snapshot::derive).
                            if save.as_ref().is_some_and(|save| save.family().is_some())
                                && !verify
                                // `bazel-rs affected` plannings digest their
                                // own analysis.
                                && std::env::var_os(bazel_rs::affected::SCOPE_VAR).is_none()
                                && std::env::var_os(bazel_rs::affected::DIGESTS_VAR).is_none()
                                // A request with a snapshot of its own that
                                // missed has changed inputs: the family's
                                // would miss too, and the full analysis saves.
                                && save.as_ref().is_some_and(|save| {
                                    !bazel_rs::snapshot::store::path(&cache, &save.key()).exists()
                                })
                                && command != "run"
                                && aspects.is_empty()
                                && aspects_parameters.is_empty()
                            {
                                snapshot.derive =
                                    Some(Box::new(bazel_rs::snapshot::derive::Lookup {
                                        cache: cache.clone(),
                                        replay: bazel_rs::snapshot::hit::ReplayInputs {
                                            options: resolver_options.clone(),
                                            environment: repository_environment.clone(),
                                            downloads_enabled: repository_downloads_enabled,
                                        },
                                        workspace_status: workspace_status.clone(),
                                        workspace: root.clone(),
                                    }));
                            }
                            snapshot.save = save;
                        }
                        bazel_rs::snapshot::Checked::Incremental(save, candidate) => {
                            snapshot.save = Some(save);
                            incremental_candidate = Some(candidate);
                        }
                    }
                }
            }
        }
        _ => {}
    }
    bazel_rs::perf_mark("startup.options");
    MOD_COMMAND.store(command == "mod", std::sync::atomic::Ordering::Relaxed);
    let session = open_registry_session()?;
    resolver_options.registry_session = session.clone();
    snapshot.set_registry_session(session.clone());
    let _lockfile_writer = LockfileWriter::new(session);
    let ignore_dev_dependencies = resolver_options.ignore_dev_dependencies;
    let repositories = Arc::new(
        bazel_rs::repository::RepositorySet::with_options(root.clone(), resolver_options)
            .with_repository_downloads_enabled(repository_downloads_enabled)
            .with_source_cache(cache.join("repositories"))
            .with_repository_environment(repository_environment),
    );
    if cquery_current_loading || cquery_root_budget.is_some() {
        repositories.enable_current_loading();
    }
    // Never dropped (L2-W4, PLAN-L2 §5): the repository set holds only
    // memory (the module graph, repository specifications, the `.bzl`
    // module cache), which the process exit frees anyway; its drop at the
    // end of the command cost about 80 ms on ~/code oauth2token.
    std::mem::forget(Arc::clone(&repositories));
    repositories.validate_root_module()?;
    // Bazel computes the main repository mapping, hence module resolution,
    // in every command; the lockfile records that resolution's remote
    // registry files. With a lockfile and a remote --registry, resolve
    // eagerly like Bazel; otherwise keep the native lazy profile
    // (NATIVE_BOUNDARY, docs/REGISTRY_LOCKFILE.md). Not `mod`: ModCommand
    // computes no main repository mapping; it validates its subcommand and
    // arguments first and resolves after (crate::mod_command, exit 37 for a
    // resolution failure).
    if command != "mod"
        && lockfile_mode != bazel_rs::lockfile::LockfileMode::Off
        && raw_registries
            .iter()
            .any(|raw| raw.starts_with("http://") || raw.starts_with("https://"))
        && root.join("MODULE.bazel").is_file()
    {
        repositories
            .resolve_graph()
            .map_err(bazel_rs::repository::main_repository_mapping_error)?;
    }
    // The main repository mapping's direct dependency check (B118/B119):
    // every command that computes the mapping (its target patterns), also
    // when nothing it loads names another module. (Free where the graph is
    // resolved anyway: above, in any build's toolchain resolution, in a
    // loading phase of more than one package.)
    if matches!(
        command.as_str(),
        "build" | "test" | "run" | "coverage" | "query" | "cquery" | "aquery" | "fetch"
    ) {
        let remote_without_lockfile = lockfile_mode == bazel_rs::lockfile::LockfileMode::Off
            && raw_registries
                .iter()
                .any(|raw| raw.starts_with("http://") || raw.starts_with("https://"));
        repositories.check_root_direct_deps(remote_without_lockfile)?;
    }
    bazel_rs::perf_mark("startup.modules");
    // BazelLockFileModule.afterCommand (Bazel 9.3 :63-100) runs in
    // LockfileMode.UPDATE/REFRESH only and combines BazelModuleResolution-
    // Value, BazelDepGraphValue and the SingleExtensionValues of the
    // extensions "that have been evaluated in the current build" (:105-111,
    // :112-141) — demand-driven, like SingleExtensionEvalFunction. Native:
    // the loading phase — module resolution and every demanded extension
    // evaluation — must succeed before MODULE.bazel.lock may be written
    // (a failed command writes nothing); `off` and `error` never write.
    let lockfile_gate = LockfileGate {
        session: _lockfile_writer.0.clone(),
        repositories: repositories.clone(),
    };
    if fetch_mode == Some(FetchMode::Repositories) {
        return fetch_repositories(&repositories, &fetch, &lockfile_gate);
    }
    if command == "mod" {
        // ModCommand (crate::mod_command): stdout is the result, a failure
        // its ERROR event and exit code. The lockfile records a successful
        // module resolution also when the subcommand itself fails
        // (BazelLockFileModule.afterCommand).
        let mut stdout = Vec::new();
        let result = bazel_rs::mod_command::run(
            &repositories,
            &mod_options,
            &rest,
            ignore_dev_dependencies,
            &mut stdout,
        );
        // Only a resolution that ran: a subcommand rejected before
        // resolving never resolves (genuine prints no resolution events).
        if repositories.graph_resolved() {
            lockfile_gate.open();
        }
        {
            use std::io::Write as _;
            let mut out = std::io::stdout().lock();
            out.write_all(&stdout).map_err(|error| error.to_string())?;
            out.flush().map_err(|error| error.to_string())?;
        }
        if let Err(failure) = result {
            drop(_lockfile_writer);
            fail_with(failure.code.exit_code(), &failure.message);
        }
        return Ok(());
    }
    // --embed_label is validated by its converter before anything runs
    // (WorkspaceStatusAction.OneLineStringConverter :216-233).
    bazel_rs::workspace_status::validate_embed_label(&workspace_status.embed_label)?;
    // W7: the engine (and the repository set it shares) is never torn
    // down: the process exits when the command ends, and every write
    // that must outlive it — the lockfile (`LockfileWriter`), the digest
    // memo (`digest_memo::finish`), the snapshot recording, test logs —
    // is explicit. Freeing the analysis state node by node only delays
    // the exit.
    let _root_warming = RootWarmingGuard::new(&repositories);
    let mut engine = std::mem::ManuallyDrop::new(Engine::with_repositories(repositories.clone()));
    engine.set_skip_teardown(true);
    // The dependency index of incremental analysis rides with the saved
    // snapshot of a build (crate::snapshot::incremental).
    engine.set_incremental_tracking(
        builds(&command)
            && snapshot.save.is_some()
            && bazel_rs::snapshot::incremental::switched_on(),
    );
    // What a later request of a subset of these targets reuses rides with
    // the saved snapshot (crate::snapshot::derive).
    engine.set_derive_recording(
        snapshot
            .save
            .as_ref()
            .is_some_and(|save| save.family().is_some())
            && matches!(command.as_str(), "build" | "test")
            && aspects.is_empty()
            && aspects_parameters.is_empty(),
    );
    let status_options = workspace_status.clone();
    engine.set_compact_repo_mapping(runfiles_options.compact_repo_mapping);
    // A LabelRunUnder: every test rule's late-bound run_under prerequisite
    // (the label converts with the main repository's mapping, LabelConverter).
    if let Some(run_under) = run_options
        .run_under
        .as_ref()
        .filter(|run_under| run_under.is_label() && analyzes(&command))
    {
        let label = engine
            .parse_option_label(&run_under.first)
            .map_err(|error| {
                format!(
                    "While parsing option --run_under={}: Not a valid label {error}",
                    run_under.value
                )
            })?;
        engine.set_run_under(label, test_options.run_under_exec);
    }
    engine.set_workspace_status(workspace_status);
    engine.set_execute_build(!no_build && command != "cquery" && command != "aquery");
    engine.set_cquery_files(command == "cquery" && cquery_options.common.output == "files");
    engine.set_cquery_build(command == "cquery" && cquery_options.common.output == "build");
    engine.set_cquery_transitions(
        command == "cquery" && cquery_options.common.output == "transitions",
    );
    engine
        .set_cquery_fragments(command == "cquery" && cquery_options.show_config_fragments != "off");
    engine.set_keep_going(test_options.keep_going && analyzes(&command));
    engine.set_skip_incompatible_explicit_targets(test_options.skip_incompatible_explicit_targets);
    // --loading_phase_threads (LoadingPhaseThreadsOption.java, P2 of the
    // parallel-analysis program): both loaders' pattern expansion uses it
    // (Engine::expand_pattern; query resolves patterns through it too).
    // "auto" (the default) expands to the available processors BOUNDED
    // by the memory cap (perf follow-up 3: min(auto, cap/64 MB per
    // worker heap), floored at 2 — crate::memory_limit); an explicit
    // integer is the user's stated intent and is never rewritten.
    let loading_threads = loading_threads_for_report(
        &command,
        loading_phase_threads,
        &query_options,
        memory_limit_mb,
    );
    engine.set_loading_phase_threads(loading_threads);
    // The extension groups the root module uses are prepared ahead of
    // their demand (crate::extension_speculation), overlapping the
    // configuration and the pattern's loading; stopped with the command
    // (also when it exits early, [`exit`]).
    let _extension_speculation = ExtensionSpeculationScope::new(&repositories, loading_threads);
    // BuildRequest.getTopLevelArtifactContext (BuildRequest.java:412-421):
    // the requested output groups; a command that runs the tests it builds
    // keeps the `default` group for failure reporting (shouldRunTests).
    engine.set_output_selection(output_selection);
    engine.set_tests_requested(command == "test");
    // N58: the top-level aspects of builds (`--aspects`, with
    // `--aspects_parameters`); the labels resolve against the main
    // repository mapping inside the engine (BuildView.
    // createTopLevelAspectKeys).
    if !aspects.is_empty() || !aspects_parameters.is_empty() {
        let resolved = resolve_aspects(&engine, &aspects)?;
        engine.set_requested_aspects(resolved, aspects_parameters.into_iter().collect());
    }
    if analyzes(&command) {
        // Label-typed options convert with the main repository mapping
        // (CoreOptionConverters.convertOptionsLabel, :351-357).
        let labels = |text: &str| {
            repositories.parse(text, "", "").or_else(|error| {
                // `bazel_tools` is always visible from the main repository
                // (an implicit dependency of every module).
                let repository = text.trim_start_matches('@').split("//").next();
                if text.starts_with('@') && repository == Some("bazel_tools") {
                    bazel_rs::configuration::parse_canonical_option_label(text)
                } else {
                    Err(error)
                }
            })
        };
        let (mut configuration_options, aliases, skip_incompatible_explicit_targets) =
            resolve_flag_alias_options(&options, &repositories, &command, &labels)?;
        // Root policy has no bootstrap side effects and is consumed only after
        // MODULE aliases reparse the command. A shadowed first-pass flag must
        // not silently enable skipping (genuine phase-two alias capture).
        engine.set_skip_incompatible_explicit_targets(skip_incompatible_explicit_targets);
        // CoverageCommand.editOptions on the reparsed options too.
        if coverage_command {
            configuration_options.require_coverage();
        }
        let mut native = configuration_options.configuration(&labels)?;
        native.native.flag_aliases = aliases;
        // Starlark build settings are parsed after the native options and
        // before target patterns (runtime/BlazeCommandDispatcher.java:765-776);
        // only values different from the defaults enter the configuration.
        let starlark = engine.starlark_options(
            configuration_options.starlark_args(),
            &command_args,
            &labels,
            &current_package,
        );
        // Loading option targets reports deprecation warnings, also before a
        // later option error.
        for warning in engine.take_warnings() {
            warn(&warning);
        }
        // StarlarkOptionsParser's OptionsParsingException: exit 2.
        let starlark = starlark.map_err(bazel_rs::exit_code::command_line)?;
        let top = bazel_rs::configuration::Configuration::new(native.native, starlark);
        // A `--cpu` that is not a valid output directory component is
        // Bazel's InvalidMnemonicException for the top-level configuration.
        bazel_rs::config_registry::validate_top(&top)?;
        engine.set_configuration(top);
    }
    bazel_rs::perf_mark("startup.configuration");
    // TargetPattern.Parser's relativeDirectory is the working directory below
    // the workspace root, whether or not it is a package
    // (cmdline/TargetPattern.java:783-789).
    let relative_directory = relative_directory(&root, &cwd)?;
    if let Some((expression, filters)) = aquery_expression {
        bazel_rs::aquery::set_whole_input_order(print_action);
        let mut analysis = engine.aquery_analysis(
            &aquery_options.universe(&expression),
            &relative_directory,
            &test_options,
        )?;
        for warning in engine.take_warnings() {
            warn(&warning);
        }
        // Only the selected targets' actions are printed: only theirs are
        // described (all of them for --print_action), unless the snapshot
        // saves every action's description.
        let selection = (!print_action).then(|| {
            aquery_selection(
                &analysis.graph,
                &expression,
                &aquery_options,
                &relative_directory,
            )
        });
        let selected = selection
            .as_ref()
            .and_then(|selected| selected.as_ref().ok());
        // The snapshot's save describes every action; an expression that
        // failed to evaluate prints none (keep no record for the output).
        let nothing = std::collections::BTreeSet::new();
        let records = match &aquery_session {
            Some(_) => match engine
                .aquery_describe_snapshot(&mut analysis, Some(selected.unwrap_or(&nothing)))
            {
                Ok(records) => Some(records),
                // A failed internal check fails the command (debug builds,
                // BAZEL_RS_PARITY_VERIFY=1, BAZEL_RS_SNAPSHOT=verify).
                Err(error) if bazel_rs::aquery::parity_checked() => return Err(error),
                // Otherwise no snapshot: the selection is described as
                // without one.
                Err(error) => {
                    bazel_rs::cquery_state::explain_aquery(&format!("not saved: {error}"));
                    aquery_session = None;
                    engine.aquery_describe(&mut analysis, selected);
                    None
                }
            },
            None => {
                engine.aquery_describe(&mut analysis, selected);
                None
            }
        };
        drop(std::mem::ManuallyDrop::into_inner(engine));
        bazel_rs::perf_mark("aquery.engine_dropped");
        lockfile_gate.open();
        if let (Some(session), Some(records)) = (aquery_session, records) {
            let configurations = analysis.configurations().to_vec();
            session.finish(
                &mut analysis.graph,
                &configurations,
                records,
                &_lockfile_writer.0,
            )?;
        }
        bazel_rs::observed_fs::close_window();
        if print_action {
            let mnemonics = PRINT_ACTION_MNEMONICS
                .lock()
                .map(|mnemonics| mnemonics.clone())
                .unwrap_or_default();
            analysis.materialize();
            match bazel_rs::print_action::summary(&analysis, &mnemonics) {
                Ok(text) => {
                    print!("{text}");
                    snapshot.finish();
                    return Ok(());
                }
                Err(failure) => {
                    snapshot.finish();
                    fail_with(failure.code, &failure.message);
                }
            }
        }
        let selected = selection.unwrap_or_else(|| Ok(Default::default()))?;
        let printed = aquery_output(&analysis, &selected, &filters, &aquery_options)?;
        bazel_rs::perf_mark("aquery.written");
        snapshot.finish();
        if !printed {
            // crate::aquery::interrupted.
            fail_with(8, "build interrupted");
        }
        return Ok(());
    }
    if let Some(expression) = cquery_expression {
        let computed = (|| -> Result<_, String> {
            Ok(if let Some(budget) = cquery_root_budget {
                use bazel_rs::engine::root_checkpoint::Outcome;
                let loaded = engine.load_cquery_root_patterns(
                    &cquery_options.universe(&expression),
                    &relative_directory,
                )?;
                let result = engine.cquery_graph_loaded_with_checkpoint(
                    loaded,
                    budget,
                    &mut |current, cut| match cquery_session
                        .as_mut()
                        .map(|session| session.lookup_root(&current, cut))
                        .transpose()?
                        .flatten()
                    {
                        Some(graph) => Ok(Outcome::AcceptedQuery(Box::new(graph))),
                        None => Ok(Outcome::Continue(())),
                    },
                )?;
                match result {
                    Outcome::AcceptedQuery(graph) => {
                        cquery_session = None;
                        *graph
                    }
                    Outcome::Continue(graph) => graph,
                }
            } else if cquery_current_loading {
                let loaded = engine.load_cquery_patterns(
                    &cquery_options.universe(&expression),
                    &relative_directory,
                )?;
                let hit = match &mut cquery_session {
                    Some(session) => session.lookup(loaded.current())?,
                    None => None,
                };
                match hit {
                    Some(graph) => {
                        cquery_session = None;
                        drop(loaded);
                        graph
                    }
                    None => engine.cquery_graph_loaded(loaded)?,
                }
            } else {
                engine.cquery_graph(&cquery_options.universe(&expression), &relative_directory)?
            })
        })();
        let graph = match computed {
            Ok(graph) => graph,
            Err(error) => {
                // B106: genuine's loading or analysis failure
                // (crate::failure_console); the snapshot session ends first.
                let pattern = engine.take_failed_pattern();
                let requested = engine.take_analysis_requested();
                let failure = AnalysisFailure {
                    root: engine.take_analysis_failed_root(),
                    ..AnalysisFailure::default()
                };
                drop(cquery_session);
                for warning in engine.take_warnings() {
                    warn(&warning);
                }
                if pattern.is_some() {
                    return fail_loading(EarlyTail::Cquery, error, pattern, snapshot);
                }
                if requested.is_empty() {
                    return Err(error);
                }
                snapshot.failed(&error);
                fail_analysis(EarlyTail::Cquery, &error, &requested, &failure, false)?;
                return Err(error);
            }
        };
        for warning in engine.take_warnings() {
            warn(&warning);
        }
        // The query graph owns no provider/analysis heaps. Unlike the CLI's
        // exit-only build path, encoding/export still has substantial work to
        // do; release the dead engine before allocating the snapshot buffers.
        drop(std::mem::ManuallyDrop::into_inner(engine));
        bazel_rs::perf_mark("cquery.engine_released");
        lockfile_gate.open();
        if let Some(session) = cquery_session {
            session.finish(
                &graph,
                &_lockfile_writer.0,
                !(cquery_current_loading || cquery_root_budget.is_some())
                    || repositories.cquery_events_quiescent(),
            )?;
        }
        bazel_rs::observed_fs::close_window();
        cquery_output(
            &graph,
            &expression,
            &cquery_options,
            &relative_directory,
            &cache,
        )?;
        snapshot.finish();
        return Ok(());
    }
    if command == "query" {
        bazel_rs::perf_mark("select.start");
        let outcome = engine.query(&rest[0], &query_options, &relative_directory);
        bazel_rs::perf_mark("select.end");
        // A query's planning is its loading.
        engine.record_link_anchors();
        bazel_rs::observed_fs::close_window();
        bazel_rs::repository_store::timing::report(loading_threads_for_report(
            &command,
            loading_phase_threads,
            &query_options,
            memory_limit_mb,
        ));
        // Pattern warnings precede the query's own events.
        for warning in engine.take_warnings() {
            warn(&warning);
        }
        let outcome = outcome?;
        for event in &outcome.events {
            // The query's ERROR events stay under --quiet; its WARNING and
            // INFO events are informational (crate::ui).
            if event.starts_with("ERROR: ") {
                eprintln!("{event}");
            } else {
                bazel_rs::note!("{event}");
            }
        }
        if let Some(fatal) = outcome.fatal {
            return Err(fatal);
        }
        // Loading — module resolution and every demanded extension
        // resolution (evaluation or lockfile reuse) — succeeded: the
        // lockfile write is allowed.
        lockfile_gate.open();
        use std::io::Write;
        let mut stdout = std::io::stdout().lock();
        stdout
            .write_all(&outcome.stdout)
            .and_then(|()| stdout.flush())
            .map_err(|e| format!("I/O error: {e}"))?;
        if outcome.exit_code != 0 {
            bazel_rs::loading::module_timings::report();
            drop(snapshot);
            write_lockfile();
            bazel_rs::digest_memo::finish();
            exit(outcome.exit_code);
        }
        bazel_rs::memory_limit::report_peak(memory_limit_mb);
        snapshot.finish();
        return Ok(());
    }
    if let Some(candidate) = incremental_candidate.take() {
        // An incremental analysis instead of the target pattern phase and
        // the full analysis; any failure from here on runs the full
        // analysis in a fresh process.
        bazel_rs::progress::loading_started();
        let loading_threads = loading_threads_for_report(
            &command,
            loading_phase_threads,
            &query_options,
            memory_limit_mb,
        );
        let planned = match incremental_build(
            &mut engine,
            *candidate,
            IncrementalContext {
                patterns: if command == "run" {
                    &rest[..rest.len().min(1)]
                } else {
                    &rest[..]
                },
                relative_directory: &relative_directory,
                build: command == "build",
                expand_test_suites: test_options.expand_test_suites,
                lockfile_gate: &lockfile_gate,
                status: &status_options,
                workspace: &root,
            },
            &mut snapshot,
        ) {
            Ok(planned) => Some(planned),
            Err(IncrementalFallback::Reexec(reason)) => reexec_fallback(&mut snapshot, &reason),
            Err(IncrementalFallback::InProcess(reason)) => {
                // Nothing analyzed and nothing printed yet: the full
                // analysis continues here, its stderr forwarded again.
                if bazel_rs::snapshot::explain() {
                    bazel_rs::observed_fs::diag(&format!(
                        "incremental: the full analysis runs: {}",
                        bazel_rs::snapshot::incremental::one_line(&reason)
                    ));
                }
                None
            }
        };
        if let Some(planned) = planned {
            return PlannedTails {
                command: &command,
                rest: &rest,
                cache: &cache,
                jobs,
                root: &root,
                cwd: &cwd,
                runfiles: runfiles_options,
                run_options: &run_options,
                test_options: &test_options,
                action_dump: action_dump.as_deref(),
                remote_enabled,
                loading_threads,
                memory_limit_mb,
            }
            .finish(planned, snapshot);
        }
    }
    if command == "test" {
        bazel_rs::progress::loading_started();
        return test_targets(TestContext {
            engine,
            patterns: &rest,
            relative_directory: &relative_directory,
            lockfile_gate: &lockfile_gate,
            needs_instrumentation_filter: configuration_options.collects_coverage()
                && !configuration_options.explicit_instrumentation_filter(),
            tail: TestTail {
                cache: &cache,
                jobs,
                root: &root,
                options: &test_options,
                remote_enabled,
                pattern_failure: None,
                snapshot,
                loading_threads: loading_threads_for_report(
                    &command,
                    loading_phase_threads,
                    &query_options,
                    memory_limit_mb,
                ),
            },
        });
    }
    bazel_rs::perf_mark("select.start");
    let accepts = |info: &bazel_rs::test_command::TestRuleInfo| test_options.accepts(info);
    // `run` builds its first residue argument, the target; the rest are its
    // arguments (RunCommand.java:251-252, runBuild :394-421). Its build
    // request goes through the same target pattern phase as `build`
    // (BuildTool.evaluateTargetPatterns, :467-493): test suites are
    // expanded (`--build_tests_only` and the test filters apply) before
    // RunCommand.validateTargets sees the targets.
    let patterns = if command == "run" {
        &rest[..1]
    } else {
        &rest[..]
    };
    let selected = engine.target_pattern_phase(
        patterns,
        &relative_directory,
        &bazel_rs::engine::TargetPatternPhaseOptions {
            determine_tests: false,
            build_tests_only: test_options.build_tests_only,
            expand_test_suites: test_options.expand_test_suites,
            test_filter: &accepts,
            build_tag_filters: &test_options.build_tag_filters,
        },
    );
    bazel_rs::perf_mark("select.end");
    // Bazel reports pattern warnings as they happen, before a later error.
    for warning in engine.take_warnings() {
        warn(&warning);
    }
    let selected = match selected {
        Ok(selected) => selected,
        Err(error) => {
            // B106: genuine's loading failure (crate::failure_console).
            let pattern = engine.take_failed_pattern();
            let tail = if command == "run" {
                EarlyTail::Run
            } else {
                EarlyTail::Build
            };
            return fail_loading(tail, error, pattern, snapshot);
        }
    };
    // Target-pattern loading succeeded: analysis or execution failures from
    // here on no longer block the lockfile write, like a Bazel command that
    // fails after loading (BazelLockFileModule.afterCommand still runs).
    lockfile_gate.open();
    report_target_pattern_phase(&selected);
    let pattern_failure = pattern_phase_failure(&selected);
    let labels = selected.build;
    if command == "run" {
        return run_target(RunContext {
            engine,
            labels,
            pattern: &rest[0],
            tail: RunTail {
                residue: &rest[1..],
                cache: &cache,
                jobs,
                root: &root,
                cwd: &cwd,
                runfiles: runfiles_options,
                options: &run_options,
                remote_enabled,
                test: &test_options,
                pattern_failure,
                snapshot,
            },
        });
    }
    // Plan -> PlannedRequest -> hand-over -> finalize -> execute (L2-W4);
    // or the plan of a saved snapshot covering these labels
    // (crate::snapshot::derive).
    let derived = derived_hit(
        &mut snapshot,
        bazel_rs::snapshot::derive::Request {
            command: bazel_rs::request::RequestCommand::Build,
            build: &labels,
            runs: &[],
            trees: true,
            execute: !no_build,
            keep_going: test_options.keep_going,
        },
        None,
    );
    let planned = match derived {
        Some(planned) => planned,
        None => plan_request(
            std::mem::ManuallyDrop::into_inner(engine),
            bazel_rs::engine::RequestSpec::build(&labels),
            &mut snapshot,
        ),
    };
    build_tail(
        planned,
        BuildTail {
            cache: &cache,
            jobs,
            action_dump: action_dump.as_deref(),
            remote_enabled,
            loading_threads: loading_threads_for_report(
                &command,
                loading_phase_threads,
                &query_options,
                memory_limit_mb,
            ),
            memory_limit_mb,
            pattern_failure,
            snapshot,
            keep_going: test_options.keep_going,
            run: false,
        },
    )
}

/// `bazel-rs info [KEY...]` (crate::info, docs/INFO.md). InfoCommand
/// inherits the build options (`inheritsOptionsFrom = BuildCommand`, rc
/// `build` lines included) and never loads, analyzes or fetches: no
/// module resolution, no lockfile, no snapshot, no memory watchdog.
/// `bazel-rs gc [--dry_run] [GC OPTIONS]` (native-only; docs/CACHE_GC.md):
/// collect the cache's garbage now, waiting for the other bazel-rs
/// processes that use it, and report what was freed. The policy is the one
/// a `build` here would apply at its end: the garbage collection options of
/// the rc files' `build` (and `common`) lines and of the command line; the
/// rc files' other options are not this command's.
fn gc_command(
    line: &bazelrc::CommandLine,
    options: &bazelrc::Expanded,
    cwd: &Path,
    root: &Path,
) -> Result<(), String> {
    // Errors in Bazel's parse order; the values below in priority order.
    let mut validated = bazel_rs::cache_gc::GcOptions::default();
    let mut dry_run = false;
    for (step, _) in &options.steps {
        let unit = match step {
            bazelrc::Step::Fail(error) => return Err(error.clone()),
            bazelrc::Step::Unit(unit) => unit,
        };
        let arg = unit.option.text.as_str();
        let next = unit.value.as_ref().map(|value| value.text.as_str());
        if !unit.option.from_rc() && matches!(arg, "--dry_run" | "--dry-run") {
            dry_run = true;
            continue;
        }
        match bazel_rs::rc_options::gc_option(&mut validated, arg, next)? {
            Some(_) => {}
            None if unit.option.from_rc() => {}
            None => {
                return Err(format!(
                    "unsupported option {arg:?} for gc (it takes --dry_run and the garbage collection options --experimental_disk_cache_gc_max_size, --experimental_disk_cache_gc_max_age and --repo_contents_cache_gc_max_age)"
                ));
            }
        }
    }
    // The values in priority order (an rc line before the command line).
    let mut ordered = bazel_rs::cache_gc::GcOptions::default();
    for unit in &options.priority {
        let arg = unit.option.text.as_str();
        let next = unit.value.as_ref().map(|value| value.text.as_str());
        let _ = bazel_rs::rc_options::gc_option(&mut ordered, arg, next);
    }
    if let Some(argument) = options.residue.first() {
        return Err(format!("gc takes no arguments; got {:?}", argument.text));
    }
    let cache = match line.cache_dir.clone().map(PathBuf::from) {
        Some(cache) => cache,
        None => bazel_rs::worktree::detect(root).default_cache(),
    };
    let cache = if cache.is_absolute() {
        cache
    } else {
        cwd.join(cache)
    };
    if !cache.is_dir() {
        println!("No cache at {}: nothing to collect", cache.display());
        return Ok(());
    }
    let report = bazel_rs::cache_gc::collect_now(&cache, &ordered, dry_run);
    println!("Garbage collection of {}:", cache.display());
    for (category, counts) in &report.categories {
        println!(
            "  {category:<12} {} of {} entries, {} of {}",
            counts.deleted,
            counts.entries,
            bazel_rs::cache_gc::display_bytes(counts.deleted_bytes),
            bazel_rs::cache_gc::display_bytes(counts.bytes),
        );
    }
    if let Some(budget) = report.budget {
        println!(
            "  size budget  {}",
            bazel_rs::cache_gc::display_bytes(budget)
        );
    }
    match report.ceiling {
        Some(ceiling) => println!(
            "  hard ceiling {}{}",
            bazel_rs::cache_gc::display_bytes(ceiling),
            match (report.over_ceiling, report.in_use_over) {
                (true, Some(in_use)) => format!(
                    " (exceeded: recently used entries went too; {} left in use)",
                    bazel_rs::cache_gc::display_bytes(in_use)
                ),
                (true, None) => " (exceeded: recently used entries went too)".to_owned(),
                (false, _) => String::new(),
            }
        ),
        None if report.ceiling_once_sized => println!("  hard ceiling once every entry is sized"),
        None => {}
    }
    println!("{}", capitalized(&report.summary()));
    println!("  ({})", report.phase_summary());
    Ok(())
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn info_command(
    line: &bazelrc::CommandLine,
    options: &bazelrc::Expanded,
    cwd: &Path,
    root: PathBuf,
) -> Result<(), String> {
    fn parse(
        native: &mut NativeOptions,
        info: &mut bazel_rs::info::Options,
        unit: &bazelrc::Unit,
    ) -> Result<(), String> {
        let arg = unit.option.text.as_str();
        let next = unit.value.as_ref().map(|value| value.text.as_str());
        match info.parse(arg, next)? {
            Some(used) => {
                if let (Some(value), false) = (next, used) {
                    return Err(format!(
                        "internal error: {arg} took the separate value {value:?} but its native parser did not consume it"
                    ));
                }
                Ok(())
            }
            None if bazel_rs::flag_alias::definition_value(unit).is_some() => Ok(()),
            None => native.parse("build", unit),
        }
    }
    // The inherited build options' flag aliases (`--flag_alias`, checked
    // and applied by the first pass; B58).
    let aliased = first_pass_flag_alias_options(options, "info");
    // Errors in Bazel's parse order, values in priority order (like the
    // other commands).
    for (step, position) in &aliased.steps {
        let result = match step {
            bazelrc::Step::Fail(error) => Err(error.clone()),
            bazelrc::Step::Unit(unit) => parse(
                &mut NativeOptions::new("build"),
                &mut bazel_rs::info::Options::default(),
                unit,
            ),
        };
        if let Err(error) = result {
            return Err(early_exit(options, &error, *position));
        }
    }
    let mut native = NativeOptions::with_startup("build", line);
    let mut info = bazel_rs::info::Options::default();
    for unit in &aliased.priority {
        parse(&mut native, &mut info, unit)?;
    }
    bazel_rs::client_env::install(client_env_overrides(&aliased));
    announce(options);
    for warning in native.configuration.warnings() {
        warn(warning);
    }
    // Label-typed options convert without the main repository mapping (no
    // module resolution): no info value depends on a label's repository.
    let labels = |text: &str| {
        bazel_rs::configuration::parse_canonical_option_label(text)
            .or_else(|error| bazel_rs::label::deferred_label(text, "", "").ok_or(error))
    };
    let top = native.configuration.configuration(&labels)?;
    let mnemonic = bazel_rs::config_registry::mnemonic(&top, &top)?;
    let configuration = &top.native;
    let target_cpu = (configuration.platforms.as_slice()
        == [bazel_rs::configuration::default_host_platform()])
    .then(|| bazel_rs::info::host_platform_cpu().to_owned());
    // CommandEnvironment (:350-383): the inherited --action_env and
    // --test_env names with their client values.
    let client = |entries: &[bazel_rs::action_env::EnvVar]| {
        let mut names = std::collections::BTreeSet::new();
        for entry in entries {
            match entry {
                bazel_rs::action_env::EnvVar::Inherit(name) => {
                    names.insert(name.clone());
                }
                bazel_rs::action_env::EnvVar::Set(name, _)
                | bazel_rs::action_env::EnvVar::Unset(name) => {
                    names.remove(name);
                }
            }
        }
        names
            .into_iter()
            .filter_map(|name| bazel_rs::client_env::var(&name).map(|value| (name, value)))
            .collect::<Vec<_>>()
    };
    let mut test_inherited = Vec::new();
    for entry in &configuration.test_env {
        if let bazel_rs::action_env::EnvVar::Inherit(name) = entry {
            test_inherited.push(bazel_rs::action_env::EnvVar::Inherit(name.clone()));
        }
    }
    let resolver = &native.resolver;
    // StarlarkSemantics.toString: the non-default entries by their key, a
    // boolean's key prefixed with its default (`+` true, `-` false;
    // crate::info strips the prefix after sorting).
    let mut starlark_semantics: Vec<String> = [
        (
            "-experimental_cc_shared_library",
            resolver.java_semantics.experimental_cc_shared_library,
        ),
        (
            "-experimental_google_legacy_api",
            resolver.java_semantics.google_legacy_api,
        ),
        (
            "-incompatible_disable_non_executable_java_binary",
            resolver.java_semantics.disable_non_executable_java_binary,
        ),
        (
            "-incompatible_disable_starlark_host_transitions",
            resolver.disable_starlark_host_transitions,
        ),
        (
            "-incompatible_java_info_merge_runtime_module_flags",
            resolver.java_semantics.java_info_merge_runtime_module_flags,
        ),
        (
            "-incompatible_no_implicit_file_export",
            resolver.no_implicit_file_export,
        ),
        (
            "-incompatible_use_cc_configure_from_rules",
            native.rc.use_cc_configure_from_rules_cc,
        ),
    ]
    .into_iter()
    .filter(|(_, value)| *value)
    .map(|(name, value)| format!("{name}={value}"))
    .collect();
    if resolver.allow_empty_glob {
        starlark_semantics.push("+incompatible_disallow_empty_glob=false".to_owned());
    }
    if let Some(mode) = native.rc.starlark_utf8.filter(|mode| *mode != "WARNING") {
        starlark_semantics.push(format!("incompatible_enforce_starlark_utf8={mode}"));
    }
    if native.rc.proto_toolchain_resolution == Some(false) {
        starlark_semantics.push("+incompatible_enable_proto_toolchain_resolution=false".to_owned());
    }
    // The ceiling a build would install (main's policy), not installed.
    let explicit_mb = match native.memory_limit_mb {
        Some(mb) => Some(bazel_rs::memory_limit::validate_cap_mb(mb)?),
        None => std::env::var("BAZEL_RS_MAX_MEMORY_MB")
            .ok()
            .and_then(|value| bazel_rs::memory_limit::parse_cap_mb(&value)),
    };
    let memory_limit_mb = bazel_rs::memory_limit::effective_cap(explicit_mb).map(|(mb, _)| mb);
    // The cache of `run` (crate::worktree: a linked git worktree's default
    // is its main checkout's) and the workspace's state directory in it, the
    // output base (docs/WORKTREES.md); read only, nothing is created.
    let cache = command_cache(line, cwd, &root);
    let output_base = bazel_rs::worktree::output_base_for(&cache, &root);
    let root_for_info = root.clone();
    let context = bazel_rs::info::Context {
        workspace: root,
        cache,
        output_base,
        mnemonic,
        compilation_mode: configuration.compilation_mode.to_owned(),
        target_cpu,
        defines: configuration.define.clone(),
        client_action_env: client(&configuration.action_env),
        client_test_env: client(&test_inherited),
        starlark_semantics,
        memory_limit_mb,
        repository_cache: native
            .rc
            .repository_cache
            .as_deref()
            .map(|value| bazel_rs::repository_cache::resolve(value, &root_for_info)),
    };
    let keys: Vec<String> = options.residue.iter().map(|arg| arg.text.clone()).collect();
    let outcome = bazel_rs::info::run(&context, &info, &keys, &mut std::io::stdout().lock())?;
    if let Some(message) = outcome.unknown {
        // ExitCode.COMMAND_LINE_ERROR, InfoCommand.Code.KEY_NOT_RECOGNIZED.
        eprintln!("ERROR: {message}");
        exit(2);
    }
    Ok(())
}

/// What the end of `build` reads besides the planned request.
struct BuildTail<'a> {
    cache: &'a Path,
    jobs: usize,
    action_dump: Option<&'a Path>,
    remote_enabled: bool,
    /// The effective loading-thread count, for the repository timing report.
    loading_threads: usize,
    memory_limit_mb: Option<u64>,
    /// The target pattern phase's failure (a test suite's expansion error,
    /// [`pattern_phase_failure`]): the build runs, then the command fails.
    /// Always `None` on a snapshot hit (such a run is never saved).
    pattern_failure: Option<&'static str>,
    snapshot: bazel_rs::snapshot::Scope,
    /// `--keep_going` (docs/KEEP_GOING.md).
    keep_going: bool,
    /// `run --keep_going` of targets RunCommand.validateTargets rejected
    /// (built anyway): a failed build ends with `Build failed. Not running
    /// target`.
    run: bool,
}

/// `build` after planning, on a full analysis and on a snapshot hit alike:
/// finalize, execute, report.
fn build_tail(planned: Planned, tail: BuildTail<'_>) -> Result<(), String> {
    let BuildTail {
        cache,
        jobs,
        action_dump,
        remote_enabled,
        loading_threads,
        memory_limit_mb,
        pattern_failure,
        snapshot,
        keep_going: keep_going_requested,
        run,
    } = tail;
    report_keep_going_errors(&planned.request);
    // OutputFilteringModule.targetParsingComplete: --auto_output_filter's
    // packages of the requested targets (crate::output_filter).
    if let Ok(request) = &planned.request {
        bazel_rs::output_filter::set_targets(
            request
                .requested
                .iter()
                .map(|(label, _)| label.package.as_str()),
        );
    }
    update_convenience_symlinks(&planned);
    // Planning succeeded: a failure below is execution's, and the analysis
    // is saved anyway (crate::snapshot::Scope::execution_failed).
    let planned_ok = planned.request.is_ok();
    let requested = planned.requested;
    let input_failure = planned.input_failure;
    let analysis_failure = planned.analysis_failure;
    let result = planned.request.and_then(|request| {
        bazel_rs::request::execute(
            request,
            planned.status,
            &bazel_rs::request::ExecuteOptions {
                cache,
                jobs,
                action_dump,
            },
        )
    });
    // After analysis and execution (review i20): repositories demanded while
    // analyzing — most of a build's — are counted too, which a report
    // printed after target-pattern selection missed.
    bazel_rs::repository_store::timing::report(loading_threads);
    // Analysis errors (and a failed planning's warnings) precede the result,
    // also when the build fails.
    report_diagnostics(planned.diagnostics);
    let (summary, keep_going) = match result {
        Ok(executed) => {
            let keep_going = executed.keep_going.filter(|result| {
                report_keep_going(result, executed.execute);
                result.failed()
            });
            let mut summary = executed.summary;
            // An incompatible target requested explicitly fails at its
            // completion under Skymeld: BuildResultPrinter names it (genuine
            // 9.3.1 capture tests/fixtures/fatal_console,
            // `build_incompatible_kg`).
            if executed.execute
                && let Some(result) = &keep_going
            {
                for label in result.plan.incompatible.keys() {
                    if !summary.failed_targets.contains(label) {
                        summary.failed_targets.push(label.clone());
                    }
                }
            }
            (summary, keep_going)
        }
        Err(error) => {
            if planned_ok {
                snapshot.execution_failed(&error);
            } else {
                snapshot.failed(&error);
            }
            // B106: genuine's analysis failure, or its failed action for
            // missing inputs (crate::failure_console).
            if !planned_ok {
                let tail = if run {
                    EarlyTail::Run
                } else {
                    EarlyTail::Build
                };
                if let Some(failed) = &input_failure {
                    fail_inputs(tail, &error, &requested, failed, &[], None)?;
                } else {
                    let execute = !NO_BUILD.load(std::sync::atomic::Ordering::Relaxed);
                    fail_analysis(tail, &error, &requested, &analysis_failure, execute)?;
                }
            }
            return Err(error);
        }
    };
    // `fetch TARGET...` (TargetFetcher): a no-build build that reports only
    // that the repositories are fetched.
    let fetch = FETCH_TARGETS.load(std::sync::atomic::Ordering::Relaxed);
    if !fetch {
        // `run` reports its built targets on stderr (its stdout is the
        // program's).
        bazel_rs::build_results::print(
            &summary,
            if run {
                bazel_rs::build_results::NativeLines::Stderr
            } else {
                bazel_rs::build_results::NativeLines::Stdout
            },
        )?;
    }
    if fetch {
        // No native summary: fetch reports the fetched repositories only.
    } else {
        action_summary(&summary, remote_enabled);
    }
    bazel_rs::memory_limit::report_peak(memory_limit_mb);
    // A failed action (reported when it failed, crate::action_console)
    // fails the build once the results and the summary printed.
    if summary.action_failed {
        snapshot.execution_failed("an action failed");
        bazel_rs::snapshot::hit::heal_after_failure(None);
        bazel_rs::progress::failed_build_summary();
        build_did_not_complete();
        if run {
            eprintln!("ERROR: Build failed. Not running target");
        }
        write_lockfile();
        bazel_rs::digest_memo::finish();
        exit(failure_exit_code());
    }
    // --keep_going: a build with failures fails once everything else built.
    if let Some(result) = keep_going {
        snapshot.execution_failed("the --keep_going build failed");
        bazel_rs::snapshot::hit::heal_after_failure(None);
        let detail = keep_going_failure_detail(&result, pattern_failure);
        if let Some(message) = detail {
            eprintln!("ERROR: {message}");
        }
        bazel_rs::progress::failed_build_summary();
        build_did_not_complete();
        if run {
            eprintln!("ERROR: Build failed. Not running target");
        }
        write_lockfile();
        bazel_rs::digest_memo::finish();
        // An environmental failure of a strategy (a sandbox setup failure,
        // a worker spawn's IOException) is exit code 36 under --keep_going
        // too. `build` reports the failure detail in BuildFinished (genuine
        // 9.3.1 capture tests/fixtures/fatal_console; `run` and `test`
        // report none).
        let code = failure_exit_code();
        let code = finish_reports(code, detail.filter(|_| !run));
        exit(code);
    }
    snapshot.finish();
    // BuildView.createAnalysisFailureDetail (analysis/BuildView.java:760-776):
    // a test suite's expansion error fails the command once it has built.
    if let Some(message) = pattern_failure {
        eprintln!("ERROR: {message}");
        if keep_going_requested {
            bazel_rs::progress::failed_build_summary();
            build_did_not_complete();
        }
        write_lockfile();
        bazel_rs::digest_memo::finish();
        // `build` reports the failure detail in BuildFinished (genuine 9.3.1
        // capture tests/fixtures/fatal_console, `build_*_kg`).
        let code = finish_reports(1, (!run).then_some(message));
        exit(code);
    }
    if fetch {
        write_lockfile();
        // Genuine prints the build's summary first (the progress display's,
        // when it is on), then the fetch result.
        bazel_rs::progress::finish(0);
        bazel_rs::note!(
            "INFO: All external dependencies for the requested targets fetched successfully."
        );
    }
    Ok(())
}

/// What the tails of `build`, `test` and `run` read besides a planned
/// request that skipped the full analysis (a snapshot hit, an incremental
/// analysis): no target pattern phase failure (such a run is never saved).
struct PlannedTails<'a> {
    command: &'a str,
    rest: &'a [String],
    cache: &'a Path,
    jobs: usize,
    root: &'a Path,
    cwd: &'a Path,
    runfiles: bazel_rs::runfiles_tree::RunfilesOptions,
    run_options: &'a bazel_rs::run_command::RunOptions,
    test_options: &'a bazel_rs::test_command::TestOptions,
    action_dump: Option<&'a Path>,
    remote_enabled: bool,
    loading_threads: usize,
    memory_limit_mb: Option<u64>,
}

impl PlannedTails<'_> {
    /// Execute `planned` like the command's own tail.
    fn finish(self, planned: Planned, snapshot: bazel_rs::snapshot::Scope) -> Result<(), String> {
        match self.command {
            "test" => test_tail(
                planned,
                Vec::new(),
                TestTail {
                    cache: self.cache,
                    jobs: self.jobs,
                    root: self.root,
                    options: self.test_options,
                    remote_enabled: self.remote_enabled,
                    pattern_failure: None,
                    snapshot,
                    loading_threads: self.loading_threads,
                },
            ),
            "run" => {
                let label = match &planned.request {
                    Ok(bazel_rs::request::PlannedRequest {
                        command: bazel_rs::request::RequestCommand::Run { label, .. },
                        ..
                    }) => label.clone(),
                    _ => {
                        return Err(
                            "internal error: the snapshot of `run` holds no run target".to_owned()
                        );
                    }
                };
                run_tail(
                    planned,
                    &label,
                    RunTail {
                        residue: &self.rest[1..],
                        cache: self.cache,
                        jobs: self.jobs,
                        root: self.root,
                        cwd: self.cwd,
                        runfiles: self.runfiles,
                        options: self.run_options,
                        remote_enabled: self.remote_enabled,
                        test: self.test_options,
                        pattern_failure: None,
                        snapshot,
                    },
                )
            }
            _ => build_tail(
                planned,
                BuildTail {
                    cache: self.cache,
                    jobs: self.jobs,
                    action_dump: self.action_dump,
                    remote_enabled: self.remote_enabled,
                    loading_threads: self.loading_threads,
                    memory_limit_mb: self.memory_limit_mb,
                    pattern_failure: None,
                    snapshot,
                    keep_going: self.test_options.keep_going,
                    run: false,
                },
            ),
        }
    }
}

/// A planned request — of the full-analysis path, handed over, or decoded
/// from a snapshot hit — with its analysis diagnostics and the workspace
/// status for its placeholders.
struct Planned {
    request: Result<bazel_rs::request::PlannedRequest, String>,
    diagnostics: bazel_rs::request::Diagnostics,
    status: bazel_rs::request::StatusSource,
    failed_skipped: Vec<bazel_rs::label::Label>,
    /// A failed planning's top-level configuration (its mnemonic): the
    /// convenience symlinks point into it (BuildTool's finally block).
    failed_top: Option<String>,
    /// A failed planning's requested labels (its `Analysis of target 'L'
    /// failed; build aborted`, crate::failure_console).
    requested: Vec<bazel_rs::label::Label>,
    /// A failed planning failed on missing action inputs (an execution
    /// failure, [`fail_inputs`]): the requested targets it fails.
    input_failure: Option<Vec<bazel_rs::label::Label>>,
    /// A failed analysis's requested target and the others genuine reports
    /// configured ([`fail_analysis`]).
    analysis_failure: AnalysisFailure,
}

/// Which requested targets a failed analysis (without `--keep_going`)
/// reports how (B106): Skymeld analyzes the requested targets together and
/// stops at the first error; the target whose analysis failed is the one
/// the engine was analyzing (`root`: its `Analysis of target 'L' failed;
/// build aborted`, its TargetConfigured aborted ANALYSIS_FAILURE), and the
/// others are the ones that finished (`configured`: their TargetConfigured,
/// `Target L failed to build` within the `--show_result` budget, their
/// TargetComplete aborted INCOMPLETE). Native, which analyzes them in order
/// and stops at the error, counts every other requested target as finished
/// (genuine captures `build_two_dep_fail`, `build_two_visibility`,
/// `build_two_fail_first`; a test target can still be analyzing then:
/// `test_two_impl_fail`, declared) — but none after a missing dependency,
/// whose resolution fails before Skymeld configured the others (B120): those
/// are `unconfigured` (announced by the pattern's expansion, their
/// TargetConfigured aborted at the stream's end).
#[derive(Debug, Default)]
struct AnalysisFailure {
    root: Option<bazel_rs::label::Label>,
    configured: Vec<bazel_rs::label::Label>,
    unconfigured: Vec<bazel_rs::label::Label>,
}

/// Update the convenience symlinks once planning configured the top-level
/// targets, before execution (crate::convenience_symlinks): the requested
/// targets' configurations, or a failed analysis's top-level one.
fn update_convenience_symlinks(planned: &Planned) {
    match (&planned.request, &planned.failed_top) {
        (Ok(request), _) if request.execute => {
            bazel_rs::convenience_symlinks::update(&request.bep.top_level_configs());
        }
        (Err(_), Some(top)) => {
            bazel_rs::convenience_symlinks::update_after_failed_analysis(top);
        }
        _ => {}
    }
}

/// The full-analysis path of `build`, `test` and `run` (L2-W4, PLAN-L2
/// §1d): plan the request, hand it over (crate::snapshot::codec::hand_over:
/// a codec round trip under BAZEL_RS_SNAPSHOT_ROUNDTRIP=1), take its
/// diagnostics (printed after execution) and the computed workspace
/// status, then free the engine: execution and reporting read only the
/// planned request. Under BAZEL_RS_SNAPSHOT=on the capture of what planning
/// printed ends when planning returns, and the planned request is saved
/// (in the background) before its diagnostics are taken. Under
/// BAZEL_RS_SNAPSHOT=verify this full analysis may be a hit's shadow: it
/// is compared with the hit (a mismatch exits 70), and the hit's own plan
/// executes.
fn plan_request(
    mut engine: Engine,
    spec: bazel_rs::engine::RequestSpec<'_>,
    snapshot: &mut bazel_rs::snapshot::Scope,
) -> Planned {
    let spec_build = spec.build;
    let request = engine.plan_request(spec);
    snapshot.end_window();
    let request = request.and_then(bazel_rs::snapshot::codec::hand_over);
    let computed = engine.take_workspace_status();
    // Planning ran the workspace status command (a hit runs it too: the
    // snapshot records it, crate::snapshot::format::Inputs).
    let status_computed = computed.is_some();
    let status = bazel_rs::request::StatusSource::Planned(computed);
    let failed = request.is_err().then(|| bazel_rs::request::Diagnostics {
        warnings: engine.take_warnings(),
        errors: engine.take_errors(),
    });
    let failed_top = request.is_err().then(|| engine.top_mnemonic());
    let requested = if request.is_err() {
        spec_build.to_vec()
    } else {
        Vec::new()
    };
    let input_failure = if request.is_err() {
        engine.take_input_failure()
    } else {
        None
    };
    // An analysis failure's requested target (the engine's) and the others
    // ([`AnalysisFailure`]); not a missing input's (execution's).
    let mut analysis_failure = AnalysisFailure {
        root: if request.is_err() && input_failure.is_none() {
            engine.take_analysis_failed_root()
        } else {
            None
        },
        ..AnalysisFailure::default()
    };
    // A missing dependency (TargetUtils.formatMissingEdge: a package or
    // repository that does not resolve, a target that does not exist) fails
    // the evaluation while the dependency is being resolved, before Skymeld
    // finished configuring the others: genuine reports none of them
    // configured (no `Target L failed to build`, their TargetConfigured
    // aborted; B120, genuine 9.3.1: tests/fixtures/unresolved_repo_deps
    // `build_two_*`).
    let missing_edge = request
        .as_ref()
        .err()
        .is_some_and(|error| bazel_rs::failure_console::missing_edge(error));
    if let Some(root) = &analysis_failure.root {
        let others = spec_build
            .iter()
            .filter(|label| *label != root)
            .cloned()
            .collect();
        if missing_edge {
            analysis_failure.unconfigured = others;
        } else {
            analysis_failure.configured = others;
        }
    }
    let failed_skipped = if request.is_err() {
        let (skipped, plan) = engine.failed_compatibility_results(&analysis_failure.configured);
        analysis_failure
            .configured
            .retain(|label| !skipped.contains(label));
        bazel_rs::bep::failed_compatibility(
            plan,
            analysis_failure
                .root
                .iter()
                .map(|root| {
                    bazel_rs::failure_console::label_texts(std::slice::from_ref(root)).remove(0)
                })
                .collect(),
        );
        skipped
    } else {
        Vec::new()
    };
    release_engine(engine);
    if let Some(verify) = snapshot.verify.take() {
        // Compared before its diagnostics are taken (they are part of the
        // planned request's encoding). A mismatch (reported, logged, the
        // snapshot removed; strict: exit 70) executes this full analysis's
        // own plan below, unsaved.
        match (*verify).conclude(&request, failed.as_ref(), status_computed) {
            bazel_rs::snapshot::verify::Concluded::Agreed(hit) => {
                bazel_rs::perf_mark("snapshot.verified");
                drop(request);
                return planned_hit(hit, snapshot);
            }
            bazel_rs::snapshot::verify::Concluded::Disagreed => {
                bazel_rs::perf_mark("snapshot.verify_mismatch");
            }
        }
    }
    let (diagnostics, request) = match request {
        Ok(mut request) => {
            snapshot.planned(&request, status_computed);
            (printed_warnings(request.take_diagnostics()), Ok(request))
        }
        Err(error) => (failed.unwrap_or_default(), Err(error)),
    };
    Planned {
        request,
        diagnostics,
        status,
        failed_skipped,
        failed_top,
        requested,
        input_failure,
        analysis_failure,
    }
}

/// What an incremental analysis reads from the command besides the
/// engine (crate::snapshot::incremental).
struct IncrementalContext<'a> {
    patterns: &'a [String],
    /// TargetPattern.Parser's relative directory.
    relative_directory: &'a str,
    /// A `build` (its requested labels may change).
    build: bool,
    expand_test_suites: bool,
    lockfile_gate: &'a LockfileGate,
    status: &'a bazel_rs::workspace_status::WorkspaceStatusOptions,
    workspace: &'a Path,
}

/// The incremental analysis of a missed `build` (docs/INCREMENTAL_ANALYSIS.md,
/// tier A; crate::snapshot::incremental): reload the packages whose inputs
/// changed; when their targets changed, analyze the requested targets that
/// reach them (in this engine, its stderr kept apart) and splice the result
/// into the saved plan; save the merged snapshot; print what the full
/// analysis prints while planning. `Err` names why the full analysis must
/// run instead (the caller executes it in a fresh process).
/// Why an incremental analysis did not finish.
enum IncrementalFallback {
    /// Before any analysis, with nothing printed: the full analysis runs
    /// on in this process.
    InProcess(String),
    /// After the partial analysis (or a print): in a fresh process.
    Reexec(String),
}

fn incremental_build(
    engine: &mut Engine,
    mut candidate: bazel_rs::snapshot::incremental::Candidate,
    context: IncrementalContext<'_>,
    snapshot: &mut bazel_rs::snapshot::Scope,
) -> Result<Planned, IncrementalFallback> {
    use bazel_rs::snapshot::incremental;
    let kept_before = bazel_rs::snapshot::capture::kept_len();
    // Before the partial analysis: a failure continues in this process
    // when the reload printed nothing (its capture then forwards again).
    let early = |reason: String| {
        if bazel_rs::snapshot::capture::kept_len() == kept_before
            && bazel_rs::snapshot::capture::promote_to_tee()
        {
            IncrementalFallback::InProcess(reason)
        } else {
            IncrementalFallback::Reexec(reason)
        }
    };
    let started = std::time::Instant::now();
    let explain = bazel_rs::snapshot::explain();
    let timing = bazel_rs::diagnostic_switch(std::env::var_os("BAZEL_RS_TIMING"));
    let strict_patterns = context.patterns.iter().any(|pattern| {
        pattern.ends_with(":*")
            || pattern.ends_with(":all-targets")
            || pattern.ends_with(":all-targets/")
    });
    // (The repository verdict is carried across the miss only for the
    // partial analysis, incremental_finish: a full analysis continuing in
    // this process runs every warm check, recording what they observe.)
    let old_roots: std::collections::BTreeMap<String, std::path::PathBuf> = candidate
        .index
        .repository_roots
        .iter()
        .filter(|(name, _)| candidate.repositories.contains(name))
        .map(|(name, root)| (name.clone(), root.0.clone()))
        .collect();
    // A repository one of whose recorded inputs changed runs again; its
    // tree must hold what it held (Skyframe's change pruning of
    // repository values): then nothing it feeds changed.
    let mut replaced_roots: Vec<(String, std::path::PathBuf, std::path::PathBuf)> = Vec::new();
    for (name, old) in &old_roots {
        let new = engine
            .repository_root_now(name)
            .map_err(|error| early(format!("repository @@{name} does not run again: {error}")))?;
        if new != *old {
            match bazel_rs::repository_store::same_tree_contents(old, &new) {
                Ok(true) => {}
                Ok(false) => {
                    return Err(early(format!(
                        "repository @@{name} ran again and published other contents"
                    )));
                }
                Err(error) => {
                    return Err(early(format!(
                        "repository @@{name} ran again: its trees cannot be compared: {error}"
                    )));
                }
            }
        }
        replaced_roots.push((name.clone(), old.clone(), new));
    }
    // Edited `.bzl` modules whose code did not change (comments only):
    // nothing they define or load changed. Read again (the merged INPUTS
    // record what was read now).
    if !candidate.edited.is_empty() {
        let mut edited = candidate.edited.clone();
        for id in &candidate.edited {
            let module = &candidate.index.modules[*id as usize];
            let path = candidate
                .index
                .main_root
                .join(&module.label.package)
                .join(&module.label.name);
            if let (Some(code), Ok(bytes)) = (module.code, bazel_rs::observed_fs::read(&path))
                && incremental::code_digest(&bytes) == code
            {
                edited.remove(id);
            }
        }
        if edited != candidate.edited {
            let (modules, bzl) =
                incremental::bzl_attribution(&candidate.index, &edited).map_err(early)?;
            candidate.modules = modules;
            candidate.bzl = bzl;
            candidate.edited = edited;
        }
    }
    let mut changed = incremental::Changed {
        packages: Default::default(),
        fingerprints: Default::default(),
        pruned: 0,
        relabeled: Default::default(),
        names: Default::default(),
    };
    let reloaded: Vec<u32> = candidate
        .loaded
        .iter()
        .chain(candidate.content.iter())
        .chain(candidate.bzl.iter())
        .copied()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    // The requested labels may change with a plain `build` pattern phase.
    let relabel_allowed: Result<(), String> = if !context.build {
        Err("the requested labels of a test or run never change".to_owned())
    } else if candidate.index.patterns.is_none() {
        Err(
            "the target pattern phase was not a plain build's (tag filters, tests, test suites)"
                .to_owned(),
        )
    } else if candidate.index.root_entries.len() != candidate.index.labels.len() + 1 {
        Err("the saved index has no root entries".to_owned())
    } else {
        Ok(())
    };
    // Loaded on the loading-phase-threads pool, committed in order.
    let ids: Vec<bazel_rs::label::PackageId> = reloaded
        .iter()
        .map(|id| bazel_rs::label::PackageId {
            repository: String::new(),
            package: candidate.index.packages[*id as usize].package.clone(),
        })
        .collect();
    let fingerprints = engine
        .package_fingerprints(&ids)
        .map_err(|(package, error)| {
            IncrementalFallback::Reexec(format!(
                "package //{} does not load: {error}",
                package.package
            ))
        })?;
    for (id, (fingerprint, printed)) in reloaded.iter().zip(fingerprints) {
        incremental::compare_package(
            &candidate,
            *id,
            fingerprint,
            printed,
            strict_patterns,
            &relabel_allowed,
            &mut changed,
        )
        .map_err(early)?;
    }
    // The requested labels of the packages whose targets were added,
    // removed or renamed: the pattern phase's selection of them now.
    let relabel = if changed.relabeled.is_empty() {
        None
    } else {
        let covered = candidate.index.patterns.clone().unwrap_or_default();
        let mut selections = std::collections::BTreeMap::new();
        for id in &changed.relabeled {
            if candidate.index.suite_packages.contains(id) {
                return Err(early(format!(
                    "package //{}: its targets changed, and a test suite's expansion read it",
                    candidate.index.packages[*id as usize].package
                )));
            }
            let positions: std::collections::BTreeSet<u32> = covered
                .iter()
                .filter(|(_, package)| package == id)
                .map(|(position, _)| *position)
                .collect();
            let package = bazel_rs::label::PackageId {
                repository: String::new(),
                package: candidate.index.packages[*id as usize].package.clone(),
            };
            let selection = engine
                .package_selection(
                    context.patterns,
                    context.relative_directory,
                    &positions,
                    &package,
                    context.expand_test_suites,
                )
                .map_err(|error| {
                    early(format!(
                        "the target patterns' selection of //{} cannot be computed: {error}",
                        package.package
                    ))
                })?;
            selections.insert(*id, selection);
        }
        Some(incremental::relabel(&candidate.index, &selections).map_err(early)?)
    };
    let reloaded_at = started.elapsed();
    let dirty = incremental::dirty_labels(
        &candidate.index,
        &changed.packages,
        &changed.names,
        &candidate.modules,
        relabel.as_ref(),
    )
    .map_err(early)?;
    incremental_finish(
        engine,
        candidate,
        context,
        snapshot,
        IncrementalPlan {
            started,
            reloaded_at,
            changed,
            dirty,
            relabel: relabel.unwrap_or_default(),
            replaced_roots,
            explain,
            timing,
        },
    )
    .map_err(IncrementalFallback::Reexec)
}

/// What the window's `INFO: Analyzed …` and `INFO: Found …` lines count:
/// the requested labels, packages loaded, targets configured, aspect
/// applications.
type WindowCounts = (Vec<bazel_rs::label::Label>, usize, usize, usize);

/// What [`incremental_build`] decided before its partial analysis.
struct IncrementalPlan {
    started: std::time::Instant,
    reloaded_at: std::time::Duration,
    changed: bazel_rs::snapshot::incremental::Changed,
    dirty: bazel_rs::snapshot::incremental::Dirty,
    /// The requested labels' change (none: [`Default`]).
    relabel: bazel_rs::snapshot::incremental::Relabel,
    /// (repository, old root, new root) of the repositories that ran again.
    replaced_roots: Vec<(String, std::path::PathBuf, std::path::PathBuf)>,
    explain: bool,
    timing: bool,
}

/// The partial analysis, the splice and the save of [`incremental_build`].
fn incremental_finish(
    engine: &mut Engine,
    candidate: bazel_rs::snapshot::incremental::Candidate,
    context: IncrementalContext<'_>,
    snapshot: &mut bazel_rs::snapshot::Scope,
    plan: IncrementalPlan,
) -> Result<Planned, String> {
    use bazel_rs::snapshot::incremental;
    let IncrementalPlan {
        started,
        reloaded_at,
        changed,
        dirty:
            incremental::Dirty {
                labels,
                dirty,
                removed,
                cost,
            },
        relabel,
        replaced_roots,
        explain,
        timing,
    } = plan;
    let incremental::Candidate {
        inputs,
        mut window,
        request: full,
        index,
        changed: changed_observations,
        key,
        ..
    } = candidate;
    // The lookup validated every repository tree the saved analysis
    // reused, and no recorded input of a repository changed but those of
    // the repositories that ran again: the others' warm checks are not run
    // again (docs/INCREMENTAL_ANALYSIS.md).
    bazel_rs::repository_store::carry_verified_trees(
        inputs
            .recording
            .repositories
            .iter()
            .filter(|tree| tree.kind == "direct")
            .filter(|tree| !replaced_roots.iter().any(|(_, old, _)| *old == tree.root))
            .map(|tree| tree.root.clone()),
    );
    let relabels = relabel.changes();
    let new_labels: Vec<bazel_rs::label::Label> = if relabels {
        relabel.labels.clone()
    } else {
        index.labels.clone()
    };
    // The window's `INFO: Analyzed …` counts of the saved analysis.
    let window_counts = |index: &incremental::Index, aspects: usize| {
        (
            index.labels.clone(),
            index
                .packages
                .iter()
                .filter(|package| package.loaded)
                .count(),
            index.root_entries.last().copied().unwrap_or(0) as usize,
            aspects,
        )
    };
    let mut counts: Option<(WindowCounts, WindowCounts)> = None;
    // The keys analyzed again (identities: the merged index compacts).
    let mut analyzed_identities: Vec<incremental::IndexKey> = dirty
        .iter()
        .map(|key| index.keys[*key as usize].clone())
        .collect();
    let (request, merged, status) = if labels.is_empty() && !relabels && removed.is_empty() {
        // Nothing the request analyzes changed (a comment, an unused
        // target): the saved plan stands.
        let needs_status = inputs.workspace_status || full.has_status_placeholders();
        let status =
            bazel_rs::snapshot::hit::quiet_status(context.status, context.workspace, needs_status)?;
        bazel_rs::progress::arm_summary();
        let merged = incremental::merge_index(index, &dirty, None, &changed.fingerprints);
        (full, merged, status)
    } else {
        // The command's request of the re-analyzed labels: `test` runs
        // the tests among them, `run` its target's executable (and the
        // runner's) with its test properties looked up again.
        use bazel_rs::request::RequestCommand;
        let requested: std::collections::HashSet<&bazel_rs::label::Label> = labels.iter().collect();
        let (command, runs, trees) = match &full.command {
            RequestCommand::Build => (RequestCommand::Build, Vec::new(), true),
            RequestCommand::Test { tests, .. } => {
                let tests: Vec<_> = tests
                    .iter()
                    .filter(|test| requested.contains(&test.label))
                    .cloned()
                    .collect();
                let runs = tests.iter().map(|test| test.label.clone()).collect();
                (
                    RequestCommand::Test {
                        build: labels.clone(),
                        tests,
                    },
                    runs,
                    false,
                )
            }
            RequestCommand::Run { label, test } => {
                for dirty in &labels {
                    if let bazel_rs::engine::Runnable::No = engine.runnable(dirty)? {
                        return Err(format!("{dirty} is no longer executable"));
                    }
                }
                let test = if requested.contains(label) {
                    engine.test_rule_info(label).map(|info| {
                        info.map(|(info, location)| bazel_rs::request::PlannedTest {
                            label: label.clone(),
                            display: engine.display_label(label),
                            info,
                            location,
                        })
                    })
                } else {
                    test.clone()
                };
                (
                    RequestCommand::Run {
                        label: label.clone(),
                        test,
                    },
                    labels.clone(),
                    true,
                )
            }
        };
        drop(requested);
        let (sub, sub_index, status) = if labels.is_empty() {
            // Only removed labels: nothing to analyze.
            let needs_status = inputs.workspace_status || full.has_status_placeholders();
            let status = bazel_rs::snapshot::hit::quiet_status(
                context.status,
                context.workspace,
                needs_status,
            )?;
            bazel_rs::progress::arm_summary();
            (
                bazel_rs::request::PlannedRequest {
                    command,
                    execute: full.execute,
                    ..bazel_rs::request::PlannedRequest::empty()
                },
                incremental::Index {
                    top: index.top,
                    root_entries: vec![0],
                    ..incremental::Index::default()
                },
                status,
            )
        } else {
            let sub = engine.plan_request(bazel_rs::engine::RequestSpec {
                command,
                build: &labels,
                runs: &runs,
                trees,
            })?;
            let sub = bazel_rs::snapshot::codec::hand_over(sub)?;
            let status = engine.take_workspace_status();
            let sub_index = incremental::take_planned_index()
                .ok_or("the partial analysis recorded no index")?;
            (sub, sub_index, status)
        };
        let mut index = index;
        // Each added label's new targets go where its analysis would have
        // begun: before the next saved requested label's.
        let added: Vec<(u32, u32)> = relabel
            .added
            .iter()
            .map(|label| {
                let at = labels
                    .iter()
                    .position(|analyzed| analyzed == label)
                    .ok_or("an added label was not analyzed")?;
                let next = index.labels.partition_point(|old| old < label);
                let boundary = *index
                    .root_entries
                    .get(next)
                    .ok_or("the saved index has no root entries")?;
                Ok((at as u32, boundary))
            })
            .collect::<Result<_, String>>()?;
        let graph = incremental::check_graph(&mut index, &dirty, &removed, &sub_index, &added)?;
        let mut analyzed_keys = dirty.clone();
        analyzed_keys.extend(graph.new_keys.iter().copied());
        analyzed_identities.extend(
            graph
                .new_keys
                .iter()
                .map(|key| index.keys[*key as usize].clone()),
        );
        let before = window_counts(&index, graph.aspects.0);
        let spliced = incremental::splice(
            full,
            &index,
            &labels,
            &analyzed_keys,
            sub,
            &incremental::Shape {
                labels: &new_labels,
                removed: &removed,
                new_keys: &graph.new_keys,
                inserts: &graph.inserts,
                sub: &sub_index,
            },
        )?;
        let merged = incremental::merge_index(
            index,
            &analyzed_keys,
            Some((&sub_index, &graph.mapped)),
            &changed.fingerprints,
        );
        let merged = incremental::reshape_index(
            merged,
            &new_labels,
            &labels,
            Some((&sub_index, &graph.mapped)),
            &removed,
            &graph.inserts,
        );
        if merged.root_entries.len() != new_labels.len() + 1 {
            return Err("the merged index has no root entries".to_owned());
        }
        let after = window_counts(&merged, graph.aspects.1);
        if before != after {
            counts = Some((before, after));
        }
        (spliced, merged, status)
    };
    // The modules: what this run loaded replaces what the saved index
    // knew of them (a `.bzl` edit may change a module's loads, a BUILD
    // edit a package's, a re-analyzed target's rule its modules).
    let mut merged = merged;
    // The repositories that ran again: their new roots.
    for (name, _, new) in &replaced_roots {
        merged.repository_roots.retain(|(other, _)| other != name);
        merged
            .repository_roots
            .push((name.clone(), incremental::PathBufWire(new.clone())));
    }
    merged.repository_roots.sort();
    {
        let ids: std::collections::HashMap<&incremental::IndexKey, u32> = merged
            .keys
            .iter()
            .enumerate()
            .map(|(id, key)| (key, id as u32))
            .collect();
        let keys: Vec<(u32, bazel_rs::label::Label)> = analyzed_identities
            .iter()
            .filter(|key| key.config.is_some())
            .filter_map(|key| Some((*ids.get(key)?, key.label.clone())))
            .collect();
        drop(ids);
        let rules = engine.rule_modules(&keys);
        incremental::refresh_modules(
            &mut merged,
            &engine.module_graph(),
            &engine.package_loads(),
            &rules,
        );
    }
    let save = snapshot
        .save
        .as_mut()
        .ok_or("internal error: an incremental analysis without a save session")?;
    let captured = save
        .window()
        .ok_or("the partial analysis's stderr capture did not start")?;
    if captured.forwarded || !captured.complete || captured.overflowed {
        return Err("the partial analysis's stderr capture is incomplete".to_owned());
    }
    incremental::window_covers(&window, &captured.bytes)?;
    // The requested labels, or the counts, changed: the window's
    // `INFO: Analyzed …` and `INFO: Found …` lines are the full analysis's
    // (the saved ones must be what the saved counts print).
    if let Some((before, after)) = &counts {
        let lines = |(labels, packages, configured, aspects): &WindowCounts| {
            bazel_rs::progress::analysis_lines(labels, None, *packages, *configured, *aspects)
        };
        let (old, new) = (lines(before), lines(after));
        window = incremental::replace_window_lines(&window, &old, &new)?;
    }
    let recorder = bazel_rs::observed_fs::recorder().ok_or("nothing was recorded")?;
    let taints = recorder.taints();
    if let Some((taint, record)) = taints.iter().next() {
        return Err(format!(
            "the partial analysis is tainted ({}: {})",
            taint.name(),
            record.details.first().map(String::as_str).unwrap_or("")
        ));
    }
    // What changed is dropped from the saved recording: what this
    // analysis observed again replaces it, and what it did not observe the
    // full analysis would not either (every target observing inside a
    // changed package was re-analyzed).
    let mut inputs = inputs;
    // The trees the repositories that ran again replaced.
    inputs.recording.repositories.retain(|tree| {
        !replaced_roots
            .iter()
            .any(|(_, old, new)| old != new && tree.root == *old)
    });
    let changed_set: std::collections::HashSet<usize> =
        changed_observations.iter().copied().collect();
    let observations = std::mem::take(&mut inputs.recording.observations);
    // A repository that ran again superseded its selection's pointer
    // reads (what the full analysis records of them is this run's).
    let reselected = |op: &bazel_rs::observed_fs::Op| match op {
        bazel_rs::observed_fs::Op::SelectionRead(owner)
        | bazel_rs::observed_fs::Op::SelectionAbsent(owner) => {
            replaced_roots.iter().any(|(name, _, _)| name == owner)
        }
        _ => false,
    };
    inputs.recording.observations = observations
        .into_iter()
        .enumerate()
        .filter(|(at, (_, observation))| !changed_set.contains(at) && !reselected(&observation.op))
        .map(|(_, observation)| observation)
        .collect();
    context.lockfile_gate.open();
    let summary = format!(
        "incremental {key}: {} changed observation(s) in {} package(s), {} unchanged; {} configured target(s) dirty, {} requested target(s) re-analyzed; {} label(s) added, {} removed ({} target(s)); {} repository(ies) ran again unchanged; cost {cost}%; {:.1} ms (reload {:.1} ms)",
        changed_observations.len(),
        changed.packages.len(),
        changed.pruned,
        dirty.len(),
        labels.len(),
        relabel.added.len(),
        relabel.removed.len(),
        removed.len(),
        replaced_roots.len(),
        started.elapsed().as_secs_f64() * 1000.0,
        reloaded_at.as_secs_f64() * 1000.0,
    );
    if explain {
        bazel_rs::observed_fs::diag(&summary);
    }
    if timing {
        bazel_rs::snapshot::diag::line_fmt(format_args!(
            "PERF-SNAPSHOT incremental dirty={} labels={} pruned={} ms={:.3}",
            dirty.len(),
            labels.len(),
            changed.pruned,
            started.elapsed().as_secs_f64() * 1000.0
        ));
    }
    let status_computed = status.is_some();
    save.seed(bazel_rs::snapshot::save::Seed {
        inputs,
        window: window.clone(),
        index: merged,
    });
    bazel_rs::perf_mark("plan.end");
    let mut request = request;
    snapshot.planned(&request, status_computed);
    if bazel_rs::snapshot::Mode::from_env() == bazel_rs::snapshot::Mode::Verify {
        // Verify mode: the spliced snapshot is saved now and a fresh
        // process looks it up — a hit, checked against a full analysis
        // (crate::snapshot::verify) — and executes it.
        if let Some(save) = snapshot.save.take() {
            (*save).finish();
        }
        reexec(bazel_rs::snapshot::incremental::REEXEC_VERIFY);
    }
    {
        use std::io::Write as _;
        let mut stderr = std::io::stderr().lock();
        let _ = stderr
            .write_all(&bazel_rs::ui::filtered(&window))
            .and_then(|()| stderr.flush());
    }
    Ok(Planned {
        diagnostics: printed_warnings(request.take_diagnostics()),
        status: bazel_rs::request::StatusSource::Planned(status),
        request: Ok(request),
        failed_skipped: Vec::new(),
        failed_top: None,
        requested: Vec::new(),
        input_failure: None,
        analysis_failure: AnalysisFailure::default(),
    })
}

/// An incremental analysis that cannot finish: the full analysis runs in
/// a fresh process (nothing the partial analysis printed, cached or
/// counted leaks into it). Never returns.
fn reexec_fallback(snapshot: &mut bazel_rs::snapshot::Scope, reason: &str) -> ! {
    if let Some(save) = snapshot.save.as_mut() {
        // What the partial analysis printed is dropped.
        let _ = save.stop_capture();
    }
    if bazel_rs::snapshot::explain() {
        bazel_rs::observed_fs::diag(&format!(
            "incremental: falls back to the full analysis: {}",
            bazel_rs::snapshot::incremental::one_line(reason)
        ));
    }
    reexec(bazel_rs::snapshot::incremental::REEXEC_FALLBACK)
}

/// Execute this binary again with the same arguments and the marker
/// `mode` (crate::snapshot::incremental::REEXEC_VAR). Never returns.
fn reexec(mode: &str) -> ! {
    use std::io::Write as _;
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    let mut args = std::env::args_os();
    let argv0 = args.next().unwrap_or_default();
    let mut command = std::process::Command::new(bazel_rs::platform::self_exe());
    {
        use std::os::unix::process::CommandExt as _;
        command.arg0(argv0);
    }
    command
        .args(args)
        .env(bazel_rs::snapshot::incremental::REEXEC_VAR, mode);
    let error = bazel_rs::spawn_lock::exec(&mut command);
    eprintln!("bazel-rs: cannot execute itself again for the full analysis: {error}");
    exit(1)
}

/// A derived hit (crate::snapshot::derive): a saved snapshot of this
/// command's family whose targets cover the selected labels serves the
/// request. `None`: the full analysis runs (saved as before when no
/// snapshot covers the labels; unsaved when a covering one failed).
fn derived_hit(
    snapshot: &mut bazel_rs::snapshot::Scope,
    request: bazel_rs::snapshot::derive::Request<'_>,
    tests: Option<usize>,
) -> Option<Planned> {
    let lookup = snapshot.derive.take()?;
    let save = snapshot.save.take()?;
    let labels = request.build.to_vec();
    match bazel_rs::snapshot::derive::attempt(&lookup, save, request) {
        bazel_rs::snapshot::derive::Outcome::Uncovered(save) => {
            snapshot.save = Some(save);
            None
        }
        bazel_rs::snapshot::derive::Outcome::Failed => None,
        bazel_rs::snapshot::derive::Outcome::Hit(mut hit) => {
            bazel_rs::perf_mark("snapshot.hit");
            // Like a warm Bazel server: nothing configured again, the
            // packages the target pattern phase loaded.
            let mut window = Vec::new();
            for line in bazel_rs::progress::analysis_lines(
                &labels,
                tests,
                bazel_rs::progress::loaded_packages(),
                0,
                0,
            ) {
                window.extend_from_slice(line.as_bytes());
                window.push(b'\n');
            }
            hit.window_stderr = window;
            Some(planned_hit(hit, snapshot))
        }
    }
}

/// A snapshot hit's planned request (crate::snapshot::hit): what planning
/// printed is written to stderr first, then the decoded request executes
/// like a planned one, with the workspace status the hit computed; the
/// hit's session (refresh, self-healing) joins `snapshot`.
fn planned_hit(
    hit: Box<bazel_rs::snapshot::hit::Hit>,
    snapshot: &mut bazel_rs::snapshot::Scope,
) -> Planned {
    let hit = *hit;
    {
        use std::io::Write as _;
        let mut stderr = std::io::stderr().lock();
        // Filtered like the full analysis's forwarded bytes (crate::ui).
        let _ = stderr
            .write_all(&bazel_rs::ui::filtered(&hit.window_stderr))
            .and_then(|()| stderr.flush());
    }
    let mut request = hit.request;
    snapshot.hit = Some(hit.session);
    Planned {
        failed_skipped: Vec::new(),
        failed_top: None,
        requested: Vec::new(),
        input_failure: None,
        analysis_failure: AnalysisFailure::default(),
        diagnostics: printed_warnings(request.take_diagnostics()),
        status: bazel_rs::request::StatusSource::Planned(hit.status),
        request: Ok(request),
    }
}

/// Free the analysis state (packages, configured rules, the Starlark values
/// they hold) before execution (L2-W4, PLAN-L2 §5): on a background thread
/// that is never joined, so the drop overlaps execution and a drop still
/// running when the command ends is skipped (the process exits; nothing in
/// the engine has an effect on drop). A build that does not execute
/// (`--nobuild`) ends right after planning: its engine is never torn down
/// (W7, Engine::skips_teardown; planning already left its maps to the OS).
/// Measurement switches: `BAZEL_RS_DEBUG_ENGINE_DROP=inline` drops it here
/// on the main thread, `=leak` never drops it.
fn release_engine(engine: Engine) {
    match std::env::var_os("BAZEL_RS_DEBUG_ENGINE_DROP").as_deref() {
        Some(mode) if mode == "inline" => drop(engine),
        Some(mode) if mode == "leak" => std::mem::forget(engine),
        _ if engine.skips_teardown() => std::mem::forget(engine),
        _ => {
            // A thread that cannot be spawned drops the engine right here.
            // (Its Starlark modules' compiled functions drop recursively.)
            let _ = std::thread::Builder::new()
                .name("engine-drop".to_owned())
                .stack_size(bazel_rs::bazel_syntax::STARLARK_STACK)
                .spawn(move || drop(engine));
        }
    }
}

/// A planned request's diagnostics without its warnings: planning printed
/// them before `INFO: Analyzed …` (a snapshot hit replays them).
fn printed_warnings(
    mut diagnostics: bazel_rs::request::Diagnostics,
) -> bazel_rs::request::Diagnostics {
    diagnostics.warnings.clear();
    diagnostics
}

/// The analysis errors of a request (and a failed planning's warnings),
/// printed after execution, also when the build failed; an error taints the
/// snapshot recording.
fn report_diagnostics(diagnostics: bazel_rs::request::Diagnostics) {
    for warning in diagnostics.warnings {
        warn(&warning);
    }
    for error in diagnostics.errors {
        eprint_error_events(&error);
        bazel_rs::observed_fs::taint_after_window(bazel_rs::observed_fs::Taint::Errors, || {
            format!("analysis error: {error}")
        });
    }
}

/// `--keep_going` (docs/KEEP_GOING.md): the analysis's root-cause errors,
/// each once in the engine's sequential order, before execution (Bazel
/// reports them as the analysis runs, before the execution's).
fn report_keep_going_errors(request: &Result<bazel_rs::request::PlannedRequest, String>) {
    if let Ok(request) = request
        && let Some(plan) = &request.keep_going
    {
        // Each event once (B121/B122): a missing target's loading event, a
        // package's own errors (a syntax error, its `no such target`) are
        // part of every referencing rule's error; genuine reports them once
        // (one Skyframe node each), also when the target pattern phase
        // reported them. One hash lookup per event.
        let earlier = PRINTED_LOADING_EVENTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut printed: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for error in &plan.errors {
            for event in bazel_rs::failure_console::events(error) {
                let text = event.trim_end_matches('\n');
                if !earlier.contains(text) && printed.insert(text) {
                    eprint_error_event(event);
                }
            }
        }
    }
}

/// `--keep_going` after execution: each failed action's error (by action
/// id), `errors encountered while analyzing target 'L', it will not be
/// built.` per requested target whose analysis failed (with its `Analysis
/// failed` cause when a dependency failed; SkyframeErrorProcessor
/// .logOrPrintWarningsKeepGoing :671-685), and BuildView's `Build succeeded
/// for only N of M top-level targets` (:440-448).
fn report_keep_going(result: &bazel_rs::request::KeepGoingResult, execute: bool) {
    for error in &result.plan.input_errors {
        eprint_error_events(error);
    }
    for (id, error) in &result.actions {
        // An action failure printed when it happened (crate::action_console).
        if !bazel_rs::action_console::is_reported(error) {
            eprintln!("ERROR: {}", located(&format!("action '{id}': {error}")));
        }
    }
    for (label, dependency) in &result.plan.failed {
        let mut message = format!(
            "errors encountered while analyzing target '{}', it will not be built.",
            label_print(label)
        );
        if let Some(reason) = result.plan.incompatible.get(label) {
            message.push('\n');
            message.push_str(reason);
        } else if *dependency {
            message.push_str("\nAnalysis failed");
        }
        warn(&message);
    }
    let succeeded = result.succeeded();
    if 0 < succeeded && succeeded < result.plan.top_level {
        bazel_rs::note!(
            "INFO: {} succeeded for only {succeeded} of {} top-level targets",
            if execute { "Build" } else { "Analysis" },
            result.plan.top_level
        );
    }
}

/// The failure detail a failed `--keep_going` build ends with
/// (BuildTool.java:688-703, BuildView.createAnalysisFailureDetail
/// :760-784): none after an execution failure (its BuildFailedException
/// has no message), else the target pattern phase's, else `command
/// succeeded, but there were loading phase errors` when an analysis error
/// has a loading root cause (crate::failure_console::loading_root_cause),
/// else `command succeeded, but not all targets were analyzed`.
fn keep_going_failure_detail(
    result: &bazel_rs::request::KeepGoingResult,
    pattern_failure: Option<&'static str>,
) -> Option<&'static str> {
    if !result.actions.is_empty()
        || !result.unbuilt.is_empty()
        || !result.plan.input_errors.is_empty()
    {
        None
    } else if pattern_failure.is_some() {
        pattern_failure
    } else if result
        .plan
        .errors
        .iter()
        .any(|error| bazel_rs::failure_console::loading_root_cause(error))
    {
        // A missing target of a dependency's package is a loading error of
        // the analysis (SkyframeAnalysisResult.hasLoadingError; genuine
        // 9.3.1: tests/fixtures/fatal_console `build_dep_other_pkg_kg`); a
        // dependency's package or repository that does not resolve is an
        // analysis error (B113: tests/fixtures/unresolved_repo_deps).
        Some("command succeeded, but there were loading phase errors")
    } else if !result.plan.failed.is_empty() {
        Some("command succeeded, but not all targets were analyzed")
    } else {
        None
    }
}

/// Opens the MODULE.bazel.lock write (update/refresh only) once the whole
/// module resolution — the dep graph and every module extension the command
/// demanded — evaluated successfully. BazelLockFileModule.afterCommand
/// (Bazel 9.3 :63-100) writes only with BazelModuleResolutionValue,
/// BazelDepGraphValue and the lockfile value present, using the
/// SingleExtensionValues "evaluated in the current build" (:105-141). The
/// native gate is fail-closed and STRICTER than Bazel: a command that fails
/// before this point writes nothing at all, whereas genuine Bazel's
/// afterCommand combines whatever evaluated and still writes when a demanded
/// extension failed (E1c2 observation: rc=1, lockfile rewritten; expected
/// native mismatch).
struct LockfileGate {
    session: bazel_rs::registry_session::SessionHandle,
    repositories: Arc<bazel_rs::repository::RepositorySet>,
}

impl LockfileGate {
    fn open(&self) {
        let Some(session) = self.session.session() else {
            return;
        };
        // `off` and `error` never write; they keep the lazy profile and do
        // not resolve anything for the lockfile (BazelLockFileModule.
        // ENABLED_IN_MODES, :53-54).
        if !session.mode().writes() {
            return;
        }
        // The count only feeds the write-path diagnostic; Bazel prints
        // nothing here.
        let resolved = self.repositories.resolved_module_extensions();
        session.mark_module_extensions_resolved(resolved);
    }
}

/// Writes the updated lockfile when the command ends (success or error):
/// when it drops at the end of the command, or earlier through
/// [`write_lockfile`] where a command ends the process itself (`test`'s
/// exit code, `run`'s exec). BazelLockFileModule.afterCommand runs after
/// every command: genuine Bazel 9.3 writes MODULE.bazel.lock for `test`
/// (passing, failing, `--nobuild`) and `run` as for `build`.
struct LockfileWriter(bazel_rs::registry_session::SessionHandle);

/// The registry session whose updated lockfile the command still writes
/// (taken by the first [`write_lockfile`]: written once).
static LOCKFILE_SESSION: std::sync::Mutex<Option<bazel_rs::registry_session::SessionHandle>> =
    std::sync::Mutex::new(None);

impl LockfileWriter {
    fn new(session: bazel_rs::registry_session::SessionHandle) -> Self {
        *LOCKFILE_SESSION
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(session.clone());
        Self(session)
    }
}

impl Drop for LockfileWriter {
    fn drop(&mut self) {
        write_lockfile();
    }
}

/// Write the updated lockfile (if any) now; later calls do nothing. Called
/// before `test` exits with its code and before `run` replaces the process,
/// so they write it like every other command.
fn write_lockfile() {
    let session = LOCKFILE_SESSION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(warning) = session
        .as_ref()
        .and_then(|session| session.session())
        .and_then(|session| session.finish())
    {
        warn(&warning);
    }
}

/// Commands that build (`run` and `test` inherit the build options).
fn builds(command: &str) -> bool {
    command == "build" || command == "run" || command == "test"
}

/// Configuration and provider analysis does not imply an execution phase.
fn analyzes(command: &str) -> bool {
    builds(command) || command == "cquery" || command == "aquery"
}

/// AqueryProcessor: the action filters, the configured targets the
/// expression selects and their actions in the requested format.
/// The configured targets an aquery expression selects (its action
/// filters stripped).
fn aquery_selection(
    graph: &bazel_rs::engine::cquery::Graph,
    expression: &bazel_rs::query_language::Expr,
    options: &bazel_rs::aquery::Options,
    relative: &str,
) -> Result<std::collections::BTreeSet<u32>, String> {
    let stripped = bazel_rs::aquery::strip_filters(expression).map_err(|error| {
        format!(
            "Error doing post analysis query: Evaluation of query \"{expression}\" failed: {error}"
        )
    })?;
    graph.evaluate(
        &stripped,
        &options.query,
        relative,
        &mut std::collections::BTreeMap::new(),
    )
}

/// An aquery snapshot hit (docs/AQUERY.md "Snapshot"): the expression's
/// selection over the stored configured graph, the selected targets'
/// stored records, written like a cold aquery's.
fn aquery_hit(
    hit: bazel_rs::aquery_snapshot::Hit,
    expression: &bazel_rs::query_language::Expr,
    filters: &bazel_rs::aquery::Filters,
    options: &bazel_rs::aquery::Options,
    relative: &str,
    threads: usize,
) -> Result<(), String> {
    bazel_rs::perf_mark("aquery.snapshot_hit");
    let selected = aquery_selection(&hit.plan.graph, expression, options, relative)?;
    let (actions, listings) = hit.load(&selected, threads)?;
    let bazel_rs::aquery_snapshot::Hit { plan, records } = hit;
    drop(records);
    let analysis = bazel_rs::engine::aquery::Analysis::from_snapshot(
        plan.graph,
        plan.configurations,
        actions,
        listings,
    );
    bazel_rs::perf_mark("aquery.snapshot_loaded");
    let printed = aquery_output(&analysis, &selected, filters, options)?;
    bazel_rs::perf_mark("aquery.written");
    if !printed {
        // crate::aquery::interrupted.
        fail_with(8, "build interrupted");
    }
    Ok(())
}

fn aquery_output(
    analysis: &bazel_rs::engine::aquery::Analysis,
    selected: &std::collections::BTreeSet<u32>,
    filters: &bazel_rs::aquery::Filters,
    options: &bazel_rs::aquery::Options,
) -> Result<bool, String> {
    bazel_rs::perf_mark("aquery.selected");
    let dump = analysis.dump(selected, options.query.include_aspects);
    if bazel_rs::aquery::interrupted(&dump, filters, options) {
        return Ok(false);
    }
    bazel_rs::perf_mark("aquery.dump");
    let output_file = &options.query.common.output_file;
    if output_file.is_empty() {
        let mut stdout = std::io::stdout().lock();
        bazel_rs::aquery::write(&dump, filters, options, &mut stdout)
            .and_then(|()| std::io::Write::flush(&mut stdout))
            .map_err(|error| format!("Error while emitting output: {error}"))?;
    } else {
        let path = Path::new(output_file);
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut file = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
        bazel_rs::aquery::write(&dump, filters, options, &mut file)
            .map_err(|error| format!("Error while emitting output: {error}"))?;
        file.persist(path).map_err(|e| e.to_string())?;
    }
    Ok(true)
}

fn cquery_output(
    graph: &bazel_rs::engine::cquery::Graph,
    expression: &bazel_rs::query_language::Expr,
    options: &bazel_rs::engine::cquery::Options,
    relative: &str,
    cache: &Path,
) -> Result<(), String> {
    bazel_rs::perf_mark("cquery.output_begin");
    if options.common.output_file.is_empty() {
        graph.write(expression, options, relative, std::io::stdout().lock())?;
    } else {
        let path = Path::new(&options.common.output_file);
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut file = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
        graph.write(expression, options, relative, &mut file)?;
        file.persist(path).map_err(|e| e.to_string())?;
    }
    bazel_rs::cquery_state::save_configurations(cache, graph)?;
    bazel_rs::perf_mark("cquery.output_end");
    Ok(())
}

fn config_command(
    line: &bazelrc::CommandLine,
    options: &bazelrc::Expanded,
    cwd: &Path,
    root: &Path,
) -> Result<(), String> {
    let mut json = false;
    let mut dump = false;
    let mut common = NativeOptions::with_startup("config", line);
    for unit in &options.priority {
        let text = unit.option.text.as_str();
        let value = text.strip_prefix("--output=").or_else(|| {
            (text == "--output")
                .then(|| unit.value.as_ref().map(|v| v.text.as_str()))
                .flatten()
        });
        match (text, value) {
            (_, Some(value)) if text.starts_with("--output") => {
                json = match value {
                    "json" => true,
                    "text" => false,
                    _ => {
                        return Err(bazel_rs::exit_code::command_line(format!(
                            "While parsing option --output={value}: Not a valid output type: '{value}' (should be text or json)"
                        )));
                    }
                }
            }
            ("--dump_all" | "--dump_all=true" | "--dump_all=1", _) => dump = true,
            ("--nodump_all" | "--dump_all=false" | "--dump_all=0", _) => dump = false,
            _ => common.parse("config", unit)?,
        }
    }
    bazel_rs::worktree::install(root);
    let cache = line
        .cache_dir
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| bazel_rs::worktree::detect(root).default_cache());
    let cache = if cache.is_absolute() {
        cache
    } else {
        cwd.join(cache)
    };
    let ids: Vec<String> = options.residue.iter().map(|arg| arg.text.clone()).collect();
    bazel_rs::cquery_state::config_command(&cache, json, dump, &ids)
}

struct RunContext<'a> {
    /// Never torn down unless planned (W7: an error before planning exits
    /// without it; [`plan_request`] takes it out).
    engine: std::mem::ManuallyDrop<Engine>,
    labels: Vec<bazel_rs::label::Label>,
    pattern: &'a str,
    tail: RunTail<'a>,
}

/// What `run` reads after planning besides the planned request.
struct RunTail<'a> {
    residue: &'a [String],
    cache: &'a Path,
    jobs: usize,
    root: &'a Path,
    cwd: &'a Path,
    runfiles: bazel_rs::runfiles_tree::RunfilesOptions,
    options: &'a bazel_rs::run_command::RunOptions,
    remote_enabled: bool,
    test: &'a bazel_rs::test_command::TestOptions,
    /// The target pattern phase's failure (a test suite's expansion error):
    /// the build runs, then fails (BuildView.createAnalysisFailureDetail).
    /// Always `None` on a snapshot hit ([`pattern_phase_failure`]).
    pattern_failure: Option<&'static str>,
    /// The analysis snapshot's sessions: finished once the build part ends.
    snapshot: bazel_rs::snapshot::Scope,
}

/// `run` (runtime/commands/RunCommand.java:250-391): build exactly one
/// executable target and its runfiles tree, then execute it in its
/// runfiles directory (`<tree>/_main`) with the run environment, or write
/// the `--script_path` script. The process replaces this one (exit code,
/// stdin and terminal pass through).
fn run_target(context: RunContext<'_>) -> Result<(), String> {
    let RunContext {
        mut engine,
        labels,
        pattern,
        mut tail,
    } = context;
    let options = tail.options;
    // validateTargets (RunCommand.java:1052-1111) over the target pattern
    // phase's targets (test suites expanded). Under --keep_going each
    // failure is a warning (`MESSAGE. Will continue anyway`, :1110-1122),
    // the targets build, and getBuiltTargets/fullyValidateTarget fail the
    // command after a successful build (:434-470, :1136-1160).
    let mut rejected = None;
    if labels.len() > 1 {
        let mut names: Vec<String> = labels.iter().map(|label| label.to_string()).collect();
        let truncated = names.len() > 5;
        names.truncate(5);
        names.sort();
        rejected = Some(format!(
            "Only a single target can be run. Your target pattern {pattern} expanded to the targets {}{}",
            names.join(", "),
            if truncated { "[TRUNCATED]" } else { "" }
        ));
    } else if labels.is_empty() {
        rejected = Some("No targets found to run".to_owned());
    } else if let bazel_rs::engine::Runnable::No = engine.runnable(&labels[0])? {
        rejected = Some(format!("Cannot run target {}: Not executable", labels[0]));
    }
    if let Some(error) = rejected {
        // RunCommand's NO_TARGET_SPECIFIED, TOO_MANY_TARGETS_SPECIFIED and
        // TARGET_NOT_EXECUTABLE: exit 2 (under --keep_going once the build
        // succeeded; a failed build exits 1).
        if !tail.test.keep_going {
            // validateTargets fails the build before its analysis (B106,
            // genuine 9.3.1 capture tests/fixtures/fatal_console): the
            // error, the summary, `Build did NOT complete successfully`, the
            // bar and `Build failed. Not running target`.
            let error = bazel_rs::exit_code::command_line(error);
            if bazel_rs::exit_code::native_limitation(&error) {
                return Err(error);
            }
            tail.snapshot.failed(&error);
            before_early_report(&error);
            eprintln!("ERROR: {error}");
            bazel_rs::bep::failed_before_execution(bazel_rs::bep::EarlyFailure {
                kind: bazel_rs::bep::EarlyKind::Unrunnable,
                pattern_description: None,
                failed: bazel_rs::failure_console::label_texts(&labels),
                unconfigured: Vec::new(),
                execution: false,
            });
            bazel_rs::progress::failed_early_summary(false);
            build_did_not_complete();
            eprintln!("ERROR: Build failed. Not running target");
            write_lockfile();
            bazel_rs::digest_memo::finish();
            let code = finish_reports(failure_exit_code(), None);
            exit(code);
        }
        warn(&format!("{error}. Will continue anyway"));
        // A failing command: never saved as the snapshot of this `run`.
        bazel_rs::observed_fs::taint(bazel_rs::observed_fs::Taint::Errors, || {
            format!("run --keep_going: {error}")
        });
        let planned = plan_request(
            std::mem::ManuallyDrop::into_inner(engine),
            bazel_rs::engine::RequestSpec::build(&labels),
            &mut tail.snapshot,
        );
        build_tail(
            planned,
            BuildTail {
                cache: tail.cache,
                jobs: tail.jobs,
                action_dump: None,
                remote_enabled: tail.remote_enabled,
                loading_threads: 0,
                memory_limit_mb: None,
                pattern_failure: tail.pattern_failure,
                snapshot: tail.snapshot,
                keep_going: true,
                run: true,
            },
        )?;
        // The build succeeded: its summary (and completion bar) print, then
        // RunCommand's validation fails the command (genuine 9.3.1 capture
        // tests/fixtures/fatal_console, `run_not_executable_kg`).
        let error = bazel_rs::exit_code::command_line(error);
        if bazel_rs::exit_code::native_limitation(&error) {
            return Err(error);
        }
        before_early_report(&error);
        write_lockfile();
        bazel_rs::digest_memo::finish();
        bazel_rs::progress::finish(0);
        eprintln!("ERROR: {error}");
        let code = finish_reports(failure_exit_code(), None);
        exit(code);
    }
    let label = &labels[0];
    // RunCommand.runBuild (:394-432): a LabelRunUnder's target is built
    // too (in the target configuration) and must be executable
    // (fullyValidateTarget); its executable prefixes the command line.
    let mut built = vec![label.clone()];
    if let Some(run_under) = options
        .run_under
        .as_ref()
        .filter(|run_under| run_under.is_label())
    {
        let runner = engine
            .parse_option_label(&run_under.first)
            .map_err(|error| {
                format!(
                    "While parsing option --run_under={}: Not a valid label {error}",
                    run_under.value
                )
            })?;
        if let bazel_rs::engine::Runnable::No = engine.runnable(&runner)? {
            return Err(format!("Cannot run target {runner}: Not executable"));
        }
        if runner != *label {
            built.push(runner);
        }
    }
    // `run` of a test target reads the test properties (run_test): looked
    // up now, with the target loaded; an error surfaces there.
    let test_info = engine.test_rule_info(label).map(|info| {
        info.map(|(info, location)| bazel_rs::request::PlannedTest {
            label: label.clone(),
            display: engine.display_label(label),
            info,
            location,
        })
    });
    // Build the target, its executable and its runfiles tree (always
    // created, RunCommand.ensureRunfilesBuilt, :996-1040;
    // RunCommand.runBuild/getBuiltTargets, :394-568).
    let planned = plan_request(
        std::mem::ManuallyDrop::into_inner(engine),
        bazel_rs::engine::RequestSpec {
            command: bazel_rs::request::RequestCommand::Run {
                label: label.clone(),
                test: test_info,
            },
            build: &built,
            runs: &built,
            trees: true,
        },
        &mut tail.snapshot,
    );
    run_tail(planned, label, tail)
}

/// `run` after planning, on a full analysis and on a snapshot hit alike:
/// build the target, then run it (or write its script).
fn run_tail(
    planned: Planned,
    label: &bazel_rs::label::Label,
    tail: RunTail<'_>,
) -> Result<(), String> {
    use bazel_rs::run_command::{RunInputs, command_line, random_uuid};
    let RunTail {
        residue,
        cache,
        jobs,
        root,
        cwd,
        runfiles,
        options,
        remote_enabled,
        test,
        pattern_failure,
        snapshot,
    } = tail;
    report_keep_going_errors(&planned.request);
    update_convenience_symlinks(&planned);
    let planned_ok = planned.request.is_ok();
    let requested = planned.requested;
    let input_failure = planned.input_failure;
    let analysis_failure = planned.analysis_failure;
    let result = planned.request.and_then(|request| {
        bazel_rs::request::execute(
            request,
            planned.status,
            &bazel_rs::request::ExecuteOptions {
                cache,
                jobs,
                action_dump: None,
            },
        )
    });
    report_diagnostics(planned.diagnostics);
    // The build part is the snapshot's scope (the run itself replaces this
    // process).
    match &result {
        Ok(executed) if executed.keep_going.as_ref().is_some_and(|kg| kg.failed()) => {
            snapshot.execution_failed("the --keep_going build failed")
        }
        Ok(executed) if executed.summary.action_failed => {
            snapshot.execution_failed("an action failed")
        }
        Ok(_) => snapshot.finish(),
        Err(error) if planned_ok => snapshot.execution_failed(error),
        Err(error) => snapshot.failed(error),
    }
    // B106: genuine's analysis failure, or its failed action for missing
    // inputs (crate::failure_console).
    if let Err(error) = &result
        && !planned_ok
    {
        if let Some(failed) = &input_failure {
            fail_inputs(EarlyTail::Run, error, &requested, failed, &[], None)?;
        } else {
            let execute = !NO_BUILD.load(std::sync::atomic::Ordering::Relaxed);
            fail_analysis(
                EarlyTail::Run,
                error,
                &requested,
                &analysis_failure,
                execute,
            )?;
        }
    }
    let bazel_rs::request::Executed {
        summary,
        mut targets,
        command: planned_command,
        execute,
        keep_going,
    } = result?;
    // --keep_going: the build part failed (RunCommand.runBuild:
    // `Build failed. Not running target`).
    if let Some(result) = keep_going.filter(|result| {
        report_keep_going(result, execute);
        result.failed()
    }) {
        if let Some(message) = keep_going_failure_detail(&result, pattern_failure) {
            eprintln!("ERROR: {message}");
        }
        bazel_rs::progress::failed_build_summary();
        build_did_not_complete();
        eprintln!("ERROR: Build failed. Not running target");
        write_lockfile();
        bazel_rs::digest_memo::finish();
        exit(remote_or(1));
    }
    let target = targets.remove(label);
    // The LabelRunUnder target: the other run target of the request (the
    // run target itself when both are one label).
    let run_under_executable = if options
        .run_under
        .as_ref()
        .is_some_and(|run_under| run_under.is_label())
    {
        targets
            .pop_first()
            .map(|(_, runner)| runner)
            .as_ref()
            .or(target.as_ref())
            .map(|runner| match &runner.runfiles {
                Some(tree) => tree.executable.clone(),
                None => runner.executable.clone(),
            })
    } else {
        None
    };
    let test_info = match planned_command {
        bazel_rs::request::RequestCommand::Run { test, .. } => test,
        _ => Err(format!(
            "internal error: {label} was not planned as a run target"
        )),
    };
    // Bazel reports built targets on stderr; stdout carries the
    // program's or the tests' output.
    bazel_rs::build_results::print(&summary, bazel_rs::build_results::NativeLines::Stderr)?;
    action_summary(&summary, remote_enabled);
    // An action failed (reported when it failed, crate::action_console):
    // like `build`, the results and the build summary print, then
    // RunCommand.runBuild's `Build failed. Not running target`, exit 1
    // (genuine capture tests/fixtures/bep_failed_line, `run_build_fail_*`;
    // the target was taken for not executable, exit 2, before).
    if summary.action_failed {
        bazel_rs::snapshot::hit::heal_after_failure(None);
        bazel_rs::progress::failed_build_summary();
        build_did_not_complete();
        eprintln!("ERROR: Build failed. Not running target");
        write_lockfile();
        bazel_rs::digest_memo::finish();
        exit(failure_exit_code());
    }
    // A test suite's expansion error fails the build once it ran
    // (BuildView.createAnalysisFailureDetail, analysis/BuildView.java:760-776),
    // so RunCommand.runBuild does not run the target (:421-426; genuine 9.3
    // `run //pkg:with_lib`, tests/fixtures/test_suite run_strict).
    if let Some(message) = pattern_failure {
        eprintln!("ERROR: {message}");
        return Err("Build failed. Not running target".into());
    }
    if !execute || summary.skipped_targets.contains(label) {
        // --nobuild: analysis succeeded and 0 actions executed, but no
        // target was built to run (RunCommand.getBuiltTargets finds no
        // successful targets; genuine 9.3 scratch capture
        // `run --nobuild //pkg:tool` exits 2 with this message).
        return Err(bazel_rs::exit_code::command_line(
            "No targets found to run".into(),
        ));
    }
    // getBuiltTargets/fullyValidateTarget (RunCommand.java:435-568, 1136-1185).
    let Some(target) = target else {
        return Err(bazel_rs::exit_code::command_line(format!(
            "Cannot run target {label}: Not executable"
        )));
    };
    // RunCommand reads the built target's configuration, not the pre-transition
    // command line. Files retain the request fallback (no rule configuration).
    let runfiles = target.settings.runfiles_options.unwrap_or(runfiles);
    if !runfiles.build_runfile_manifests {
        // RUN_PREREQ_UNMET: exit 2.
        return Err(bazel_rs::exit_code::command_line(
            "--nobuild_runfile_manifests is incompatible with the \"run\" command".into(),
        ));
    }
    // A repository script run from the runfiles finds its sibling
    // repositories through its resolved path (docs/REPOSITORY_SIBLING_NAMES.md).
    if let Some(tree) = &target.runfiles {
        bazel_rs::action::bind_runfiles_names(cache, &tree.directory);
    }
    if target.settings.test {
        return run_test(RunTest {
            test_info,
            label,
            target: &target,
            residue,
            cache,
            root,
            cwd,
            runfiles,
            options,
            test,
        });
    }
    let (executable, execroot, runfiles_working_directory) = match &target.runfiles {
        Some(tree) => (
            tree.executable.clone(),
            tree.root.clone(),
            Some(if runfiles.enable_runfiles {
                tree.directory.join(bazel_rs::runfiles::WORKSPACE_NAME)
            } else {
                tree.directory.clone()
            }),
        ),
        None => (target.executable.clone(), cache.to_path_buf(), None),
    };
    {
        use std::os::unix::fs::PermissionsExt;
        let executable_bits = std::fs::metadata(&executable)
            .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false);
        if !executable_bits {
            return Err(format!(
                "Non-existent or non-executable {}",
                executable.display()
            ));
        }
    }
    let utf8 = |path: &Path| {
        path.to_str()
            .map(str::to_owned)
            .ok_or_else(|| format!("non-UTF-8 path {} is not supported", path.display()))
    };
    let client_env: std::collections::BTreeMap<String, String> =
        bazel_rs::client_env::vars().into_iter().collect();
    let build_id = random_uuid()?;
    let line = command_line(&RunInputs {
        workspace: &utf8(root)?,
        working_directory: &utf8(cwd)?,
        execroot: &utf8(&execroot)?,
        build_id: &build_id,
        client_env: &client_env,
        options,
        target_env: &target.settings.environment,
        target_inherited: &target.settings.inherited,
        executable: &utf8(&executable)?,
        binary_args: &target.settings.args,
        residue,
        runfiles_working_directory: runfiles_working_directory
            .as_deref()
            .map(utf8)
            .transpose()?
            .as_deref(),
        run_under_executable: run_under_executable
            .as_deref()
            .map(utf8)
            .transpose()?
            .as_deref(),
    });
    if let Some(script) = &options.script_path {
        // handleScriptPath/writeScript (RunCommand.java:653-686, 1042-1049).
        let path = cwd.join(script);
        // An executable written in-process: under the exclusive spawn lock.
        bazel_rs::spawn_lock::exclusive(true, || {
            std::fs::write(&path, line.script(&options.shell))
                .map_err(|e| format!("Error writing run script: {e}"))?;
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path)
                .map_err(|e| format!("Error writing run script: {e}"))?
                .permissions()
                .mode();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode | 0o111))
                .map_err(|e| format!("Error writing run script: {e}"))
        })?;
        return Ok(());
    }
    // The progress display ends before the target takes the terminal.
    bazel_rs::progress::finish(0);
    let prefix = if options.run { "Running" } else { "Runnable" };
    bazel_rs::note!(
        "bazel-rs: {prefix} command line: {}",
        line.pretty(options.omit_run_args)
    );
    let batch_environment = batch_run_environment(&line.environment, &client_env);
    if !options.run && batch_environment.is_none() {
        return Ok(());
    }
    let environment = batch_environment.as_ref().unwrap_or(&line.environment);
    // The client's ExecuteRunRequest (src/main/cpp/blaze.cc:2167-2195):
    // clear, then set the environment, change directory and exec.
    let argv = line.argv(&options.shell);
    let mut process = std::process::Command::new(&argv[0]);
    process.args(&argv[1..]);
    for name in &line.clear {
        process.env_remove(name);
    }
    process.envs(environment);
    process.current_dir(&line.working_directory);
    // The build event files end before the target runs, with the command
    // the client executes (ExecRequestConstructed), like Bazel's.
    bazel_rs::bep::exec_request(bazel_rs::bep::ExecRequest {
        working_directory: PathBuf::from(&line.working_directory),
        argv: argv.iter().map(std::ffi::OsString::from).collect(),
        environment: environment
            .iter()
            .map(|(name, value)| (name.into(), value.into()))
            .collect(),
    });
    // The client executes the request either way.
    let _ = finish_reports(0, None);
    write_lockfile();
    bazel_rs::digest_memo::finish();
    // The target runs in this process's place: the last uses are recorded,
    // the collection waits for a later command.
    bazel_rs::cache_gc::finish(false);
    bazel_rs::worker::shutdown();
    let error = bazel_rs::spawn_lock::exec(&mut process);
    Err(format!("cannot execute {}: {error}", argv[0]))
}

struct TestContext<'a> {
    /// Never torn down unless planned (W7: an error before planning exits
    /// without it; [`plan_request`] takes it out).
    engine: std::mem::ManuallyDrop<Engine>,
    patterns: &'a [String],
    relative_directory: &'a str,
    /// Opens the lockfile write once test-target loading succeeded.
    lockfile_gate: &'a LockfileGate,
    /// `--collect_code_coverage` without an explicit
    /// `--instrumentation_filter`: the filter is computed from the tests
    /// (TestCommand.java:161-165, AnalysisPhaseRunner.java:115-133).
    needs_instrumentation_filter: bool,
    tail: TestTail<'a>,
}

/// What `test` reads after planning besides the planned request.
struct TestTail<'a> {
    cache: &'a Path,
    jobs: usize,
    root: &'a Path,
    options: &'a bazel_rs::test_command::TestOptions,
    /// Whether the remote cache is set up (N41): the native build summary
    /// names its hits (test spawns use it too, docs/REMOTE_CACHE.md).
    remote_enabled: bool,
    /// The target pattern phase's failure ([`pattern_phase_failure`]): the
    /// tests run, then the command fails. Always `None` on a snapshot hit.
    pattern_failure: Option<&'static str>,
    /// The analysis snapshot's sessions: finished once the build part ends.
    snapshot: bazel_rs::snapshot::Scope,
    /// The effective loading-thread count, for the repository timing report.
    loading_threads: usize,
}

/// `test` (runtime/commands/TestCommand.java:124-243): build the targets,
/// run the selected tests (crate::test_runner), print the summary and exit
/// with Bazel's code: 0 when every test passed, 3 (TESTS_FAILED) otherwise,
/// 4 (NO_TESTS_FOUND) without tests, 1 when the build failed.
fn test_targets(context: TestContext<'_>) -> Result<(), String> {
    let TestContext {
        mut engine,
        patterns,
        relative_directory,
        lockfile_gate,
        needs_instrumentation_filter,
        mut tail,
    } = context;
    let options = tail.options;
    let accepts = |info: &bazel_rs::test_command::TestRuleInfo| options.accepts(info);
    let selected = engine.target_pattern_phase(
        patterns,
        relative_directory,
        &bazel_rs::engine::TargetPatternPhaseOptions {
            determine_tests: true,
            build_tests_only: options.build_tests_only,
            expand_test_suites: options.expand_test_suites,
            test_filter: &accepts,
            build_tag_filters: &options.build_tag_filters,
        },
    );
    for warning in engine.take_warnings() {
        warn(&warning);
    }
    let selected = match selected {
        Ok(selected) => selected,
        // B106: genuine's loading failure (crate::failure_console).
        Err(error) => {
            let pattern = engine.take_failed_pattern();
            return fail_loading(EarlyTail::Test, error, pattern, tail.snapshot);
        }
    };
    // Test-target loading succeeded: the lockfile write is allowed.
    lockfile_gate.open();
    report_target_pattern_phase(&selected);
    tail.pattern_failure = pattern_phase_failure(&selected);
    let build = selected.build;
    let tests = selected.tests.unwrap_or_default();
    // InstrumentationFilterSupport.computeInstrumentationFilter over the
    // tests to run, before analysis (AnalysisPhaseRunner.java:115-133).
    if needs_instrumentation_filter {
        let (filter, report) = bazel_rs::coverage::default_instrumentation_filter(
            tests.iter().map(|label| label.package.as_str()),
        );
        if report {
            for note in bazel_rs::coverage::default_filter_notes(&filter) {
                bazel_rs::note!("{note}");
            }
        }
        engine.set_instrumentation_filter(filter);
    }
    let mut infos = std::collections::BTreeMap::new();
    for label in &tests {
        let (info, location) = engine
            .test_selection_info(label)?
            .ok_or_else(|| format!("internal error: {label} is not a test rule"))?;
        infos.insert(label.clone(), (info, location));
    }
    let planned_tests = tests
        .iter()
        .map(|label| {
            let (info, location) = infos.remove(label).expect("filtered test");
            bazel_rs::request::PlannedTest {
                label: label.clone(),
                display: engine.display_label(label),
                info,
                location,
            }
        })
        .collect();
    // Build `build` for `bazel test` (BuildTool with `setRunTests`,
    // runtime/commands/TestCommand.java:150-175): the targets to build, and
    // for each test of `tests` (a subset) its executable and the artifacts
    // of its runfiles, which the test action stages by content
    // (crate::test_runner). The runfiles tree itself is built only like
    // any `build` (`--build_runfile_links`). Or the plan of a saved
    // snapshot covering these labels (crate::snapshot::derive).
    let command = bazel_rs::request::RequestCommand::Test {
        build: build.clone(),
        tests: planned_tests,
    };
    let derived = derived_hit(
        &mut tail.snapshot,
        bazel_rs::snapshot::derive::Request {
            command: command.clone(),
            build: &build,
            runs: &tests,
            trees: false,
            execute: engine.execute_build(),
            keep_going: options.keep_going,
        },
        Some(tests.len()),
    );
    let planned = match derived {
        Some(planned) => planned,
        None => plan_request(
            std::mem::ManuallyDrop::into_inner(engine),
            bazel_rs::engine::RequestSpec {
                command,
                build: &build,
                runs: &tests,
                trees: false,
            },
            &mut tail.snapshot,
        ),
    };
    test_tail(planned, tests, tail)
}

/// `test` after planning, on a full analysis and on a snapshot hit alike:
/// build, run the tests, print the summary and exit with Bazel's code.
/// `selected` are the tests a failed planning reports.
fn test_tail(
    planned: Planned,
    selected: Vec<bazel_rs::label::Label>,
    tail: TestTail<'_>,
) -> Result<(), String> {
    use bazel_rs::test_command::{should_output_log, summary_text};
    let TestTail {
        cache,
        jobs,
        root,
        options,
        remote_enabled,
        pattern_failure,
        snapshot,
        loading_threads,
    } = tail;
    // The tests a failed build reports (also those of a decoded request).
    let test_labels = match &planned.request {
        Ok(request) => request.test_labels(),
        Err(_) => selected,
    };
    // The tests' display forms (the summary lines, B71).
    let test_display: std::collections::BTreeMap<bazel_rs::label::Label, String> =
        match &planned.request {
            Ok(bazel_rs::request::PlannedRequest {
                command: bazel_rs::request::RequestCommand::Test { tests, .. },
                ..
            }) => tests
                .iter()
                .map(|test| (test.label.clone(), test.display.clone()))
                .collect(),
            _ => Default::default(),
        };
    let mut skipped: std::collections::BTreeSet<_> = planned
        .request
        .as_ref()
        .ok()
        .into_iter()
        .flat_map(|request| request.skipped.iter().cloned())
        .collect();
    skipped.extend(planned.failed_skipped.iter().cloned());
    // PERF(TEST): the test actions run inside the execution phase, each as
    // soon as its test's inputs are built (crate::request::execute_with_tests,
    // like Bazel's TestRunnerActions in the build's one execution graph), so
    // they overlap the rest of the build; the summary is printed after it.
    // A test the plan cannot specify (crate::request::test_preflight) fails
    // the command after the build, before any test runs, as before.
    let mut unspecified = None;
    let session_tests = match &planned.request {
        Ok(request) if request.execute => match &request.command {
            bazel_rs::request::RequestCommand::Test { tests, .. } if !tests.is_empty() => {
                match bazel_rs::request::test_preflight(request) {
                    Ok(()) => {
                        let tests: Vec<_> = tests
                            .iter()
                            .filter(|test| !skipped.contains(&test.label))
                            .cloned()
                            .collect();
                        (!tests.is_empty()).then_some(tests)
                    }
                    Err(error) => {
                        unspecified = Some(error);
                        None
                    }
                }
            }
            _ => None,
        },
        _ => None,
    };
    let tools = match &session_tests {
        Some(_) => Some(bazel_rs::test_runner::Tools::embedded(cache)?),
        None => None,
    };
    let client_env: std::collections::BTreeMap<String, String> =
        bazel_rs::client_env::vars().into_iter().collect();
    let session = match (session_tests, &tools) {
        (Some(tests), Some(tools)) => Some(bazel_rs::test_runner::Session::new(
            bazel_rs::test_runner::Runner {
                cache,
                workspace: root,
                options,
                client_env: &client_env,
                tools,
            },
            tests,
        )),
        _ => None,
    };
    report_keep_going_errors(&planned.request);
    update_convenience_symlinks(&planned);
    let planned_ok = planned.request.is_ok();
    let requested = planned.requested;
    let input_failure = planned.input_failure;
    let analysis_failure = planned.analysis_failure;
    let result = planned.request.and_then(|request| {
        bazel_rs::request::execute_with_tests(
            request,
            planned.status,
            &bazel_rs::request::ExecuteOptions {
                cache,
                jobs,
                action_dump: None,
            },
            session.as_ref(),
        )
    });
    // Like build_tail: the repositories demanded while analyzing (and the
    // remote repository contents cache's counters,
    // BAZEL_RS_REMOTE_REPO_CACHE_STATS) — also of `bazel-rs affected`'s
    // `test --nobuild` plannings, whose output the orchestrator forwards.
    bazel_rs::repository_store::timing::report(loading_threads);
    report_diagnostics(planned.diagnostics);
    // --keep_going: the failures of the build part (docs/KEEP_GOING.md).
    let mut result = result;
    let keep_going = match &mut result {
        Ok(executed) => executed.keep_going.take().filter(|result| {
            report_keep_going(result, executed.execute);
            result.failed()
        }),
        Err(_) => None,
    };
    let build_failed = keep_going.is_some();
    // Tests whose inputs did not all build (FAILED TO BUILD).
    let unbuilt: std::collections::BTreeSet<bazel_rs::label::Label> = keep_going
        .as_ref()
        .map(|result| result.unbuilt.iter().cloned().collect())
        .unwrap_or_default();
    // The build part is the snapshot's scope (test results are execution
    // outcomes; the test runner exits the process).
    match &result {
        Ok(_) if build_failed => snapshot.execution_failed("the --keep_going build failed"),
        Ok(executed) if executed.summary.action_failed => {
            snapshot.execution_failed("an action failed")
        }
        Ok(_) => snapshot.finish(),
        Err(error) if planned_ok => snapshot.execution_failed(error),
        Err(error) => snapshot.failed(error),
    }
    let bazel_rs::request::Executed {
        summary,
        targets: _,
        command: planned_command,
        execute,
        keep_going: _,
    } = match result {
        Ok(executed) => executed,
        Err(error) => {
            // B106: genuine's analysis failure (no test summary: `No test
            // targets were found` / `Couldn't start the build`), or its
            // failed action for missing inputs (the tests FAILED TO BUILD);
            // a failure that skipped tests keeps their summary below.
            if !planned_ok
                && skipped.is_empty()
                && !error.starts_with(bazel_rs::project_files::LOADING_FAILURE)
            {
                if let Some(failed) = &input_failure {
                    fail_inputs(
                        EarlyTail::Test,
                        &error,
                        &requested,
                        failed,
                        &test_labels,
                        Some(options),
                    )?;
                } else {
                    let execute = !NO_BUILD.load(std::sync::atomic::Ordering::Relaxed);
                    fail_analysis(
                        EarlyTail::Test,
                        &error,
                        &requested,
                        &analysis_failure,
                        execute,
                    )?;
                }
            }
            let tests = if !planned_ok
                && (!skipped.is_empty()
                    || error.contains(
                        "is incompatible and cannot be built, but was explicitly requested",
                    )) {
                test_labels
                    .iter()
                    .filter(|label| skipped.contains(*label))
                    .cloned()
                    .collect()
            } else {
                test_labels
            };
            return test_build_failure(
                &error,
                &tests,
                options,
                session.map(bazel_rs::test_runner::Session::finish),
                &skipped,
                &test_display,
                &std::collections::BTreeSet::new(),
            );
        }
    };
    let planned_tests = match planned_command {
        bazel_rs::request::RequestCommand::Test { tests, .. } => tests,
        _ => Vec::new(),
    };
    // The attempts each test's TargetComplete announces (B111).
    bazel_rs::bep::test_plan(
        planned_tests
            .iter()
            .map(|test| {
                let label = label_print(&test.label);
                let runs = options.runs(&label);
                let shards = options.sharding.shards(test.info.shard_count).max(1) as u32;
                (label, runs, shards)
            })
            .collect(),
    );
    // Bazel reports built targets on stderr; stdout carries the
    // program's or the tests' output.
    bazel_rs::build_results::print(&summary, bazel_rs::build_results::NativeLines::Stderr)?;
    if std::env::var_os("BAZEL_RS_REMOTE_STATS").is_some_and(|value| value == "1") {
        let (blobs, bytes) = bazel_rs::remote_grpc::read_totals();
        bazel_rs::note!("bazel-rs: remote downloads: {blobs} blobs, {bytes} bytes");
    }
    action_summary(&summary, remote_enabled);
    // An action failed (reported when it failed, crate::action_console):
    // like `build`, the results and the build summary print and what
    // completed is published; then the test summary of a failed build
    // (genuine capture tests/fixtures/failfast_interrupt, `test`).
    if summary.action_failed {
        bazel_rs::snapshot::hit::heal_after_failure(None);
        bazel_rs::progress::failed_build_summary();
        build_did_not_complete();
        return test_build_failure(
            &summary.action_errors.join("\n"),
            &test_labels,
            options,
            session.map(bazel_rs::test_runner::Session::finish),
            &skipped,
            &test_display,
            &summary.failed_to_build,
        );
    }
    // A `bazel-rs affected` planning (docs/AFFECTED_TARGETS.md): the
    // digests are written and the analysis succeeded, which is all it asks
    // of `test --nobuild` — exit 0, so that its orchestrator can take any
    // other exit for a failure (Bazel's `Unable to run tests` exit 1, or
    // `No test targets were found` exit 4, would hide it).
    if !execute
        && !build_failed
        && pattern_failure.is_none()
        && std::env::var_os(bazel_rs::affected::DIGESTS_VAR).is_some()
    {
        bazel_rs::note!(
            "bazel-rs affected: analysis of {} test(s) succeeded (test --nobuild)",
            planned_tests.len()
        );
        write_lockfile();
        bazel_rs::digest_memo::finish();
        exit(0);
    }
    if planned_tests.is_empty() {
        // --keep_going: the build part's failure — a failed build, or a
        // target pattern that failed and left no target (B110: a package
        // whose BUILD file does not compile) — before the test command's
        // own error.
        let failure = match &keep_going {
            Some(result) => Some(keep_going_failure_detail(result, pattern_failure)),
            None if options.keep_going && pattern_failure.is_some() => Some(pattern_failure),
            None => None,
        };
        if let Some(message) = failure {
            if let Some(message) = message {
                eprintln!("ERROR: {message}");
            }
            bazel_rs::progress::failed_build_summary();
            build_did_not_complete();
        }
        eprintln!("ERROR: No test targets were found, yet testing was requested");
        write_lockfile();
        bazel_rs::digest_memo::finish();
        exit(if build_failed || pattern_failure.is_some() {
            1
        } else {
            4
        });
    }
    if !execute {
        // --nobuild: the build succeeded with 0 actions but nothing was
        // built to run (TestCommand: getSuccessfulTargets is null without
        // the execution phase, so the command reports `Couldn't start
        // the build. Unable to run tests`, exit 1; genuine 9.3 scratch
        // capture `test --nobuild //pkg:t`).
        eprintln!("ERROR: Couldn't start the build. Unable to run tests");
        write_lockfile();
        bazel_rs::digest_memo::finish();
        exit(1);
    }
    let outcome = match session {
        Some(session) => session.finish(),
        None if unspecified.is_none()
            && planned_tests
                .iter()
                .all(|test| skipped.contains(&test.label)) =>
        {
            Default::default()
        }
        None => {
            return Err(unspecified
                .unwrap_or_else(|| "internal error: the planned tests did not run".to_owned()));
        }
    };
    if let Some(error) = outcome.failure {
        return Err(error);
    }
    let mut outcome = outcome;
    // --keep_going: a test whose inputs failed to build never ran: FAILED
    // TO BUILD (AggregatingTestListener: targetFailure; genuine capture
    // tests/fixtures/keep_going).
    let runnable_tests: Vec<_> = planned_tests
        .iter()
        .filter(|test| !skipped.contains(&test.label))
        .collect();
    for (summary, test) in outcome.summaries.iter_mut().zip(&runnable_tests) {
        if unbuilt.contains(&test.label) && summary.test_times.is_empty() {
            summary.status = bazel_rs::test_command::TestStatus::FailedToBuild;
        }
    }
    if bazel_rs::bep::active() {
        bazel_rs::bep::test_summaries(
            outcome
                .summaries
                .iter()
                .zip(&runnable_tests)
                .map(|(summary, test)| bazel_rs::bep::TestSummaryRecord {
                    label: summary.label.clone(),
                    status: summary.status,
                    total_run_count: (test.info.shard_count.max(1)
                        * options.runs(&summary.label).max(1) as i32),
                    shard_count: test.info.shard_count.max(0),
                    num_cached: summary.num_cached as i32,
                    passed: summary.passed_logs.clone(),
                    failed: summary.failed_logs.clone(),
                })
                .collect(),
        );
    }
    // Skipped tests have no TestResult/TestSummary BEP events in Bazel 9.3;
    // their TargetComplete ID carries Aborted(SKIPPED). Keep the terminal
    // summary state separate from a test action's NO_STATUS result.
    for test in planned_tests
        .iter()
        .filter(|test| skipped.contains(&test.label))
    {
        let mut summary = bazel_rs::test_command::TestSummary::aggregate(
            &label_print(&test.label),
            test.info.timeout,
            &[],
            false,
        );
        summary.skipped = true;
        outcome.summaries.push(summary);
    }
    // `--combined_report=lcov` (BazelCoverageReportModule): the report of
    // the coverage test actions that ran (docs/COVERAGE.md).
    let mut coverage_failed = false;
    if bazel_rs::coverage::settings().combined_report
        && (!outcome.coverage.is_empty() || !outcome.baselines.is_empty())
    {
        match bazel_rs::coverage::combined_report(
            &bazel_rs::output_tree::execution_root(cache),
            &outcome.coverage,
            &outcome.baselines,
        ) {
            Ok(notes) => {
                for note in notes {
                    bazel_rs::note!("{note}");
                }
            }
            Err(error) => {
                eprintln!("ERROR: {error}");
                coverage_failed = true;
            }
        }
    }
    let mut sorted: Vec<&bazel_rs::test_command::TestSummary> = outcome.summaries.iter().collect();
    sorted.sort_by(|a, b| a.compare(b));
    use std::io::Write;
    let mut stdout = std::io::stdout().lock();
    for summary in sorted {
        if summary.num_local_cached > 0
            && should_output_log(options.output, summary.status.passed())
        {
            let _ = stdout.write_all(&bazel_rs::test_runner::cached_output(summary, options));
        }
    }
    let _ =
        stdout.write_all(summary_text(&outcome.summaries, outcome.executed, options).as_bytes());
    let passed = outcome
        .summaries
        .iter()
        .all(|summary| summary.skipped || summary.status.passed());
    // BuildView.createAnalysisFailureDetail (analysis/BuildView.java:760-776):
    // a test suite's expansion error fails the build once it has run, and
    // passing tests say so (TestCommand.java:216-223).
    if (pattern_failure.is_some() || build_failed) && passed {
        let _ =
            stdout.write_all(b"All tests passed but there were other errors during the build.\n\n");
    }
    let _ = stdout.flush();
    drop(stdout);
    // The build's failure summary names the first action error once
    // (BuildResultPrinter; genuine capture M8).
    // Under --keep_going the build completes and repeats no error (M36).
    if let Some(error) = outcome.errors.first().filter(|_| !options.keep_going) {
        eprintln!("ERROR: {error}");
    } else if outcome.aborted && !options.keep_going {
        // --notest_keep_going: the failure of the test that did not pass.
        eprintln!("ERROR: {}", bazel_rs::test_runner::TEST_FAILED_ABORTING);
    }
    // A target that failed to build (a test action error under
    // --keep_going) makes the build fail: exit 1, the more important code
    // (DetailedExitCodeComparator, TestCommand.java:236-240).
    let failed_to_build = outcome
        .summaries
        .iter()
        .any(|summary| summary.status == bazel_rs::test_command::TestStatus::FailedToBuild);
    match &keep_going {
        Some(result) => {
            if let Some(message) = keep_going_failure_detail(result, pattern_failure) {
                eprintln!("ERROR: {message}");
            }
            bazel_rs::progress::failed_build_summary();
            build_did_not_complete();
        }
        None => {
            if let Some(message) = pattern_failure {
                eprintln!("ERROR: {message}");
                if options.keep_going {
                    bazel_rs::progress::failed_build_summary();
                    build_did_not_complete();
                }
            } else if outcome.action_failed {
                // A test action failed like a build action (no strategy
                // could execute it, B104): the build failed.
                bazel_rs::progress::failed_build_summary();
                build_did_not_complete();
            }
        }
    }
    if failed_to_build || build_failed || !passed {
        // A snapshot hit whose tests failed: a damaged repository tree the
        // hit trusted heals (crate::snapshot::hit, L2-W5g).
        bazel_rs::snapshot::hit::heal_after_failure(None);
    }
    write_lockfile();
    bazel_rs::loading::module_timings::report();
    bazel_rs::digest_memo::finish();
    exit(
        if failed_to_build || build_failed || pattern_failure.is_some() || coverage_failed {
            1
        } else if passed {
            0
        } else {
            3
        },
    );
}

/// The loading errors' events the target pattern phase printed (under
/// `--keep_going`), which the analysis's errors do not print again.
static PRINTED_LOADING_EVENTS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<String>>,
> = std::sync::LazyLock::new(Default::default);

/// The target pattern phase's events (TargetPatternPhaseFunction.java
/// :134-139, 189-191): test-suite expansion errors as they were reported,
/// `All specified test targets were excluded by filters`, and `Target
/// pattern parsing failed.` for an expansion error of the tests to run.
fn report_target_pattern_phase(phase: &bazel_rs::engine::TargetPatternPhase) {
    // --keep_going: the skipped packages' loading errors, then (after the
    // warning, as genuine 9.3 prints them) the skipped patterns. Their
    // events are not printed again by the analysis (B122: a package's
    // syntax error is one event in genuine, also when a rule references
    // the package; [`report_keep_going_errors`]).
    let mut printed = PRINTED_LOADING_EVENTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for error in &phase.loading_errors {
        for event in bazel_rs::failure_console::events(error) {
            eprint_error_event(event);
            printed.insert(event.trim_end_matches('\n').to_owned());
        }
    }
    drop(printed);
    for error in &phase.errors {
        eprintln!("ERROR: {error}");
    }
    if phase.all_excluded {
        warn("All specified test targets were excluded by filters");
    }
    if phase.pattern_error {
        warn("Target pattern parsing failed.");
    }
    for skipped in &phase.skipped {
        eprintln!("ERROR: {}", located(skipped));
    }
}

/// BuildView.createAnalysisFailureDetail's loading messages (:760-776).
fn target_pattern_failure(pattern_error: bool, post_expansion_error: bool) -> Option<&'static str> {
    if pattern_error {
        Some("command succeeded, but there were errors parsing the target pattern")
    } else if post_expansion_error {
        Some("command succeeded, but there were loading phase errors")
    } else {
        None
    }
}

/// The failure a target pattern phase leaves for the end of the command
/// ([`target_pattern_failure`]). A phase that reported test-suite expansion
/// errors makes the command fail after its build, so the run is never saved
/// as an analysis snapshot (crate::observed_fs::Taint::Errors, like an
/// analysis error; under BAZEL_RS_SNAPSHOT=verify a shadow full analysis
/// that reports one disagrees with its hit): a snapshot hit, which skips
/// the phase and replays what it printed, never has a failure to report.
fn pattern_phase_failure(phase: &bazel_rs::engine::TargetPatternPhase) -> Option<&'static str> {
    let failure = target_pattern_failure(phase.pattern_error, phase.post_expansion_error);
    if failure.is_some() || !phase.errors.is_empty() {
        bazel_rs::observed_fs::taint(bazel_rs::observed_fs::Taint::Errors, || {
            format!(
                "the target pattern phase reported {} test-suite expansion error(s)",
                phase.errors.len()
            )
        });
    }
    failure
}

/// A failed build of `bazel test` (TestCommand.java:200-243 with
/// AggregatingTestListener.differentialAnalyzeAndReport): a test all of
/// whose actions reported before the build failed keeps its result (its
/// summary was posted; PERF(TEST): tests run inside the build), every other
/// test shows FAILED TO BUILD when a failed action kept it from building
/// (`failed_to_build`: its own, or a dependency's, B108) or the failing
/// actions' messages name it, and NO STATUS otherwise (never run or
/// interrupted, --nokeep_going); the exit
/// code is 1. Under --keep_going Bazel would still run the tests that built,
/// which the native all-or-nothing build cannot.
fn test_build_failure(
    error: &str,
    tests: &[bazel_rs::label::Label],
    options: &bazel_rs::test_command::TestOptions,
    outcome: Option<bazel_rs::test_runner::Outcome>,
    skipped: &std::collections::BTreeSet<bazel_rs::label::Label>,
    display: &std::collections::BTreeMap<bazel_rs::label::Label, String>,
    failed_to_build: &std::collections::BTreeSet<bazel_rs::label::Label>,
) -> Result<(), String> {
    use bazel_rs::test_command::{
        TestStatus, TestSummary, TestTimeout, should_output_log, summary_text,
    };
    // --notest_keep_going: a test that did not pass stopped the build; the
    // command fails with that test failure (TESTS_FAILED, exit 3; genuine
    // 9.3 capture tests/fixtures/cli_test_options).
    // A loading failure before the analysis (PROJECT.scl files,
    // AnalysisPhaseRunner.evaluateProjectFiles): no test summary.
    if error.starts_with(bazel_rs::project_files::LOADING_FAILURE) {
        eprintln!("ERROR: {error}");
        build_did_not_complete();
        eprintln!("ERROR: Couldn't start the build. Unable to run tests");
        write_lockfile();
        bazel_rs::digest_memo::finish();
        exit(remote_or(1));
    }
    let aborted = error == bazel_rs::test_runner::TEST_FAILED_ABORTING;
    if aborted {
        eprintln!("ERROR: {error}");
    } else if !bazel_rs::action_console::is_reported(error) {
        // (An action failure printed when it happened, crate::action_console.)
        eprintln!("bazel-rs: {error}");
    }
    if tests.is_empty() {
        eprintln!("ERROR: No test targets were found, yet testing was requested");
        write_lockfile();
        bazel_rs::digest_memo::finish();
        exit(remote_or(1));
    }
    let mentions = |label: &str| {
        error.match_indices(label).any(|(index, _)| {
            error[index + label.len()..]
                .chars()
                .next()
                .is_none_or(|next| !(next.is_alphanumeric() || "_-./+".contains(next)))
        })
    };
    let failure_summary = |label: &bazel_rs::label::Label| -> TestSummary {
        {
            let shown = label_print(label);
            if skipped.contains(label) {
                let mut summary = TestSummary::aggregate(&shown, TestTimeout::Moderate, &[], false);
                summary.skipped = true;
                return summary;
            }
            let reported = outcome.as_ref().and_then(|outcome| {
                let index = outcome
                    .summaries
                    .iter()
                    .position(|summary| summary.label == shown)?;
                Some((
                    outcome.summaries.get(index)?,
                    *outcome.completed.get(index)?,
                ))
            });
            match reported {
                // Every action of the test reported: its posted summary.
                Some((summary, true)) => return summary.clone(),
                // Some did (a shard ran, another was interrupted or never
                // started): the summary as it stands, NO STATUS
                // (TestResultAggregator.markUnbuilt with skipTargetsOnFailure;
                // its actions ran).
                Some((summary, false)) if !summary.test_times.is_empty() => {
                    let mut summary = summary.clone();
                    summary.status = TestStatus::NoStatus;
                    return summary;
                }
                _ => {}
            }
            let mut summary = TestSummary::aggregate(&shown, TestTimeout::Moderate, &[], false);
            // A test a failed action kept from building — its own or a
            // dependency's, a runfile's (B108) — FAILED TO BUILD; one the
            // failure stopped before it ran NO STATUS.
            summary.status = if failed_to_build.contains(label) || mentions(&shown) {
                TestStatus::FailedToBuild
            } else {
                TestStatus::NoStatus
            };
            summary
        }
    };
    let summaries: Vec<TestSummary> = tests
        .iter()
        .map(|label| {
            let mut summary = failure_summary(label);
            // TestSummaryPrinter's display form (B71).
            if let Some(shown) = display.get(label) {
                summary.display_label = shown.clone();
            }
            summary
        })
        .collect();

    // TerminalTestResultNotifier.notify: the locally cached results' logs,
    // then the summary.
    let mut text = Vec::new();
    let mut sorted: Vec<&TestSummary> = summaries.iter().collect();
    sorted.sort_by(|a, b| a.compare(b));
    for summary in sorted {
        if summary.num_local_cached > 0
            && should_output_log(options.output, summary.status.passed())
        {
            text.extend(bazel_rs::test_runner::cached_output(summary, options));
        }
    }
    let executed = summaries
        .iter()
        .filter(|summary| summary.action_ran)
        .count();
    text.extend(summary_text(&summaries, executed, options).into_bytes());
    // TestCommand.java:216-223: every test passed, the build did not.
    if !summaries.is_empty()
        && summaries
            .iter()
            .all(|summary| summary.skipped || summary.status.passed())
    {
        text.extend(b"All tests passed but there were other errors during the build.\n\n");
    }
    use std::io::Write;
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(&text);
    let _ = stdout.flush();
    drop(stdout);
    write_lockfile();
    bazel_rs::loading::module_timings::report();
    bazel_rs::digest_memo::finish();
    exit(remote_or(if aborted { 3 } else { 1 }));
}

struct RunTest<'a> {
    /// The run target's test properties (crate::request::RequestCommand::Run).
    test_info: Result<Option<bazel_rs::request::PlannedTest>, String>,
    label: &'a bazel_rs::label::Label,
    target: &'a bazel_rs::engine::RunTarget,
    residue: &'a [String],
    cache: &'a Path,
    root: &'a Path,
    cwd: &'a Path,
    runfiles: bazel_rs::runfiles_tree::RunfilesOptions,
    options: &'a bazel_rs::run_command::RunOptions,
    test: &'a bazel_rs::test_command::TestOptions,
}

/// `run` of a test target (RunCommand.getTestCommandLine,
/// runtime/commands/RunCommand.java:754-850): test-setup.sh runs the test
/// in an execution root with the test environment (computeTestEnvironment
/// with the run variables), BUILD_EXECROOT set (test-setup.sh then execs
/// the test without job control). Natively the execution root is
/// `<state>/test-run/<key>/execroot` in the workspace's state directory
/// (crate::worktree: a `run` of the same test in another worktree of a
/// shared cache never replaces it): test-setup.sh at its exec path and
/// the runfiles tree linked at `<executable>.runfiles`.
fn run_test(context: RunTest<'_>) -> Result<(), String> {
    use bazel_rs::run_command::{ENV_TO_CLEAR, random_uuid, shell_escape};
    let RunTest {
        test_info,
        label,
        target,
        residue,
        cache,
        root,
        cwd,
        runfiles,
        options,
        test,
    } = context;
    let Some(planned) = test_info? else {
        return Err(format!("internal error: {label} is not a test rule"));
    };
    let spec = bazel_rs::test_runner::TestSpec::new(label, planned.info, planned.location, target)?;
    // TestProvider.getTestStatusArtifacts must be a single action.
    let shards = test.sharding.shards(spec.info.shard_count).max(0) as u32;
    if shards > 1 || test.runs(&spec.label) > 1 {
        // TOO_MANY_TEST_SHARDS_OR_RUNS: exit 2.
        return Err(bazel_rs::exit_code::command_line("Run command does not support tests with more than one shard or run (--runs_per_test and shard_count must be 1)".into()));
    }
    // RunCommand.getTestCommandLine: TestStrategy.getArgs, the run_under
    // prefix included (a LabelRunUnder's executable by its runfiles path:
    // the test's runfiles tree holds it).
    let spec = bazel_rs::test_runner::run_under_ready(spec, test)?;
    let Some(tree) = &target.runfiles else {
        return Err(format!("{}: test target has no runfiles tree", spec.label));
    };
    let tools = bazel_rs::test_runner::Tools::embedded(cache)?;
    let key = {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        spec.label.hash(&mut hasher);
        target.mnemonic.hash(&mut hasher);
        format!("{:016x}", hasher.finish())
    };
    let execroot = bazel_rs::worktree::state_directory(cache)
        .join("test-run")
        .join(key)
        .join("execroot");
    if execroot.exists() {
        add_user_write(&execroot);
        std::fs::remove_dir_all(&execroot)
            .map_err(|e| format!("cannot remove {}: {e}", execroot.display()))?;
    }
    let setup = execroot.join(bazel_rs::test_runner::SETUP_EXEC_PATH);
    std::fs::create_dir_all(setup.parent().expect("setup parent"))
        .map_err(|e| format!("cannot create {}: {e}", execroot.display()))?;
    // test-setup.sh is executed below: copied under the exclusive spawn lock.
    bazel_rs::spawn_lock::exclusive(true, || std::fs::copy(&tools.setup, &setup))
        .map_err(|e| format!("cannot write {}: {e}", setup.display()))?;
    let link = execroot.join(format!("{}.runfiles", spec.executable_exec));
    std::fs::create_dir_all(link.parent().expect("runfiles parent"))
        .map_err(|e| format!("cannot create {}: {e}", execroot.display()))?;
    std::os::unix::fs::symlink(&tree.directory, &link)
        .map_err(|e| format!("cannot link {}: {e}", link.display()))?;
    let utf8 = |path: &Path| {
        path.to_str()
            .map(str::to_owned)
            .ok_or_else(|| format!("non-UTF-8 path {} is not supported", path.display()))
    };
    let client_env: std::collections::BTreeMap<String, String> =
        bazel_rs::client_env::vars().into_iter().collect();
    let tmp = match &test.test_tmpdir {
        Some(directory) => utf8(&root.join(directory).join("_tmp"))?,
        None => "_tmp".to_owned(),
    };
    let tmp = format!(
        "{tmp}/{}",
        bazel_rs::test_command::tmp_dir_name(&spec.executable_exec, 0, 0)
    );
    let mut environment = std::collections::BTreeMap::from([
        ("BUILD_WORKSPACE_DIRECTORY".to_owned(), utf8(root)?),
        ("BUILD_WORKING_DIRECTORY".to_owned(), utf8(cwd)?),
        ("BUILD_EXECROOT".to_owned(), utf8(&execroot)?),
        ("BUILD_ID".to_owned(), random_uuid()?),
    ]);
    let name = label.name.clone();
    environment.extend(bazel_rs::test_command::test_environment(
        &bazel_rs::test_command::EnvInputs {
            action_env: &spec.action_env,
            test_env: &spec.test_env,
            client_env: &client_env,
            options: test,
            target_env: &spec.target_env,
            target_inherited: &spec.target_inherited,
            label: &spec.label,
            size: spec.info.size,
            timeout_seconds: test.timeout_seconds(spec.info.timeout),
            workspace: bazel_rs::test_runner::WORKSPACE,
            binary: &spec.binary,
            runfiles_dir: &format!("{}.runfiles", spec.executable_exec),
            tmp_dir: &tmp,
            base_dir: &format!("{}/{name}", spec.testlogs_package),
            shard: 0,
            total_shards: 0,
            run: 0,
            total_runs: 1,
            runfiles_enabled: runfiles.enable_runfiles,
        },
    ));
    let mut args = bazel_rs::test_runner::test_arguments(&spec, test);
    let fixed = args.len();
    args.extend(residue.iter().cloned());
    let escaped: Vec<String> = args.iter().map(|arg| shell_escape(arg)).collect();
    let command = escaped.join(" ");
    if let Some(script) = &options.script_path {
        let text = format!(
            "#!{}\ncd {} && \\\n  exec env \\\n    {} \\\n    {} \\\n  {command} \"$@\"",
            options.shell,
            shell_escape(&utf8(&execroot)?),
            ENV_TO_CLEAR
                .iter()
                .map(|name| format!("-u {name}"))
                .collect::<Vec<_>>()
                .join(" \\\n    "),
            environment
                .iter()
                .map(|(name, value)| format!("{}={}", shell_escape(name), shell_escape(value)))
                .collect::<Vec<_>>()
                .join(" \\\n    ")
        );
        let path = cwd.join(script);
        std::fs::write(&path, text).map_err(|e| format!("Error writing run script: {e}"))?;
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path)
            .map_err(|e| format!("Error writing run script: {e}"))?
            .permissions()
            .mode();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode | 0o111))
            .map_err(|e| format!("Error writing run script: {e}"))?;
        return Ok(());
    }
    let pretty = if residue.is_empty() {
        escaped.join(" ")
    } else if options.omit_run_args {
        format!("{} <args omitted>", escaped[..fixed].join(" "))
    } else {
        escaped.join(" ")
    };
    // The progress display ends before the target takes the terminal.
    bazel_rs::progress::finish(0);
    let prefix = if options.run { "Running" } else { "Runnable" };
    bazel_rs::note!("bazel-rs: {prefix} command line: {pretty}");
    let batch_environment = batch_run_environment(&environment, &client_env);
    if !options.run && batch_environment.is_none() {
        return Ok(());
    }
    let environment = batch_environment.unwrap_or(environment);
    let mut process = std::process::Command::new(&options.shell);
    process.args(["-c", &command]);
    for name in ENV_TO_CLEAR {
        process.env_remove(name);
    }
    process.envs(&environment);
    process.current_dir(&execroot);
    bazel_rs::bep::exec_request(bazel_rs::bep::ExecRequest {
        working_directory: execroot.clone(),
        argv: [options.shell.clone(), "-c".to_owned(), command.clone()]
            .into_iter()
            .map(std::ffi::OsString::from)
            .collect(),
        environment: environment
            .iter()
            .map(|(name, value)| (name.into(), value.into()))
            .collect(),
    });
    // The client executes the request either way.
    let _ = finish_reports(0, None);
    write_lockfile();
    bazel_rs::digest_memo::finish();
    // The target runs in this process's place: the last uses are recorded,
    // the collection waits for a later command.
    bazel_rs::cache_gc::finish(false);
    bazel_rs::worker::shutdown();
    let error = bazel_rs::spawn_lock::exec(&mut process);
    Err(format!("cannot execute {}: {error}", options.shell))
}

/// `chmod -R u+w PATH`, in process and with its semantics: the named path
/// is followed, symbolic links met during the traversal are not changed or
/// followed, a directory gets u+w before it is read, and failures are
/// ignored (the former helper's status was ignored too).
fn add_user_write(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fn visit(path: &Path, metadata: std::fs::Metadata) {
        let mode = metadata.permissions().mode() & 0o7777;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode | 0o200));
        if metadata.is_dir()
            && let Ok(entries) = std::fs::read_dir(path)
        {
            for entry in entries.flatten() {
                let child = entry.path();
                if let Ok(metadata) = std::fs::symlink_metadata(&child)
                    && !metadata.file_type().is_symlink()
                {
                    visit(&child, metadata);
                }
            }
        }
    }
    if let Ok(metadata) = std::fs::metadata(path) {
        visit(path, metadata);
    }
}

/// The effective loading-thread count (also the timing report's):
/// an explicit `--loading_phase_threads=N` (either parser) is kept
/// exactly; the "auto" expansion (available processors) is bounded by
/// the memory cap (crate::memory_limit::bound_auto_loading_threads).
fn loading_threads_for_report(
    command: &str,
    explicit: Option<usize>,
    query_options: &bazel_rs::engine::query::QueryOptions,
    cap_mb: Option<u64>,
) -> usize {
    let auto = || {
        bazel_rs::memory_limit::bound_auto_loading_threads(
            std::thread::available_parallelism()
                .map(usize::from)
                .unwrap_or(1),
            cap_mb,
        )
    };
    match (command, explicit) {
        ("query", e) => e
            .or(query_options.loading_phase_threads)
            .unwrap_or_else(auto),
        (_, Some(v)) => v,
        _ => auto(),
    }
}

/// Raw parse marker for `--loading_phase_threads=auto` in the native
/// (build/run/test) parser: `usize::MAX` stands for "auto" until main
/// resolves it against the memory cap; explicit integers pass through.
/// (`query` tracks auto as `QueryOptions::loading_phase_threads: None`.)
const LOADING_AUTO: usize = usize::MAX;

/// `--loading_phase_threads` (LoadingPhaseThreadsOption.java): "auto" or
/// a positive integer; "auto" is the LOADING_AUTO marker, expanded by
/// main through the memory-cap bound (as Bazel's converter expands it
/// to the available processors, then capped).
fn parse_loading_phase_threads(value: &str) -> Result<usize, String> {
    if value == "auto" {
        return Ok(LOADING_AUTO);
    }
    if !value.is_empty()
        && value.bytes().all(|b| b.is_ascii_digit())
        && let Ok(threads) = value.parse::<usize>()
        && threads > 0
    {
        return Ok(threads);
    }
    Err(format!(
        "While parsing option --loading_phase_threads={value}: not a positive integer or 'auto'"
    ))
}

fn parse_memory_limit_mb(value: &str) -> Result<u64, String> {
    bazel_rs::memory_limit::parse_cap_mb(value).ok_or_else(|| {
        format!("--memory-limit requires a positive integer number of MB, got {value:?}")
    })
}

/// BuildRequestOptions.JobsConverter (a ResourceConverter.IntegerConverter):
/// an integer, or `auto` (the default: `None`, the native default bound) or
/// `HOST_CPUS`/`HOST_RAM` optionally followed by `-<float>`/`*<float>`,
/// rounded; below 1 an error (`Value '(N)' must be at least 1.`), above
/// MAX_JOBS 5000 limited to it.
fn parse_jobs(value: &str) -> Result<Option<usize>, String> {
    let wrap = |message: String| format!("While parsing option --jobs={value}: {message}");
    let syntax = || {
        wrap(format!(
            "Parameter '{value}' does not follow correct syntax. This flag takes an integer, or a \
             keyword (\"auto\", \"HOST_CPUS\", \"HOST_RAM\"), optionally followed by an \
             operation ([-|*]<float>) eg. \"auto\", \"HOST_CPUS*.5\"."
        ))
    };
    if value == "auto" {
        return Ok(None);
    }
    // Ints.tryParse: an optional `-` and decimal digits within int range.
    let jobs = if !value.starts_with('+')
        && let Ok(number) = value.parse::<i32>()
    {
        i64::from(number)
    } else if value.starts_with("HOST_") {
        let number = bazel_rs::execution_options::resource_value(value).map_err(|_| syntax())?;
        number.round() as i64
    } else {
        return Err(syntax());
    };
    if jobs < 1 {
        return Err(wrap(format!("Value '({jobs})' must be at least 1.")));
    }
    Ok(Some(jobs.min(5000) as usize))
}

/// One comma-separated strategy list value
/// (CommaSeparatedNonEmptyOptionListConverter: split on commas, empty
/// segments drop out, order preserved).
fn strategy_list(value: &str) -> Result<Vec<String>, String> {
    let list = value
        .split(',')
        .filter(|identifier| !identifier.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if list.is_empty() {
        return Err(format!(
            "--spawn_strategy requires a comma-separated list of strategies, got {value:?}"
        ));
    }
    Ok(list)
}

fn current_package(root: &Path, cwd: &Path) -> Result<String, String> {
    for dir in cwd.ancestors() {
        if dir.join("BUILD.bazel").is_file() || dir.join("BUILD").is_file() || dir == root {
            return dir
                .strip_prefix(root)
                .map_err(|e| e.to_string())?
                .to_str()
                .map(str::to_owned)
                .ok_or_else(|| "non-UTF-8 package paths are not supported".into());
        }
    }
    Err("could not determine current package".into())
}

fn relative_directory(root: &Path, cwd: &Path) -> Result<String, String> {
    let cwd = std::fs::canonicalize(cwd).map_err(|e| e.to_string())?;
    cwd.strip_prefix(root)
        .map_err(|e| e.to_string())?
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| "non-UTF-8 working directories are not supported".into())
}

/// The native command options, parsed by the existing option handlers.
struct NativeOptions {
    jobs: Option<usize>,
    /// --loading_phase_threads (P2 of the parallel-analysis program,
    /// docs/PARALLEL_ANALYSIS.md); None keeps the engine's default
    /// (LoadingPhaseThreadsOption "auto": the available processors).
    loading_phase_threads: Option<usize>,
    /// --memory-limit=<MB> (native-only): watchdog-only RSS ceiling for
    /// bazel-rs itself (not child actions); flag wins over
    /// BAZEL_RS_MAX_MEMORY_MB; unset = the default cap, the smaller of
    /// 16 GB and 50% of RAM (crate::memory_limit). Prefer the env var in
    /// shared setups.
    memory_limit_mb: Option<u64>,
    /// The N40 rc options outside the configuration (crate::rc_options).
    rc: bazel_rs::rc_options::RcOptions,
    resolver: bazel_rs::module_graph::ResolverOptions,
    downloads: bool,
    configuration: bazel_rs::configuration::CommandLineOptions,
    /// QueryCommand's own options (QueryOptions/CommonQueryOptions).
    query: bazel_rs::engine::query::QueryOptions,
    cquery: bazel_rs::engine::cquery::Options,
    /// AqueryOptions (crate::aquery).
    aquery: bazel_rs::aquery::Options,
    /// --lockfile_mode (N37, docs/REGISTRY_LOCKFILE.md).
    lockfile_mode: bazel_rs::lockfile::LockfileMode,
    /// Native-only --native-lockfile.
    lockfile_target: bazel_rs::registry_session::LockfileTarget,
    /// Native-only --native-action-dump (build/test): append one JSON object
    /// per planned action to the file (docs/CC_ACTIONS.md).
    action_dump: Option<PathBuf>,
    /// --allow_yanked_versions values in order.
    allowed_yanked_flags: Vec<String>,
    /// --registry values as given (lockfile keys use Bazel's spelling).
    raw_registries: Vec<String>,
    /// AuthAndTLSOptions credential helpers (N41, crate::credentials).
    credentials: bazel_rs::credentials::CredentialOptions,
    /// The modelled RemoteOptions (N41, crate::remote_cache).
    remote: bazel_rs::remote_cache::RemoteOptions,
    /// Runfiles tree options of build and run (N23f, crate::runfiles_tree).
    runfiles: bazel_rs::runfiles_tree::RunfilesOptions,
    /// The requested top-level output groups of build/run/test (N56,
    /// `--output_groups`/`--run_validations`).
    output: bazel_rs::output_group_info::OutputSelection,
    /// `--aspects` (N58): top-level aspect labels `{bzl-file-label}%{name}`
    /// or native aspect names, in order.
    aspects: Vec<String>,
    /// `--aspects_parameters` (key=value, in order).
    aspects_parameters: Vec<(String, String)>,
    /// `--show_result` (BuildRequestOptions.maxResultTargets): how many
    /// non-empty target/aspect results print.
    show_result: usize,
    /// `--verbose_failures` (ExecutionOptions.verboseFailures): only its
    /// BuildResultPrinter hint is modelled (crate::build_results).
    verbose_failures: bool,
    /// RunCommand.RunOptions (N23f, crate::run_command).
    run: bazel_rs::run_command::RunOptions,
    test: bazel_rs::test_command::TestOptions,
    /// The spawn strategy and sandbox options (N59, crate::sandbox).
    spawn: bazel_rs::sandbox::SpawnOptions,
    /// The persistent worker options (crate::worker).
    worker: bazel_rs::worker::WorkerOptions,
    /// --workspace_status_command/--embed_label (WorkspaceStatusAction
    /// .Options; N63, crate::workspace_status).
    workspace_status: bazel_rs::workspace_status::WorkspaceStatusOptions,
    /// `--nobuild` (BuildRequestOptions.performExecutionPhase :154-160):
    /// stop before the execution phase; the workspace status action (an
    /// execution-phase artifact) is not planned.
    no_build: bool,
    /// The UI options of the interactive progress display (UiOptions,
    /// crate::progress).
    ui: bazel_rs::progress::UiOptions,
    /// The build event files of build/test/run (crate::bep, docs/BEP.md).
    bep: bazel_rs::bep::Options,
    /// `--profile` (crate::profile, docs/PROFILE.md).
    profile: bazel_rs::profile::Options,
    /// The spawn execution log (crate::exec_log).
    exec_log: bazel_rs::exec_log::Options,
    /// ModCommand's ModOptions (crate::mod_command).
    module: bazel_rs::mod_command::ModOptions,
    /// `--target_pattern_file` (BuildRequestOptions.targetPatternFile; the
    /// last one wins, empty is unset): crate::target_pattern_file.
    target_pattern_file: Option<String>,
    /// `--deleted_packages` (PackageOptions.deletedPackages, allowMultiple):
    /// crate::ignored::set_deleted_packages.
    deleted_packages: Vec<(String, String)>,
    /// Build request, execution and output options (crate::execution_options).
    execution: bazel_rs::execution_options::ExecutionOptions,
}

impl NativeOptions {
    /// One default for every command consumer. The ordinary option parser
    /// subsequently applies command-level overrides in its existing priority
    /// order; validation-only parsers need no startup state or global setter.
    fn with_startup(command: &str, line: &bazelrc::CommandLine) -> Self {
        let mut options = Self::new(command);
        if let Some(target) = &line.lockfile_target {
            options.lockfile_target = target.clone();
        }
        options
    }

    fn new(command: &str) -> Self {
        Self {
            jobs: None,
            loading_phase_threads: None,
            memory_limit_mb: None,
            rc: bazel_rs::rc_options::RcOptions::default(),
            resolver: bazel_rs::module_graph::ResolverOptions {
                // Every lockfile mode supports remote registries (N37).
                allow_remote: matches!(
                    command,
                    "build" | "query" | "cquery" | "aquery" | "run" | "test" | "mod"
                ),
                // Bazel 9.3 always injects @bazel_tools and its MODULE
                // closure (ModuleFileFunction, BazelRepositoryModule); the
                // native explicit-module profile is an opt-out
                // (--experimental-builtin-modules=false).
                builtin_profile: bazel_rs::module_graph::BuiltinProfile::Bazel93Builtins,
                ..Default::default()
            },
            downloads: true,
            credentials: Default::default(),
            remote: Default::default(),
            runfiles: bazel_rs::runfiles_tree::RunfilesOptions::default(),
            output: bazel_rs::output_group_info::OutputSelection::default(),
            aspects: Vec::new(),
            aspects_parameters: Vec::new(),
            show_result: 1,
            verbose_failures: false,
            run: bazel_rs::run_command::RunOptions::default(),
            test: bazel_rs::test_command::TestOptions::default(),
            spawn: bazel_rs::sandbox::SpawnOptions::default(),
            worker: bazel_rs::worker::WorkerOptions::default(),
            workspace_status: bazel_rs::workspace_status::WorkspaceStatusOptions::default(),
            no_build: false,
            ui: bazel_rs::progress::UiOptions::default(),
            bep: bazel_rs::bep::Options::default(),
            profile: bazel_rs::profile::Options::default(),
            exec_log: bazel_rs::exec_log::Options::default(),
            module: bazel_rs::mod_command::ModOptions::default(),
            target_pattern_file: None,
            configuration: if command == "query" {
                // query is configuration-independent; it accepts (and validates)
                // the modelled CoreOptions (runtime/commands/QueryCommand.java:59-67).
                bazel_rs::configuration::CommandLineOptions::for_query()
            } else {
                bazel_rs::configuration::CommandLineOptions::default()
            },
            query: bazel_rs::engine::query::QueryOptions::default(),
            cquery: bazel_rs::engine::cquery::Options::default(),
            aquery: bazel_rs::aquery::Options::default(),
            lockfile_mode: bazel_rs::lockfile::LockfileMode::default(),
            lockfile_target: bazel_rs::registry_session::LockfileTarget::Workspace,
            action_dump: None,
            allowed_yanked_flags: Vec::new(),
            deleted_packages: Vec::new(),
            raw_registries: Vec::new(),
            execution: Default::default(),
        }
    }

    /// One option (and its separate value) of `build` or `query`.
    fn parse(&mut self, command: &str, unit: &bazelrc::Unit) -> Result<(), String> {
        let arg = unit.option.text.as_str();
        let next = unit.value.as_ref().map(|value| value.text.as_str());
        if unit.option.from_rc()
            && let Some(name) = bazelrc::native_only_option(arg)
        {
            return Err(bazelrc::native_only_error(
                name,
                &unit.option.origin_suffix(),
            ));
        }
        // ClientOptions.clientEnv (every command): converted here, applied
        // by priority from the whole option list (client_env_overrides).
        if let Some(parsed) = bazel_rs::rc_options::value_option(arg, next, "client_env") {
            let (form, value, _) = parsed?;
            bazel_rs::client_env::Overrides::parse(value)
                .map_err(|error| format!("While parsing option {form}: {error}"))?;
            return Ok(());
        }
        let query = if command == "query" {
            self.query.parse(arg, next)?
        } else if command == "cquery" {
            self.cquery.parse(arg, next)?
        } else if command == "aquery" {
            self.aquery.parse(arg, next)?
        } else {
            None
        };
        // The build event files, the profile and the execution log of the
        // commands that build (crate::bep, crate::profile, crate::exec_log).
        let reports = builds(command);
        // Cquery inherits TestCommand options, but only the explicit
        // analysis dispatch above decides whether anything executes.
        let registered_command = command;
        // AqueryCommand inherits BuildCommand's options.
        let command = match command {
            "cquery" => "test",
            "aquery" => "build",
            command => command,
        };
        let used_next = if let Some(used) = query {
            used
        } else if let Some(used) = (command == "mod")
            .then(|| self.module.parse(arg, next))
            .flatten()
        {
            used
        } else if let Some(used) = self.rc.parse(
            if command == "cquery" { "test" } else { command },
            arg,
            next,
            &unit.option.origin_suffix(),
        )? {
            used
        } else if let Some(used) = self.ui.parse(arg, next) {
            // UiOptions (every command): the progress display's.
            used?
        } else if let Some(used) = self.execution.parse(builds(command), arg, next) {
            // crate::execution_options (build request, execution, output
            // filtering; `--modify_execution_info` for every command).
            used?
        } else if let Some(disabled) =
            bazel_rs::module_cli::repository_disable_download_argument(arg)?
        {
            self.downloads = !disabled;
            false
        } else if arg == "--incompatible_autoload_externally=" {
            // This engine never autoloads native symbols from external rules.
            // The explicit empty Bazel setting requests precisely that model;
            // nonempty autoload requests remain unsupported, not ignored.
            false
        } else if let Some(value) = bazel_rs::configuration::boolean_option(
            arg,
            "incompatible_disable_starlark_host_transitions",
        ) {
            // A Starlark semantics option of every loading command
            // (packages/semantics/BuildLanguageOptions.java:590-598).
            self.resolver.disable_starlark_host_transitions = value?;
            false
        } else if let Some(value) =
            bazel_rs::configuration::boolean_option(arg, "incompatible_disallow_empty_glob")
        {
            // A Starlark semantics option of every loading command
            // (packages/semantics/BuildLanguageOptions.java:436-449).
            self.resolver.allow_empty_glob = !value?;
            false
        } else if let Some(value) = bazel_rs::configuration::boolean_option(
            arg,
            "incompatible_config_setting_private_default_visibility",
        ) {
            // PackageOptions (pkgcache/PackageOptions.java:132-143).
            self.resolver.config_setting_private_default_visibility = value?;
            false
        } else if let Some(value) =
            bazel_rs::configuration::boolean_option(arg, "incompatible_no_implicit_file_export")
        {
            // A Starlark semantics option of every loading command
            // (packages/semantics/BuildLanguageOptions.java:485-494).
            self.resolver.no_implicit_file_export = value?;
            false
        } else if let Some(value) =
            bazel_rs::configuration::boolean_option(arg, "experimental_google_legacy_api")
        {
            // Starlark semantics options of every loading command
            // (packages/semantics/BuildLanguageOptions.java:313-321,
            // 559-567, 653-660), read by java_common's getters.
            self.resolver.java_semantics.google_legacy_api = value?;
            false
        } else if let Some(value) = bazel_rs::configuration::boolean_option(
            arg,
            "incompatible_java_info_merge_runtime_module_flags",
        ) {
            self.resolver
                .java_semantics
                .java_info_merge_runtime_module_flags = value?;
            false
        } else if let Some(value) =
            bazel_rs::configuration::boolean_option(arg, "experimental_cc_shared_library")
        {
            // A Starlark semantics option (BuildLanguageOptions.java), read by
            // cc_common.check_experimental_cc_shared_library().
            self.resolver.java_semantics.experimental_cc_shared_library = value?;
            false
        } else if let Some(value) = bazel_rs::configuration::boolean_option(
            arg,
            "incompatible_disable_non_executable_java_binary",
        ) {
            self.resolver
                .java_semantics
                .disable_non_executable_java_binary = value?;
            false
        } else if let Some(profile) = bazel_rs::module_cli::builtin_profile_argument(arg)? {
            self.resolver.builtin_profile = profile;
            false
        } else if arg == "--override_repository" || arg.starts_with("--override_repository=") {
            return Err(format!(
                "unsupported option --override_repository{}; MODULE overrides do not replace the built-in repository filesystem",
                unit.option.origin_suffix()
            ));
        } else if let Some(parsed) =
            bazel_rs::rc_options::value_option(arg, next, "deleted_packages")
        {
            // PackageOptions.deletedPackages: every loading command.
            let (form, value, used) = parsed?;
            self.deleted_packages.extend(
                bazel_rs::ignored::parse_deleted_packages(value)
                    .map_err(|error| format!("While parsing option {form}: {error}"))?,
            );
            used
        } else if let Some(parsed) =
            bazel_rs::rc_options::value_option(arg, next, "check_direct_dependencies")
        {
            // RepositoryOptions.checkDirectDependencies (:305-319), an
            // option of every command.
            let (form, value, used) = parsed?;
            self.resolver.check_direct_dependencies =
                bazel_rs::module_graph::CheckDirectDeps::parse(value)
                    .map_err(|error| format!("While parsing option {form}: {error}"))?;
            used
        } else if arg == "--registry" {
            let value = next.ok_or("--registry requires a URL")?;
            self.resolver
                .registries
                .push(bazel_rs::module_cli::registry_path(value)?);
            self.raw_registries.push(value.to_owned());
            true
        } else if builds(command) && arg == "--workspace_status_command" {
            // WorkspaceStatusAction.Options (:70-97) is a module command
            // option of `build` only (BazelWorkspaceStatusModule
            // .getCommandOptions :323-328); every command that inherits
            // build options accepts it (BlazeCommandUtils.getOptions
            // :90-96 recursing inheritsOptionsFrom: RunCommand and
            // TestCommand inherit BuildCommand, CoverageCommand inherits
            // TestCommand), and rc `build` lines apply to those commands
            // the same way. `query` does NOT inherit build options
            // (QueryCommand lists its own options, no inheritsOptionsFrom)
            // and rejects it as unrecognized. The native's builds() is
            // build/run/test, hence the gate.
            self.workspace_status.command = next
                .ok_or("--workspace_status_command requires a path")?
                .to_owned();
            true
        } else if let Some(value) = arg
            .strip_prefix("--workspace_status_command=")
            .filter(|_| builds(command))
        {
            self.workspace_status.command = value.to_owned();
            false
        } else if builds(command) && arg == "--embed_label" {
            // The --embed_label converter (OneLineStringConverter
            // :216-233) rejects a multi-line value at parse time.
            let value = next.ok_or("--embed_label requires a label")?;
            bazel_rs::workspace_status::validate_embed_label(value)?;
            self.workspace_status.embed_label = value.to_owned();
            true
        } else if let Some(value) = arg
            .strip_prefix("--embed_label=")
            .filter(|_| builds(command))
        {
            bazel_rs::workspace_status::validate_embed_label(value)?;
            self.workspace_status.embed_label = value.to_owned();
            false
        } else if builds(command) && matches!(arg, "--nobuild" | "--nobuild=true" | "--build=false")
        {
            // BuildRequestOptions.performExecutionPhase (:154-160):
            // --nobuild (the --build boolean's negation) stops before the
            // execution phase.
            self.no_build = true;
            false
        } else if builds(command) && arg.starts_with("--nobuild=") {
            // The `no`-prefixed boolean form takes no value
            // (OptionsParserImpl: `--nobuild=false :: Unexpected value
            // after boolean option: --nobuild=false`, genuine capture).
            return Err(
                match bazel_rs::configuration::boolean_option(arg, "build") {
                    Some(Ok(_)) | None => {
                        format!("{arg} :: Unexpected value after boolean option: {arg}")
                    }
                    Some(Err(error)) => error,
                },
            );
        } else if builds(command) && matches!(arg, "--build" | "--build=true") {
            self.no_build = false;
            false
        } else if let Some(value) = arg.strip_prefix("--registry=") {
            self.resolver
                .registries
                .push(bazel_rs::module_cli::registry_path(value)?);
            self.raw_registries.push(value.to_owned());
            false
        } else if arg == "--lockfile_mode" || arg.starts_with("--lockfile_mode=") {
            let (value, used) = match arg.strip_prefix("--lockfile_mode=") {
                Some(value) => (value, false),
                None => (next.ok_or("--lockfile_mode requires a value")?, true),
            };
            self.lockfile_mode = bazel_rs::lockfile::LockfileMode::parse(value)?;
            used
        } else if let Some(value) = arg.strip_prefix("--native-lockfile=") {
            self.lockfile_target = bazel_rs::registry_session::LockfileTarget::parse(value)?;
            false
        } else if arg == "--native-lockfile" {
            return Err(
                "--native-lockfile requires =workspace, =readonly or =/absolute/path".into(),
            );
        } else if let Some(value) = arg.strip_prefix("--native-action-dump=") {
            self.action_dump = Some(PathBuf::from(value));
            false
        } else if matches!(
            arg,
            "--verify_repo_tampering"
                | "--verify_repo_tampering=true"
                | "--noverify_repo_tampering=false"
        ) {
            // Native-only: full re-hash warm verification (Step B);
            // BAZEL_RS_VERIFY_REPOS=full is the env equivalent.
            bazel_rs::repository_store::set_verify_full();
            false
        } else if matches!(
            arg,
            "--noverify_repo_tampering"
                | "--noverify_repo_tampering=true"
                | "--verify_repo_tampering=false"
        ) {
            false
        } else if arg == "--allow_yanked_versions" {
            self.allowed_yanked_flags.push(
                next.ok_or("--allow_yanked_versions requires a value")?
                    .to_owned(),
            );
            true
        } else if let Some(value) = arg.strip_prefix("--allow_yanked_versions=") {
            self.allowed_yanked_flags.push(value.to_owned());
            false
        } else if matches!(
            arg,
            "--ignore_dev_dependency"
                | "--ignore_dev_dependency=true"
                | "--noignore_dev_dependency=false"
        ) {
            self.resolver.ignore_dev_dependencies = true;
            false
        } else if matches!(
            arg,
            "--noignore_dev_dependency"
                | "--noignore_dev_dependency=true"
                | "--ignore_dev_dependency=false"
        ) {
            self.resolver.ignore_dev_dependencies = false;
            false
        } else if let Some(parsed) = (builds(command) || command == "query")
            .then(|| bazel_rs::rc_options::value_option(arg, next, "target_pattern_file"))
            .flatten()
        {
            // A BuildRequestOptions option: `query` does not register it
            // (genuine `--target_pattern_file=f :: Unrecognized option`).
            if command == "query" {
                return Err(format!("{arg} :: Unrecognized option: {arg}"));
            }
            let (_, value, used) = parsed?;
            self.target_pattern_file = Some(value.to_owned());
            used
        } else if builds(command) && arg == "--jobs" {
            self.jobs = parse_jobs(next.ok_or("--jobs requires a positive integer")?)?;
            true
        } else if let Some(value) = arg.strip_prefix("--jobs=").filter(|_| builds(command)) {
            self.jobs = parse_jobs(value)?;
            false
        } else if builds(command) && arg == "--loading_phase_threads" {
            self.loading_phase_threads = Some(parse_loading_phase_threads(
                next.ok_or("--loading_phase_threads requires a positive integer or 'auto'")?,
            )?);
            true
        } else if let Some(value) = arg
            .strip_prefix("--loading_phase_threads=")
            .filter(|_| builds(command))
        {
            self.loading_phase_threads = Some(parse_loading_phase_threads(value)?);
            false
        } else if arg == "--memory-limit" {
            self.memory_limit_mb = Some(parse_memory_limit_mb(
                next.ok_or("--memory-limit requires a value in MB")?,
            )?);
            true
        } else if let Some(value) = arg.strip_prefix("--memory-limit=") {
            self.memory_limit_mb = Some(parse_memory_limit_mb(value)?);
            false
        } else if builds(command) && arg == "--spawn_strategy" {
            // CommaSeparatedNonEmptyOptionListConverter (ExecutionOptions.
            // java:63-75): highest priority first; the option is not
            // allowMultiple, so a repeated flag replaces the list.
            self.spawn.spawn_strategy =
                strategy_list(next.ok_or("--spawn_strategy requires a value")?)?;
            true
        } else if let Some(value) = arg
            .strip_prefix("--spawn_strategy=")
            .filter(|_| builds(command))
        {
            self.spawn.spawn_strategy = strategy_list(value)?;
            false
        } else if builds(command) && arg == "--genrule_strategy" {
            // ExecutionOptions.java:77-87: Genrule-only, deprecated in favor
            // of --strategy=Genrule=; a repeated flag replaces the list.
            self.spawn.genrule_strategy =
                strategy_list(next.ok_or("--genrule_strategy requires a value")?)?;
            true
        } else if let Some(value) = arg
            .strip_prefix("--genrule_strategy=")
            .filter(|_| builds(command))
        {
            self.spawn.genrule_strategy = strategy_list(value)?;
            false
        } else if builds(command)
            && arg == "--strategy"
            && let Some(value) = next
        {
            self.parse_strategy(value)?;
            true
        } else if builds(command)
            && let Some(value) = arg.strip_prefix("--strategy=")
        {
            self.parse_strategy(value)?;
            false
        } else if builds(command)
            && let Some(consumed) = self.parse_worker_option(arg, next)?
        {
            consumed
        } else if builds(command)
            && let Some(mode) = bazel_rs::action::parse_subcommands(arg)
        {
            // ExecutionOptions.showSubcommands (`--subcommands`, `-s`).
            bazel_rs::action::set_subcommands(mode?);
            false
        } else if builds(command)
            && let Some(value) = bazel_rs::configuration::boolean_option(arg, "sandbox_debug")
        {
            // SandboxOptions.java:87-97.
            self.spawn.sandbox_debug = value?;
            false
        } else if builds(command)
            && let Some(value) =
                bazel_rs::configuration::boolean_option(arg, "sandbox_default_allow_network")
                    .or_else(|| {
                        bazel_rs::configuration::boolean_option(
                            arg,
                            "experimental_sandbox_default_allow_network",
                        )
                    })
        {
            // SandboxOptions.java:283-292: network access is allowed in
            // sandboxes by default (the old name is accepted like Bazel's).
            self.spawn.sandbox_default_allow_network = value?;
            false
        } else if builds(command)
            && let Some(value) =
                bazel_rs::configuration::boolean_option(arg, "sandbox_fake_hostname")
        {
            // SandboxOptions.java:112-117.
            self.spawn.sandbox_fake_hostname = value?;
            false
        } else if builds(command)
            && let Some(value) =
                bazel_rs::configuration::boolean_option(arg, "sandbox_fake_username")
        {
            // SandboxOptions.java:120-125.
            self.spawn.sandbox_fake_username = value?;
            false
        } else if builds(command)
            && let Some(value) =
                bazel_rs::configuration::boolean_option(arg, "sandbox_enable_loopback_device")
        {
            // SandboxOptions.java:403-411.
            self.spawn.sandbox_enable_loopback_device = value?;
            false
        } else if builds(command)
            && matches!(
                arg,
                "--sandbox_writable_path" | "--sandbox_block_path" | "--sandbox_tmpfs_path"
            )
        {
            let path = next.ok_or_else(|| format!("{arg} requires a value"))?;
            self.parse_sandbox_path(arg, path)?;
            true
        } else if builds(command)
            && let Some(parsed) =
                bazel_rs::rc_options::value_option(arg, next, "sandbox_add_mount_pair")
        {
            let (form, value, used) = parsed?;
            self.parse_mount_pair(&form, value)?;
            used
        } else if builds(command)
            && let Some(value) = arg
                .strip_prefix("--sandbox_writable_path=")
                .or_else(|| arg.strip_prefix("--sandbox_block_path="))
                .or_else(|| arg.strip_prefix("--sandbox_tmpfs_path="))
        {
            self.parse_sandbox_path(arg, value)?;
            false
        } else if builds(command)
            && let Some(value) = bazel_rs::configuration::boolean_option(arg, "run_validations")
                .or_else(|| {
                    bazel_rs::configuration::boolean_option(arg, "experimental_run_validations")
                })
        {
            // BuildRequestOptions.runValidationActions (BuildRequestOptions.
            // java:178-190; experimental_run_validations is the old name).
            self.output.run_validations = value?;
            false
        } else if builds(command)
            && let Some(value) =
                bazel_rs::configuration::boolean_option(arg, "experimental_use_validation_aspect")
        {
            // The ASPECT ValidationMode of OutputGroupInfo.determineOutputGroups
            // (OutputGroupInfo.java:246-250): validation outputs are promoted
            // by the ValidateTarget aspect (N58, rules/core/ValidateTarget.java).
            self.output.use_validation_aspect = value?;
            false
        } else if builds(command)
            && let Some(value) = bazel_rs::configuration::boolean_option(arg, "verbose_failures")
        {
            self.verbose_failures = value?;
            false
        } else if builds(command) && arg == "--show_result" {
            let value = next.ok_or("--show_result requires a value")?;
            self.show_result = value.parse().map_err(|_| {
                format!("While parsing option --show_result={value}: '{value}' is not an int")
            })?;
            true
        } else if let Some(value) = arg
            .strip_prefix("--show_result=")
            .filter(|_| builds(command))
        {
            self.show_result = value.parse().map_err(|_| {
                format!("While parsing option --show_result={value}: '{value}' is not an int")
            })?;
            false
        } else if builds(command) && arg == "--aspects" {
            // BuildRequestOptions.aspects (CommaSeparatedOptionListConverter,
            // allowMultiple); the label%name parsing happens with the
            // repository mapping, in the engine.
            let value = next.ok_or("--aspects requires a value")?;
            self.aspects.extend(
                value
                    .split(',')
                    .filter(|token| !token.is_empty())
                    .map(str::to_owned),
            );
            true
        } else if builds(command) && arg == "--aspects_parameters" {
            // BuildRequestOptions.aspectsParameters (AssignmentConverter).
            let value = next.ok_or("--aspects_parameters requires a value")?;
            let (key, assigned) = value.split_once('=').ok_or_else(|| {
                format!("While parsing option --aspects_parameters={value}: expected key=value")
            })?;
            self.aspects_parameters
                .push((key.to_owned(), assigned.to_owned()));
            true
        } else if let Some(value) = arg.strip_prefix("--aspects=").filter(|_| builds(command)) {
            self.aspects.extend(
                value
                    .split(',')
                    .filter(|token| !token.is_empty())
                    .map(str::to_owned),
            );
            false
        } else if let Some(value) = arg
            .strip_prefix("--aspects_parameters=")
            .filter(|_| builds(command))
        {
            let (key, assigned) = value.split_once('=').ok_or_else(|| {
                format!("While parsing option --aspects_parameters={value}: expected key=value")
            })?;
            self.aspects_parameters
                .push((key.to_owned(), assigned.to_owned()));
            false
        } else if builds(command) && arg == "--output_groups" {
            // CommaSeparatedOptionListConverter with allowMultiple: repeated
            // flags accumulate, empty segments drop out
            // (BuildRequestOptions.java:160-177).
            let value = next.ok_or("--output_groups requires a value")?;
            self.output.parse_groups(value);
            true
        } else if let Some(value) = arg
            .strip_prefix("--output_groups=")
            .filter(|_| builds(command))
        {
            self.output.parse_groups(value);
            false
        } else if bazel_rs::runfiles_tree::is_configured_runfiles_option(arg) {
            // One source of truth, including query conversion and second-pass
            // MODULE alias rewriting. No global runfiles side effect survives.
            self.configuration.parse(arg, next)?;
            false
        } else if let Some(result) = builds(command).then(|| self.runfiles.parse(arg)).flatten() {
            result?;
            false
        } else if let Some(used) = (command == "run"
            || command == "test"
            // CoreOptions.runUnder and the shell are build options too
            // (a LabelRunUnder adds the runner to every test's runfiles).
            || (command == "build"
                && ["--run_under", "--shell_executable"].iter().any(|name| {
                    arg == *name || arg.strip_prefix(name).is_some_and(|rest| rest.starts_with('='))
                })))
        .then(|| self.parse_run(arg, next))
        .transpose()?
        .flatten()
        {
            used
        } else if let Some(used) = reports.then(|| self.bep.parse(arg, next)).flatten() {
            used?
        } else if let Some(used) = reports.then(|| self.profile.parse(arg, next)).flatten() {
            used?
        } else if let Some(used) = (!reports).then(|| self.profile.parse(arg, next)).flatten() {
            // CommonCommandOptions' profiler options are every command's.
            // A command that builds nothing natively writes no profile, so
            // the options that only shape one (`--noslim_profile`,
            // `--experimental_profile_include_*`, …) have no effect, as
            // they have none on `build` without `--profile`; asking for a
            // profile fails explicitly.
            let used = used?;
            if self.profile.path.is_some() || self.profile.generate == Some(true) {
                return Err(format!(
                    "unsupported option {arg:?}{}: bazel-rs writes no profile for `{registered_command}`; options are never silently ignored",
                    unit.option.origin_suffix()
                ));
            }
            used
        } else if let Some(used) = reports.then(|| self.exec_log.parse(arg, next)).flatten() {
            used?
        } else if let Some(used) = self.credentials.parse(arg, next) {
            used?
        } else if let Some(used) = self.remote.parse(arg, next) {
            used?
        } else if builds(command) && self.test.parse_keep_going(arg)? {
            false
        } else if let Some(used) = builds(command)
            .then(|| self.test.parse(arg, next))
            .transpose()?
            .flatten()
        {
            used
        } else if let bazel_rs::configuration::Parsed::Consumed(used) =
            self.configuration.parse(arg, next)?
        {
            used
        } else if let Some(used) = bazel_rs::rc_options::no_effect_option(
            registered_command,
            arg,
            &unit.option.origin_suffix(),
        ) {
            used?
        } else if let Some(used) = bazel_rs::option_defaults::default_option(
            registered_command,
            arg,
            next,
            &unit.option.origin_suffix(),
        ) {
            // An unmodelled option spelled at its genuine default
            // (crate::option_defaults).
            used?
        } else {
            return Err(unmodelled_option(&unit.option));
        };
        if let (Some(value), false) = (next, used_next) {
            return Err(format!(
                "internal error: {arg} took the separate value {value:?} but its native parser did not consume it"
            ));
        }
        Ok(())
    }

    /// One `--strategy=<mnemonic>=<strategies>` (ExecutionOptions.java:89-93,
    /// StringToStringListConverter: `name=value1[,value2]*`; a repeated flag
    /// for the same mnemonic replaces it — a multimap put,
    /// BazelStrategyModule.java:84-89 into SpawnStrategyRegistry.java:
    /// 359-361, which keeps one list per mnemonic).
    fn parse_strategy(&mut self, value: &str) -> Result<(), String> {
        let Some((name, list)) = value.split_once('=') else {
            return Err(format!(
                "--strategy requires a 'mnemonic=strategy[,strategy...]' value, got {value:?}"
            ));
        };
        let list = strategy_list(list)?;
        if list.is_empty() {
            return Err(format!(
                "--strategy requires a 'mnemonic=strategy[,strategy...]' value, got {value:?}"
            ));
        }
        self.spawn.strategy.retain(|(other, _)| other != name);
        self.spawn.strategy.push((name.to_owned(), list));
        Ok(())
    }

    /// The persistent worker options (WorkerOptions.java; crate::worker):
    /// `Some(consumed next)` when `arg` is one of them.
    fn parse_worker_option(
        &mut self,
        arg: &str,
        next: Option<&str>,
    ) -> Result<Option<bool>, String> {
        const BOOLEANS: &[&str] = &[
            "worker_quit_after_build",
            "worker_verbose",
            "worker_sandboxing",
            "worker_multiplex",
            "experimental_worker_multiplex",
            "experimental_worker_multiplex_sandboxing",
            "experimental_worker_strict_flagfiles",
        ];
        for name in BOOLEANS {
            if let Some(value) = bazel_rs::configuration::boolean_option(arg, name) {
                let value = value?;
                let worker = &mut self.worker;
                match *name {
                    "worker_quit_after_build" => worker.quit_after_build = value,
                    "worker_verbose" => worker.verbose = value,
                    "worker_sandboxing" => worker.sandboxing = value,
                    "worker_multiplex" | "experimental_worker_multiplex" => {
                        worker.multiplex = value
                    }
                    "experimental_worker_multiplex_sandboxing" => {
                        worker.multiplex_sandboxing = value
                    }
                    _ => worker.strict_flagfiles = value,
                }
                return Ok(Some(false));
            }
        }
        const VALUED: &[&str] = &[
            "worker_max_instances",
            "worker_max_multiplex_instances",
            "experimental_worker_max_multiplex_instances",
            "worker_extra_flag",
            "experimental_worker_allowlist",
        ];
        let Some(dashless) = arg.strip_prefix("--") else {
            return Ok(None);
        };
        let (name, value, consumed) = match dashless.split_once('=') {
            Some((name, value)) if VALUED.contains(&name) => (name, value, false),
            None if VALUED.contains(&dashless) => (
                dashless,
                next.ok_or_else(|| format!("--{dashless} requires a value"))?,
                true,
            ),
            _ => return Ok(None),
        };
        let worker = &mut self.worker;
        match name {
            "worker_max_instances" => {
                if let Some(entry) = bazel_rs::worker::parse_max_instances(name, value)? {
                    worker.max_instances.push(entry);
                }
            }
            "worker_max_multiplex_instances" | "experimental_worker_max_multiplex_instances" => {
                if let Some(entry) =
                    bazel_rs::worker::parse_max_instances("worker_max_multiplex_instances", value)?
                {
                    worker.max_multiplex_instances.push(entry);
                }
            }
            "worker_extra_flag" => {
                // AssignmentConverter: `name=value`.
                let Some((mnemonic, flag)) = value.split_once('=') else {
                    return Err(format!(
                        "While parsing option --worker_extra_flag={value}: Variable definitions \
                         must be in the form of a 'name=value' assignment"
                    ));
                };
                worker
                    .extra_flags
                    .push((mnemonic.to_owned(), flag.to_owned()));
            }
            _ => {
                // CommaSeparatedOptionListConverter; the last flag wins.
                worker.allowlist = Some(
                    value
                        .split(',')
                        .filter(|entry| !entry.is_empty())
                        .map(str::to_owned)
                        .collect(),
                );
            }
        }
        Ok(Some(consumed))
    }

    /// One `--sandbox_add_mount_pair` value (SandboxOptions.java:173-180,
    /// MountPairConverter): converter errors are Bazel's; the pair is a bind
    /// mount of the namespace sandbox (crate::sandbox::SpawnOptions
    /// ::sandbox_add_mount_pair), ignored by the fallback sandbox like
    /// genuine's processwrapper-sandbox ignores it.
    fn parse_mount_pair(&mut self, form: &str, value: &str) -> Result<(), String> {
        let pair = bazel_rs::sandbox::mount_pair(value)
            .map_err(|error| format!("While parsing option {form}: {error}"))?;
        self.spawn.sandbox_add_mount_pair.push(pair);
        Ok(())
    }

    /// One `--sandbox_{writable,block,tmpfs}_path` value (SandboxOptions;
    /// allowMultiple, absolute paths in Bazel; a relative path resolves
    /// against the client cwd as AbsolutePathFragmentConverter would).
    fn parse_sandbox_path(&mut self, arg: &str, value: &str) -> Result<(), String> {
        if value.is_empty() {
            return Err(format!("{arg} requires a path"));
        }
        let path = std::path::Path::new(value);
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|e| format!("{arg}: cannot resolve the client directory: {e}"))?
                .join(path)
        };
        match arg.split_once('=').map(|(name, _)| name).unwrap_or(arg) {
            "--sandbox_writable_path" => self.spawn.sandbox_writable_path.push(path),
            "--sandbox_block_path" => self.spawn.sandbox_block_path.push(path),
            "--sandbox_tmpfs_path" => self.spawn.sandbox_tmpfs_path.push(path),
            other => {
                return Err(format!(
                    "internal error: {other} is not a sandbox path option"
                ));
            }
        }
        Ok(())
    }
}

impl NativeOptions {
    /// One RunCommand.RunOptions option (or `--run_under`/`--shell_executable`):
    /// `Some(used_next)` when it is one.
    fn parse_run(&mut self, arg: &str, next: Option<&str>) -> Result<Option<bool>, String> {
        let run = &mut self.run;
        for (name, slot) in [
            ("run", &mut run.run),
            ("run_in_cwd", &mut run.run_in_cwd),
            ("omit_run_args", &mut run.omit_run_args),
        ] {
            if let Some(value) = bazel_rs::configuration::boolean_option(arg, name) {
                *slot = value?;
                return Ok(Some(false));
            }
        }
        for name in ["script_path", "run_env", "run_under", "shell_executable"] {
            let flag = format!("--{name}");
            let (value, used) = if arg == flag {
                (
                    next.ok_or_else(|| format!("{flag} requires a value"))?,
                    true,
                )
            } else if let Some(value) = arg.strip_prefix(&format!("{flag}=")) {
                (value, false)
            } else {
                continue;
            };
            match name {
                "script_path" => run.script_path = Some(value.to_owned()),
                // Converters.EnvVarsConverter: N42's parser (crate::action_env).
                "run_env" => {
                    run.run_env
                        .push(bazel_rs::action_env::EnvVar::parse(value).map_err(|error| {
                            format!("While parsing option --run_env={value}: {error}")
                        })?)
                }
                "run_under" => {
                    // RunUnderConverter (analysis/config/RunUnderConverter.java:33-57).
                    run.run_under = Some(bazel_rs::run_command::RunUnder::parse(value).map_err(
                        |error| format!("While parsing option --run_under={value}: {error}"),
                    )?);
                }
                _ => run.shell = value.to_owned(),
            }
            return Ok(Some(used));
        }
        Ok(None)
    }
}

/// `--aspects` label parsing (BuildView.createTopLevelAspectKeys,
/// BuildView.java:549-615): `{bzl-file-label}%{name}`, with the legacy
/// relative spelling converted to an absolute label; a native aspect name
/// (ValidateTarget) stays as its class name.
fn resolve_aspects(
    engine: &bazel_rs::engine::Engine,
    aspects: &[String],
) -> Result<Vec<String>, String> {
    let mut resolved = Vec::new();
    for aspect in aspects {
        let Some(delimiter) = aspect.find('%') else {
            // A native aspect class name; only the validation aspect exists
            // natively (BuildRequest.getAspects appends ValidateTarget).
            if aspect == "ValidateTarget" {
                resolved.push(aspect.clone());
            } else {
                return Err(format!("Aspect '{aspect}' is unknown"));
            }
            continue;
        };
        let mut bzl = aspect[..delimiter].to_owned();
        if !bzl.starts_with("//") && !bzl.starts_with('@') {
            // "Legacy" behavior of the '--aspects' parameter: a relative
            // `foo/bar.bzl%a` becomes `//foo:bar.bzl%a` (BuildView.java:566-583).
            if let Some(stripped) = bzl.strip_prefix('/') {
                bzl = stripped.to_owned();
            }
            bzl = match bzl.rfind('/') {
                Some(slash) => format!("//{}:{}", &bzl[..slash], &bzl[slash + 1..]),
                None => format!("//:{bzl}"),
            };
            if !bzl.ends_with(".bzl") {
                bzl.push_str(".bzl");
            }
        }
        let name = &aspect[delimiter + 1..];
        let label = engine
            .parse_option_label(&bzl)
            .map_err(|error| format!("Invalid aspect '{aspect}': {error}"))?;
        resolved.push(format!("{label}%{name}"));
    }
    Ok(resolved)
}

/// An option argument this profile does not model: Bazel's `Unrecognized
/// option` when it is certainly not a Bazel option, otherwise an explicit
/// unsupported-option error naming the rc file:line it came from (options
/// are never silently ignored).
fn unmodelled_option(arg: &bazelrc::Arg) -> String {
    let text = arg.text.as_str();
    let suffix = arg.origin_suffix();
    bazel_rs::configuration::unrecognized_option(text).unwrap_or_else(|| {
        format!("unsupported option {text:?}{suffix}; options are never silently ignored")
    })
}

/// BazelRepositoryModule.beforeCommand's repository cache settings
/// (:309-401): the shared download cache (crate::repository_cache) and the
/// repo contents cache's checks. bazel-rs keeps fetched repositories in its
/// own repository store, so the repo contents cache is accepted without
/// being written (docs/REPOSITORY_CACHE.md); its location is still checked
/// like genuine's, which fails a command whose repo contents cache is inside
/// the workspace or contains the output base.
fn install_repository_cache(
    rc: &bazel_rs::rc_options::RcOptions,
    root: &Path,
    output_base: &Path,
    repository_environment: &[(std::ffi::OsString, std::ffi::OsString)],
) -> Result<(), String> {
    let path = rc
        .repository_cache
        .as_deref()
        .and_then(|value| bazel_rs::repository_cache::resolve(value, root));
    let contents = match rc.repo_contents_cache.as_deref() {
        Some(value) => bazel_rs::repository_cache::resolve(value, root),
        None => path
            .as_ref()
            .map(|path| path.join(bazel_rs::repository_cache::CONTENTS_DIR)),
    };
    if let Some(contents) = &contents {
        let resolve = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
        let resolved_output_base = resolve(output_base);
        let resolved_contents = resolve(contents);
        // BAD_REPO_CONTENTS_CACHE (exit 2).
        if resolved_output_base.starts_with(&resolved_contents) {
            return Err(bazel_rs::exit_code::command_line(format!(
                "The output base [{}] is inside the repo contents cache [{}]. This can cause spurious failures. Disable the repo contents cache with `--repo_contents_cache=`, or specify `--repo_contents_cache=<path that doesn't contain the output base>`.",
                resolved_output_base.display(),
                resolved_contents.display()
            )));
        }
        if contents.starts_with(root) {
            return Err(bazel_rs::exit_code::command_line(format!(
                "The repo contents cache [{}] is inside the main repo [{}]. This can cause spurious failures. Disable the repo contents cache with `--repo_contents_cache=`, or specify `--repo_contents_cache=<path outside the main repo>`.",
                contents.display(),
                root.display()
            )));
        }
    }
    let no_default_canonical_id = repository_environment.iter().any(|(name, value)| {
        name == "BAZEL_HTTP_RULES_URLS_AS_DEFAULT_CANONICAL_ID" && value == "0"
    });
    bazel_rs::repository_cache::install(bazel_rs::repository_cache::Settings {
        path,
        no_default_canonical_id,
    });
    Ok(())
}

/// Credential helpers and the remote cache (CredentialModule,
/// BazelRepositoryModule.beforeCommand and RemoteModule.setup; N41,
/// docs/REMOTE_CACHE.md): helper paths resolve eagerly for every command; an
/// http(s) or gRPC cache is set up for every command too (RemoteOptions is a common
/// option class), so an http:// cache invokes the helper at startup.
/// Returns whether a remote cache is active.
fn setup_credentials_and_remote(
    root: &Path,
    credential_options: &bazel_rs::credentials::CredentialOptions,
    remote_options: &bazel_rs::remote_cache::RemoteOptions,
) -> Result<bool, String> {
    let path = std::env::var("PATH").unwrap_or_default();
    // RemoteModule.beforeCommand creates the credentials for any remote
    // cache (http(s) or gRPC).
    let remote_cache = !remote_options.executor.is_empty() || !remote_options.cache.is_empty();
    let credentials =
        match bazel_rs::credentials::Credentials::new(credential_options, Some(root), &path) {
            Ok(credentials) => credentials,
            Err(error) => {
                // Both modules report the path error; the last exit wins
                // (BazelRepositoryModule.java:446-477, RemoteModule.java:604-621).
                eprintln!("ERROR: {error}");
                if remote_cache {
                    eprintln!("ERROR: {error}");
                    return Err("Error initializing RemoteModule".into());
                }
                return Err("Error initializing credential helper".into());
            }
        };
    let remote = match bazel_rs::remote_cache::setup(remote_options, Some(&credentials)) {
        Ok(remote) => remote,
        Err(error) => {
            for line in &error.errors {
                eprintln!("ERROR: {line}");
            }
            return Err(error.exit);
        }
    };
    bazel_rs::credentials::install(credentials);
    let enabled = remote.is_some();
    if let Some(remote) = remote {
        bazel_rs::remote_cache::install(remote);
        // Build without the Bytes (crate::remote_outputs): the patterns
        // were checked when parsed.
        bazel_rs::remote_outputs::install(bazel_rs::remote_outputs::Policy {
            mode: remote_options.download_outputs,
            patterns: remote_options
                .download_regex
                .iter()
                .filter_map(|text| {
                    bazel_rs::remote_outputs::pattern("remote_download_regex", text).ok()
                })
                .collect(),
            ttl: remote_options.cache_ttl,
            download: Default::default(),
            retries: remote_options.eviction_retries.max(0) as u32,
        });
    }
    Ok(enabled)
}

/// The client's rc evaluation (OptionProcessor::ParseOptions,
/// src/main/cpp/option_processor.cc:523-564) and the server's rc structuring
/// and --config expansion for `command` (crate::bazelrc).
fn evaluate_rc(
    line: &bazelrc::CommandLine,
    command: &str,
    cwd: &Path,
    root: &Path,
    path_to_binary: &str,
) -> Result<bazelrc::Expanded, String> {
    let utf8 = |path: &Path| {
        path.to_str()
            .map(str::to_owned)
            .ok_or_else(|| format!("non-UTF-8 path {} is not supported", path.display()))
    };
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    let env = bazelrc::ClientEnv {
        cwd: utf8(cwd)?,
        workspace: utf8(root)?,
        home: var("HOME"),
        bazelrc_env: var("BAZELRC"),
        path_to_binary: path_to_binary.to_owned(),
        system_rc: bazelrc::SYSTEM_BAZELRC.to_owned(),
        isatty: is_standard_terminal(),
        terminal_columns: terminal_columns(),
        emacs: is_emacs_terminal(),
    };
    // --quiet (crate::ui): the command line's value until the rc files'
    // `startup` lines are processed too.
    bazel_rs::ui::set_quiet(bazelrc::search_nullary(&line.startup_args, "quiet", false));
    // An `affected` planning process (crate::affected::QUIET_EVENTS_VAR).
    if std::env::var_os(bazel_rs::affected::QUIET_EVENTS_VAR).is_some_and(|value| value == "1") {
        bazel_rs::ui::set_hidden_kinds(bazel_rs::affected::QUIET_EVENT_KINDS);
    }
    let mut warnings = Vec::new();
    let rc_files = if bazelrc::search_nullary(&line.startup_args, "ignore_all_rc_files", false) {
        Vec::new()
    } else {
        let read = bazelrc::read_rc_files(line, &env, &mut warnings);
        // The client logs these as it reads the files.
        for warning in warnings.drain(..) {
            warn(&warning);
        }
        read?
    };
    let mut provenance = Vec::new();
    let startup =
        match bazelrc::process_startup_options(&rc_files, line, &mut warnings, &mut provenance) {
            Ok(startup) => startup,
            Err(error) => {
                for note in provenance {
                    bazel_rs::note!("INFO: {note}");
                }
                return Err(error);
            }
        };
    bazel_rs::ui::set_quiet(startup.quiet);
    BLOCK_FOR_LOCK.store(startup.block_for_lock, std::sync::atomic::Ordering::Relaxed);
    bazel_rs::remote_repo_cache::set_requested(startup.remote_repo_contents_cache);
    if let Some(path) = startup.output_base {
        bazel_rs::worktree::install_output_base(cwd, &path)?;
    }
    for warning in warnings {
        warn(&warning);
    }
    // GetServerExeArgs (blaze.cc:1558-1560) runs for every command but a
    // server-mode `shutdown` that finds no server (:1542-1548), which is
    // always the native case.
    if (startup.batch || command != "shutdown")
        && let Some(warning) = bazelrc::java_home_warning(startup.autodetect_server_javabase)
    {
        warn(warning);
    }
    if startup.batch {
        if command == "shutdown" {
            warn(bazelrc::BATCH_SHUTDOWN_WARNING);
        }
        batch_server_started();
    }
    let blazerc = bazelrc::blazerc_options(&env, &rc_files);
    Ok(bazelrc::expand(
        command,
        &blazerc,
        &line.command_args,
        "linux",
    ))
}

/// What a `--batch` command shows when genuine's client would exec the
/// server JVM (bazelrc::BATCH_JVM_WARNING). The batch server is never quiet:
/// the client sends `--quiet` only with a request to a running server
/// (blaze.cc:2041), so from here on the command prints like a loud one
/// (docs/STARTUP_QUIET.md).
fn batch_server_started() {
    eprintln!("{}", bazelrc::BATCH_JVM_WARNING);
    bazel_rs::ui::set_quiet(false);
    BATCH.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Whether the command runs in genuine's batch mode (`batch_server_started`).
static BATCH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// What `run` executes in batch mode, where genuine's server runs the
/// target itself (BlazeRuntime.batchMain, BlazeRuntime.java:1137-1180)
/// instead of handing it to the client: it runs every request it gets, so
/// `--norun` runs the target too (after `Runnable command line`), and
/// RunCommand puts the whole client environment over the run environment
/// (RunCommand.java:299-308), so a client value wins over `--run_env` and
/// the target's RunEnvironmentInfo, and a cleared variable the client has
/// (RUNFILES_DIR, `--run_env==NAME`) is back. `None` where the client's
/// contract holds: the run environment as computed.
fn batch_run_environment(
    environment: &std::collections::BTreeMap<String, String>,
    client_env: &std::collections::BTreeMap<String, String>,
) -> Option<std::collections::BTreeMap<String, String>> {
    if !BATCH.load(std::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    let mut environment = environment.clone();
    environment.extend(client_env.iter().map(|(n, v)| (n.clone(), v.clone())));
    Some(environment)
}

/// The client's messages for the commands that answer before the rc files
/// are read (`version`, `help`, `canonicalize-flags`, `dump`): the JAVA_HOME
/// warning (`bazelrc::java_home_warning`, unless `--quiet`) and
/// `batch_server_started`. The command line's `--[no]autodetect_server_javabase`,
/// `--[no]quiet` and `--[no]batch` decide (docs/BAZELRC.md, "Batch mode").
fn batch_command_line(line: &bazelrc::CommandLine) {
    let startup = &line.startup_args;
    if !bazelrc::search_nullary(startup, "quiet", false)
        && let Some(warning) = bazelrc::java_home_warning(bazelrc::search_nullary(
            startup,
            "autodetect_server_javabase",
            true,
        ))
    {
        warn(warning);
    }
    if bazelrc::search_nullary(startup, "batch", false) {
        batch_server_started();
    }
}

/// An option error: the rc notes containing the invalid argument and the
/// stored warnings, then the error (BlazeCommandDispatcher.replayEarlyExitEvents,
/// runtime/BlazeCommandDispatcher.java:923-948).
/// An option error (a command-line error: exit 2, crate::exit_code) with
/// what Bazel prints before it.
fn early_exit(options: &bazelrc::Expanded, error: &str, position: bazelrc::Position) -> String {
    // An option Bazel accepts but the native profile does not model stays a
    // native failure (exit 1): genuine has no error to match.
    if !bazel_rs::exit_code::native_limitation(error) {
        bazel_rs::exit_code::record(bazel_rs::exit_code::COMMAND_LINE_ERROR);
    }
    for note in options.early_exit_notes(error, position) {
        bazel_rs::note!("INFO: {note}");
    }
    for warning in &options.warnings[..position.warnings.min(options.warnings.len())] {
        warn(warning);
    }
    error.to_owned()
}

/// Stored warnings, then the rc notes under --announce_rc
/// (runtime/BlazeCommandDispatcher.java:578-624).
fn announce(options: &bazelrc::Expanded) {
    for warning in &options.warnings {
        warn(warning);
    }
    if options.announce {
        for note in options.all_notes() {
            bazel_rs::note!("INFO: {note}");
        }
    }
}

/// IsEmacsTerminal (src/main/cpp/blaze_util_posix.cc:803-810).
fn is_emacs_terminal() -> bool {
    std::env::var_os("EMACS").is_some_and(|value| value == "t")
        || std::env::var_os("INSIDE_EMACS").is_some()
}

/// IsStandardTerminal (src/main/cpp/blaze_util_posix.cc:812-828).
fn is_standard_terminal() -> bool {
    use std::io::IsTerminal;
    let term = std::env::var("TERM").unwrap_or_default();
    let emacs = is_emacs_terminal();
    if emacs && term == "eterm-color" {
        return true;
    }
    if term.is_empty()
        || ["dumb", "emacs", "xterm-mono", "symbolics", "9term"].contains(&term.as_str())
        || emacs
    {
        return false;
    }
    std::io::stdout().is_terminal() && std::io::stderr().is_terminal()
}

/// GetTerminalColumns (src/main/cpp/blaze_util_posix.cc:830-844) without the
/// TIOCGWINSZ ioctl (this crate forbids unsafe code): `$COLUMNS`, else 80.
fn terminal_columns() -> i64 {
    std::env::var("COLUMNS")
        .ok()
        .filter(|value| !value.is_empty())
        .and_then(|value| value.trim_start().parse::<i64>().ok())
        .unwrap_or(80)
}

/// `message` as this command prints it (--attempt_to_print_relative_paths,
/// crate::location_printer).
fn located(message: &str) -> std::borrow::Cow<'_, str> {
    bazel_rs::location_printer::located(message)
}

/// The error of a failed build's completion (UiStateTracker.buildComplete:
/// `Build did NOT complete successfully`), then the progress bar Bazel
/// draws once more while a build event transport is open
/// (crate::progress::build_failed: `FAILED: `; docs/BEP.md).
fn build_did_not_complete() {
    eprintln!("ERROR: Build did NOT complete successfully");
    bazel_rs::progress::build_failed();
}

/// The commands whose target pattern phase or analysis failure ends like
/// genuine's (B106, crate::failure_console): what follows their `ERROR:
/// Build did NOT complete successfully`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EarlyTail {
    Build,
    /// TestCommand: `Couldn't start the build. Unable to run tests` without
    /// successful targets (a loading failure, `--nobuild`), else `No test
    /// targets were found, yet testing was requested`.
    Test,
    /// RunCommand.runBuild: `Build failed. Not running target`.
    Run,
    /// CqueryCommand: nothing more, no execution phase.
    Cquery,
}

/// Whether a failure before execution takes genuine's console (B106) rather
/// than native's fatal `bazel-rs: <error>` report (docs/BAZELRC.md): not a
/// native limitation, an internal error or a host budget, nor a failure
/// whose own exit path main knows (a recorded exit code, the main
/// repository mapping, module resolution, `fetch TARGET...`, an action
/// failure already reported).
fn genuine_failure(error: &str) -> bool {
    // (Native's own words, judged by each event's first line: a rule's
    // fail() text is no native limitation, crate::failure_console.)
    !(bazel_rs::failure_console::native_report(error)
        || bazel_rs::exit_code::recorded().is_some()
        || bazel_rs::exit_code::main_repository_mapping_failure(error).is_some()
        || bazel_rs::exit_code::module_failure(
            error,
            MOD_COMMAND.load(std::sync::atomic::Ordering::Relaxed),
        )
        .is_some()
        || FETCH_TARGETS.load(std::sync::atomic::Ordering::Relaxed)
        || bazel_rs::action_console::is_reported(error))
}

/// What main does with `run`'s error before reporting it, for a failure
/// reported and ended inside `run` (B106): a snapshot verify session the
/// failure abandoned is a mismatch (crate::snapshot::verify, exit 70 when
/// strict), and the module timings aid reports.
fn before_early_report(error: &str) {
    bazel_rs::snapshot::verify::exit_if_abandoned(Some(error));
    bazel_rs::loading::module_timings::report();
}

/// Print `text` as genuine's ERROR events (crate::failure_console::events:
/// one `ERROR: ` per event of a native error text), each with its location
/// as this command prints it (`--attempt_to_print_relative_paths`: the
/// events are split at their absolute locations first).
fn eprint_error_events(text: &str) {
    for event in bazel_rs::failure_console::events(text) {
        eprint_error_event(event);
    }
}

/// One event of [`eprint_error_events`].
fn eprint_error_event(event: &str) {
    eprintln!(
        "ERROR: {}",
        located(bazel_rs::failure_console::printed(event))
    );
}

/// The target pattern phase failed without `--keep_going` (B106; genuine:
/// TargetPatternPhaseFunction's events, then BuildTool's
/// TargetParsingException): `WARNING: Target pattern parsing failed.`,
/// `ERROR: Skipping 'P': MESSAGE`, `ERROR: MESSAGE`, the summary (`INFO: 0
/// processes.`), `ERROR: Build did NOT complete successfully` and the
/// command's tail; exit 1. `test` reports a pattern that failed to expand
/// without the warning (its determineTests leaves TargetPatternPhaseFunction
/// unfinished: genuine's captures print the `Skipping` line in three of
/// five cases, the warning in none), one that does not parse with it.
/// Nothing is saved (the snapshot scope fails). `Err` (the error) when the
/// failure keeps native's fatal report ([`genuine_failure`]). `pattern`:
/// the failed pattern, and whether it did not parse.
fn fail_loading(
    tail: EarlyTail,
    error: String,
    pattern: Option<(String, bool)>,
    snapshot: bazel_rs::snapshot::Scope,
) -> Result<(), String> {
    if !genuine_failure(&error) {
        return Err(error);
    }
    snapshot.failed(&error);
    before_early_report(&error);
    let parse = pattern.as_ref().is_some_and(|(_, parse)| *parse);
    let warned = tail != EarlyTail::Test || parse;
    // A package's error events come first (genuine reports them as the
    // package loads, before the pattern phase's warning); the pattern's
    // message is the last event. (Split at their absolute locations, then
    // each located as printed.)
    let events = bazel_rs::failure_console::events(&error);
    let (message, earlier) = events.split_last().expect("an error has an event");
    for event in earlier {
        eprint_error_event(event);
    }
    // TargetParsingException's own message: the build events' (B107: a
    // BUILD file's syntax errors are events before it).
    let own = bazel_rs::failure_console::printed(message).to_owned();
    let message = located(&own);
    if warned {
        warn("Target pattern parsing failed.");
    }
    if let Some((pattern, _)) = &pattern {
        eprintln!("ERROR: Skipping '{pattern}': {message}");
    }
    eprintln!("ERROR: {message}");
    // The failure detail of TargetParsingException: the message without
    // TargetPatternResolverUtil's `while parsing 'P': `, ProcessPackage
    // Directory's `error loading package under directory 'D': ` and
    // BuildFileContainsErrorsException's `error loading package 'P': `.
    let mut detail = own.as_str();
    for prefix in [
        "while parsing '",
        "error loading package under directory '",
        "error loading package '",
    ] {
        if let Some((_, message)) = detail
            .strip_prefix(prefix)
            .and_then(|rest| rest.split_once("': "))
        {
            detail = message;
        }
    }
    bazel_rs::bep::failed_before_execution(bazel_rs::bep::EarlyFailure {
        kind: bazel_rs::bep::EarlyKind::Loading {
            reported: pattern.is_some(),
            parse,
        },
        pattern_description: Some(own.clone()),
        failed: Vec::new(),
        unconfigured: Vec::new(),
        execution: false,
    });
    finish_early(tail, false, false, Some(detail))
}

/// The analysis failed without `--keep_going` (B106; genuine: the root
/// causes' events, then SkyframeErrorProcessor's ViewCreationFailedException,
/// `Analysis of target 'L' failed; build aborted[: CAUSE]`): Skymeld's empty
/// progress line, the events, the other requested targets' build results
/// (`Target L failed to build` within the `--show_result` budget, the
/// `--verbose_failures` hint: [`AnalysisFailure`]), the abort message, the
/// summary (`INFO: 1 process: 1 internal.` with an execution phase: the
/// workspace status action ran beside the analysis; else `INFO: 0
/// processes.`), `ERROR: Build did NOT complete successfully` and the
/// command's tail; exit 1. The abort message names the requested target
/// whose analysis failed (`failure.root`; else the first requested label the
/// error mentions, else the first one). An incompatible target requested
/// under Skymeld is reported as a target that failed to build first;
/// without an execution phase as its own message. `Err` (the error) when the
/// failure keeps native's fatal report ([`genuine_failure`]).
fn fail_analysis(
    tail: EarlyTail,
    error: &str,
    requested: &[bazel_rs::label::Label],
    failure: &AnalysisFailure,
    execute: bool,
) -> Result<(), String> {
    // A failure that names no target (a top-level configuration's: a
    // missing `--platforms` target, genuine's InvalidConfigurationException,
    // exit 2) keeps native's report.
    if !genuine_failure(error) || !bazel_rs::failure_console::names_a_target(error) {
        return Err(error.to_owned());
    }
    bazel_rs::snapshot::hit::heal_after_failure(Some(error));
    before_early_report(error);
    let merged = execute && tail != EarlyTail::Cquery;
    if merged {
        bazel_rs::progress::analysis_failed();
    }
    // The target the abort message names and the BEP fails.
    let failed: Vec<String> = match &failure.root {
        Some(root) => bazel_rs::failure_console::label_texts(std::slice::from_ref(root)),
        None => bazel_rs::failure_console::label_texts(requested),
    };
    let incompatible = bazel_rs::failure_console::is_abort_message(error)
        && error.contains(" is incompatible and cannot be built, but was explicitly requested.");
    // Without Skymeld the incompatible target's own error is reported
    // (genuine `build --nobuild`), its target configured.
    let unwrapped = if incompatible && !merged {
        error
            .split_once("' failed; build aborted: ")
            .map_or(error, |(_, message)| message)
    } else {
        error
    };
    // (The events are split at their absolute locations, then each printed
    // located: --attempt_to_print_relative_paths.)
    let aborted = if incompatible && !merged {
        None
    } else {
        bazel_rs::failure_console::analysis_aborted(unwrapped, &failed)
    };
    if incompatible && merged {
        // The incompatible target is configured (as the others).
        let mut results: Vec<bazel_rs::label::Label> = failure.root.iter().cloned().collect();
        if results.is_empty() {
            results = requested.to_vec();
        }
        results.extend(failure.configured.iter().cloned());
        bazel_rs::build_results::print_failed(&results);
    }
    eprint_error_events(unwrapped);
    if merged && !incompatible {
        bazel_rs::build_results::print_failed(&failure.configured);
    }
    if let Some(aborted) = &aborted {
        eprintln!("ERROR: {aborted}");
    }
    let detail = bazel_rs::failure_console::analysis_failure_detail(unwrapped, aborted.as_deref());
    bazel_rs::bep::failed_before_execution(bazel_rs::bep::EarlyFailure {
        kind: bazel_rs::bep::EarlyKind::Analysis,
        pattern_description: None,
        failed: if incompatible && !merged {
            Vec::new()
        } else {
            failed
        },
        unconfigured: bazel_rs::failure_console::label_texts(&failure.unconfigured),
        execution: merged,
    });
    finish_early(tail, true, execute, Some(&detail))
}

/// A build without `--keep_going` whose actions' inputs are missing (B106;
/// genuine: the failing action's events when it would run,
/// `ActionExecutionFunction`): Skymeld's empty progress line, the events,
/// `Target L failed to build` for the requested targets with the
/// `--verbose_failures` hint (BuildResultPrinter: none past the
/// `--show_result` budget), BuildFailedException's `LOCATION DESCRIPTION
/// failed: N input file(s) do not exist`, the summary (the workspace status
/// action), `ERROR: Build did NOT complete successfully` and the command's
/// tail (`test`: the tests among the `failed` targets FAILED TO BUILD, the
/// others NO STATUS: genuine capture test_missing_src_two); exit 1.
fn fail_inputs(
    tail: EarlyTail,
    error: &str,
    requested: &[bazel_rs::label::Label],
    failed: &[bazel_rs::label::Label],
    tests: &[bazel_rs::label::Label],
    test_options: Option<&bazel_rs::test_command::TestOptions>,
) -> Result<(), String> {
    if !genuine_failure(error) {
        return Err(error.to_owned());
    }
    bazel_rs::snapshot::hit::heal_after_failure(Some(error));
    before_early_report(error);
    bazel_rs::progress::analysis_failed();
    eprint_error_events(error);
    bazel_rs::build_results::print_failed(requested);
    bazel_rs::bep::failed_before_execution(bazel_rs::bep::EarlyFailure {
        kind: bazel_rs::bep::EarlyKind::Inputs,
        pattern_description: None,
        failed: bazel_rs::failure_console::label_texts(requested),
        unconfigured: Vec::new(),
        execution: true,
    });
    // BuildFailedException's message: the last event, its location
    // followed by a space (ActionExecutionException.getMessage; part of the
    // message, so absolute under --attempt_to_print_relative_paths too:
    // genuine capture `build_rel_missing_src`).
    if let Some(last) = bazel_rs::failure_console::events(error).last() {
        let message = bazel_rs::failure_console::unlocated(last);
        match last
            .strip_suffix(message)
            .and_then(|head| head.strip_suffix(": "))
        {
            Some(location) if !location.is_empty() => eprintln!("ERROR: {location} {message}"),
            _ => eprintln!("ERROR: {message}"),
        }
    }
    bazel_rs::progress::failed_early_summary(true);
    build_did_not_complete();
    if tail == EarlyTail::Run {
        eprintln!("ERROR: Build failed. Not running target");
    }
    if let (EarlyTail::Test, Some(options)) = (tail, test_options) {
        use bazel_rs::test_command::{TestStatus, TestSummary, TestTimeout, summary_text};
        let summaries: Vec<TestSummary> = tests
            .iter()
            .map(|label| {
                let mut summary =
                    TestSummary::aggregate(&label_print(label), TestTimeout::Moderate, &[], false);
                summary.status = if failed.contains(label) {
                    TestStatus::FailedToBuild
                } else {
                    TestStatus::NoStatus
                };
                summary
            })
            .collect();
        if !summaries.is_empty() {
            use std::io::Write;
            let mut stdout = std::io::stdout().lock();
            let _ = stdout.write_all(summary_text(&summaries, 0, options).as_bytes());
            let _ = stdout.flush();
        }
    }
    write_lockfile();
    bazel_rs::digest_memo::finish();
    let code = failure_exit_code();
    let first = bazel_rs::failure_console::events(error)
        .first()
        .map(|event| bazel_rs::failure_console::unlocated(event).to_owned());
    let detail = first.as_deref().map(|message| {
        message
            .split_once(" failed: ")
            .map_or(message, |(_, cause)| cause)
    });
    let code = finish_reports(code, (tail == EarlyTail::Build).then_some(detail).flatten());
    exit(code)
}

/// The end of a command that failed before it executed (B106): the summary
/// (`analysis` with an execution phase ran the workspace status action),
/// `ERROR: Build did NOT complete successfully` (with the completion bar),
/// the command's tail, the build event files (BuildFinished's failure
/// detail `detail` for `build`; genuine's `test` and `run` report none),
/// exit 1 (or a remote or sandbox failure's code).
fn finish_early(tail: EarlyTail, analysis: bool, execute: bool, detail: Option<&str>) -> ! {
    bazel_rs::progress::failed_early_summary(analysis && execute && tail != EarlyTail::Cquery);
    build_did_not_complete();
    match tail {
        EarlyTail::Test if analysis && execute => {
            eprintln!("ERROR: No test targets were found, yet testing was requested");
        }
        EarlyTail::Test => eprintln!("ERROR: Couldn't start the build. Unable to run tests"),
        EarlyTail::Run => eprintln!("ERROR: Build failed. Not running target"),
        EarlyTail::Build | EarlyTail::Cquery => {}
    }
    write_lockfile();
    bazel_rs::digest_memo::finish();
    let code = failure_exit_code();
    let detail = detail.filter(|_| matches!(tail, EarlyTail::Build | EarlyTail::Cquery));
    let code = finish_reports(code, detail);
    exit(code)
}

/// A WARNING event (informational: dropped under `--quiet`, crate::ui).
fn warn(warning: &str) {
    bazel_rs::note!("WARNING: {}", located(warning));
}

/// FetchCommand's own options (FetchOptions, PackageOptions.fetch).
#[derive(Debug)]
struct FetchOptions {
    all: bool,
    configure: bool,
    repos: Vec<String>,
    force: bool,
    /// `--[no]fetch` (PackageOptions): fetch refuses `--nofetch`.
    fetch: bool,
}

impl Default for FetchOptions {
    fn default() -> Self {
        Self {
            all: false,
            configure: false,
            repos: Vec::new(),
            force: false,
            fetch: true,
        }
    }
}

impl FetchOptions {
    /// One fetch option: `Some(used_next)` when it is one.
    fn parse(&mut self, arg: &str, next: Option<&str>) -> Result<Option<bool>, String> {
        for (name, slot) in [
            ("all", &mut self.all),
            ("configure", &mut self.configure),
            ("force", &mut self.force),
            ("fetch", &mut self.fetch),
        ] {
            if let Some(value) = bazel_rs::configuration::boolean_option(arg, name) {
                *slot = value?;
                return Ok(Some(false));
            }
        }
        if arg == "--repo" {
            let value = next.ok_or("Expected value after --repo")?;
            self.repos.push(value.to_owned());
            return Ok(Some(true));
        }
        if let Some(value) = arg.strip_prefix("--repo=") {
            self.repos.push(value.to_owned());
            return Ok(Some(false));
        }
        Ok(None)
    }
}

/// What `fetch` fetches (FetchCommand.exec).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FetchMode {
    /// Target patterns: `build --nobuild` (TargetFetcher.fetchTargets).
    Targets,
    /// `--repo`, `--all`/no argument, `--configure`.
    Repositories,
}

/// This command is `fetch TARGET...` (a `build --nobuild` that reports
/// fetching only; a failure is `Fetching some target dependencies failed
/// with errors: ...`, exit 2).
static FETCH_TARGETS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// This command has no execution phase (`--nobuild`): a failed analysis
/// ends without Skymeld's workspace status action (B106, [`fail_analysis`]).
static NO_BUILD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// This command is `mod` (a module resolution failure exits 37,
/// crate::exit_code::module_failure).
static MOD_COMMAND: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// This command is `print_action` (an aquery of the targets, crate::print_action).
static PRINT_ACTION: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `--print_action_mnemonics` (PrintActionOptions).
static PRINT_ACTION_MNEMONICS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// One option unit of a pipeline command: `fetch`'s own options first,
/// then the native options (of `test` for `fetch`, which inherits them).
fn parse_command_option(
    native: &mut NativeOptions,
    fetch: &mut FetchOptions,
    command: &str,
    unit: &bazelrc::Unit,
) -> Result<(), String> {
    if bazel_rs::flag_alias::definition_value(unit).is_some() {
        // Checked by the first pass (first_pass_flag_alias_options); an
        // analyzing command registers/replays it in parse order after
        // MODULE resolution.
        return Ok(());
    }
    if PRINT_ACTION.load(std::sync::atomic::Ordering::Relaxed) {
        let arg = unit.option.text.as_str();
        let next = unit.value.as_ref().map(|value| value.text.as_str());
        let mut mnemonics = PRINT_ACTION_MNEMONICS.lock().map_err(|e| e.to_string())?;
        if bazel_rs::print_action::parse_option(arg, next, &mut mnemonics).is_some() {
            return Ok(());
        }
        // PrintActionCommand's options are BuildCommand's (not aquery's).
        return native.parse("build", unit);
    }
    if command == "fetch" {
        let arg = unit.option.text.as_str();
        let next = unit.value.as_ref().map(|value| value.text.as_str());
        if let Some(used) = fetch.parse(arg, next)? {
            if let (Some(value), false) = (next, used) {
                return Err(format!(
                    "internal error: {arg} took the separate value {value:?} but its native parser did not consume it"
                ));
            }
            return Ok(());
        }
        return native.parse("test", unit);
    }
    native.parse(command, unit)
}

fn alias_candidate_error(error: &str, unit: Option<&bazelrc::Unit>) -> Result<bool, String> {
    // Only unrecognized/unmodelled *names* can be supplied by an alias.
    // Never defer an implemented option's rejected value/profile: execution
    // options may be absent from snapshot keys and a hit must not hide errors.
    if error.contains(" :: Unrecognized option: ") {
        return Ok(true);
    }
    if error.starts_with("unsupported option \"")
        && error.contains("options are never silently ignored")
        && let Some(unit) = unit
    {
        return bazel_rs::flag_alias::defer_unmodelled_option(&unit.option.text);
    }
    Ok(false)
}

/// Explicit --flag_alias already affects the first parsing round. In
/// particular, --flag_alias=compilation_mode=//:text --compilation_mode=arbitrary
/// must not feed "arbitrary" to the native compilation-mode converter.
/// The `--client_env` values of `options` (crate::client_env): the rc
/// files' under the process environment, the command line's over it
/// (converted and validated by NativeOptions::parse).
fn client_env_overrides(options: &bazelrc::Expanded) -> bazel_rs::client_env::Overrides {
    let mut overrides = bazel_rs::client_env::Overrides::default();
    for (unit, command_line) in options.priority.iter().zip(&options.priority_command_line) {
        let next = unit.value.as_ref().map(|value| value.text.as_str());
        let Some(Ok((_, value, _))) =
            bazel_rs::rc_options::value_option(&unit.option.text, next, "client_env")
        else {
            continue;
        };
        let Ok(entry) = bazel_rs::client_env::Overrides::parse(value) else {
            continue;
        };
        if *command_line {
            overrides.command_line.push(entry);
        } else {
            overrides.rc.push(entry);
        }
    }
    overrides
}

fn first_pass_flag_alias_options(options: &bazelrc::Expanded, command: &str) -> bazelrc::Expanded {
    use bazel_rs::flag_alias;
    // Every command with CoreOptions parses `--flag_alias` and rewrites the
    // aliases it defines (OptionsParser.withAliasFlag,
    // BlazeCommandDispatcher.createOptionsParser): `info` reading a project's
    // `build --flag_alias=...` rc lines (rules_zig, OSS corpus B58); a
    // command that does not analyze skips the Starlark flags they become.
    let mut result = options.clone();
    let mut aliases = flag_alias::Aliases::new();
    let mut mapped = Vec::new();
    for (step, _) in &mut result.steps {
        if let bazelrc::Step::Unit(unit) = step {
            let original = unit.clone();
            let rewrite = (|| -> Result<(), String> {
                if let Some(value) = flag_alias::definition_value(unit) {
                    let (name, label) = flag_alias::definition(
                        value,
                        &bazel_rs::configuration::parse_canonical_option_label,
                    )
                    .map_err(|error| {
                        format!("While parsing option --flag_alias={value}: {error}")
                    })?;
                    aliases.insert(name, label);
                } else if let Some(text) = flag_alias::rewrite(&unit.option.text, &aliases) {
                    check_alias_option_surface(command, unit)?;
                    unit.option.text = text;
                }
                Ok(())
            })();
            if let Err(error) = rewrite {
                // Do not report this error ahead of an earlier native parse
                // failure. Keep it in the same step stream as every option.
                *step = bazelrc::Step::Fail(error);
                break;
            }
            mapped.push((original, unit.clone()));
        }
    }
    for unit in &mut result.priority {
        if let Some(index) = mapped.iter().position(|(original, _)| original == unit) {
            *unit = mapped.remove(index).1;
        }
    }
    result
}

fn check_alias_option_surface(command: &str, unit: &bazelrc::Unit) -> Result<(), String> {
    use bazel_rs::configuration::{CommandLineOptions, Parsed};
    let next = unit.value.as_ref().map(|v| v.text.as_str());
    let original = CommandLineOptions::default().parse(&unit.option.text, next);
    if matches!(original, Ok(Parsed::NotModelled))
        && bazel_rs::configuration::boolean_option(
            &unit.option.text,
            "skip_incompatible_explicit_targets",
        )
        .is_none()
        && parse_command_option(
            &mut NativeOptions::new(command),
            &mut FetchOptions::default(),
            command,
            unit,
        )
        .is_ok()
    {
        return Err(format!(
            "flag alias {} shadows a non-configuration option; aliasing bootstrap/execution options is not implemented in the native profile",
            unit.option.text
        ));
    }
    if unit.value.is_some() {
        return Err(format!(
            "flag alias {} requires --name=value syntax; split native-option values cannot be used as Starlark flag values",
            unit.option.text
        ));
    }
    Ok(())
}

/// The second option parsing round, inside the snapshot recording window.
/// MODULE aliases precede rc/CLI definitions. Use parse order for substitutions
/// (config expansions are parsed last), but priority order for option values.
fn resolve_flag_alias_options(
    options: &bazelrc::Expanded,
    repositories: &bazel_rs::repository::RepositorySet,
    command: &str,
    labels: &bazel_rs::configuration::LabelParser<'_>,
) -> Result<
    (
        bazel_rs::configuration::CommandLineOptions,
        bazel_rs::flag_alias::Aliases,
        bool,
    ),
    String,
> {
    use bazel_rs::{configuration::CommandLineOptions, flag_alias};
    // toBuilder() retains the first pass's explicit alias mappings. A
    // previously unknown name may therefore be used before its definition
    // in the second pass. MODULE definitions are injected *after* that seed.
    let mut aliases = flag_alias::Aliases::new();
    for (step, _) in &options.steps {
        if let bazelrc::Step::Unit(unit) = step
            && let Some(input) = flag_alias::definition_value(unit)
        {
            let (name, label) = flag_alias::definition(input, labels)
                .map_err(|e| format!("While parsing option --flag_alias={input}: {e}"))?;
            aliases.insert(name, label);
        }
    }
    aliases.extend(flag_alias::module_aliases(repositories)?);
    let mut rewritten = Vec::new();
    for (step, _) in &options.steps {
        let bazelrc::Step::Unit(unit) = step else {
            if let bazelrc::Step::Fail(error) = step {
                return Err(bazel_rs::exit_code::command_line(error.clone()));
            }
            continue;
        };
        if let Some(input) = flag_alias::definition_value(unit) {
            let (name, label) = flag_alias::definition(input, labels)
                .map_err(|e| format!("While parsing option --flag_alias={input}: {e}"))?;
            aliases.insert(name, label);
            continue;
        }
        let mut mapped = unit.clone();
        if let Some(text) = flag_alias::rewrite(&unit.option.text, &aliases) {
            // Other command consumers have already bootstrapped (registry,
            // remote policy, execution options). Never accept an alias while
            // silently retaining a native side effect from the first pass.
            check_alias_option_surface(command, unit)?;
            mapped.option.text = text;
        }
        // The second parsing round's option errors (exit 2).
        parse_command_option(
            &mut NativeOptions::new(command),
            &mut FetchOptions::default(),
            command,
            &mapped,
        )
        .map_err(bazel_rs::exit_code::command_line)?;
        rewritten.push((unit.clone(), mapped));
    }
    let mut result = CommandLineOptions::default();
    let mut skip_incompatible_explicit_targets = false;
    for unit in &options.priority {
        if flag_alias::definition_value(unit).is_some() {
            continue;
        }
        let index = rewritten
            .iter()
            .position(|(original, _)| original == unit)
            .ok_or_else(|| {
                format!(
                    "internal error: missing alias parse step for {}",
                    unit.option.text
                )
            })?;
        let (_, mapped) = rewritten.remove(index);
        if let Some(value) = bazel_rs::configuration::boolean_option(
            &mapped.option.text,
            "skip_incompatible_explicit_targets",
        ) {
            skip_incompatible_explicit_targets =
                value.map_err(bazel_rs::exit_code::command_line)?;
        }
        result
            .parse(
                &mapped.option.text,
                mapped.value.as_ref().map(|v| v.text.as_str()),
            )
            .map_err(bazel_rs::exit_code::command_line)?;
    }
    Ok((result, aliases, skip_incompatible_explicit_targets))
}

/// An `ERROR: message` failure with Bazel's exit code (the digest memo
/// saved first, like every exit).
fn fail_with(code: i32, message: &str) -> ! {
    eprintln!("ERROR: {message}");
    bazel_rs::digest_memo::finish();
    exit(code);
}

/// `fetch --repo=...`, `fetch --all` and `fetch --configure`
/// (FetchCommand.fetchRepos/fetchAll, docs/COMMANDS.md): the repositories
/// materialized exactly as a build demands them (warm publications reused
/// unless `--force`). Failures exit 8 like Bazel (an interrupted-class
/// detailed exit code).
fn fetch_repositories(
    repositories: &bazel_rs::repository::RepositorySet,
    fetch: &FetchOptions,
    lockfile_gate: &LockfileGate,
) -> Result<(), String> {
    if !fetch.repos.is_empty() {
        // RepositoryFetcher.collectRepositoryNames: every name first.
        let mut names = Vec::new();
        for repo in &fetch.repos {
            match repositories.fetch_repository_name(repo) {
                Ok(name) => names.push(name),
                Err(detail) => fail_with(8, &format!("Invalid repo name: {detail}")),
            }
        }
        let mut failures = Vec::new();
        for name in names {
            let canonical = match name {
                Ok(canonical) => canonical,
                Err(failure) => {
                    failures.push(failure);
                    continue;
                }
            };
            match repositories.repository_defined(&canonical) {
                Ok(true) if canonical.is_empty() => {}
                Ok(true) => {
                    if let Err(error) = repositories.root(&canonical) {
                        fail_with(8, &error);
                    }
                }
                Ok(false) => failures.push(format!("Repository '@@{canonical}' is not defined")),
                Err(error) => fail_with(8, &error),
            }
        }
        if !failures.is_empty() {
            fail_with(
                8,
                &format!(
                    "Fetching some repos failed with errors: {}",
                    failures.join("; ")
                ),
            );
        }
        lockfile_gate.open();
        write_lockfile();
        bazel_rs::note!("INFO: All requested repos fetched successfully.");
        return Ok(());
    }
    let names = match repositories.all_repository_names(fetch.configure) {
        Ok(names) => names,
        Err(error) => fail_with(8, &error),
    };
    for name in &names {
        if let Err(error) = repositories.root(name) {
            fail_with(8, &error);
        }
    }
    lockfile_gate.open();
    write_lockfile();
    bazel_rs::note!("INFO: All external dependencies fetched successfully.");
    Ok(())
}

/// The output base lock of this process (bazel_rs::output_base), held
/// until the process exits or execs (`run`'s program, a re-execution: the
/// descriptor closes on exec and the lock goes with it, as Bazel's client
/// releases it before running the program).
static OUTPUT_BASE_LOCK: std::sync::OnceLock<bazel_rs::output_base::Lock> =
    std::sync::OnceLock::new();

/// `--[no]block_for_lock` of this command (bazelrc::StartupState).
static BLOCK_FOR_LOCK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Hold the output base lock of `root`'s state directory in `cache`
/// exclusively for the rest of the process, as Bazel's client holds its
/// output base lock for a command (blaze.cc:95-102, AcquireLock in
/// blaze_util_posix.cc): two commands of one workspace never run at once
/// (Bazel's server runs one command at a time; an editor's queries queue
/// instead of loading the workspace side by side). A waiting command says
/// who holds it (`Another command holds the output base lock: …`, then
/// `Waiting for it to complete...`); with `--noblock_for_lock` it exits 9.
/// Best effort otherwise: a state directory that cannot hold a lock file
/// (a read-only cache) runs unlocked, and so does a command on a cache
/// that does not exist yet — it must create nothing when it fails before
/// writing (a `clean` meanwhile finds nothing to delete).
fn hold_output_base_lock(cache: &Path, root: &Path, command: &str) {
    let state = bazel_rs::worktree::output_base_for(cache, root);
    if !cache.is_dir() && !state.is_dir() {
        return;
    }
    match bazel_rs::output_base::acquire(
        &state,
        bazel_rs::output_base::LockMode::Exclusive,
        command,
        BLOCK_FOR_LOCK.load(std::sync::atomic::Ordering::Relaxed),
        &mut |line| bazel_rs::ui::note(line),
    ) {
        Ok(lock) => {
            let _ = OUTPUT_BASE_LOCK.set(lock);
            bazel_rs::output_base::note_exclusive();
        }
        Err(bazel_rs::output_base::LockError::Held) => fail_with(
            9,
            "Exiting because the output base lock is held and --noblock_for_lock was given.",
        ),
        Err(bazel_rs::output_base::LockError::Io(_)) => {}
    }
}

/// The cache of a command that does not run the pipeline (`info`,
/// `clean`): `--cache-dir`, else the workspace's default (crate::worktree).
fn command_cache(line: &bazelrc::CommandLine, cwd: &Path, root: &Path) -> PathBuf {
    let cache = line
        .cache_dir
        .clone()
        .map(PathBuf::from)
        .unwrap_or_else(|| bazel_rs::worktree::detect(root).default_cache());
    if cache.is_absolute() {
        cache
    } else {
        cwd.join(cache)
    }
}

/// `bazel-rs clean [--expunge] [--async]` (CleanCommand, docs/COMMANDS.md):
/// the workspace's output tree and per-workspace state, or with
/// `--expunge` its whole state directory (the native output base); the
/// shared store is never touched. Inherits the build options.
fn clean_command(
    line: &bazelrc::CommandLine,
    options: &bazelrc::Expanded,
    cwd: &Path,
    root: PathBuf,
) -> Result<(), String> {
    fn parse(
        native: &mut NativeOptions,
        clean: &mut bazel_rs::output_base::CleanOptions,
        unit: &bazelrc::Unit,
    ) -> Result<(), String> {
        let arg = unit.option.text.as_str();
        for (name, slot) in [
            ("expunge", &mut clean.expunge),
            ("async", &mut clean.asynchronous),
        ] {
            if let Some(value) = bazel_rs::configuration::boolean_option(arg, name) {
                *slot = value?;
                return Ok(());
            }
        }
        // --expunge_async expands to --expunge --async.
        if arg == "--expunge_async" {
            clean.expunge = true;
            clean.asynchronous = true;
            return Ok(());
        }
        if bazel_rs::flag_alias::definition_value(unit).is_some() {
            return Ok(());
        }
        native.parse("build", unit)
    }
    // The inherited build options' flag aliases (first pass; B58).
    let aliased = first_pass_flag_alias_options(options, "clean");
    for (step, position) in &aliased.steps {
        let result = match step {
            bazelrc::Step::Fail(error) => Err(error.clone()),
            bazelrc::Step::Unit(unit) => parse(
                &mut NativeOptions::new("build"),
                &mut Default::default(),
                unit,
            ),
        };
        if let Err(error) = result {
            return Err(early_exit(options, &error, *position));
        }
    }
    let mut native = NativeOptions::with_startup("build", line);
    let mut clean = bazel_rs::output_base::CleanOptions::default();
    for unit in &aliased.priority {
        parse(&mut native, &mut clean, unit)?;
    }
    announce(options);
    // CleanCommand.exec: residue (Starlark options aside) is an error,
    // ARGUMENTS_NOT_RECOGNIZED (exit 2).
    if !options.residue.is_empty() {
        let residue: Vec<&str> = options
            .residue
            .iter()
            .map(|arg| arg.text.as_str())
            .collect();
        fail_with(2, &format!("Unrecognized arguments: {}", residue.join(" ")));
    }
    // canUseAsync.
    bazel_rs::note!(
        "INFO: {}",
        if clean.asynchronous {
            "Starting clean."
        } else {
            "Starting clean (this may take a while). Use --async if the clean takes more than several minutes."
        }
    );
    // Like every Bazel command, clean has an output base (it creates the
    // state directory if needed, to hold its lock).
    let cache = command_cache(line, cwd, &root);
    let state = bazel_rs::worktree::output_base_for(&cache, &root);
    let lock = match bazel_rs::output_base::acquire(
        &state,
        bazel_rs::output_base::LockMode::Exclusive,
        "clean",
        BLOCK_FOR_LOCK.load(std::sync::atomic::Ordering::Relaxed),
        &mut |line| bazel_rs::ui::note(line),
    ) {
        Ok(lock) => lock,
        Err(bazel_rs::output_base::LockError::Io(error)) => fail_with(36, &error),
        Err(bazel_rs::output_base::LockError::Held) => fail_with(
            9,
            "Exiting because the output base lock is held and --noblock_for_lock was given.",
        ),
    };
    let result =
        bazel_rs::output_base::clean(&state, clean, &mut |line| bazel_rs::note!("INFO: {line}"));
    drop(lock);
    if let Err(error) = result {
        fail_with(error.exit_code, &error.message);
    }
    // The convenience symlinks of the prefix (CleanCommand.actuallyClean:
    // removeOutputDirectoryLinks, after the output tree).
    bazel_rs::convenience_symlinks::remove(&root, native.execution.symlink_prefix());
    Ok(())
}

/// `bazel-rs shutdown [--iff_heap_size_greater_than=N]` (ShutdownCommand):
/// bazel-rs has no server, so there is nothing to stop — exit 0 and print
/// nothing, like genuine Bazel when no server runs. The options are
/// validated like Bazel (mustRunInWorkspace = false, allowResidue = false).
fn shutdown_command(line: &bazelrc::CommandLine, path_to_binary: &str) -> Result<(), String> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let root = workspace::workspace_root(&cwd).unwrap_or_default();
    let options = evaluate_rc(line, "shutdown", &cwd, &root, path_to_binary)?;
    for (step, position) in &options.steps {
        let unit = match step {
            bazelrc::Step::Fail(error) => return Err(early_exit(&options, error, *position)),
            bazelrc::Step::Unit(unit) => unit,
        };
        let arg = unit.option.text.as_str();
        let value = if arg == "--iff_heap_size_greater_than" {
            unit.value.as_ref().map(|value| value.text.as_str())
        } else {
            arg.strip_prefix("--iff_heap_size_greater_than=")
        };
        if let Some(value) = value {
            if value.trim().parse::<i32>().is_err() {
                fail_with(
                    2,
                    &format!(
                        "While parsing option --iff_heap_size_greater_than={value}: '{value}' is not an int"
                    ),
                );
            }
            continue;
        }
        // rc `common` lines apply to every command; shutdown has no other
        // option that changes anything. The UI options (`--curses`,
        // `--color`, ...) are common options of every command: validated,
        // without effect (shutdown shows no progress display).
        if unit.option.from_rc() {
            continue;
        }
        let next = unit.value.as_ref().map(|value| value.text.as_str());
        match bazel_rs::progress::UiOptions::default().parse(arg, next) {
            Some(Ok(_)) => continue,
            Some(Err(error)) => fail_with(2, &error),
            None => {}
        }
        fail_with(2, &format!("{arg} :: Unrecognized option: {arg}"));
    }
    announce(&options);
    if !options.residue.is_empty() {
        let residue: Vec<&str> = options
            .residue
            .iter()
            .map(|arg| arg.text.as_str())
            .collect();
        fail_with(2, &format!("Unrecognized arguments: {}", residue.join(" ")));
    }
    Ok(())
}

// Like the worker shutdown, root-warming shutdown must also run on explicit
// CLI exit paths, where Rust does not drop local guards. The small invocation
// owner is separate from the intentionally leaked analysis graph.
static ROOT_WARMING: std::sync::Mutex<Option<bazel_rs::repository::RootWarmingScope>> =
    std::sync::Mutex::new(None);

struct RootWarmingGuard;

impl RootWarmingGuard {
    fn new(repositories: &bazel_rs::repository::RepositorySet) -> Self {
        *ROOT_WARMING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(repositories.root_warming_scope());
        Self
    }
}

impl Drop for RootWarmingGuard {
    fn drop(&mut self) {
        finish_root_warming();
    }
}

fn finish_root_warming() {
    let scope = ROOT_WARMING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    drop(scope);
}

/// The command's extension speculations
/// ([`bazel_rs::repository::RepositorySet::start_extension_speculation`]):
/// stopped when `run` returns or the command exits from inside it
/// ([`exit`]), as the root warming.
static EXTENSION_SPECULATION: std::sync::Mutex<
    Option<bazel_rs::repository::ExtensionSpeculationGuard>,
> = std::sync::Mutex::new(None);

struct ExtensionSpeculationScope;

impl ExtensionSpeculationScope {
    fn new(repositories: &bazel_rs::repository::RepositorySet, width: usize) -> Self {
        *EXTENSION_SPECULATION
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(repositories.start_extension_speculation(width));
        Self
    }
}

impl Drop for ExtensionSpeculationScope {
    fn drop(&mut self) {
        finish_extension_speculation();
    }
}

fn finish_extension_speculation() {
    let guard = EXTENSION_SPECULATION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    drop(guard);
}

fn main() {
    // The process-wrapper (crate::process_wrapper): the executor starts this
    // binary with the hidden `__process-wrapper` subcommand where Bazel
    // starts its process-wrapper tool, to supervise one spawn. Dispatched
    // before anything else, on the raw arguments (a repository command's
    // argv need not be UTF-8): it is not a bazel command, shares none of the
    // client state and prints nothing (its stderr is the spawn's).
    let mut raw = std::env::args_os().skip(1);
    if raw
        .next()
        .is_some_and(|arg| arg == bazel_rs::process_wrapper::ARG)
    {
        std::process::exit(bazel_rs::process_wrapper::main(&raw.collect::<Vec<_>>()));
    }
    // The sandbox worker (crate::sandbox): the executor starts this binary
    // with the hidden `__sandbox-worker` subcommand where Bazel starts its
    // linux-sandbox tool. Dispatched before anything else, while the process
    // is single-threaded (unshare(CLONE_NEWUSER) requires it): the worker is
    // not a bazel command and shares none of the client state (no
    // diagnostics either: its stderr is the action's).
    let mut raw = std::env::args_os().skip(1);
    if raw
        .next()
        .is_some_and(|arg| arg == bazel_rs::sandbox::WORKER_ARG)
    {
        let args: Vec<String> = raw.map(|arg| arg.to_string_lossy().into_owned()).collect();
        std::process::exit(bazel_rs::sandbox::worker_main(&args));
    }
    // The darwin-sandbox's argv[0] helper (crate::sandbox::exec_arg0_main):
    // the sandbox worker runs it under sandbox-exec when a spawn's argv[0]
    // differs from its program.
    let mut raw = std::env::args_os().skip(1);
    if raw
        .next()
        .is_some_and(|arg| arg == bazel_rs::sandbox::EXEC_ARG0_ARG)
    {
        std::process::exit(bazel_rs::sandbox::exec_arg0_main(&raw.collect::<Vec<_>>()));
    }
    // The native coverage output generator (crate::coverage): a coverage
    // test action's LCOV_MERGER launcher starts this binary with it.
    let mut raw = std::env::args_os().skip(1);
    if raw
        .next()
        .is_some_and(|arg| arg == bazel_rs::coverage::OUTPUT_GENERATOR_ARG)
    {
        let args: Vec<String> = raw.map(|arg| arg.to_string_lossy().into_owned()).collect();
        std::process::exit(bazel_rs::coverage::output_generator_main(&args));
    }
    // The signals this process inherited ignored are held (blocked, a
    // handler that does nothing) while it is still single-threaded: its
    // starts keep posix_spawn instead of forking for a reset hook
    // (crate::signals).
    bazel_rs::signals::hold_ignored();
    // Bazel's client raises the soft RLIMIT_NOFILE/RLIMIT_NPROC limits to
    // the hard ones first thing (UnlimitResources, blaze.cc:1650); every
    // spawn inherits them (crate::resource_limits).
    bazel_rs::resource_limits::unlimit_resources();
    // A panic from here on is an internal error: exit code 37 at once,
    // whichever thread panicked (crate::internal_error).
    bazel_rs::internal_error::install();
    // Incremental analysis's fallback executes this binary again
    // (crate::snapshot::incremental): its marker, read before any thread.
    bazel_rs::snapshot::incremental::take_reexec_marker();
    bazel_rs::snapshot::incremental::silence_until_check_point();
    bazel_rs::progress::process_start();
    // Ctrl-C exits 8 like Bazel's interrupted command (crate::signals).
    bazel_rs::signals::exit_on_interrupt();
    // This process is the CLI binary: spawns run under its re-executed
    // process-wrapper.
    bazel_rs::process_wrapper::enable();
    // A panic unwinding out of `run` ends the progress display (its message
    // is in the display's pipe by then).
    let _progress = ProgressGuard;
    let result = run();
    bazel_rs::snapshot::incremental::restore_after_check_point();
    // Persistent workers live for this command only (no server).
    bazel_rs::worker::shutdown();
    // BAZEL_RS_SNAPSHOT=verify: a hit whose shadow full analysis ended
    // before planning completed is a mismatch (reported and logged; the
    // full analysis's result stands, or exit 70 under
    // BAZEL_RS_SNAPSHOT_VERIFY_STRICT=1).
    bazel_rs::snapshot::verify::exit_if_abandoned(result.as_ref().err().map(String::as_str));
    // Save the digest memo's new records (if any), also after a failure.
    bazel_rs::digest_memo::finish();
    // N62 breakdown aid (BAZEL_RS_TIMING_MODULES=1): report before any
    // exit path, idempotent, silent unless enabled.
    bazel_rs::loading::module_timings::report();
    if let Err(error) = result {
        // A snapshot hit whose build part succeeded, failing afterwards
        // (`test` staging a runfile, `run`'s preparation): a damaged tree
        // the hit trusted heals (crate::snapshot::hit).
        bazel_rs::snapshot::hit::heal_after_failure(Some(&error));
        let error = located(&error);
        // A module resolution that could not read a registry fails the main
        // repository mapping before anything else (BlazeCommandDispatcher,
        // RepositoryMappingResolutionException): ERROR_ACCESSING_REGISTRY,
        // exit 32, also for `fetch`.
        if let Some(message) = bazel_rs::exit_code::main_repository_mapping_failure(&error) {
            eprintln!("ERROR: {message}");
            let code = finish_reports(
                bazel_rs::exit_code::REMOTE_ENVIRONMENTAL_ERROR,
                Some(&message),
            );
            exit(code);
        }
        // A module resolution failure (crate::exit_code::module_failure):
        // Bazel reports it as the main repository mapping's failure, exit 48
        // (37 for a non-registry override's fetch, and in `mod`), `fetch`
        // included.
        if let Some(code) = bazel_rs::exit_code::module_failure(
            &error,
            MOD_COMMAND.load(std::sync::atomic::Ordering::Relaxed),
        ) {
            eprintln!("ERROR: {error}");
            let code = finish_reports(code, Some(&error));
            exit(code);
        }
        // FetchCommand.fetchTarget: QUERY_EVALUATION_ERROR, exit 2.
        if FETCH_TARGETS.load(std::sync::atomic::Ordering::Relaxed) {
            eprintln!("ERROR: Fetching some target dependencies failed with errors: {error}");
            exit(2);
        }
        if bazel_rs::action_console::is_reported(&error) {
            // An action failure printed when it happened
            // (crate::action_console).
            build_did_not_complete();
        } else {
            eprintln!("bazel-rs: {error}");
        }
        // A sandbox setup failure is an environmental failure of the
        // strategy (Bazel's EnvironmentalExecException class): exit code 36.
        // The typed flag, never the error text: an action's own output could
        // contain the phrase.
        let code = failure_exit_code();
        let code = finish_reports(code, Some(&error));
        exit(code);
    }
    bazel_rs::progress::finish(0);
    let code = finish_reports(0, None);
    finish_cache();
    if code != 0 {
        std::process::exit(code);
    }
}

/// The exit code of a failed build: 34 after a remote failure of a spawn
/// (ExitCode.REMOTE_ERROR, crate::remote_cache::remote_failure_occurred),
/// 36 after an environmental failure of a local strategy (a sandbox setup
/// failure, Bazel's EnvironmentalExecException class), else 1. Typed
/// flags, never the error text: an action's own output could contain the
/// phrases.
/// After a remote-only input was lost (Build without the Bytes), the whole
/// command runs once more in a fresh process, like Bazel's
/// `--experimental_remote_cache_eviction_retries` (BlazeCommandDispatcher:
/// `Found transient remote cache error, retrying the build...`); the lost
/// input's producer was invalidated and reruns. Returns when no retry is
/// due.
fn retry_after_lost_inputs() {
    let Some(attempt) = bazel_rs::remote_outputs::next_attempt() else {
        return;
    };
    finish_root_warming();
    bazel_rs::worker::shutdown();
    bazel_rs::progress::finish(1);
    bazel_rs::digest_memo::finish();
    eprintln!("Found transient remote cache error, retrying the build...");
    let mut args = std::env::args_os();
    let program = args.next().unwrap_or_default();
    use std::os::unix::process::CommandExt as _;
    let mut process = std::process::Command::new(bazel_rs::platform::self_exe());
    process
        .arg0(program)
        .args(args)
        .env(bazel_rs::remote_outputs::ATTEMPT, attempt.to_string())
        .env(
            bazel_rs::remote_outputs::MISSING,
            bazel_rs::remote_outputs::missing_for_retry(),
        );
    let error = bazel_rs::spawn_lock::exec(&mut process);
    eprintln!("bazel-rs: cannot retry the command: {error}");
}

/// 34 after a remote failure of a spawn, else `code`.
fn remote_or(code: i32) -> i32 {
    retry_after_lost_inputs();
    if bazel_rs::remote_cache::remote_failure_occurred() {
        34
    } else {
        code
    }
}

fn failure_exit_code() -> i32 {
    retry_after_lost_inputs();
    // A failure of another class recorded its code (crate::exit_code: a
    // command-line error).
    if let Some(code) = bazel_rs::exit_code::recorded() {
        code
    } else if bazel_rs::remote_cache::remote_failure_occurred() {
        34
    } else if bazel_rs::sandbox::setup_failure_occurred() {
        36
    } else {
        1
    }
}

/// Exit with `code`, ending the progress display first (its summary, and
/// whatever is still in its pipe).
fn exit(code: i32) -> ! {
    finish_extension_speculation();
    finish_root_warming();
    bazel_rs::worker::shutdown();
    bazel_rs::progress::finish(code);
    let code = finish_reports(code, None);
    finish_cache();
    std::process::exit(code)
}

/// Write the build event files, the profile and the execution log (each a
/// no-op unless requested) as the command ends with `code`, and end the
/// Build Event Service upload; the command's exit code (a failed upload's
/// replaces `code`, crate::bep::finish).
fn finish_reports(code: i32, failure: Option<&str>) -> i32 {
    // Measurement aid (BAZEL_RS_REMOTE_STATS=1): what the gRPC cache
    // downloaded (docs/REMOTE_CACHE.md, Build without the Bytes).
    if std::env::var_os("BAZEL_RS_REMOTE_STATS").is_some_and(|value| value == "1") {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let (blobs, bytes) = bazel_rs::remote_grpc::read_totals();
            bazel_rs::note!("bazel-rs: remote downloads: {blobs} blobs, {bytes} bytes");
        });
    }
    bazel_rs::exec_log::finish();
    bazel_rs::profile::finish();
    bazel_rs::bep::finish(code, failure).unwrap_or(code)
}

/// What the build event files' command line events read.
struct ReportContext<'a> {
    command: &'a str,
    line: &'a bazelrc::CommandLine,
    options: &'a bazelrc::Expanded,
    cwd: &'a Path,
    root: &'a Path,
    cache: &'a Path,
}

/// Start the requested build event files, profile and execution log
/// (crate::bep, crate::profile, crate::exec_log); an invalid combination
/// fails the command like Bazel's option checks (exit 2).
fn install_reports(
    context: ReportContext<'_>,
    bep: &bazel_rs::bep::Options,
    profile: &bazel_rs::profile::Options,
    exec_log: &bazel_rs::exec_log::Options,
) {
    if let Err(error) = exec_log.validate().and_then(|()| bep.validate()) {
        fail_with(2, &error);
    }
    let output_base = bazel_rs::worktree::state_directory(context.cache);
    let profile_file = profile.file(context.cwd, &output_base);
    if let Some(path) = &profile_file {
        bazel_rs::profile::install(path.clone(), output_base.clone(), profile);
    }
    bazel_rs::exec_log::install(exec_log, context.cwd);
    if !bep.enabled() {
        return;
    }
    bazel_rs::profile::enable_recording();
    let options = context
        .options
        .priority
        .iter()
        .map(|unit| {
            let combined = match &unit.value {
                Some(value) => format!("{}={}", unit.option.text, value.text),
                None => unit.option.text.clone(),
            };
            let (name, value) = bazel_rs::bep::split_option(&combined);
            bazel_rs::bep::OptionEntry {
                combined,
                name,
                value,
                source: match &unit.option.origin {
                    bazelrc::Origin::CommandLine => "command line options".to_owned(),
                    bazelrc::Origin::Rc { file, .. } => file.clone(),
                },
                explicit: !unit.option.from_rc(),
            }
        })
        .collect();
    let residue: Vec<String> = context
        .options
        .residue
        .iter()
        .map(|arg| arg.text.clone())
        .collect();
    let patterns = if context.command == "run" {
        residue.iter().take(1).cloned().collect()
    } else {
        residue.clone()
    };
    let header = bazel_rs::bep::Header {
        command: context.command.to_owned(),
        working_directory: context.cwd.to_path_buf(),
        workspace_directory: context.root.to_path_buf(),
        startup: context.line.startup_args.clone(),
        arguments: context.line.command_args.clone(),
        options,
        residue,
        patterns,
        execution_root: bazel_rs::output_tree::execution_root(context.cache),
        profile: profile_file,
    };
    if let Err((code, error)) = bazel_rs::bep::install(bep, header) {
        fail_with(code, &error);
    }
}

/// The end of the command for the cache: record the last uses of its
/// entries and, when it is due and no other process uses the cache, collect
/// its garbage (docs/CACHE_GC.md).
fn finish_cache() {
    bazel_rs::cache_gc::finish(true);
}

/// Ends the progress display when a panic unwinds out of `main`.
struct ProgressGuard;

impl Drop for ProgressGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            bazel_rs::progress::abandon();
        }
    }
}

/// The build summary's execution-mode note: which strategy executed the
/// actions (N59). "sandboxed" when every executed spawn ran under the sandbox
/// strategy, "not sandboxed" when none did (a --spawn_strategy=standalone
/// request or a kernel without Landlock support), and both counts when only
/// some did (spawns whose `local`/`no-sandbox` requirements make the
/// sandboxed strategy skip them, like Bazel's `N local, M
/// processwrapper-sandbox` process counts).
/// With a remote executor it starts with the number of remotely executed
/// spawns (docs/REMOTE_EXECUTION.md).
/// The native `bazel-rs: N actions executed, …` line of a build's actions
/// (no genuine counterpart: Bazel's `INFO: N processes: …` reports the
/// spawns, test spawns and remote cache hits included). Printed only with
/// the native result lines (`BAZEL_RS_RESULT_LINES=1`, scripts and the
/// test suite).
fn action_summary(summary: &bazel_rs::engine::BuildSummary, remote_enabled: bool) {
    if !bazel_rs::build_results::native_lines() {
        return;
    }
    if remote_enabled {
        bazel_rs::note!(
            "bazel-rs: {} actions executed, {} cache hits, {} remote cache hits (experimental local execution; {})",
            summary.executed,
            summary.cache_hits,
            summary.remote_hits,
            execution_note()
        );
    } else {
        bazel_rs::note!(
            "bazel-rs: {} actions executed, {} cache hits (experimental local execution; {})",
            summary.executed,
            summary.cache_hits,
            execution_note()
        );
    }
}

fn execution_note() -> String {
    let local = match bazel_rs::sandbox::executed_counts() {
        (sandboxed, 0) if sandboxed > 0 => "sandboxed".to_owned(),
        (sandboxed, standalone) if sandboxed > 0 => {
            format!("{sandboxed} sandboxed, {standalone} not sandboxed")
        }
        _ => "not sandboxed".to_owned(),
    };
    match bazel_rs::remote_cache::active().filter(|remote| remote.executor().is_some()) {
        Some(remote) => format!(
            "{} executed remotely, local spawns {local}",
            remote.executions()
        ),
        None => local.to_owned(),
    }
}
