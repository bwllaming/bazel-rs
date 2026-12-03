# Validation history: the `~/code` application boundaries

A historical record (moved from the README) of how the native build of `~/code` progressed, increment by increment, with the evidence receipts of each step. Current results: [OSS_CORPUS.md](OSS_CORPUS.md) and the release canaries.

Module graph evidence is in `artifacts/module-validation.json`. Local external
repository differential validation passes 20 scoped checks and is not implied by
module JSON parity. Its historical native application query failed on unavailable
registry metadata for `aspect_bazel_lib@2.22.5`. The later N3 runtime-pinned query
reached the JSON resource budget in effect before the decode-only JSON capacity
profile (`ac9d646`). By the N13–N15 promotion the native query of
`//src/beyondwork.ai/utils/str:str` succeeded with the expected single-label
output; a native build of that target then passed loading and stopped at
the first analysis gap (`label_flag`/configuration). Evidence: main commit `2d2bfd4` with installed release `79bc245f…`, probe
`artifacts/probe_application_v2.py` (native `query --experimental-builtin-modules
--registry=https://bcr.bazel.build --lockfile_mode=off //src/beyondwork.ai/utils/str:str`,
isolated HOME/TMPDIR/cache, tracked checkout state asserted unchanged): query exit 0,
receipt `artifacts/mainrepo-n13-n15-promoted-loading.json` (sha256 `64213a66…`);
the same probe with `build` exits 1 at the `label_flag` analysis gap, receipt
`artifacts/mainrepo-n13-n15-promoted-build.json` (sha256 `24a46217…`). Both receipts
live in the main checkout's ignored `artifacts/` directory and are referenced from
`artifacts/n13-n15-promotion.json`; no genuine Bazel capture of this query exists. With the configuration and `select()` increment (N16a) on this tree, the same
build gets past that `label_flag` boundary and first stops at `go_library`'s own
toolchain requirement (`rule(toolchains=[@@rules_go+//go:toolchain,
@@bazel_tools//tools/cpp:toolchain_type])`, toolchain resolution is not yet
implemented); its evidence receipt is recorded in `artifacts/n16a-m1-promotion.json`
at promotion. With toolchain resolution (N17) the build of that target entered toolchain
resolution, which expanded and analyzed every registered toolchain, and then
stopped while loading rules_cc's `cc_shared_library.bzl` (computed attribute defaults
at `cc/common/semantics.bzl:62`, being added); its receipt is recorded in
`artifacts/n17-n19-promotion.json` at promotion. With label dictionary attributes, computed defaults (N20) and the repository_ctx
host APIs (N21) that load succeeds and the build stops later, while loading rules_cc's
`fdo_context.bzl` (subrule `attrs`, `cc/private/rules_impl/fdo/fdo_context.bzl:430`);
its receipt is recorded in `artifacts/n20-n21-promotion.json` at promotion. With the exec transition (N18a/N18b), repr parity (N22) and subrule
attrs/toolchains/late-bound defaults (N24) that file loads and the build stops
later, while expanding registered toolchains: the `@build_stack_rules_proto`
http_archive needs `repository_ctx.patch()` (being added in N26); its receipt is
recorded in `artifacts/n18-n22-n24-promotion.json` at promotion. With runfiles/executable rules (N23a) and repository patches, lexer and
string semantics (N26) that archive is fetched and patched, and the build
then stopped while expanding the rules_java toolchain registrations
(`java_common.google_legacy_api_enabled`, an analysis-time Java API); its
receipt is recorded in `artifacts/n23a-n26-promotion.json` at promotion.
N28 (Java semantics getters, JavaOptions version strings, no-config
`package_metadata` analysis) and the later increments moved past that
boundary; the promotion receipts continuing the chain are
`artifacts/n18c-n25-n27-n28-promotion.json`,
`artifacts/n30-n23-n31-n32-n35-n36-promotion.json`,
`artifacts/n33-n37-n44-promotion.json` and
`artifacts/n51-n54-promotion.json` (integration-15: everything through the
lockfile fail-closed write gate).

On the current tree the demonstrated `~/code` application boundaries are:

- **Build/test of `~/code` targets succeeds with the built-in modules**
  (then opted into with `--experimental-builtin-modules`, now the default;
  and `--lockfile_mode=off`): `build
  //src/beyondwork.ai/utils/str:str //:gazelle_bin //:aws_script` exits 0,
  and `test //src/beyondwork.ai/utils/str:str_test` passes
  (`Executed 1 out of 1 test: 1 test passes.`). The last analysis boundary
  was the rules_go `go_library` `OutputGroupInfo(_validation=...)` shape,
  lifted by N56 (receipt
  `tests/fixtures/validation_actions/reference_receipt.json`; probe receipts
  `artifacts/i16-app-build-final.json`, `artifacts/i16-app-test-final.json`,
  isolated HOME/TMPDIR/cache, tracked checkout state asserted unchanged).
- **The explicit-module profile stops at `@@bazel_tools` no-contents**: a
  build with `--experimental-builtin-modules=false` (the default before the
  built-in modules became it) fails with `cannot load
  '@@bazel_tools//tools/build_defs/repo/utils.bzl': the built-in repository
  @@bazel_tools is visible to every module but has no contents in the
  explicit-module profile; drop --experimental-builtin-modules=false` (receipt
  `artifacts/i16-app-defaultprofile-final.json`, recorded with the former
  wording; docs/BUILTIN_MODULES.md).
- **Lockfile update mode is functional (fail-closed)** since N52: with
  `--lockfile_mode=update --native-lockfile=<private path>` a `~/code`
  query resolves, writes the private lockfile (`moduleExtensions` entries
  with Bazel's digests) and reuses it byte-identically on the warm run
  (`resolved N module extension(s)` prints only on an actual write);
  receipt `artifacts/i16-code-lockfile-update.json` and the paired genuine
  capture `tests/fixtures/lockfile_extensions/reference_receipt.json`
  (22/22 steps exact, including its `~/code` `code_probe` cold/warm rows).
  The write gate is fail-closed and stricter than Bazel: a command that
  fails during module resolution or extension resolution writes nothing
  (docs/REGISTRY_LOCKFILE.md).

Go build/test parity beyond these targets and full-repository performance
remain unestablished. See
[`docs/REPOSITORY_VALIDATION.md`](REPOSITORY_VALIDATION.md) for implementation
scope, the source-preserving application probe and evidence boundaries.

Tiny-fixture latency is **not evidence of full-repo performance**. See
[`docs/ROADMAP.md`](ROADMAP.md) for the missing engine and compatibility work.

