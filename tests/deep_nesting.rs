//! B109 (docs/STARLARK_VENDOR.md "Deep nesting"): a valid BUILD or `.bzl`
//! file nested deeper than the parser follows — a chain of `not`,
//! `if`/`else`, `lambda` or unary `-`, parentheses or lists, tens of
//! thousands deep — fails cleanly where it crashed (SIGSEGV in
//! starlark-rust's recursive parser or a pass over its tree). Bazel 9.3.1
//! reports its parser's StackOverflowError as `internal error: stack
//! overflow in Starlark parser. Please report the bug and include the text
//! of FILE.` at the token where its JVM stack ran out (it varies run to
//! run), followed by a Java stack trace (not reproduced), then the usual
//! follow-up lines of a file that does not compile. Pinned by a genuine
//! capture (tests/fixtures/deep_nesting: capture.py, reference_receipt.json)
//! whose packages are generated (capture.py's `packages`, [`generate`]),
//! replayed row by row (tests/support/genuine_replay.rs; the overflow's
//! location is compared as `<L>:<C>`).
#![allow(clippy::disallowed_methods)] // test harness: starts processes directly (clippy.toml)

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
include!("support/explicit_modules.rs");
include!("support/module_archives.rs");
include!("support/genuine_replay.rs");

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/deep_nesting")
}

const GENRULE: &str =
    "genrule(\n    name = \"x\",\n    outs = [\"x.txt\"],\n    cmd = \"touch $@\",\n)\n";

/// capture.py's KINDS: each chain at its depth.
fn chains() -> Vec<(&'static str, String)> {
    vec![
        ("not", "not ".repeat(50_000) + "True"),
        ("ifelse", "1 if True else ".repeat(50_000) + "1"),
        ("lambda", "lambda: ".repeat(50_000) + "1"),
        ("minus", "-".repeat(50_000) + "1"),
        ("paren", "(".repeat(20_000) + "1" + &")".repeat(20_000)),
        ("list", "[".repeat(20_000) + "1" + &"]".repeat(20_000)),
    ]
}

/// capture.py's `packages`: the generated files of the workspace.
fn generate(ws: &Path) {
    let write = |path: &str, content: String| {
        let path = ws.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    };
    write(
        "ok/BUILD.bazel",
        format!("X = {}True\n\n{GENRULE}", "not ".repeat(50)),
    );
    for (kind, chain) in chains() {
        write(
            &format!("d_{kind}/BUILD.bazel"),
            format!("X = {chain}\n\n{GENRULE}"),
        );
        write(
            &format!("e_{kind}/BUILD.bazel"),
            format!("load(\":defs.bzl\", \"V\")\n\n{GENRULE}"),
        );
        write(&format!("e_{kind}/defs.bzl"), format!("V = {chain}\n"));
    }
}

/// The rows not compared [`Mode::Full`].
const MODES: &[(&str, Mode)] = &[
    // --keep_going: genuine aborts the failed pattern's Pattern event,
    // native expands it (declared, docs/BEP.md "Failed builds").
    ("build_keep_going", Mode::Console),
];

#[test]
fn deep_nesting_fails_like_genuine() {
    replay_receipt_with("deep-nesting-", 28, MODES, generate);
}

/// Review 2's comprehensions: `C_0 = iterable`, `C_k = [1 for a in l` +
/// `for b in l` × (n − 2) + ` for c in C_{k−1}]` — n clauses around a
/// nested iterable, compiled one inside the other, `levels` deep.
fn clauses_around(levels: usize, n: usize, iterable: &str) -> String {
    (0..levels).fold(iterable.to_owned(), |inner, _| {
        format!(
            "[1 for a in {iterable}{} for c in {inner}]",
            format!(" for b in {iterable}").repeat(n - 2)
        )
    })
}

/// Chains genuine crashes on (`FATAL: bazel crashed due to an internal
/// error`, exit 37: its parser loops over them, its evaluator overflows)
/// fail natively with the parser's stack overflow, exit 1 (declared); so do
/// the review's trees whose height a loop of the parser builds (chains
/// under chains, a comprehension's clauses), which crashed natively, and
/// review 2's clauses around nested iterables, which the compiler nests.
#[test]
fn chains_genuine_crashes_on_fail_cleanly() {
    let scratch = Scratch(
        tempfile::Builder::new()
            .prefix("deep-chains-")
            .tempdir_in(crate::test_temp::root())
            .unwrap(),
    );
    let registry = builtin_registry_flag();
    for (name, chain) in [
        ("plus", vec!["1"; 50_000].join(" + ")),
        ("dot", "\"a\"".to_owned() + &".upper()".repeat(50_000)),
        ("call", "len(".repeat(20_000) + "[]" + &")".repeat(20_000)),
        // The review's: parenthesised chains of chains (each operand of
        // the outer chain as high as the inner one), a comprehension of a
        // hundred thousand clauses.
        (
            "parens_infix",
            (0..20).fold("1".to_owned(), |x, _| {
                format!("({x})") + &" + 1".repeat(780)
            }),
        ),
        (
            "clauses",
            "[1".to_owned() + &" for a in []".repeat(100_000) + "]",
        ),
        // Review 2: clauses around a nested iterable, which crashed the
        // compiler (exit 139) after the first review's fix: L levels of N.
        ("clauses_100_598", clauses_around(100, 598, "l")),
        ("clauses_200_398", clauses_around(200, 398, "l")),
        ("clauses_266_266", clauses_around(266, 266, "l")),
        ("clauses_20_758", clauses_around(20, 758, "l")),
        ("if_blocks", String::new()),
    ] {
        let ws = scratch.0.path().join(name);
        fs::create_dir_all(ws.join("p")).unwrap();
        fs::write(ws.join("MODULE.bazel"), "").unwrap();
        let build = if name == "if_blocks" {
            // Nested blocks (in a .bzl: BUILD files have no `if`).
            fs::write(
                ws.join("p/defs.bzl"),
                (0..3_000)
                    .map(|depth| format!("{}if True:\n", " ".repeat(depth)))
                    .collect::<String>()
                    + &" ".repeat(3_000)
                    + "V = 1\n",
            )
            .unwrap();
            format!("load(\":defs.bzl\", \"V\")\n\n{GENRULE}")
        } else {
            format!("l = []\nX = {chain}\n\n{GENRULE}")
        };
        fs::write(ws.join("p/BUILD.bazel"), build).unwrap();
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
            stderr.contains(": internal error: stack overflow in Starlark parser. Please report the bug and include the text of "),
            "{name}: {stderr}"
        );
    }
}

/// Nesting below the parser's limit (in an unoptimized build: 100 levels,
/// three per `lambda`, four per `.method()`) builds: no stack overflow in
/// the parser or any pass after it, the evaluation included, on the main
/// thread the command loads its packages on; so do the review's chains
/// under chains (a parenthesised one, a call's, a conditional's) and
/// clauses around nested iterables below it.
#[test]
fn nesting_below_the_limit_builds() {
    let scratch = Scratch(
        tempfile::Builder::new()
            .prefix("deep-ok-")
            .tempdir_in(crate::test_temp::root())
            .unwrap(),
    );
    let ws = scratch.0.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join("MODULE.bazel"), "").unwrap();
    let chains = [
        ("not", "not ".repeat(80) + "True"),
        ("ifelse", "1 if True else ".repeat(80) + "1"),
        ("lambda", "lambda: ".repeat(25) + "1"),
        ("minus", "-".repeat(80) + "1"),
        ("paren", "(".repeat(80) + "1" + &")".repeat(80)),
        ("list", "[".repeat(80) + "1" + &"]".repeat(80)),
        ("dict", "{1: ".repeat(80) + "1" + &"}".repeat(80)),
        ("plus", vec!["1"; 80].join(" + ")),
        ("method", "\"a\"".to_owned() + &".upper()".repeat(20)),
        (
            "parens_infix",
            "((1".to_owned() + &" + 1".repeat(40) + ")" + &" + 1".repeat(40) + ")",
        ),
        (
            "call_infix",
            "len([1".to_owned() + &" + 1".repeat(40) + "])" + &" + 1".repeat(40),
        ),
        (
            "ternary_infix",
            "(1".to_owned() + &" + 1".repeat(40) + " if True else 1)" + &" + 1".repeat(40),
        ),
        (
            "clauses",
            "[1".to_owned() + &" for a in [1]".repeat(80) + "]",
        ),
        ("clauses_iterable", clauses_around(3, 20, "[1]")),
    ];
    let mut targets = Vec::new();
    for (kind, chain) in chains {
        // In a `.bzl` (a BUILD file has no `lambda`), loaded by a BUILD file.
        fs::create_dir_all(ws.join(kind)).unwrap();
        fs::write(ws.join(kind).join("defs.bzl"), format!("V = {chain}\n")).unwrap();
        fs::write(
            ws.join(kind).join("BUILD.bazel"),
            format!("load(\":defs.bzl\", \"V\")\n\n{GENRULE}"),
        )
        .unwrap();
        targets.push(format!("//{kind}:x"));
    }
    let output = Command::new(env!("CARGO_BIN_EXE_bazel-rs"))
        .args([
            "--ignore_all_rc_files".to_owned(),
            format!("--cache-dir={}", scratch.0.path().join("cache").display()),
            "build".to_owned(),
            "--experimental-builtin-modules".to_owned(),
            builtin_registry_flag(),
            "--curses=no".to_owned(),
        ])
        .args(&targets)
        .current_dir(&ws)
        .env("PATH", "/usr/bin:/bin")
        .seeded_archives()
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
}
