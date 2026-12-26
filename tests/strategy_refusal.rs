//! B104 (docs/SANDBOX.md "Strategy plumbing"): an explicitly requested
//! sandbox strategy refuses the spawns that may not be sandboxed, pinned by
//! a genuine capture (tests/fixtures/strategy_refusal: capture.py,
//! reference_receipt.json).
//!
//! Genuine's sandbox runners execute only spawns that may be sandboxed
//! (AbstractSandboxSpawnRunner.canExec = Spawns.mayBeSandboxed): with
//! `--spawn_strategy=processwrapper-sandbox` (or `--strategy=M=` /
//! `--genrule_strategy=` naming it) and nothing after it, a `no-sandbox`,
//! `local` or `local = True` spawn fails with SpawnStrategyResolver's
//! "cannot be executed with any of the available strategies" error, listing
//! the strategies as they print themselves (`sandboxed` is the strategy it
//! resolves to on the host). The failure is an action failure: `ERROR:
//! LOCATION: DESCRIPTION failed: MESSAGE`, `Target //x failed to build`,
//! the action counted as internal, exit 1; a test action that cannot run
//! fails its test to build. bazel-rs ran such spawns under
//! processwrapper-sandbox.
//!
//! Every row of the receipt is replayed on a fresh cache and compared: the
//! exit code, stdout and stderr's lines that do not depend on timing or
//! loading, and for the rows with a build event file the failure-bearing
//! events (ActionExecuted, TargetComplete and BuildFinished: exit codes and
//! failure details, the Spawn code NO_USABLE_STRATEGY_FOUND). Normalized:
//! `INFO: Found N targets...`, which genuine's merged analysis and
//! execution prints after the actions or, when an action fails first, not
//! at all (declared, docs/PROGRESS.md); and the order of the action
//! failures of a `--keep_going` build (concurrent in both). The bare
//! `FAILED: ` line both print after a failed build with a build event file
//! is compared (docs/BEP.md "The completion bar": part of the plain progress
//! lines, which this test turns on).
//!
//! B104 review: a test's tags enter its strategy selection only as legal
//! execution-info keys (TestTargetProperties.getExecutionInfo), so a test
//! tagged `nosandbox` runs sandboxed under the default strategy and under
//! an explicit `processwrapper-sandbox`; one tagged `no-sandbox` runs
//! `local` by default and is refused under `processwrapper-sandbox`.
#![allow(clippy::disallowed_methods)] // test harness: starts processes directly (clippy.toml)

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
include!("support/explicit_modules.rs");

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/strategy_refusal")
}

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

/// capture.py's `console`: the lines kept, the workspace as `<WS>`, test
/// times as `<T>`.
fn console(text: &str, ws: &str) -> Vec<String> {
    const KEEP: &[&str] = &[
        "ERROR: ",
        "FAILED: ",
        "INFO: Build ",
        "INFO: Found ",
        "Target //",
        "  bazel-bin/",
        "//:",
        "Executed ",
        "There were tests",
        "Couldn't start",
        "Use --verbose_failures",
    ];
    let processes = |line: &str| {
        line.strip_prefix("INFO: ")
            .and_then(|rest| rest.split_once(" process"))
            .is_some_and(|(count, _)| {
                !count.is_empty() && count.bytes().all(|b| b.is_ascii_digit())
            })
    };
    text.lines()
        .map(|line| line.replace(ws, "<WS>"))
        .filter(|line| KEEP.iter().any(|prefix| line.starts_with(prefix)) || processes(line))
        .map(|line| {
            // ` in 0.1s` at the end of a test summary line.
            if let Some((head, time)) = line.rsplit_once(" in ")
                && let Some(seconds) = time.strip_suffix('s')
                && seconds.split_once('.').is_some_and(|(whole, fraction)| {
                    !whole.is_empty()
                        && !fraction.is_empty()
                        && whole
                            .bytes()
                            .chain(fraction.bytes())
                            .all(|b| b.is_ascii_digit())
                })
            {
                format!("{head} in <T>s")
            } else {
                line
            }
        })
        .collect()
}

/// The declared normalization (see the module): no `INFO: Found` line, the
/// located `ERROR:` lines (action failures) sorted in their places.
fn normalized(lines: &[String]) -> Vec<String> {
    let mut lines: Vec<String> = lines
        .iter()
        .filter(|line| !line.starts_with("INFO: Found "))
        .cloned()
        .collect();
    let located: Vec<usize> = (0..lines.len())
        .filter(|&index| lines[index].starts_with("ERROR: <WS>/"))
        .collect();
    let mut sorted: Vec<String> = located.iter().map(|&index| lines[index].clone()).collect();
    sorted.sort();
    for (index, line) in located.into_iter().zip(sorted) {
        lines[index] = line;
    }
    lines
}

/// capture.py's `bep_events`: the failure-bearing events of a build event
/// JSON file.
fn bep_events(path: &Path) -> serde_json::Value {
    let mut events = Vec::new();
    for line in fs::read_to_string(path).unwrap().lines() {
        let event: serde_json::Value = serde_json::from_str(line).unwrap();
        if let Some(action) = event.get("action") {
            events.push(serde_json::json!({
                "event": "action",
                "label": action.get("label"),
                "type": action.get("type"),
                "exitCode": action.get("exitCode"),
                "failureDetail": action.get("failureDetail"),
            }));
        } else if let Some(completed) = event.get("completed") {
            events.push(serde_json::json!({
                "event": "completed",
                "label": event["id"]["targetCompleted"]["label"],
                "success": completed.get("success").cloned().unwrap_or(serde_json::json!(false)),
                "failureDetail": completed.get("failureDetail"),
            }));
        } else if let Some(finished) = event.get("finished") {
            events.push(serde_json::json!({
                "event": "finished",
                "exitCode": finished.get("exitCode"),
                "failureDetail": finished.get("failureDetail"),
            }));
        }
    }
    serde_json::Value::Array(events)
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
fn explicit_sandbox_strategies_refuse_unsandboxable_spawns_like_genuine() {
    let receipt: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(fixture_dir().join("reference_receipt.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(receipt["reference"], "bazel 9.3.1");
    let scratch = Scratch(
        tempfile::Builder::new()
            .prefix("strategy-refusal-")
            .tempdir_in(crate::test_temp::root())
            .unwrap(),
    );
    let ws = scratch.0.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    for entry in fs::read_dir(fixture_dir().join("workspace")).unwrap() {
        let entry = entry.unwrap();
        fs::copy(entry.path(), ws.join(entry.file_name())).unwrap();
    }
    let rows = receipt["rows"].as_object().unwrap();
    assert!(rows.len() >= 20, "{} rows", rows.len());
    let mut mismatches = Vec::new();
    for (name, row) in rows {
        let argv = strings(&row["argv"]);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let cache = scratch.0.path().join("cases").join(name);
        let bep = scratch.0.path().join("bep").join(format!("{name}.json"));
        let mut argv = with_explicit_modules(&argv);
        let bep_flag = format!("--build_event_json_file={}", bep.display());
        if row.get("bep").is_some() {
            fs::create_dir_all(bep.parent().unwrap()).unwrap();
            argv.insert(2, &bep_flag);
        }
        let output = Command::new(TIMEOUT)
            .args(["--kill-after=5s", "300s", env!("CARGO_BIN_EXE_bazel-rs")])
            .args([
                "--ignore_all_rc_files",
                &format!("--cache-dir={}", cache.display()),
            ])
            .args(&argv)
            .current_dir(&ws)
            .env("PATH", "/usr/bin:/bin")
            // Genuine's console only: no native result lines; the plain
            // progress lines on (the kept lines never include them, but the
            // completion bar after a failed build with a build event file
            // is one).
            .env_remove("BAZEL_RS_RESULT_LINES")
            .env_remove("BAZEL_RS_PROGRESS")
            .output()
            .unwrap();
        assert_ne!(output.status.code(), Some(124), "{name}: CLI timed out");
        let ws_text = ws.display().to_string();
        let stdout = console(&String::from_utf8_lossy(&output.stdout), &ws_text);
        let stderr = console(&String::from_utf8_lossy(&output.stderr), &ws_text);
        let expected_code = row["exit_code"].as_i64().unwrap();
        let expected_stdout = strings(&row["stdout"]);
        let expected_stderr = strings(&row["stderr"]);
        if let Some(events) = row.get("bep") {
            let native = bep_events(&bep);
            if &native != events {
                mismatches.push(format!(
                    "{name}: build events {native:#}\ngenuine {events:#}"
                ));
            }
        }
        if i64::from(output.status.code().unwrap_or(-1)) != expected_code
            || normalized(&stdout) != normalized(&expected_stdout)
            || normalized(&stderr) != normalized(&expected_stderr)
        {
            mismatches.push(format!(
                "{name} {argv:?}: exit {:?} (genuine {expected_code})\nstdout {stdout:#?}\n\
                 genuine {expected_stdout:#?}\nstderr {stderr:#?}\ngenuine {expected_stderr:#?}\n\
                 full stderr:\n{}",
                output.status.code(),
                String::from_utf8_lossy(&output.stderr)
            ));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n\n"));
}
