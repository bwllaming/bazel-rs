//! B103 (docs/LOCAL_EXECROOT.md): standalone spawns — `local = True`
//! genrules, the `no-sandbox` tag, `--spawn_strategy=local` — run in the
//! persistent execution root `<state>/execroot/_main`, as genuine Bazel
//! 9.3.1 runs them in `<output_base>/execroot/_main`.
//!
//! The paired test replays the genuine capture tests/fixtures/local_execroot
//! (capture.py, reference_receipt.json, FINDINGS in docs/LOCAL_EXECROOT.md):
//! the symlink forest (dotfiles and `.git` linked, ignored directories and
//! `bazel-*` not), `external/` holding the repositories the spawns use, a
//! Dockerfile that is a regular file, `realpath` of generated and tree
//! inputs inside the execution root, real tree and runfiles directories,
//! distinct inodes, undeclared reads, `local-spawn-runner.*`, and a `$PWD`
//! that still exists after the build. Declared differences (normalized
//! below): the repositories' directories are the native repository store's
//! (`external/<repo>` and the repository runfiles link there, a local
//! repository is a published tree), generated inputs share their store
//! inode (link counts), and a tool's runfiles have no `MANIFEST` (native
//! tools get no runfiles manifest).
//!
//! The other tests: two workspaces on one cache (each `$PWD` its own, and
//! a `local` action's key frames its workspace), 32 parallel standalone
//! genrules sharing inputs, a stale output whose store blob a rerun must
//! never write through, and `clean`/`gc` never descending into the
//! workspace through the forest.
#![allow(clippy::disallowed_methods)] // test harness: starts processes directly (clippy.toml)

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
include!("support/temp_root.rs");
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

include!("support/module_archives.rs");

const TARGETS: [&str; 2] = ["//:probe_local", "//:probe_nosandbox"];

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/local_execroot")
}

/// A scratch directory: `ws` (the fixture workspace, with a `.git`
/// directory), `repos` (its local repositories), `cache`.
struct Scratch(tempfile::TempDir);

impl Drop for Scratch {
    fn drop(&mut self) {
        // Published outputs, sealed trees and read-only tree directories.
        let _ = Command::new("chmod")
            .args(["-R", "u+w"])
            .arg(self.0.path())
            .status();
    }
}

impl Scratch {
    fn new(prefix: &str) -> Self {
        Self(
            tempfile::Builder::new()
                .prefix(prefix)
                .tempdir_in(crate::test_temp::root())
                .unwrap(),
        )
    }

    fn path(&self) -> PathBuf {
        fs::canonicalize(self.0.path()).unwrap()
    }

    fn cache(&self) -> PathBuf {
        self.path().join("cache")
    }

    /// Run the CLI in `workspace` (below the scratch directory).
    fn run(&self, workspace: &str, args: &[&str]) -> Output {
        self.run_env(workspace, args, &[])
    }

    fn run_env(&self, workspace: &str, args: &[&str], env: &[(&str, &str)]) -> Output {
        let output = Command::new(TIMEOUT)
            .args(["--kill-after=5s", "300s", env!("CARGO_BIN_EXE_bazel-rs")])
            .args([
                "--ignore_all_rc_files",
                &format!("--cache-dir={}", self.cache().display()),
            ])
            .args(args)
            .current_dir(self.path().join(workspace))
            .env("PATH", "/usr/bin:/bin")
            .envs(env.iter().copied())
            .output()
            .unwrap();
        assert_ne!(output.status.code(), Some(124), "CLI timed out: {args:?}");
        output
    }

    fn info(&self, workspace: &str, key: &str) -> PathBuf {
        let output = self.run(workspace, &["info", key]);
        assert!(output.status.success(), "{output:?}");
        PathBuf::from(String::from_utf8(output.stdout).unwrap().trim())
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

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

/// `find <dir>/ -mindepth 1 -maxdepth 1` lines (capture.py's `listing`).
fn listing(path: &Path, prefix: &str) -> Vec<String> {
    let Ok(entries) = fs::read_dir(path) else {
        return vec![format!("{prefix}missing")];
    };
    let mut lines: Vec<String> = entries
        .map(|entry| {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            let (letter, text) = if kind.is_symlink() {
                (
                    "l",
                    fs::read_link(entry.path())
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                )
            } else if kind.is_dir() {
                ("d", String::new())
            } else {
                ("f", String::new())
            };
            format!(
                "{prefix}{letter} {} {text}",
                entry.file_name().to_string_lossy()
            )
        })
        .collect();
    lines.sort();
    lines
}

/// The declared differences of a receipt line (both sides): repository
/// directories are the native store's, generated inputs share their store
/// inode, native tools get no runfiles manifest; the native `--nobuild`
/// leaves no execution root (genuine: an empty one).
fn declared(line: &str) -> Option<String> {
    for dropped in [
        "gen_nlink: ",
        "realpath_gen_repo_file: ",
        "realpath_local_repo_file: ",
        "runfiles_manifest_beside_tool: ",
        "runfiles: l MANIFEST ",
        "x: missing",
    ] {
        if line.starts_with(dropped) {
            return None;
        }
    }
    // The workspace's lockfile: genuine writes MODULE.bazel.lock there;
    // this offline run keeps the native one hidden in its state.
    if line.contains(" MODULE.bazel.lock ") {
        return None;
    }
    // A repository's link (external/<repo>, a repository runfile): its
    // name only.
    for prefix in ["external: l ", "runfiles: l +"] {
        if let Some(rest) = line.strip_prefix(prefix) {
            let name = rest.split(' ').next().unwrap();
            return Some(format!("{prefix}{name}"));
        }
    }
    // Concurrent probes see each other's runner directory.
    if line.starts_with("top: d local-spawn-runner.") {
        return Some("top: d local-spawn-runner.N".into());
    }
    Some(line.to_owned())
}

fn normalized(lines: &[String]) -> BTreeSet<String> {
    lines.iter().filter_map(|line| declared(line)).collect()
}

/// The genuine capture, replayed natively.
#[test]
fn standalone_spawns_run_in_the_persistent_execution_root_like_genuine() {
    let scratch = Scratch::new("local-execroot-");
    let ws = scratch.path().join("ws");
    copy_tree(&fixture_dir().join("workspace"), &ws);
    copy_tree(&fixture_dir().join("repos"), &scratch.path().join("repos"));
    fs::create_dir(ws.join(".git")).unwrap();
    fs::write(ws.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    seed_module_archives(&scratch.cache(), TOOLCHAIN_CLOSURE_ARCHIVES);
    let registry = builtin_registry_flag();
    let common = [registry.as_str(), "--repository_disable_download"];
    let build = |flags: &[&str], targets: &[&str]| {
        let mut args = vec!["build"];
        args.extend_from_slice(&common);
        args.extend_from_slice(flags);
        args.extend_from_slice(targets);
        let output = scratch.run("ws", &args);
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
    };
    let mut rows: BTreeMap<String, Vec<String>> = BTreeMap::new();
    build(&["--nobuild"], &TARGETS);
    // `info` with the build's options (no configuration change here).
    let execroot = scratch.info("ws", "execution_root");
    let output_base = scratch.info("ws", "output_base");
    let snapshot = |rows: &mut BTreeMap<String, Vec<String>>, label: &str| {
        let mut lines = listing(&execroot, "x: ");
        lines.extend(listing(&execroot.join("external"), "external: "));
        rows.insert(label.into(), lines);
    };
    snapshot(&mut rows, "after_nobuild");
    let mut pwd_checks = Vec::new();
    for (label, flags, targets) in [
        ("default", vec![], TARGETS.to_vec()),
        (
            "local",
            vec!["--spawn_strategy=local"],
            vec!["//:probe_plain"],
        ),
    ] {
        build(&flags, &targets);
        snapshot(&mut rows, &format!("after_build_{label}"));
        let bin = scratch.info("ws", "bazel-bin");
        for target in targets {
            let name = target.split(':').nth(1).unwrap();
            let text = fs::read_to_string(bin.join(format!("{name}.txt"))).unwrap();
            let lines: Vec<String> = text.lines().map(str::to_owned).collect();
            let pwd = lines
                .iter()
                .find_map(|line| line.strip_prefix("PWD: "))
                .unwrap()
                .to_owned();
            pwd_checks.push(format!(
                "{name}_pwd_exists_after_build: {}",
                if Path::new(&pwd).is_dir() {
                    "yes"
                } else {
                    "no"
                }
            ));
            rows.insert(name.into(), lines);
        }
    }
    rows.insert("pwd_after_build".into(), pwd_checks);
    let replacements = [
        (execroot.display().to_string(), "<X>"),
        (output_base.display().to_string(), "<OB>"),
        (scratch.cache().display().to_string(), "<CACHE>"),
        (ws.display().to_string(), "<WS>"),
        (
            scratch.path().join("repos").display().to_string(),
            "<REPOS>",
        ),
        (scratch.path().display().to_string(), "<SCRATCH>"),
    ];
    let normalize = |line: &str| {
        let mut line = line.to_owned();
        for (path, token) in &replacements {
            line = line.replace(path.as_str(), token);
        }
        line
    };
    let receipt: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(fixture_dir().join("reference_receipt.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(receipt["reference"], "bazel 9.3.1");
    let genuine = receipt["rows"].as_object().unwrap();
    assert_eq!(
        genuine.keys().collect::<BTreeSet<_>>(),
        rows.keys().collect::<BTreeSet<_>>()
    );
    for (key, native) in &rows {
        let native: Vec<String> = native.iter().map(|line| normalize(line)).collect();
        let expected: Vec<String> = genuine[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|line| line.as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            normalized(&native),
            normalized(&expected),
            "{key}: native {native:#?}"
        );
        // The declared differences, as declared: repository links into the
        // native store, the generated inputs' store inode.
        for line in &native {
            if let Some(rest) = line
                .strip_prefix("external: l ")
                .or_else(|| line.strip_prefix("runfiles: l +"))
            {
                let target = rest.split_once(' ').unwrap().1;
                assert!(target.starts_with("<CACHE>/repositories/"), "{key}: {line}");
            }
            if let Some(nlink) = line.strip_prefix("gen_nlink: ") {
                assert!(nlink.split(' ').all(|n| n != "0"), "{key}: {line}");
            }
        }
    }
}

/// A workspace for the other tests: plain genrules, the explicit-module
/// profile (offline).
fn genrule_workspace(scratch: &Scratch, name: &str, build: &str) -> PathBuf {
    let ws = scratch.path().join(name);
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join("MODULE.bazel"), "module(name = 'main')\n").unwrap();
    fs::write(ws.join("BUILD"), build).unwrap();
    ws
}

fn build(scratch: &Scratch, workspace: &str, args: &[&str]) -> String {
    let mut all = vec![
        "build",
        "--experimental-builtin-modules=false",
        "--verbose_failures",
    ];
    all.extend_from_slice(args);
    let output = scratch.run(workspace, &all);
    let text = stderr(&output);
    assert!(output.status.success(), "{all:?}: {text}");
    text
}

/// Two workspaces sharing one cache: each `local` genrule's `$PWD` is its
/// own workspace's execution root, which exists after the build, and the
/// second workspace runs the action again (a `local` key frames the
/// workspace's state directory: its outputs may name it).
#[test]
fn two_workspaces_on_one_cache_each_run_in_their_own_execution_root() {
    let scratch = Scratch::new("local-execroot-two-");
    let rule = "genrule(name = 'pwd', srcs = ['src.txt'], outs = ['pwd.txt'], local = True, \
                cmd = 'echo $$PWD > $@; realpath $< >> $@')\n";
    for name in ["ws1", "ws2"] {
        let ws = genrule_workspace(&scratch, name, rule);
        fs::write(ws.join("src.txt"), "src\n").unwrap();
    }
    let mut seen = Vec::new();
    for name in ["ws1", "ws2"] {
        let text = build(&scratch, name, &["//:pwd"]);
        assert!(text.contains("1 actions executed"), "{name}: {text}");
        let execroot = scratch.info(name, "execution_root");
        let output = fs::read_to_string(scratch.info(name, "bazel-bin").join("pwd.txt")).unwrap();
        let ws = scratch.path().join(name);
        assert_eq!(
            output,
            format!("{}\n{}\n", execroot.display(), ws.join("src.txt").display()),
            "{name}"
        );
        assert!(execroot.is_dir());
        assert_eq!(
            fs::read_link(execroot.join("src.txt")).unwrap(),
            ws.join("src.txt")
        );
        seen.push(execroot);
    }
    assert_ne!(seen[0], seen[1]);
    // The same workspace again: a cache hit.
    let text = build(&scratch, "ws1", &["//:pwd"]);
    assert!(text.contains("0 actions executed"), "{text}");
}

/// 32 standalone genrules at once share a generated file, a second
/// generated file with the same content, a tree artifact and a source:
/// each sees all of them (the two generated files distinct inodes), and
/// the execution root holds them once.
#[test]
fn parallel_standalone_spawns_share_their_inputs() {
    let scratch = Scratch::new("local-execroot-parallel-");
    let mut rules = String::from(
        "genrule(name = 'gen', outs = ['gen.txt'], cmd = 'echo same > $@')\n\
         genrule(name = 'gen2', outs = ['gen2.txt'], cmd = 'echo same > $@')\n\
         load(':defs.bzl', 'tree')\n\
         tree(name = 'tree')\n",
    );
    for index in 0..32 {
        rules.push_str(&format!(
            "genrule(name = 'use{index}', srcs = [':gen', ':gen2', ':tree', 'shared.txt'], \
             outs = ['use{index}.txt'], tags = ['no-sandbox'], \
             cmd = 'cat $(location :gen) $(location shared.txt) > $@; \
             find $(location :tree) -type f | sort >> $@; \
             if [ $$(stat -c %i $(location :gen)) != $$(stat -c %i $(location :gen2)) ]; \
             then echo distinct >> $@; fi')\n"
        ));
    }
    let ws = genrule_workspace(&scratch, "ws", &rules);
    fs::write(ws.join("shared.txt"), "shared\n").unwrap();
    fs::write(
        ws.join("defs.bzl"),
        "def _tree(ctx):\n    out = ctx.actions.declare_directory(ctx.label.name)\n    \
         ctx.actions.run_shell(outputs = [out], command = 'mkdir -p %s/sub && echo f > %s/sub/f.txt' % (out.path, out.path))\n    \
         return [DefaultInfo(files = depset([out]))]\n\ntree = rule(implementation = _tree)\n",
    )
    .unwrap();
    let targets: Vec<String> = (0..32).map(|index| format!("//:use{index}")).collect();
    let mut args: Vec<&str> = vec!["--jobs=32"];
    args.extend(targets.iter().map(String::as_str));
    let text = build(&scratch, "ws", &args);
    assert!(text.contains("35 actions executed"), "{text}");
    let bin = scratch.info("ws", "bazel-bin");
    for index in 0..32 {
        assert_eq!(
            fs::read_to_string(bin.join(format!("use{index}.txt"))).unwrap(),
            "same\nshared\nbazel-out/k8-fastbuild/bin/tree/sub/f.txt\ndistinct\n",
            "use{index}"
        );
    }
    // The tree is a real directory in the execution root.
    let tree = scratch
        .info("ws", "execution_root")
        .join("bazel-out/k8-fastbuild/bin/tree");
    assert!(fs::symlink_metadata(&tree).unwrap().is_dir());
}

/// The other outputs of the actions that produced a standalone spawn's
/// inputs are in the execution root too (B51), as every output of every
/// action that ran is in genuine's: a sibling file of a sandboxed
/// producer, read without being declared.
#[test]
fn producer_siblings_are_in_the_execution_root() {
    let scratch = Scratch::new("local-execroot-siblings-");
    genrule_workspace(
        &scratch,
        "ws",
        "genrule(name = 'pair', outs = ['a.txt', 'b.txt'], cmd = 'echo a > $(location a.txt); echo b > $(location b.txt)')\n\
         genrule(name = 'read', srcs = ['a.txt'], outs = ['read.txt'], local = True, \
         cmd = 'cat $< bazel-out/k8-fastbuild/bin/b.txt > $@')\n",
    );
    build(&scratch, "ws", &["//:read"]);
    assert_eq!(
        fs::read_to_string(scratch.info("ws", "bazel-bin").join("read.txt")).unwrap(),
        "a\nb\n"
    );
}

/// An output of an earlier build is a hardlink of its store blob in the
/// execution root. A rerun of its action (here one that would `chmod` and
/// append to its output) must never write through it: the declared outputs
/// are removed before the spawn (AbstractAction.deleteOutputs), so the
/// blob keeps its bytes and mode — as root (Docker), where the read-only
/// mode protects nothing, too.
#[test]
fn a_rerun_never_writes_through_a_stale_output_into_the_store() {
    let scratch = Scratch::new("local-execroot-stale-");
    let ws = genrule_workspace(
        &scratch,
        "ws",
        "genrule(name = 'out', outs = ['out.txt'], local = True, cmd = 'echo one > $@')\n",
    );
    build(&scratch, "ws", &["//:out"]);
    let execroot = scratch.info("ws", "execution_root");
    let stale = execroot.join("bazel-out/k8-fastbuild/bin/out.txt");
    let blob_inode = fs::metadata(&stale).unwrap().ino();
    let blob = fs::read_dir(scratch.cache().join("cas"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| fs::metadata(path).is_ok_and(|metadata| metadata.ino() == blob_inode))
        .expect("the output's store blob");
    fs::write(
        ws.join("BUILD"),
        "genrule(name = 'out', outs = ['out.txt'], local = True, \
         cmd = 'chmod u+w $@ 2>/dev/null || true; echo appended >> $@; echo two >> $@')\n",
    )
    .unwrap();
    build(&scratch, "ws", &["//:out"]);
    assert_eq!(fs::read_to_string(&blob).unwrap(), "one\n");
    assert_eq!(
        fs::metadata(&blob).unwrap().permissions().mode() & 0o7777,
        0o555
    );
    assert_eq!(
        fs::read_to_string(scratch.info("ws", "bazel-bin").join("out.txt")).unwrap(),
        "appended\ntwo\n"
    );
}

/// A size in a `gc` report (`12.0 KiB`).
fn size(text: &str) -> u64 {
    let (number, unit) = text.trim().split_once(' ').unwrap();
    let number: f64 = number.parse().unwrap();
    let unit = match unit {
        "B" => 1.0,
        "KiB" => 1024.0,
        "MiB" => 1024.0 * 1024.0,
        "GiB" => 1024.0 * 1024.0 * 1024.0,
        other => panic!("unit {other}"),
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let bytes = (number * unit) as u64;
    bytes
}

/// `clean`, `clean --expunge` and the cache's collection never descend
/// into the workspace or the repository store through the execution root's
/// forest (links to every top-level entry) or its `external/` links: the
/// workspace keeps every file, a deleted workspace's state is sized and
/// swept without the trees its `external/` links name (the embedded
/// tools' 70 MiB), and those trees stay whole.
#[test]
fn clean_and_gc_never_follow_the_execution_root_s_links() {
    let scratch = Scratch::new("local-execroot-gc-");
    let rule = "genrule(name = 'list', outs = ['list.txt'], local = True, cmd = 'ls data > $@')\n";
    let ws = genrule_workspace(&scratch, "ws", rule);
    fs::create_dir_all(ws.join("data/sub")).unwrap();
    fs::write(ws.join("data/sub/keep.txt"), "keep\n").unwrap();
    build(&scratch, "ws", &["//:list"]);
    let execroot = scratch.info("ws", "execution_root");
    assert_eq!(
        fs::read_link(execroot.join("data")).unwrap(),
        ws.join("data")
    );
    let tools = fs::read_link(execroot.join("external/bazel_tools")).unwrap();
    assert!(tools.join("tools/genrule/genrule-setup.sh").is_file());
    let check = |what: &str| {
        assert_eq!(
            fs::read_to_string(ws.join("data/sub/keep.txt")).unwrap(),
            "keep\n",
            "{what}"
        );
        assert!(
            tools.join("tools/genrule/genrule-setup.sh").is_file(),
            "{what}"
        );
    };
    // A second workspace, then deleted: its state is swept.
    let other = genrule_workspace(&scratch, "other", rule);
    fs::create_dir_all(other.join("data")).unwrap();
    build(&scratch, "other", &["//:list"]);
    let other_execroot = scratch.info("other", "execution_root");
    assert!(other_execroot.join("external/bazel_tools").is_symlink());
    let _ = Command::new("chmod")
        .args(["-R", "u+w"])
        .arg(&other)
        .status();
    fs::remove_dir_all(&other).unwrap();
    let output = scratch.run("ws", &["gc", "--dry_run"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let report = String::from_utf8_lossy(&output.stdout).into_owned();
    let swept = report
        .lines()
        .find_map(|line| line.trim_start().strip_prefix("worktrees"))
        .unwrap_or_else(|| panic!("no worktrees line: {report}"));
    let total = swept.rsplit(" of ").next().unwrap();
    assert!(size(total) < 1 << 20, "{report}");
    check("gc --dry_run");
    let output = scratch.run("ws", &["gc"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(!other_execroot.exists());
    check("gc");
    let output = scratch.run("ws", &["clean"]);
    assert!(output.status.success(), "{}", stderr(&output));
    check("clean");
    assert!(!execroot.exists());
    build(&scratch, "ws", &["//:list"]);
    let output = scratch.run("ws", &["clean", "--expunge"]);
    assert!(output.status.success(), "{}", stderr(&output));
    check("clean --expunge");
    build(&scratch, "ws", &["//:list"]);
    let output = scratch.run("ws", &["clean", "--async"]);
    assert!(output.status.success(), "{}", stderr(&output));
    check("clean --async");
    build(&scratch, "ws", &["//:list"]);
    assert_eq!(
        fs::read_to_string(scratch.info("ws", "bazel-bin").join("list.txt")).unwrap(),
        "sub\n"
    );
}
