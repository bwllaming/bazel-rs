//! The native Java actions under path mapping, `--experimental_output_paths
//! =strip` (docs/PATH_MAPPING.md "Native Java actions"). Every case of
//! tests/fixtures/java_path_mapping/reference_receipt.json — genuine Bazel
//! 9.3.1 (capture.py) on the fixture workspace, whose JDK is a stand-in that
//! writes each output as its expanded argv and the `.jdeps` from its
//! classpath — runs natively here (the same rules_java 9.1.0 Starlark,
//! offline: tests/support/java_scaffold.rs) and is compared with the
//! capture: every spawn of the JSON execution log (argv, staged inputs with
//! their digests, outputs, runner, remote action digest), the outputs'
//! bytes (the mapped command lines; the `.jdeps` unmapped to each
//! configuration's paths), the disk cache hits of a second configuration
//! and the sandboxing requirement.
#![allow(clippy::disallowed_methods)] // test harness: starts processes directly (clippy.toml)
include!("support/temp_root.rs");
include!("support/module_archives.rs");
include!("support/java_scaffold.rs");

use serde_json::Value;
use sha2::Digest as _;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/java_path_mapping")
}

fn copy(from: &Path, to: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
            let mode = entry.metadata().unwrap().permissions().mode();
            fs::set_permissions(&target, fs::Permissions::from_mode(mode)).unwrap();
        }
    }
}

/// The spawns of a JSON execution log, capture.py's fields, by first output.
fn spawns(log: &Path) -> Vec<Value> {
    let text = fs::read_to_string(log).unwrap();
    let mut spawns: Vec<Value> = serde_json::Deserializer::from_str(&text)
        .into_iter::<Value>()
        .map(Result::unwrap)
        .map(|entry| {
            let mut inputs: Vec<(String, String)> = entry["inputs"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
                .iter()
                .map(|input| {
                    (
                        input["path"].as_str().unwrap().to_owned(),
                        input["digest"]["hash"].as_str().unwrap().to_owned(),
                    )
                })
                .collect();
            inputs.sort();
            serde_json::json!({
                "mnemonic": entry["mnemonic"],
                "runner": entry["runner"],
                "commandArgs": entry["commandArgs"],
                "listedOutputs": entry["listedOutputs"],
                "digest": entry["digest"].get("hash").cloned().unwrap_or(Value::Null),
                "inputs": inputs.into_iter().map(|(path, hash)| vec![path, hash]).collect::<Vec<_>>(),
                "actualOutputs": entry["actualOutputs"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default()
                    .iter()
                    .map(|output| vec![output["path"].clone(), output["digest"]["hash"].clone()])
                    .collect::<Vec<_>>(),
            })
        })
        .collect();
    spawns.sort_by_key(|spawn| spawn["listedOutputs"][0].as_str().unwrap().to_owned());
    spawns
}

/// capture.py's read_outputs: `*/bin/pkg/*.jar`, `*.jdeps` and
/// `*_manifest_proto`, exec path to sha256.
fn outputs(ws: &Path) -> BTreeMap<String, String> {
    let out = fs::canonicalize(ws.join("bazel-out")).unwrap();
    let mut result = BTreeMap::new();
    for config in fs::read_dir(&out).unwrap() {
        let config = config.unwrap();
        let Ok(entries) = fs::read_dir(config.path().join("bin/pkg")) else {
            continue;
        };
        for entry in entries {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".jar")
                || name.ends_with(".jdeps")
                || name.ends_with("_manifest_proto")
            {
                let digest = sha2::Sha256::digest(fs::read(entry.path()).unwrap());
                result.insert(
                    format!(
                        "bazel-out/{}/bin/pkg/{name}",
                        config.file_name().to_string_lossy()
                    ),
                    digest.iter().map(|b| format!("{b:02x}")).collect(),
                );
            }
        }
    }
    result
}

/// The `N disk cache hit` part of a process summary.
fn disk_cache_hits(summary: Option<&str>) -> Option<&str> {
    let summary = summary?;
    let end = summary.find(" disk cache hit")?;
    let start = summary[..end].rfind(' ').map_or(0, |space| space + 1);
    Some(&summary[start..end])
}

#[test]
fn native_java_actions_under_path_mapping_match_the_genuine_capture() {
    let receipt: Value =
        serde_json::from_slice(&fs::read(fixture().join("reference_receipt.json")).unwrap())
            .unwrap();
    let temp = tempfile::tempdir_in(crate::test_temp::root()).unwrap();
    let ws = temp.path().join("ws");
    copy(&fixture().join("ws"), &ws);
    let module = "module(name='java_path_mapping')\n".to_owned() + &java_scaffold(&ws);
    fs::write(ws.join("MODULE.bazel"), module).unwrap();
    for dir in ["home", "tmp"] {
        fs::create_dir_all(temp.path().join(dir)).unwrap();
    }
    let disk_cache = temp.path().join("disk_cache");
    let mut failures = Vec::new();
    for (name, case) in receipt["cases"].as_object().unwrap() {
        let log = temp.path().join(format!("{name}.log.json"));
        let argv: Vec<String> = case["argv"]
            .as_array()
            .unwrap()
            .iter()
            .map(|arg| {
                arg.as_str()
                    .unwrap()
                    .replace("<DISK_CACHE>", &disk_cache.display().to_string())
                    .replace("<LOG>", &log.display().to_string())
            })
            .collect();
        let output = Command::new(env!("CARGO_BIN_EXE_bazel-rs"))
            .current_dir(&ws)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", temp.path().join("home"))
            .env("TMPDIR", temp.path().join("tmp"))
            .args(["--ignore_all_rc_files", "--cache-dir=cache"])
            .arg(&argv[0])
            .args([
                "--lockfile_mode=update",
                "--repository_disable_download",
                "--memory-limit=2048",
                "--noshow_progress",
                "--color=no",
                "--curses=no",
            ])
            .args(&argv[1..])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        let mut problems = Vec::new();
        if output.status.success() != (case["exit_code"] == 0) {
            problems.push(format!("exit code {:?}", output.status.code()));
        }
        if let Some(message) = case["message"].as_str() {
            if !stderr.contains(message) {
                problems.push(format!("genuine message {message:?} not in native stderr"));
            }
        } else {
            let expected: BTreeMap<String, String> =
                serde_json::from_value(case["outputs"].clone()).unwrap();
            // What genuine materialized: the native disk cache hits of Java
            // compilations download every output (Build without the Bytes,
            // `build_c`), and an empty in-memory `.jdeps` of a cache hit
            // (genuine keeps it in memory, `build_b`).
            let mut actual = outputs(&ws);
            actual.retain(|path, _| expected.contains_key(path));
            if actual != expected {
                problems.push(format!("outputs differ:\n{expected:#?}\nvs\n{actual:#?}"));
            }
            let summary = stderr
                .lines()
                .find(|line| line.starts_with("INFO: ") && line.contains(" process"));
            let genuine = case["summary"].as_str();
            if disk_cache_hits(summary) != disk_cache_hits(genuine) {
                problems.push(format!("summary {summary:?}, genuine {genuine:?}"));
            }
            let actual = if log.exists() {
                spawns(&log)
            } else {
                Vec::new()
            };
            let expected = case["spawns"].as_array().map_or(&[][..], Vec::as_slice);
            if actual.len() != expected.len() {
                problems.push(format!(
                    "{} spawns, genuine {}",
                    actual.len(),
                    expected.len()
                ));
            }
            for (actual, expected) in actual.iter().zip(expected) {
                if actual != expected {
                    problems.push(format!("spawn differs:\n{expected:#}\nvs\n{actual:#}"));
                }
            }
        }
        if !problems.is_empty() {
            failures.push(format!(
                "{name} ({argv:?}): {}\n{stderr}",
                problems.join("\n")
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
