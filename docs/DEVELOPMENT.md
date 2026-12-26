# Development

Building, testing and validating bazel-rs itself. Releases: [RELEASING.md](RELEASING.md).

## Toolchain

```sh
./scripts/setup-rust.sh
direnv allow
direnv exec . cargo test --locked
direnv exec . cargo clippy --locked --all-targets -- -D warnings
direnv exec . cargo build --locked --release
```

Rust **1.100.1**, rustfmt, Clippy, rust-analyzer and rust-src are pinned in
`rust-toolchain.toml`. Rustup and Cargo live under `.direnv/`; installation checks
the official rustup-init SHA256 and does not change shell startup files. `.envrc`
only sets paths and variables; entering the directory does not run installers.
Dependencies are locked in `Cargo.lock`. The pinned interpreter is preserved as
a [licensed, provenance-tracked source tree](STARLARK_VENDOR.md). Linux and
macOS arm64 are supported execution hosts (docs/MACOS.md).
After a release build, direnv also exposes `bazel-rs` on PATH. It never installs
a `bazel` alias or replaces the main repo's launcher.

Cargo is the primary build. The repository is also a Bazel 9.3.1 workspace
(`MODULE.bazel`, `BUILD.bazel`, rules_rust, with crates from `Cargo.lock`
through crate_universe), so bazel-rs can build and test itself:
`python3 scripts/self_build.py check`. CI runs this with the latest release.
Genuine 9.3.1 and bazel-rs hit each other's remote-cache entries for all 759
actions (docs/SELF_BUILD.md).

## Global allocator (jemalloc)

The `bazel-rs` binary uses jemalloc as its Rust global allocator: cargo feature
`jemalloc`, on by default, through `tikv-jemallocator` 0.7.0 (bundling a jemalloc
5.3.1 snapshot) with jemalloc's default options. It is linked statically with
prefixed symbols, so only Rust allocations go to jemalloc, C code keeps glibc
malloc, and `ldd` shows no new library (the static musl release build instead
gives jemalloc the unprefixed `malloc` family too, docs/RELEASING.md). Building it needs `make` and a POSIX `sh`
in addition to the C compiler that `ring` and `blake3` already require: the
`tikv-jemalloc-sys` build script runs jemalloc's bundled `configure` and `make`,
which adds about 90-100 s of CPU to a clean build.
Measured on `~/code` with `build --nobuild //src/beyondwork.ai/tools/oauth2token:all`,
warm, median of 4 runs: wall time fell from 46.1 s to 28.0 s (−39 %), CPU time
by the same 39 %, and peak RSS from 1386 MB to 1365 MB.

To opt out, build and test with `--no-default-features`, for example
`cargo build --locked --release --no-default-features` or
`cargo test --locked --no-default-features`. The binary then uses the system
allocator (glibc malloc), which heaptrack, valgrind and other `LD_PRELOAD` tools
need; this also avoids the `make` requirement. jemalloc fixes the page size when
it is configured, at build time. A binary that may run on an aarch64 kernel with
64 KiB pages must therefore be built with `JEMALLOC_SYS_WITH_LG_PAGE=16`, unless
it is built on such a host; otherwise it aborts at start-up. x86_64 is not
affected.

## File locks

Every advisory lock (`flock`, through fs2) that is released before the
process ends is unlocked explicitly before its descriptor closes:
crate::file_lock::Held (unlocks when dropped) or `file_lock::release`. A
flock belongs to the open file description, and every child bazel-rs forks
— from any thread, while another thread holds a lock — keeps a copy of each
descriptor until its exec closes it; a close alone leaves the lock held
through that copy, and another process (or another description in this
one) finds it busy, skips or waits (fork-report TASK2: the flake of
`published_trees_are_checked_by_their_directory_stamps`; the cache_gc
collection test that dropped a held worktree lock was another). Audited
in small-items-1: the action entry locks and the work directories' owner
files (crate::action), the repository locks (direct publication, refresh,
quarantine, slot gates, archive/override/Git/`@bazel_tools` caches, a
module extension's working directory), the test result locks, the digest
memo and configured graph store locks, the output base lock's retry, and
the garbage collection's locks (docs/CACHE_GC.md). Locks held for the whole
process (the output base lock, the cache lock, the live registration until
the end-of-command collection releases them explicitly) are left to the
exit — and `run` keeps releasing the output base lock at its exec: the
descriptor is close-on-exec. Every lock file is opened close-on-exec (std
opens every file so; the one rustix open, the action entry's shared check,
passes `OFlags::CLOEXEC`); `Held::new` checks it in debug builds. Tests:
crate::file_lock (a `dup`ed copy and a real child that keeps its copy:
closed alone the lock stays held, released it is free) and crate::action's
`held_locks_are_released_although_a_child_shares_the_descriptor`.

## Differential checks and measurements

```sh
./scripts/fetch-bazel.sh
python3 scripts/validate.py --iterations 10
python3 scripts/validate_loading.py
python3 scripts/validate_custom.py
python3 -m unittest discover -s tests -p 'test_*.py'
```

The separately downloaded, SHA256-verified Bazel binary is a **test oracle only**.
The validation harness compares fixture query labels and generated bytes, checks
local cache reuse, and measures first invocation separately from repeated warm
queries. It also probes the small `~/code` filegroup `//src/docker:config` and
records the unsupported Go-rule loading boundary.

It bypasses the main repo's source-modifying/telemetry wrapper, disables known
telemetry and remote-write channels, uses isolated output bases, disables lockfile
updates and convenience symlinks, and shuts down only its own reference server.
It does not run deployment targets or the main repo's application test suite.
Raw JSON goes to `artifacts/validation.json`.

The loading suite adds a six-action macro-defined diamond, independent jobs=1/4
caches, source exports/defaults, visibility failures, frozen-global errors and
six allowlisted source-only targets from `~/code`. It records repository
status/diff hashes before and after. Results go to
`artifacts/loading-validation.json`; no repository script is executed.
See [`docs/LOADING_VALIDATION.md`](LOADING_VALIDATION.md) for milestone scope.

The custom-rule suite records generated bytes/hashes, jobs=1/4 cold/warm action
counts, source invalidation, providers, direct execution, Args snapshots and
`None` defaults in `artifacts/custom-validation.json`. See
[`docs/CUSTOM_RULE_VALIDATION.md`](CUSTOM_RULE_VALIDATION.md) for evidence,
timing caveats and its historical milestone capture.

The history of the `~/code` application boundaries, increment by increment, is in [VALIDATION_HISTORY.md](VALIDATION_HISTORY.md).

## Source references

- [Official Bazel 9.3.1 release](https://github.com/bazelbuild/bazel/releases/tag/9.3.1)
- [Official release artifacts](https://releases.bazel.build/9.3.1/release/index.html)
- [Bazel architecture](https://bazel.build/contribute/codebase)
- [Starlark embedding API](https://docs.rs/starlark/0.14.2/starlark/)
- [Rustup project toolchains](https://rust-lang.github.io/rustup/overrides.html)
- [direnv](https://direnv.net/)
