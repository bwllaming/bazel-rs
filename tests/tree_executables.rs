//! A generated File executable that is an `actions.symlink` alias of a file
//! of an external repository runs through a symlink into that repository's
//! published tree (docs/HARDLINK_STAGING.md, "Repository files: links into
//! their tree"): a program that locates its installation from its own
//! resolved path — CPython's prefix search from `realpath(argv[0])`, here
//! `readlink -f "$0"` — finds the repository beside it, as it does through
//! Bazel's symlinked sandbox and execroot, under both strategies.
//!
//! rules_python 1.7's PyCompile runs
//! `bazel-out/<exec>/bin/external/rules_python+/python/private/python3`, an
//! `actions.symlink` of the hermetic interpreter
//! (py_exec_tools_toolchain.bzl `current_interpreter_executable`). Staged as
//! a hardlinked blob, it resolved to itself and failed with `Could not find
//! platform independent libraries <prefix>` / `No module named 'encodings'`.
//!
//! Every other file of an external repository a process sees — an input at
//! its own path, a tool's runfile, a test's runfile — is such a link as well
//! (`runfiles_and_inputs_of_repository_files_link_into_their_repository`,
//! pinned by a genuine capture): rules_nodejs's `bin/node` wrapper follows
//! its own links to run the undeclared `nodejs/bin/node` beside it.
#![allow(clippy::disallowed_methods)] // test harness: starts processes directly (clippy.toml)

use std::fs;
include!("support/temp_root.rs");
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

include!("support/executable_script.rs");
include!("support/module_archives.rs");

const MODULE: &str = r##"module(name = "tree_executables")

tool_repo = use_repo_rule("//:repo.bzl", "tool_repo")

tool_repo(name = "tools")
"##;

/// An installation that finds its data relative to its resolved location,
/// like a hermetic interpreter's `bin/python3` and `lib/python3.X/`.
const REPO: &str = r##"def _impl(ctx):
    ctx.file(
        "bin/tool",
        "#!/bin/sh\nhome=$(dirname \"$(dirname \"$(readlink -f \"$0\")\")\")\ncat \"$home/lib/landmark\" > \"$1\"\n",
        executable = True,
    )
    ctx.file("lib/landmark", "found beside the resolved executable\n")
    ctx.file("BUILD.bazel", 'exports_files(["bin/tool", "lib/landmark"])\n')

tool_repo = repository_rule(_impl)
"##;

const DEFS: &str = r##"def _aliased_impl(ctx):
    # rules_python's current_interpreter_executable: an executable named
    # after the interpreter, symlinked to it; its runfiles carry the
    # installation, which the program never looks at.
    executable = ctx.actions.declare_file(ctx.label.name + "/tool")
    ctx.actions.symlink(output = executable, target_file = ctx.file.tool, is_executable = True)
    out = ctx.actions.declare_file(ctx.label.name + ".txt")
    ctx.actions.run(
        executable = executable,
        arguments = [out.path],
        outputs = [out],
        tools = ctx.files.data,
        mnemonic = "RunTool",
    )
    return [DefaultInfo(files = depset([out]))]

aliased = rule(
    _aliased_impl,
    attrs = {
        "tool": attr.label(allow_single_file = True, cfg = "exec"),
        "data": attr.label_list(allow_files = True, cfg = "exec"),
    },
)

def _direct_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".txt")
    ctx.actions.run(
        executable = ctx.file.tool,
        arguments = [out.path],
        outputs = [out],
        tools = ctx.files.data,
        mnemonic = "RunTool",
    )
    return [DefaultInfo(files = depset([out]))]

direct = rule(
    _direct_impl,
    attrs = {
        "tool": attr.label(allow_single_file = True, cfg = "exec"),
        "data": attr.label_list(allow_files = True, cfg = "exec"),
    },
)
"##;

const BUILD: &str = r##"load(":defs.bzl", "aliased", "direct")

aliased(name = "aliased", tool = "@tools//:bin/tool")

# At its own execution path the executable is a link into the repository
# too, like any file of the repository a process sees.
direct(name = "direct", tool = "@tools//:bin/tool", data = ["@tools//:lib/landmark"])

# An alias of a workspace source runs as a live link to the source once the
# source is settled (docs/INPUT_MODES.md), else as its blob; an alias of a
# generated file keeps hardlink staging in a sandbox, and is the link to its
# target's execution root path standalone (B103, docs/LOCAL_EXECROOT.md),
# as SymlinkAction leaves it in genuine's execution root.
aliased(name = "aliased_source", tool = "probe.sh")

genrule(
    name = "generated_probe",
    srcs = ["probe.sh"],
    outs = ["generated_probe.sh"],
    cmd = "cp $(location probe.sh) $@",
    executable = True,
)

aliased(name = "aliased_output", tool = ":generated_probe")
"##;

/// Reports whether the program runs as a link or as a regular file.
const PROBE: &str = "#!/bin/sh\nif [ -L \"$0\" ]; then echo link; else echo file; fi > \"$1\"\n";

struct Workspace(tempfile::TempDir);

impl Drop for Workspace {
    fn drop(&mut self) {
        // Published outputs and repository trees may be read-only.
        let _ = Command::new("chmod")
            .args(["-R", "u+w"])
            .arg(self.path())
            .status();
    }
}

impl Workspace {
    fn new() -> Self {
        let ws = Self(
            tempfile::Builder::new()
                .prefix("tree-executables-cli-")
                .tempdir_in(crate::test_temp::root())
                .unwrap(),
        );
        for (name, text) in [
            ("MODULE.bazel", MODULE),
            ("repo.bzl", REPO),
            ("defs.bzl", DEFS),
            ("BUILD.bazel", BUILD),
        ] {
            fs::write(ws.path().join(name), text).unwrap();
        }
        // Not fs::write for an executable: see write_executable_script
        // (ETXTBSY).
        write_executable_script(&ws.path().join("probe.sh"), PROBE, 0o755);
        ws
    }

    fn path(&self) -> &Path {
        self.0.path()
    }

    fn run(&self, cache: &str, args: &[&str]) -> Output {
        let output = Command::new(TIMEOUT)
            .args(["--kill-after=5s", "120s", env!("CARGO_BIN_EXE_bazel-rs")])
            .args(["--ignore_all_rc_files", &format!("--cache-dir={cache}")])
            .args(args)
            .current_dir(self.path())
            .seeded_archives()
            .output()
            .unwrap();
        assert_ne!(output.status.code(), Some(124), "CLI timed out: {args:?}");
        output
    }
}

#[test]
fn aliased_repository_executables_resolve_into_their_repository() {
    let ws = Workspace::new();
    for (cache, strategy) in [("sandboxed", None), ("standalone", Some("standalone"))] {
        // The built-in modules (the default) from the offline registry.
        let mut args = vec!["build".to_owned(), builtin_registry_flag()];
        if let Some(strategy) = strategy {
            args.push(format!("--spawn_strategy={strategy}"));
        }
        args.extend(
            [
                "//:aliased",
                "//:direct",
                "//:aliased_source",
                "//:aliased_output",
            ]
            .map(str::to_owned),
        );
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        // The default host platform materializes @platforms: offline.
        seed_module_archives(&ws.path().join(cache), &["platforms@1.0.0"]);
        let output = ws.run(cache, &args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{cache}: {stderr}");
        let mode = if strategy.is_some() {
            "not sandboxed"
        } else {
            "sandboxed"
        };
        assert!(
            stderr.contains(&format!("(experimental local execution; {mode})")),
            "{cache}: {stderr}"
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        for (name, expected) in [
            ("aliased", "found beside the resolved executable\n"),
            ("direct", "found beside the resolved executable\n"),
            ("aliased_source", "link\n"),
            (
                "aliased_output",
                if strategy.is_some() {
                    "link\n"
                } else {
                    "file\n"
                },
            ),
        ] {
            let path = stdout
                .lines()
                .filter_map(|line| line.split_once('\t'))
                .map(|(_, path)| path)
                .find(|path| path.ends_with(&format!("/{name}.txt")))
                .unwrap_or_else(|| panic!("{cache}: no {name}.txt in {stdout}"));
            let found = fs::read_to_string(path).unwrap();
            // A source written less than the racy margin before its action
            // ran is staged as its blob (stage_live_link).
            if name == "aliased_source" && found == "file\n" {
                continue;
            }
            assert_eq!(found, expected, "{cache} {name}");
        }
    }
}

/// How a spawn sees a file of an external repository, pinned by a genuine
/// capture (tests/fixtures/runfiles_repo_links: capture.py,
/// reference_receipt.json): a test's runfile, an input run at its execution
/// path and a tool's runfile in an action, each rules_nodejs's
/// readlink-resolving `bin/node` wrapper that runs its undeclared sibling
/// `bin/real/tool`, standalone and sandboxed. The runfiles are symlinks and
/// every wrapper finds its sibling in the repository tree (bazel-rs staged
/// hardlinked blobs: exit 127, `.../bin/real/tool: No such file or
/// directory`). Genuine's `sandboxed` ran as processwrapper-sandbox on this
/// host.
#[test]
fn runfiles_and_inputs_of_repository_files_link_into_their_repository() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/runfiles_repo_links");
    let receipt: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(fixture.join("reference_receipt.json")).unwrap())
            .unwrap();
    let ws = Workspace(
        tempfile::Builder::new()
            .prefix("runfiles-repo-links-cli-")
            .tempdir_in(crate::test_temp::root())
            .unwrap(),
    );
    for name in ["MODULE.bazel", "BUILD.bazel", "defs.bzl", "repo.bzl"] {
        fs::copy(fixture.join("workspace").join(name), ws.path().join(name)).unwrap();
    }
    write_executable_script(
        &ws.path().join("tool.sh"),
        fs::read_to_string(fixture.join("workspace/tool.sh")).unwrap(),
        0o755,
    );
    let mut rows = Vec::new();
    for strategy in ["standalone", "sandboxed"] {
        seed_module_archives(&ws.path().join(strategy), &["platforms@1.0.0"]);
        let args = [
            "test".to_owned(),
            builtin_registry_flag(),
            format!("--spawn_strategy={strategy}"),
            "--test_output=all".to_owned(),
            "//:all".to_owned(),
        ];
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let output = ws.run(strategy, &args);
        let mut text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success(), "{strategy}: {text}");
        for name in ["input.txt", "tool_runfiles.txt"] {
            text.push_str(&find_output(
                &ws.path().join(strategy).join("actions"),
                name,
            ));
        }
        let lines: Vec<&str> = text
            .lines()
            .filter(|line| {
                ["test_runfile_", "input_", "tool_runfile_"]
                    .iter()
                    .any(|key| line.starts_with(key))
            })
            .collect();
        rows.push(serde_json::json!({"strategy": strategy, "lines": lines}));
    }
    assert_eq!(serde_json::Value::Array(rows), receipt["rows"]);
}

/// The content of the published output file `name` below `directory`.
fn find_output(directory: &Path, name: &str) -> String {
    let mut pending: Vec<PathBuf> = vec![directory.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if entry.file_name() == name {
                return fs::read_to_string(path).unwrap();
            }
        }
    }
    panic!(
        "no published output named {name} under {}",
        directory.display()
    )
}

/// A copy of tests/fixtures/realpath_siblings/workspace in a new temporary
/// workspace.
fn realpath_siblings_workspace(fixture: &Path) -> Workspace {
    let ws = Workspace(
        tempfile::Builder::new()
            .prefix("realpath-siblings-cli-")
            .tempdir_in(crate::test_temp::root())
            .unwrap(),
    );
    for name in [
        "MODULE.bazel",
        "BUILD.bazel",
        "defs.bzl",
        "repo.bzl",
        "wrapper.sh.tpl",
    ] {
        fs::copy(fixture.join("workspace").join(name), ws.path().join(name)).unwrap();
    }
    ws
}

/// The probe lines (`input_*`, `tool_runfile_*`, `test_runfile_*`) of a
/// command's output and its published `names`, sorted and deduplicated.
fn sibling_probe_lines(output: &Output, actions: &Path, names: &[&str]) -> Vec<String> {
    let mut text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    for name in names {
        text.push_str(&find_output(actions, name));
    }
    let lines: std::collections::BTreeSet<String> = text
        .lines()
        .filter(|line| {
            ["input_", "tool_runfile_", "test_runfile_"]
                .iter()
                .any(|key| line.starts_with(key))
        })
        .map(str::to_owned)
        .collect();
    lines.into_iter().collect()
}

/// B78 (docs/REPOSITORY_SIBLING_NAMES.md), pinned by a genuine capture
/// (tests/fixtures/realpath_siblings: capture.py, reference_receipt.json):
/// toolchains_llvm's `cc_wrapper.sh` resolves its own absolute path with
/// `realpath`, goes up two directories and enters the sibling repository by
/// its canonical name — as an action input at its relative and absolute
/// execution path (also from a subdirectory, as rules_go's GoStdlib runs it),
/// as a tool's runfile and as a test's runfile, standalone and sandboxed.
/// Genuine's realpath is `<output_base>/external/<repo>/...`; natively it is
/// the repository's published tree, beside which the executor binds every
/// staged repository by canonical name (before: `could not find the sibling
/// tool` in every absolute case).
#[test]
fn repository_scripts_find_siblings_through_their_resolved_path() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/realpath_siblings");
    let receipt: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(fixture.join("reference_receipt.json")).unwrap())
            .unwrap();
    let ws = realpath_siblings_workspace(&fixture);
    let mut rows = Vec::new();
    for strategy in ["standalone", "sandboxed"] {
        seed_module_archives(&ws.path().join(strategy), &["platforms@1.0.0"]);
        let args = [
            "test".to_owned(),
            builtin_registry_flag(),
            format!("--spawn_strategy={strategy}"),
            "--test_output=all".to_owned(),
            "//:all".to_owned(),
        ];
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let output = ws.run(strategy, &args);
        assert!(
            output.status.success(),
            "{strategy}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let lines = sibling_probe_lines(
            &output,
            &ws.path().join(strategy).join("actions"),
            &["inputs.txt", "tool_runfiles.txt"],
        );
        rows.push(serde_json::json!({"strategy": strategy, "lines": lines}));
    }
    assert_eq!(serde_json::Value::Array(rows), receipt["rows"]);
}

/// Two workspaces sharing one cache with different repositories under one
/// canonical name (`@@+sibling_repo+sib` printing another line): each spawn
/// binds the names it stages before it runs, so after the other workspace's
/// build a new action of the first still finds its own sibling — the name
/// is no per-process or first-come binding.
#[test]
fn sibling_names_follow_the_staged_trees_across_workspaces() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/realpath_siblings");
    let first = realpath_siblings_workspace(&fixture);
    let second = realpath_siblings_workspace(&fixture);
    let repo = second.path().join("repo.bzl");
    let text = fs::read_to_string(&repo).unwrap();
    fs::write(
        &repo,
        text.replace("echo sibling-tool-ran", "echo sibling-tool-ran-v2"),
    )
    .unwrap();
    let cache = first.path().join("shared-cache");
    seed_module_archives(&cache, &["platforms@1.0.0"]);
    let cache = cache.to_str().unwrap();
    let build = |ws: &Workspace, target: &str| {
        let args = [
            "build".to_owned(),
            builtin_registry_flag(),
            target.to_owned(),
        ];
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let output = ws.run(cache, &args);
        assert!(
            output.status.success(),
            "{target}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let absolute = |name: &str| {
        let mut found = Vec::new();
        let mut pending = vec![Path::new(cache).join("actions")];
        while let Some(directory) = pending.pop() {
            for entry in fs::read_dir(&directory).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    pending.push(path);
                } else if entry.file_name() == name {
                    found.extend(
                        fs::read_to_string(&path)
                            .unwrap()
                            .lines()
                            .filter(|line| line.starts_with("input_absolute_ran="))
                            .map(str::to_owned),
                    );
                }
            }
        }
        found.sort();
        found
    };
    build(&first, "//:inputs");
    build(&second, "//:inputs");
    assert_eq!(
        absolute("inputs.txt"),
        [
            "input_absolute_ran=sibling-tool-ran",
            "input_absolute_ran=sibling-tool-ran-v2"
        ]
    );
    // A new action of the first workspace, after the second's build bound
    // the name to its own tree.
    let build_file = first.path().join("BUILD.bazel");
    let text = fs::read_to_string(&build_file).unwrap();
    fs::write(
        &build_file,
        format!(
            "{text}\ngenrule(\n    name = \"again\",\n    srcs = [\"@wrap//:bin/wrapper\", \"@sib//:bin/tool\"],\n    outs = [\"again.txt\"],\n    cmd = \"echo input_absolute_ran=$$($$PWD/$(execpath @wrap//:bin/wrapper) 2>&1 || echo exit $$?) > $@\",\n)\n"
        ),
    )
    .unwrap();
    build(&first, "//:again");
    assert_eq!(
        absolute("again.txt"),
        ["input_absolute_ran=sibling-tool-ran"]
    );
}

/// The CLI started on `ws` with `args` and the cache `cache`, not waited
/// for.
fn start(ws: &Workspace, cache: &str, args: &[&str]) -> std::process::Child {
    Command::new(TIMEOUT)
        .args(["--kill-after=5s", "180s", env!("CARGO_BIN_EXE_bazel-rs")])
        .args(["--ignore_all_rc_files", &format!("--cache-dir={cache}")])
        .args(args)
        .current_dir(ws.path())
        .seeded_archives()
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap()
}

/// Waits (at most two minutes) for `path` to exist.
fn wait_for(path: &Path) {
    for _ in 0..1200 {
        if path.exists() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    panic!("{} never appeared", path.display());
}

/// The concurrency policy of docs/REPOSITORY_SIBLING_NAMES.md: a spawn of
/// one workspace waits (deterministically, on a file) while another
/// workspace sharing the cache, with another tree under the same canonical
/// name, executes an action and so rebinds the name. The waiting spawn then
/// resolves its sibling to the other tree (exactly the hazard): its result
/// is used by its command, with a warning, but persisted nowhere — not in
/// the action cache, not in the disk cache, not as a test result — so the
/// next command executes it again and gets its own sibling. Standalone, so
/// the spawns can touch the test's files.
#[test]
fn results_of_spawns_whose_sibling_names_were_rebound_are_not_persisted() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/realpath_siblings");
    let first = realpath_siblings_workspace(&fixture);
    let second = realpath_siblings_workspace(&fixture);
    let repo = second.path().join("repo.bzl");
    let text = fs::read_to_string(&repo).unwrap();
    fs::write(
        &repo,
        text.replace("echo sibling-tool-ran", "echo sibling-tool-ran-v2"),
    )
    .unwrap();
    let signals = first.path().join("signals");
    fs::create_dir(&signals).unwrap();
    let wait = |name: &str| {
        format!(
            "touch {s}/{name}.started; i=0; while [ ! -e {s}/{name}.go ] && [ $$i -lt 1200 ]; do sleep 0.1; i=$$((i+1)); done",
            s = signals.display()
        )
    };
    let build_file = first.path().join("BUILD.bazel");
    let text = fs::read_to_string(&build_file).unwrap();
    fs::write(
        &build_file,
        format!(
            "{text}\ngenrule(\n    name = \"slow\",\n    srcs = [\"@wrap//:bin/wrapper\", \"@sib//:bin/tool\"],\n    outs = [\"slow.txt\"],\n    cmd = \"{}; echo input_absolute_ran=$$($$PWD/$(execpath @wrap//:bin/wrapper) 2>&1 || echo exit $$?) > $@\",\n)\n",
            wait("action")
        ),
    )
    .unwrap();
    // The test waits too (its script is the probe's, after the wait).
    let defs = first.path().join("defs.bzl");
    let text = fs::read_to_string(&defs).unwrap();
    fs::write(
        &defs,
        text.replace(
            "root=\"{root}\"",
            &format!("{}\nroot=\"{{root}}\"", wait("test").replace("$$", "$")),
        ),
    )
    .unwrap();
    let cache = first.path().join("shared-cache");
    seed_module_archives(&cache, &["platforms@1.0.0"]);
    let disk_cache = first.path().join("disk-cache");
    let disk = format!("--disk_cache={}", disk_cache.display());
    let cache = cache.to_str().unwrap();
    let registry = builtin_registry_flag();
    let finish = |child: std::process::Child| {
        let output = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "{stderr}");
        format!("{}{stderr}", String::from_utf8_lossy(&output.stdout))
    };
    let slow = |name: &str| -> String {
        let path = first.path().join(format!("bazel-bin/{name}"));
        // bazel-bin may be the convenience link or absent: the published
        // output by name otherwise.
        fs::read_to_string(&path)
            .unwrap_or_else(|_| find_output(&Path::new(cache).join("actions"), name))
    };
    let first_args = |command: &str, target: &str| -> Vec<String> {
        vec![
            command.to_owned(),
            registry.clone(),
            "--spawn_strategy=standalone".to_owned(),
            disk.clone(),
            "--test_output=all".to_owned(),
            target.to_owned(),
        ]
    };
    let run_first = |command: &str, target: &str| {
        let args = first_args(command, target);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        finish(start(&first, cache, &args))
    };
    let run_second = |target: &str| {
        let args = ["build".to_owned(), registry.clone(), target.to_owned()];
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        finish(start(&second, cache, &args))
    };

    // An action.
    let args = first_args("build", "//:slow");
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let waiting = start(&first, cache, &args);
    wait_for(&signals.join("action.started"));
    run_second("//:inputs");
    fs::write(signals.join("action.go"), "").unwrap();
    let text = finish(waiting);
    assert!(
        text.contains("WARNING: action '")
            && text.contains("@@+sibling_repo+sib")
            && text.contains("bound to another tree by a concurrent command"),
        "{text}"
    );
    assert_eq!(slow("slow.txt"), "input_absolute_ran=sibling-tool-ran-v2\n");
    // Neither the action cache nor the disk cache kept it.
    let text = run_first("build", "//:slow");
    assert!(text.contains("1 actions executed, 0 cache hits"), "{text}");
    assert!(!text.contains("disk cache hit"), "{text}");
    assert!(!text.contains("WARNING: action"), "{text}");
    assert_eq!(slow("slow.txt"), "input_absolute_ran=sibling-tool-ran\n");
    let text = run_first("build", "//:slow");
    assert!(text.contains("0 actions executed, 1 cache hits"), "{text}");

    // A test.
    let args = first_args("test", "//:probe_test");
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let waiting = start(&first, cache, &args);
    wait_for(&signals.join("test.started"));
    run_second("//:tool_runfiles");
    fs::write(signals.join("test.go"), "").unwrap();
    let text = finish(waiting);
    assert!(
        text.contains("WARNING: the test in")
            && text.contains("@@+sibling_repo+sib")
            && text.contains("bound to another tree by a concurrent command"),
        "{text}"
    );
    assert!(
        text.contains("test_runfile_absolute_ran=sibling-tool-ran-v2"),
        "{text}"
    );
    let text = run_first("test", "//:probe_test");
    assert!(!text.contains("(cached)"), "{text}");
    assert!(
        text.contains("test_runfile_absolute_ran=sibling-tool-ran\n"),
        "{text}"
    );
    let text = run_first("test", "//:probe_test");
    assert!(text.contains("(cached)"), "{text}");
}

/// `run` executes from the published runfiles tree, where nothing was
/// staged: the repositories in it are bound by canonical name before the
/// target runs (a fresh cache: no action staged them before), so the
/// wrapper among its runfiles finds its sibling as in genuine.
#[test]
fn run_binds_the_sibling_names_of_its_runfiles() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/realpath_siblings");
    let ws = realpath_siblings_workspace(&fixture);
    seed_module_archives(&ws.path().join("cache"), &["platforms@1.0.0"]);
    let args = [
        "run".to_owned(),
        builtin_registry_flag(),
        "//:runner".to_owned(),
    ];
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = ws.run("cache", &args);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{text}");
    assert!(
        text.contains("tool_runfile_absolute_ran=sibling-tool-ran\n"),
        "{text}"
    );
}
