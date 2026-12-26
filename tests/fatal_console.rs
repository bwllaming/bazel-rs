//! B106 (docs/PROGRESS.md "Failed builds"): a `build`, `test`, `run` or
//! `cquery` whose target pattern phase or analysis fails without
//! `--keep_going` ends like genuine Bazel 9.3.1 — its events, the closing
//! summary and the command's tail — instead of native's fatal `bazel-rs:
//! <error>` report; pinned by a genuine capture (tests/fixtures/
//! fatal_console: capture.py, reference_receipt.json).
//!
//! Genuine reports the failure through its events (`ERROR: LOCATION:
//! MESSAGE` per root cause, the loading phase's `WARNING: Target pattern
//! parsing failed.` and `ERROR: Skipping 'P': MESSAGE`, a rule error's
//! `LOCATION: Analysis of target 'L' (config: C) failed`,
//! SkyframeErrorProcessor's `Analysis of target 'L' failed; build aborted[:
//! Analysis failed]`), then BuildSummaryStatsModule's `INFO: N processes.`,
//! `ERROR: Build did NOT complete successfully` (with the completion bar of
//! a build event file) and the command's tail (`test`: `Couldn't start the
//! build. Unable to run tests` / `No test targets were found, yet testing
//! was requested`; `run`: `Build failed. Not running target`), exit 1 (`run`
//! of a target that cannot run: 2). A missing source file fails the action
//! that reads it (`Target L failed to build`, `LOCATION DESCRIPTION failed:
//! 1 input file(s) do not exist`); `--nobuild` reads no input.
//!
//! Every row of the receipt runs on a fresh cache with the plain progress
//! lines on (no terminal), the built-in module profile and the offline
//! registry (as genuine's default), and is compared per its [`Mode`]:
//! stdout and stderr without the lines that depend on timing, loading or
//! the host (capture.py's `console`), without empty lines (the plain
//! progress lines' Skymeld empty lines follow each `Analyzing:` line: their
//! number follows the analysis's duration), with the configuration ids
//! normalized (native's are its own ConfigIds, docs/CQUERY.md), the
//! attributes of `--color=yes` stripped (native colors no event line
//! without a terminal: declared), the exit code, and the build events that
//! tell how the command ended (capture.py's `bep_events`) without the
//! root-cause ids genuine aborts (`configuredLabel`, `unconfiguredLabel`:
//! declared). In every row native's stderr has no fatal `bazel-rs: ` line.
#![allow(clippy::disallowed_methods)] // test harness: starts processes directly (clippy.toml)

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
include!("support/explicit_modules.rs");
include!("support/module_archives.rs");
include!("support/genuine_replay.rs");

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fatal_console")
}

/// The abort message of an analysis failure.
const ABORT: &str = "ERROR: Analysis of target '";
/// The build summary's process line.
const PROCESSES: &str = "INFO: ";
/// A `--keep_going` analysis failure's warning.
const WARNING_KG: &str = "WARNING: errors encountered while analyzing target";

/// The rows not compared [`Mode::Full`].
const MODES: &[(&str, Mode)] = &[
    // A syntax error under --keep_going: genuine aborts the Pattern, native
    // expands it (declared; the console is genuine's since B107).
    ("build_syntax_kg", Mode::Console),
    // A macro's fail(): starlark-rust's traceback, the package with errors.
    ("build_macro_fail", Mode::From(PROCESSES)),
    ("build_macro_fail_kg", Mode::From(PROCESSES)),
    ("nobuild_macro_fail", Mode::From(PROCESSES)),
    ("test_macro_fail", Mode::From(PROCESSES)),
    // A rule implementation's fail(): starlark-rust's traceback (and so no
    // ConfiguredValueCreationException event).
    ("build_impl_fail", Mode::From(ABORT)),
    ("nobuild_impl_fail", Mode::From(ABORT)),
    ("test_impl_fail", Mode::From(ABORT)),
    ("test_nobuild_impl_fail", Mode::From(ABORT)),
    ("run_impl_fail", Mode::From(ABORT)),
    ("cquery_impl_fail", Mode::From(ABORT)),
    ("color_impl_fail", Mode::From(ABORT)),
    ("build_impl_fail_kg", Mode::From(WARNING_KG)),
    ("test_impl_fail_kg", Mode::From(WARNING_KG)),
    ("run_impl_fail_kg", Mode::From(WARNING_KG)),
    // `test`'s determineTests: genuine's Skyframe printed no `Skipping` here
    // (native prints it, as genuine's other `test` captures do).
    ("test_unknown_target", Mode::From(PROCESSES)),
    ("test_missing_src", Mode::WithoutProcesses),
    ("run_missing_src", Mode::WithoutProcesses),
    ("test_missing_src_kg", Mode::WithoutProcesses),
    // Two requested targets: no `Target L failed to build` past the
    // --show_result budget; the other test NO STATUS (genuine's process
    // count varies with what ran before the failure: 9 or 10).
    ("test_missing_src_two", Mode::WithoutProcesses),
    // The traceback's text; and genuine's Skymeld was still analyzing the
    // other test (native counts every other requested target finished: its
    // `Target L failed to build` before the abort message, its
    // TargetConfigured).
    ("test_two_impl_fail", Mode::From(ABORT)),
    ("build_rel_missing_src", Mode::Console),
    ("build_missing_bzl_kg", Mode::Console),
    ("build_unknown_target_kg", Mode::Console),
    ("build_missing_src", Mode::Console),
    ("color_missing_src", Mode::Console),
    ("build_missing_src_kg", Mode::Console),
    ("build_no_match", Mode::ExitOnly),
    ("build_no_match_kg", Mode::ExitOnly),
    ("build_no_match_all", Mode::ExitOnly),
    ("build_no_match_all_kg", Mode::ExitOnly),
    ("cquery_incompatible", Mode::ExitOnly),
    ("cquery_syntax_kg", Mode::Unsupported),
    ("cquery_impl_fail_kg", Mode::Unsupported),
    // A label twice after a select(): genuine's package error, native's
    // analysis error of the target.
    ("build_select_duplicate", Mode::ExitOnly),
    // A missing `--platforms` target: genuine's InvalidConfigurationException
    // (exit 2); native keeps its fatal report (exit 1).
    ("build_bad_platform", Mode::Unsupported),
];

#[test]
fn failures_before_execution_print_like_genuine() {
    replay_receipt("fatal-console-", 92, MODES);
}
