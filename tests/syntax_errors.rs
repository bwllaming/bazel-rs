//! B107 (docs/STARLARK_VENDOR.md "Syntax errors"): a BUILD or `.bzl` file
//! with a syntax error is reported with Bazel 9.3.1's own errors — each at
//! its line and column, in its words (`syntax error at 'newline': expected
//! expression`, `indentation error`, `unclosed string literal`, `invalid
//! character: '$'`, a BUILD file's `functions may not be defined in BUILD
//! files…`, a `.bzl` file's Resolver `load statement not at top level` and
//! `contains syntax errors`) — instead of starlark-rust's parser message,
//! then with Bazel's follow-up lines: a BUILD file that does not compile
//! leaves its package with errors and without targets (`no such target`,
//! `package contains errors: …`, `Error evaluating '…'`), a `.bzl` file
//! that does not compile fails the package's load (`error loading package
//! 'P': compilation of module 'P/defs.bzl' failed`); for `build` and
//! `query`, with and without `--keep_going`. Pinned by a genuine capture
//! (tests/fixtures/syntax_errors: capture.py, reference_receipt.json),
//! replayed row by row (tests/support/genuine_replay.rs).
#![allow(clippy::disallowed_methods)] // test harness: starts processes directly (clippy.toml)

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
include!("support/explicit_modules.rs");
include!("support/module_archives.rs");
include!("support/genuine_replay.rs");

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/syntax_errors")
}

/// The rows not compared [`Mode::Full`].
const MODES: &[(&str, Mode)] = &[
    // A tab in a function's indentation ends its body: the Resolver's name
    // resolution (`name 'x' is not defined`) is not reproduced (it needs
    // the predeclared environment, declared).
    ("build_z_tab_mix", Mode::Without(" is not defined")),
    ("query_z_tab_mix", Mode::Without(" is not defined")),
    // --keep_going: genuine aborts the failed pattern's Pattern event, native
    // expands it (declared, docs/BEP.md "Failed builds").
    ("build_keep_going", Mode::Console),
    ("build_b_missing_comma_x_kg", Mode::Console),
    ("build_z_missing_comma_all_kg", Mode::Console),
    ("build_z_missing_comma_x_kg", Mode::Console),
    ("build_z_missing_comma_dots_kg", Mode::Console),
    ("test_b_missing_comma_x_kg", Mode::Console),
    ("test_z_missing_comma_all_kg", Mode::Console),
    ("test_z_missing_comma_x_kg", Mode::Console),
    ("test_z_missing_comma_dots_kg", Mode::Console),
    ("build_n_nested_dots_kg", Mode::Console),
    ("test_n_nested_dots_kg", Mode::Console),
    // `test`: whether genuine prints the failed pattern's `Skipping` line is
    // Skymeld's scheduling (docs/PROGRESS.md "Failed builds"; native always
    // does); its Pattern event's abort reason follows it.
    (
        "test_b_missing_comma_x",
        Mode::ConsoleWithout("ERROR: Skipping '"),
    ),
    (
        "test_z_missing_comma_all",
        Mode::ConsoleWithout("ERROR: Skipping '"),
    ),
    (
        "test_z_missing_comma_x",
        Mode::ConsoleWithout("ERROR: Skipping '"),
    ),
    (
        "test_n_nested_dots",
        Mode::ConsoleWithout("ERROR: Skipping '"),
    ),
];

#[test]
fn syntax_errors_print_like_genuine() {
    replay_receipt("syntax-errors-", 98, MODES);
}

/// Input nested deeper than the port follows (review S1): Bazel would
/// report its parser's StackOverflowError (an internal error), the port
/// reports nothing, so native's message stands — exit 1, no crash. Each
/// file fails native's parser on its first line, so the port reads the
/// rest (crate::bazel_syntax::MAX_DEPTH).
#[test]
fn deep_nesting_keeps_natives_message() {
    let scratch = Scratch(
        tempfile::Builder::new()
            .prefix("syntax-deep-")
            .tempdir_in(crate::test_temp::root())
            .unwrap(),
    );
    let registry = builtin_registry_flag();
    let chain = |prefix: &str| format!("z = 1 2\nx = {}1\n", prefix.repeat(50_000));
    for (name, build) in [
        ("not", chain("not ")),
        ("if_else", chain("1 if 1 else ")),
        ("lambda", chain("lambda: ")),
        ("list", chain("[")),
        ("paren", chain("(")),
        ("type", format!("type X = a{}\n", "[".repeat(100_000))),
    ] {
        let ws = scratch.0.path().join(name);
        fs::create_dir_all(ws.join("p")).unwrap();
        fs::write(ws.join("MODULE.bazel"), "").unwrap();
        fs::write(ws.join("p/BUILD"), build).unwrap();
        let cache = scratch.0.path().join("cache").join(name);
        let output = Command::new(env!("CARGO_BIN_EXE_bazel-rs"))
            .args([
                "--ignore_all_rc_files".to_owned(),
                format!("--cache-dir={}", cache.display()),
                "build".to_owned(),
                "--experimental-builtin-modules".to_owned(),
                registry.clone(),
                "--curses=no".to_owned(),
                "//p:x".to_owned(),
            ])
            .current_dir(&ws)
            .env("PATH", "/usr/bin:/bin")
            .seeded_archives()
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{name}: {stderr}");
        assert!(
            stderr.contains("ERROR: error: Parse error: "),
            "{name}: native's message: {stderr}"
        );
        assert!(
            !stderr.contains("syntax error at"),
            "{name}: no port message: {stderr}"
        );
    }
}
