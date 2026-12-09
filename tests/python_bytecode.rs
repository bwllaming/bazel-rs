//! Python bytecode compiled into interpreter trees when the repository
//! store publishes them (docs/PYTHON_BYTECODE.md, P9 a2), end to end with a
//! stand-in interpreter (a `#!` script, accepted under
//! `BAZEL_RS_DEBUG_PYC=scripts`; no real Python needed): the bytecode is a
//! derived part of the tree outside its identity, verified like the rest,
//! and any failure publishes the tree as the repository produced it.

#![allow(clippy::disallowed_methods)] // isolated CLI test harness

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

include!("support/explicit_modules.rs");
include!("support/sealed_trees.rs");

/// A stand-in `bin/python3.13`: writes `stand-in pyc <source>` as the cache
/// file of every source it is given on stdin (NUL-separated), after `pre`.
fn stand_in(pre: &str) -> String {
    format!(
        "#!/bin/sh\nPATH=/usr/bin:/bin\n{pre}\n\
         tr '\\000' '\\n' | while IFS= read -r src; do\n  \
         dir=${{src%/*}}; base=${{src##*/}}\n  mkdir -p \"$dir/__pycache__\"\n  \
         printf 'stand-in pyc %s\\n' \"$src\" > \"$dir/__pycache__/${{base%.py}}.cpython-313.pyc\"\n\
         done\n"
    )
}

/// A workspace whose repository `@py` is an interpreter tree in
/// rules_python's layout with `interpreter` as its `bin/python3.13`.
fn workspace(root: &Path, interpreter: &str) -> PathBuf {
    let ws = root.join("ws");
    fs::create_dir_all(&ws).unwrap();
    fs::write(
        ws.join("MODULE.bazel"),
        "interp = use_repo_rule(\"//:rules.bzl\", \"interp\")\ninterp(name = \"py\")\n",
    )
    .unwrap();
    fs::write(ws.join("BUILD.bazel"), "").unwrap();
    fs::write(
        ws.join("rules.bzl"),
        format!(
            r#"def _interp(rctx):
    rctx.file("bin/python3.13", {interpreter:?}, executable = True)
    rctx.file("lib/python3.13/os.py", "sep = '/'\n", executable = False)
    rctx.file("lib/python3.13/json/__init__.py", "", executable = False)
    rctx.file("BUILD.bazel", """
# rules_python's toolchain files: bytecode excluded (python_repository.bzl).
filegroup(name = "files", srcs = glob(["**"], exclude = ["**/__pycache__/*.pyc*"]))
filegroup(name = "lib", srcs = glob(["lib/**"]))
""")

interp = repository_rule(_interp)
"#
        ),
    )
    .unwrap();
    ws
}

fn run(root: &Path, cache: &str, knob: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_bazel-rs"))
        .arg("--ignore_all_rc_files")
        .arg(format!("--cache-dir={}", root.join(cache).display()))
        .args(args)
        .current_dir(root.join("ws"))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root.join("home"))
        .env("BAZEL_RS_DEBUG_PYC", knob)
        .explicit_modules()
        .output()
        .unwrap()
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The published tree of `@py` in `cache` (its slot's link target).
fn tree(root: &Path, cache: &str) -> PathBuf {
    let slots = root.join(cache).join("repositories/external");
    fs::read_dir(slots)
        .unwrap()
        .filter_map(|entry| fs::read_link(entry.unwrap().path()).ok())
        .map(|target| root.join(cache).join("repositories/external").join(target))
        .map(|target| fs::canonicalize(target).unwrap())
        .find(|tree| tree.join("bin/python3.13").is_file())
        .expect("the @py tree")
}

/// The derived entries the manifest of `tree` records.
fn derived(tree: &Path) -> Vec<String> {
    let identity = tree.file_name().unwrap().to_str().unwrap();
    let manifest = tree
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("manifests")
        .join(format!("{identity}.json"));
    let manifest: serde_json::Value = serde_json::from_slice(&fs::read(manifest).unwrap()).unwrap();
    manifest["files"]
        .as_object()
        .unwrap()
        .iter()
        .filter(|(_, entry)| entry["derived"] == true)
        .map(|(name, _)| name.clone())
        .collect()
}

fn temp_root(name: &str) -> tempfile::TempDir {
    let temp = tempfile::Builder::new()
        .prefix(name)
        .tempdir_in(test_temp::root())
        .unwrap();
    fs::create_dir(temp.path().join("home")).unwrap();
    temp
}

const PYC: &str = "lib/python3.13/json/__pycache__/__init__.cpython-313.pyc";

#[test]
fn bytecode_is_derived_outside_the_identity_and_verified() {
    let temp = temp_root("python-bytecode-");
    let root = temp.path();
    workspace(root, &stand_in(""));
    let compiled = run(root, "on", "scripts", &["build", "@py//:files"]);
    assert_success(&compiled);
    let plain = run(root, "off", "off", &["build", "@py//:files"]);
    assert_success(&plain);
    let (on, off) = (tree(root, "on"), tree(root, "off"));
    // One identity with and without the bytecode.
    assert_eq!(on.file_name(), off.file_name());
    assert_eq!(
        derived(&on),
        [
            "lib/python3.13/__pycache__",
            "lib/python3.13/__pycache__/os.cpython-313.pyc",
            "lib/python3.13/json/__pycache__",
            PYC,
        ]
    );
    assert!(derived(&off).is_empty());
    assert!(!off.join("lib/python3.13/__pycache__").exists());
    assert_eq!(
        fs::read_to_string(on.join(PYC)).unwrap(),
        "stand-in pyc lib/python3.13/json/__init__.py\n"
    );
    // rules_python's glob never sees bytecode; a glob without its exclude
    // sees it from the first build on (genuine: once a process wrote it).
    let files = run(
        root,
        "on",
        "scripts",
        &["query", "labels(srcs, @py//:files)"],
    );
    assert_success(&files);
    assert!(!String::from_utf8_lossy(&files.stdout).contains("__pycache__"));
    let lib = run(root, "on", "scripts", &["query", "labels(srcs, @py//:lib)"]);
    assert_success(&lib);
    assert!(
        String::from_utf8_lossy(&lib.stdout)
            .contains("@py//:lib/python3.13/__pycache__/os.cpython-313.pyc"),
        "{}",
        String::from_utf8_lossy(&lib.stdout)
    );
    // A tampered derived file is a mismatch: the repository is fetched
    // again and its bytecode compiled anew.
    sealed_trees::tampering(&on.join(PYC), || {
        fs::write(on.join(PYC), "planted\n").unwrap()
    });
    let again = run(root, "on", "scripts", &["build", "@py//:files"]);
    assert_success(&again);
    let republished = tree(root, "on");
    assert_eq!(republished, on);
    assert_eq!(
        fs::read_to_string(on.join(PYC)).unwrap(),
        "stand-in pyc lib/python3.13/json/__init__.py\n"
    );
    for cache in ["on", "off"] {
        sealed_trees::remove_tree(root.join(cache)).unwrap();
    }
}

#[test]
fn a_failing_compile_publishes_the_tree_as_produced() {
    let temp = temp_root("python-bytecode-failing-");
    let root = temp.path();
    workspace(
        root,
        &stand_in("mkdir -p lib/python3.13/__pycache__; echo > lib/python3.13/stray; exit 1"),
    );
    let output = run(root, "cache", "scripts", &["build", "@py//:files"]);
    assert_success(&output);
    let tree = tree(root, "cache");
    assert!(derived(&tree).is_empty());
    assert!(!tree.join("lib/python3.13/__pycache__").exists());
    assert!(!tree.join("lib/python3.13/stray").exists());
    sealed_trees::remove_tree(root.join("cache")).unwrap();
    // A compile that changes what the repository produced fails the fetch.
    workspace(root, &stand_in("echo changed >> lib/python3.13/os.py"));
    let output = run(root, "cache", "scripts", &["build", "@py//:files"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("lib/python3.13/os.py changed while its Python bytecode was compiled"),
        "{stderr}"
    );
    sealed_trees::remove_tree(root.join("cache")).unwrap();
}
