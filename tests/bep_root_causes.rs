//! B117 (docs/BEP.md "Failed builds"): under `--keep_going` each failed
//! requested target's aborted TargetConfigured names its own root causes as
//! children (genuine 9.3.1's AnalysisFailureEvent: the target's
//! ConfiguredValueCreationException's causes; a cause several targets share
//! is named under each of them — tests/fixtures/unresolved_repo_deps
//! `children`), each AnalysisFailedCause's ConfiguredLabel (with the
//! referencing rule's configuration) is aborted once and each
//! LoadingFailedCause's UnconfiguredLabel once at the end. So the stream
//! grows with the failed targets and their own causes, never with their
//! product: many targets over many shared causes stay linear. B121/B122:
//! every missing edge of a rule, each shared event printed once, linear in
//! the rules. B123: a rule implementation error's root cause is the failing
//! target, named by every target above it (a shared failing chain walked
//! once).
#![allow(clippy::disallowed_methods)] // test harness: starts processes directly (clippy.toml)

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::process::Command;
include!("support/explicit_modules.rs");

/// Cause `k` of the workspace: a missing target of a package that loads
/// (even `k`: a LoadingFailedCause) or a repository nothing maps (odd `k`:
/// an AnalysisFailedCause).
fn cause(k: usize) -> String {
    if k.is_multiple_of(2) {
        format!("//other:missing_{k}")
    } else {
        format!("@unknown_{k}//:f")
    }
}

/// What the stream reports for `targets` genrules, target `i` depending on
/// cause `i % causes`, built with `--keep_going`: the build event JSON
/// file's size, and each event as JSON.
fn run(root: &Path, targets: usize, causes: usize) -> (usize, Vec<serde_json::Value>) {
    let ws = root.join(format!("ws-{targets}"));
    fs::create_dir_all(ws.join("other")).unwrap();
    fs::write(ws.join("MODULE.bazel"), "module(name = \"root_causes\")\n").unwrap();
    fs::write(ws.join("other/BUILD.bazel"), "exports_files([\"x\"])\n").unwrap();
    fs::write(ws.join("other/x"), "").unwrap();
    let mut build = String::new();
    for i in 0..targets {
        writeln!(
            build,
            "genrule(name = \"t{i}\", srcs = [\"{}\"], outs = [\"t{i}.out\"], cmd = \"touch $@\")",
            cause(i % causes)
        )
        .unwrap();
    }
    fs::write(ws.join("BUILD.bazel"), build).unwrap();
    let bep = root.join(format!("bep-{targets}.json"));
    let output = Command::new(TIMEOUT)
        .args(["--kill-after=5s", "600s", env!("CARGO_BIN_EXE_bazel-rs")])
        .arg("--ignore_all_rc_files")
        .arg(format!("--cache-dir={}", root.join("cache").display()))
        .args([
            "build",
            EXPLICIT_MODULES,
            "--keep_going",
            "--lockfile_mode=off",
        ])
        .arg(format!("--build_event_json_file={}", bep.display()))
        .arg("//:all")
        .current_dir(&ws)
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("ERROR: command succeeded, but there were loading phase errors"),
        "{stderr}"
    );
    let text = fs::read_to_string(&bep).unwrap();
    let events = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    (text.len(), events)
}

/// A root-cause id as `kind label` (a ConfiguredLabel's with whether it
/// carries a configuration).
fn cause_id(id: &serde_json::Value) -> String {
    if let Some(body) = id.get("unconfiguredLabel") {
        return format!("unconfiguredLabel {}", body["label"].as_str().unwrap());
    }
    let body = &id["configuredLabel"];
    let configured = body["configuration"]["id"]
        .as_str()
        .is_some_and(|id| !id.is_empty());
    format!(
        "configuredLabel {} configured={configured}",
        body["label"].as_str().unwrap()
    )
}

/// The id genuine names for cause `k`.
fn expected_cause(k: usize) -> String {
    if k.is_multiple_of(2) {
        format!("unconfiguredLabel //other:missing_{k}")
    } else {
        format!(
            "configuredLabel @@[unknown repo 'unknown_{k}' requested from @@]//:f configured=true"
        )
    }
}

/// Checks the stream of `targets` targets over `causes` causes; returns its
/// size and the number of child ids its failed TargetConfigured events name.
fn check(root: &Path, targets: usize, causes: usize) -> (usize, usize) {
    let (size, events) = run(root, targets, causes);
    let mut children = 0;
    let mut failed: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut aborted_causes: BTreeMap<String, usize> = BTreeMap::new();
    for event in &events {
        let id = &event["id"];
        if let Some(body) = id.get("targetConfigured")
            && event.get("aborted").is_some()
        {
            assert_eq!(event["aborted"]["reason"], "ANALYSIS_FAILURE", "{event}");
            let named: Vec<String> = event["children"]
                .as_array()
                .map(|ids| ids.iter().map(cause_id).collect())
                .unwrap_or_default();
            children += named.len();
            failed.insert(body["label"].as_str().unwrap().to_owned(), named);
        }
        if (id.get("configuredLabel").is_some() || id.get("unconfiguredLabel").is_some())
            && event.get("aborted").is_some()
        {
            *aborted_causes.entry(cause_id(id)).or_default() += 1;
        }
    }
    assert_eq!(failed.len(), targets, "every target failed: {failed:?}");
    for i in 0..targets {
        assert_eq!(
            failed[&format!("//:t{i}")],
            [expected_cause(i % causes)],
            "t{i} names its own cause only"
        );
    }
    // Each cause aborted once, a ConfiguredLabel with its message.
    let expected: BTreeMap<String, usize> = (0..causes).map(|k| (expected_cause(k), 1)).collect();
    assert_eq!(aborted_causes, expected);
    for event in &events {
        if event["id"].get("configuredLabel").is_some() {
            let description = event["aborted"]["description"].as_str().unwrap();
            assert!(
                description.starts_with("no such package '@@[unknown repo 'unknown_"),
                "{description}"
            );
        }
    }
    (size, children)
}

#[test]
fn shared_root_causes_keep_the_stream_linear() {
    let scratch = tempfile::Builder::new()
        .prefix("bep-root-causes-")
        .tempdir_in(crate::test_temp::root())
        .unwrap();
    let root = scratch.path();
    let (small, small_children) = check(root, 100, 25);
    let (large, large_children) = check(root, 200, 50);
    // One child per target: twice the targets and causes, twice the ids
    // (naming every cause under every target would be four times).
    assert_eq!(small_children, 100);
    assert_eq!(large_children, 200);
    assert!(
        large * 10 < small * 25,
        "the stream grew from {small} to {large} bytes: not linear"
    );
}

/// `build --keep_going PATTERNS` in `ws` (its stderr, its build events).
fn keep_going_build(
    root: &Path,
    ws: &Path,
    name: &str,
    patterns: &[String],
) -> (String, Vec<serde_json::Value>) {
    let bep = root.join(format!("bep-{name}.json"));
    let output = Command::new(TIMEOUT)
        .args(["--kill-after=5s", "600s", env!("CARGO_BIN_EXE_bazel-rs")])
        .arg("--ignore_all_rc_files")
        .arg(format!("--cache-dir={}", root.join("cache").display()))
        .args([
            "build",
            EXPLICIT_MODULES,
            "--keep_going",
            "--lockfile_mode=off",
            "--curses=no",
        ])
        .arg(format!("--build_event_json_file={}", bep.display()))
        .args(patterns)
        .current_dir(ws)
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    let events = fs::read_to_string(&bep)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    (stderr, events)
}

/// The children of each aborted TargetConfigured, by label.
fn failed_children(events: &[serde_json::Value]) -> BTreeMap<String, Vec<String>> {
    events
        .iter()
        .filter(|event| event.get("aborted").is_some())
        .filter_map(|event| {
            let label = event["id"]["targetConfigured"]["label"].as_str()?;
            let mut named: Vec<String> = event["children"]
                .as_array()
                .map(|ids| ids.iter().map(cause_id).collect())
                .unwrap_or_default();
            named.sort();
            Some((label.to_owned(), named))
        })
        .collect()
}

/// B121/B122 (docs/KEEP_GOING.md): `packages` packages each with a rule
/// depending on a package that does not parse, on a missing target every
/// rule shares and on one of five missing packages. Each event is printed
/// once — the syntax error, the shared `no such target` loading event,
/// each missing package's event — and every rule's three missing edges
/// (each rule's three root causes under its target); the stderr grows with
/// the rules, not with their product with the shared events.
fn check_missing_edges(root: &Path, packages: usize) -> usize {
    let ws = root.join(format!("edges-{packages}"));
    fs::create_dir_all(ws.join("other")).unwrap();
    fs::create_dir_all(ws.join("syntax")).unwrap();
    fs::write(ws.join("MODULE.bazel"), "module(name = \"edges\")\n").unwrap();
    fs::write(ws.join("other/BUILD.bazel"), "exports_files([\"x\"])\n").unwrap();
    fs::write(ws.join("other/x"), "").unwrap();
    fs::write(
        ws.join("syntax/BUILD.bazel"),
        "genrule(\n    name = \"x\",\n\n",
    )
    .unwrap();
    for i in 0..packages {
        let package = ws.join(format!("p{i}"));
        fs::create_dir_all(&package).unwrap();
        fs::write(
            package.join("BUILD.bazel"),
            format!(
                "genrule(name = \"g\", srcs = [\"//syntax:x\", \"//other:nope\", \"//nopkg{}:f\"], outs = [\"g.out\"], cmd = \"touch $@\")\n",
                i % 5
            ),
        )
        .unwrap();
    }
    let patterns: Vec<String> = (0..packages).map(|i| format!("//p{i}:g")).collect();
    let (stderr, events) = keep_going_build(root, &ws, &format!("edges-{packages}"), &patterns);
    let count = |needle: &str| stderr.lines().filter(|line| line.contains(needle)).count();
    assert_eq!(count("syntax error at 'newline'"), 1, "{stderr}");
    assert_eq!(
        count("/other/BUILD.bazel: no such target '//other:nope'"),
        1,
        "{stderr}"
    );
    for k in 0..5 {
        assert_eq!(
            count(&format!("ERROR: no such package 'nopkg{k}': ")),
            1,
            "{stderr}"
        );
    }
    let failed = failed_children(&events);
    for i in 0..packages {
        let label = format!("//p{i}:g");
        assert_eq!(count(&format!("referenced by '{label}'")), 3, "{stderr}");
        assert_eq!(
            failed[&label],
            [
                format!("configuredLabel //nopkg{}:f configured=true", i % 5),
                "unconfiguredLabel //other:nope".to_owned(),
                "unconfiguredLabel //syntax:x".to_owned(),
            ],
            "{label} names its three causes"
        );
    }
    stderr.len()
}

#[test]
fn missing_edges_print_each_event_once() {
    let scratch = tempfile::Builder::new()
        .prefix("bep-missing-edges-")
        .tempdir_in(crate::test_temp::root())
        .unwrap();
    let small = check_missing_edges(scratch.path(), 40);
    let large = check_missing_edges(scratch.path(), 80);
    assert!(
        large * 10 < small * 25,
        "the stderr grew from {small} to {large} bytes: not linear"
    );
}

/// B123 (docs/BEP.md "Failed builds"): `targets` requested targets each
/// depending on a chain of `depth` rules over one whose implementation
/// fails, and on a second failing rule of their own: each target names the
/// two failing rules (the shared one once in the stream), each rule
/// error's ConfiguredLabel is aborted once, with its configuration.
fn check_rule_errors(root: &Path, targets: usize, depth: usize) {
    let ws = root.join(format!("rules-{targets}"));
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join("MODULE.bazel"), "module(name = \"rules\")\n").unwrap();
    fs::write(
        ws.join("defs.bzl"),
        "def _fails(ctx):\n    fail(\"impl error of \" + ctx.label.name)\n\nfails = rule(implementation = _fails)\n\ndef _passes(ctx):\n    return []\n\npasses = rule(implementation = _passes, attrs = {\"deps\": attr.label_list()})\n",
    )
    .unwrap();
    let mut build =
        String::from("load(\":defs.bzl\", \"fails\", \"passes\")\n\nfails(name = \"shared\")\n");
    for level in 0..depth {
        let dep = if level == 0 {
            ":shared".to_owned()
        } else {
            format!(":chain{}", level - 1)
        };
        writeln!(build, "passes(name = \"chain{level}\", deps = [\"{dep}\"])").unwrap();
    }
    for i in 0..targets {
        writeln!(
            build,
            "fails(name = \"own{i}\")\npasses(name = \"t{i}\", deps = [\":chain{}\", \":own{i}\"])",
            depth - 1
        )
        .unwrap();
    }
    fs::write(ws.join("BUILD.bazel"), build).unwrap();
    let (_, events) = keep_going_build(
        root,
        &ws,
        &format!("rules-{targets}"),
        &["//:all".to_owned()],
    );
    let failed = failed_children(&events);
    for i in 0..targets {
        let mut expected = vec![
            format!("configuredLabel //:own{i} configured=true"),
            "configuredLabel //:shared configured=true".to_owned(),
        ];
        expected.sort();
        assert_eq!(failed[&format!("//:t{i}")], expected, "t{i}");
    }
    let mut aborted: BTreeMap<String, usize> = BTreeMap::new();
    for event in &events {
        if event["id"].get("configuredLabel").is_some() && event.get("aborted").is_some() {
            assert_eq!(event["aborted"]["reason"], "ANALYSIS_FAILURE", "{event}");
            assert!(
                event["aborted"]["description"]
                    .as_str()
                    .is_some_and(|text| text.contains("impl error of ")),
                "{event}"
            );
            *aborted.entry(cause_id(&event["id"])).or_default() += 1;
        }
    }
    assert_eq!(aborted.len(), targets + 1, "{aborted:?}");
    assert!(aborted.values().all(|count| *count == 1), "{aborted:?}");
}

#[test]
fn rule_errors_are_root_causes() {
    let scratch = tempfile::Builder::new()
        .prefix("bep-rule-errors-")
        .tempdir_in(crate::test_temp::root())
        .unwrap();
    check_rule_errors(scratch.path(), 60, 30);
}
