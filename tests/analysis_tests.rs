//! Analysis tests through the CLI (docs/ANALYSIS_TESTS.md): attribute
//! `analysis_test_transition`s, `testing.analysis_test`, `Target.actions`
//! (Action values read through an aspect, as bazel_skylib's `analysistest`
//! and rules_testing do), `--allow_analysis_failures` with
//! `AnalysisFailureInfo`, and the restrictions genuine Bazel 9.3.1
//! enforces. The expected texts are genuine 9.3.1's
//! (tests/fixtures/analysis_tests/reference_receipt.json).
#![allow(clippy::disallowed_methods)] // test harness: starts processes directly (clippy.toml)
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
include!("support/explicit_modules.rs");
include!("support/module_archives.rs");

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/analysis_tests");

struct Fixture(tempfile::TempDir);

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

impl Fixture {
    fn new() -> Self {
        let f = Self(
            tempfile::Builder::new()
                .prefix("analysis-tests-")
                .tempdir_in(crate::test_temp::root())
                .unwrap(),
        );
        fs::create_dir(f.0.path().join("ws")).unwrap();
        f
    }

    fn workspace(&self) -> std::path::PathBuf {
        self.0.path().join("ws")
    }

    fn file(&self, name: &str, text: &str) {
        let path = self.workspace().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// The genuine built-in profile with the captured offline registry.
    fn run(&self, command: &str, args: &[&str]) -> Output {
        let registry = format!(
            "--registry=file://{}",
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/builtin_modules/registry")
                .display()
        );
        let cache = self.0.path().join("cache");
        seed_module_archives(&cache, TOOLCHAIN_CLOSURE_ARCHIVES);
        let cache = format!("--cache-dir={}", cache.display());
        Command::new(TIMEOUT)
            .args([
                "600s",
                env!("CARGO_BIN_EXE_bazel-rs"),
                "--ignore_all_rc_files",
                cache.as_str(),
                command,
                "--experimental-builtin-modules",
                registry.as_str(),
            ])
            .args(args)
            .current_dir(self.workspace())
            .env("BAZEL_RS_PROGRESS", "0")
            .output()
            .unwrap()
    }
}

/// The `DEBUG:` blocks the analysis-test implementations print, the
/// workspace path replaced by `<WS>` (as in the genuine capture).
fn debug_blocks(stderr: &str, workspace: &Path) -> Vec<String> {
    let text = stderr.replace(&workspace.display().to_string(), "<WS>");
    let mut blocks: Vec<String> = Vec::new();
    let mut current: Option<String> = None;
    for line in text.lines() {
        let starts = [
            "DEBUG:",
            "INFO:",
            "ERROR:",
            "WARNING:",
            "FAIL:",
            "bazel-rs:",
        ]
        .iter()
        .any(|prefix| line.starts_with(prefix));
        if starts {
            blocks.extend(current.take());
            if line.starts_with("DEBUG:")
                && (line.contains(": CHECK ") || line.contains(": ANALYSIS_TEST "))
            {
                current = Some(line.to_owned());
            }
        } else if let Some(block) = &mut current {
            block.push('\n');
            block.push_str(line);
        }
    }
    blocks.extend(current);
    blocks.sort();
    blocks
}

/// Each test's final status line (`//pkg:x PASSED` / `FAILED`), sorted.
fn statuses(stdout: &str) -> Vec<String> {
    let mut lines: Vec<String> = stdout
        .lines()
        .filter(|line| {
            line.starts_with("//pkg:") && (line.contains(" PASSED") || line.contains(" FAILED"))
        })
        .map(|line| {
            let words: Vec<&str> = line.split_whitespace().collect();
            let status = words
                .iter()
                .find(|word| **word == "PASSED" || **word == "FAILED")
                .unwrap();
            format!("{} {status}", words[0])
        })
        .collect();
    lines.sort();
    lines
}

#[test]
fn analysis_tests_like_bazel() {
    let f = Fixture::new();
    copy_tree(&Path::new(FIXTURE).join("workspace"), &f.workspace());
    let output = f.run("test", &["--keep_going", "--test_output=all", "//pkg:all"]);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    // One analysis test fails (its AnalysisTestResultInfo says so): exit 3.
    assert_eq!(output.status.code(), Some(3), "{stderr}\n{stdout}");
    let genuine = fs::read_to_string(Path::new(FIXTURE).join("genuine/test.debug.txt")).unwrap();
    let mut expected = debug_blocks(&genuine, Path::new("<WS>"));
    expected.sort();
    assert_eq!(debug_blocks(&stderr, &f.workspace()), expected, "{stderr}");
    let summary = fs::read_to_string(Path::new(FIXTURE).join("genuine/test.summary.txt")).unwrap();
    let mut expected: Vec<String> = summary.lines().map(str::to_owned).collect();
    expected.sort();
    assert_eq!(statuses(&stdout), expected, "{stdout}");
}

#[test]
fn analysis_test_restrictions_like_bazel() {
    let f = Fixture::new();
    f.file("MODULE.bazel", "module(name = \"fx2\")\n");
    f.file("BUILD", "");
    f.file(
        "defs.bzl",
        r#"def _impl(ctx):
    return [AnalysisTestResultInfo(success = True, message = "")]

def _subject(ctx):
    return []

subject = rule(_subject)

check_test = rule(_impl, analysis_test = True, attrs = {
    "target_under_test": attr.label(cfg = analysis_test_transition(settings = {"//command_line_option:compilation_mode": "opt"})),
})

def make(name, **kwargs):
    testing.analysis_test(name = name, implementation = _impl, **kwargs)

CountInfo = provider(fields = ["n"])

def _reader(ctx):
    return [DefaultInfo(files = depset([])), CountInfo(n = len(ctx.attr.dep.actions))]

reader = rule(_reader, attrs = {"dep": attr.label()})
"#,
    );
    f.file(
        "nested/BUILD",
        r#"load("//:defs.bzl", "check_test", "subject")
subject(name = "s")
check_test(name = "inner_test", target_under_test = ":s")
check_test(name = "outer_test", target_under_test = ":inner_test")
"#,
    );
    f.file(
        "badname/BUILD",
        "load(\"//:defs.bzl\", \"make\")\nmake(name = \"bad-name\")\n",
    );
    f.file(
        "attrname/BUILD",
        "load(\"//:defs.bzl\", \"make\")\nmake(name = \"x\", attr_values = {\"name\": \"y\"})\n",
    );
    f.file(
        "toplevel/defs.bzl",
        "def _impl(ctx):\n    return []\ntesting.analysis_test(name = \"x\", implementation = _impl)\n",
    );
    f.file("toplevel/BUILD", "load(\":defs.bzl\", \"testing\")\n");
    f.file(
        "reader/BUILD",
        "load(\"//:defs.bzl\", \"reader\", \"subject\")\nsubject(name = \"s\")\nreader(name = \"r\", dep = \":s\")\n",
    );
    let stderr = |output: &Output| String::from_utf8_lossy(&output.stderr).into_owned();
    // Genuine: `in check_test rule //nested:inner_test: analysis_test rule
    // '//nested:inner_test' cannot be transitively depended on by another
    // analysis test rule` at nested/BUILD:3:11.
    let output = f.run("build", &["--nobuild", "//nested:outer_test"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains(&format!(
            "{}/nested/BUILD:3:11: in check_test rule //nested:inner_test: analysis_test rule '//nested:inner_test' cannot be transitively depended on by another analysis test rule",
            f.workspace().display()
        )),
        "{}",
        stderr(&output)
    );
    // Target.actions of a target no requested analysis test names: its
    // views are not kept, but filled when a rule reads them (B61,
    // docs/ANALYSIS_TESTS.md), as genuine answers the target's actions.
    let output = f.run("build", &["--nobuild", "//reader:r"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    for (pattern, message) in [
        (
            "//badname:all",
            "'name' is limited to Starlark identifiers, got bad-name",
        ),
        (
            "//attrname:all",
            "'name' cannot be set or overridden in 'attr_values'",
        ),
        (
            "//toplevel:all",
            "analysis_test can only be called in a BUILD thread",
        ),
    ] {
        let output = f.run("build", &["--nobuild", pattern]);
        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        assert!(
            stderr(&output).contains(message),
            "{pattern}: {}",
            stderr(&output)
        );
    }
}

/// B96: `repr()`/`str()` of a `Target.actions` action is
/// AbstractAction.prettyPrint — `action 'DESCRIPTION'` with the progress
/// message (placeholders replaced, ` [for tool]` in an exec configuration,
/// else the mnemonic's default), RunfilesTreeAction's `runfiles for LABEL`
/// — read by a rule (B61's views on demand) and by an analysis test
/// (genrules), as genuine Bazel 9.3.1 prints them
/// (tests/fixtures/action_repr/reference_receipt.json; protobuf's
/// `test_compile_override_progress_message`).
#[test]
fn action_repr_like_bazel() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/action_repr");
    let receipt: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(fixture.join("reference_receipt.json")).unwrap())
            .unwrap();
    for environment in [vec![("BAZEL_RS_ANALYSIS", "walk")], vec![]] {
        let f = Fixture::new();
        copy_tree(&fixture.join("workspace"), &f.workspace());
        let output = Command::new(TIMEOUT)
            .args(["600s", env!("CARGO_BIN_EXE_bazel-rs")])
            .args(["--ignore_all_rc_files", "--cache-dir=../cache", "build"])
            .args(["--platforms=//:p", "--host_platform=//:p", "//:r", "//:t"])
            .current_dir(f.workspace())
            .env("BAZEL_RS_PROGRESS", "0")
            .envs(environment.iter().copied())
            .explicit_modules()
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "{environment:?}: {stderr}");
        assert_eq!(
            materialized(&f.0.path().join("cache/actions"), "r.txt"),
            receipt["outputs"]["bazel-bin/r.txt"].as_str().unwrap(),
            "{environment:?}"
        );
        let lines: Vec<&str> = stderr.lines().collect();
        let start = lines
            .iter()
            .position(|line| line.starts_with("DEBUG:") && line.ends_with(": ACTIONS"))
            .unwrap_or_else(|| panic!("{stderr}"));
        let mut printed = vec!["ACTIONS"];
        printed.extend(
            lines[start + 1..]
                .iter()
                .take_while(|line| line.starts_with("@@")),
        );
        assert_eq!(
            printed.join("\n"),
            receipt["prints"]["//:t"].as_str().unwrap(),
            "{environment:?}: {stderr}"
        );
    }
}

/// The content of the materialized output `name` below `actions`.
fn materialized(actions: &Path, name: &str) -> String {
    let mut stack = vec![actions.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.file_name().is_some_and(|file| file == name) {
                return fs::read_to_string(&path).unwrap();
            }
        }
    }
    panic!("no materialized output {name}");
}
