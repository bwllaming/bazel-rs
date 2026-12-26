//! The completion bar (docs/BEP.md "The completion bar"): with a build
//! event file, Bazel draws its progress bar once more when the build
//! completes, pinned by a genuine capture (tests/fixtures/bep_failed_line:
//! capture.py, reference_receipt.json).
//!
//! Genuine's UI keeps running after BuildCompleteEvent while a build event
//! transport is open (UiStateTracker.hasActivities) and refreshes at once
//! (UiEventHandler.buildComplete); without cursor control the bar is a line
//! that stays, right after `ERROR: Build did NOT complete successfully`
//! (`FAILED: `) or `INFO: Build completed …` (`INFO: `), before `run`'s
//! `Build failed. Not running target` and `test`'s `No test targets were
//! found`, and before the transports close (`INFO: Build Event Protocol
//! files produced successfully.`). Every transport (JSON, binary, text),
//! `test` and `run` alike; not without a build event file, nor under
//! `--noshow_progress`. Without an execution phase (`--nobuild`) the UI is
//! not Skymeld's: the bar is an empty line (and the analysis prints one
//! `Analyzing:` line without the empty one after it).
//!
//! Every row of the receipt is replayed on a fresh cache, with the plain
//! progress lines on (no terminal), and compared:
//! * `FULL` rows: the exit code, stdout and stderr without the lines that
//!   depend on timing or loading (capture.py's `console`) and without the
//!   native memory notes;
//! * the other rows: the exit code and stderr from the build's completion
//!   line on (the lines before it differ for declared reasons: test log
//!   paths, the internal action count of a runfiles tree, genuine's extra
//!   empty progress lines of `test`); `--color=yes` rows with the attributes
//!   stripped from every line but the bar (native colors no event line
//!   without a terminal, nor resets the attributes at the end);
//! * `FATAL` rows: native ends them on its fatal error path (`bazel-rs: `
//!   and the error, docs/BAZELRC.md), with neither the completion line nor
//!   the bar; checked to stay so (and the exit code), so that a change of
//!   that path meets this test.
#![allow(clippy::disallowed_methods)] // test harness: starts processes directly (clippy.toml)

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
include!("support/explicit_modules.rs");

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bep_failed_line")
}

/// Rows compared whole.
const FULL: &[&str] = &[
    "build_ok_json",
    "build_ok_none",
    "build_fail_none",
    "build_fail_json",
    "build_fail_binary",
    "build_fail_text",
    "build_fail_json_binary",
    "build_fail_json_keep_going",
    "build_fail_json_noshow_progress",
    "build_fail_json_curses_no",
    "nobuild_ok_json",
    "nobuild_ok_none",
    "run_ok_json",
];

/// Rows native ends on its fatal error path (see the module).
const FATAL: &[&str] = &[
    "analysis_fail_json",
    "analysis_fail_none",
    "loading_fail_json",
    "nobuild_analysis_fail_json",
    "nobuild_loading_fail_json",
    "test_analysis_fail_json",
    "run_not_executable_json",
    "run_analysis_fail_json",
];

/// Rows of options native does not support (`--explain`: genuine's plain
/// tracker draws an empty bar after an execution failure).
const UNSUPPORTED: &[&str] = &["build_fail_json_explain"];

/// A scratch directory holding the fixture workspace (`ws`) and the caches.
struct Scratch(tempfile::TempDir);

impl Drop for Scratch {
    fn drop(&mut self) {
        // Published outputs and sealed trees are read-only.
        let _ = Command::new("chmod")
            .args(["-R", "u+w"])
            .arg(self.0.path())
            .status();
    }
}

/// capture.py's `console`: the lines kept (the workspace as `<WS>`, the
/// scratch directory as `<S>`, times as `<T>`, `run`'s command line as
/// `<RUNNING>`), and here the native memory notes dropped.
fn console(text: &str, ws: &str, scratch: &str) -> Vec<String> {
    const DROP: &[&str] = &[
        "INFO: Analyzed ",
        "INFO: Found ",
        "INFO: Elapsed time",
        "INFO: Invocation ID",
        "Loading:",
        "Analyzing:",
        "Computing main repo mapping",
        "INFO: From ",
        "DEBUG: ",
        "INFO: Reading ",
        "INFO: Current date",
        "Extracting Bazel installation",
        "Starting local Bazel server",
        "OpenJDK 64-Bit Server VM warning",
        "bazel-rs: memory limit defaulted",
        "bazel-rs: peak RSS",
    ];
    let progress = |line: &str| {
        line.strip_prefix('[')
            .and_then(|rest| rest.split_once(" / "))
            .is_some_and(|(done, _)| !done.is_empty() && done.bytes().all(|b| b.is_ascii_digit()))
    };
    text.lines()
        .map(|line| line.replace(ws, "<WS>").replace(scratch, "<S>"))
        .filter(|line| {
            let plain = strip_attributes(line);
            !DROP.iter().any(|prefix| plain.starts_with(prefix)) && !progress(&plain)
        })
        .map(|line| {
            if line.starts_with("INFO: Running command line: ")
                || line.starts_with("bazel-rs: Running command line: ")
            {
                return "<RUNNING>".to_owned();
            }
            // ` in 0.1s` (test summaries).
            match line.split_once(" in ") {
                Some((head, rest))
                    if rest
                        .split_once('s')
                        .is_some_and(|(seconds, _)| seconds.parse::<f64>().is_ok()) =>
                {
                    let (_, tail) = rest.split_once('s').unwrap();
                    format!("{head} in <T>s{tail}")
                }
                _ => line,
            }
        })
        .collect()
}

/// `line` without ANSI SGR sequences.
fn strip_attributes(line: &str) -> String {
    let mut out = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            for c in chars.by_ref() {
                if c == 'm' {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Whether `line` is a build's completion (UiStateTracker.buildComplete).
fn completion(line: &str) -> bool {
    let line = strip_attributes(line);
    line == "ERROR: Build did NOT complete successfully"
        || line.starts_with("INFO: Build completed")
}

/// The lines from the build's completion line on (empty without one).
fn from_completion(lines: &[String]) -> Vec<String> {
    match lines.iter().position(|line| completion(line)) {
        Some(index) => lines[index..].to_vec(),
        None => Vec::new(),
    }
}

fn strings(value: &serde_json::Value) -> Vec<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|line| line.as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn the_completion_bar_prints_like_genuine() {
    let receipt: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(fixture_dir().join("reference_receipt.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(receipt["reference"], "bazel 9.3.1");
    let scratch = Scratch(
        tempfile::Builder::new()
            .prefix("bep-failed-line-")
            .tempdir_in(crate::test_temp::root())
            .unwrap(),
    );
    let ws = scratch.0.path().join("ws");
    let copy = |from: &Path, to: &Path| {
        fs::create_dir_all(to).unwrap();
        for entry in fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() {
                fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
            }
        }
    };
    copy(&fixture_dir().join("workspace"), &ws);
    copy(&fixture_dir().join("workspace/sub"), &ws.join("sub"));
    let scratch_text = scratch.0.path().display().to_string();
    let ws_text = ws.display().to_string();
    let rows = receipt["rows"].as_object().unwrap();
    assert_eq!(rows.len(), FULL.len() + FATAL.len() + UNSUPPORTED.len() + 9);
    let mut mismatches = Vec::new();
    for (name, row) in rows {
        if UNSUPPORTED.contains(&name.as_str()) {
            continue;
        }
        let argv: Vec<String> = strings(&row["argv"])
            .into_iter()
            .map(|arg| arg.replace("<S>", &scratch_text))
            .collect();
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let cache = scratch.0.path().join("cases").join(name);
        let output = Command::new(TIMEOUT)
            .args(["--kill-after=5s", "300s", env!("CARGO_BIN_EXE_bazel-rs")])
            .args([
                "--ignore_all_rc_files",
                &format!("--cache-dir={}", cache.display()),
            ])
            .args(with_explicit_modules(&argv))
            .current_dir(&ws)
            .env("PATH", "/usr/bin:/bin")
            // Genuine's console: the plain progress lines on, no native
            // result lines.
            .env_remove("BAZEL_RS_PROGRESS")
            .env_remove("BAZEL_RS_RESULT_LINES")
            .env_remove("CI")
            .output()
            .unwrap();
        assert_ne!(output.status.code(), Some(124), "{name}: CLI timed out");
        for bep in ["bep.json", "bep.bin", "bep.txt"] {
            let _ = fs::remove_file(scratch.0.path().join(bep));
        }
        let stdout = console(
            &String::from_utf8_lossy(&output.stdout),
            &ws_text,
            &scratch_text,
        );
        let stderr = console(
            &String::from_utf8_lossy(&output.stderr),
            &ws_text,
            &scratch_text,
        );
        let expected_code = row["exit_code"].as_i64().unwrap();
        let expected_stdout = strings(&row["stdout"]);
        let expected_stderr = strings(&row["stderr"]);
        let code = i64::from(output.status.code().unwrap_or(-1));
        let (native, genuine) = if FULL.contains(&name.as_str()) {
            if stdout != expected_stdout {
                mismatches.push(format!(
                    "{name}: stdout {stdout:#?}\ngenuine {expected_stdout:#?}"
                ));
            }
            (stderr.clone(), expected_stderr.clone())
        } else if FATAL.contains(&name.as_str()) {
            let bars = |lines: &[String]| {
                lines
                    .iter()
                    .filter(|line| completion(line) || line.as_str() == "FAILED: ")
                    .count()
            };
            (vec![bars(&stderr).to_string()], vec!["0".to_owned()])
        } else if name.ends_with("_color") {
            // The bar as it is, every other line without attributes;
            // genuine's final attribute reset is no line here.
            let strip = |lines: Vec<String>| -> Vec<String> {
                let mut lines: Vec<String> = lines
                    .into_iter()
                    .enumerate()
                    .map(|(index, line)| {
                        if index == 1 {
                            line
                        } else {
                            strip_attributes(&line)
                        }
                    })
                    .collect();
                if lines.last().is_some_and(String::is_empty) {
                    lines.pop();
                }
                lines
            };
            (
                strip(from_completion(&stderr)),
                strip(from_completion(&expected_stderr)),
            )
        } else {
            (from_completion(&stderr), from_completion(&expected_stderr))
        };
        if code != expected_code || native != genuine {
            mismatches.push(format!(
                "{name} {argv:?}: exit {code} (genuine {expected_code})\ncompared {native:#?}\n\
                 genuine {genuine:#?}\nfull stderr:\n{}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n\n"));
}
