//! B106 (docs/PROGRESS.md "Failed builds"): a `build`, `test`, `run` or
//! `cquery` whose target pattern phase or analysis fails without
//! `--keep_going` ends like genuine Bazel 9.3.1 — its events, the closing
//! summary and the command's tail — instead of native's fatal `bazel-rs:
//! <error>` report; pinned by a genuine capture (tests/fixtures/
//! fatal_console: capture.py, reference_receipt.json).
//!
//! Genuine reports the failure through its events (`ERROR: LOCATION:
//! MESSAGE` per root cause, the loading phase's `WARNING: Target pattern
//! parsing failed.` and `ERROR: Skipping 'P': MESSAGE`, a rule error's
//! `LOCATION: Analysis of target 'L' (config: C) failed`,
//! SkyframeErrorProcessor's `Analysis of target 'L' failed; build aborted[:
//! Analysis failed]`), then BuildSummaryStatsModule's `INFO: N processes.`,
//! `ERROR: Build did NOT complete successfully` (with the completion bar of
//! a build event file) and the command's tail (`test`: `Couldn't start the
//! build. Unable to run tests` / `No test targets were found, yet testing
//! was requested`; `run`: `Build failed. Not running target`), exit 1 (`run`
//! of a target that cannot run: 2). A missing source file fails the action
//! that reads it (`Target L failed to build`, `LOCATION DESCRIPTION failed:
//! 1 input file(s) do not exist`); `--nobuild` reads no input.
//!
//! Every row of the receipt runs on a fresh cache with the plain progress
//! lines on (no terminal), the built-in module profile and the offline
//! registry (as genuine's default), and is compared per its [`Mode`]:
//! stdout and stderr without the lines that depend on timing, loading or
//! the host (capture.py's `console`), without empty lines (the plain
//! progress lines' Skymeld empty lines follow each `Analyzing:` line: their
//! number follows the analysis's duration), with the configuration ids
//! normalized (native's are its own ConfigIds, docs/CQUERY.md), the
//! attributes of `--color=yes` stripped (native colors no event line
//! without a terminal: declared), the exit code, and the build events that
//! tell how the command ended (capture.py's `bep_events`) without the
//! root-cause ids genuine aborts (`configuredLabel`, `unconfiguredLabel`:
//! declared). In every row native's stderr has no fatal `bazel-rs: ` line.
#![allow(clippy::disallowed_methods)] // test harness: starts processes directly (clippy.toml)

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
include!("support/explicit_modules.rs");
include!("support/module_archives.rs");

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fatal_console")
}

/// How a row is compared (the module documentation; the declared
/// differences in docs/PROGRESS.md "Failed builds").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// stderr, stdout, exit code and the build events.
    Full,
    /// stderr, stdout and exit code; of the build events BuildFinished's
    /// exit code (a `--keep_going` pattern failure's Pattern event, the
    /// TargetConfigured/TargetComplete events of missing inputs: declared).
    Console,
    /// stdout, exit code and stderr from the first line starting with the
    /// prefix on (the error's own text differs: a Starlark traceback's
    /// format, a syntax error's, a package with errors).
    From(&'static str),
    /// stdout, exit code and stderr without the `INFO: N processes` line
    /// (genuine's internal actions that ran before the failure interrupted
    /// them; the internal count of a runfiles tree).
    WithoutProcesses,
    /// stdout and exit code (a successful command's console, unchanged:
    /// genuine runs the workspace status action of an empty build and
    /// prints `cquery`'s build summary).
    ExitOnly,
    /// Not compared: `cquery --keep_going` is unsupported natively.
    Unsupported,
}

/// The abort message of an analysis failure.
const ABORT: &str = "ERROR: Analysis of target '";
/// The build summary's process line.
const PROCESSES: &str = "INFO: ";
/// A `--keep_going` analysis failure's warning.
const WARNING_KG: &str = "WARNING: errors encountered while analyzing target";

/// The rows not compared [`Mode::Full`].
const MODES: &[(&str, Mode)] = &[
    // Syntax errors: starlark-rust's parse error text, and the package with
    // errors whose pattern reports `no such target` (docs/KEEP_GOING.md).
    ("build_syntax", Mode::From(PROCESSES)),
    ("build_syntax_kg", Mode::From(PROCESSES)),
    ("nobuild_syntax", Mode::From(PROCESSES)),
    ("test_syntax", Mode::From(PROCESSES)),
    ("run_syntax", Mode::From(PROCESSES)),
    ("cquery_syntax", Mode::From(PROCESSES)),
    ("color_syntax", Mode::From(PROCESSES)),
    // A macro's fail(): starlark-rust's traceback, the package with errors.
    ("build_macro_fail", Mode::From(PROCESSES)),
    ("build_macro_fail_kg", Mode::From(PROCESSES)),
    ("nobuild_macro_fail", Mode::From(PROCESSES)),
    ("test_macro_fail", Mode::From(PROCESSES)),
    // A rule implementation's fail(): starlark-rust's traceback (and so no
    // ConfiguredValueCreationException event).
    ("build_impl_fail", Mode::From(ABORT)),
    ("nobuild_impl_fail", Mode::From(ABORT)),
    ("test_impl_fail", Mode::From(ABORT)),
    ("test_nobuild_impl_fail", Mode::From(ABORT)),
    ("run_impl_fail", Mode::From(ABORT)),
    ("cquery_impl_fail", Mode::From(ABORT)),
    ("color_impl_fail", Mode::From(ABORT)),
    ("build_impl_fail_kg", Mode::From(WARNING_KG)),
    ("test_impl_fail_kg", Mode::From(WARNING_KG)),
    ("run_impl_fail_kg", Mode::From(WARNING_KG)),
    // `test`'s determineTests: genuine's Skyframe printed no `Skipping` here
    // (native prints it, as genuine's other `test` captures do).
    ("test_unknown_target", Mode::From(PROCESSES)),
    ("test_missing_src", Mode::WithoutProcesses),
    ("run_missing_src", Mode::WithoutProcesses),
    ("test_missing_src_kg", Mode::WithoutProcesses),
    // Two requested targets: no `Target L failed to build` past the
    // --show_result budget; the other test NO STATUS (genuine's process
    // count varies with what ran before the failure: 9 or 10).
    ("test_missing_src_two", Mode::WithoutProcesses),
    // The traceback's text; and genuine's Skymeld was still analyzing the
    // other test (native counts every other requested target finished: its
    // `Target L failed to build` before the abort message, its
    // TargetConfigured).
    ("test_two_impl_fail", Mode::From(ABORT)),
    ("build_rel_missing_src", Mode::Console),
    ("build_missing_bzl_kg", Mode::Console),
    ("build_unknown_target_kg", Mode::Console),
    ("build_missing_src", Mode::Console),
    ("color_missing_src", Mode::Console),
    ("build_missing_src_kg", Mode::Console),
    ("build_no_match", Mode::ExitOnly),
    ("build_no_match_kg", Mode::ExitOnly),
    ("build_no_match_all", Mode::ExitOnly),
    ("build_no_match_all_kg", Mode::ExitOnly),
    ("cquery_incompatible", Mode::ExitOnly),
    ("cquery_syntax_kg", Mode::Unsupported),
    ("cquery_impl_fail_kg", Mode::Unsupported),
    // A label twice after a select(): genuine's package error, native's
    // analysis error of the target.
    ("build_select_duplicate", Mode::ExitOnly),
    // A missing `--platforms` target: genuine's InvalidConfigurationException
    // (exit 2); native keeps its fatal report (exit 1).
    ("build_bad_platform", Mode::Unsupported),
];

fn mode(name: &str) -> Mode {
    MODES
        .iter()
        .find(|(row, _)| *row == name)
        .map_or(Mode::Full, |(_, mode)| *mode)
}

/// A scratch directory holding the workspaces and the caches.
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

/// `(HEX)` configuration ids of 6, 7 or 64 hex digits and `(config: HEX)`
/// as `(CONFIG)` / `(config: CONFIG)`, and a select() error's
/// `configuration identifier HEX` and `bazel config HEX` as `CONFIG`.
fn normalize_config_ids(line: &str) -> String {
    let mut line = line.to_owned();
    for lead in ["configuration identifier ", "bazel config "] {
        if let Some(at) = line.find(lead) {
            let start = at + lead.len();
            let digits = line[start..]
                .bytes()
                .take_while(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
                .count();
            if digits >= 6 {
                line.replace_range(start..start + digits, "CONFIG");
            }
        }
    }
    let line = line.as_str();
    let mut out = String::new();
    let mut rest = line;
    while let Some(open) = rest.find('(') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let (prefix, body) = match after.strip_prefix("config: ") {
            Some(body) => ("config: ", body),
            None => ("", after),
        };
        let digits = body
            .bytes()
            .take_while(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
            .count();
        if body[digits..].starts_with(')')
            && (matches!(digits, 6 | 7 | 64) || (!prefix.is_empty() && digits > 0))
        {
            out.push('(');
            out.push_str(prefix);
            out.push_str("CONFIG)");
            rest = &body[digits + 1..];
        } else {
            out.push('(');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// capture.py's `console` (its DROP prefixes, ` in N.Ns` as ` in <T>s`),
/// then the comparison's normalization: no empty lines, no native notes, no
/// UiStateTracker `currently loading:` detail, attributes stripped, the
/// configuration ids normalized.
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
        "    currently loading: ",
    ];
    let progress = |line: &str| {
        line.strip_prefix('[')
            .and_then(|rest| rest.split_once(" / "))
            .is_some_and(|(done, _)| !done.is_empty() && done.bytes().all(|b| b.is_ascii_digit()))
    };
    text.lines()
        .map(|line| strip_attributes(&line.replace(ws, "<WS>").replace(scratch, "<S>")))
        .filter(|line| {
            !line.is_empty()
                && !DROP.iter().any(|prefix| line.starts_with(prefix))
                && !progress(line)
        })
        .map(|line| {
            let line = match line.split_once(" in ") {
                Some((head, rest))
                    if rest
                        .split_once('s')
                        .is_some_and(|(seconds, _)| seconds.parse::<f64>().is_ok()) =>
                {
                    let (_, tail) = rest.split_once('s').unwrap();
                    format!("{head} in <T>s{tail}")
                }
                _ => line,
            };
            normalize_config_ids(&line)
        })
        .collect()
}

/// An event id as capture.py's `id_text`: `kind` or `kind LABEL`, a pattern
/// as `pattern P...`.
fn id_text(id: &serde_json::Value) -> String {
    let (kind, body) = id.as_object().unwrap().iter().next().unwrap();
    if kind == "pattern" || kind == "patternSkipped" {
        let patterns: Vec<&str> = body["pattern"]
            .as_array()
            .map(|items| items.iter().map(|item| item.as_str().unwrap()).collect())
            .unwrap_or_default();
        return format!("{kind} {}", patterns.join(" "));
    }
    match body.get("label").and_then(serde_json::Value::as_str) {
        Some(label) => format!("{kind} {label}"),
        None => kind.clone(),
    }
}

/// capture.py's `bep_events` of a build event JSON file, as the
/// comparison's projection: each event as sorted JSON text, the root-cause
/// ids genuine aborts left out, hex ids normalized, sorted (the order of
/// concurrent events is no contract).
fn bep_events(text: &str) -> Vec<String> {
    let mut events = Vec::new();
    for line in text.lines() {
        let event: serde_json::Value = serde_json::from_str(line).unwrap();
        let ident = id_text(&event["id"]);
        let get =
            |value: &serde_json::Value, key: &str| value.get(key).cloned().unwrap_or_default();
        let summary = if let Some(aborted) = event.get("aborted") {
            if ident.starts_with("configuredLabel ") || ident.starts_with("unconfiguredLabel ") {
                continue;
            }
            serde_json::json!({"aborted": ident, "reason": get(aborted, "reason"),
                "description": get(aborted, "description")})
        } else if event.get("expanded").is_some() {
            serde_json::json!({"expanded": ident})
        } else if event.get("configured").is_some() {
            serde_json::json!({"configured": ident})
        } else if let Some(completed) = event.get("completed") {
            serde_json::json!({"completed": ident,
                "success": completed.get("success").cloned().unwrap_or(serde_json::json!(false)),
                "failureDetail": get(completed, "failureDetail")})
        } else if let Some(action) = event.get("action") {
            serde_json::json!({"action": get(action, "label"), "type": get(action, "type"),
                "exitCode": get(action, "exitCode"), "failureDetail": get(action, "failureDetail")})
        } else if let Some(summary) = event.get("testSummary") {
            serde_json::json!({"testSummary": ident, "status": get(summary, "overallStatus")})
        } else if let Some(finished) = event.get("finished") {
            serde_json::json!({"finished": get(finished, "exitCode"),
                "failureDetail": get(finished, "failureDetail")})
        } else {
            continue;
        };
        events.push(normalize_hex(&summary.to_string()));
    }
    events.sort();
    events
}

/// The receipt's `bep` projection (capture.py's summaries) like
/// [`bep_events`]'.
fn receipt_events(value: &serde_json::Value) -> Option<Vec<String>> {
    let mut events: Vec<String> = value
        .as_array()?
        .iter()
        .filter(|event| {
            !event
                .get("aborted")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|id| {
                    id.starts_with("configuredLabel ") || id.starts_with("unconfiguredLabel ")
                })
        })
        .map(|event| {
            // Missing keys as null, like the native projection's.
            let mut event = event.clone();
            let keys: &[&str] = if event.get("aborted").is_some() {
                &["reason", "description"]
            } else if event.get("completed").is_some() || event.get("finished").is_some() {
                &["failureDetail"]
            } else {
                &[]
            };
            for key in keys {
                if event.get(*key).is_none() {
                    event[*key] = serde_json::Value::Null;
                }
            }
            normalize_hex(&event.to_string())
        })
        .collect();
    events.sort();
    Some(events)
}

/// Hex runs of 6..=64 digits as `H` (configuration ids in descriptions).
fn normalize_hex(text: &str) -> String {
    let mut out = String::new();
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut String| {
        let boundary =
            run.len() >= 6 && run.len() <= 64 && run.bytes().any(|byte| byte.is_ascii_digit());
        if boundary {
            out.push('H');
        } else {
            out.push_str(run);
        }
        run.clear();
    };
    for c in text.chars() {
        if c.is_ascii_digit() || ('a'..='f').contains(&c) {
            run.push(c);
        } else {
            if !run.is_empty() && (c.is_alphanumeric() || c == '_') {
                // Part of a word: not an id.
                out.push_str(&run);
                run.clear();
                out.push(c);
                continue;
            }
            flush(&mut run, &mut out);
            out.push(c);
        }
    }
    flush(&mut run, &mut out);
    out
}

fn strings(value: &serde_json::Value) -> Vec<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|line| line.as_str().unwrap().to_owned())
        .collect()
}

/// The receipt's console lines normalized like native's ([`console`]).
fn receipt_console(value: &serde_json::Value) -> Vec<String> {
    console(&strings(value).join("\n"), "<WS>", "<S>")
}

/// `lines` from the first one starting with `prefix` on (empty without).
fn from(lines: &[String], prefix: &str) -> Vec<String> {
    match lines.iter().position(|line| line.starts_with(prefix)) {
        Some(index) => lines[index..].to_vec(),
        None => Vec::new(),
    }
}

#[test]
fn failures_before_execution_print_like_genuine() {
    let receipt: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(fixture_dir().join("reference_receipt.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(receipt["reference"], "bazel 9.3.1");
    let rows: Vec<(String, serde_json::Value)> = receipt["rows"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(name, row)| (name.clone(), row.clone()))
        .collect();
    assert_eq!(rows.len(), 92);
    for (name, _) in MODES {
        assert!(
            rows.iter().any(|(row, _)| row == name),
            "{name}: no such row"
        );
    }
    let scratch = Scratch(
        tempfile::Builder::new()
            .prefix("fatal-console-")
            .tempdir_in(crate::test_temp::root())
            .unwrap(),
    );
    let scratch_text = scratch.0.path().display().to_string();
    let registry = builtin_registry_flag();
    let mismatches = Mutex::new(Vec::new());
    let next = std::sync::atomic::AtomicUsize::new(0);
    // Four rows at a time, each worker with its own copy of the workspace
    // (the convenience symlinks are the workspace's).
    std::thread::scope(|scope| {
        for worker in 0..4 {
            let (rows, next, mismatches) = (&rows, &next, &mismatches);
            let (scratch, scratch_text, registry) = (&scratch, &scratch_text, &registry);
            scope.spawn(move || {
                let ws = scratch.0.path().join(format!("ws{worker}"));
                copy_dir(&fixture_dir().join("workspace"), &ws);
                let ws_text = ws.display().to_string();
                loop {
                    let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some((name, row)) = rows.get(index) else {
                        break;
                    };
                    let mode = mode(name);
                    if mode == Mode::Unsupported {
                        continue;
                    }
                    if let Some(mismatch) = replay(
                        name,
                        row,
                        mode,
                        &ws,
                        &ws_text,
                        scratch.0.path(),
                        scratch_text,
                        registry,
                    ) {
                        mismatches.lock().unwrap().push(mismatch);
                    }
                }
            });
        }
    });
    let mismatches = mismatches.into_inner().unwrap();
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n\n"));
}

/// One row natively, compared per `mode`: the mismatch, if any.
#[allow(clippy::too_many_arguments)]
fn replay(
    name: &str,
    row: &serde_json::Value,
    mode: Mode,
    ws: &Path,
    ws_text: &str,
    scratch: &Path,
    scratch_text: &str,
    registry: &str,
) -> Option<String> {
    let argv = strings(&row["argv"]);
    let command = argv[0].as_str();
    let cache = scratch.join("cases").join(name);
    let bep = scratch.join("bep").join(format!("{name}.json"));
    fs::create_dir_all(bep.parent().unwrap()).unwrap();
    let mut args: Vec<String> = vec![
        "--ignore_all_rc_files".to_owned(),
        format!("--cache-dir={}", cache.display()),
        command.to_owned(),
        "--experimental-builtin-modules".to_owned(),
        registry.to_owned(),
        "--curses=no".to_owned(),
    ];
    // (Native `cquery` writes no build event files.)
    if command != "cquery" {
        args.push(format!("--build_event_json_file={}", bep.display()));
    }
    args.extend(argv[1..].iter().cloned());
    let output = Command::new(TIMEOUT)
        .args(["--kill-after=5s", "300s", env!("CARGO_BIN_EXE_bazel-rs")])
        .args(&args)
        .current_dir(ws)
        .env("PATH", "/usr/bin:/bin")
        // Genuine's console: the plain progress lines on, no native result
        // lines.
        .env_remove("BAZEL_RS_PROGRESS")
        .env_remove("BAZEL_RS_RESULT_LINES")
        .env_remove("CI")
        .seeded_archives()
        .output()
        .unwrap();
    assert_ne!(output.status.code(), Some(124), "{name}: CLI timed out");
    let raw_stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let stdout = console(
        &String::from_utf8_lossy(&output.stdout),
        ws_text,
        scratch_text,
    );
    let stderr = console(&raw_stderr, ws_text, scratch_text);
    let code = i64::from(output.status.code().unwrap_or(-1));
    let expected_code = row["exit_code"].as_i64().unwrap();
    let expected_stdout = receipt_console(&row["stdout"]);
    let expected_stderr = receipt_console(&row["stderr"]);
    let mut problems = Vec::new();
    if code != expected_code {
        problems.push(format!("exit {code}, genuine {expected_code}"));
    }
    if stdout != expected_stdout {
        problems.push(format!("stdout {stdout:#?}\ngenuine {expected_stdout:#?}"));
    }
    // Never native's fatal report (its notes aside).
    if let Some(fatal) = raw_stderr.lines().find(|line| {
        line.starts_with("bazel-rs: ")
            && !line.starts_with("bazel-rs: memory limit defaulted")
            && !line.starts_with("bazel-rs: peak RSS")
    }) {
        problems.push(format!("fatal report: {fatal}"));
    }
    let (native, genuine) = match mode {
        Mode::Full | Mode::Console => (stderr.clone(), expected_stderr.clone()),
        Mode::From(prefix) => (from(&stderr, prefix), from(&expected_stderr, prefix)),
        Mode::WithoutProcesses => {
            let without = |lines: &[String]| -> Vec<String> {
                lines
                    .iter()
                    .filter(|line| !(line.starts_with("INFO: ") && line.contains(" process")))
                    .cloned()
                    .collect()
            };
            (without(&stderr), without(&expected_stderr))
        }
        Mode::ExitOnly | Mode::Unsupported => (Vec::new(), Vec::new()),
    };
    if native != genuine || (matches!(mode, Mode::From(_)) && native.is_empty()) {
        problems.push(format!("stderr {native:#?}\ngenuine {genuine:#?}"));
    }
    if let Some(expected) = receipt_events(&row["bep"]) {
        let text = fs::read_to_string(&bep)
            .unwrap_or_default()
            .replace(ws_text, "<WS>")
            .replace(scratch_text, "<S>");
        let events = bep_events(&text);
        if mode == Mode::Full {
            if events != expected {
                problems.push(format!("build events {events:#?}\ngenuine {expected:#?}"));
            }
        } else if mode != Mode::ExitOnly {
            let finished = |events: &[String]| -> Vec<String> {
                events
                    .iter()
                    .filter(|event| {
                        event.starts_with("{\"failureDetail\"") || event.contains("\"finished\"")
                    })
                    .map(|event| {
                        let value: serde_json::Value = serde_json::from_str(event).unwrap();
                        value["finished"].to_string()
                    })
                    .collect()
            };
            if finished(&events) != finished(&expected) {
                problems.push(format!(
                    "BuildFinished {:?}, genuine {:?}",
                    finished(&events),
                    finished(&expected)
                ));
            }
        }
    }
    if problems.is_empty() {
        return None;
    }
    Some(format!(
        "{name} {argv:?} ({mode:?}):\n{}\nfull stderr:\n{raw_stderr}",
        problems.join("\n")
    ))
}
