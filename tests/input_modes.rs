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
//! Under `sandboxed` the workspace lies below a root the sandbox lets the
//! spawn write (`/tmp`, or granted with `--sandbox_writable_path`), so
//! there its sources stay read-only blobs in actions and tool runfiles
//! (review F2); the standalone row is compared with genuine's.
//!
//! Standalone spawns run in the persistent execution root since B103
//! (docs/LOCAL_EXECROOT.md): their inputs and their tool's runfiles are
//! compared with genuine's standalone row in every column (link kinds,
//! link texts, chains, modes, times, the copies'), but the repository
//! files' sealed modes (no write bits; genuine: the repository rule's).
//! Sandboxed and test rows, compared per line: the mode and mtime columns
//! (and the copies') for every source, alias, generated and tree file; the
//! link kind for the sources and the alias. Declared differences left
//! there: the sealed modes; a repository's relative symlink is staged as a
//! link to its resolved file; generated and tree files are hardlinked
//! blobs (genuine: symlinks in its sandbox), and genuine's sandbox links a
//! source through one more absolute link (the execroot's).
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
        // Under `sandboxed` the workspace lies below a root the sandbox lets
        // the spawn write (`/tmp` here, else granted explicitly), so its
        // sources stay read-only blobs in actions (live_link_allowed).
        let writable = format!("--sandbox_writable_path={}", ws.path().display());
        let mut args = vec!["test", &registry, "--test_output=all"];
        let strategy_flag = format!("--spawn_strategy={strategy}");
        args.push(&strategy_flag);
        let sandboxed = strategy == "sandboxed";
        if sandboxed {
            args.push(&writable);
        }
        args.push("//:all");
        let output = ws.run(strategy, &args);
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
        let mut blobs = 0;
        let mut mismatches: Vec<String> = Vec::new();
        for (key, expected) in &genuine {
            // A source (or the alias) in an action or a tool's runfiles of a
            // sandboxed spawn: its blob (test runfiles link live sources
            // under every strategy, B15).
            if sandboxed
                && (key.starts_with("input_") || key.starts_with("tool_runfile_"))
                && ["_s", "_alias"].iter().any(|part| key.contains(part))
            {
                let found = &native[key];
                assert_eq!(found["lstat"], "file", "{strategy} {key}");
                let executable = key.ends_with(".sh");
                assert_eq!(
                    found["mode"],
                    if executable { "555" } else { "444" },
                    "{strategy} {key}"
                );
                blobs += 1;
                continue;
            }
            if sandboxed && (key.starts_with("tar_") || key.starts_with("zip_")) {
                continue;
            }
            let repository = ["input_r_", "tool_runfile_r_", "test_runfile_r_"]
                .iter()
                .any(|prefix| key.starts_with(prefix));
            let found = native
                .get(key)
                .unwrap_or_else(|| panic!("{strategy}: no {key} in {text}"));
            // Standalone: the spawn runs in the persistent execution root
            // (B103, docs/LOCAL_EXECROOT.md), so an action's inputs and its
            // tool's runfiles are genuine's standalone row in every column
            // — link kinds and texts included — but the repository files'
            // modes (sealed trees, docs/INPUT_MODES.md "Repository files").
            if !sandboxed && (key.starts_with("input_") || key.starts_with("tool_runfile_")) {
                let mut found = found.clone();
                let mut expected = expected.clone();
                if repository {
                    for column in ["mode", "cp", "cp_p"] {
                        found.remove(column);
                        expected.remove(column);
                    }
                }
                if found != expected {
                    mismatches.push(format!("{key}: native {found:?} genuine {expected:?}"));
                }
                compared += 1;
                continue;
            }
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
        assert!(
            mismatches.is_empty(),
            "{strategy}:\n{}",
            mismatches.join("\n")
        );
        if sandboxed {
            assert_eq!((compared, blobs), (25, 12), "{strategy}");
        } else {
            assert_eq!(compared, 49, "{strategy}");
        }
    }
}

/// A sandboxed spawn whose workspace lies below a root the sandbox lets it
/// write (here granted with `--sandbox_writable_path`; `/tmp`, TMPDIR and
/// `/dev/shm` are such roots too) sees its settled sources as read-only
/// blobs, so a write to one is refused (`EACCES`) instead of editing the
/// user's file through a live link; under `standalone` the same source is a
/// live link, as on genuine (docs/INPUT_MODES.md, "Sandboxed spawns").
#[test]
fn sandboxed_spawns_get_blobs_of_sources_below_writable_roots() {
    let ws = Workspace(
        tempfile::Builder::new()
            .prefix("input-modes-writable-")
            .tempdir_in(crate::test_temp::root())
            .unwrap(),
    );
    fs::write(
        ws.path().join("MODULE.bazel"),
        "module(name = \"writable\")\n",
    )
    .unwrap();
    fs::write(
        ws.path().join("BUILD.bazel"),
        r#"genrule(
    name = "kind",
    srcs = ["src.txt"],
    outs = ["kind.txt"],
    cmd = "if [ -L $< ]; then echo link; else echo file; fi > $@",
)

genrule(
    name = "write",
    srcs = ["src.txt"],
    outs = ["write.txt"],
    cmd = "if [ -L $< ]; then echo link; else echo file; fi > $@; if (printf x >> $<) 2>/dev/null; then echo wrote >> $@; else echo refused >> $@; fi",
)
"#,
    )
    .unwrap();
    let source = ws.path().join("src.txt");
    fs::write(&source, "source\n").unwrap();
    // Settled: a modification time older than the racy margin.
    let old = rustix::fs::Timespec {
        tv_sec: FIXED,
        tv_nsec: 0,
    };
    rustix::fs::utimensat(
        rustix::fs::CWD,
        &source,
        &rustix::fs::Timestamps {
            last_access: old,
            last_modification: old,
        },
        rustix::fs::AtFlags::empty(),
    )
    .unwrap();
    // Root writes read-only files.
    if fs::metadata("/proc/self").is_ok_and(|metadata| {
        use std::os::unix::fs::MetadataExt as _;
        metadata.uid() == 0
    }) {
        return;
    }
    let registry = builtin_registry_flag();
    let writable = format!("--sandbox_writable_path={}", ws.path().display());
    let build = |cache: &str, args: &[&str]| -> String {
        seed_module_archives(&ws.path().join(cache), TOOLCHAIN_CLOSURE_ARCHIVES);
        let mut argv = vec!["build", &registry];
        argv.extend_from_slice(args);
        let output = ws.run(cache, &argv);
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "{cache}: {stderr}");
        let info = ws.run(cache, &["info", &registry, "bazel-bin"]);
        String::from_utf8(info.stdout).unwrap().trim().to_owned() + "|" + &stderr
    };
    let sandboxed = build(
        "sandboxed",
        &["--spawn_strategy=sandboxed", &writable, "//:write"],
    );
    let (bin, stderr) = sandboxed.split_once('|').unwrap();
    assert!(stderr.contains("sandboxed)"), "{stderr}");
    assert_eq!(
        fs::read_to_string(Path::new(bin).join("write.txt")).unwrap(),
        "file\nrefused\n"
    );
    assert_eq!(fs::read_to_string(&source).unwrap(), "source\n");
    let standalone = build("standalone", &["--spawn_strategy=standalone", "//:kind"]);
    let (bin, _) = standalone.split_once('|').unwrap();
    assert_eq!(
        fs::read_to_string(Path::new(bin).join("kind.txt")).unwrap(),
        "link\n"
    );
}
