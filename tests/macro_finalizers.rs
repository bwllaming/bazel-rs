//! Symbolic macro finalizers (`macro(finalizer = True)`; docs/SYMBOLIC_MACROS.md
//! "Finalizers"). Every case of tests/fixtures/macro_finalizers/reference_receipt.json
//! — genuine Bazel 9.3.1 on tests/fixtures/macro_finalizers/workspace, captured
//! by capture.py beside it — is replayed natively in the receipt's order in
//! one copy of the workspace with one cache, and compared with the capture:
//! the exit code, the query output (`--output=build` without its `#` comment
//! lines: the call-stack comment is the declared divergence of
//! docs/SYMBOLIC_MACROS.md "Evidence and limits"), the DEBUG lines (the
//! finalizers' order and their `native.existing_rules()` snapshots), the
//! messages of genuine's ERROR lines and the built outputs.
#![allow(clippy::disallowed_methods)] // test harness: starts processes directly (clippy.toml)

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
include!("support/explicit_modules.rs");

fn manifest() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn receipt() -> Value {
    serde_json::from_slice(
        &fs::read(manifest().join("tests/fixtures/macro_finalizers/reference_receipt.json"))
            .unwrap(),
    )
    .unwrap()
}

fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item.as_str().unwrap().to_owned())
        .collect()
}

fn bazel_rs(ws: &Path, cache: &Path, args: &[String]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_bazel-rs"))
        .arg("--ignore_all_rc_files")
        .arg(format!("--cache-dir={}", cache.display()))
        .args(args)
        .env("BAZEL_RS_MAX_MEMORY_MB", "2048")
        .current_dir(ws)
        .explicit_modules()
        .output()
        .unwrap()
}

/// Genuine summary and traceback lines with no native counterpart: the
/// traceback's header and frames are printed in the interpreter's own layout
/// natively (the declared divergence of docs/SYMBOLIC_MACROS.md), the repeated
/// `package contains errors: P: <traceback>` line is checked through its last
/// line.
fn compared(line: &str) -> bool {
    !line.starts_with("ERROR: Traceback") && !line.starts_with("ERROR: package contains errors: ")
        || line.starts_with("ERROR: package contains errors: ")
            && !line.ends_with("(most recent call last):")
}

/// The message both must print: a genuine line without the `ERROR: `,
/// `Error in F: ` and `Error: ` prefixes.
fn message(line: &str) -> &str {
    let rest = line.strip_prefix("ERROR: ").unwrap_or(line);
    if let Some(tail) = rest.strip_prefix("Error in ")
        && let Some(at) = tail.find(": ")
    {
        return &tail[at + 2..];
    }
    rest.strip_prefix("Error: ").unwrap_or(rest)
}

/// Pre-existing differences that are not the finalizers' (the same without
/// any finalizer on main): genuine lines bazel-rs does not print, and the
/// native exit code instead of genuine's. A package error reported after
/// the BUILD file (a macro attribute's population error, a recursive
/// macro, a duplicate label) fails `query` natively with exit 1 and without
/// genuine's `Evaluation of query ... failed` summary (exit 7); a failed
/// build's package with errors reports its own error as the pattern's, not
/// genuine's `Error evaluating …` (its console otherwise genuine's since
/// B106, docs/PROGRESS.md "Failed builds"; the configuration id of
/// `Analysis of target 'L' (config: C) failed` is native's).
const NOT_NATIVE: &[(&str, &str)] = &[
    ("fail_build", "Skipping '//fail:a'"),
    ("fail_build", "Error evaluating '//fail:a'"),
    ("vis_plain", "(config: "),
    ("skipped_on_error", "Evaluation of query"),
    ("skipped_on_rule_error", "package contains errors"),
    ("skipped_on_rule_error", "Evaluation of query"),
    ("skipped_on_starlark_rule_error", "package contains errors"),
    ("skipped_on_starlark_rule_error", "Evaluation of query"),
    ("recursion", "Evaluation of query"),
];
const NATIVE_EXIT: &[(&str, i32)] = &[
    ("skipped_on_error", 1),
    ("skipped_on_rule_error", 1),
    ("skipped_on_starlark_rule_error", 1),
    ("recursion", 1),
];

/// The compared query output: `--output=build` without its `#` comment
/// lines, streamed JSON protos parsed. Without the `visibility` value of a
/// rule a symbolic macro declared: natively it is the effective visibility
/// (the macro's definition package added, `//visibility:private` shown as
/// that package), genuine shows the declared value — the same for any
/// macro on main, not the finalizers'.
fn shown(text: &str) -> Vec<String> {
    if text.starts_with('{') {
        return text
            .lines()
            .map(|line| {
                let mut target: Value = serde_json::from_str(line).unwrap();
                if let Some(attributes) = target["rule"]["attribute"].as_array_mut() {
                    let generated = attributes
                        .iter()
                        .any(|a| a["name"] == "generator_name" && a["stringValue"] != "");
                    for attribute in attributes {
                        if generated
                            && attribute["name"] == "visibility"
                            && let Some(map) = attribute.as_object_mut()
                        {
                            map.remove("stringListValue");
                        }
                    }
                }
                target.to_string()
            })
            .collect();
    }
    text.split("\n\n")
        .flat_map(|block| {
            let generated = block.contains("\n  generator_name = ");
            block
                .lines()
                .filter(|line| !line.starts_with('#'))
                .filter(|line| !(generated && line.starts_with("  visibility = ")))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The `(file, line)` of each frame of genuine's tracebacks
/// (`\tFile "<WS>/fail/BUILD.bazel", line 5, column 5, in <toplevel>`), but
/// a macro definition's (its source line `\t\tm = macro(...)`).
fn traceback_frames(stderr: &str) -> Vec<(String, String)> {
    let lines: Vec<&str> = stderr.lines().collect();
    let mut frames = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let Some(rest) = line.strip_prefix("\tFile \"") else {
            continue;
        };
        let Some((file, rest)) = rest.split_once("\", line ") else {
            continue;
        };
        let line_number = rest.split(',').next().unwrap_or_default();
        let source = lines.get(index + 1).copied().unwrap_or_default().trim();
        if source.contains(" = macro(") {
            continue;
        }
        let frame = (file.to_owned(), line_number.to_owned());
        if !frames.contains(&frame) {
            frames.push(frame);
        }
    }
    frames
}

#[test]
fn finalizers_match_genuine() {
    let receipt = receipt();
    let temp = tempfile::Builder::new()
        .prefix("macro-finalizers-")
        .tempdir_in(test_temp::root())
        .unwrap();
    let ws: PathBuf = temp.path().join("ws");
    let cache = temp.path().join("cache");
    copy(
        &manifest().join("tests/fixtures/macro_finalizers/workspace"),
        &ws,
    );
    let mut failures = Vec::new();
    for (name, case) in receipt["cases"].as_object().unwrap() {
        let argv = strings(&case["argv"]);
        let output = bazel_rs(&ws, &cache, &argv);
        let stdout = String::from_utf8_lossy(&output.stdout).replace(ws.to_str().unwrap(), "<WS>");
        let stderr = String::from_utf8_lossy(&output.stderr).replace(ws.to_str().unwrap(), "<WS>");
        let mut problems = Vec::new();
        let exit = NATIVE_EXIT
            .iter()
            .find(|(case, _)| *case == name)
            .map(|(_, code)| *code)
            .or_else(|| case["exit"].as_i64().map(|code| code as i32));
        if output.status.code() != exit {
            problems.push(format!(
                "exit {:?}, genuine {}",
                output.status.code(),
                case["exit"]
            ));
        }
        // DEBUG lines: genuine's, in order; none when genuine has none. A
        // failing package's may repeat natively as a whole (the failed
        // package is reported twice; the declared divergence of
        // tests/symbolic_macro_attrs.rs).
        let debug: Vec<&str> = stderr
            .lines()
            .filter(|line| line.starts_with("DEBUG: "))
            .collect();
        let want = strings(&case["debug"]);
        let success = case["exit"].as_i64() == Some(0);
        let debug_ok = if success || want.is_empty() {
            debug == want
        } else {
            !debug.is_empty()
                && debug.len().is_multiple_of(want.len())
                && debug.chunks(want.len()).all(|chunk| chunk == want)
        };
        if !debug_ok {
            problems.push(format!("DEBUG {debug:#?}, genuine {want:#?}"));
        }
        for line in case["stderr"].as_str().unwrap().lines() {
            let error = line.starts_with("ERROR: ")
                || line.starts_with("Error in ")
                || line.starts_with("Error: ");
            if !error || !compared(line) {
                continue;
            }
            let message = message(line);
            let expected = NOT_NATIVE
                .iter()
                .any(|(case, part)| *case == name && message.contains(part));
            if expected == stderr.contains(message) {
                problems.push(format!(
                    "{} error {message:?}",
                    if expected { "unexpected" } else { "missing" }
                ));
            }
        }
        // Tracebacks: genuine's frames, but a macro definition's
        // (`m = macro(...)`, natively `File <builtin>, in <macro m>`), each
        // natively at its file and line (`* <WS>/pkg/BUILD.bazel:5,`, a
        // `.bzl` file by its label: `* //defs:defs.bzl:98,`), so a deferred
        // finalizer's error is reported under its instantiation's frames.
        for (file, line) in traceback_frames(case["stderr"].as_str().unwrap()) {
            let shown = match file.strip_prefix("<WS>/") {
                Some(relative) if relative.ends_with(".bzl") => {
                    let (package, name) = relative.rsplit_once('/').unwrap_or(("", relative));
                    format!("* //{package}:{name}:{line},")
                }
                _ => format!("* {file}:{line},"),
            };
            if !stderr.contains(&shown) {
                problems.push(format!("missing traceback frame {shown:?}"));
            }
        }
        if argv[0] == "query" {
            let expected = case["stdout"].as_str().unwrap();
            if shown(&stdout) != shown(expected) {
                problems.push(format!("stdout {stdout:?}, genuine {expected:?}"));
            }
        }
        for (path, content) in case["outputs"].as_object().unwrap() {
            let actual = fs::read_to_string(ws.join("bazel-bin").join(path)).ok();
            if actual.as_deref() != content.as_str() {
                problems.push(format!("output {path}: {actual:?}, genuine {content}"));
            }
        }
        if !problems.is_empty() {
            failures.push(format!("{name}: {}\n{stderr}", problems.join("; ")));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
