//! A large but legitimate package (docs/MEMORY.md, "Host preparation
//! budgets"): 110,000-element list attributes of a native and a Starlark
//! rule, a package_group of 110,001 packages resolved by a visibility check
//! and a 10.8 MB json.encode/json.decode round trip — each beyond the former
//! fixed host budgets, none bounded by Bazel. Every case of
//! tests/fixtures/host_budget/reference_receipt.json (genuine Bazel 9.3.1,
//! captured by capture.py beside it) is replayed natively in one copy of the
//! workspace under the suite's 2 GB memory cap and compared: the exit code,
//! the stdout (a large one by line count and sha256), the DEBUG lines and the
//! built outputs.
#![allow(clippy::disallowed_methods)] // test harness: starts processes directly (clippy.toml)

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use sha2::Digest;
include!("support/explicit_modules.rs");

fn manifest() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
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
        // Bazel's console only: no native result lines on stdout.
        .env_remove("BAZEL_RS_RESULT_LINES")
        .current_dir(ws)
        .explicit_modules()
        .output()
        .unwrap()
}

#[test]
fn a_large_legitimate_package_passes_like_genuine() {
    let receipt: Value = serde_json::from_slice(
        &fs::read(manifest().join("tests/fixtures/host_budget/reference_receipt.json")).unwrap(),
    )
    .unwrap();
    let temp = tempfile::Builder::new()
        .prefix("host-budget-")
        .tempdir_in(test_temp::root())
        .unwrap();
    let ws: PathBuf = temp.path().join("ws");
    let cache = temp.path().join("cache");
    copy(
        &manifest().join("tests/fixtures/host_budget/workspace"),
        &ws,
    );
    let mut failures = Vec::new();
    for (name, case) in receipt["cases"].as_object().unwrap() {
        let output = bazel_rs(&ws, &cache, &strings(&case["argv"]));
        let shown = ws.to_str().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout).replace(shown, "<WS>");
        let stderr = String::from_utf8_lossy(&output.stderr).replace(shown, "<WS>");
        let mut problems = Vec::new();
        if output.status.code() != case["exit"].as_i64().map(|code| code as i32) {
            problems.push(format!(
                "exit {:?}, genuine {}",
                output.status.code(),
                case["exit"]
            ));
        }
        match case.get("stdout_sha256") {
            Some(digest) => {
                let lines = stdout.lines().count() as u64;
                let actual = format!("{:x}", sha2::Sha256::digest(stdout.as_bytes()));
                if Some(lines) != case["stdout_lines"].as_u64() || actual != *digest {
                    problems.push(format!(
                        "stdout {lines} lines {actual}, genuine {} lines {digest}",
                        case["stdout_lines"]
                    ));
                }
            }
            None => {
                if stdout != case["stdout"].as_str().unwrap() {
                    problems.push(format!("stdout {stdout:?}, genuine {}", case["stdout"]));
                }
            }
        }
        let debug: Vec<&str> = stderr
            .lines()
            .filter(|line| line.starts_with("DEBUG: "))
            .collect();
        if debug != strings(&case["debug"]) {
            problems.push(format!("DEBUG {debug:?}, genuine {}", case["debug"]));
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
