//! B105 (docs/TREE_SYMLINKS.md, docs/HARDLINK_STAGING.md): how a spawn sees
//! tree-artifact inputs, pinned by a genuine capture
//! (tests/fixtures/sandboxed_tree_inputs: capture.py,
//! reference_receipt.json).
//!
//! Genuine's sandboxes expand a tree input into its files and create only
//! the files' parent directories (0755 under the umask): no empty
//! subdirectory of a tree is there. A tree without files (empty, or only
//! empty directories) is staged as a link to the published tree, whose
//! directories are read-only (0555): writes into it fail, and `cp -rL
//! tree/. tmp; rm -rf tmp` fails for a tree of empty directories. An
//! unsandboxed spawn sees the published tree (all 0555, empty directories
//! included). Native stages a sandboxed spawn's tree the same way, a tree
//! without files as a private read-only copy of its directories.
//!
//! A test's runfiles link each tree's execution-root path (its files there
//! for a tree with files; for a tree without files the published read-only
//! tree, in genuine's sandbox and runfiles tree alike): native stages a
//! tree without files there as a read-only copy of its directories, under
//! every strategy.
//!
//! Compared line by line with the genuine rows: every mode, entry, write,
//! copy and removal. Declared differences (normalized, and asserted as
//! declared): a sandboxed spawn's tree files are hardlinked store files
//! (genuine: absolute symlinks to the execution root), and a tree without
//! files is a directory (genuine: an absolute symlink to the published
//! tree) — `lstat` and `readlink` differ, `stat -L` agrees. A test under
//! `--spawn_strategy=local` sees a tree with files as its files in a
//! private execution root (genuine: a runfiles link to the published tree,
//! empty directories included; tests keep per-action roots,
//! docs/LOCAL_EXECROOT.md); its trees without files are compared.
#![allow(clippy::disallowed_methods)] // test harness: starts processes directly (clippy.toml)

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
include!("support/explicit_modules.rs");

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sandboxed_tree_inputs")
}

/// capture.py's cases: (case, flags, probes).
const CASES: [(&str, &[&str], &[&str]); 3] = [
    ("default", &[], &["probe_sb", "probe_sb2", "probe_nosb"]),
    (
        "processwrapper",
        &["--spawn_strategy=processwrapper-sandbox"],
        &["probe_sb", "probe_sb2"],
    ),
    (
        "local",
        &["--spawn_strategy=local"],
        &["probe_sb", "probe_nosb"],
    ),
];

/// capture.py's `test` cases: (case, flags).
const TEST_CASES: [(&str, &[&str]); 2] = [
    ("test_default", &[]),
    ("test_local", &["--spawn_strategy=local"]),
];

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

impl Scratch {
    fn new(prefix: &str) -> Self {
        let scratch = Self(
            tempfile::Builder::new()
                .prefix(prefix)
                .tempdir_in(crate::test_temp::root())
                .unwrap(),
        );
        let ws = scratch.ws();
        fs::create_dir_all(&ws).unwrap();
        for entry in fs::read_dir(fixture_dir().join("workspace")).unwrap() {
            let entry = entry.unwrap();
            fs::copy(entry.path(), ws.join(entry.file_name())).unwrap();
        }
        scratch
    }

    fn ws(&self) -> PathBuf {
        self.0.path().join("ws")
    }

    fn build(&self, cache: &str, args: &[&str], env: &[(&str, &str)]) -> Output {
        self.command(cache, "build", args, env)
    }

    fn command(&self, cache: &str, command: &str, args: &[&str], env: &[(&str, &str)]) -> Output {
        let output = Command::new(TIMEOUT)
            .args(["--kill-after=5s", "300s", env!("CARGO_BIN_EXE_bazel-rs")])
            .args([
                "--ignore_all_rc_files",
                &format!("--cache-dir={}", self.0.path().join(cache).display()),
                command,
                EXPLICIT_MODULES,
                "--jobs=1",
            ])
            .args(args)
            .current_dir(self.ws())
            .env("PATH", "/usr/bin:/bin")
            // Genuine's console only: no native result lines.
            .env_remove("BAZEL_RS_RESULT_LINES")
            .envs(env.iter().copied())
            .output()
            .unwrap();
        assert_ne!(output.status.code(), Some(124), "CLI timed out: {args:?}");
        output
    }

    fn probe(&self, name: &str) -> Vec<String> {
        fs::read_to_string(self.ws().join("bazel-bin").join(format!("{name}.txt")))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Whether `native` is the genuine probe line `genuine` with a declared
/// difference: genuine's absolute symlink (`lstat=l ... link=abs`) to a file
/// (a tree file) or to a directory (a tree without files) is a file or a
/// directory natively, `stat -L` and the mode unchanged.
fn declared(genuine: &str, native: &str) -> bool {
    let Some((head, rest)) = genuine.split_once("lstat=l ") else {
        return false;
    };
    let Some(rest) = rest.strip_suffix(" link=abs") else {
        return false;
    };
    let kind = if rest.starts_with("statL=f ") {
        "f"
    } else if rest.starts_with("statL=d ") {
        "d"
    } else {
        return false;
    };
    native == format!("{head}lstat={kind} {rest} link=-")
}

/// The genuine row `key` of the receipt.
fn genuine_row(receipt: &serde_json::Value, key: &str) -> Vec<String> {
    receipt["rows"][key]
        .as_array()
        .unwrap_or_else(|| panic!("no receipt row {key}"))
        .iter()
        .map(|line| line.as_str().unwrap().to_owned())
        .collect()
}

/// `native` against the genuine row: equal line by line, but for the
/// declared differences, which only a sandboxed row may have.
fn compare(key: &str, genuine: &[String], native: &[String], sandboxed: bool) {
    assert_eq!(
        genuine.len(),
        native.len(),
        "{key}: genuine {genuine:#?}\nnative {native:#?}"
    );
    for (expected, found) in genuine.iter().zip(native) {
        assert!(
            expected == found || (sandboxed && declared(expected, found)),
            "{key}: genuine {expected:?}, native {found:?}\nnative {native:#?}"
        );
    }
}

fn receipt() -> serde_json::Value {
    let receipt: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(fixture_dir().join("reference_receipt.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(receipt["reference"], "bazel 9.3.1");
    receipt
}

/// The genuine capture, replayed natively.
#[test]
fn spawns_see_tree_inputs_like_genuine() {
    let receipt = receipt();
    let scratch = Scratch::new("sandboxed-tree-inputs-");
    let mut keys = Vec::new();
    for (case, flags, probes) in CASES {
        let targets: Vec<String> = probes.iter().map(|probe| format!("//:{probe}")).collect();
        let mut args: Vec<&str> = flags.to_vec();
        args.extend(targets.iter().map(String::as_str));
        let output = scratch.build(&format!("cases/{case}"), &args, &[]);
        let text = stderr(&output);
        assert!(output.status.success(), "{case}: {text}");
        let key = format!("{case}/processes");
        let processes: Vec<String> = text
            .lines()
            .filter(|line| {
                line.strip_prefix("INFO: ")
                    .and_then(|rest| rest.split_once(" process"))
                    .is_some_and(|(count, _)| count.parse::<u64>().is_ok())
            })
            .map(str::to_owned)
            .collect();
        compare(&key, &genuine_row(&receipt, &key), &processes, false);
        keys.push(key);
        for probe in probes {
            let key = format!("{case}/{probe}");
            let native = scratch.probe(probe);
            let sandboxed = case != "local" && *probe != "probe_nosb";
            compare(&key, &genuine_row(&receipt, &key), &native, sandboxed);
            if sandboxed {
                // The fix itself, spelled out: no empty directory of a tree
                // with files, a read-only tree without files.
                for line in [
                    "full root: lstat=d statL=d mode=755 link=-",
                    "full cp_rL_rm: ok",
                    "full sed_in_tree package.json: ok",
                    "empty_tree root: lstat=d statL=d mode=555 link=-",
                    "empty_tree touch_root: denied",
                    "dirs_only root: lstat=d statL=d mode=555 link=-",
                    "dirs_only entry a/b: lstat=d statL=d mode=555 link=-",
                    "dirs_only touch_sub a: denied",
                    "dirs_only cp_rL_rm: denied",
                ] {
                    assert!(native.iter().any(|found| found == line), "{key}: {line}");
                }
                assert!(
                    !native
                        .iter()
                        .any(|line| line.contains("empty") && line.starts_with("full ")),
                    "{key}: an empty directory of a tree with files: {native:#?}"
                );
            }
            keys.push(key);
        }
    }
    for (case, flags) in TEST_CASES {
        let mut args: Vec<&str> = vec!["--test_output=all"];
        args.extend_from_slice(flags);
        args.push("//:probe_test");
        let output = scratch.command(&format!("cases/{case}"), "test", &args, &[]);
        assert!(output.status.success(), "{case}: {}", stderr(&output));
        let key = format!("{case}/probe_test");
        let native: Vec<String> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| {
                ["umask: ", "full ", "empty_tree ", "dirs_only "]
                    .iter()
                    .any(|prefix| line.starts_with(prefix))
            })
            .map(str::to_owned)
            .collect();
        let genuine = genuine_row(&receipt, &key);
        if case == "test_local" {
            // A tree with files: declared (see the module).
            let without_full = |lines: &[String]| -> Vec<String> {
                lines
                    .iter()
                    .filter(|line| !line.starts_with("full "))
                    .cloned()
                    .collect()
            };
            compare(&key, &without_full(&genuine), &without_full(&native), false);
        } else {
            compare(&key, &genuine, &native, false);
        }
        for line in [
            "empty_tree root: lstat=l statL=d mode=555 link=abs",
            "empty_tree touch_root: denied",
            "dirs_only entry a/b: lstat=d statL=d mode=555 link=-",
            "dirs_only cp_rL_rm: denied",
        ] {
            assert!(native.iter().any(|found| found == line), "{key}: {line}");
        }
        keys.push(key);
    }
    let mut expected: Vec<&String> = receipt["rows"]
        .as_object()
        .unwrap()
        .keys()
        .collect::<Vec<_>>();
    expected.sort();
    keys.sort();
    assert_eq!(expected, keys.iter().collect::<Vec<_>>());
}

/// Execution-root reuse (crate::action reuse, docs/HARDLINK_STAGING.md)
/// across sandboxed and unsandboxed spawns: a stashed root holding a
/// sandboxed spawn's read-only tree without files is reconciled for the
/// next spawn (the read-only directories go), and one holding an
/// unsandboxed spawn's empty tree directories is reconciled for a sandboxed
/// spawn (they go); every sandboxed consumer sees genuine's view. With
/// `BAZEL_RS_LOCAL_EXECROOT=0` the unsandboxed spawns run in work
/// directories too, so that they share the stashes.
#[test]
fn reused_execution_roots_keep_the_sandboxed_view() {
    let receipt = receipt();
    let scratch = Scratch::new("sandboxed-tree-reuse-");
    // A chain alternating sandboxed and unsandboxed consumers (one after
    // the other with --jobs=1, each taking the previous one's root).
    let mut build = String::from("\n");
    let chain = [
        ("chain0", false),
        ("chain1", true),
        ("chain2", false),
        ("chain3", true),
        ("chain4", false),
    ];
    for (index, (name, unsandboxed)) in chain.iter().enumerate() {
        let previous = if index == 0 {
            String::new()
        } else {
            format!(", \":{}\"", chain[index - 1].0)
        };
        build += &format!(
            "genrule(\n    name = \"{name}\",\n    srcs = TREES + [\"probe.sh\"{previous}],\n    \
             outs = [\"{name}.txt\"],\n    cmd = \"bash $(location probe.sh) $@ probe_sb \" + \
             \" \".join([\"$(location %s)\" % tree for tree in TREES]),\n    tags = {},\n)\n",
            if *unsandboxed {
                "[\"no-sandbox\"]"
            } else {
                "[]"
            }
        );
    }
    let package = scratch.ws().join("BUILD.bazel");
    let original = fs::read_to_string(&package).unwrap();
    fs::write(&package, original + &build).unwrap();
    let output = scratch.build(
        "cache",
        &["//:chain4"],
        &[("BAZEL_RS_TIMING", "1"), ("BAZEL_RS_LOCAL_EXECROOT", "0")],
    );
    let text = stderr(&output);
    assert!(output.status.success(), "{text}");
    let reuse = text
        .lines()
        .find_map(|line| line.strip_prefix("PERF-STAGE reuse roots="))
        .unwrap_or_else(|| panic!("no PERF-STAGE reuse line: {text}"));
    let roots: u64 = reuse
        .split_whitespace()
        .next()
        .and_then(|count| count.parse().ok())
        .unwrap();
    assert!(roots >= 4, "{roots} roots reused: {text}");
    assert!(reuse.contains(" reconcile=0 "), "{reuse}");
    let genuine = genuine_row(&receipt, "default/probe_sb");
    for (name, unsandboxed) in chain {
        if unsandboxed {
            continue;
        }
        compare(name, &genuine, &scratch.probe(name), true);
    }
}
