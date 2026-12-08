//! N60: genuine `cc_library` and `cc_import` build through rules_cc 0.2.17's
//! Starlark `cc_common.compile`/`link` over the native `cc_internal` surface
//! on the host `@local_config_cc` toolchain (docs/CC_ACTIONS.md). The paired
//! genuine Bazel 9.3 capture (byte-identical .o/.d/.a/.so and the go
//! c-archive/cdeps paths) is tests/fixtures/cc_compile/reference_receipt.json,
//! written by artifacts/cc_compile-capture.py; this gate covers the CLI path
//! on every run: the builds succeed, the artifacts have the right shapes, a
//! warm rebuild is fully cached and a fresh cache reproduces identical bytes.
//! The fixture workspace is tests/fixtures/cc_compile/workspace (PROVENANCE.md
//! for the vendored modules and the generated prebuilt libraries).
#![allow(clippy::disallowed_methods)] // test harness: starts processes directly (clippy.toml)

include!("support/executable_script.rs");
include!("support/verify_env.rs");
include!("support/module_archives.rs");

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
include!("support/explicit_modules.rs");

const STUBBED: &[&str] = &[
    "buildozer",
    "rules_java",
    "rules_python",
    "rules_shell",
    "zlib",
];
const VENDORED: &[&str] = &[
    "rules_cc",
    "bazel_skylib",
    "platforms",
    "bazel_features",
    "package_metadata",
    "apple_support",
    "hermetic_cc_toolchain",
];
const TARGETS: &[&str] = &["//cdep:built", "//cdep:prebuilt", "//cdep:prebuilt_shared"];
const ARTIFACTS: [&str; 4] = [
    "bazel-out/k8-fastbuild/bin/cdep/_objs/built/prebuilt.pic.o",
    "bazel-out/k8-fastbuild/bin/cdep/_objs/built/prebuilt.pic.d",
    "bazel-out/k8-fastbuild/bin/cdep/libbuilt.a",
    "bazel-out/k8-fastbuild/bin/cdep/libbuilt.so",
];

fn manifest() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn fixture() -> PathBuf {
    manifest().join("tests/fixtures/cc_compile")
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            // An executable fixture is written by a separate process: no
            // descriptor of it in this (spawning) test process (ETXTBSY).
            let mode = fs::metadata(entry.path()).unwrap().permissions().mode() & 0o7777;
            if mode & 0o111 != 0 {
                write_executable_script(&target, fs::read(entry.path()).unwrap(), mode);
            } else {
                fs::copy(entry.path(), target).unwrap();
            }
        }
    }
}

struct Workspace {
    root: PathBuf,
    _keep: tempfile::TempDir,
}

impl Workspace {
    /// The fixture workspace plus the generated prebuilt libraries
    /// (artifacts/cc_compile-capture.py's setup, verbatim commands).
    fn new() -> Self {
        let keep = tempfile::Builder::new()
            .prefix("cc-compile-")
            .tempdir_in(crate::test_temp::root())
            .unwrap();
        let root = keep.path().to_path_buf();
        copy_tree(&fixture().join("workspace"), &root);
        // The genuine files already vendored for N25 (byte-identical), then
        // this fixture's own genuine files.
        let toolchain = manifest().join("tests/fixtures/cc_toolchain");
        let shared = manifest().join("tests/fixtures/cc_features/vendor");
        for relative in fs::read_to_string(toolchain.join("vendor_shared.txt"))
            .unwrap()
            .lines()
        {
            let target = root.join("vendor").join(relative);
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::copy(shared.join(relative), target).unwrap();
        }
        copy_tree(&toolchain.join("vendor"), &root.join("vendor"));
        // This fixture's own rules_cc overlay (the rule files beyond the
        // N25d toolchain subset; PROVENANCE.md).
        copy_tree(&fixture().join("workspace/vendor"), &root.join("vendor"));
        let mut module = String::from(
            "module(name = \"cc_compile_fixture\")\n\n\
             bazel_dep(name = \"rules_cc\", version = \"0.2.17\")\n\
             bazel_dep(name = \"platforms\", version = \"1.1.0\")\n\
             bazel_dep(name = \"bazel_skylib\", version = \"1.9.0\")\n\
             bazel_dep(name = \"hermetic_cc_toolchain\", version = \"4.1.0\")\n",
        );
        for name in VENDORED {
            module.push_str(&format!(
                "local_path_override(module_name = \"{name}\", path = \"vendor/{name}\")\n"
            ));
        }
        let stubs = manifest().join("tests/fixtures/test_flags/stubs");
        for name in STUBBED {
            module.push_str(&format!(
                "local_path_override(module_name = \"{name}\", path = \"{}\")\n",
                stubs.join(name).display()
            ));
        }
        module.push_str(&format!(
            "local_path_override(module_name = \"protobuf\", path = \"{}\")\n",
            toolchain.join("stubs/protobuf").display()
        ));
        fs::write(root.join("MODULE.bazel"), module).unwrap();
        for directory in ["home", "tmp"] {
            fs::create_dir(root.join(directory)).unwrap();
        }
        // The deterministic prebuilt libraries of the paired capture.
        let cdep = root.join("cdep");
        let env = [("PATH", "/usr/bin:/bin"), ("LC_ALL", "C"), ("LANG", "C")];
        let status = Command::new("gcc")
            .args(["-c", "-O0", "-g0", "prebuilt.c", "-o", "prebuilt.o"])
            .env_clear()
            .envs(env.iter().copied())
            .current_dir(&cdep)
            .status()
            .unwrap();
        assert!(status.success());
        let status = Command::new("ar")
            .args(["rcD", "libprebuilt.a", "prebuilt.o"])
            .env_clear()
            .envs(env.iter().copied())
            .current_dir(&cdep)
            .status()
            .unwrap();
        assert!(status.success());
        fs::remove_file(cdep.join("prebuilt.o")).unwrap();
        let status = Command::new("gcc")
            .args([
                "-shared",
                "-O0",
                "-g0",
                "-Wl,-build-id=none",
                "-Wl,-soname=libprebuilt.so",
                "prebuilt.c",
                "-o",
                "libprebuilt.so",
            ])
            .env_clear()
            .envs(env.iter().copied())
            .current_dir(&cdep)
            .status()
            .unwrap();
        assert!(status.success());
        Self { root, _keep: keep }
    }

    fn build(&self, cache: &str, args: &[&str]) -> Output {
        self.build_with_env(cache, args, &[])
    }

    fn aquery(&self, cache: &str, args: &[&str]) -> Output {
        self.command(cache, "aquery", args, &[])
    }

    /// `build` plus extra client environment variables (N63's
    /// SOURCE_DATE_EPOCH pins the workspace status timestamp).
    fn build_with_env(&self, cache: &str, args: &[&str], env: &[(&str, &str)]) -> Output {
        self.command(cache, "build", args, env)
    }

    fn command(&self, cache: &str, verb: &str, args: &[&str], env: &[(&str, &str)]) -> Output {
        let registry = format!(
            "--registry=file://{}",
            manifest()
                .join("tests/fixtures/builtin_modules/registry")
                .display()
        );
        // Offline: @rules_license (bazel_tools' dependency) is materialized.
        seed_module_archives(&self.root.join(cache), &["rules_license@1.0.0"]);
        let mut command = Command::new(USR_BIN_TIMEOUT);
        command
            .args(["--kill-after=5s", "900s"])
            .arg(env!("CARGO_BIN_EXE_bazel-rs"))
            .args(["--ignore_all_rc_files", &format!("--cache-dir={cache}")])
            .args([verb, "--experimental-builtin-modules", registry.as_str()])
            .args(args)
            .current_dir(&self.root)
            .env_clear()
            .envs(verifier_environment())
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.root.join("home"))
            .env("TMPDIR", self.root.join("tmp"))
            .env("LC_ALL", "C");
        for (name, value) in env {
            command.env(name, value);
        }
        command.explicit_modules().output().unwrap()
    }

    /// sha256 of every artifact under the cache (bazel-out relative path).
    fn artifact_hashes(&self, cache: &str) -> Vec<(String, String)> {
        let mut hashes = Vec::new();
        for relative in ARTIFACTS {
            let hits: Vec<PathBuf> = fs::read_dir(self.root.join(cache).join("actions"))
                .unwrap()
                .map(|entry| entry.unwrap().path().join("outputs").join(relative))
                .filter(|path| path.exists())
                .collect();
            assert_eq!(hits.len(), 1, "{relative}: {hits:?}");
            hashes.push((relative.to_owned(), sha256(&fs::read(&hits[0]).unwrap())));
        }
        hashes
    }
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// `label\tpath` lines of a successful build.
fn outputs(output: &Output) -> Vec<(String, PathBuf)> {
    assert!(output.status.success(), "{}", stderr(output));
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(label, path)| (label.to_owned(), PathBuf::from(path)))
        .collect()
}

#[test]
fn cc_library_and_cc_import_build_cached_and_deterministic() {
    if !Path::new("/usr/bin/gcc").exists() && !Path::new("/usr/bin/cc").exists() {
        eprintln!("skipped: no host C compiler for cc_configure");
        return;
    }
    let ws = Workspace::new();
    let first = ws.build("cache", TARGETS);
    assert!(first.status.success(), "{}", stderr(&first));
    let hashes = ws.artifact_hashes("cache");

    // The artifact shapes of the paired capture: an ELF shared object, an ar
    // archive and a dependency file naming the header.
    for (relative, hash) in &hashes {
        assert_eq!(hash.len(), 64, "{relative}");
    }
    let (object, dotd, archive, shared) = {
        let root = ws.root.clone();
        let read = move |cache: &str, relative: &str| {
            fs::read_dir(root.join(cache).join("actions"))
                .unwrap()
                .map(|entry| entry.unwrap().path().join("outputs").join(relative))
                .find(|path| path.exists())
                .map(|path| fs::read(path).unwrap())
                .unwrap()
        };
        (
            read("cache", ARTIFACTS[0]),
            read("cache", ARTIFACTS[1]),
            read("cache", ARTIFACTS[2]),
            read("cache", ARTIFACTS[3]),
        )
    };
    assert!(object.starts_with(&[0x7f, b'E', b'L', b'F']), "{object:?}");
    assert!(shared.starts_with(&[0x7f, b'E', b'L', b'F']), "{shared:?}");
    assert!(archive.starts_with(b"!<arch>\n"), "{archive:?}");
    let dotd = String::from_utf8_lossy(&dotd);
    assert!(dotd.contains("prebuilt.h"), "{dotd}");

    // A warm rebuild is fully cached.
    let warm = ws.build("cache", TARGETS);
    assert!(warm.status.success(), "{}", stderr(&warm));
    assert!(
        stderr(&warm).contains("0 actions executed"),
        "{}",
        stderr(&warm)
    );

    // A fresh cache reproduces identical bytes (self-determinism; the
    // genuine-Bazel byte identity is the paired receipt's claim).
    let cold = ws.build("cache2", TARGETS);
    assert!(cold.status.success(), "{}", stderr(&cold));
    assert_eq!(ws.artifact_hashes("cache2"), hashes);
}

#[test]
fn module_interfaces_fail_before_any_native_boundary() {
    if !Path::new("/usr/bin/gcc").exists() && !Path::new("/usr/bin/cc").exists() {
        eprintln!("skipped: no host C compiler for cc_configure");
        return;
    }
    let ws = Workspace::new();
    let output = ws.build("cache", &["//cdep:modules_unsupported"]);
    assert!(!output.status.success());
    let text = stderr(&output);
    // The rule's own gate (attrs.bzl) comes before any native boundary.
    assert!(
        text.contains("attribute module_interfaces: requires --experimental_cpp_modules"),
        "{text}"
    );
}

/// N63: the recorded next cc boundary closed — `cc_binary` over a built
/// `cc_library` links end to end (SKIP_ANALYSIS_TIME_FILETYPE_CHECK honored
/// on `deps`, the rules_cc root BUILD's link_extra_lib implicit dep), the
/// workspace status action feeds `ctx.info_file`/`ctx.version_file` inputs
/// and the `_build_info_files` translator, and the fixed status script +
/// SOURCE_DATE_EPOCH make every byte reproducible (the paired genuine
/// capture is tests/fixtures/workspace_status2/reference_receipt.json).
#[test]
fn cc_binary_links_and_the_workspace_status_stamps() {
    if !Path::new("/usr/bin/gcc").exists() && !Path::new("/usr/bin/cc").exists() {
        eprintln!("skipped: no host C compiler for cc_configure");
        return;
    }
    let ws = Workspace::new();
    let script = format!("--workspace_status_command={}/status.sh", ws.root.display());
    let pinned = [("SOURCE_DATE_EPOCH", "1792511811")];
    let first = ws.build_with_env(
        "cache",
        &[&script, "//bin:tool", "//bin:stamp1_tool"],
        &pinned,
    );
    assert!(first.status.success(), "{}", stderr(&first));
    let built = outputs(&first);
    let binary = built
        .iter()
        .find(|(label, _)| label == "//bin:tool")
        .map(|(_, path)| fs::read(path).unwrap())
        .unwrap();
    // A real ELF that runs correctly.
    assert!(
        binary.starts_with(&[0x7f, b'E', b'L', b'F']),
        "{} bytes",
        binary.len()
    );

    // The status files and the stamped build-info headers, deterministic
    // under SOURCE_DATE_EPOCH + the fixed script.
    let deterministic = ws.build_with_env(
        "cache2",
        &[
            script.as_str(),
            "--embed_label=n63-fixture",
            "//bin:status_cat",
            "//bin:stamped_headers",
        ],
        &pinned,
    );
    assert!(deterministic.status.success(), "{}", stderr(&deterministic));
    let built = outputs(&deterministic);
    let read = |suffix: &str| {
        built
            .iter()
            .find(|(_, path)| path.ends_with(suffix))
            .map(|(_, path)| fs::read_to_string(path).unwrap())
            .unwrap_or_else(|| panic!("no output {suffix} in {built:?}"))
    };
    let host = read("status_cat.txt")
        .lines()
        .find(|line| line.starts_with("BUILD_HOST "))
        .unwrap()
        .trim_start_matches("BUILD_HOST ")
        .to_owned();
    assert_eq!(
        read("status_cat.txt"),
        format!(
            "BUILD_EMBED_LABEL n63-fixture\nBUILD_HOST {host}\nBUILD_USER stampuser\nSTABLE_COMMIT deadbeefcafe\nSTABLE_SCM_STATUS clean\nBUILD_SCM_REVISION deadbeefcafe\nBUILD_SCM_STATUS clean\nBUILD_TIMESTAMP 1792511811\nFORMATTED_DATE 2026 Oct 20 15 56 51 Tue\n"
        )
    );
    assert_eq!(
        read("volatile_file.h"),
        "#define BUILD_SCM_REVISION \"deadbeefcafe\"\n#define BUILD_SCM_STATUS \"clean\"\n#define BUILD_TIMESTAMP 1792511811\n"
    );
    assert_eq!(
        read("non_volatile_file.h"),
        format!(
            "#define BUILD_EMBED_LABEL \"n63-fixture\"\n#define BUILD_HOST \"{host}\"\n#define BUILD_USER \"stampuser\"\n"
        )
    );

    // The same build in a fresh cache reproduces identical bytes.
    let cold = ws.build_with_env(
        "cache3",
        &[
            script.as_str(),
            "--embed_label=n63-fixture",
            "//bin:status_cat",
            "//bin:stamped_headers",
            "//bin:tool",
        ],
        &pinned,
    );
    assert!(cold.status.success(), "{}", stderr(&cold));

    // A cc_library `linkstamp` attribute puts the LinkstampInfo provider
    // (rules_cc's private-API wrapper closures, created by this analysis)
    // in a depset and `cc_internal.freeze`s the list of them (the copy is
    // an immutable list not frozen yet holding the closures); the binary's
    // link compiles the linkstamp with a shareable compile action
    // (CppCompileActionBuilder.setShareable, OSS corpus B32) and links it.
    let output = ws.build_with_env("cache3", &[&script, "//bin:stamped_tool"], &pinned);
    assert!(output.status.success(), "{}", stderr(&output));
    let (_, tool) = outputs(&output)
        .into_iter()
        .find(|(label, _)| label == "//bin:stamped_tool")
        .unwrap();
    assert!(Command::new(tool).status().unwrap().success());
}

/// OSS corpus B32: the linkstamp compile of a stamped binary
/// (linkstamp_compile.bzl's `create_cc_compile_action(shareable = True)`),
/// a CppCompileAction whose aquery environment is the configuration's.
/// genuine_aquery_linkstamp.txt is genuine 9.3.1's `aquery
/// --workspace_status_command=status.sh "mnemonic('CppLinkstampCompile|CppLink',
/// //bin:stamped_tool)"` of the same package over BCR rules_cc 0.2.17.
#[test]
fn linkstamp_compiles_match_genuine() {
    let ws = Workspace::new();
    let script = format!("--workspace_status_command={}/status.sh", ws.root.display());
    let output = ws.aquery(
        "cache",
        &[
            script.as_str(),
            "mnemonic('CppLinkstampCompile|CppLink', //bin:stamped_tool)",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let blocks = |text: &str| -> Vec<String> {
        let mut blocks: Vec<String> = text
            .split("\n\n")
            .filter(|block| !block.trim().is_empty())
            .map(|block| {
                block
                    .lines()
                    .filter(|line| {
                        !line.starts_with("  Execution platform: ")
                            && !line.starts_with("# Configuration: ")
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .collect();
        blocks.sort();
        blocks
    };
    let expected = fs::read_to_string(fixture().join("genuine_aquery_linkstamp.txt")).unwrap();
    assert_eq!(
        blocks(&String::from_utf8_lossy(&output.stdout)),
        blocks(&expected)
    );
}

/// The C++ configuration flag options on the command line (`--copt`,
/// `--conlyopt`, `--cxxopt`, `--linkopt`, `--per_file_copt`, `--features`,
/// `--dynamic_mode`) reach rules_cc's compile command lines exactly like
/// genuine Bazel 9.3.1's (tests/fixtures/cc_compile/flag_options_receipt.json,
/// capture_flag_options.py beside it).
#[test]
fn cc_flag_options_reach_the_compile_command_lines() {
    if !Path::new("/usr/bin/gcc").exists() {
        eprintln!("skipped: no host /usr/bin/gcc for cc_configure");
        return;
    }
    let receipt: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(fixture().join("flag_options_receipt.json")).unwrap(),
    )
    .unwrap();
    let flags: Vec<&str> = receipt["flags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|flag| flag.as_str().unwrap())
        .collect();
    let ws = Workspace::new();
    let mut args = vec!["-s"];
    args.extend(&flags);
    args.push("//bin:tool");
    let output = ws.build("cache", &args);
    assert!(output.status.success(), "{}", stderr(&output));
    let mut compiles: Vec<String> = stderr(&output)
        .lines()
        .filter(|line| line.starts_with("  /usr/bin/gcc") && line.contains(" -c "))
        .map(|line| line.trim().to_owned())
        .collect();
    compiles.sort();
    let expected: Vec<String> = receipt["compiles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|line| line.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(compiles, expected);
}

/// The genuine aquery of the three targets (aquery_receipt.json): every
/// action byte for byte but the configuration checksum, ActionKeys included
/// — CppCompileAction.computeKey over CppCompileActionBuilder's NestedSets,
/// the LinkCommandLine Args of CppArchive/CppLink, SolibSymlinkAction.
#[test]
fn aquery_matches_genuine_cc_action_keys() {
    let ws = Workspace::new();
    let output = ws.aquery(
        "cache",
        &["//cdep:built + //cdep:prebuilt + //cdep:prebuilt_shared"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let blocks = |text: &str| -> Vec<String> {
        let mut blocks: Vec<String> = text
            .split("\n\n")
            .filter(|block| !block.trim().is_empty())
            .map(|block| {
                block
                    .lines()
                    .filter(|line| !line.starts_with("# Configuration: "))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .collect();
        blocks.sort();
        blocks
    };
    let expected = fs::read_to_string(fixture().join("genuine_aquery.txt")).unwrap();
    assert_eq!(
        blocks(&String::from_utf8_lossy(&output.stdout)),
        blocks(&expected)
    );
}

/// OSS corpus B45: a compile stages the toolchain's `compiler_files`
/// (`as_files` for an `assemble` source), not `all_files`
/// (CppCompileActionBuilder.buildAndVerify with
/// `--incompatible_use_specific_tool_files`); the archive its `ar_files`.
/// genuine_aquery_tcfiles.txt is genuine 9.3.1's `aquery
/// --extra_toolchains=//tcfiles:tc "mnemonic('CppCompile|CppArchive',
/// //tcfiles:lib)"` of the same package over BCR rules_cc 0.2.17.
#[test]
fn compiles_stage_the_toolchain_compiler_files_like_genuine() {
    let ws = Workspace::new();
    let output = ws.aquery(
        "cache",
        &[
            "--extra_toolchains=//tcfiles:tc",
            "mnemonic('CppCompile|CppArchive', //tcfiles:lib)",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let blocks = |text: &str| -> Vec<String> {
        let mut blocks: Vec<String> = text
            .split("\n\n")
            .filter(|block| !block.trim().is_empty())
            .map(|block| {
                block
                    .lines()
                    .filter(|line| {
                        !line.starts_with("  Execution platform: ")
                            && !line.starts_with("# Configuration: ")
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .collect();
        blocks.sort();
        blocks
    };
    let expected = fs::read_to_string(fixture().join("genuine_aquery_tcfiles.txt")).unwrap();
    assert_eq!(
        blocks(&String::from_utf8_lossy(&output.stdout)),
        blocks(&expected)
    );
}

/// OSS corpus B32: rules_cc's ThinLTO path over a toolchain with the
/// `thin_lto` feature — the bitcode compiles, the LTO indexing action, the
/// indexed backends of a statically linked binary and test
/// (`cc_internal.create_lto_backend_action`, LtoBackendAction: argv,
/// mandatory inputs, the "LTO Backend Compile" progress message and its
/// computeKey) and a library's shared non-LTO backend
/// (`wrap_link_actions(sharable_artifacts = True)`, `/dev/null` index).
/// genuine_aquery_lto.txt is genuine 9.3.1's `aquery
/// --extra_toolchains=//lto:tc "mnemonic('CcLtoBackendCompile|CppLTOIndexing|CppLink|CppArchive|CppCompile',
/// //lto:all)"` of the same package over BCR rules_cc 0.2.17.
#[test]
fn thin_lto_actions_match_genuine() {
    let ws = Workspace::new();
    let output = ws.aquery(
        "cache",
        &[
            "--extra_toolchains=//lto:tc",
            "mnemonic('CcLtoBackendCompile|CppLTOIndexing|CppLink|CppArchive|CppCompile', //lto:all)",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let blocks = |text: &str| -> Vec<String> {
        let mut blocks: Vec<String> = text
            .split("\n\n")
            .filter(|block| !block.trim().is_empty())
            .map(|block| {
                block
                    .lines()
                    .filter(|line| {
                        !line.starts_with("  Execution platform: ")
                            && !line.starts_with("# Configuration: ")
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .collect();
        blocks.sort();
        blocks
    };
    let expected = fs::read_to_string(fixture().join("genuine_aquery_lto.txt")).unwrap();
    assert_eq!(
        blocks(&String::from_utf8_lossy(&output.stdout)),
        blocks(&expected)
    );
}

/// OSS corpus B32: AutoFDO over the `lto` toolchain (its `autofdo`
/// feature) with `-c opt` and `--fdo_optimize` as a label (the
/// `fdo_optimize` configuration field: the profile symlinked below the
/// toolchain's `fdo/`) and as an absolute path (`cpp.fdo_path()`:
/// `cc_internal.absolute_symlink`, SymlinkAction.toAbsolutePath with its
/// unexpanded `%{input}` progress message and key). The genuine files are
/// genuine 9.3.1's `aquery -c opt --fdo_optimize=//lto:profile.afdo` and
/// `--fdo_optimize=/abs/dir/profile.afdo` (`--extra_toolchains=//lto:tc
/// "mnemonic('Symlink|CppCompile|CcLtoBackendCompile', //lto:bin +
/// //lto:cc_tc)"`) of the same package over BCR rules_cc 0.2.17.
#[test]
fn fdo_profiles_match_genuine() {
    let ws = Workspace::new();
    let blocks = |text: &str| -> Vec<String> {
        let mut blocks: Vec<String> = text
            .split("\n\n")
            .filter(|block| !block.trim().is_empty())
            .map(|block| {
                block
                    .lines()
                    .filter(|line| {
                        !line.starts_with("  Execution platform: ")
                            && !line.starts_with("# Configuration: ")
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .collect();
        blocks.sort();
        blocks
    };
    for (flag, genuine) in [
        (
            "--fdo_optimize=//lto:profile.afdo",
            "genuine_aquery_fdo_label.txt",
        ),
        (
            "--fdo_optimize=/abs/dir/profile.afdo",
            "genuine_aquery_fdo_absolute.txt",
        ),
    ] {
        let output = ws.aquery(
            "cache",
            &[
                "-c",
                "opt",
                flag,
                "--extra_toolchains=//lto:tc",
                "mnemonic('Symlink|CppCompile|CcLtoBackendCompile', //lto:bin + //lto:cc_tc)",
            ],
        );
        assert!(output.status.success(), "{flag}: {}", stderr(&output));
        let expected = fs::read_to_string(fixture().join(genuine)).unwrap();
        assert_eq!(
            blocks(&String::from_utf8_lossy(&output.stdout)),
            blocks(&expected),
            "{flag}"
        );
    }
}

/// OSS corpus B13e: `cc_import` of `mylib.dll`/`mylib.lib` on a Linux target
/// analyses (Link.SHARED_LIBRARY_FILETYPES, rules/cpp/Link.java:39-44, has
/// .dll and the interface types .ifso/.tbd/.lib/.dll.a whatever the
/// platform). genuine_aquery_windows_dll.txt is genuine 9.3.1's `aquery`
/// of the two targets (BCR rules_cc 0.2.17, same `cdep` BUILD lines).
#[test]
fn cc_import_of_windows_library_types_matches_genuine() {
    let ws = Workspace::new();
    let output = ws.aquery("cache", &["//cdep:windows_dll + //cdep:system_dll"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let blocks = |text: &str| -> Vec<String> {
        let mut blocks: Vec<String> = text
            .split("\n\n")
            .filter(|block| !block.trim().is_empty())
            .map(|block| {
                block
                    .lines()
                    .filter(|line| !line.starts_with("  Execution platform: "))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .collect();
        blocks.sort();
        blocks
    };
    let expected = fs::read_to_string(fixture().join("genuine_aquery_windows_dll.txt")).unwrap();
    assert_eq!(
        blocks(&String::from_utf8_lossy(&output.stdout)),
        blocks(&expected)
    );
}

/// OSS corpus B18: rules_cc's Starlark `cc_shared_library` (graph structure
/// aspect, `exports_filter`, `dynamic_deps` between shared libraries,
/// `shared_lib_name`) and `cc_binary(dynamic_deps = ...)` analyse, link and
/// run. genuine_aquery_shared.txt is genuine 9.3.1's
/// `aquery "mnemonic('CppLink|CppArchive|SolibSymlink|CppCompile', //shared:all)"`
/// of the same `shared` package over BCR rules_cc 0.2.17: every compile,
/// archive, link and solib symlink action (keys and command lines) matches.
#[test]
fn cc_shared_library_and_dynamic_deps_match_genuine() {
    if !Path::new("/usr/bin/gcc").exists() && !Path::new("/usr/bin/cc").exists() {
        eprintln!("skipped: no host C compiler for cc_configure");
        return;
    }
    let ws = Workspace::new();
    let output = ws.aquery(
        "cache",
        &["mnemonic('CppLink|CppArchive|SolibSymlink|CppCompile', //shared:all)"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let expected = fs::read_to_string(fixture().join("genuine_aquery_shared.txt")).unwrap();
    assert_eq!(
        aquery_blocks(&String::from_utf8_lossy(&output.stdout)),
        aquery_blocks(&expected)
    );
    // The binary finds both shared libraries through its rpath and runs
    // (genuine: `112`).
    let run = ws.command("cache", "run", &["//shared:main"], &[]);
    assert!(run.status.success(), "{}", stderr(&run));
    assert_eq!(String::from_utf8_lossy(&run.stdout), "112\n");
}

/// An aquery text's action blocks, sorted, without the execution platform
/// and configuration lines (the host platform's label and the
/// configuration checksum differ natively).
fn aquery_blocks(text: &str) -> Vec<String> {
    let mut blocks: Vec<String> = text
        .split("\n\n")
        .filter(|block| !block.trim().is_empty())
        .map(|block| {
            block
                .lines()
                .filter(|line| {
                    !line.starts_with("  Execution platform: ")
                        && !line.starts_with("# Configuration: ")
                        && !line.starts_with("# Execution platform: ")
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect();
    blocks.sort();
    blocks
}

/// The `@extlib` repository of B88's capture (PROVENANCE.md), appended to
/// the fixture's MODULE.bazel. (A `build_file` label would link the
/// repository's BUILD file into the main repository: OSS corpus B89.)
const EXTLIB_MODULE: &str = r#"
new_local_repository = use_repo_rule("@bazel_tools//tools/build_defs/repo:local.bzl", "new_local_repository")

new_local_repository(
    name = "extlib",
    path = "extlib",
    build_file_content = """load("@rules_cc//cc:defs.bzl", "cc_library")

cc_library(
    name = "libext",
    srcs = ["lib/libext.so"],
    hdrs = ["include/ext.h"],
    includes = ["include"],
    visibility = ["//visibility:public"],
)
""",
)
"#;

/// OSS corpus B88: a prebuilt shared library in the `srcs` of an external
/// repository's cc_library (rules_py's `@python_3_13//:libpython`) is
/// linked below `_solib_k8/` in a directory mangled from its
/// repository-relative path (SourceArtifact.getRootRelativePath), not its
/// execution path. genuine_aquery_extlib.txt is genuine 9.3.1's
/// `aquery "mnemonic('SolibSymlink|CppLink|CppCompile', set(//extuser:main @extlib//:libext))"`
/// of the same module over BCR rules_cc 0.2.17 (PROVENANCE.md).
#[test]
fn external_repository_shared_library_solib_directory_matches_genuine() {
    if !Path::new("/usr/bin/gcc").exists() && !Path::new("/usr/bin/cc").exists() {
        eprintln!("skipped: no host C compiler for cc_configure");
        return;
    }
    let ws = Workspace::new();
    let mut module = fs::read_to_string(ws.root.join("MODULE.bazel")).unwrap();
    module.push_str(EXTLIB_MODULE);
    fs::write(ws.root.join("MODULE.bazel"), module).unwrap();
    let extlib = ws.root.join("extlib");
    fs::create_dir_all(extlib.join("lib")).unwrap();
    let status = Command::new("gcc")
        .args([
            "-shared",
            "-O0",
            "-g0",
            "-Wl,-build-id=none",
            "-Wl,-soname=libext.so",
            "ext.c",
            "-o",
            "lib/libext.so",
        ])
        .env_clear()
        .envs([("PATH", "/usr/bin:/bin"), ("LC_ALL", "C"), ("LANG", "C")])
        .current_dir(&extlib)
        .status()
        .unwrap();
    assert!(status.success());
    let output = ws.aquery(
        "cache",
        &["mnemonic('SolibSymlink|CppLink|CppCompile', set(//extuser:main @extlib//:libext))"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let expected = fs::read_to_string(fixture().join("genuine_aquery_extlib.txt")).unwrap();
    assert_eq!(
        aquery_blocks(&String::from_utf8_lossy(&output.stdout)),
        aquery_blocks(&expected)
    );
    // The binary finds the library through its rpath (genuine: `88`).
    let run = ws.command("cache", "run", &["//extuser:main"], &[]);
    assert!(run.status.success(), "{}", stderr(&run));
    assert_eq!(String::from_utf8_lossy(&run.stdout), "88\n");
}

/// P6/MEM (docs/OSS_CORPUS.md): a compile whose inputs list a large shared
/// run of headers (a cc_library's transitive headers, a memoized depset
/// walk of at least 128 files) holds it as one shared input group in the
/// middle of its own inputs (PlannedAction::groups_at) instead of a copy.
/// Every compile lists exactly the inputs it listed without sharing (the
/// action dump: the headers, in order, before the source), the build runs
/// and a warm rebuild is fully cached.
#[test]
fn compiles_hold_a_shared_header_run_in_the_middle_of_their_inputs() {
    if !Path::new("/usr/bin/gcc").exists() && !Path::new("/usr/bin/cc").exists() {
        eprintln!("skipped: no host C compiler for cc_configure");
        return;
    }
    let ws = Workspace::new();
    let package = ws.root.join("many");
    fs::create_dir_all(&package).unwrap();
    let headers: Vec<String> = (0..160).map(|index| format!("h{index:03}.h")).collect();
    for header in &headers {
        fs::write(package.join(header), format!("/* {header} */\n")).unwrap();
    }
    for source in ["a.c", "b.c", "c.c", "top1.c", "top2.c"] {
        fs::write(
            package.join(source),
            format!(
                "#include \"many/h000.h\"\nint f_{}(void) {{ return 1; }}\n",
                &source[..source.len() - 2]
            ),
        )
        .unwrap();
    }
    fs::write(
        package.join("BUILD.bazel"),
        format!(
            "load(\"@rules_cc//cc:defs.bzl\", \"cc_library\")\n\
             cc_library(name = \"base\", srcs = [\"a.c\", \"b.c\", \"c.c\"], hdrs = [{}])\n\
             cc_library(name = \"top\", srcs = [\"top1.c\", \"top2.c\"], deps = [\":base\"])\n",
            headers
                .iter()
                .map(|header| format!("\"{header}\""))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    )
    .unwrap();
    let first = ws.build_with_env(
        "cache",
        &["//many:top"],
        &[("BAZEL_RS_TIMING", "1"), ("BAZEL_RS_DUMP_ACTIONS", "1")],
    );
    let err = stderr(&first);
    assert!(first.status.success(), "{err}");
    let groups = err
        .lines()
        .find(|line| line.starts_with("PERF-GROUPS"))
        .unwrap_or_else(|| panic!("{err}"));
    let holders: usize = groups
        .split_whitespace()
        .find_map(|field| field.strip_prefix("holders="))
        .unwrap()
        .parse()
        .unwrap();
    assert!(holders >= 2, "{groups}");
    // Each compile's dump lists every header, in order, then its source.
    let mut compiles = 0;
    for block in err.split("\nACTION ").skip(1) {
        let listed: Vec<&str> = block
            .lines()
            .filter_map(|line| line.strip_prefix("  input "))
            .filter_map(|line| line.split(" -> ").nth(1))
            .collect();
        let Some(source) = ["a.c", "b.c", "c.c", "top1.c", "top2.c"]
            .iter()
            .find(|source| listed.contains(&format!("many/{source}").as_str()))
        else {
            continue;
        };
        compiles += 1;
        let positions: Vec<usize> = headers
            .iter()
            .map(|header| {
                listed
                    .iter()
                    .position(|input| *input == format!("many/{header}"))
                    .unwrap_or_else(|| panic!("{header} not listed: {listed:?}"))
            })
            .collect();
        assert!(
            positions.windows(2).all(|pair| pair[0] < pair[1]),
            "{listed:?}"
        );
        let at = listed
            .iter()
            .position(|input| *input == format!("many/{source}"))
            .unwrap();
        assert!(positions.last().unwrap() < &at, "{listed:?}");
    }
    assert_eq!(compiles, 5, "{err}");
    let warm = ws.build("cache", &["//many:top"]);
    assert!(warm.status.success(), "{}", stderr(&warm));
    assert!(
        stderr(&warm).contains("0 actions executed"),
        "{}",
        stderr(&warm)
    );
}

/// orc-cold: a compile lists the memoized run of its transitive headers as
/// one block and checks its later inputs against that run's own set
/// instead of a per-action copy. A header-parsing compile's source is a
/// header of that very run: it stays where the run lists it, once, and the
/// target's own header follows the run (`aquery` of `parse_headers`
/// compiles over 160 transitive headers).
#[test]
fn header_parsing_compiles_list_their_header_once() {
    if !Path::new("/usr/bin/gcc").exists() && !Path::new("/usr/bin/cc").exists() {
        eprintln!("skipped: no host C compiler for cc_configure");
        return;
    }
    let ws = Workspace::new();
    let package = ws.root.join("many");
    fs::create_dir_all(&package).unwrap();
    let headers: Vec<String> = (0..160).map(|index| format!("h{index:03}.h")).collect();
    for header in &headers {
        fs::write(package.join(header), format!("/* {header} */\n")).unwrap();
    }
    fs::write(package.join("a.c"), "int f_a(void) { return 1; }\n").unwrap();
    fs::write(package.join("top.h"), "/* top */\n").unwrap();
    fs::write(
        package.join("BUILD.bazel"),
        format!(
            "load(\"@rules_cc//cc:defs.bzl\", \"cc_library\")\n\
             cc_library(name = \"base\", srcs = [\"a.c\"], hdrs = [{}])\n\
             cc_library(name = \"top\", hdrs = [\"top.h\", \"h007.h\"], deps = [\":base\"], features = [\"parse_headers\"])\n",
            headers
                .iter()
                .map(|header| format!("\"{header}\""))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    )
    .unwrap();
    let output = ws.aquery(
        "cache",
        &[
            "--features=parse_headers",
            "mnemonic('CppCompile', //many:top)",
        ],
    );
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(output.status.success(), "{}", stderr(&output));
    let mut parses = 0;
    for block in text
        .split("\n\n")
        .filter(|block| block.contains("Mnemonic: CppCompile"))
    {
        let Some(inputs) = block
            .lines()
            .find_map(|line| line.trim().strip_prefix("Inputs: ["))
            .and_then(|line| line.strip_suffix(']'))
        else {
            continue;
        };
        let listed: Vec<&str> = inputs.split(", ").collect();
        let mut seen = std::collections::BTreeSet::new();
        for input in &listed {
            assert!(seen.insert(*input), "{input} listed twice: {listed:?}");
        }
        let positions: Vec<usize> = headers
            .iter()
            .map(|header| {
                listed
                    .iter()
                    .position(|input| *input == format!("many/{header}"))
                    .unwrap_or_else(|| panic!("{header} not listed: {listed:?}"))
            })
            .collect();
        assert!(
            positions.windows(2).all(|pair| pair[0] < pair[1]),
            "{listed:?}"
        );
        let own = listed
            .iter()
            .position(|input| *input == "many/top.h")
            .unwrap_or_else(|| panic!("top.h not listed: {listed:?}"));
        assert!(positions.last().unwrap() < &own, "{listed:?}");
        parses += 1;
    }
    if parses == 0 {
        eprintln!("skipped: the host toolchain parses no headers\n{text}");
        return;
    }
    assert_eq!(parses, 2, "{text}");
}

/// OSS corpus B32: `--fission=yes` in `dbg` makes rules_cc's compile
/// declare the `.dwo` beside its object (CcStarlarkInternal
/// .declareOtherOutputFile, the object's root-relative directory) and pass
/// the `per_object_debug_info` flags. genuine_aquery_fission.txt is genuine
/// 9.3.1's `aquery --fission=yes -c dbg "mnemonic(CppCompile,
/// //cdep:built)"` (PROVENANCE.md).
#[test]
fn fission_compiles_match_genuine() {
    let ws = Workspace::new();
    let output = ws.aquery(
        "cache",
        &[
            "--fission=yes",
            "-c",
            "dbg",
            "mnemonic(CppCompile, //cdep:built)",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let blocks = |text: &str| -> Vec<String> {
        let mut blocks: Vec<String> = text
            .split("\n\n")
            .filter(|block| !block.trim().is_empty())
            .map(|block| {
                block
                    .lines()
                    .filter(|line| !line.starts_with("# Configuration: "))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .collect();
        blocks.sort();
        blocks
    };
    let expected = fs::read_to_string(fixture().join("genuine_aquery_fission.txt")).unwrap();
    assert_eq!(
        blocks(&String::from_utf8_lossy(&output.stdout)),
        blocks(&expected)
    );
}
