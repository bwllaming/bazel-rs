//! docs/CACHE_GC.md: the native cache's garbage collection through the CLI.
//! A scratch workspace (explicit-module profile, offline) with genrules and
//! a repository rule, and an explicit `--cache-dir`: the size budget removes
//! the least recently used entries and a later build re-executes exactly
//! those; builds and collections running at the same time never fail and
//! never see a partial entry; the state of a deleted worktree is swept; a
//! collection killed at any removal step leaves a cache every later build
//! uses correctly; the automatic collection at the end of a command follows
//! the idle delay; above the hard ceiling recently used entries go too; a
//! collection while another command runs removes only what that command
//! cannot be using, and says so; one that cannot run says why.
#![allow(clippy::disallowed_methods)] // test harness: starts processes directly (clippy.toml)
include!("support/verify_env.rs");

use std::fs;
include!("support/temp_root.rs");
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
include!("support/sealed_trees.rs");
include!("support/host_cpu.rs");

const DAY: i64 = 24 * 60 * 60;

const MODULE: &str = "module(name = 'main')\n\
    gen = use_repo_rule('//:repo.bzl', 'gen')\n\
    gen(name = 'gen')\n";

const REPO_RULE: &str = r#"
def _impl(ctx):
    ctx.file("value.txt", "from the repository\n")
    ctx.file("BUILD.bazel", "exports_files(['value.txt'])\n")

gen = repository_rule(_impl)
"#;

const BUILD: &str = r#"
genrule(name = "a", outs = ["a.txt"], cmd = "echo alpha > $@")
genrule(name = "b", outs = ["b.txt"], cmd = "echo beta > $@")
genrule(name = "c", srcs = ["@gen//:value.txt"], outs = ["c.txt"], cmd = "cat $< > $@; echo gamma >> $@")
genrule(name = "d", srcs = [":a", ":b"], outs = ["d.txt"], cmd = "cat $(SRCS) > $@")
genrule(name = "slow", outs = ["slow.txt"], cmd = "sleep 15; echo slow > $@")
genrule(name = "after", srcs = [":slow", ":a"], outs = ["after.txt"], cmd = "cat $(SRCS) > $@")
"#;

struct Fixture {
    base: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let base = tempfile::Builder::new()
            .prefix("cache-gc-")
            .tempdir_in(crate::test_temp::root())
            .unwrap();
        let fixture = Self { base };
        fs::create_dir_all(fixture.home()).unwrap();
        fixture.workspace("ws");
        fixture
    }

    fn base(&self) -> PathBuf {
        fs::canonicalize(self.base.path()).unwrap()
    }

    fn home(&self) -> PathBuf {
        self.base().join("home")
    }

    fn cache(&self) -> PathBuf {
        self.base().join("cache")
    }

    /// A workspace `<base>/<name>` with the fixture's files.
    fn workspace(&self, name: &str) -> PathBuf {
        let root = self.base().join(name);
        fs::create_dir_all(&root).unwrap();
        for (path, content) in [
            ("MODULE.bazel", MODULE),
            ("repo.bzl", REPO_RULE),
            ("BUILD", BUILD),
        ] {
            fs::write(root.join(path), content).unwrap();
        }
        root
    }

    fn command(&self, workspace: &str, args: &[&str], env: &[(&str, &str)]) -> Command {
        let mut command = Command::new(TIMEOUT);
        command
            .args(["--kill-after=5s", "240s"])
            .arg(env!("CARGO_BIN_EXE_bazel-rs"))
            .arg("--ignore_all_rc_files")
            .arg(format!("--cache-dir={}", self.cache().display()))
            .args(args)
            .current_dir(self.base().join(workspace))
            .env_clear()
            .envs(verifier_environment())
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.home())
            .env("TMPDIR", self.home())
            .env("LC_ALL", "C")
            .envs(env.iter().copied());
        command
    }

    fn run(&self, workspace: &str, args: &[&str], env: &[(&str, &str)]) -> Output {
        let output = self.command(workspace, args, env).output().unwrap();
        assert_ne!(output.status.code(), Some(124), "CLI timed out");
        output
    }

    /// A successful build of `targets` in `workspace`: its stderr; every
    /// output has its expected content.
    fn build(&self, workspace: &str, targets: &[&str], extra: &[&str]) -> String {
        let mut args = vec!["build", "--experimental-builtin-modules=false"];
        args.extend_from_slice(extra);
        args.extend_from_slice(targets);
        let output = self.run(workspace, &args, &[]);
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "{stderr}");
        check_outputs(&output);
        stderr
    }

    fn gc(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut all = vec!["gc"];
        all.extend_from_slice(args);
        self.run("ws", &all, env)
    }

    /// Make everything the cache remembers as used look last used `days`
    /// ago: action manifests, test statuses, tree manifests and stamps.
    fn backdate(&self, days: i64) {
        let time = now() - days * DAY;
        let cache = self.cache();
        let mut paths = Vec::new();
        for entry in list(&cache.join("actions")) {
            paths.push(entry.join("manifest.json"));
        }
        paths.extend(list(&cache.join("gc/used")));
        paths.extend(list(&cache.join("repositories/direct/manifests")));
        paths.extend(list(&cache.join("repositories/downloads/sha256")));
        for path in paths {
            set_times(&path, time);
        }
    }
}

fn now() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap()
}

fn set_times(path: &Path, secs: i64) {
    use rustix::fs::{AtFlags, CWD, Timespec, Timestamps};
    let time = Timespec {
        tv_sec: secs,
        tv_nsec: 0,
    };
    let _ = rustix::fs::utimensat(
        CWD,
        path,
        &Timestamps {
            last_access: time,
            last_modification: time,
        },
        AtFlags::SYMLINK_NOFOLLOW,
    );
}

fn list(directory: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .collect();
    paths.sort();
    paths
}

/// Every built output (`label<TAB>path` lines) has the content its genrule
/// writes.
fn check_outputs(output: &Output) {
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let Some((label, path)) = line.split_once('\t') else {
            continue;
        };
        let content = fs::read_to_string(path).unwrap_or_else(|e| panic!("{label} {path}: {e}"));
        let expected = match label {
            "//:a" => "alpha\n",
            "//:b" => "beta\n",
            "//:c" => "from the repository\ngamma\n",
            "//:d" => "alpha\nbeta\n",
            "//:slow" => "slow\n",
            "//:after" => "slow\nalpha\n",
            _ => continue,
        };
        assert_eq!(content, expected, "{label}");
    }
}

fn executed(stderr: &str) -> usize {
    let line = stderr
        .lines()
        .find(|line| line.contains(" actions executed, "))
        .unwrap_or_else(|| panic!("no summary in {stderr}"));
    line.trim_start_matches("bazel-rs: ")
        .split(' ')
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

/// Whether the action cache holds the entry of genrule output `name`.
fn cached(fixture: &Fixture, name: &str) -> bool {
    entry_of(fixture, name).is_some()
}

/// The action cache entry of genrule output `name`.
fn entry_of(fixture: &Fixture, name: &str) -> Option<PathBuf> {
    list(&fixture.cache().join("actions"))
        .into_iter()
        .find(|entry| {
            entry
                .join(host_out("outputs/bazel-out/k8-fastbuild/bin"))
                .join(name)
                .exists()
        })
}

/// The collector's total in a `gc` report (`... of <n> entries, <x> of <total> in`).
fn reported_total(report: &str) -> u64 {
    let line = report
        .lines()
        .find(|line| line.starts_with("Would delete ") || line.starts_with("Deleted "))
        .unwrap_or_else(|| panic!("no summary in {report}"));
    let words: Vec<&str> = line.split(' ').collect();
    let at = words.iter().position(|word| *word == "in").unwrap();
    let number: f64 = words[at - 2].parse().unwrap();
    let unit = match words[at - 1] {
        "B" => 1.0,
        "KiB" => 1024.0,
        "MiB" => 1024.0 * 1024.0,
        other => panic!("unit {other} in {line}"),
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let bytes = (number * unit) as u64;
    bytes
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// The size budget removes the least recently used entries; what was used
/// in the last day stays even under a budget of one byte; a later build
/// re-executes exactly the removed actions and gets the same outputs.
#[test]
fn the_budget_removes_the_least_recently_used_and_builds_execute_them_again() {
    let fixture = Fixture::new();
    fixture.build("ws", &["//:a"], &[]);
    fixture.backdate(3);
    let warm = fixture.build("ws", &["//:b", "//:c"], &[]);
    assert_eq!(executed(&warm), 2, "{warm}");
    // A budget of 60 % of the cache: what was used now (all but //:a's
    // entry) is above it, but below the hard ceiling (twice the budget).
    let total = reported_total(&stdout(&fixture.gc(&["--dry_run"], &[])));
    let budget = format!("--experimental_disk_cache_gc_max_size={}", total * 3 / 5);
    let before = list(&fixture.cache().join("actions")).len();
    let output = fixture.gc(&[&budget], &[]);
    assert!(output.status.success());
    let report = stdout(&output);
    assert!(report.contains("Deleted "), "{report}");
    assert!(report.contains("size budget  "), "{report}");
    assert!(report.contains("hard ceiling "), "{report}");
    let after = list(&fixture.cache().join("actions")).len();
    assert!(after < before, "{before} -> {after}: {report}");
    assert!(!cached(&fixture, "a.txt"), "{report}");
    assert!(cached(&fixture, "b.txt") && cached(&fixture, "c.txt"));
    // The repository tree of //:c was used now: it stays (with its name,
    // docs/REPOSITORY_SIBLING_NAMES.md, which is no tree).
    assert_eq!(
        list(&fixture.cache().join("repositories/direct/trees"))
            .iter()
            .filter(|path| !path.is_symlink())
            .count(),
        1
    );
    // //:a's action went and runs again; //:b and //:c are hits.
    let again = fixture.build("ws", &["//:a", "//:b", "//:c"], &[]);
    assert_eq!(executed(&again), 1, "{again}");
    // A dry run reports and removes nothing.
    let after = list(&fixture.cache().join("actions")).len();
    fixture.backdate(3);
    let output = fixture.gc(&["--dry_run", &budget], &[]);
    assert!(stdout(&output).contains("Would delete "));
    assert_eq!(list(&fixture.cache().join("actions")).len(), after);
    assert!(list(&fixture.cache().join("gc/trash")).is_empty());
}

/// Builds of the same and of other targets and collections that remove
/// everything they may by age, all at once: every build succeeds with the
/// right outputs (an explicit collection waits until no build uses the
/// cache; an automatic one at the end of a build runs concurrently and
/// keeps what the running builds use; a build waits while a collection
/// removes a batch). No size budget: the hard ceiling would remove what a
/// build that has ended printed, before this test reads it.
#[test]
fn builds_and_collections_at_the_same_time_never_fail() {
    let fixture = Fixture::new();
    fixture.build("ws", &["//:a", "//:b", "//:c", "//:d"], &[]);
    for _ in 0..3 {
        fixture.backdate(90);
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for targets in [
                &["//:a", "//:d"][..],
                &["//:b", "//:c"],
                &["//:d"],
                &["//:a", "//:b", "//:c", "//:d"],
            ] {
                let fixture = &fixture;
                handles.push(scope.spawn(move || {
                    fixture.build(
                        "ws",
                        targets,
                        &[
                            "--experimental_disk_cache_gc_idle_delay=0",
                            "--experimental_disk_cache_gc_max_size=0",
                            "--experimental_disk_cache_gc_max_age=1m",
                            "--repo_contents_cache_gc_max_age=1m",
                        ],
                    );
                }));
            }
            for _ in 0..3 {
                let fixture = &fixture;
                handles.push(scope.spawn(move || {
                    let output = fixture.gc(
                        &[
                            "--experimental_disk_cache_gc_max_size=0",
                            "--experimental_disk_cache_gc_max_age=1m",
                            "--repo_contents_cache_gc_max_age=1m",
                        ],
                        &[],
                    );
                    assert!(
                        output.status.success(),
                        "{}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                }));
            }
            for handle in handles {
                handle.join().unwrap();
            }
        });
    }
    // A last collection after everything: the cache is still whole.
    fixture.backdate(90);
    assert!(
        fixture
            .gc(&["--experimental_disk_cache_gc_max_age=1d"], &[])
            .status
            .success()
    );
    let last = fixture.build("ws", &["//:a", "//:b", "//:c", "//:d"], &[]);
    assert_eq!(executed(&last), 4, "{last}");
    assert!(list(&fixture.cache().join("gc/trash")).is_empty());
}

/// The state directory of a worktree whose checkout is gone is removed; a
/// live worktree's stays.
#[test]
fn the_state_of_a_deleted_worktree_is_swept() {
    let fixture = Fixture::new();
    fixture.workspace("other");
    fixture.build("ws", &["//:a"], &[]);
    fixture.build("other", &["//:a"], &[]);
    let states = list(&fixture.cache().join("worktrees"));
    assert_eq!(states.len(), 2, "{states:?}");
    let records = list(&fixture.cache().join("gc/worktrees"));
    assert_eq!(records.len(), 2, "{records:?}");
    // Explicit output bases (startup --output_base): one inside the cache's
    // state directories is recorded and kept while its workspace exists;
    // one outside the cache is never looked at.
    let inside = fixture.cache().join("worktrees/explicit-base");
    let outside = fixture.base().join("outside-base");
    for base in [&inside, &outside] {
        let output = fixture.run(
            "ws",
            &[
                &format!("--output_base={}", base.display()),
                "build",
                "--experimental-builtin-modules=false",
                "//:a",
            ],
            &[],
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(base.is_dir());
    }
    assert!(fixture.cache().join("gc/worktrees/explicit-base").is_file());
    sealed_trees::remove_tree(fixture.base().join("other")).unwrap();
    let output = fixture.gc(&[], &[]);
    assert!(output.status.success());
    let report = stdout(&output);
    assert!(report.contains("worktrees    1 of 1 entries"), "{report}");
    assert!(inside.is_dir() && outside.is_dir());
    let states: Vec<PathBuf> = list(&fixture.cache().join("worktrees"))
        .into_iter()
        .filter(|state| *state != inside)
        .collect();
    assert_eq!(states.len(), 1, "{states:?}");
    assert!(
        states[0]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("ws-")
    );
    assert_eq!(list(&fixture.cache().join("gc/worktrees")).len(), 2);
    fixture.build("ws", &["//:a"], &[]);
    // The explicit base's workspace gone: its state goes too.
    sealed_trees::remove_tree(fixture.base().join("ws")).unwrap();
    fixture.workspace("ws2");
    let output = fixture.run("ws2", &["gc"], &[]);
    assert!(output.status.success());
    assert!(!inside.exists() && outside.is_dir());
}

/// A collection killed at its first, second, ... removal step leaves a
/// cache from which every build gets the right outputs (re-executing what
/// is gone, never trusting a partial entry), and the next collection
/// removes what the killed one left.
#[test]
fn a_killed_collection_leaves_a_cache_that_builds_correctly() {
    let fixture = Fixture::new();
    let all = ["//:a", "//:b", "//:c", "//:d"];
    fixture.build("ws", &all, &[]);
    for step in 1..=8 {
        fixture.backdate(90);
        let step = step.to_string();
        let output = fixture.gc(
            &[
                "--experimental_disk_cache_gc_max_age=1d",
                "--repo_contents_cache_gc_max_age=1d",
            ],
            &[("BAZEL_RS_CACHE_GC_ABORT_AFTER", &step)],
        );
        if output.status.success() {
            // Fewer steps than that: the collection completed.
            break;
        }
        fixture.build("ws", &all, &[]);
    }
    fixture.backdate(90);
    let output = fixture.gc(&["--experimental_disk_cache_gc_max_age=1d"], &[]);
    assert!(output.status.success());
    assert!(list(&fixture.cache().join("gc/trash")).is_empty());
    fixture.build("ws", &all, &[]);
}

/// At the end of a command the collection runs when the last one is at
/// least the idle delay old, and says what it removed.
#[test]
fn commands_collect_at_their_end_after_the_idle_delay() {
    let fixture = Fixture::new();
    let flags = [
        "--experimental_disk_cache_gc_idle_delay=1h",
        "--experimental_disk_cache_gc_max_age=2d",
    ];
    // A new cache is not collected before it is the idle delay old.
    let first = fixture.build("ws", &["//:a"], &flags);
    assert!(!first.contains("cache garbage collection"), "{first}");
    assert!(!fixture.cache().join("gc/stamp").exists());
    // With an idle delay of zero it is: nothing to remove, the stamp.
    let zero = [
        "--experimental_disk_cache_gc_idle_delay=0",
        "--experimental_disk_cache_gc_max_age=2d",
    ];
    let collected = fixture.build("ws", &["//:a"], &zero);
    assert!(
        !collected.contains("cache garbage collection"),
        "{collected}"
    );
    assert!(fixture.cache().join("gc/stamp").is_file());
    fixture.backdate(3);
    // Within the idle delay: no collection.
    let second = fixture.build("ws", &["//:b"], &flags);
    assert!(!second.contains("cache garbage collection"), "{second}");
    assert!(cached(&fixture, "a.txt") && cached(&fixture, "b.txt"));
    // An idle delay of zero: //:a's entry (unused for 3 days) goes.
    let third = fixture.build(
        "ws",
        &["//:b"],
        &[
            "--experimental_disk_cache_gc_idle_delay=0",
            "--experimental_disk_cache_gc_max_age=2d",
        ],
    );
    assert!(
        third.contains("bazel-rs: cache garbage collection: deleted "),
        "{third}"
    );
    assert!(!cached(&fixture, "a.txt") && cached(&fixture, "b.txt"));
    // BAZEL_RS_CACHE_GC=off: never automatically.
    fixture.backdate(3);
    let mut args = vec![
        "build",
        "--experimental-builtin-modules=false",
        "--experimental_disk_cache_gc_idle_delay=0",
        "--experimental_disk_cache_gc_max_age=2d",
        "//:a",
    ];
    let output = fixture.run("ws", &args, &[("BAZEL_RS_CACHE_GC", "off")]);
    assert!(output.status.success());
    assert!(cached(&fixture, "a.txt") && cached(&fixture, "b.txt"));
    // Invalid values fail like genuine's converters.
    args[3] = "--experimental_disk_cache_gc_max_age=2x";
    let output = fixture.run("ws", &args, &[]);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(
            "While parsing option --experimental_disk_cache_gc_max_age=2x: Illegal duration '2x'."
        ),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Above the hard ceiling (twice the budget) entries used within the
/// recent window go too, least recently used first, down to the budget;
/// the command says so; the next build executes them again.
#[test]
fn above_the_hard_ceiling_recently_used_entries_go_too() {
    let fixture = Fixture::new();
    let all = ["//:a", "//:b", "//:c", "//:d"];
    fixture.build("ws", &all, &[]);
    // Marks have the resolution of a second: what changed in the second a
    // command started counts as its own.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    // The collection at the end of a build keeps what that build used.
    let stderr = fixture.build(
        "ws",
        &["//:a", "//:b"],
        &[
            "--experimental_disk_cache_gc_idle_delay=0",
            "--experimental_disk_cache_gc_max_size=1",
        ],
    );
    assert!(
        stderr.contains("bazel-rs: cache garbage collection: deleted "),
        "{stderr}"
    );
    assert!(
        stderr.contains("(budget 1 B, over the hard ceiling of 2 B"),
        "{stderr}"
    );
    assert!(cached(&fixture, "a.txt") && cached(&fixture, "b.txt"));
    assert!(!cached(&fixture, "c.txt") && !cached(&fixture, "d.txt"));
    assert!(fixture.cache().join("gc/pressure").exists());
    // Then everything (but trees) goes.
    let output = fixture.gc(&["--experimental_disk_cache_gc_max_size=1"], &[]);
    let report = stdout(&output);
    assert!(
        report.contains("hard ceiling 2 B (exceeded: recently used entries went too; "),
        "{report}"
    );
    assert!(
        list(&fixture.cache().join("actions")).is_empty(),
        "{report}"
    );
    let again = fixture.build("ws", &all, &[]);
    assert_eq!(executed(&again), 4, "{again}");
}

/// A collection at the end of a command while another command runs (the
/// exclusive lock is busy) removes what that command cannot be using and
/// says so: the running build, which hit //:a's entry before and stages
/// //:a's output from it after the collection, succeeds; trees wait for an
/// exclusive collection.
/// Linux only: concurrent collections read /proc/locks.
#[cfg(target_os = "linux")]
#[test]
fn a_collection_while_another_command_runs_keeps_what_it_uses() {
    let fixture = Fixture::new();
    fixture.build("ws", &["//:a", "//:b", "//:c", "//:d"], &[]);
    fixture.backdate(90);
    let manifest = entry_of(&fixture, "a.txt").unwrap().join("manifest.json");
    let marked = || {
        use std::os::unix::fs::MetadataExt as _;
        fs::metadata(&manifest).is_ok_and(|metadata| metadata.atime() > now() - DAY)
    };
    assert!(!marked());
    let mut running = fixture
        .command(
            "ws",
            &["build", "--experimental-builtin-modules=false", "//:after"],
            &[],
        )
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Its hit of //:a marked the entry.
    let waited = std::time::Instant::now();
    while !marked() {
        assert!(
            running.try_wait().unwrap().is_none(),
            "the build ended early"
        );
        assert!(waited.elapsed().as_secs() < 60, "//:a was never marked");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    // The collecting command runs in another workspace of the cache (the
    // commands of one workspace run one at a time; docs/COMMANDS.md).
    fixture.workspace("ws2");
    let stderr = fixture.build(
        "ws2",
        &["//:b"],
        &[
            "--experimental_disk_cache_gc_idle_delay=0",
            "--experimental_disk_cache_gc_max_age=1d",
        ],
    );
    assert!(
        stderr.contains("; while 1 other command used the cache"),
        "{stderr}"
    );
    assert!(
        cached(&fixture, "a.txt") && cached(&fixture, "b.txt"),
        "{stderr}"
    );
    assert!(
        !cached(&fixture, "c.txt") && !cached(&fixture, "d.txt"),
        "{stderr}"
    );
    assert_eq!(
        list(&fixture.cache().join("repositories/direct/trees"))
            .iter()
            .filter(|path| !path.is_symlink())
            .count(),
        1
    );
    assert!(
        running.try_wait().unwrap().is_none(),
        "the build ended early"
    );
    let output = running.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    check_outputs(&output);
}

/// A due collection that cannot run because a process outside the
/// collection protocol (an earlier binary: the cache lock held shared,
/// registered nowhere) uses the cache says so while the cache is known to
/// be over its budget.
/// Linux only: concurrent collections read /proc/locks.
#[cfg(target_os = "linux")]
#[test]
fn a_collection_that_cannot_run_says_why() {
    let fixture = Fixture::new();
    // The first command makes the cache (and never collects it).
    fixture.build("ws", &["//:a"], &[]);
    fixture.build(
        "ws",
        &["//:a"],
        &[
            "--experimental_disk_cache_gc_idle_delay=0",
            "--experimental_disk_cache_gc_max_size=10G",
        ],
    );
    let stamp = fs::read_to_string(fixture.cache().join("gc/stamp")).unwrap();
    assert!(stamp.contains("\ntotal ") && stamp.contains("\nbudget 10737418240\n"));
    let earlier = fs::File::open(fixture.cache()).unwrap();
    fs2::FileExt::lock_shared(&earlier).unwrap();
    let stderr = fixture.build(
        "ws",
        &["//:b"],
        &[
            "--experimental_disk_cache_gc_idle_delay=0",
            "--experimental_disk_cache_gc_max_size=1",
        ],
    );
    let expected = format!(
        "bazel-rs: cache garbage collection of {} skipped: a bazel-rs process outside the collection protocol (an earlier version?) is using the cache (last measured ",
        fixture.cache().display()
    );
    assert!(stderr.contains(&expected), "{stderr}");
    assert!(stderr.contains(", budget 1 B)"), "{stderr}");
    assert!(cached(&fixture, "a.txt"));
    drop(earlier);
}

const LINK_RULE: &str = r#"
def _impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".sh")
    ctx.actions.symlink(output = out, target_file = ctx.file.src, is_executable = True)
    return [DefaultInfo(files = depset([out]), executable = out)]

link = rule(_impl, attrs = {"src": attr.label(allow_single_file = True)}, executable = True)
"#;

/// A symlink output links its target's producer entry by absolute path.
/// When the producer's key changes but its output does not (early cutoff),
/// the symlink action gets another key, so its entry links the producer
/// entry the build checked and marked, never an older one that a
/// collection may remove: after the older producer entry went, the link
/// still resolves.
#[test]
fn a_symlink_output_never_links_a_producer_entry_the_build_did_not_check() {
    let fixture = Fixture::new();
    let root = fixture.workspace("sym");
    fs::write(root.join("link.bzl"), LINK_RULE).unwrap();
    let build = |command: &str| {
        fs::write(
            root.join("BUILD"),
            format!(
                "load(':link.bzl', 'link')\n\
                 genrule(name = 'script', outs = ['script.sh'], cmd = \"{command}\")\n\
                 link(name = 'tool', src = ':script')\n"
            ),
        )
        .unwrap();
        let output = fixture.run(
            "sym",
            &["build", "--experimental-builtin-modules=false", "//:tool"],
            &[],
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = stdout(&output);
        let path = stdout
            .lines()
            .find_map(|line| line.strip_prefix("//:tool\t"))
            .unwrap_or_else(|| panic!("no //:tool output in {stdout}"))
            .to_owned();
        PathBuf::from(path)
    };
    let first = build("printf 'echo hi\\\\n' > $@");
    let old_target = fs::read_link(&first).unwrap();
    assert!(old_target.starts_with(fixture.cache().join("actions")));
    fixture.backdate(90);
    // Another command, the same output: the producer runs again into a new
    // entry, and the link follows it.
    let second = build("printf 'echo hi\\\\n' >$@");
    let new_target = fs::read_link(&second).unwrap();
    assert_ne!(old_target, new_target);
    // The older producer entry (unused for 90 days) goes; the link the
    // build published still resolves.
    let output = fixture.gc(&["--experimental_disk_cache_gc_max_age=1d"], &[]);
    assert!(output.status.success());
    assert!(
        fs::symlink_metadata(&old_target).is_err(),
        "{}",
        stdout(&output)
    );
    assert_eq!(fs::read_to_string(&second).unwrap(), "echo hi\n");
}

/// A cache whose sizing is unfinished (here an automatic collection sizes
/// at most two new entries: the test hook `BAZEL_RS_CACHE_GC_SIZING_LIMIT`)
/// and already over its budget by the sizes it knows: the first automatic
/// collection removes the least recently used of what it sized — never an
/// unsized entry, nothing after the first unsized one — and says how far
/// sizing is.
#[test]
fn removal_starts_before_sizing_is_complete() {
    let fixture = Fixture::new();
    // Built without collections: nothing is sized.
    let output = fixture.run(
        "ws",
        &[
            "build",
            "--experimental-builtin-modules=false",
            "//:a",
            "//:b",
            "//:c",
            "//:d",
        ],
        &[("BAZEL_RS_CACHE_GC", "off")],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!fixture.cache().join("gc/index2").exists());
    fixture.backdate(3);
    let describe = || {
        list(&fixture.cache().join("actions"))
            .iter()
            .map(|entry| {
                let outputs: Vec<String> = walk_names(&entry.join("outputs"));
                format!("{}: {outputs:?}", entry.display())
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let listed = describe();
    let before = list(&fixture.cache().join("actions"));
    let output = fixture.run(
        "ws",
        &[
            "build",
            "--experimental-builtin-modules=false",
            "--experimental_disk_cache_gc_idle_delay=0",
            "--experimental_disk_cache_gc_max_size=1",
            "//:a",
        ],
        &[("BAZEL_RS_CACHE_GC_SIZING_LIMIT", "2")],
    );
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("bazel-rs: cache garbage collection: deleted "),
        "{stderr}"
    );
    assert!(stderr.contains(" (sizing: 2 of "), "{stderr}");
    // Unused for three days: the soft pass takes them (and stops at the
    // first unsized entry: no ceiling after it).
    assert!(
        stderr.contains(" entries sized so far; budget 1 B, hard ceiling 2 B)"),
        "{stderr}"
    );
    // The two sized (least recently used) went; //:a (used now) stays. (The
    // build added an entry of its own: the volatile status's.)
    let left = before.iter().filter(|entry| entry.exists()).count();
    assert_eq!(
        left,
        before.len() - 2,
        "{stderr}\nbefore:\n{listed}\nafter:\n{}",
        describe()
    );
    assert!(cached(&fixture, "a.txt"));
    // The genrules among the two run again (the two may include a
    // workspace status entry, by the order of their keys).
    let genrules = before
        .iter()
        .filter(|entry| {
            !entry.exists()
                && listed.lines().any(|line| {
                    line.starts_with(&entry.display().to_string())
                        && ["b.txt", "c.txt", "d.txt"]
                            .iter()
                            .any(|name| line.contains(&format!("\"{name}\"")))
                })
        })
        .count();
    let again = fixture.build("ws", &["//:a", "//:b", "//:c", "//:d"], &[]);
    assert_eq!(executed(&again), genrules, "{again}\nbefore:\n{listed}");
}

/// The file names below `directory`, recursively.
fn walk_names(directory: &Path) -> Vec<String> {
    let mut names = Vec::new();
    for path in list(directory) {
        if path.is_dir() && !path.is_symlink() {
            names.extend(walk_names(&path));
        } else {
            names.push(path.file_name().unwrap().to_string_lossy().into_owned());
        }
    }
    names
}

/// The automatic hard ceiling is half of what the cache could have (its
/// size plus the free space; the test hooks `BAZEL_RS_CACHE_GC_AVAILABLE`
/// and `BAZEL_RS_CACHE_GC_BUDGET_FLOOR` make a small cache reach it): a
/// cache used within the recent window above twice the budget but below
/// that ceiling keeps everything; above it, recently used entries go too.
#[test]
fn the_automatic_ceiling_follows_the_free_space() {
    let fixture = Fixture::new();
    let all = ["//:a", "//:b", "//:c", "//:d"];
    fixture.build("ws", &all, &[]);
    let total = reported_total(&stdout(&fixture.gc(&["--dry_run"], &[])));
    let collect = |available: u64| {
        let available = available.to_string();
        let output = fixture.run(
            "ws",
            &[
                "build",
                "--experimental-builtin-modules=false",
                "--experimental_disk_cache_gc_idle_delay=0",
                "//:a",
            ],
            &[
                ("BAZEL_RS_CACHE_GC_AVAILABLE", &available),
                ("BAZEL_RS_CACHE_GC_BUDGET_FLOOR", "1"),
            ],
        );
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "{stderr}");
        stderr
    };
    // Three times the cache free: the budget is 40 % of the cache, the
    // ceiling twice the cache. Nothing within the window goes.
    let stderr = collect(3 * total);
    assert!(!stderr.contains("hard ceiling of"), "{stderr}");
    assert!(
        all.iter()
            .all(|target| cached(&fixture, &format!("{}.txt", &target[3..])))
    );
    // Nothing free: the ceiling is half the cache; //:b, //:c and //:d,
    // used before this build, go (//:a is this build's). (Marks have the
    // resolution of a second: what changed in the second a command started
    // counts as its own.)
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let stderr = collect(0);
    assert!(
        stderr.contains("bazel-rs: cache garbage collection: deleted "),
        "{stderr}"
    );
    assert!(stderr.contains("over the hard ceiling of "), "{stderr}");
    assert!(cached(&fixture, "a.txt"));
    assert!(
        !cached(&fixture, "b.txt") || !cached(&fixture, "c.txt") || !cached(&fixture, "d.txt"),
        "{stderr}"
    );
    let output = fixture.gc(&[], &[("BAZEL_RS_CACHE_GC_AVAILABLE", "0")]);
    assert!(
        stdout(&output).contains("  hard ceiling "),
        "{}",
        stdout(&output)
    );
}
