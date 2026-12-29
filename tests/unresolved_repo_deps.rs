//! B113 (docs/PROGRESS.md "Failed builds"): a dependency whose repository
//! cannot be resolved — an apparent name nothing maps (`@emojis`), a module
//! of the graph the main module does not depend on, a canonical name no
//! repository has, the same from another module's package — and a package
//! that does not exist are analysis root causes (genuine's MissingEdgeError:
//! a NoSuchPackageException is an AnalysisFailedCause), so a `--keep_going`
//! command ends with `ERROR: command succeeded, but not all targets were
//! analyzed`; a missing target of a package that loads and a target of a
//! package with errors are loading root causes (`there were loading phase
//! errors`, which wins when both occur; BuildView
//! .createAnalysisFailureDetail). Pinned by a genuine capture
//! (tests/fixtures/unresolved_repo_deps: capture.py,
//! reference_receipt.json), replayed row by row
//! (tests/support/genuine_replay.rs), `build` and `test`, with and without
//! `--keep_going`. B115: a canonical name no repository has is a missing
//! package (`Repository '@@R' is not defined`). B116: a target of a package
//! with errors is TargetProducer's `contains an error and its package is in
//! error` (a target the package never declared: `no such target`). B117:
//! the stream's end in order (`bep_order`), with the root-cause events, and
//! each failed target's own root causes (`children`).
//! B120: without `--keep_going`, the other requested targets of a missing
//! dependency's failure have no build result (no `Target L failed to
//! build`, no `--verbose_failures` hint; their TargetConfigured aborted at
//! the end). B121 (`*multi*`): under `--keep_going` every missing edge of a
//! rule, each event once. B122 (`*_three*`, `build_syntax_pattern_kg`): a
//! package's errors once, however many packages reference it. B123
//! (`*impl_error*`): a rule implementation error's root cause is the
//! failing target itself.
#![allow(clippy::disallowed_methods)] // test harness: starts processes directly (clippy.toml)

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
include!("support/explicit_modules.rs");
include!("support/module_archives.rs");
include!("support/genuine_replay.rs");

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/unresolved_repo_deps")
}

/// The rows not compared [`Mode::Full`].
const MODES: &[(&str, Mode)] = &[
    // A dependency's location in another module's BUILD file: genuine's
    // `<output_base>/external/dep_mod+/`, native's output base below its
    // cache (`<cache>/worktrees/<workspace>-<hash>/external/dep_mod+/`).
    (
        "build_dep_unknown_in_dep",
        Mode::Without("/external/dep_mod+/BUILD.bazel:2:8: no such package"),
    ),
    (
        "build_dep_unknown_in_dep_kg",
        Mode::Without("/external/dep_mod+/BUILD.bazel:2:8: no such package"),
    ),
    (
        "build_two_dep_unknown_in_dep",
        Mode::Without("/external/dep_mod+/BUILD.bazel:2:8: no such package"),
    ),
    // Two failing targets: their events in Skyframe's evaluation order
    // (genuine's differs between `build` and `test` here).
    ("build_repo_and_target_kg", Mode::Unordered),
    ("build_repo_and_pkg_kg", Mode::Unordered),
    ("test_repo_and_target_kg", Mode::Unordered),
    // B121: a rule's several missing dependencies and the rules sharing
    // them, events in Skyframe's order. Without --keep_going genuine's
    // fail-fast evaluation reports whichever missing dependency fails
    // first (the unresolvable repository, in both captures), native the
    // first in attribute order (declared).
    ("build_multi_missing", Mode::ExitOnly),
    ("build_multi_missing_kg", Mode::Unordered),
    ("build_multi_shared_kg", Mode::Unordered),
    ("test_multi_shared_kg", Mode::Unordered),
    // B122: three packages over one that does not parse: its errors once.
    // Without --keep_going genuine stops at //refs/b:g (its evaluation
    // race), native at the first, //refs/a:g.
    ("build_syntax_three", Mode::Swapped("refs/a", "refs/b")),
    ("build_syntax_three_kg", Mode::Unordered),
    ("build_syntax_pattern_kg", Mode::Unordered),
    (
        "build_broken_three_kg",
        Mode::FromUnordered("ERROR: <WS>/refs/"),
    ),
    // B123: a rule implementation error, the failing target the root
    // cause; its error is starlark-rust's traceback natively (declared,
    // as tests/fatal_console.rs's rows).
    (
        "build_impl_error",
        Mode::FromWithEvents("ERROR: Analysis of target '//:impl_error' failed; build aborted"),
    ),
    (
        "build_impl_error_kg",
        Mode::FromWithEvents("WARNING: errors encountered while analyzing target"),
    ),
    (
        "test_impl_error_kg",
        Mode::FromWithEvents("WARNING: errors encountered while analyzing target"),
    ),
    // A package with errors (B116): its own errors are starlark-rust's
    // traceback natively (declared, as tests/fatal_console.rs's macro
    // rows); from the dependency's event on, genuine's.
    (
        "build_broken_pkg",
        Mode::From("ERROR: <WS>/BUILD.bazel:71:8: Target '//broken:x'"),
    ),
    (
        "build_broken_pkg_kg",
        Mode::From("ERROR: <WS>/BUILD.bazel:71:8: Target '//broken:x'"),
    ),
    (
        "build_two_broken_pkg",
        Mode::From("ERROR: <WS>/BUILD.bazel:71:8: Target '//broken:x'"),
    ),
    (
        "build_broken_pkg_missing",
        Mode::From("ERROR: <WS>/broken/BUILD.bazel: no such target '//broken:y'"),
    ),
    (
        "build_broken_pkg_missing_kg",
        Mode::From("ERROR: <WS>/broken/BUILD.bazel: no such target '//broken:y'"),
    ),
    (
        "build_two_broken_pkg_missing",
        Mode::From("ERROR: <WS>/broken/BUILD.bazel: no such target '//broken:y'"),
    ),
];

#[test]
fn unresolved_repositories_of_dependencies_end_like_genuine() {
    replay_receipt("unresolved-repo-deps-", 48, MODES);
}
