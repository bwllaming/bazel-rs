//! B114 (docs/MODULE_OVERRIDES.md "No-op attributes"): the root module's
//! `compatibility_level` in module() and `max_compatibility_level` in its
//! bazel_dep()s (an include()d segment's too) are no-ops that genuine 9.3.1
//! warns about (ModuleFileGlobals.java:160-167, 291-298) — any value but the
//! default -1, never for another module — once the root module file ran
//! (ModuleFileFunction.execModuleFile, :686-688): after its print()s, before
//! resolution's `--check_direct_dependencies` warnings, not when the file
//! fails, and on every command (a `--batch` command evaluates the root
//! module every time). Pinned by a genuine capture
//! (tests/fixtures/compatibility_level_warning: capture.py,
//! reference_receipt.json): exit code, stdout and stderr's DEBUG, WARNING
//! and ERROR lines of `query //:all` per case. B118/B119: the main
//! repository mapping's direct dependency check also when the BUILD file
//! names no other module's label (`*_mainonly*`), and its failure under
//! `--check_direct_dependencies=error` (`Error computing the main repository
//! mapping: Direct dependency check failed.`, exit 48; also of `build` and
//! `cquery`).
//!
//! Declared: a failing root module file's error is starlark-rust's
//! traceback (compared: the exit code, and no warning).
#![allow(clippy::disallowed_methods)] // test harness: starts processes directly (clippy.toml)

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
include!("support/explicit_modules.rs");

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/compatibility_level_warning")
}

/// capture.py's cases: (case, cache, workspace, flags); the command is
/// capture.py's `command(case)`.
const CASES: [(&str, &str, &str, &[&str]); 9] = [
    ("query", "query", "ws", &[]),
    (
        "query_off",
        "query_off",
        "ws",
        &["--check_direct_dependencies=off"],
    ),
    (
        "query_error",
        "query_error",
        "ws",
        &["--check_direct_dependencies=error"],
    ),
    ("query_again", "query", "ws", &[]),
    ("broken", "broken", "ws_broken", &[]),
    ("query_mainonly", "query_mainonly", "ws_mainonly", &[]),
    (
        "query_mainonly_error",
        "query_mainonly_error",
        "ws_mainonly",
        &["--check_direct_dependencies=error"],
    ),
    (
        "build_mainonly_error",
        "build_mainonly_error",
        "ws_mainonly",
        &["--check_direct_dependencies=error"],
    ),
    (
        "cquery_mainonly_error",
        "cquery_mainonly_error",
        "ws_mainonly",
        &["--check_direct_dependencies=error"],
    ),
];

/// capture.py's workspace whose BUILD file names no other module's label.
const MAINONLY: &str = "filegroup(\n    name = \"all_files\",\n    srcs = [\"BUILD.bazel\"],\n)\n";

/// capture.py's `command(case)`.
fn command(case: &str) -> &'static str {
    match case.split('_').next() {
        Some("build") => "build",
        Some("cquery") => "cquery",
        _ => "query",
    }
}

/// capture.py's failing root module file.
const BROKEN: &str = "module(\n    name = \"broken\",\n    compatibility_level = 1,\n)\n\nfail(\"broken module file\")\n";

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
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
fn root_module_compatibility_levels_warn_like_genuine() {
    let receipt: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(fixture_dir().join("reference_receipt.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(receipt["reference"], "bazel 9.3.1");
    let scratch = tempfile::Builder::new()
        .prefix("compatibility-level-warning-")
        .tempdir_in(crate::test_temp::root())
        .unwrap();
    let root = scratch.path();
    copy_dir(&fixture_dir().join("workspace"), &root.join("ws"));
    copy_dir(&fixture_dir().join("workspace"), &root.join("ws_broken"));
    fs::write(root.join("ws_broken/MODULE.bazel"), BROKEN).unwrap();
    copy_dir(&fixture_dir().join("workspace"), &root.join("ws_mainonly"));
    fs::write(root.join("ws_mainonly/BUILD.bazel"), MAINONLY).unwrap();
    copy_dir(&fixture_dir().join("registry"), &root.join("registry"));
    fs::create_dir_all(root.join("home")).unwrap();
    let repo = env!("CARGO_MANIFEST_DIR");
    let scratch_text = root.display().to_string();
    for (case, cache, workspace, flags) in CASES {
        let ws = root.join(workspace);
        let ws_text = ws.display().to_string();
        let output = Command::new(TIMEOUT)
            .args(["--kill-after=5s", "300s", env!("CARGO_BIN_EXE_bazel-rs")])
            .arg("--ignore_all_rc_files")
            .arg(format!(
                "--cache-dir={}",
                root.join("cases").join(cache).display()
            ))
            .args([
                command(case),
                "--experimental-builtin-modules",
                "--lockfile_mode=off",
            ])
            .arg(format!(
                "--registry=file://{repo}/tests/fixtures/builtin_modules/registry"
            ))
            .arg(format!("--registry=file://{scratch_text}/registry"))
            .args(flags)
            .arg("//:all")
            .current_dir(&ws)
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root.join("home"))
            .output()
            .unwrap();
        assert_ne!(output.status.code(), Some(124), "{case}: CLI timed out");
        let normalize = |text: &[u8]| -> String {
            String::from_utf8_lossy(text)
                .replace(&ws_text, "<WS>")
                .replace(&scratch_text, "<S>")
                .replace(repo, "<REPO>")
        };
        let raw_stderr = normalize(&output.stderr);
        let stdout: Vec<String> = normalize(&output.stdout)
            .lines()
            .map(str::to_owned)
            .collect();
        let stderr: Vec<String> = raw_stderr
            .lines()
            .filter(|line| {
                ["DEBUG: ", "WARNING: ", "ERROR: "]
                    .iter()
                    .any(|prefix| line.starts_with(prefix))
            })
            .map(str::to_owned)
            .collect();
        let row = &receipt["rows"][case];
        let genuine_stderr = strings(&row["stderr"]);
        let code = i64::from(output.status.code().unwrap_or(-1));
        assert_eq!(row["argv"][0], command(case), "{case}");
        match case {
            "broken" => {
                assert_eq!(
                    code,
                    row["exit_code"].as_i64().unwrap(),
                    "{case}: {raw_stderr}"
                );
                for lines in [&stderr, &genuine_stderr] {
                    assert!(
                        !lines.iter().any(|line| line.starts_with("WARNING: ")),
                        "{case}: {lines:?}"
                    );
                }
            }
            _ => {
                assert_eq!(
                    code,
                    row["exit_code"].as_i64().unwrap(),
                    "{case}: {raw_stderr}"
                );
                assert_eq!(stdout, strings(&row["stdout"]), "{case}: {raw_stderr}");
                assert_eq!(stderr, genuine_stderr, "{case}: {raw_stderr}");
            }
        }
    }
    let _ = Command::new("chmod").args(["-R", "u+w"]).arg(root).status();
}
