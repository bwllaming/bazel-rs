# bazel-rs

**A native reimplementation of [Bazel](https://bazel.build) in Rust.**
bazel-rs reads the same `MODULE.bazel`, `BUILD` and `.bzl` files, accepts the
same commands and options, and aims to produce byte-identical results to
official Bazel **9.3.1** — without a JVM, without a server, and with a cache
that many workspaces can share.

```console
$ bazel-rs build //...
$ bazel-rs test //pkg/...
$ bazel-rs query 'deps(//app)'
```

bazel-rs is experimental (0.x), but not a toy: it builds, tests and runs the
CI of a large private Go/TypeScript/Python monorepo (~60,000 actions per
build), and it is checked against Bazel 9.3.1 on
[64 open-source projects](docs/OSS_CORPUS.md). It runs on Linux (x86-64 and
arm64) and on macOS on Apple silicon.

## Why bazel-rs

### No server, no JVM

Every command is a single process that starts in milliseconds and exits when
it is done. There is no daemon to warm up, to keep in memory between
commands, or to get into a bad state — `shutdown` does nothing because there
is nothing to shut down. The binary is self-contained: it embeds Bazel
9.3.1's `@bazel_tools` for its platform, so no Bazel or JDK installation is
needed.

What a server would keep in memory, bazel-rs keeps on disk instead:

- **Analysis snapshots.** A `build`, `test` or `run` saves its analysis. The
  next command whose inputs are unchanged skips loading and analysis
  entirely: on the monorepo above, a no-op `build --nobuild //src/...`
  (58,000 actions) takes about 1 second, from a cold process. Small edits
  are analyzed incrementally. `BAZEL_RS_SNAPSHOT=verify` checks a snapshot
  against a full analysis ([details](docs/ANALYSIS_SNAPSHOT.md)).
- **A content-addressed cache** of actions, outputs, downloads, fetched
  repositories and test results, shared by every command (see below).

### One cache for many workspaces

The cache (`--cache-dir`, default `<workspace>/bazel-rs-out`) is keyed by
content, not by workspace, so any number of checkouts can point at the same
directory and reuse each other's actions, repositories and test results.
Per-workspace state — snapshots, the output tree behind `bazel-bin`, the
lockfile — lives in its own subdirectory, and concurrent commands from
different workspaces coordinate through per-entry locks.

**Git worktrees share it automatically:** in a linked worktree (`git worktree
add`), the default cache is the main checkout's, so a new worktree's first
build is mostly cache hits instead of a cold build and another copy of
everything ([details](docs/WORKTREES.md)).

The cache collects its own garbage at the end of commands — by age, a size
budget and deleted worktrees — and `bazel-rs gc` collects on demand
([details](docs/CACHE_GC.md)).

### Built-in change detection

`bazel-rs affected --base=<rev>` prints the targets whose build or test
result a change can affect, one label per line — the output format of
[target-determinator](https://github.com/bazel-contrib/target-determinator),
which it replaces. Because bazel-rs plans every action, it compares what
would actually be built, not a hash of the build graph. It analyzes the base
revision in a git worktree that shares the cache (your checkout is never
touched) and limits both analyses to what the changed files can reach. On
the monorepo's CI it finds the affected targets in under a minute (49 s in a
recent run), where target-determinator took 7–14 minutes
([details](docs/AFFECTED_TARGETS.md)).

### Bounded memory, fast where it counts

- **Memory is capped.** By default bazel-rs limits itself to the smaller of
  16 GB and half the machine's memory (`BAZEL_RS_MAX_MEMORY_MB` or
  `--memory-limit` to change it) and exits cleanly with Bazel's out-of-memory
  code instead of swapping the machine to a halt ([details](docs/MEMORY.md)).
  On 59 of the 64 corpus projects its peak memory is lower than Bazel's.
- **Parallel analysis and fetching.** Packages are loaded, targets analyzed
  and repositories fetched in parallel, with results committed in Bazel's
  order so output stays deterministic ([details](docs/EVALUATOR.md)).
- **Measured against Bazel 9.3.1** on the corpus: cold analysis is faster or
  on par for 48 of 64 projects, full builds for 54 of 63, and a no-op
  rebuild takes 0.05–0.3 s for 48 of them ([table](docs/OSS_CORPUS.md)).

### Interoperable with Bazel

Action keys are computed exactly as Bazel computes them, so bazel-rs and
Bazel share a `--remote_cache` (HTTP or gRPC) in both directions, and
`--remote_executor` runs build and test spawns on REAPI services
([remote cache](docs/REMOTE_CACHE.md), [remote execution](docs/REMOTE_EXECUTION.md)).
bazel-rs reads the same rc files, lockfile, registries and credential
helpers, writes the same `bazel-bin`/`bazel-out`/`bazel-testlogs`
convenience symlinks, Build Event Protocol files, profiles and execution
logs, and produces the same `query`, `cquery` and `aquery` output.

## Install

Releases for Linux (x86-64 and arm64, static) and macOS (Apple silicon) are
on the [releases page](https://github.com/bwllaming/bazel-rs/releases/latest).
Each release lists checksums and requirements.

```sh
# Linux, any distribution (replace 0.5.11 with the latest version):
stem=bazel-rs-0.5.11-$(uname -m)-unknown-linux-musl
curl -fLO "https://github.com/bwllaming/bazel-rs/releases/download/v0.5.11/$stem.tar.gz"
tar xzf "$stem.tar.gz" && install -m 0755 "$stem/bazel-rs" ~/.local/bin/bazel-rs
bazel-rs --version
```

**With Bazelisk.** Each release also ships the bare executables
(`bazel-rs-<version>-linux-x86_64`, `-linux-arm64`, `-darwin-arm64`), so
Bazelisk can fetch and pin bazel-rs like a Bazel version:

```sh
export USE_BAZEL_VERSION=0.5.11
export BAZELISK_FORMAT_URL=https://github.com/bwllaming/bazel-rs/releases/download/v0.5.11/bazel-rs-0.5.11-linux-x86_64
export BAZELISK_VERIFY_SHA256=<sha256 of that executable, from SHA256SUMS>
bazelisk build //...
```

Write the platform into the URL rather than using `%m`: for versions below
4.1, Bazelisk fetches the x86-64 build on Apple silicon.

## Usage

Run bazel-rs from a Bazel 9.3.1 workspace exactly as you would run `bazel`.
It installs no `bazel` alias and does not replace Bazel or Bazelisk; to try
it under the `bazel` name in one shell, use `alias bazel=bazel-rs`.

- **Commands:** `build`, `test`, `run`, `coverage`, `query`, `cquery`,
  `aquery`, `mod`, `fetch`, `clean`, `info`, `config`, `print_action`,
  `version`, `help`, plus bazel-rs's own `affected` and `gc`.
- **Options** come from the command line and rc files, evaluated like Bazel
  9.3 (`common`, `--config`, imports, `--announce_rc`). Options bazel-rs does
  not model fail with an error naming the rc file and line, instead of being
  silently ignored.
- **The cache** defaults to `<workspace>/bazel-rs-out` (the main checkout's
  in a git worktree). Use the startup option `--cache-dir=/absolute/path` to
  share one across workspaces or to keep it outside the checkout, e.g. on CI
  where the checkout is cleaned.
- **Progress:** on a terminal, `build`, `test` and `run` show Bazel's status
  area; piped output is plain ([details](docs/PROGRESS.md)).

## Compatibility

The target is byte-for-byte parity with Bazel 9.3.1: outputs, action keys,
console output and exit codes. Across the 64-project corpus, `query //...`
gives identical labels for all 64. Builds and tests are identical, or differ
only cosmetically (timestamps and other run-to-run nondeterminism Bazel
shares), for 47 projects; 9 fail the same way as Bazel; 7 differ and 1 is
blocked, each by bugs tracked with numbers in the
[corpus results](docs/OSS_CORPUS.md).

Known differences by design:

- **Inputs are staged as read-only hardlinks** into a content-addressed
  store instead of copied, so files a rule copies out of its inputs keep
  read-only modes ([details](docs/HARDLINK_STAGING.md)).
- **The sandbox restricts writes, not reads.** On Linux it uses Landlock to
  deny writes outside the action's directory, like Bazel's default sandboxed
  strategy, but it is not a security boundary: run trusted BUILD files only
  ([details](docs/SANDBOX.md)). macOS uses Bazel's darwin-sandbox.
- **Unsupported:** Windows and Intel Macs, the `vendor` command, the
  Build Event Service (`--bes_backend`). Everything not implemented fails
  explicitly.

The full inventory — what is implemented, per area, with its design doc —
is in [docs/FEATURES.md](docs/FEATURES.md); remaining work is in
[PLAN.md](PLAN.md) and [docs/ROADMAP.md](docs/ROADMAP.md).

## Documentation

| Topic | Docs |
|---|---|
| Overview | [FEATURES](docs/FEATURES.md), [OSS_CORPUS](docs/OSS_CORPUS.md), [ROADMAP](docs/ROADMAP.md), [BAZEL_9_3_1](docs/BAZEL_9_3_1.md) |
| Caching | [ANALYSIS_SNAPSHOT](docs/ANALYSIS_SNAPSHOT.md), [INCREMENTAL_ANALYSIS](docs/INCREMENTAL_ANALYSIS.md), [WORKTREES](docs/WORKTREES.md), [CACHE_GC](docs/CACHE_GC.md), [REMOTE_CACHE](docs/REMOTE_CACHE.md), [REPOSITORY_CACHE](docs/REPOSITORY_CACHE.md) |
| Execution | [SANDBOX](docs/SANDBOX.md), [HARDLINK_STAGING](docs/HARDLINK_STAGING.md), [REMOTE_EXECUTION](docs/REMOTE_EXECUTION.md), [PERSISTENT_WORKERS](docs/PERSISTENT_WORKERS.md), [PATH_MAPPING](docs/PATH_MAPPING.md), [TEST_COMMAND](docs/TEST_COMMAND.md), [COVERAGE](docs/COVERAGE.md) |
| Analysis | [EVALUATOR](docs/EVALUATOR.md), [CONFIGURATION](docs/CONFIGURATION.md), [PLATFORMS](docs/PLATFORMS.md), [TOOLCHAINS](docs/TOOLCHAINS.md), [ASPECTS](docs/ASPECTS.md), [MODULE_EXTENSIONS](docs/MODULE_EXTENSIONS.md) |
| Commands | [COMMANDS](docs/COMMANDS.md), [QUERY](docs/QUERY.md), [CQUERY](docs/CQUERY.md), [AQUERY](docs/AQUERY.md), [MOD_COMMAND](docs/MOD_COMMAND.md), [AFFECTED_TARGETS](docs/AFFECTED_TARGETS.md), [BAZELRC](docs/BAZELRC.md) |
| Operations | [MEMORY](docs/MEMORY.md), [PROGRESS](docs/PROGRESS.md), [PROFILE](docs/PROFILE.md), [BEP](docs/BEP.md), [MACOS](docs/MACOS.md) |
| Contributing | [DEVELOPMENT](docs/DEVELOPMENT.md), [RELEASING](docs/RELEASING.md), [SELF_BUILD](docs/SELF_BUILD.md), [STARLARK_VENDOR](docs/STARLARK_VENDOR.md) |

## Development

```sh
./scripts/setup-rust.sh     # pinned Rust toolchain under .direnv/
direnv allow
direnv exec . cargo build --locked --release
direnv exec . cargo test --locked
```

The repository is also a Bazel workspace, so bazel-rs builds and tests
itself (`python3 scripts/self_build.py check`). Toolchain, allocator,
validation against Bazel and the test harnesses:
[docs/DEVELOPMENT.md](docs/DEVELOPMENT.md).

## License

Apache License 2.0 ([LICENSE](LICENSE)). [NOTICE](NOTICE) names the parts
derived from Bazel and the bundled third-party code (the vendored
starlark-rust, Bazel 9.3.1's embedded tools including its JDK); each release
archive carries a generated `THIRD_PARTY_LICENSES.md` for all Rust crates.

bazel-rs is not affiliated with, endorsed by or sponsored by Google or the
Bazel project. "Bazel" is a trademark of Google LLC.
