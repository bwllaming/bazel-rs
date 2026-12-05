//! What an action presents of its inputs (B34, docs/INPUT_MODES.md), pinned
//! by a genuine capture (tests/fixtures/input_modes: capture.py,
//! reference_receipt.json): settled workspace sources — modes 0644, 0664,
//! 0755, 0444 and a relative symlink — and an `actions.symlink` alias of
//! one are staged as links to the live source, so an action, a tool's
//! runfiles and a test's runfiles see the source's own mode and
//! modification time, `cp`/`cp -p` keep them, and a tar and a zip of the
//! sources are byte for byte genuine's. bazel-rs staged read-only store
//! blobs (0444/0555, the blob's creation time).
//!
//! Compared per line: the mode and mtime columns (and the copies') for
//! every source, alias, generated and tree file; the link kind for the
//! sources and the alias (genuine: symlinks everywhere). Declared
//! differences left: a repository's files show their sealed modes (no write
//! bits; genuine: the repository rule's) and a repository's relative symlink
//! is staged as a link to its resolved file; generated and tree files are
//! hardlinked blobs (genuine: symlinks in its sandbox), and genuine's
//! sandbox links a source through one more absolute link (the execroot's).
#![allow(clippy::disallowed_methods)] // test harness: starts processes directly (clippy.toml)

use std::collections::BTreeMap;
use std::fs;
include!("support/temp_root.rs");
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Command, Output};

include!("support/module_archives.rs");

struct Workspace(tempfile::TempDir);

impl Drop for Workspace {
    fn drop(&mut self) {
        // Published outputs and a 0444 source are read-only.
        let _ = Command::new("chmod")
            .args(["-R", "u+w"])
            .arg(self.0.path())
            .status();
    }
}

impl Workspace {
    fn path(&self) -> &Path {
        self.0.path()
    }

    fn run(&self, cache: &str, args: &[&str]) -> Output {
        let output = Command::new(TIMEOUT)
            .args(["--kill-after=5s", "300s", env!("CARGO_BIN_EXE_bazel-rs")])
            .args(["--ignore_all_rc_files", &format!("--cache-dir={cache}")])
            .args(args)
            .arg("--repository_disable_download")
            .current_dir(self.path())
            .output()
            .unwrap();
        assert_ne!(output.status.code(), Some(124), "CLI timed out: {args:?}");
        output
    }
}

/// capture.py's modes and modification time.
const MODES: &[(&str, u32)] = &[
    ("s644.txt", 0o644),
    ("s664.txt", 0o664),
    ("s755.sh", 0o755),
    ("s444.txt", 0o444),
];
const FIXED: i64 = 1_000_000_000;

/// The probe lines by key (`input_s644.txt`, ...), each as its columns.
fn columns(lines: &[&str]) -> BTreeMap<String, BTreeMap<String, String>> {
    lines
        .iter()
        .filter_map(|line| line.split_once(": "))
        .map(|(key, rest)| {
            let fields = rest
                .split(' ')
                .filter_map(|field| field.split_once('='))
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .collect();
            (key.to_owned(), fields)
        })
        .collect()
}

#[test]
fn settled_sources_show_their_own_modes_and_mtimes_inside_actions() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/input_modes");
    let receipt: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(fixture.join("reference_receipt.json")).unwrap())
            .unwrap();
    let ws = Workspace(
        tempfile::Builder::new()
            .prefix("input-modes-cli-")
            .tempdir_in(crate::test_temp::root())
            .unwrap(),
    );
    for name in [
        "MODULE.bazel",
        "BUILD.bazel",
        "defs.bzl",
        "repo.bzl",
        "probe.py",
        "s644.txt",
        "s664.txt",
        "s755.sh",
        "s444.txt",
    ] {
        fs::copy(fixture.join("workspace").join(name), ws.path().join(name)).unwrap();
    }
    std::os::unix::fs::symlink("s644.txt", ws.path().join("s_link.txt")).unwrap();
    for (name, mode) in MODES {
        fs::set_permissions(ws.path().join(name), fs::Permissions::from_mode(*mode)).unwrap();
    }
    for entry in fs::read_dir(ws.path()).unwrap() {
        let path = entry.unwrap().path();
        let fixed = rustix::fs::Timestamps {
            last_access: rustix::fs::Timespec {
                tv_sec: FIXED,
                tv_nsec: 0,
            },
            last_modification: rustix::fs::Timespec {
                tv_sec: FIXED,
                tv_nsec: 0,
            },
        };
        rustix::fs::utimensat(
            rustix::fs::CWD,
            &path,
            &fixed,
            rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
        )
        .unwrap();
    }
    // Settled: change times older than the racy margin when staged.
    std::thread::sleep(std::time::Duration::from_millis(2100));
    for (index, strategy) in ["standalone", "sandboxed"].into_iter().enumerate() {
        seed_module_archives(&ws.path().join(strategy), TOOLCHAIN_CLOSURE_ARCHIVES);
        let registry = builtin_registry_flag();
        let output = ws.run(
            strategy,
            &[
                "test",
                &registry,
                &format!("--spawn_strategy={strategy}"),
                "--test_output=all",
                "//:all",
            ],
        );
        let mut text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success(), "{strategy}: {text}");
        let info = ws.run(strategy, &["info", &registry, "bazel-bin"]);
        assert!(info.status.success(), "{info:?}");
        let bin = Path::new(String::from_utf8(info.stdout).unwrap().trim()).to_path_buf();
        for name in ["input_probe.txt", "tool_probe.txt"] {
            text.push_str(&fs::read_to_string(bin.join(name)).unwrap());
        }
        assert_eq!(receipt["rows"][index]["strategy"], strategy);
        let genuine: Vec<&str> = receipt["rows"][index]["lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|line| line.as_str().unwrap())
            .collect();
        let genuine = columns(&genuine);
        let native = columns(&text.lines().collect::<Vec<_>>());
        let mut compared = 0;
        for (key, expected) in &genuine {
            let repository = ["input_r_", "tool_runfile_r_", "test_runfile_r_"]
                .iter()
                .any(|prefix| key.starts_with(prefix));
            let found = native
                .get(key)
                .unwrap_or_else(|| panic!("{strategy}: no {key} in {text}"));
            if key.starts_with("input_")
                || key.starts_with("tool_runfile_")
                || key.starts_with("test_runfile_")
            {
                // Modes, times and the copies'; a repository file's mtime
                // only (its sealed mode is the declared difference).
                let names: &[&str] = if repository {
                    &["mtime"]
                } else {
                    &["mode", "mtime", "cp", "cp_p"]
                };
                for name in names {
                    assert_eq!(found.get(*name), expected.get(*name), "{strategy} {key}");
                }
                // Sources and the alias are links, as on genuine.
                let source = ["_s", "_alias"].iter().any(|part| key.contains(part));
                if source {
                    assert_eq!(found["lstat"], expected["lstat"], "{strategy} {key}");
                    assert_eq!(found["lstat"], "symlink", "{strategy} {key}");
                }
                compared += 1;
            } else if ((key.starts_with("tar_s") || key.starts_with("zip_s"))
                && !key.contains("sha256"))
                || key.ends_with("_sources_sha256")
            {
                // The sources' members, and their archives byte for byte.
                assert_eq!(found, expected, "{strategy} {key}");
                compared += 1;
            }
        }
        assert_eq!(compared, 49, "{strategy}");
    }
}
