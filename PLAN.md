# Rust Bazel implementation plan

Target: Bazel 9.3 compatibility, with measured startup and build performance.
Full parity is not claimed; the status and the open work are listed first, the
history of increments follows under "History".

## Status (2026-10-26, branch `main`, formerly `master`)

Measured on `~/code` with private caches (see `artifacts/RELEASES.log` for each release):

- `build --nobuild //src/...` succeeds: 148 s and 6.8 GB with the snapshot off,
  8.0 GB on the run that saves the snapshot, 2 s / 5.1 GB on a snapshot hit.
- `build -k //src/...` builds 1,813 of 1,816 top-level targets (59,762 actions).
  The 3 failures are `//src/python:docstar`, which writes into its own checked-in
  inputs, and its two dependents (fixed in ~/code PR #12924; bazel-rs stays strict).
- Tests, run tree by tree: 396 of 397 passed in SURVEY2; the failure
  (`valuehunterlivedata_test`) and `website3:image_structure_test` are fixed since.
- Warm no-op builds: `//src/ts/...` 1.5 s, bworker 1.4 s, oauth2token 0.3 s.
- Peak memory: every tree is under ~8 GB; the default cap is min(16 GB, 50% RAM).
- Re-checked after the aspect-order fix (main 2283a62): `build --nobuild //src/...`
  rc 0, 139 s / 7.4 GB (snapshot on, lockfile-changing run), 123 s / 8.1 GB on the
  run that saves the snapshot. Cold `--nobuild //src/python:bworker_env` 74–75 s
  (was 456 s before parallel fetching); warm `--nobuild //src/beyondwork.ai/...`
  51–55 s / 3.8 GB.
- With the checkout's own `.bazelrc` (storagebox lines overridden on the command
  line): oauth2token build, `utils/...` tests (35/35), `--config=linux_amd64` and
  `--config=linux_arm64` builds, query, info and `run` of internal tools all pass;
  warm `run` overhead 0.20–0.35 s.
- First release: v0.1.0 (pre-release) on github.com/bwllaming/bazel-rs
  (scripts/release.py, docs/RELEASING.md).
- `cquery 'deps(//src/...)' --output=streamed_proto --transitions=lite` succeeds:
  after capture interning, 139 s / 7,548 MiB peak analysis (previously 8,001 MiB),
  then 2.23 s / 1,517 MiB on a graph hit. Roots share the graph (1.68 s).
  All runs retained an 8 GiB cap and emitted byte-identical results.
  This verifies native full-source queries, not a TD revision switch on `~/code`.
  The broader `//...` universe currently fails loading a pandas BUILD under the
  root `venv/`, which is not listed in `.bazelignore`; traversal/autoload parity
  needs distinguishing from checkout hygiene before changing behavior.

Done since the last increment recorded under "History", one line each:

- [x] Analysis snapshot on by default, incl. map_each plans, size-aware store,
      compressed plans (docs/ANALYSIS_SNAPSHOT.md).
- [x] Parallel loading/analysis prefetch and parallel repository fetching
      (docs/PARALLEL_ANALYSIS.md).
- [x] Built-in modules (`@bazel_tools`) by default; lockfile byte-identical to 9.3
      (docs/BUILTIN_MODULES.md, docs/REGISTRY_LOCKFILE.md).
- [x] Stable `<cache>/repositories/external/<name>` repository slots with locks
      (docs/REPOSITORY_SLOTS.md); git worktrees share the main checkout's cache
      (docs/WORKTREES.md); `info` and `bazel-bin` (docs/INFO.md).
- [x] Process wrapper for every spawn, sandbox, client TMPDIR, test overlap with
      the build, `--keep_going` (docs/PROCESS_WRAPPER.md, SANDBOX.md, TEST_COMMAND.md,
      KEEP_GOING.md); test/binary `args` expansion.
- [x] Aspects: attribute configuration, ctx.executable, toolchains/exec groups/
      fragments, `requires=` (docs/ASPECTS.md); `--extra_execution_platforms`.
- [x] Symlinks: unresolved symlinks, tree-artifact symlinks, source directories,
      external files staged as links, distinct inodes for distinct artifacts.
- [x] Memory: MEM2/MEM3/MEM4 and TS analysis (docs/MEMORY.md); cache-hit path
      (directory stamps, O(changed) output tree).
- [x] Configured `cquery` with label/proto/streamed_proto output, analysis-only
      execution and binary graph reuse; `config --output=json --dump_all`,
      explicit output bases and root `mod dump_repo_mapping` (docs/CQUERY.md).
      Real target-determinator v0.34.0 matches 11 genuine-Bazel scratch mutation
      cases with incompatible-target filtering disabled. Full-source queries
      now pass, with additional split/aspect/shared-output TD scratch coverage;
      full-workspace revision comparisons remain unmeasured, not full cquery parity.

- [x] Commands: `fetch`, `clean`, `shutdown`, `gc`, `mod` subcommands, `help`,
      `canonicalize-flags`; startup `--quiet`; interactive progress display.
- [x] Remote: gRPC cache and remote execution (REAPI v2); BEP files, `--profile`,
      execution logs; persistent workers (per command; unused by ~/code).
- [x] Cache garbage collection; children get default signal dispositions.

## Remaining work

### Recently finished (other session's cquery track) and in progress

- [x] Interactive progress display, TTY only (docs/PROGRESS.md).
- [x] Startup option `--quiet` (docs/STARTUP_QUIET.md).
- [x] `print()` is a no-op in registry MODULE.bazel files, which removes the
      gazelle/rules_go "highly experimental" warnings (done).
- [x] Attribute split transitions in ordinary builds and cquery, including
      `ctx.split_attr`, aspects and converged-configuration cleanup matching 9.3
      (docs/SPLIT_TRANSITIONS.md). Appscanner's image query now succeeds.
- [x] rules_cc `get_link_args(parameter_file_type=None)` is accepted without
      parameter-file metadata, matching Bazel's nullable API.
- [x] Configured aspect dependency discovery uses phase-one select-resolved
      declarations; the Rustfmt/fastrand analysis-order failure is fixed.
- [x] Whole-source cquery preserves semantic File identity independently of
      execution-path uniqueness, registers semantic runfiles-support Files and
      omits execution-only repository closures (docs/CQUERY_ARTIFACTS.md).
      The bounded full-source query passes and its outputs decode with upstream
      schemas; ordinary build and `--nobuild` validation remain strict.
- [x] Intern cquery capture endpoints/attribute names and bound snapshot encoding
      to 4 MiB buffers: peak 8,001 -> 7,548 MiB, headroom 191 -> 644 MiB, outputs
      unchanged (docs/CQUERY_MEMORY.md). The <=6 GiB stretch goal is not met.
- [x] Resolve the root `venv/` traversal issue in the isolated approved PR clone
      through its explicit `.bazelignore` change (PR 12974), without altering the
      original checkout or silently changing native package traversal.
- [x] Cquery aspect dependency projection places implicit aspect edges on
      requesting rules, matching 8 genuine-schema edge matrices and 9 actual
      target-determinator mutation cases. First-instance selection across all
      split/parameter combinations is not exhaustively certified (docs/CQUERY.md).
- [x] MODULE `flag_alias` metadata and typed configuration consumers, with genuine
      ordering/precedence cases and explicit unsupported boundaries
      (docs/MODULE_FLAG_ALIAS.md).
- [x] Starlark tabs in token/continuation whitespace match Bazel; indentation
      tabs remain rejected and string/source bytes are preserved. Existing
      triple-string CRLF divergence is documented (docs/STARLARK_VENDOR.md).
- [x] `native.subpackages` implements observed nearest-package traversal and
      per-include caching, with genuine argument, ignore and boundary semantics
      (docs/SUBPACKAGES.md).
- [x] Pure `py_internal.regex_match` supports the bounded documented Java-regex
      subset, including ASCII-default classes and `(?U)` Unicode classes, in
      loading/repository/analysis contexts (docs/PY_REGEX_MATCH.md).
- [x] The isolated latest-code PR checkout's default loading query succeeds
      after aliases, tabs, subpackages and the Python regex helper fixes.
- [x] `java_plugins_flag_alias` has real JavaPluginInfo merges and selected
      exec-configured `--plugin` dependencies (docs/JAVA_PLUGINS_FLAG_ALIAS.md).
- [x] Runfiles link/manifest policy is per configuration, including typed
      transitions, provider identities and run/test replay
      (docs/RUNFILES_TRANSITIONS.md).
- [x] `py_internal.is_singleton_depset` landed with coverage support; retain its
      independent edge-case/performance checks rather than adding a duplicate.
- [x] Singleton checks now use cached structural metadata instead of repeated
      DAG walks (16 bytes/node; identity/order and persisted representation
      unchanged; docs/PY_SINGLETON_DEPSET.md).
- [x] Invocation-owned module-root warmers stop/cancel/join before normal exit;
      a deterministic test covers cleanup of an unpublished extraction stage.
      Cooperative filesystem/CPU and abrupt-termination limits remain documented.
- [x] Revalidate the latest-code PR-clone configured query with runfiles
      transitions and the singleton helper together; the complete default graph
      now succeeds. Whole-repository TD revision comparison remains unperformed.
- [x] `java_common.expand_java_opts` expands configured string-list attributes,
      Make/location/toolchain variables and optional tokenization; the Java 11
      toolchain query now passes.
- [x] Upbound's HTTP 403 was caused by the missing native downloader User-Agent,
      not an unavailable binary: direct wget and truthful native-UA requests
      succeed. The fixed repository downloader fetched the exact pinned AMD64
      binary in 10.04 s from an empty scratch cache and verified its checksum.
      Explicit caller/helper headers and authentication precedence are preserved.
- [x] Revalidate full PR-clone cquery after the downloader and later analysis
      fixes. Full native graph success is distinct from whole-repository TD.
- [x] Real direct-Turbine header compilation actions, with pinned genuine/native
      jar/jdeps byte equality, source jars, header dependencies, bootclasspath,
      jar/executable tools and parameter files (docs/JAVA_ACTIONS.md).
- [x] Local JavaBuilder default-BAZEL compilation uses bounded binary jdeps,
      ordered reduced staging and one unpublished fallback attempt within a
      single terminal cache transaction. Real dependent/empty libraries and
      sourcejar/OFF/fallback cases match genuine jar/jdeps/native-header/manifest
      bytes. Actual JavaInfo assembly remains in rules_java (docs/JAVA_ACTIONS.md).
- [x] Java resource packaging uses the real SingleJar tool and a real -class.jar
      producer; explicit-empty strip prefixes retain their distinct meaning.
      Worker-only/selected-remote errors, remote-only jdeps materialization and
      cache/snapshot/source/flag/excluded-jar invalidation are verified.
- [x] Integrated JavaBuilder candidate passes the previously failing
      rules_jvm_external Java-library cquery: 4.46s / 705MiB, 1,450,936 bytes,
      clone canaries unchanged.
- [x] PR-clone AddJarManifestEntry Java-binary cquery now passes after native
      library-directory support:5.44s / 709.5MiB / 1,491,974bytes, canaries unchanged.
- [x] Direct/indirect incompatible configured targets are actionless results
       included by cquery. Full PR-clone deps(//...) now passes: 218.20s / 8,033.4MiB,
       481,114,922 bytes; warm graph hit 2.94s / 1,633.6MiB, roots 2.44s / 1,634.5MiB.
       Official-schema decode verifies 265,121 results / 1,116,527 edges. The 8GiB
       cap remains (158.6MiB headroom), canaries unchanged. Untrimmed flag-root
       identities and default TD filtering remain boundaries;
       no whole-workspace TD claim (docs/TARGET_COMPATIBILITY.md).
- [x] Share unchanged configured-rule data: equal-work full-query peak falls
      from 8,033.4 to 7,460.5 MiB, leaving 731.5 MiB under the unchanged 8 GiB cap.
      All graph bytes match; single shared-host observations, not statistical
      timing claims. The <=6 GiB stretch remains unmet (docs/CQUERY_MEMORY.md).
- [x] Startup `--native-lockfile` protects TD's info/mod companions as well as
      cquery/config. Real pinned TD scratch comparisons and the combined 3,245-test
      gate pass. Full-PR clone/process-tree budget safeguards remain separate.
- [x] Incompatible build/test root policy uses original positive SINGLE_TARGET
       provenance, supports implicit/explicit-option skipping and keep-going
       rejection, preserves SKIPPED summaries/BEP and binary request replay.
       Genuine scratch exit cases include all-skipped/mixed tests, nobuild,
       run, coverage and real failures (docs/INCOMPATIBLE_BUILD_SKIP.md).
- [x] Runtime archive classpath filtering implements the genuine empty-exclusion
      identity shortcut and nonempty Artifact-identity subtraction/stable-order
      result, including the intentionally untyped exclusion set. A real
      rules_java deploy-archive action consumes it with byte-identical runnable
      output (docs/JAVA_RUNTIME_CLASSPATH.md). Targeted application analysis
      advanced to the native-library-directory API, implemented below.
- [x] `java_common.collect_native_deps_dirs` selects genuine interface/dynamic
      artifacts, validates shared-library types, and returns ordered distinct
      runfiles directories as an immutable list. Real CcInfo/runfiles/JNI consumer
      prints native:42 in both engines (docs/JAVA_NATIVE_DEPS_DIRS.md). Targeted
      Java-binary cquery passes; full-query platform boundary is recorded above.

### Commands that are rejected today

- [x] `clean` (incl. `--expunge`/`--async`) and `shutdown` (docs/COMMANDS.md).
- [x] `aquery`: every output format, the filter functions and options over
      the cquery expression subset (docs/AQUERY.md); Bazel action keys for
      genrule/Starlark spawns (list-based Args)/writes/templates/symlinks;
      depset-based Args, compressed writes and native C++/runfiles action
      keys are native-only. `genquery` is native (result-based scope check);
      so is `starlark_doc_extract` (docs/STARLARK_DOC_EXTRACT.md). The supported `cquery` subset is
      listed in docs/CQUERY.md.
- [x] `fetch` (`sync` is not a 9.3 command; `vendor` fails explicitly: no vendor-directory read path or genuine marker files, docs/COMMANDS.md).
- [x] `coverage` (docs/COVERAGE.md; Go/sh/Starlark-rule lcov, native output generator, combined report; C++ gcov, split post-processing and other generators explicit).
- [x] `mod`: every subcommand and option on the built-in profile
      (docs/MOD_COMMAND.md); `show_repo` proto outputs remain explicit errors.
- [x] `help <command>`/`startup_options`/`target-syntax`/`info-keys`, `canonicalize-flags`
      (docs/COMMANDS.md).
- [x] `dump` (fresh-server sections, genuine `--rule_classes`, native
      `--action_cache`) and `print_action` (aquery-planned ExtraActionInfo,
      not built) (docs/COMMANDS.md).
- [ ] `vendor` (explicit error: no vendor-directory read path, docs/COMMANDS.md).
- [x] `query --output=xml|proto|streamed_proto|streamed_jsonproto` and SkyQuery
      (`--universe_scope`).
- [x] `cquery --output=starlark|files|jsonproto|textproto|graph` and `config`
      listing/show/diff (docs/CQUERY_OUTPUT.md); TD's default incompatible-target
      filtering matches genuine on a ~/code pair. Provider values are not
      retained (names only).
- [x] `cquery --output=build`, `--output=transitions` (`lite`/`full`) and
      `--show_config_fragments=direct|transitive` (docs/CQUERY_OUTPUT.md;
      facts recorded only for the format that reads them; genuine-captured
      tests/fixtures/cquery_fragments and cquery_output cases).
- [ ] genuine BuildOptions checksums (needs all ~319 fragment options
      modelled; algorithm reproduced in tests/fixtures/cquery_output/checksum_poc.py).
- [x] `aquery` TestRunner actions (docs/AQUERY.md; coverage-mode ones are not
      listed) and `--strict_java_deps` (docs/JAVA_ACTIONS.md).
- [x] `--target_pattern_file`, `--notest_keep_going`, `--run_under=<label>`.
- [x] `aquery` (docs/AQUERY.md) and native `genquery`.
- [x] `starlark_doc_extract`: the ModuleInfo binary/text protos byte-identical
      to genuine 9.3.1 (every symbol kind, docstring formats,
      render_main_repo_name, bazel_skylib's modules, stardoc's extract step;
      docs/STARLARK_DOC_EXTRACT.md).

### Running ~/code the way its users do

- [x] Validate with the checkout's own `.bazelrc`, incl. `--config=linux_amd64` /
      `linux_arm64` (one fix: `--sandbox_add_mount_pair` identity mounts); `BAZELRC`
      is merged after `.bazelrc` like 9.3, and `--repo_env=HTTPS_PROXY` reaches the
      downloader (checked with a local proxy).
- [ ] Coder's `BAZELRC=.bazelrc.coder` path through the real egress proxy, and
      `--config=buildbarn` against the real BuildBarn: both untested (not allowed
      to contact them; only loopback/local stand-ins were used).
- [x] gRPC remote cache (`grpc://`, `grpcs://`, `unix:`; docs/REMOTE_CACHE.md):
      entries shared with genuine Bazel both ways (10/10, in-process server and
      bazel-remote); receipt `tests/fixtures/remote_cache/grpc_receipt.json`.
- [x] Remote execution (`--remote_executor`, `--remote_default_exec_properties`,
      `--remote_exec_header`, `--remote_local_fallback`; docs/REMOTE_EXECUTION.md):
      identical Execute requests to genuine Bazel (12/12 build spawns, 2/2 test
      spawns) and shared results with NativeLink 1.8.2; build and test spawns.
- [x] Build Event Protocol files, `--profile` traces, `--execution_log_*_file`
      (docs/BEP.md, docs/PROFILE.md).
- [x] Configuration flag options on the command line: `--features`/`--host_features`,
      `--copt`/`--cxxopt`/`--conlyopt`/`--linkopt`/`--per_file_copt` (+ `--host_*`),
      `--dynamic_mode`, `--javacopt`/`--host_javacopt`, `--jvmopt`/`--host_jvmopt`,
      `--platform_suffix` (genuine 9.3.1 fixtures: ctx values, exec values, ST
      hashes, rules_cc compile command lines; docs/CONFIGURATION.md). ~/code's
      `--features=race` is accepted; rules_go 0.63 warns and builds without race
      mode, like genuine.
- [x] Execution/output options: `--check_up_to_date`, `--output_filter`,
      `--auto_output_filter`, `--experimental_ui_max_stdouterr_bytes`,
      `--toolchain_resolution_debug`, `--modify_execution_info`, `--local_resources`,
      `--ui_event_filters` (INFO/WARNING/DEBUG), `--jobs=auto|HOST_CPUS…`,
      `--progress_report_interval`, `version --gnu_format`, convenience-symlink
      no-op modes; any other option at its genuine default
      (docs/RC_OPTIONS.md, sweep `scripts/option_sweep.py`).
- [ ] The remaining rejected options of the sweep (docs/RC_OPTIONS.md
      "Remaining rejected options"): non-default values of unmodelled options,
      `--override_module`/`--override_repository`,
      `--strategy_regexp`, `--explain`, Android/Apple/FDO/LTO options, query-only
      gaps (`--profile`, `--run_under`, `--bes_*` on `query`);
      `--experimental_writable_outputs` (0755 outputs, genuine's workaround
      for genrules that edit a copied tree under `local`) and
      `--experimental_use_hermetic_linux_sandbox` (accepted without effect
      by genuine where namespaces are unavailable), both from the B104/B105
      investigation.
- [x] `--bes_backend` (gRPC Build Event Service upload, docs/BEP.md).
- [x] Remote: `--remote_download_outputs=toplevel|minimal` (HTTP and gRPC),
      `--remote_cache_compression` (gRPC zstd), retries, test results in the
      remote cache, `--disk_cache` and `--repository_cache` in Bazel's layouts
      (docs/REMOTE_CACHE.md, docs/REPOSITORY_CACHE.md).
- [x] Persistent workers (docs/PERSISTENT_WORKERS.md); no ~/code action uses them.
      Workers live for one command only (no server).
- [x] Warm `run` latency measured: 0.20–0.35 s overhead on a snapshot hit.
- [ ] Lower warm `run`/no-op overhead further: replay of local repository rules
      (rules_java's definition load alone 68 ms), per-input action-key hashing on
      the cache-check critical path (GoStdlib ~6,000 inputs), per-action
      filesystem checks (~120k syscalls on a warm run).
- [ ] `.bazeliskrc` pins 9.1.1, which rewrites the lockfile as v26 and makes
      bazel-rs (v28) miss its snapshot after each genuine run (user's decision).
- [ ] Complete remaining test coverage in subsets, as required by the user;
      do not run the whole repository's tests in one invocation. SURVEY2 predates
      about 40 merges: re-run the tree-by-tree survey on the current binary.

### Disk usage

- [x] Garbage collection of the cache (docs/CACHE_GC.md, `bazel-rs gc`): `cas/`, `actions/`, repository trees and
      slots, distinct-inode copies, state dirs of deleted worktrees, stale
      `.tmp-*` staging. The collector models Bazel 9.3's
      `--experimental_disk_cache_gc_max_size/_max_age/_idle_delay`.

### Performance

- [x] Cold bworker_env 124 → 75 s: overlapped `download(block=False)`, 32 fetch
      workers with 8 download permits.
- [x] Cold fetch phase (docs/COLD_FETCH.md): one pooled download client,
      demanded transfers first with permits per host (8, total 16), pipelined
      decompression, a repeated extraction of the same xz/zstd/bzip2 archive
      skips decoding (zig_config's second extract 4.1 → 1.3 s), registry files
      MODULE.bazel.lock names fetched at once (~/code resolution 5.2 → 3.2 s),
      label-list siblings fetched ahead, `execute()` exit polling with backoff
      (~/code's 10,468 short commands 101 → 58 s of worker time). Cold
      `build --nobuild` on the benchmark repositories: gazelle 33.1 → 28.9 s
      (genuine 30.4), pip_parse 24.2 → 21.2 (21.7), basic_gazelle 22.9 → 22.3
      (26.7). ~/code (private clone 80d6724f3a, Debian packages seeded): cold
      `//src/...` 381 → 373–386 s, CI `affected --base=HEAD^` 329 → 324 s, one
      run each: analysis-bound, the fetch share is not the critical path there.
      Cold `//src/...` pattern loading now takes 20–22 s (select.start → end).
- [ ] Cold, remaining: module extensions still evaluate one after another
      (14.7 s summed on ~/code, spread over the run; a few seconds to gain);
      rules_python's environment-marker select()s (torch's `nvidia_*` wheels)
      are decided only by the coordinator's analysis (10–16 s waits each);
      a demanded download shares bandwidth with the speculative ones (zig's
      45 MB took 2.7–16 s; pausing speculative transfers moved the waits
      elsewhere, not adopted); registered toolchains' implementations are
      fetched at the first resolution (fetching each type's likely one at
      registration also fetched 44 unused multitool repositories, not adopted).
- [x] Snapshot-miss repository-tree checks: measured ≤ 0.2 s of wall time (the
      3.5 s is summed over threads); not worth weakening tamper detection.
- [x] Analysis speed on a snapshot miss (docs/COLD_ANALYSIS.md): warm
      repositories, `build --nobuild //src/...` 176 → 78 s (genuine 9.3.1
      `--batch`: 11 s), `test --nobuild //src/...` 185 → 79 s, the CI
      `affected --base=HEAD^` 179 → 81 s; memoized depset walks and the
      PyCompile runtime inputs' checks done once per build, action dumps and
      affected digests byte-identical.
- [x] Rule implementations on analysis workers (P3, docs/PARALLEL_ANALYSIS.md):
      commits stay in plan order on the coordinator, implementations whose
      dependencies are committed run ahead on 8 workers; `build --nobuild
      //src/...` 81 → 71 s, `test --nobuild` 80.5 → 70.9 s, CI `affected`
      82 → 77 s, peak RSS +4%; action dumps, aquery, affected digests
      identical (docs/COLD_ANALYSIS.md, "Rule implementations on analysis
      workers").
- [ ] Analysis on a snapshot miss, remaining: the coordinator commits every
      target in plan order (~55 s of its own work; genuine 10.7 s): per-target
      commits on workers merged in plan order, shared input vectors for
      PyCompile-style actions, hash indexes beside the other hot `BTreeMap`s
      (docs/COLD_ANALYSIS.md, "What remains").
- [x] CI `affected` (PR 13252 sequence affected/query/build, private clone):
      cold 690 → 501 s, lukewarm 467 → 287 s, warm 379 → 151 s: both revisions
      at once by default when memory allows, the faster commit, and the `build`
      deriving from affected's head (hidden lockfile recorded by the entries
      used, source directories traversed; docs/AFFECTED_TARGETS.md §8.9).
- [x] Base digests through the remote cache (docs/AFFECTED_TARGETS.md
      §8.11): per-target Action Cache entries keyed by the base tree, binary,
      options and outer client state, written through by every `affected`
      that plans a base; the head is planned first, the base only for the
      missing targets (not at all on an all hit). PR 13252 warm: CPU 243 →
      94 s, peak 8.5 → 4.8 GB; cold all hit 493 → 400 s CPU, 9.2 → 4.9 GB;
      a partial hit (499 of 552) plans 53 base targets; output identical.
      Modes `off|read|readwrite` (PR jobs `read`), head digests from a clean
      worktree, a key epoch, OS/arch/LFS in the key, no writes after a failed
      submodule update. After 0.4.12: location-independent keys (0.4.12 keyed
      per-runner `PATH` through `test:replay --test_env=PATH`, so each CI
      runner missed), `BAZEL_RS_AFFECTED_KEY_DEBUG=1`. After 0.4.13: the
      checkout filters keyed by what they do (LFS smudged or not, other
      used drivers' commands), not by the raw per-runner git config.
- [ ] Lukewarm `affected`: a requirements bump re-executes every wheel
      repository of the `pip` extension group (~270–500 executions, ~25 s per
      planning) and re-evaluates `pip`, so the head is not saved for the build.

### Known parity gaps (documented, not blocking ~/code)

- [x] Aspects: parameters from rule attributes; the same aspect from `--aspects`
      and an attribute (descriptor identity).
- [x] Aspects: `ctx.rule.attr` of base aspects; function `attr_aspects` and
      `propagation_predicate`; `toolchains_aspects` with `ctx.rule.toolchains`;
      subrules on aspects; the rule-side parameter check (docs/ASPECTS.md).
- [ ] One toolchain needed on two execution platforms in one configuration
      (design note docs/TOOLCHAIN_EXEC_PLATFORM_KEYS.md; deferred).
- [x] `register_execution_platforms` from root and non-root modules.
- [x] Console text: `INFO: Analyzed …` / `Found …` / `Elapsed time` / `Build
      completed …` in every UI mode, `DEBUG: FILE:LINE:COL:` on every `print()`
      (docs/PROGRESS.md), with the critical path, `INFO: N processes: …`,
      `N aspect applications` and the `Target … up-to-date:` build results on
      stderr (tests/fixtures/build_results; native `LABEL<TAB>PATH` lines only
      with `BAZEL_RS_RESULT_LINES=1`).
- [x] Console text: analysis warnings before `INFO: Analyzed …` (also on a
      snapshot hit). Kept: exclusive tests and `--keep_going`'s `errors
      encountered while analyzing` lines in label order (Bazel's are the hash
      order of its evaluation and error maps, not reproducible).
- [ ] Identical outputs share one inode in `bazel-bin` (not inside actions).
- [x] Children no longer inherit ignored SIGINT/SIGQUIT/SIGHUP (src/signals.rs).
- [x] No test reaches the network: the built-in closure resolves through the
      offline registry fixture, its module archives come from a
      sha256-verified test mirror under the target dir, filled once (with BCR
      mirror fallbacks); the suite passes with the network blocked
      (tests/fixtures/module_archives/README.md). Only the `#[ignore]`d
      `mod_tidy_matches_genuine_bazel` uses the real BCR.
- [ ] Sandbox is Landlock-only (no private `/tmp`, no namespaces);
      `--sandbox_add_mount_pair` with a real remount fails (genuine ignores it here).
- [x] Exit codes like 9.3 (crate::exit_code, tests/fixtures/exit_codes):
      command-line errors (options, rc files, `--config`, Starlark flags, `run`
      targets) exit 2, Ctrl-C exits 8; the native profile's own
      `unsupported …` rejections stay 1.
- [x] Console: `print()` in `map_each` callbacks prints nothing (like 9.3);
      another repository's `.bzl` prints name the file's path.
- [ ] `mod`: extensions are evaluated only when their output is printed (genuine
      evaluates all); `show_repo` proto outputs.
- [ ] Older bazel-rs binaries sharing a cache are only partly protected from GC.

### Distribution

- [x] GitHub releases built by GitHub Actions on a tag push (docs/RELEASING.md):
      x86_64 glibc (≥ 2.39), static x86_64 and aarch64 musl builds. The
      x86_64 build and publish run on GitHub's `ubuntu-24.04`, arm64 on
      `ubuntu-24.04-arm`. No macOS (not planned for now).
- [x] CI on GitHub (`.github/workflows/ci.yml`, GitHub-hosted `ubuntu-24.04`): fmt, clippy, the
      library tests and the hermetic integration subset; the full gate stays
      local (scripts/check.sh).
- [x] Self-build (docs/SELF_BUILD.md): MODULE.bazel/BUILD.bazel build
      bazel-rs with rules_rust 0.75.0 and crate_universe over Cargo.lock. The
      CI job `self-build` runs `scripts/self_build.py check` with the latest
      release. Genuine and bazel-rs hit each other's remote-cache entries for
      all 759 actions (`compare`).
- [ ] NOTICE names "The bazel-rs Authors" as copyright holder (placeholder).

## History

The checklist below is the original increment record, kept for reference.

- [x] Verify the upstream release and inventory `~/code` requirements (read-only).
- [x] Install a pinned, project-local Rust toolchain with explicit direnv setup.
- [x] Establish native Rust architecture and a runnable, explicitly bounded first slice.
- [x] Add correctness tests and an upstream differential/performance harness.
- [x] Run formatting, linting, tests, and release builds.
- [x] Exercise the implementation against `~/code` without changing its tracked files.
- [x] Record evidence, unsupported features, and next milestones.

Constraints: preserve existing changes in `~/code`; no implicit upstream fallback;
never report a successful build for unsupported semantics; no unmeasured speed claims.

## Loading and scheduling milestone (verified native subset)

- [x] Native local `.bzl` loading, module freezing/cache, macros and load-cycle errors.
- [x] Package-aware `glob`, `native` struct, package defaults and source exports.
- [x] Public/private/package/subpackage visibility enforcement.
- [x] Bounded parallel action DAG scheduling with dependency/failure guarantees.
- [x] Differential fixtures and expanded source-only `~/code` coverage.
- [x] Formatting, linting, unit/integration tests, release build and measured evidence.

## Custom-rule and module-graph increment

- [x] Custom rule declaration/analysis: typed attributes, `DefaultInfo`, custom
      providers, depset traversal orders, artifacts and write/run/run_shell actions.
- [x] Args formatting/mappers, cross-package provider identity and output propagation.
- [x] Explicit local-registry module selection, nodep discovery and multiple-version overrides.
- [x] Scoped custom-rule differential checks, including negative analysis cases.
- [x] Captured module-graph differential: 11 exact reference JSON cases and five
      separate native-only capability-boundary probes (`artifacts/module-validation.json`).

## Local external-repository increment

- [x] Local override BUILD/`.bzl` loading with canonical/apparent repository mappings.
- [x] Lexical `.bzl` Label/default context, repository-qualified visibility and
      external artifact identity; metadata short paths remain separate from execution paths.
- [x] Lazy MODULE resolution for main-only source operations; filesystem registry
      options on query/build/mod graph.
- [x] Implement registry `source.json` type `local_path` source-root lookup.
- [x] Validate registry local-path source support, including live-source changes.
- [x] Complete the separate repository differential: 20 scoped checks
      (`artifacts/repository-validation.json`), cleanup and reviewer approval.
- [x] Record the safe native application-loading failure and unchanged source
      checkout (`artifacts/mainrepo-application-loading.json`); no application parity.

## Explicit HTTP registry and verified archive increment

- [x] Preserve selected registry origin and exact authoritative MODULE bytes.
- [x] Native bounded HTTP(S), explicit lockfile-off opt-in, 404/410 fallback and
      hard transport/metadata errors; filesystem registry behavior preserved.
- [x] Verified tar/tar.gz/ZIP materialization, mirrors, executable overlays,
      authoritative MODULE replacement, staged publication and checked caches.
- [x] Reject unsupported patches, links, archive extensions and unsafe paths;
      document strict native-profile limits, not full archive parity.
- [x] Reproduce and fix warm-cache URL-policy bypass and skipped ZIP CRC checks.
- [x] Complete 17-check remote report: three format differentials and fourteen
      native-only lifecycle/security checks, with captured cleanup receipts.
- [x] Pass 328 Rust tests, 143 Python tests, formatting, strict Clippy, release
      compilation and error-free rust-analyzer diagnostics.
- [x] Preserve adjacent differential coverage; replace the obsolete HTTPS
      rejection probe with a genuinely unsupported registry scheme.
- [x] Probe real application loading with HTTPS: advances to the explicit
      `rules_swift@3.1.2` `use_repo_rule` blocker, preserving the checkout.

Current evidence: `artifacts/remote-validation.json`,
`artifacts/mainrepo-remote-loading.json`, `docs/REMOTE_REPOSITORIES.md`.

## Direct repository declaration increment

`use_repo_rule` metadata now uses explicit root/dependency contexts, deferred
MODULE attribute capture, and owner-scoped pending-repository diagnostics. MODULE
syntax rejects global rebinding and unsupported star-argument forms before
evaluation; ignored dev extension tags do not trigger unsupported value conversion.
This remains recording-only, not repository-rule execution. See
`docs/DIRECT_REPOSITORY_DECLARATIONS.md` for the bounded contract.

Its full check passes 349 Rust tests, 169 Python tests, formatting, strict Clippy,
and release compilation. Real-surface metadata/reference and application probes
are retained under `artifacts/direct-*` and `artifacts/mainrepo-direct-loading.json`.
The latter stops at the unsupported `hermetic_cc_toolchain` patch override.
The direct declaration report passes 46 differential cases, one lazy-loading probe
and one native-only unsupported-execution boundary. Adjacent module/local/remote
reports pass 16/20/17 checks on the same release binary.

## Bounded native text patch increment

Local single-version patches project root MODULE changes before discovery/MVS.
Original registry bytes remain separate from evaluation bytes. Archive source
materialization applies overlays, ordered verified registry patches, original
MODULE replacement, then snapshotted local patches before publication. Cache keys
include local patch contents and order; unsupported commands, external patch
inputs and live local-path transformations fail explicitly.

The full check passes 408 Rust tests and 194 Python tests, formatting, strict
Clippy and release compilation. `artifacts/patch-validation.json` passes 14 genuine
reference differential cases and 13 separately identified native-only boundaries.
Exact graph selection and built UTF-8 file bytes prove the supported pipeline.
The parser counts lexical path components before normalization and rejects
adjacent ambiguous plain file sections, whose divergent upstream behavior is
retained in `artifacts/patch-order-*-report.json`. See `docs/PATCHES.md` for limits.

The read-only application probe advances to the unsupported `rules_distroless`
Git override; the checkout remains unchanged. This is not application query,
build or test success, nor full patch/Bazel compatibility.

## Commit-pinned Git increment

The native engine uses isolated system Git for full-commit HTTPS/file overrides,
verifies fetched/checked-out SHA identity, validates final patched MODULE before
publication, and rechecks source manifests on cache hits. Discovery and repository
access share one normalized cache path; CLI-relative paths remain cwd-relative.
The regular-file-only profile and subprocess/export limits are documented in
`docs/GIT_OVERRIDES.md`.

The full check passes 452 Rust tests and 216 Python tests, formatting, strict
Clippy and release compilation. The real-Git report passes four genuine Bazel
differentials and 15 native-only checks. Public API/CLI regressions also prove
case-insensitive full-SHA consistency and offline reuse of a workspace-relative
library cache. Concurrent Linux procfs exit sentinels/ESRCH are distinguished from
permission and malformed-data errors, preserving fail-closed cleanup.

The application fetch verifies the requested `rules_distroless` commit but stops
at its tracked internal symlink. The link is not omitted or flattened; preserving
it safely is the next source-materialization increment. This remains incomplete
application query/build/test compatibility.

## Direct repository-rule increment

The bounded direct executor loads real transitive Starlark definitions, validates
whole innate usages and runs demanded file/template callbacks. It preserves
MODULE-owner mappings, private frozen helpers, label-default ownership, binary
template bytes and ordered substitutions. Explicit source/attribute guards reject
unsupported byte-string computations rather than silently changing output.

Initialization and callbacks have evaluator limits. Repository demand cycles fail
before recursive initialization; publication follows successful private execution
and verified content/mode snapshots. Every fresh invocation reevaluates callbacks.
Ordinary source aliases remain lazy and do not force unrelated extension namespace
resolution. See `docs/REPOSITORY_RULES.md` for the exact subset and API limits.

The application still stops at the unmaterialized nogo module-extension repository;
this increment does not establish application query/build/test or full parity.

Verification: 608 Rust and 270 Python tests pass, along with strict Clippy,
formatting, release compilation and error-level Rust Analyzer diagnostics. The
real CLI report passes seven Bazel differentials and nine native-only checks;
all seven adjacent suites pass against the same release with recorded cleanup.

## Preserved Git file-link increment

The preserved Git file-link implementation retains literal internal file
symlinks and records their kind/target in verified manifests. Committed blob
bytes are bounded and validated before checkout, then compared to native link
targets; policy v3 invalidates earlier unchecked link caches. Complete and
stripped namespaces plus post-patch/warm snapshots share safety validation.
Directory/external links and general source/action/load symlinks remain outside
this subset (`docs/GIT_SYMLINKS.md`).

The full check passes 497 Rust tests, with the final Python suite at 240 tests,
plus formatting, strict Clippy
and release compilation. The reviewed CLI report passes four genuine Bazel
differentials and 15 native-only checks; all six adjacent suites pass against
the same release binary with recorded cleanup.
The application probe preserves the required `rules_distroless` link but still
fails on the unmaterialized `@io_bazel_rules_nogo` extension repository. The
checkout is unchanged; no application query/build/test success is claimed.

## Credential helpers and the HTTP remote cache (N41)

- [x] Bazel 9.3 credential helpers (scopes, wildcards, `%workspace%`/PATH
      resolution, JSON protocol, timeout, per-URI cache, error texts) for the
      remote cache and the downloader.
- [x] HTTP remote cache (`/ac/`, `/cas/`, ActionResult, upload/accept flags,
      headers, timeout) with Bazel's exact REAPI action keys; spawns aligned
      with Bazel (genrule-setup.sh, strict PATH, run_shell padding, argv[0]).
- [x] Divergence D1 closed (`k8-<mode>` output roots), needed for shared keys.
- [x] Paired capture: entries shared both ways (8/8), identical AC/CAS
      contents and cold-build requests, exact helper error texts; receipt
      `tests/fixtures/remote_cache/reference_receipt.json`. gRPC caches and
      remote execution are implemented (docs/REMOTE_CACHE.md, docs/REMOTE_EXECUTION.md).

## Remaining compatibility gates

### Scalar string dictionaries (isolated branch verified)

- [x] Add ordered scalar `attr.string_dict` values across declaration, binding,
      snapshots, frozen projections and real rule/repository/tag consumers.
- [x] Verify 1,183 Rust/700 Python tests, 140 comparison phases/369 commands and
      five targeted regression matrices with independent bounded-profile review.

Safe loaded-BUILD constructor behavior intentionally differs from a reference
crash. Configurable/select/macro and repository Unicode boundaries remain explicit;
combined host-metadata integration is a separate verification gate.

### Callback host metadata (isolated branch verified)

- [x] Provide immutable Linux/x86_64 callback metadata with freeze-stable identity
      (Linux aarch64 too since the linux-arm64 port: `arch="aarch64"`),
      explicit unsupported environment access, and retained extension host flags.
- [x] Verify selected extension factors and unconditional versioned repository
      host fingerprints, including the intentional one-time publication rekey.
- [x] Verify 1,181 Rust/720 Python tests, 52 phases/124 commands, native factor
      proofs and four repository/environment regression matrices.

This branch still requires combined integration verification with scalar dictionary
attributes. No runtime host detection, emulation or full platform parity is claimed.

### Repository environment dependencies

- [x] Observe declared and dynamic repository environment inputs lazily, with
      real getenv/file/consumer behavior and keyed publication identities.
- [x] Preserve empty-profile identities and method bindings while enforcing
      redacted diagnostics, bounded observation caches and explicit exclusions.
- [x] Verify synthetic-variable reference/cache/privacy scenarios and regressions
      before claiming this repository execution profile.

Verified 1,149 Rust/671 Python tests, 67 comparison phases/353 commands and
sixteen adjacent suites. The isolated application query advances to missing
attr.string_dict; no ambient-environment or application-success equivalence is claimed.

### Native JSON codec

- [x] Implement four JSON methods with exact integer/finite-float handling,
      caller-owned decoding, typed fields and token-preserving indentation.
- [x] Verify real provider/repository action outputs, 1,024 float cases and
      bounded resource rejection before scans, sorting or integer conversion.
- [x] Complete 1,104 Rust/645 Python tests, 82 comparison phases/127 commands,
      fourteen adjacent suites and independent review.

Nested diagnostic context, builtin NativeInfo and external File roots remain
outside this profile. The preserved application advances to nonempty repository
environment dependencies, not a successful application build/test.

### Scoped subrule execution

- [x] Execute real zero-attribute subrules and declared nested calls with frozen
      ownership, current-context guards and actual action/provider outputs.
- [x] Preserve method-specific Args factory lifetime and document controlled
      rejection of expired factories instead of reproducing reference crashes.
- [x] Verify real CLI/reference/cache/source-change behavior and adjacent context
      and build-setting regressions before claiming the bounded integration.

Verified 1,057 Rust/609 Python tests, 99 comparison phases/162 commands and
thirteen adjacent suites. Default Args-file serialization is supported without
claiming deferred mapper or configurable parameter-file parity. The preserved
application advances to missing json.

Private attribute dependencies, configured toolchains/fragments and their
visibility/default semantics remain a separate increment, not ignored inputs.

### Starlark set execution

- [x] Preserve the exact pinned interpreter as a licensed, provenance-verified
      vendor baseline; verify unchanged dependency resolution and native behavior.
- [x] Repair real set methods, constructor metadata and assignment-specific
      mutation semantics without changing ordinary binary operations.
- [x] Enable genuine sets in BUILD/MODULE/.bzl and retain generated File
      dependencies through provider-contained sets; verify actual action outputs.

Production integration verified 1,011 Rust/572 Python tests, 62 comparison phases,
136 CLI commands and twelve adjacent suites. Invalid/unexported Target membership
now rejects correctly. The unchanged application advances to missing subrule.

Each stage is separately verified and committed. Default-enabled core set support
does not establish general-value formatting, disabled-flag or full Bazel parity.

### Run-environment metadata

- [x] Pin constructor, snapshot, structural equality and direct/nested return
      contracts against Bazel 9.3; approve the bounded metadata scope.
- [x] Implement genuine native values, nested transport, explicit consumers and
      ordinary top-level return rejection without run/test placeholders.
- [x] Complete the bounded 96-phase native/reference matrix, 923 Rust/519 Python
      tests, ten adjacent suites, application/analyzer probes and cleanup.
- [x] Obtain unconditional bounded-profile final review; retain the separate
      root-MODULE mismatch rather than claiming the original matrix passed.

See `docs/RUN_ENVIRONMENT_INFO.md`; automatic execution environment handling and
executable/test rule support remain outside this increment.

### Root MODULE validation

- [x] Evaluate root MODULE for local CLI query/build before BUILD loading or
      actions; preserve low-level repository laziness and unused dependency
      laziness, and reuse the recorded root when graph resolution is demanded.
- [x] Reproduce and close the retained RunEnvironmentInfo local-query phase
      mismatch with genuine-reference, caching, no-MODULE and regression checks.

Verified 952 Rust/533 Python tests, 29-phase root matrix, 98-phase metadata
matrix, ten adjacent suites and unconditional review. Original failed evidence
remains unchanged; application still stops at missing set.

### Native package specifications

- [x] Pin real group/provider, constraint and visibility contracts against Bazel
      9.3; approve owned graph and implementation boundaries.
- [x] Implement real package-group production, membership consumers, required
      providers and group visibility, including source-root validation.
- [x] Verify native/reference cases and update the previous unsupported-group
      macro boundary to genuine supported semantics.
- [x] Complete 897 Rust / 490 Python tests, both native/reference matrices,
      seven adjacent suites, application probe, analyzer and cleanup.
- [x] Obtain unconditional final review of the bounded package-specification profile.

See `docs/PACKAGE_SPECIFICATIONS.md`; reference contracts alone do not establish
native success or full parity.

### Ownership-aware symbolic macros

- [x] Pin constructor, export, visibility, output-name and implicit-source
      contracts against Bazel 9.3, then approve the bounded architecture.
- [x] Implement real no-user-attrs expansion, ownership and source eligibility.
- [x] Verify native/custom actions, private-access denials, namespace timing,
      collisions, frozen callbacks and adjacent ordinary behavior.
- [x] Complete eight reference QA families / 108 phases, 838 Rust / 469 Python
      tests, seven adjacent suites, release, analyzer, application probe and cleanup.
- [x] Obtain unconditional final review of the bounded macro profile.

This increment does not substitute a loader-only `macro` global or claim complete
symbolic-macro support. See `docs/SYMBOLIC_MACROS.md` for exact scope.

### Dynamic extension introspection

- [x] Implement active-extension-only `existing_rule` / `existing_rules`, strict
      signatures, frozen empty results, and rejection in other evaluation contexts.
- [x] Preserve genuine `maybe()` duplicate errors and execute the full unchanged
      upstream extension; pass six QA families and 70 phases with cleanup.
- [x] Pass 794 Rust tests, 446 Python tests, six adjacent suites, strict Clippy,
      release build and analyzer diagnostics on one frozen candidate.
- [x] Obtain unconditional final review of the bounded extension-call-path profile.

The application now reaches a missing `macro` global in generated globals code.
Symbolic macros require real declaration ownership and visibility semantics;
no constructor placeholder or full application success is claimed.

### Local metadata and MODULE-native version

- [x] Retain local definition metadata in direct/ordinary provenance and preserve
      existing callback-before-publication behavior and guards.
- [x] Isolate MODULE-native version bindings from BUILD-loaded `.bzl` and test
      shared-repository-set loading, ownership and unchanged warm-run execution.
- [x] Pass 788 Rust tests, 422 Python tests, strict Clippy and release build.
- [x] Pass six genuine helper/lifecycle QA families and 39 phases, preserving
      every original archive file and checking complete generated outputs.
- [x] Finish all six adjacent receipts and unconditional final review.

The preserved application now reaches missing `native.existing_rule` in genuine
`maybe()` code. Full upstream-extension execution remains unproven.

### Ordered dictionary attributes

- [x] Implement typed ordered values across custom rules, direct repositories,
      ordinary extension calls and tags, with contract-correct frozen ownership.
- [x] Preserve MODULE-end versus extension-call snapshot timing and normalize
      list/tuple attribute values consistently.
- [x] Reproduce and fix aggregate direct-default amplification before callbacks;
      pass 781 Rust tests, 408 Python tests, strict Clippy and release build.
- [x] Complete eight dictionary QA families and 146 phases plus six adjacent suites.
- [x] Obtain unconditional final review of this bounded profile.

The preserved application advances to `repository_rule(local=True)` without
checkout changes. Local lifecycle metadata and MODULE-only native version
bindings remain a separate increment; full application builds/tests are unproven.

### Bounded global PAX comments

- [x] Verify unchanged genuine archive inventory against raw headers, Python and
      Bazel's pinned Commons Compress parser before implementation.
- [x] Stream strictly framed inert comments while retaining archive path, type,
      checksum, byte/count limits and dangling-header checks.
- [x] Compare all 41 genuine files and seven directories, including licenses and
      upstream BUILD/MODULE content, without filtering or repackaging.
- [x] Pass 751 Rust tests, 388 Python tests, strict Clippy and release build.
- [x] Pass ten CLI cases, the preserved application probe, three adjacent
      suites and unconditional final review of the bounded archive profile.

Semantic global PAX fields, local PAX, GNU extensions and full extraction metadata
parity remain unsupported; this increment does not enable them silently.

### Default-only build settings

- [x] Preserve owned setting descriptors and per-invocation typed defaults.
- [x] Execute genuine skylib 1.8.2 implementations for all nine exported settings.
- [x] Match reference-confirmed fresh mutable value and provider-map getter copies.
- [x] Produce native TemplateVariableInfo and consume it through real dependencies.
- [x] Verify native default-change cache behavior without accepting CLI overrides.
- [x] Pass 741 Rust tests, 388 Python tests, strict linting, build and analyzer checks.
- [x] Preserve the application checkout and advance loading to the archive-source
      `docs_url` boundary, without claiming an application build or test success.
- [x] Pass nine validation families (55 probes, 104 engine phases), five adjacent
      CLI suites and unconditional review of the bounded default-only profile.

CLI setting overrides, configuration matching/transitions, implicit Make-variable
consumption and platform/toolchain resolution remain separate unimplemented gates.

### Genuine builtin transition

- [x] Package all 421 official Bazel 9.3 Linux x86-64 embedded-tools files with
      reproducible bytes, trusted manifest, provenance and licenses.
- [x] Add an explicit native profile with implicit `bazel_tools` edges before
      discovery/selection, key-based identity, shared ordering and normal closure.
- [x] Preserve MODULE-override metadata independently of canonical builtin
      filesystem precedence; implement native checked lazy tree publication.
- [x] Match two official 28-module selections from captured genuine registry
      metadata, including the older explicit platforms request upgrade.
- [x] Query/build through an unmodified builtin helper; provide the real Starlark
      `print` global required when loading that helper.
- [x] Correct the genuinely observed action-output permission mismatch: all
      completed regular outputs now normalize to `0555`, with v5 cache checks.
- [x] Pass 725 Rust tests, 360 Python tests, strict Clippy and release compilation.
- [x] Pass two genuine builtin CLI comparisons and six native boundary/cache
      checks, including a standalone executable process trace and cleanup.
- [x] Retry the unchanged application: now fails on genuine missing
      `platform_common` in `bazel_skylib`'s `common_settings.bzl`, not a fabricated
      builtin repository. Scratch removed and required Git link preserved.
- [x] Complete builtin/adjacent CLI reports, final-delta checks, Python suite and
      unconditional review of the bounded profile and action-permission fix.

This is an opt-in transition, not complete default builtin/registry/lockfile or
application compatibility. Default migration and functional build settings,
platform providers, SDKs and toolchains remain required work.

The bounded ordinary-extension increment adds real non-isolated callbacks and
typed immutable module/tag views. It snapshots repository arguments at call time,
binds their labels after complete sibling discovery and validates every generated
spec/import before fetching a demanded repository. Private/imported requested
symbols and cross-phase cycles are handled without fabricated repositories.
Host-side expansion and provenance limits must reject default amplification before
allocation; evaluator budgets alone are insufficient. Full extension APIs, SDKs,
metadata/facts and actual application compatibility remain separate work.

The ordinary increment is verified by 695 Rust tests, 306 Python tests, strict
Clippy, formatting, release compilation and clean Rust Analyzer diagnostics.
Eight genuine Bazel comparisons, eight native lifecycle cases, fourteen resource
control/limit checks and all eight adjacent suites pass. Final review approved
the bounded profile; the unchanged application still requires genuine builtin
module closure before further SDK/analysis compatibility can be established.

## Repository publication reuse increment (N61)

- [x] Hash each repository's specification BEFORE execution (rule identity,
      attributes, mappings, sources, host markers, declared environment values)
      and address a publication pointer per specification under
      `repositories/direct/specs/`.
- [x] Reuse verified publications on warm invocations without executing the
      repository rule; keep the content-addressed tree identity formula
      unchanged so existing identities stay stable.
- [x] Refetch exactly like Bazel: changed attributes, declared environment
      values, host markers, template contents, watched files/directories and
      observed environment values re-execute and republish.
- [x] Record watchable-input probes in manifests (names and digests only;
      environment values are never persisted), revalidated on warm calls.

- [x] (Superseded by "Status" above.) Complete Bzlmod/repository compatibility beyond local selection/loading:
      complete downloader/archive/Git semantics, full patch semantics, lockfiles, built-in closure,
      module extensions and repository rules using pinned fixtures.
- [x] (Superseded by "Status" above.) Configurations, toolchains and providers sufficient for actual repository
      Go/Python/Node rule analysis, followed by safe executable/test targets.

Captured differential artifacts record 39 custom-rule and 24 loading checks;
module JSON validation is separate from the 20 repository differential checks.
The previous local increment passed 296 Rust tests and 124 Python tests; the
remote increment's updated counts are recorded above.
This still does not mean full application builds/tests work.
