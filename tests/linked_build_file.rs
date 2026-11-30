//! B89 (docs/OSS_CORPUS.md): `new_local_repository(build_file =
//! "//pkg:r.BUILD")` — bazel_tools' local.bzl links the repository's
//! BUILD.bazel to a file of the main repository — loads the package through
//! the link, and an edit of the linked file loads it again, as genuine Bazel
//! 9.3.1 does (tests/fixtures/linked_build_file/reference_receipt.json,
//! written by capture.py beside it: a build and a query, the file edited,
//! the build and the query again). Natively the steps also run with the
//! analysis snapshot in between: a hit before the edit, the edit's miss
//! (and incremental analysis), a hit after it, and a verify-mode run.
#![allow(clippy::disallowed_methods)] // test harness: starts processes directly (clippy.toml)
include!("support/temp_root.rs");
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/linked_build_file")
}

fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let destination = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &destination)
        } else {
            fs::copy(entry.path(), destination).unwrap();
        }
    }
}

fn strings(value: &serde_json::Value) -> Vec<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item.as_str().unwrap().to_owned())
        .collect()
}

fn run(workspace: &Path, command: &str, args: &[String], snapshot: Option<&str>) -> Output {
    let mut process = Command::new(env!("CARGO_BIN_EXE_bazel-rs"));
    process
        .current_dir(workspace)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", workspace.join("home"))
        .env("TMPDIR", workspace.join("tmp"))
        .env("BAZEL_RS_RESULT_LINES", "1")
        .env("BAZEL_RS_CACHE_GC", "off")
        .env("BAZEL_RS_SNAPSHOT_EXPLAIN", "1");
    if let Some(mode) = snapshot {
        process.env("BAZEL_RS_SNAPSHOT", mode);
    }
    process
        .args(["--ignore_all_rc_files", "--cache-dir=cache", command])
        .args(["--memory-limit=2048"])
        .args(args)
        .output()
        .unwrap()
}

/// A build's outputs below bazel-out (`label\tpath` result lines).
fn outputs(stdout: &str) -> BTreeMap<String, String> {
    stdout
        .lines()
        .filter_map(|line| {
            let (_, path) = line.split_once('\t')?;
            let content = fs::read_to_string(path).ok()?;
            let (_, relative) = path.split_once("bazel-out/")?;
            Some((relative.to_owned(), content))
        })
        .collect()
}

#[test]
fn a_build_file_linked_into_the_main_repository_loads_and_reloads_like_genuine() {
    let reference: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(fixture().join("reference_receipt.json")).unwrap(),
    )
    .unwrap();
    let temp = tempfile::tempdir_in(test_temp::root()).unwrap();
    let workspace = temp.path().join("ws");
    copy(&fixture().join("workspace"), &workspace);
    for directory in ["home", "tmp"] {
        fs::create_dir(workspace.join(directory)).unwrap();
    }
    let mut problems = Vec::new();
    for step in reference["steps"].as_array().unwrap() {
        let name = step["name"].as_str().unwrap();
        if step["edit"].as_bool().unwrap() {
            fs::copy(
                workspace.join("pkg/r.BUILD.edited"),
                workspace.join("pkg/r.BUILD"),
            )
            .unwrap();
        }
        let command = step["command"].as_str().unwrap();
        let mut args = strings(&step["flags"]);
        args.extend(strings(&step["targets"]));
        // Each step as it comes (a build after the edit misses its
        // snapshot), again (a hit: the snapshot the first run saved), and a
        // build once more in verify mode (the full analysis agrees).
        let mut runs = vec![(None, "first"), (None, "again")];
        if command == "build" {
            runs.push((Some("verify"), "verify"));
        }
        for (mode, which) in runs {
            let output = run(&workspace, command, &args, mode);
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            let what = format!("{name} ({which})");
            if output.status.code() != step["exit"].as_i64().map(|code| code as i32) {
                problems.push(format!(
                    "{what}: exit {:?}, genuine {}: {stderr}",
                    output.status.code(),
                    step["exit"]
                ));
                continue;
            }
            if stderr.contains("MISMATCH") {
                problems.push(format!("{what}: {stderr}"));
            }
            if which == "again" && command == "build" && !stderr.contains("bazel-rs-snapshot: hit")
            {
                problems.push(format!("{what}: no snapshot hit: {stderr}"));
            }
            if command == "build" {
                let expected: BTreeMap<String, String> = step["outputs"]
                    .as_object()
                    .unwrap()
                    .iter()
                    .map(|(path, content)| (path.clone(), content.as_str().unwrap().to_owned()))
                    .collect();
                let actual = outputs(&stdout);
                if actual != expected {
                    problems.push(format!("{what}: outputs {actual:?}, genuine {expected:?}"));
                }
            } else if stdout != step["stdout"].as_str().unwrap() {
                problems.push(format!(
                    "{what}: stdout {stdout:?}, genuine {}",
                    step["stdout"]
                ));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n\n"));
}
