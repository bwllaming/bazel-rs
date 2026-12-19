//! The `--[no]autodetect_server_javabase` startup option (docs/BAZELRC.md,
//! "Server JVM options"): genuine Bazel 9.3.1 always runs its server on the
//! bundled JDK, so the option's one console effect is the client's
//! `WARNING: Ignoring JAVA_HOME, because it must point to a JDK, not a JRE.`,
//! which only autodetection prints. Each case of
//! tests/fixtures/startup_javabase/reference_receipt.json (captured from
//! genuine by its capture.py) is replayed natively in the receipt's order, in
//! one workspace with one cache, and the consoles are compared line by line
//! after dropping what differs by design (as tests/startup_batch.rs does).
#![allow(clippy::disallowed_methods)] // test harness: starts processes directly (clippy.toml)

use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
include!("support/explicit_modules.rs");

const JVM_WARNING: &str = "OpenJDK 64-Bit Server VM warning: Options -Xverify:none and -noverify were deprecated in JDK 13 and will likely be removed in a future release.";
const JAVA_HOME_WARNING: &str =
    "WARNING: Ignoring JAVA_HOME, because it must point to a JDK, not a JRE.";

/// Lines that differ by design: the progress display, the analysis counts
/// (genuine loads its built-in modules' packages; this test runs the
/// explicit-module profile), the elapsed time, the client's lifecycle
/// messages, which the native client never prints (docs/STARTUP_QUIET.md,
/// docs/BAZELRC.md "Batch mode": a server restart's warning and its
/// `  - Only in …` lines among them), the client's debug log that a fatal
/// option error dumps (`[INFO <time> <location>] …`), and native notes.
const DROPPED: &[&str] = &[
    "Computing main repo mapping",
    "Loading:",
    "Analyzing:",
    "INFO: Analyzed target",
    "INFO: Elapsed time",
    "Extracting Bazel installation",
    "Starting local Bazel server",
    "WARNING: Running Bazel server needs to be killed",
    "  - Only in old server: ",
    "  - Only in new server: ",
    "[INFO ",
    // The native default memory cap's announcement.
    "bazel-rs: memory limit defaulted to ",
];

/// Cases whose native console differs from genuine's by one documented
/// line, `true` when only bazel-rs prints it (docs/BAZELRC.md, "Server JVM
/// options"): `version` answers before the rc files are read, so a `startup`
/// rc line's `--noautodetect_server_javabase` does not reach its JAVA_HOME
/// check (like `startup --batch`, "Batch mode"); and a server-mode
/// `shutdown` checks JAVA_HOME only when a server runs, which natively never
/// does (genuine prints nothing without one: `no_server_shutdown_java_home_jre`).
const LINE_DIFFERENCES: &[(&str, &str, bool)] = &[
    (
        "batch_java_home_jre_rc_noautodetect_version",
        JAVA_HOME_WARNING,
        true,
    ),
    ("server_shutdown_java_home_jre", JAVA_HOME_WARNING, false),
];

fn receipt() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/startup_javabase/reference_receipt.json");
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item.as_str().unwrap().to_owned())
        .collect()
}

/// Whether the case runs in batch mode: the last `--[no]batch` of the rc
/// file's `startup` lines and the command line.
fn batch(case: &Value) -> bool {
    let rc = case["rc"].as_str().unwrap_or_default();
    let mut args: Vec<String> = rc
        .lines()
        .filter_map(|line| line.strip_prefix("startup "))
        .flat_map(|rest| rest.split_whitespace().map(str::to_owned))
        .collect();
    args.extend(strings(&case["startup"]));
    args.iter().fold(false, |batch, arg| match arg.as_str() {
        "--batch" => true,
        "--nobatch" => false,
        _ => batch,
    })
}

/// The compared console lines (tests/startup_batch.rs `console`): errors are
/// `ERROR: …` in genuine's server and `[FATAL <time> <location>] …` in its
/// client, `bazel-rs: …` natively; a warm genuine server's process summary
/// is not compared.
fn console(text: &str, ws: &Path, server: bool) -> Vec<String> {
    let text = text.replace(&ws.display().to_string(), "<WS>");
    text.lines()
        .filter(|line| !line.trim().is_empty() && !DROPPED.iter().any(|p| line.starts_with(p)))
        .filter(|line| {
            !(server
                && line.starts_with("INFO: ")
                && line
                    .split(' ')
                    .nth(2)
                    .is_some_and(|w| w.starts_with("process")))
        })
        .map(|line| {
            if let Some(rest) = line.strip_prefix("bazel-rs: ") {
                return format!("ERROR: {rest}");
            }
            if let Some(rest) = line.strip_prefix("[FATAL ") {
                let (_, message) = rest.split_once("] ").unwrap();
                return format!("ERROR: {message}");
            }
            line.to_owned()
        })
        .collect()
}

fn temp(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(test_temp::root())
        .unwrap()
}

#[test]
fn javabase_consoles_match_genuine() {
    let receipt = receipt();
    let scratch_dir = temp("startup-javabase-");
    let scratch = scratch_dir.path().to_path_buf();
    let ws = scratch.join("ws");
    fs::create_dir(&ws).unwrap();
    for (name, content) in receipt["workspace"].as_object().unwrap() {
        fs::write(ws.join(name), content.as_str().unwrap()).unwrap();
    }
    // <SCRATCH>/jdk: a JAVA_HOME with an executable bin/javac.
    let javac = scratch.join("jdk/bin/javac");
    fs::create_dir_all(javac.parent().unwrap()).unwrap();
    fs::write(&javac, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&javac, fs::Permissions::from_mode(0o755)).unwrap();
    let home = scratch.join("home");
    let tmp = scratch.join("tmp");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&tmp).unwrap();
    let cache: PathBuf = scratch.join("cache");
    let mut failures = Vec::new();
    for case in receipt["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let rc_path = ws.join(".bazelrc");
        match case["rc"].as_str() {
            Some(rc) => fs::write(&rc_path, rc).unwrap(),
            None => {
                let _ = fs::remove_file(&rc_path);
            }
        }
        let command = strings(&case["command"]);
        let output = Command::new(TIMEOUT)
            .args(["--kill-after=5s", "600s", env!("CARGO_BIN_EXE_bazel-rs")])
            .args(["--nosystem_rc", "--nohome_rc"])
            .arg(format!("--cache-dir={}", cache.display()))
            .args(strings(&case["startup"]))
            .args(&command)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &home)
            .env("TMPDIR", &tmp)
            .envs(
                case["env"]
                    .as_object()
                    .unwrap()
                    .iter()
                    .map(|(name, value)| {
                        let value = value.as_str().unwrap();
                        (
                            name,
                            value.replace("<SCRATCH>", &scratch.display().to_string()),
                        )
                    }),
            )
            .current_dir(&ws)
            .explicit_modules()
            .output()
            .unwrap();
        assert_ne!(output.status.code(), Some(124), "{name}: timed out");
        let stdout =
            String::from_utf8_lossy(&output.stdout).replace(&ws.display().to_string(), "<WS>");
        let stderr = String::from_utf8_lossy(&output.stderr);
        let server = !batch(case);
        let mut expected = console(case["stderr"].as_str().unwrap(), &ws, server);
        let difference = LINE_DIFFERENCES.iter().find(|(case, ..)| *case == name);
        if let Some((_, line, native_only)) = difference {
            let at = expected.iter().position(|l| l == line);
            match (native_only, at) {
                (true, None) => expected.insert(0, line.to_string()),
                (false, Some(at)) => {
                    expected.remove(at);
                }
                _ => panic!("{name}: stale difference"),
            }
        }
        let actual = console(&stderr, &ws, server);
        if expected != actual {
            failures.push(format!(
                "{name}: stderr\n  genuine: {expected:#?}\n  native:  {actual:#?}\n  raw native stderr:\n{stderr}"
            ));
        }
        // `version` and `help` print bazel-rs's own text (README.md).
        if !matches!(command[0].as_str(), "version" | "help")
            && stdout != case["stdout"].as_str().unwrap()
        {
            failures.push(format!("{name}: stdout {stdout:?}"));
        }
        if output.status.code() != case["exit_code"].as_i64().map(|code| code as i32) {
            failures.push(format!(
                "{name}: exit {:?}, genuine {}\n{stderr}",
                output.status.code(),
                case["exit_code"]
            ));
        }
        // Never dropped: the batch JVM line and the JAVA_HOME warning.
        for line in [JVM_WARNING, JAVA_HOME_WARNING] {
            let count = |text: &str| text.lines().filter(|l| *l == line).count();
            let (native, genuine) = (count(&stderr), count(case["stderr"].as_str().unwrap()));
            let expected = match difference {
                Some((_, extra, true)) if *extra == line => genuine + 1,
                Some((_, extra, false)) if *extra == line => genuine - 1,
                _ => genuine,
            };
            if native != expected {
                failures.push(format!("{name}: {native} x {line:?}, genuine {genuine}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn the_receipt_covers_the_option_and_the_java_home_check() {
    let receipt = receipt();
    let cases = receipt["cases"].as_array().unwrap();
    assert_eq!(receipt["schema"], "startup-javabase-reference-receipt/v1");
    assert!(cases.iter().any(batch) && cases.iter().any(|case| !batch(case)));
    let stderr = |name: &str| {
        cases.iter().find(|case| case["name"] == name).unwrap()["stderr"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    // Genuine: the warning follows the client's startup option warnings and
    // precedes the batch JVM line; `--quiet` and
    // `--noautodetect_server_javabase` (command line or rc) drop it.
    assert!(stderr("batch_java_home_jre_ignored_rc_warning").starts_with(&format!(
        "WARNING: Value of --bazelrc is ignored, since --ignore_all_rc_files is on.\n{JAVA_HOME_WARNING}\n{JVM_WARNING}\n"
    )));
    for name in [
        "batch_java_home_jre_noautodetect_build",
        "batch_java_home_jre_rc_noautodetect_build",
        "batch_java_home_jre_quiet_build",
        "batch_java_home_jdk_build",
        "batch_java_home_empty_build",
        "no_server_shutdown_java_home_jre",
    ] {
        assert!(!stderr(name).contains(JAVA_HOME_WARNING), "{name}");
    }
    for name in [
        "batch_java_home_jre_build",
        "batch_java_home_relative_jre_build",
        "nobatch_java_home_jre_build",
        "nobatch_java_home_jre_version",
        "server_shutdown_java_home_jre",
    ] {
        assert!(stderr(name).starts_with(JAVA_HOME_WARNING), "{name}");
    }
}
