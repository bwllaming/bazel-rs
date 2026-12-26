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
];

#[test]
fn syntax_errors_print_like_genuine() {
    replay_receipt("syntax-errors-", 50, MODES);
}
