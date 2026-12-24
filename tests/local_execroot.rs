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
/// workspace's state directory: its outputs may name it; so does a
/// `no-sandbox` tag's). A plain genrule run standalone by
/// `--spawn_strategy=local` is shared (the strategy never enters a key,
/// as genuine's disk cache shares it): the second workspace's output names
/// the first one's execution root (declared, docs/LOCAL_EXECROOT.md).
#[test]
fn two_workspaces_on_one_cache_each_run_in_their_own_execution_root() {
    let scratch = Scratch::new("local-execroot-two-");
    let rule = "genrule(name = 'pwd', srcs = ['src.txt'], outs = ['pwd.txt'], local = True, \
                cmd = 'echo $$PWD > $@; realpath $< >> $@')\n\
                genrule(name = 'tagged', outs = ['tagged.txt'], tags = ['no-sandbox'], \
                cmd = 'echo $$PWD > $@')\n\
                genrule(name = 'plain', outs = ['plain.txt'], cmd = 'echo $$PWD > $@')\n";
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
    for name in ["ws1", "ws2"] {
        let text = build(&scratch, name, &["//:tagged"]);
        assert!(text.contains("1 actions executed"), "{name}: {text}");
        let output =
            fs::read_to_string(scratch.info(name, "bazel-bin").join("tagged.txt")).unwrap();
        assert_eq!(
            output.trim_end(),
            scratch.info(name, "execution_root").display().to_string()
        );
    }
    for (name, executed) in [("ws1", "1"), ("ws2", "0")] {
        let text = build(&scratch, name, &["--spawn_strategy=local", "//:plain"]);
        assert!(
            text.contains(&format!("{executed} actions executed")),
            "{name}: {text}"
        );
        let output = fs::read_to_string(scratch.info(name, "bazel-bin").join("plain.txt")).unwrap();
        assert_eq!(output.trim_end(), seen[0].display().to_string(), "{name}");
    }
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

/// Review S1: a source the spawn reaches through a link (here the
/// workspace's own `link.txt -> a.txt`) must still resolve to the file the
/// key read. A spawn of the same build re-points the link before the
/// reader runs: the reader runs with what it finds (as genuine's), but its
/// result is not persisted — the link back at `a.txt`, the next build runs
/// it again instead of taking `b` for `a`'s key.
#[test]
fn a_link_re_pointed_after_the_key_is_never_persisted() {
    let scratch = Scratch::new("local-execroot-relink-");
    let ws = genrule_workspace(
        &scratch,
        "ws",
        "genrule(name = 'repoint', outs = ['repoint.txt'], local = True, \
         cmd = 'ln -sfn b.txt \"$$(dirname \"$$(readlink link.txt)\")/link.txt\"; echo done > $@')\n\
         genrule(name = 'read', srcs = ['link.txt', ':repoint'], outs = ['read.txt'], local = True, \
         cmd = 'cat $(location link.txt) > $@')\n",
    );
    fs::write(ws.join("a.txt"), "a\n").unwrap();
    fs::write(ws.join("b.txt"), "b\n").unwrap();
    std::os::unix::fs::symlink("a.txt", ws.join("link.txt")).unwrap();
    settle(&ws, &["a.txt", "b.txt", "link.txt"]);
    let read = || fs::read_to_string(scratch.info("ws", "bazel-bin").join("read.txt")).unwrap();
    build(&scratch, "ws", &["//:read"]);
    assert_eq!(read(), "b\n");
    assert_eq!(
        fs::read_link(ws.join("link.txt")).unwrap(),
        Path::new("b.txt")
    );
    // The link back: `a`'s key again, which the first build never stored.
    fs::remove_file(ws.join("link.txt")).unwrap();
    std::os::unix::fs::symlink("a.txt", ws.join("link.txt")).unwrap();
    settle(&ws, &["link.txt"]);
    let text = build(&scratch, "ws", &["//:read"]);
    assert!(text.contains("1 actions executed"), "{text}");
    assert_eq!(read(), "a\n");
}

/// Sources settled: modification times older than the racy margin.
fn settle(ws: &Path, names: &[&str]) {
    for name in names {
        let old = rustix::fs::Timespec {
            tv_sec: 1_000_000_000,
            tv_nsec: 0,
        };
        rustix::fs::utimensat(
            rustix::fs::CWD,
            ws.join(name),
            &rustix::fs::Timestamps {
                last_access: old,
                last_modification: old,
            },
            rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
        )
        .unwrap();
    }
}

/// Review S2: a spawn that replaces its own input in the execution root
/// (`mv` over it) leaves its store file unchanged; a later spawn of the
/// same command consuming that input must get the placed file again, never
/// the replacement under the original digest. Likewise a file a spawn adds
/// into a subdirectory of a placed tree artifact or of a tool's runfiles
/// directory (every directory of a placement is checked, not only its
/// root): the next spawn gets the placement again, without it.
#[test]
fn a_replaced_input_is_placed_again_for_the_next_spawn() {
    let scratch = Scratch::new("local-execroot-replaced-");
    let ws = genrule_workspace(
        &scratch,
        "ws",
        "load(':defs.bzl', 'probe', 'tool', 'tree')\n\
         genrule(name = 'gen', outs = ['gen.txt'], cmd = 'echo original > $@')\n\
         genrule(name = 'clobber', srcs = [':gen'], outs = ['clobber.txt'], local = True, \
         cmd = 'echo replaced > tmp.txt; mv tmp.txt $(location :gen); cat $(location :gen) > $@')\n\
         genrule(name = 'consume', srcs = [':gen', ':clobber'], outs = ['consume.txt'], local = True, \
         cmd = 'cat $(location :gen) > $@')\n\
         tree(name = 'tree')\n\
         tool(name = 'tool', data = ['sub/data.txt'])\n\
         probe(name = 'grow', tree = ':tree', tool = ':tool', \
         cmd = 'chmod u+w {tree}/sub; echo added > {tree}/sub/added.txt; \
         echo added > {runfiles}/_main/sub/added.txt; \
         find {tree} {runfiles}/_main/sub -name added.txt | wc -l > {out}')\n\
         probe(name = 'look', tree = ':tree', tool = ':tool', after = [':grow'], \
         cmd = 'find {tree} {runfiles}/_main/sub -name added.txt | wc -l > {out}')\n",
    );
    fs::create_dir_all(ws.join("sub")).unwrap();
    fs::write(ws.join("sub/data.txt"), "data\n").unwrap();
    fs::write(
        ws.join("defs.bzl"),
        "def _tree(ctx):\n    out = ctx.actions.declare_directory(ctx.label.name)\n    \
         ctx.actions.run_shell(outputs = [out], command = 'mkdir -p %s/sub && echo f > %s/sub/f.txt' % (out.path, out.path))\n    \
         return [DefaultInfo(files = depset([out]))]\n\n\
         tree = rule(implementation = _tree)\n\n\
         def _tool(ctx):\n    exe = ctx.actions.declare_file(ctx.label.name + '.sh')\n    \
         ctx.actions.write(exe, '#!/bin/sh\\necho tool\\n', is_executable = True)\n    \
         return [DefaultInfo(executable = exe, runfiles = ctx.runfiles(files = ctx.files.data))]\n\n\
         tool = rule(implementation = _tool, executable = True, \
         attrs = {'data': attr.label_list(allow_files = True)})\n\n\
         def _probe(ctx):\n    out = ctx.actions.declare_file(ctx.label.name + '.txt')\n    \
         tool = ctx.attr.tool[DefaultInfo].files_to_run\n    \
         ctx.actions.run_shell(outputs = [out], inputs = ctx.files.tree + ctx.files.after, tools = [tool], \
         command = ctx.attr.cmd.format(tree = ctx.files.tree[0].path, \
         runfiles = tool.executable.path + '.runfiles', out = out.path), \
         execution_requirements = {'local': '1'})\n    \
         return [DefaultInfo(files = depset([out]))]\n\n\
         probe = rule(implementation = _probe, attrs = {'tree': attr.label(), \
         'tool': attr.label(executable = True, cfg = 'target'), 'after': attr.label_list(), \
         'cmd': attr.string()})\n",
    )
    .unwrap();
    build(&scratch, "ws", &["//:consume", "//:look"]);
    let bin = scratch.info("ws", "bazel-bin");
    assert_eq!(
        fs::read_to_string(bin.join("grow.txt")).unwrap().trim(),
        "2"
    );
    assert_eq!(
        fs::read_to_string(bin.join("look.txt")).unwrap().trim(),
        "0"
    );
    assert_eq!(
        fs::read_to_string(bin.join("clobber.txt")).unwrap(),
        "replaced\n"
    );
    assert_eq!(
        fs::read_to_string(bin.join("consume.txt")).unwrap(),
        "original\n"
    );
    assert_eq!(
        fs::read_to_string(bin.join("gen.txt")).unwrap(),
        "original\n"
    );
}

/// P11, the tree shortcut: a placed tree is taken again by its
/// directories alone once settled, and each of its files is checked after
/// every process. A file of a placed tree changed in place by a spawn that
/// does not declare the tree (`chmod` and a write: no directory moves)
/// fails the next spawn that reads it, with the check's message, instead of
/// giving it the damaged content. (`wait` lets the placement's directories
/// settle; `middle`'s check then reads the files once and settles it, so
/// `second` takes the directories alone.)
#[test]
fn a_tree_file_changed_in_place_fails_the_next_spawn_reading_it() {
    let scratch = Scratch::new("local-execroot-in-place-");
    let ws = genrule_workspace(
        &scratch,
        "ws",
        "load(':defs.bzl', 'probe', 'tree')\n\
         tree(name = 'tree')\n\
         probe(name = 'first', tree = ':tree', cmd = 'cat {tree}/sub/f.txt > {out}')\n\
         genrule(name = 'wait', srcs = [':first'], outs = ['wait.txt'], local = True, \
         cmd = 'sleep 3; echo waited > $@')\n\
         probe(name = 'middle', tree = ':tree', after = [':wait'], cmd = 'cat {tree}/sub/f.txt > {out}')\n\
         genrule(name = 'damage', srcs = [':middle'], outs = ['damage.txt'], local = True, \
         cmd = 'f=bazel-out/k8-fastbuild/bin/tree/sub/f.txt; chmod u+w $$f; echo damaged > $$f; cat $$f > $@')\n\
         probe(name = 'second', tree = ':tree', after = [':damage'], cmd = 'cat {tree}/sub/f.txt > {out}')\n",
    );
    fs::write(
        ws.join("defs.bzl"),
        "def _tree(ctx):\n    out = ctx.actions.declare_directory(ctx.label.name)\n    \
         ctx.actions.run_shell(outputs = [out], command = 'mkdir -p %s/sub && echo f > %s/sub/f.txt' % (out.path, out.path))\n    \
         return [DefaultInfo(files = depset([out]))]\n\n\
         tree = rule(implementation = _tree)\n\n\
         def _probe(ctx):\n    out = ctx.actions.declare_file(ctx.label.name + '.txt')\n    \
         ctx.actions.run_shell(outputs = [out], inputs = ctx.files.tree + ctx.files.after, \
         command = ctx.attr.cmd.format(tree = ctx.files.tree[0].path, out = out.path), \
         execution_requirements = {'local': '1'})\n    \
         return [DefaultInfo(files = depset([out]))]\n\n\
         probe = rule(implementation = _probe, attrs = {'tree': attr.label(), \
         'after': attr.label_list(), 'cmd': attr.string()})\n",
    )
    .unwrap();
    let output = scratch.run(
        "ws",
        &[
            "build",
            "--experimental-builtin-modules=false",
            "--keep_going",
            "//:second",
        ],
    );
    let text = stderr(&output);
    assert!(!output.status.success(), "{text}");
    assert!(
        text.contains(
            "input dependency bazel-out/k8-fastbuild/bin/tree/sub/f.txt was modified during execution."
        ),
        "{text}"
    );
    let bin = scratch.info("ws", "bazel-bin");
    assert_eq!(fs::read_to_string(bin.join("middle.txt")).unwrap(), "f\n");
    assert_eq!(
        fs::read_to_string(bin.join("damage.txt")).unwrap(),
        "damaged\n"
    );
}

/// Review S4: a source changed while its standalone spawn runs (here by
/// the spawn itself: appended to and written back, its content the keyed
/// one again) does not fail the action, as in genuine, but its result is
/// never persisted: the next build runs the action again although the
/// key is the same; with a disk cache the upload is skipped with genuine's
/// warning. A generated input damaged in place (`chmod`) still fails the
/// action.
#[test]
fn concurrent_source_changes_are_used_but_never_persisted() {
    let scratch = Scratch::new("local-execroot-concurrent-");
    let ws = genrule_workspace(
        &scratch,
        "ws",
        "genrule(name = 'edit', srcs = ['src.txt'], outs = ['edit.txt'], local = True, \
         cmd = 'cat $< > $@; cp $< saved.txt; echo more >> $<; cp saved.txt $<')\n\
         genrule(name = 'edit_ns', srcs = ['src.txt'], outs = ['edit_ns.txt'], tags = ['no-sandbox'], \
         cmd = 'cat $< > $@; cp $< saved.txt; echo more >> $<; cp saved.txt $<')\n\
         genrule(name = 'gen', outs = ['gen.txt'], cmd = 'echo gen > $@')\n\
         genrule(name = 'damage', srcs = [':gen'], outs = ['damage.txt'], local = True, \
         cmd = 'chmod u+w $(location :gen); cat $(location :gen) > $@')\n",
    );
    fs::write(ws.join("src.txt"), "src\n").unwrap();
    settle(&ws, &["src.txt"]);
    for _ in 0..2 {
        let text = build(&scratch, "ws", &["//:edit"]);
        assert!(text.contains("1 actions executed"), "{text}");
        assert!(!text.contains("WARNING"), "{text}");
        assert_eq!(
            fs::read_to_string(scratch.info("ws", "bazel-bin").join("edit.txt")).unwrap(),
            "src\n"
        );
        settle(&ws, &["src.txt"]);
    }
    // A cacheable standalone spawn (`no-sandbox`) with a disk cache: the
    // upload is skipped with genuine's warning
    // (RemoteExecutionService.uploadOutputs, :1772-1785).
    let disk = format!("--disk_cache={}", scratch.path().join("disk").display());
    let text = build(&scratch, "ws", &[&disk, "//:edit_ns"]);
    let execroot = scratch.info("ws", "execution_root");
    assert!(
        text.contains(&format!(
            "WARNING: //:edit_ns: Skipping uploading outputs because of concurrent modifications with --guard_against_concurrent_changes enabled: {}/src.txt was modified during execution",
            execroot.display()
        )),
        "{text}"
    );
    settle(&ws, &["src.txt"]);
    let text = build(&scratch, "ws", &[&disk, "//:edit_ns"]);
    assert!(text.contains("1 actions executed"), "{text}");
    let output = scratch.run(
        "ws",
        &["build", "--experimental-builtin-modules=false", "//:damage"],
    );
    let text = stderr(&output);
    assert!(!output.status.success(), "{text}");
    assert!(
        text.contains(
            "input dependency bazel-out/k8-fastbuild/bin/gen.txt was modified during execution."
        ),
        "{text}"
    );
}

/// Review S3: only the command holding the output base lock exclusively
/// plants and uses the execution root. One that cannot take it (here the
/// lock file is unusable: a directory) runs its standalone spawns in
/// per-action work directories.
#[test]
fn without_the_output_base_lock_standalone_spawns_use_work_directories() {
    let scratch = Scratch::new("local-execroot-nolock-");
    genrule_workspace(
        &scratch,
        "ws",
        "genrule(name = 'pwd', outs = ['pwd.txt'], local = True, cmd = 'pwd -P > $@')\n",
    );
    let base = scratch.path().join("base");
    fs::create_dir_all(base.join("lock")).unwrap();
    let base_flag = format!("--output_base={}", base.display());
    let output = scratch.run(
        "ws",
        &[
            &base_flag,
            "build",
            "--experimental-builtin-modules=false",
            "//:pwd",
        ],
    );
    let text = stderr(&output);
    assert!(output.status.success(), "{text}");
    assert!(text.contains("the output base lock is not held"), "{text}");
    let bin = base.join("execroot/_main/bazel-out/k8-fastbuild/bin");
    let pwd = fs::read_to_string(bin.join("pwd.txt")).unwrap();
    assert!(
        pwd.starts_with(&format!("{}/work/", scratch.cache().display())),
        "{pwd}"
    );
    // No forest was planted.
    assert!(!base.join("execroot/_main/MODULE.bazel").exists());
}

/// Review S5, paired with tests/fixtures/local_execroot/in_output_directory.json
/// (genuine 9.3.1): a command run from inside the execution root (through
/// the `bazel-<workspace>` convenience link; its forest links MODULE.bazel)
/// is refused with BlazeOptionHandler's IN_OUTPUT_DIRECTORY error, exit 2.
#[test]
fn commands_in_the_execution_root_are_refused_like_genuine() {
    let scratch = Scratch::new("local-execroot-inside-");
    let ws = genrule_workspace(
        &scratch,
        "ws",
        "genrule(name = 'g', outs = ['g.txt'], cmd = 'echo g > $@', local = True)\n",
    );
    build(&scratch, "ws", &["//:g"]);
    assert!(ws.join("bazel-ws").is_symlink());
    let receipt: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(fixture_dir().join("in_output_directory.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(receipt["reference"], "bazel 9.3.1");
    for row in receipt["rows"].as_array().unwrap() {
        let mut argv: Vec<&str> = row["argv"]
            .as_array()
            .unwrap()
            .iter()
            .map(|arg| arg.as_str().unwrap())
            .collect();
        argv.push("--experimental-builtin-modules=false");
        let output = scratch.run("ws/bazel-ws", &argv);
        assert_eq!(
            output.status.code(),
            row["exit"].as_i64().map(|code| code as i32),
            "{argv:?}"
        );
        let lines: Vec<String> = stderr(&output)
            .lines()
            .map(|line| line.replace(&ws.display().to_string(), "<WS>"))
            .collect();
        let expected: Vec<&str> = row["stderr"]
            .as_array()
            .unwrap()
            .iter()
            .map(|line| line.as_str().unwrap())
            .collect();
        assert_eq!(lines, expected, "{argv:?}");
    }
}

/// Review S6: planting deletes the execution root's entries, so it never
/// plants through a link or into the workspace. An execution root that is
/// a symlink to a directory keeps that directory's files; an output base
/// inside or equal to the workspace keeps the workspace whole; both build
/// with per-action work directories and say why.
#[test]
fn planting_never_deletes_through_links_or_in_the_workspace() {
    let scratch = Scratch::new("local-execroot-guard-");
    let rule = "genrule(name = 'pwd', outs = ['pwd.txt'], local = True, cmd = 'pwd -P > $@')\n";
    let ws = genrule_workspace(&scratch, "ws", rule);
    fs::write(ws.join("keep.txt"), "keep\n").unwrap();
    // X a link to a directory of files.
    let victim = scratch.path().join("victim");
    fs::create_dir_all(&victim).unwrap();
    fs::write(victim.join("precious.txt"), "precious\n").unwrap();
    let linked = scratch.path().join("linked-base");
    fs::create_dir_all(linked.join("execroot")).unwrap();
    std::os::unix::fs::symlink(&victim, linked.join("execroot/_main")).unwrap();
    let inside = ws.join("ob");
    for base in [&linked, &inside, &ws] {
        let flag = format!("--output_base={}", base.display());
        let output = scratch.run(
            "ws",
            &[
                &flag,
                "build",
                "--experimental-builtin-modules=false",
                "//:pwd",
            ],
        );
        let text = stderr(&output);
        assert!(output.status.success(), "{}: {text}", base.display());
        assert!(
            text.contains("cannot prepare the execution root"),
            "{}: {text}",
            base.display()
        );
        assert_eq!(
            fs::read_to_string(victim.join("precious.txt")).unwrap(),
            "precious\n"
        );
        assert_eq!(fs::read_to_string(ws.join("keep.txt")).unwrap(), "keep\n");
        assert_eq!(fs::read_to_string(ws.join("BUILD")).unwrap(), rule);
    }
    assert!(!victim.join("MODULE.bazel").exists());
}

/// The holder side of [`a_command_that_finds_the_lock_held_leaves_the_execution_root_alone`]:
/// a repository rule that signals it is fetching, then waits for the test
/// to take the output base lock.
const HOLD_BZL: &str = "def _hold(rctx):\n    \
    rctx.execute(['sh', '-c', 'touch \"$0/started\"; i=0; \
    while [ ! -e \"$0/go\" ] && [ $i -lt 2400 ]; do sleep 0.05; i=$((i+1)); done', \
    rctx.os.environ['HOLD_MARKS']], timeout = 180)\n    \
    rctx.file('BUILD', \"exports_files(['data.txt'])\\n\")\n    \
    rctx.file('data.txt', 'data\\n')\n\n\
    hold = repository_rule(implementation = _hold)\n";

/// Every entry below `root`: path, kind, inode, and a file's content or a
/// link's text.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, String> {
    let mut found = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory).unwrap() {
            let path = entry.unwrap().path();
            let metadata = fs::symlink_metadata(&path).unwrap();
            let what = if metadata.is_symlink() {
                format!("l {}", fs::read_link(&path).unwrap().display())
            } else if metadata.is_dir() {
                pending.push(path.clone());
                "d".to_owned()
            } else {
                format!("f {}", fs::read_to_string(&path).unwrap())
            };
            found.insert(
                path.strip_prefix(root).unwrap().to_path_buf(),
                format!("{} {what}", metadata.ino()),
            );
        }
    }
    found
}

/// Review S3 (residual): a command that started without a cache (so it
/// took no output base lock) and finds another command holding the lock
/// when its execution starts leaves the execution root alone: no forest,
/// standalone spawns in per-action directories and no output tree
/// publication (the holder's spawns may be running in X). X stays exactly
/// as the holder has it, and the command still works from the cache:
/// `build` succeeds, `run` runs the program from its published cache path.
#[test]
fn a_command_that_finds_the_lock_held_leaves_the_execution_root_alone() {
    let scratch = Scratch::new("local-execroot-held-");
    let ws = genrule_workspace(
        &scratch,
        "ws",
        "load(':defs.bzl', 'tool')\n\
         genrule(name = 'pwd', srcs = ['@hold//:data.txt'], outs = ['pwd.txt'], local = True, \
         cmd = 'pwd -P > $@; cat $< >> $@')\n\
         tool(name = 'tool', data = ['@hold//:data.txt'])\n",
    );
    fs::write(
        ws.join("MODULE.bazel"),
        "module(name = 'main')\nhold = use_repo_rule('//:hold.bzl', 'hold')\nhold(name = 'hold')\n",
    )
    .unwrap();
    fs::write(ws.join("hold.bzl"), HOLD_BZL).unwrap();
    fs::write(
        ws.join("defs.bzl"),
        "def _tool(ctx):\n    exe = ctx.actions.declare_file(ctx.label.name + '.sh')\n    \
         ctx.actions.write(exe, '#!/bin/sh\\necho tool ran \"$0\"\\n', is_executable = True)\n    \
         return [DefaultInfo(executable = exe, runfiles = ctx.runfiles(files = ctx.files.data))]\n\n\
         tool = rule(implementation = _tool, executable = True, \
         attrs = {'data': attr.label_list(allow_files = True)})\n",
    )
    .unwrap();
    for (index, [command, target]) in [["build", "//:pwd"], ["run", "//:tool"]]
        .into_iter()
        .enumerate()
    {
        let cache = scratch.path().join(format!("cache{index}"));
        let base = scratch.path().join(format!("base{index}"));
        let marks = scratch.path().join(format!("marks{index}"));
        fs::create_dir_all(&marks).unwrap();
        let mut child = Command::new(TIMEOUT)
            .args(["--kill-after=5s", "300s", env!("CARGO_BIN_EXE_bazel-rs")])
            .arg("--ignore_all_rc_files")
            .arg(format!("--cache-dir={}", cache.display()))
            .arg(format!("--output_base={}", base.display()))
            .args([command, "--experimental-builtin-modules=false"])
            .arg(format!("--repo_env=HOLD_MARKS={}", marks.display()))
            .arg(target)
            .current_dir(&ws)
            .env("PATH", "/usr/bin:/bin")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        // The command is fetching: it started without a cache, so it took
        // no output base lock.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(240);
        while !marks.join("started").exists() {
            if child.try_wait().unwrap().is_some() || std::time::Instant::now() > deadline {
                let _ = child.kill();
                let output = child.wait_with_output().unwrap();
                panic!("{command}: never fetched @hold: {}", stderr(&output));
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // Another command takes the lock meanwhile, its X holding an
        // output it is producing.
        fs::create_dir_all(&base).unwrap();
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(base.join("lock"))
            .unwrap();
        fs2::FileExt::try_lock_exclusive(&lock).expect("the command took the lock at startup");
        let x = base.join("execroot/_main");
        let bin = x.join("bazel-out/k8-fastbuild/bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("pwd.txt"), "the holder's\n").unwrap();
        let before = snapshot(&x);
        fs::write(marks.join("go"), "").unwrap();
        let output = child.wait_with_output().unwrap();
        let text = stderr(&output);
        assert!(output.status.success(), "{command}: {text}");
        assert!(
            text.contains(
                "bazel-rs: warning: the output base lock is not held (another command holds it): standalone spawns run in per-action directories"
            ),
            "{command}: {text}"
        );
        assert!(
            text.contains(
                "bazel-rs: warning: the output tree below execroot/ is not updated: another command holds the output base lock"
            ),
            "{command}: {text}"
        );
        // Every entry the holder had is untouched; the only new ones are
        // the convenience links' directories (`bazel-out/<cfg>/testlogs`:
        // made before execution, as genuine's
        // OutputDirectoryLinksUtils.createLink makes them), no file or link.
        let after = snapshot(&x);
        for (path, what) in &before {
            assert_eq!(after.get(path), Some(what), "{command}: {}", path.display());
        }
        let added: Vec<(&PathBuf, &String)> = after
            .iter()
            .filter(|(path, _)| !before.contains_key(*path))
            .collect();
        assert!(
            added.iter().all(|(_, what)| what.ends_with(" d")),
            "{command}: {added:?}"
        );
        assert!(
            !x.join("MODULE.bazel").exists(),
            "{command}: a forest was planted"
        );
        if command == "build" {
            // The output, in the cache: run in a per-action directory.
            let mut found = Vec::new();
            for entry in fs::read_dir(cache.join("actions")).unwrap() {
                let path = entry
                    .unwrap()
                    .path()
                    .join("outputs/bazel-out/k8-fastbuild/bin/pwd.txt");
                if let Ok(text) = fs::read_to_string(&path) {
                    found.push(text);
                }
            }
            assert_eq!(found.len(), 1, "{found:?}");
            assert!(
                found[0].starts_with(&format!("{}/work/", cache.display()))
                    && found[0].ends_with("\ndata\n"),
                "{found:?}"
            );
        } else {
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            assert!(
                stdout.starts_with(&format!("tool ran {}/", cache.display()))
                    && stdout.trim_end().ends_with("/tool.sh"),
                "{stdout}\n{text}"
            );
        }
        drop(lock);
    }
}
