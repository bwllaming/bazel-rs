//! B112 (docs/HARDLINK_STAGING.md "Read-only output directories",
//! docs/LOCAL_EXECROOT.md): tree outputs an action leaves read-only are
//! published like genuine's, pinned by a genuine capture
//! (tests/fixtures/readonly_tree_outputs: capture.py,
//! reference_receipt.json).
//!
//! bazel-skylib's `copy_directory` of an `empty_directory` (`rm -rf "$2" &&
//! cp -fR "$1/" "$2"`) copies a tree without files, which a spawn sees
//! read-only (B105, B103), so its own tree output is read-only; publication
//! renamed the tree's root into the cache, and rename(2) of a directory
//! without write permission to another parent fails (its `..`). The
//! fixture's trees are read-only in every way — that copy, `chmod -R 555`,
//! a read-only tree without files, a read-only nested directory holding a
//! file publication replaces by its store inode, two hardlinks in a
//! read-only directory of a read-only root, an unreadable directory — and a
//! genrule lists them as its inputs. Under the default (sandboxed), `local`
//! and `standalone` strategies, every row equals genuine's: the exit code,
//! the `INFO: N processes` line, the consumer's listing and the published
//! trees (modes and contents, links followed). An action that leaves its
//! tree read-only and fails (sandboxed with `--sandbox_debug`, and `local`,
//! whose tree stays in the execution root) builds again once fixed.
//!
//! The review of B112 added: outputs in a rule output directory the action
//! leaves read-only (`chmod -R 555` of it: a tree, a genrule's and a
//! Starlark rule's file, an unresolved symlink output) and file outputs
//! that are links to a file (another output, a host file: genuine follows
//! them, native publishes the file they resolve to), all published like
//! genuine's; and file outputs that are a dangling link, a link to a
//! directory or directories (only the first reported), which fail like
//! genuine's checkOutputs (exit 1, its messages), sandboxed and local. A
//! FIFO output is not captured (genuine blocks reading it); natively it
//! fails the same way. Declared: a link to a host file is compared by its
//! content (genuine shows the host file's mode through the link; the native
//! output is published 0555).
#![allow(clippy::disallowed_methods)] // test harness: starts processes directly (clippy.toml)

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
include!("support/explicit_modules.rs");

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/readonly_tree_outputs")
}

/// capture.py's trees.
const TREES: [&str; 7] = [
    "empty",
    "copy_of_empty",
    "ro_root",
    "ro_empty",
    "ro_nested",
    "ro_links",
    "unreadable_sub",
];

/// capture.py's other outputs (the review of B112), built with the trees.
const OTHER_TARGETS: [&str; 8] = [
    "//rodir_tree:t",
    "//rodir_file:f",
    "//rodir_sfile:s",
    "//rodir_link:l",
    "//bad:g_link_sibling",
    "//bad:s_link_sibling",
    "//bad:g_link_abs",
    "//bad:s_link_abs",
];

/// capture.py's file outputs that are no file, each built alone.
const BAD: [&str; 6] = [
    "//bad:g_dangling",
    "//bad:s_dangling",
    "//bad:g_link_dir",
    "//bad:s_link_dir",
    "//bad:g_dirs",
    "//bad:s_dir",
];

/// capture.py's cases: (case, flags).
const CASES: [(&str, &[&str]); 3] = [
    ("sandboxed", &[]),
    ("local", &["--spawn_strategy=local"]),
    ("standalone", &["--spawn_strategy=standalone"]),
];

/// capture.py's failing cases: (case, flags of the failing build, flags of
/// the build after it).
const FAIL_CASES: [(&str, &[&str], &[&str]); 2] = [
    ("sandboxed_fail", &["--sandbox_debug"], &[]),
    (
        "local_fail",
        &["--spawn_strategy=local"],
        &["--spawn_strategy=local"],
    ),
];

/// A scratch directory holding a workspace copy per case (`ws/<case>`) and
/// the caches (`cases/<case>`).
struct Scratch(tempfile::TempDir);

impl Drop for Scratch {
    fn drop(&mut self) {
        // Published outputs and sealed trees are read-only.
        let _ = Command::new("chmod")
            .args(["-R", "u+rwx"])
            .arg(self.0.path())
            .status();
    }
}

impl Scratch {
    fn new() -> Self {
        Self(
            tempfile::Builder::new()
                .prefix("readonly-tree-outputs-")
                .tempdir_in(crate::test_temp::root())
                .unwrap(),
        )
    }

    fn workspace(&self, case: &str) -> PathBuf {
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
        let ws = self.0.path().join("ws").join(case);
        copy_dir(&fixture_dir().join("workspace"), &ws);
        ws
    }

    fn build(&self, case: &str, ws: &Path, args: &[&str]) -> Output {
        let output = Command::new(TIMEOUT)
            .args(["--kill-after=5s", "300s", env!("CARGO_BIN_EXE_bazel-rs")])
            .args([
                "--ignore_all_rc_files",
                &format!(
                    "--cache-dir={}",
                    self.0.path().join("cases").join(case).display()
                ),
                "build",
                EXPLICIT_MODULES,
                "--jobs=1",
            ])
            .args(args)
            .current_dir(ws)
            .env("PATH", "/usr/bin:/bin")
            // Genuine's console only: no native result lines.
            .env_remove("BAZEL_RS_RESULT_LINES")
            .output()
            .unwrap();
        assert_ne!(output.status.code(), Some(124), "CLI timed out: {args:?}");
        output
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// The published trees under bazel-bin, links followed (capture.py
/// `listing`).
fn listing(bin: &Path, trees: &[&str]) -> Vec<String> {
    use std::os::unix::fs::PermissionsExt as _;
    let mut lines = Vec::new();
    for tree in trees {
        let root = bin.join(tree);
        let Ok(metadata) = fs::metadata(&root) else {
            lines.push(format!("{tree}: missing"));
            continue;
        };
        lines.push(format!(
            "{tree} root: {:o}",
            metadata.permissions().mode() & 0o7777
        ));
        let mut entries = Vec::new();
        let mut pending = vec![PathBuf::new()];
        while let Some(relative) = pending.pop() {
            for entry in fs::read_dir(root.join(&relative)).unwrap() {
                let child = relative.join(entry.unwrap().file_name());
                if fs::metadata(root.join(&child)).unwrap().is_dir() {
                    pending.push(child.clone());
                }
                entries.push(child.to_string_lossy().into_owned());
            }
        }
        // Python's sorted() of the relative paths: by code points.
        entries.sort();
        for entry in entries {
            let path = root.join(&entry);
            let metadata = fs::metadata(&path).unwrap();
            let mode = metadata.permissions().mode() & 0o7777;
            if metadata.is_dir() {
                lines.push(format!("{tree} {entry}: d {mode:o}"));
            } else {
                let content = fs::read_to_string(&path).unwrap();
                lines.push(format!("{tree} {entry}: f {mode:o} {}", content.trim()));
            }
        }
    }
    lines
}

/// capture.py's `other_listing`: the tree, the files (mode, content), the
/// link output's text, a link to a host file by its content's digest.
fn other_listing(bin: &Path) -> Vec<String> {
    use sha2::Digest as _;
    use std::os::unix::fs::PermissionsExt as _;
    let mut lines = listing(bin, &["rodir_tree/t"]);
    for name in [
        "rodir_file/f.txt",
        "rodir_sfile/s.txt",
        "bad/g_link_sibling.txt",
        "bad/s_link_sibling.txt",
    ] {
        let path = bin.join(name);
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
        let content = fs::read_to_string(&path).unwrap();
        lines.push(format!("{name}: f {mode:o} {}", content.trim()));
    }
    let link = fs::read_link(bin.join("rodir_link/l")).unwrap();
    lines.push(format!("rodir_link/l: l {}", link.display()));
    for name in ["bad/g_link_abs.txt", "bad/s_link_abs.txt"] {
        let digest = sha2::Sha256::digest(fs::read(bin.join(name)).unwrap());
        lines.push(format!("{name}: sha256 {digest:x}"));
    }
    lines
}

/// What capture.py keeps of a failing build's stderr.
fn bad_lines(stderr: &str, ws: &Path) -> Vec<String> {
    let ws = ws.display().to_string();
    stderr
        .lines()
        .filter(|line| {
            line.starts_with("ERROR: ")
                || line.starts_with("Target //")
                || line.starts_with("Use --verbose_failures")
        })
        .map(|line| line.replace(&ws, "<WS>"))
        .collect()
}

fn receipt() -> serde_json::Value {
    let receipt: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(fixture_dir().join("reference_receipt.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(receipt["reference"], "bazel 9.3.1");
    receipt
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

fn compare(receipt: &serde_json::Value, key: &str, native: &[String], keys: &mut Vec<String>) {
    assert_eq!(
        genuine_row(receipt, key),
        native,
        "{key}: genuine (left), native (right)"
    );
    keys.push(key.to_owned());
}

/// The genuine capture, replayed natively under every strategy.
#[test]
fn read_only_tree_outputs_publish_like_genuine() {
    let receipt = receipt();
    let scratch = Scratch::new();
    let mut keys = Vec::new();
    let mut targets = vec!["//:consume".to_owned()];
    targets.extend(TREES.iter().map(|tree| format!("//:{tree}")));
    targets.extend(OTHER_TARGETS.iter().map(|target| (*target).to_owned()));
    for (case, flags) in CASES {
        let ws = scratch.workspace(case);
        let mut args: Vec<&str> = flags.to_vec();
        args.extend(targets.iter().map(String::as_str));
        let output = scratch.build(case, &ws, &args);
        let text = stderr(&output);
        // The failure B112 was: never native's fatal path.
        assert!(!text.contains("bazel-rs: action"), "{case}: {text}");
        compare(
            &receipt,
            &format!("{case}/exit"),
            &[output.status.code().unwrap_or(-1).to_string()],
            &mut keys,
        );
        assert!(output.status.success(), "{case}: {text}");
        let processes: Vec<String> = text
            .lines()
            .filter(|line| {
                line.strip_prefix("INFO: ")
                    .and_then(|rest| rest.split_once(" process"))
                    .is_some_and(|(count, _)| count.parse::<u64>().is_ok())
            })
            .map(str::to_owned)
            .collect();
        compare(
            &receipt,
            &format!("{case}/processes"),
            &processes,
            &mut keys,
        );
        let bin = ws.join("bazel-bin");
        let consumed: Vec<String> = fs::read_to_string(bin.join("consume.txt"))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        compare(&receipt, &format!("{case}/consume"), &consumed, &mut keys);
        compare(
            &receipt,
            &format!("{case}/outputs"),
            &listing(&bin, &TREES),
            &mut keys,
        );
        compare(
            &receipt,
            &format!("{case}/other_outputs"),
            &other_listing(&bin),
            &mut keys,
        );
    }
    // File outputs that are no file: genuine's checkOutputs failures, exit
    // 1 (never a sandbox copy failure, exit 36).
    for (case, flags) in [
        ("bad_sandboxed", &[][..]),
        ("bad_local", &["--spawn_strategy=local"][..]),
    ] {
        let ws = scratch.workspace(case);
        for target in BAD {
            let mut args = flags.to_vec();
            args.push(target);
            let output = scratch.build(case, &ws, &args);
            let mut row = vec![output.status.code().unwrap_or(-1).to_string()];
            row.extend(bad_lines(&stderr(&output), &ws));
            compare(&receipt, &format!("{case}/{target}"), &row, &mut keys);
        }
        // A FIFO (not captured: genuine blocks reading it): natively the
        // action fails like the others, exit 1.
        for target in ["//bad:g_fifo", "//bad:s_fifo"] {
            let mut args = flags.to_vec();
            args.push(target);
            let output = scratch.build(case, &ws, &args);
            let text = stderr(&output);
            assert_eq!(output.status.code(), Some(1), "{case} {target}: {text}");
            assert!(
                text.contains("expected regular file: '")
                    && text.contains(" failed: not all outputs were created or valid")
                    && !text.contains("Could not copy outputs from sandbox"),
                "{case} {target}: {text}"
            );
        }
    }
    for (case, failing, after) in FAIL_CASES {
        let ws = scratch.workspace(case);
        let mut args = vec!["--define=fail=1"];
        args.extend_from_slice(failing);
        args.push("//:flaky");
        let first = scratch.build(case, &ws, &args);
        let mut args = after.to_vec();
        args.push("//:flaky");
        let second = scratch.build(case, &ws, &args);
        let code = |output: &Output| output.status.code().unwrap_or(-1).to_string();
        // The failed action is reported like any other.
        let text = stderr(&first);
        assert!(
            text.contains("ERROR: ") && text.contains("ReadOnlyTree //:flaky failed: (Exit 1)"),
            "{case}: {text}"
        );
        assert!(second.status.success(), "{case}: {}", stderr(&second));
        compare(
            &receipt,
            &format!("{case}/exit"),
            &[code(&first), code(&second)],
            &mut keys,
        );
        compare(
            &receipt,
            &format!("{case}/outputs"),
            &listing(&ws.join("bazel-bin"), &["flaky"]),
            &mut keys,
        );
    }
    let mut expected: Vec<&String> = receipt["rows"].as_object().unwrap().keys().collect();
    expected.sort();
    keys.sort();
    assert_eq!(expected, keys.iter().collect::<Vec<_>>());
}

/// A rebuild over the published read-only trees (an action key change of
/// every producer) and a no-op build after it: the old trees, sealed in the
/// cache and (standalone) in the execution root, are replaced.
#[test]
fn read_only_tree_outputs_are_replaced_on_rebuild() {
    let scratch = Scratch::new();
    for (case, flags) in [
        ("sandboxed", &[][..]),
        ("local", &["--spawn_strategy=local"][..]),
    ] {
        let ws = scratch.workspace(case);
        let mut args: Vec<&str> = flags.to_vec();
        args.push("//:consume");
        let first = scratch.build(case, &ws, &args);
        assert!(first.status.success(), "{case}: {}", stderr(&first));
        // Every producer's command changes (a trailing no-op).
        let package = ws.join("BUILD.bazel");
        let text = fs::read_to_string(&package).unwrap();
        fs::write(&package, text.replace("chmod ", "true && chmod ")).unwrap();
        let second = scratch.build(case, &ws, &args);
        assert!(second.status.success(), "{case}: {}", stderr(&second));
        let again = scratch.build(case, &ws, &args);
        assert!(again.status.success(), "{case}: {}", stderr(&again));
        // Nothing executed again (each process a cache hit).
        assert!(
            stderr(&again).contains("INFO: 1 process: 8 action cache hit, 1 internal."),
            "{case}: {}",
            stderr(&again)
        );
        let consumed = fs::read_to_string(ws.join("bazel-bin/consume.txt")).unwrap();
        assert!(
            consumed.contains("ro_links sub/two: f 555 l"),
            "{case}: {consumed}"
        );
    }
}
