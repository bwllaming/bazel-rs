//! `transition.and_then` compositions (`config.exec().and_then(t)` and the
//! others) and `--experimental_propagate_custom_flag` /
//! `--experimental_exclude_defines_from_exec_config` (docs/CONFIGURATION.md,
//! "Composed transitions" and "Exec transition"). Every case replays the
//! genuine Bazel 9.3.1 capture tests/fixtures/exec_and_then/reference_receipt.json
//! (written by capture.py beside it): the exit code, the outputs by their
//! path below bazel-out (the configuration directories included), the
//! `cquery` output (configuration checksums as `(HASH)`: natively they are
//! the native ConfigIds, docs/CQUERY.md) and the messages of the stderr lines
//! matching the case's patterns.
#![allow(clippy::disallowed_methods)] // test harness: starts processes directly (clippy.toml)
include!("support/temp_root.rs");
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/exec_and_then")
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

/// A genuine stderr line without the event and context prefixes whose
/// native presentation differs (`ERROR: `, `Error in F: `, `DEBUG: <loc>: `
/// stays): the message both must print.
fn core(line: &str) -> &str {
    let mut rest = line.strip_prefix("ERROR: ").unwrap_or(line);
    if let Some(tail) = rest.strip_prefix("Error in ")
        && let Some(at) = tail.find(": ")
    {
        rest = &tail[at + 2..];
    }
    rest
}

/// Configuration checksums: `(hex)` and a transition's `-> hex, hex`.
fn hashes(text: &str) -> String {
    let parenthesized = fancy_regex::Regex::new(r"\((?:[0-9a-f]{7,64})\)").unwrap();
    let arrow = fancy_regex::Regex::new(r"^[0-9a-f]{7,64}(, [0-9a-f]{7,64})*$").unwrap();
    text.lines()
        .map(|line| {
            let line = parenthesized.replace_all(line, "(HASH)").into_owned();
            match line.rsplit_once(" -> ") {
                Some((left, right)) if arrow.is_match(right).unwrap() => {
                    let count = right.split(", ").count();
                    format!("{left} -> {}", vec!["HASH"; count].join(", "))
                }
                _ => line,
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The compared `cquery` output: a `deps()` query's configured targets of
/// the fixture's package `//t` as a sorted list (natively the order and the
/// platform's and allowlist's entries differ, docs/CQUERY.md, none of them
/// the composition's), a `--output=transitions` output as printed.
fn cquery_shown(text: &str, transitions: bool) -> Vec<String> {
    let text = hashes(text);
    if transitions {
        // Each node's edges in attribute order: natively the implicit
        // `$allowlist_function_transition` comes first, in genuine last
        // (the same on main for any Starlark transition, not this
        // branch's): the edge lines are compared sorted per node.
        let mut shown = Vec::new();
        let mut edges: Vec<String> = Vec::new();
        for line in text.lines() {
            if line.starts_with("  ") {
                edges.push(line.to_owned());
            } else {
                edges.sort();
                shown.append(&mut edges);
                shown.push(line.to_owned());
            }
        }
        edges.sort();
        shown.append(&mut edges);
        return shown;
    }
    let mut lines: Vec<String> = text
        .lines()
        .filter(|line| line.starts_with("//t:"))
        .map(str::to_owned)
        .collect();
    lines.sort();
    lines
}

/// Cases genuine 9.3.1 crashes on (exit 37, `VerifyException: No scope
/// info available for Starlark flag`): a Starlark transition composed with
/// an exec transition that reads or writes a Starlark build setting the
/// starting configuration does not set (with it set, `exec_flag_after_set`
/// and `exec_flag_before_set` succeed). bazel-rs fails them explicitly
/// (exit 1) with this message.
const CRASHES: &[&str] = &[
    "exec_flag_patch_crash",
    "writer_exec_crash",
    "exec_flag_after_kept_only",
    "exec_flag_before_unset",
];

/// A label option's conversion error (`While parsing option
/// --experimental_propagate_custom_flag=...`, genuine's text) exits 1
/// natively, 2 in genuine: the same for every label option on main
/// (`--platforms`, tests/fixtures/pre_platforms_flags), not this branch's.
const NATIVE_EXIT_ONE: &[&str] = &["propagate_invalid_label", "propagate_root_pattern"];
/// Cases genuine succeeds on that use a declared native gap (exit 1 with
/// this message): feature flag values below a rule transition composing
/// config_common.config_feature_flag_transition (the native configuration
/// has no feature flag values, docs/TEST_FLAGS.md; the same without the
/// composition).
const GAPS: &[(&str, &str)] = &[(
    "ff_composed_values",
    "config_common.config_feature_flag_transition(\"feature_flags\") with feature flag values in feature_flags",
)];
const CRASH_MESSAGE: &str = "genuine Bazel 9.3.1 cannot apply it (it crashes: VerifyException: No scope info available for Starlark flag)";

fn run(workspace: &Path, cache: &Path, case: &serde_json::Value) -> Output {
    run_with(workspace, cache, case, &[])
}

fn run_with(
    workspace: &Path,
    cache: &Path,
    case: &serde_json::Value,
    env: &[(&str, &str)],
) -> Output {
    let command = case["command"].as_str().unwrap();
    Command::new(env!("CARGO_BIN_EXE_bazel-rs"))
        .current_dir(workspace)
        .env_clear()
        .envs(env.iter().copied())
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", workspace.join("home"))
        .env("TMPDIR", workspace.join("tmp"))
        .env("BAZEL_RS_RESULT_LINES", "1")
        .env("BAZEL_RS_CACHE_GC", "off")
        .arg("--ignore_all_rc_files")
        .arg(format!("--cache-dir={}", cache.display()))
        .arg(command)
        .args(["--lockfile_mode=off", "--memory-limit=2048"])
        .args(strings(&case["flags"]))
        .args(strings(&case["targets"]))
        .output()
        .unwrap()
}

#[test]
fn compositions_and_propagation_match_genuine() {
    let reference: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(fixture().join("reference_receipt.json")).unwrap(),
    )
    .unwrap();
    let mut failures = Vec::new();
    // One workspace and cache for every case: the cases are independent
    // (each reads only its own result lines).
    let temp = tempfile::tempdir_in(test_temp::root()).unwrap();
    let cache = temp.path().join("cache");
    let workspace = temp.path().join("ws");
    copy(&fixture().join("workspace"), &workspace);
    for directory in ["home", "tmp"] {
        fs::create_dir(workspace.join(directory)).unwrap();
    }
    for (name, case) in reference["cases"].as_object().unwrap() {
        let output = run(&workspace, &cache, case);
        let ws = workspace.to_str().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout).replace(ws, "<WS>");
        let stderr = String::from_utf8_lossy(&output.stderr).replace(ws, "<WS>");
        let mut problems = Vec::new();
        let crash = CRASHES.contains(&name.as_str());
        let gap = GAPS
            .iter()
            .find(|(case, _)| case == name)
            .map(|(_, message)| *message);
        let exit = if let Some(message) = gap {
            assert_eq!(case["exit"], 0, "{name}");
            if !stderr.contains(message) {
                problems.push(format!("missing the declared gap {message:?}"));
            }
            Some(1)
        } else if crash {
            assert_eq!(case["exit"], 37, "{name}: genuine no longer crashes");
            Some(1)
        } else if NATIVE_EXIT_ONE.contains(&name.as_str()) {
            assert_eq!(case["exit"], 2, "{name}");
            Some(1)
        } else {
            case["exit"].as_i64().map(|code| code as i32)
        };
        if output.status.code() != exit {
            problems.push(format!(
                "exit {:?}, genuine {}",
                output.status.code(),
                case["exit"]
            ));
        }
        if crash {
            if !stderr.contains(CRASH_MESSAGE) {
                problems.push("missing the explicit failure".to_owned());
            }
        } else {
            for expected in case["stderr"].as_array().unwrap() {
                for line in strings(&expected["lines"]) {
                    // Traceback frames are printed in the interpreter's own
                    // layout natively, and a failed `.bzl` initialization
                    // as its traceback without genuine's `Skipping` and
                    // `error loading package` summary (as on main).
                    if line.starts_with('\t')
                        || line.starts_with("ERROR: Skipping '")
                        || line.starts_with("ERROR: error loading package '")
                    {
                        continue;
                    }
                    if !stderr.contains(core(&line)) {
                        problems.push(format!("missing {:?}", core(&line)));
                    }
                }
            }
        }
        match case["command"].as_str().unwrap() {
            "build" if gap.is_some() => {}
            "build" => {
                // `label\tpath` result lines: each output's path below bazel-out.
                let mut actual = BTreeMap::new();
                for line in stdout.lines() {
                    let Some((_, path)) = line.split_once('\t') else {
                        continue;
                    };
                    let path = path.replace("<WS>", ws);
                    let Ok(content) = fs::read_to_string(&path) else {
                        continue;
                    };
                    let Some((_, relative)) = path.split_once("bazel-out/") else {
                        continue;
                    };
                    actual.insert(relative.to_owned(), content);
                }
                let expected: BTreeMap<String, String> = case["outputs"]
                    .as_object()
                    .unwrap()
                    .iter()
                    .map(|(path, content)| (path.clone(), content.as_str().unwrap().to_owned()))
                    .collect();
                if actual != expected {
                    problems.push(format!("outputs {actual:#?}, genuine {expected:#?}"));
                }
            }
            "query" => {
                let genuine = case["stdout"].as_str().unwrap();
                if stdout != genuine {
                    problems.push(format!("stdout {stdout:?}, genuine {genuine:?}"));
                }
            }
            "cquery" => {
                let transitions = strings(&case["flags"])
                    .iter()
                    .any(|flag| flag == "--output=transitions");
                let genuine = cquery_shown(case["stdout"].as_str().unwrap(), transitions);
                let native = cquery_shown(&stdout, transitions);
                if native != genuine {
                    problems.push(format!("stdout {native:#?}, genuine {genuine:#?}"));
                }
            }
            _ => {}
        }
        if !problems.is_empty() {
            failures.push(format!("{name}: {}\n{stderr}", problems.join("; ")));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// The outputs of a `build` case (`label\tpath` result lines) by their
/// path below `bazel-out`.
fn built_outputs(stdout: &str) -> BTreeMap<String, String> {
    let mut actual = BTreeMap::new();
    for line in stdout.lines() {
        let Some((_, path)) = line.split_once('\t') else {
            continue;
        };
        let Ok(content) = fs::read_to_string(path) else {
            continue;
        };
        if let Some((_, relative)) = path.split_once("bazel-out/") {
            actual.insert(relative.to_owned(), content);
        }
    }
    actual
}

/// An exec configuration's output directory name comes from its baseline,
/// mapped with the host platform's flags (another platform's package, not
/// loaded yet): an evaluator attempt that stops at that lookup must not
/// intern the configuration under a name computed without them (the
/// registry keeps an identity's first name). Each seed of the restart hook
/// abandons other attempts (before the fix, seed 1 among others named it
/// `p-opt-exec`).
#[test]
fn exec_baseline_names_survive_evaluator_restarts() {
    let reference: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(fixture().join("reference_receipt.json")).unwrap(),
    )
    .unwrap();
    let case = &reference["cases"]["exec_other_platform_host_flags"];
    let expected: BTreeMap<String, String> = case["outputs"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(path, content)| (path.clone(), content.as_str().unwrap().to_owned()))
        .collect();
    assert!(expected.keys().all(|path| path.contains("-exec-ST-")));
    let temp = tempfile::tempdir_in(test_temp::root()).unwrap();
    let workspace = temp.path().join("ws");
    copy(&fixture().join("workspace"), &workspace);
    for directory in ["home", "tmp"] {
        fs::create_dir(workspace.join(directory)).unwrap();
    }
    for seed in 1..=8 {
        let cache = temp.path().join(format!("cache-{seed}"));
        let seed = seed.to_string();
        let output = run_with(
            &workspace,
            &cache,
            case,
            &[("BAZEL_RS_EVAL_RESTARTS", &seed)],
        );
        assert!(
            output.status.success(),
            "seed {seed}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            built_outputs(&String::from_utf8_lossy(&output.stdout)),
            expected,
            "seed {seed}"
        );
    }
}
