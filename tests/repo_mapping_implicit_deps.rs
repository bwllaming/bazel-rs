//! The repo mapping manifest's source repositories include the packages
//! of implicit prerequisites only genuine analyzes (OSS corpus B93/B94):
//! a genrule's `$genrule_setup` (`@bazel_tools//tools/genrule`) makes
//! `bazel_tools` a transitive repository of every dependent — through the
//! genrule's label, its output file or a filegroup over it — while the
//! native genrule embeds genrule-setup.sh instead of depending on it. Under
//! `--collect_code_coverage` a test rule's late-bound
//! `:coverage_report_generator` and a `_lcov_merger`
//! (`configuration_field("coverage", "output_generator")`) analyze
//! `@remote_coverage_tools` (here overridden by a local repository with a
//! dependency of its own), although the native coverage output generator
//! replaces both at run time.
//!
//! tests/fixtures/repo_mapping_implicit_deps (README.md): genuine Bazel
//! 9.3.1's `<target>.repo_mapping` files of the fixture workspace (root
//! module named `zlib`, so bazel_tools' mapping names the root and its
//! line appears once bazel_tools is a transitive repository), compared
//! byte for byte with the native ones.
#![allow(clippy::disallowed_methods)] // test harness: starts processes directly (clippy.toml)
include!("support/temp_root.rs");
include!("support/module_archives.rs");

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/repo_mapping_implicit_deps")
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

struct Workspace(tempfile::TempDir);

impl Workspace {
    fn new(source: &str) -> Self {
        let dir = tempfile::tempdir_in(test_temp::root()).unwrap();
        copy_tree(&fixture().join(source), &dir.path().join("ws"));
        for directory in ["home", "tmp"] {
            fs::create_dir(dir.path().join(directory)).unwrap();
        }
        Self(dir)
    }

    fn ws(&self) -> PathBuf {
        self.0.path().join("ws")
    }

    fn run(&self, args: &[&str]) -> Output {
        let root = self.0.path();
        let mut argv = vec![
            "--ignore_all_rc_files".to_owned(),
            format!("--cache-dir={}", root.join("cache").display()),
        ];
        argv.extend(args.iter().map(|arg| (*arg).to_owned()));
        Command::new(env!("CARGO_BIN_EXE_bazel-rs"))
            .current_dir(self.ws())
            .env_clear()
            .env("BAZEL_RS_PROGRESS", "0")
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root.join("home"))
            .env("TMPDIR", root.join("tmp"))
            .env("BAZEL_RS_CACHE_GC", "off")
            .args(with_builtin_registry(&argv))
            .seeded_archives()
            .output()
            .unwrap()
    }
}

#[test]
fn a_genrules_dependents_list_bazel_tools_in_their_repo_mapping() {
    let ws = Workspace::new("workspace");
    let targets = ["plain", "rule", "output", "group"];
    let labels: Vec<String> = targets.iter().map(|t| format!("//:{t}")).collect();
    let mut args = vec!["build", "--lockfile_mode=off"];
    args.extend(labels.iter().map(String::as_str));
    let out = ws.run(&args);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    for target in targets {
        let native =
            fs::read_to_string(ws.ws().join(format!("bazel-bin/{target}.repo_mapping"))).unwrap();
        let genuine =
            fs::read_to_string(fixture().join(format!("genuine/{target}.repo_mapping"))).unwrap();
        assert_eq!(native, genuine, "{target}.repo_mapping");
    }
}

#[test]
fn coverage_tools_reach_a_tests_repo_mapping_under_coverage() {
    let ws = Workspace::new("coverage_workspace");
    for (case, coverage) in [("plain", false), ("coverage", true)] {
        let mut args = vec!["build", "--lockfile_mode=off", "//:t", "//:m"];
        if coverage {
            args.push("--collect_code_coverage");
        }
        let out = ws.run(&args);
        assert!(
            out.status.success(),
            "{case}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        for target in ["t", "m"] {
            let native =
                fs::read_to_string(ws.ws().join(format!("bazel-bin/{target}.repo_mapping")))
                    .unwrap();
            let genuine =
                fs::read_to_string(fixture().join(format!("genuine/{case}_{target}.repo_mapping")))
                    .unwrap();
            assert_eq!(native, genuine, "{case}: {target}.repo_mapping");
        }
    }
}
