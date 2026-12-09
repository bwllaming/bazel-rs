//! B99: extracted archive entries keep their archive times like Bazel 9.3.1
//! (CompressedTarFunction.java:145-152, ZipDecompressor.java:174-178).
//! tests/fixtures/archive_mtimes/reference_receipt.json holds genuine's
//! output for the fixture workspace in two time zones (the zip DOS times
//! are local times): a repository rule that extracts a `.tar.gz` and a
//! `.zip` lists the regular files' mtime and atime and whether directories
//! and symbolic links are newer than the archives, and a second repository
//! rule stats files of the published tree. bazel-rs must print the same.
#![allow(clippy::disallowed_methods)] // test harness: starts processes directly (clippy.toml)

use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::Command;
include!("support/explicit_modules.rs");

fn fixture() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/archive_mtimes")
}

/// The probe lines of `stderr` (receipt normalization).
fn probe_lines(stderr: &str) -> Vec<String> {
    stderr
        .lines()
        .filter_map(|line| {
            ["LISTING ", "PUBLISHED "]
                .iter()
                .find_map(|marker| line.find(marker).map(|at| line[at..].to_owned()))
        })
        .collect()
}

fn check(time_zone: &str) {
    let receipt: Value =
        serde_json::from_slice(&fs::read(fixture().join("reference_receipt.json")).unwrap())
            .unwrap();
    let root = tempfile::Builder::new()
        .prefix("archive-mtimes-")
        .tempdir_in(test_temp::root())
        .unwrap();
    let ws = root.path().join("ws");
    for directory in ["ws", "home", "tmp"] {
        fs::create_dir_all(root.path().join(directory)).unwrap();
    }
    for name in receipt["files"].as_object().unwrap().keys() {
        fs::copy(fixture().join(name), ws.join(name)).unwrap();
    }
    let mut process = Command::new(TIMEOUT);
    process
        .args(["--kill-after=5s", "180s", env!("CARGO_BIN_EXE_bazel-rs")])
        .arg("--ignore_all_rc_files")
        .arg(format!(
            "--cache-dir={}",
            root.path().join("cache").display()
        ))
        .args(["query", "@post//:all"])
        .current_dir(&ws)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root.path().join("home"))
        .env("TMPDIR", root.path().join("tmp"))
        .env("LANG", "C.UTF-8")
        .env("LC_ALL", "C.UTF-8")
        .env("TZ", time_zone);
    for (key, value) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("BAZEL_RS_") {
            process.env(key, value);
        }
    }
    let output = process.explicit_modules().output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let expected: Vec<String> = receipt["cases"][time_zone]
        .as_array()
        .unwrap()
        .iter()
        .map(|line| line.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(probe_lines(&stderr), expected, "{stderr}");
    // The store's trees are read-only; let the temporary directory go.
    let _ = Command::new("chmod")
        .args(["-R", "u+w"])
        .arg(root.path())
        .status();
}

#[test]
fn extracted_files_keep_their_archive_times_in_utc() {
    check("UTC");
}

/// Zip DOS times are local times (Bazel's ZipReader reads them in the
/// JVM's default time zone): India is 5:30 ahead of UTC, without daylight
/// saving time.
#[test]
fn zip_times_are_local_times() {
    check("Asia/Kolkata");
}
