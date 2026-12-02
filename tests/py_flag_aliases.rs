//! Bazel 9.3's hard-coded rules_python flag aliases (OSS corpus B95;
//! SkyframeExecutor.getFlagAliases, PY_FLAG_ALIASES/BAZEL_PY_FLAG_ALIASES):
//! for a selected `rules_python` whose declared version is above 1.6.100
//! or does not start with `1.` and that declares no `flag_alias` itself,
//! an analyzing command routes `--build_python_zip`,
//! `--incompatible_default_to_explicit_init_py`, `--python_path` and
//! `--experimental_python_import_all_repositories` to its
//! `//python/config_settings` Starlark flags, from the command line and rc
//! files alike, in target and exec configurations (config_setting values
//! too); the native options stay configuration data (`--nobuild_python_zip`,
//! `info`, the deprecation warning, `query`'s Unrecognized option).
//!
//! Every case of tests/fixtures/py_flag_aliases/reference.json — genuine
//! Bazel 9.3.1 via tests/fixtures/py_flag_aliases/capture.py on the fixture
//! workspace with a local rules_python stand-in (its version and own
//! flag_alias vary per case) — runs natively and is compared: exit code,
//! the DEBUG prints, Option warnings and ERROR messages, and the `config`
//! lines `flag_alias` / `is exec configuration`.
//!
//! Declared divergence (README.md): where genuine keeps the native
//! `ctx.fragments.py`/`bazel_py` (no hard-coded aliases: rules_python
//! 1.x <= 1.6.100, or its own flag_alias), the native profile has no such
//! fragments (crate::subrule_fragments), so its probe prints
//! `py=False bazel_py=False` there.
#![allow(clippy::disallowed_methods)] // test harness: starts processes directly (clippy.toml)
include!("support/temp_root.rs");
include!("support/module_archives.rs");

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/py_flag_aliases")
}

fn reference() -> Value {
    serde_json::from_slice(&fs::read(fixture().join("reference.json")).unwrap()).unwrap()
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

struct Workspace {
    dir: tempfile::TempDir,
    rc: bool,
}

impl Workspace {
    fn new(variant: &str, rc: Option<&str>) -> Self {
        let dir = tempfile::tempdir_in(test_temp::root()).unwrap();
        let ws = dir.path().join("ws");
        copy_tree(&fixture().join("workspace"), &ws);
        fs::write(ws.join("rp/MODULE.bazel"), variant).unwrap();
        if let Some(rc) = rc {
            fs::write(ws.join(".bazelrc"), rc).unwrap();
        }
        for directory in ["home", "tmp"] {
            fs::create_dir(dir.path().join(directory)).unwrap();
        }
        Self {
            dir,
            rc: rc.is_some(),
        }
    }

    fn run(&self, command: &str, args: &[String]) -> Output {
        let root = self.dir.path();
        let mut argv: Vec<String> = if self.rc {
            vec!["--nohome_rc".into(), "--nosystem_rc".into()]
        } else {
            vec!["--ignore_all_rc_files".into()]
        };
        argv.push(format!("--cache-dir={}", root.join("cache").display()));
        argv.push(command.to_owned());
        if command != "info" && command != "config" {
            argv.push("--lockfile_mode=off".into());
        }
        argv.extend(args.iter().cloned());
        Command::new(env!("CARGO_BIN_EXE_bazel-rs"))
            .current_dir(root.join("ws"))
            .env_clear()
            .env("BAZEL_RS_PROGRESS", "0")
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root.join("home"))
            .env("TMPDIR", root.join("tmp"))
            .env("BAZEL_RS_CACHE_GC", "off")
            .args(with_builtin_registry(&argv))
            .seeded_archives()
            .output()
            .unwrap()
    }
}

/// capture.py's `comparable`: the DEBUG prints without their location, the
/// Option warnings and the error messages (Bazel's `ERROR: ` and the native
/// option errors' `bazel-rs: ` prefixes dropped).
fn comparable(stderr: &str) -> Vec<String> {
    stderr
        .lines()
        .filter_map(|line| {
            if let Some(rest) = line.strip_prefix("DEBUG: ") {
                let text = rest.split_once("defs.bzl:").map_or(rest, |(_, after)| {
                    after.splitn(3, ':').nth(2).unwrap_or(after).trim_start()
                });
                Some(format!("DEBUG {text}"))
            } else if line.starts_with("WARNING: Option ") {
                Some(line.to_owned())
            } else if let Some(message) = line.strip_prefix("ERROR: ") {
                Some(format!("ERROR {message}"))
            } else if let Some(message) = line.strip_prefix("bazel-rs: ")
                && !message.starts_with("peak RSS")
                && !message.starts_with("memory limit")
            {
                Some(format!("ERROR {message}"))
            } else {
                None
            }
        })
        .collect()
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect()
}

/// The genuine lines with the declared fragment divergence applied (see
/// the module documentation).
fn expected_lines(case: &Value) -> Vec<String> {
    let native_fragments = matches!(case["variant"].as_str(), Some("v160" | "own"));
    strings(&case["stderr"])
        .into_iter()
        .map(|line| {
            if native_fragments && line.ends_with(" py=True bazel_py=True") {
                line.replace(" py=True bazel_py=True", " py=False bazel_py=False")
            } else {
                line
            }
        })
        .collect()
}

fn config_lines(ws: &Workspace) -> (i32, Vec<(String, Vec<String>)>) {
    let query = ws.run("cquery", &["set(//:p //:t)".to_owned()]);
    let code = query.status.code().unwrap();
    let mut configs = Vec::new();
    for line in String::from_utf8_lossy(&query.stdout).lines() {
        let (label, config) = line.split_once(" (").unwrap();
        let config = config.trim_end_matches(')');
        let out = ws.run("config", &[config.to_owned()]);
        assert!(
            out.status.success(),
            "config {config}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let lines = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .filter(|l| l.starts_with("flag_alias:") || l.starts_with("is exec configuration:"))
            .map(str::to_owned)
            .collect();
        configs.push((label.to_owned(), lines));
    }
    configs.sort();
    (code, configs)
}

#[test]
fn rules_python_flag_aliases_match_genuine() {
    let reference = reference();
    let mut failures = Vec::new();
    for case in reference["cases"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let variant = reference["variants"][case["variant"].as_str().unwrap()]
            .as_str()
            .unwrap();
        let ws = Workspace::new(variant, case["rc"].as_str());
        let command = case["command"].as_str().unwrap();
        let expected_exit = case["exit"].as_i64().unwrap() as i32;
        if command == "config" {
            let (code, actual) = config_lines(&ws);
            let mut expected: Vec<(String, Vec<String>)> = case["configs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| {
                    (
                        c["label"].as_str().unwrap().to_owned(),
                        strings(&c["lines"]),
                    )
                })
                .collect();
            expected.sort();
            if code != expected_exit || actual != expected {
                failures.push(format!(
                    "{id}: exit {code} (genuine {expected_exit})\n  native  {actual:?}\n  genuine {expected:?}"
                ));
            }
            continue;
        }
        let out = ws.run(command, &strings(&case["args"]));
        let code = out.status.code().unwrap();
        let actual = comparable(&String::from_utf8_lossy(&out.stderr));
        let expected = expected_lines(case);
        if code != expected_exit || actual != expected {
            failures.push(format!(
                "{id}: exit {code} (genuine {expected_exit})\n  native  {actual:#?}\n  genuine {expected:#?}\n{}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
