//! B108 (docs/PROGRESS.md "Failed builds"): a test whose dependency fails
//! to build — a `data` dependency's action, a runfiles-only dependency's, a
//! dependency's dependency's — is FAILED TO BUILD in the test summary (the
//! others the failure stopped before they ran NO STATUS: `1 fails to build
//! and 2 were skipped`), its TargetComplete fails with the failed action's
//! failure detail and it posts no TestSummary; the targets the failure
//! stopped abort their TargetComplete (`test`: without a reason). Pinned by
//! a genuine capture (tests/fixtures/test_dep_failure: capture.py,
//! reference_receipt.json), replayed row by row
//! (tests/support/genuine_replay.rs). B111's rows (`test_built*`) are
//! ordered by the fixture's dependencies, not by timing: the failing
//! genrule waits for `fast1`'s and `fast2`'s executables and runfiles trees
//! (`:fast_built`), and those tests run for 5 s (b115: natively the failure
//! once came before `fast2`'s runfiles tree was dispatched). B123
//! (`build_*fail_kg`, package `order`): the failed actions' ActionExecuted
//! and the targets' TargetComplete events in genuine's timing order
//! (`exec_order`): two actions failing together before the completions, a
//! failure four seconds later after the completions before it; published
//! successful actions (`build_publish_all_kg`) and tests' results and
//! summaries (`test_order`) as they end.
#![allow(clippy::disallowed_methods)] // test harness: starts processes directly (clippy.toml)

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
include!("support/explicit_modules.rs");
include!("support/module_archives.rs");
include!("support/genuine_replay.rs");

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/test_dep_failure")
}

/// The rows not compared [`Mode::Full`].
const MODES: &[(&str, Mode)] = &[
    // Without --keep_going genuine counts the internal actions the failure
    // interrupted (15 against 9 here; declared).
    ("test_data", Mode::WithoutProcessesWithEvents),
    ("test_runfiles", Mode::WithoutProcessesWithEvents),
    ("test_dep_dep", Mode::WithoutProcessesWithEvents),
    ("test_alone", Mode::WithoutProcessesWithEvents),
    ("build_data", Mode::WithoutProcessesWithEvents),
    ("test_built", Mode::WithoutProcessesWithEvents),
    ("test_built_runs", Mode::WithoutProcessesWithEvents),
    // --keep_going `test`: whether genuine prints the `--verbose_failures`
    // hint after the failed action varies run to run (native always does).
    (
        "test_data_kg",
        Mode::Without("Use --verbose_failures to see"),
    ),
    (
        "test_runfiles_kg",
        Mode::Without("Use --verbose_failures to see"),
    ),
    (
        "test_dep_dep_kg",
        Mode::Without("Use --verbose_failures to see"),
    ),
    (
        "test_shared_kg",
        Mode::Without("Use --verbose_failures to see"),
    ),
    (
        "test_all_kg",
        Mode::Without("Use --verbose_failures to see"),
    ),
    (
        "test_built_kg",
        Mode::Without("Use --verbose_failures to see"),
    ),
    // Two tests share the failing dependency: genuine's error reaches one
    // of them (a race: here t_share2), native reports both FAILED TO
    // BUILD (declared).
    ("test_shared", Mode::StderrWithoutProcesses),
    // B123: two actions failing together report in either order (their
    // events in the execution order, compared: genuine's timing).
    ("build_two_fail_kg", Mode::Unordered),
];

#[test]
fn tests_whose_dependency_fails_to_build_print_like_genuine() {
    replay_receipt("test-dep-failure-", 19, MODES);
}
