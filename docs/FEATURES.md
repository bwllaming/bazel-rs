# Implemented features and limitations

The detailed inventory of what bazel-rs implements, with links to each area's design doc. The [README](../README.md) gives the overview; [OSS_CORPUS.md](OSS_CORPUS.md) measures the result against Bazel 9.3.1 on 64 open-source projects.

## Implemented

- Workspace and package discovery; main and local external-repository labels, with a deliberately
  restricted ASCII path grammar and no symlink package directories. `.git`,
  `.direnv`, and `bazel-rs-out` are reserved directories. `.bazelignore` prefixes and
  REPO.bazel `ignore_directories()` patterns follow Bazel 9.3 (docs/IGNORED_DIRECTORIES.md).
- Real Starlark parsing/evaluation via `starlark` 0.14.2: expressions, constants,
  and comprehensions; BUILD-appropriate restrictions on definitions/control flow.
- Main and local-override repository `.bzl` loading: nested/aliased loads, frozen modules, load-cycle
  detection and legacy macros calling a Bazel-style `native` struct. Loaded
  symbols are file-local unless explicitly re-exported. `struct()` is available
  in `.bzl` files, not predeclared in BUILD files.
- Canonical/apparent repository mappings, lexical `.bzl` label/default resolution
  and repository-qualified visibility. CLI query/build first record root MODULE;
  dependency discovery and low-level source operations remain lazy. External source `File.short_path` is metadata
  (`../<canonical>/...`), distinct from its execution path (`external/<canonical>/...`).
- `glob` with `*`/`**`, sorted results, exclusions, directory filtering and
  package boundaries. Bazel 9.3 defaults to `allow_empty=False`; each inclusion
  pattern and the final result must match unless explicitly overridden.
- `filegroup(name, srcs)` and `genrule(name, srcs, outs, cmd)`; public/private,
  `__pkg__` and `__subpackages__` visibility, enforced across dependencies.
- Bazel 9.3 native rule classes at loading (`alias`, `config_setting`,
  `toolchain`, `toolchain_type`, `constraint_setting`/`constraint_value`,
  `platform`, `label_flag`/`label_setting`, `genquery`,
  `starlark_doc_extract`, `test_suite`, ...) with exact schemas, Bazel errors and
  `select()` on configurable attributes; query lists them, analysis fails
  explicitly except `filegroup`/`genrule`/`config_setting`, the alias-like
  `alias`/`label_flag`/`label_setting` and the platform rules
  `constraint_setting`/`constraint_value`/`platform` (docs/NATIVE_BUILD_RULES.md,
  docs/PLATFORMS.md).
- One native build configuration (`-c`, `--[no]stamp`, `--strip`,
  `--[no]force_pic`, `--define`, `--platforms`, `--host_platform`, Starlark
  build settings `--//pkg:flag=value`), and `select()` resolution against
  `config_setting` `values`/`define_values`/`flag_values`/`constraint_values`
  and `constraint_value` keys matched against the target platform
  (docs/CONFIGURATION.md, docs/PLATFORMS.md).
- `--use_target_platform_for_tests`, the default `test` exec group of Starlark
  test rules resolved against the genuine `@bazel_tools//tools/test`
  toolchains (built-in profile), `config_common.FeatureFlagInfo`,
  `config_feature_flag` and `config_setting(flag_values)` over feature flags
  as rules_python 1.x uses them; feature-flag transitions fail explicitly
  (docs/TEST_FLAGS.md).
- Exec groups: `rule(exec_groups)` with per-group toolchain resolution,
  `ctx.exec_groups`, automatic exec groups (`_use_auto_exec_groups`,
  `--incompatible_auto_exec_groups`), `ctx.actions.run`/`run_shell`
  `exec_group`/`toolchain`, per-group `exec_properties` and
  `exec_group_compatible_with`, `config.exec(exec_group = ...)` edges, on the
  host platform as the only execution platform (docs/EXEC_GROUPS.md).
- `package(...)` and `REPO.bazel` `repo(...)` arguments, including late
  default visibility, `licenses()`, and `exports_files`.
  Exports default to public regardless of package defaults. Implicit files inherit
  package defaults, matching Bazel 9.3's default flag setting.
- Native custom `rule` definitions with typed string/list/int/bool/label/output
  attributes, declaration snapshots, `None` fallback and definition-relative label defaults.
  Implementations run during analysis, never during query. Bazel's built-in
  attributes (`tags`, `visibility`, `testonly`, `deprecation`, `features`, ...)
  load with Bazel's schemas, drive `manual` filtering, the testonly error and
  deprecation warnings, and appear in `ctx.attr` (docs/COMMON_RULE_ATTRIBUTES.md).
- `DefaultInfo` and custom providers survive module freezing and retain identity
  across packages. Provider-carried generated files remain usable even when they
  are not default outputs. File values and depsets preserve artifact identity.
- Persistent-DAG depsets support all four orders and homogeneous File, string,
  Label, bool, int32 and immutable tuple elements, and immutable structs and
  provider instances with Bazel's equality (docs/DEPSETS.md). Native `Args` supports `add`,
  `add_all`, `add_joined`, registered top-level mappers and action-registration snapshots.
- `ctx.actions.declare_file`, binary-safe native `write`, `run_shell` and direct
  `run`. Shell arguments/environment are keyed; custom shell actions do not
  inherit genrule's strict-shell flags. Only requested output actions execute.
- `--keep_going`/`-k` for `build`, `test` and `run`: patterns and packages that
  fail to load, targets that fail to analyze and failing actions skip only what
  depends on them; everything else is built and tested, with Bazel's summary
  lines and exit codes (docs/KEEP_GOING.md).
- Build Event Protocol files for `build`, `test` and `run`
  (`--build_event_json_file`, `--build_event_binary_file`,
  `--build_event_text_file`, `--build_event_publish_all_actions`;
  `--bes_backend` is an explicit error; docs/BEP.md), `--profile=<file>[.gz]`
  Chrome trace profiles and the spawn execution logs
  (`--execution_log_compact_file`, `--execution_log_json_file`,
  `--execution_log_binary_file`; docs/PROFILE.md). All off by default.
- The `--quiet` startup option (`bazel-rs --quiet build …`, `startup --quiet`
  in rc files): only errors and the command's own output reach the console,
  like Bazel 9.3's server mode (docs/STARTUP_QUIET.md).
- `query`: Bazel 9.3's query language (every default function, set algebra,
  `let`, label/label_kind/build/package/location/minrank/maxrank/graph output,
  `--keep_going`, `--[no]implicit_deps`, `--[no]tool_deps`; docs/QUERY.md).
- `mod` with every Bazel 9.3 subcommand (graph, deps, all_paths, path,
  explain, show_repo, show_extension, dump_repo_mapping, tidy) and display
  option, on the built-in profile and every lockfile mode
  ([docs/MOD_COMMAND.md](MOD_COMMAND.md)); `--registry=file:///absolute/path`
  filesystem registries: local metadata/MVS, nodep and multiple-version selection.
  `query` and `build` also accept filesystem `--registry` options. Local override
  roots and registry `source.json` type `local_path` roots are loadable and have
  scoped differential coverage. Neither mechanism downloads repositories.
- Dependency analysis, cycle detection, generated-file dependencies, and
  validation of the selected graph before executing actions.
- Genrule Make variables `$@`, `$<`, `$(SRCS)`, `$(OUTS)`, `$(RULEDIR)`, `$(@D)`,
  the eight location functions, the configuration's variables and
  `TemplateVariableInfo` from `toolchains` (docs/MAKE_VARIABLES.md), and escaped `$$`.
- Bounded parallel action DAG execution (`build --jobs=N`) with full preflight,
  generated-input dependency tracking and failure propagation. Default parallelism
  is the available CPU count capped at 32; the library's `build()` remains serial.
- Spawns use Bazel 9.3's argv and environment: genrules run
  `bash -c 'source …/genrule-setup.sh; CMD'` (`set -euo pipefail`) with
  their configuration's action environment (strict `PATH=/bin:/usr/bin:/usr/local/bin`
  by default, N42); custom shell actions are plain `bash -c`.
  SHA256 action keys use `native-action-v8`, their manifests `native-action-v9` (entries of
  earlier binaries are executed once more: docs/DIGEST_MEMO.md, "Upgrade note"); output-content and executable
  mode validation on cache hits; per-key cross-process locks; atomic publication.
- An http(s) or REAPI gRPC (`grpc://`, `grpcs://`, `unix:`) `--remote_cache`
  with Bazel's action keys (entries are shared with genuine Bazel both ways) and Bazel's credential helpers for the cache and the
  downloader ([`docs/REMOTE_CACHE.md`](REMOTE_CACHE.md)); local results
  are uploaded per `--remote_upload_local_results` (default true, like Bazel).
- Remote execution with `--remote_executor` (build and test spawns, Bazel's
  Action digests, platforms from `exec_properties` and
  `--remote_default_exec_properties`, `--remote_local_fallback`;
  [`docs/REMOTE_EXECUTION.md`](REMOTE_EXECUTION.md)).

Unknown attributes, options, rules, and unsupported commands fail rather than
being silently ignored. rc files are evaluated like Bazel 9.3 (system, workspace,
home, `$BAZELRC` and `--bazelrc` files, imports, `common`/`always`/command groups,
`--config`, `--announce_rc`; [`docs/BAZELRC.md`](BAZELRC.md)); every
resulting option goes through the native parsers, and options the profile does not
model fail naming the rc file:line they came from. The options of real rc files
(`--repo_env` with Bazel's downloader proxy rules, relative message paths, Apple
SDK versions, test, remote and sandbox options, …) are covered in
[`docs/RC_OPTIONS.md`](RC_OPTIONS.md). `capabilities` prints the machine-readable
scope in [`docs/capabilities.json`](capabilities.json).

## Execution and cache limitations

**Trusted BUILD files and commands only. Actions execute sandboxed by default**
(on macOS through Bazel's darwin-sandbox, docs/MACOS.md; on Linux as follows)
— like Bazel 9.3's default `sandboxed` strategy
([`docs/SANDBOX.md`](SANDBOX.md)): a Landlock ruleset denies every
write outside the sandbox's writable paths (the action execroot, `TMPDIR`,
`/tmp`, `/dev/shm`, `--sandbox_writable_path` entries), so out-of-sandbox
writes fail with `EACCES` ("Permission denied") followed by Bazel's
`--sandbox_debug` suggestion. **The network stays allowed by default**
(`--sandbox_default_allow_network`, default true, like Bazel; deny with
`--nosandbox_default_allow_network` or the `block-network` tag, lift a denial
with `requires-network`). The sandbox is a filesystem-write restriction, not a
security boundary: there is no user/PID/mount namespace isolation (`/proc`
shows host processes), reads stay allowed everywhere except
`--sandbox_block_path` subtrees, and metadata operations (chmod, utime, ...)
are unrestricted. Escape hatches: `--spawn_strategy=standalone` (or
`processwrapper-sandbox`, which isolates nothing), the `no-sandbox`/`local`
tags, and `--sandbox_writable_path=<path>`. Sandbox isolation is not hermetic
execution. Each process gets exactly its Bazel action environment
(strict `PATH`, `--action_env`/`--host_action_env`, keyed inherited values and a
fresh `TMPDIR`; docs/ACTION_ENV.md) and nothing else from the caller, but
undeclared host tools/files, time and network responses are not tracked. Cache
correctness requires actions to depend only on declared inputs and a stable host
tool environment. Absolute temporary/working paths must not enter outputs.
Regular files and tree artifacts are supported; symlink outputs are real symlinks
and unresolved symlinks are unsupported (docs/ACTIONS_PARAMS.md). Inputs are
staged as read-only hardlinks to a content-addressed store and outputs are
published by hardlink/rename, never copied per action (docs/HARDLINK_STAGING.md); repository files are
links into their published trees, beside which every staged repository is bound by canonical name
(docs/REPOSITORY_SIBLING_NAMES.md). On action failure,
new scheduling stops and in-flight actions are joined. There is no process
cancellation/timeout or persistent analysis server yet. Globs do not follow
symlinks; potentially matching symlinks fail explicitly (Bazel can follow them).
`bazel-rs test` runs tests locally like Bazel 9.3 (docs/TEST_COMMAND.md; no coverage).
Full symbolic-macro schemas,
the full package-specification grammar and license metadata remain unsupported.
External loading supports the
bounded verified registry/archive, text-patch and pinned Git profiles described
in `docs/`. Direct `use_repo_rule` callbacks now have a bounded native file/template
executor; see [its exact limits](REPOSITORY_RULES.md), including Latin-1
Starlark strings and binary-preserving templates. [Ordinary module extensions](MODULE_EXTENSIONS.md)
support bounded non-isolated callbacks, typed tags and deferred repository
declarations; full extension/repository APIs and toolchains remain incomplete.
[Extension repository mapping](EXTENSION_REPO_MAPPING.md) follows Bazel 9.3
(host module mapping + siblings + self), and an apparent repository a context
repository does not see is Bazel's deferred invalid label, failing only when used.
`module_ctx` shares repository_ctx's whole StarlarkBaseExternalContext surface
(download incl. `block = False`/`auth`/`headers`, extract, file, execute, which,
watch, a working directory for string paths, full `path` values, `tag_sort_key`)
without evaluator or result-size caps ([EXTENSION_CTX_SURFACE.md](EXTENSION_CTX_SURFACE.md));
`--repository_disable_download` is a download policy, not an offline flag.
[MODULE.bazel.lock and registry caching](REGISTRY_LOCKFILE.md) cover Bazel 9.3
`--lockfile_mode` semantics for registry hashes and yanked versions, the
content-addressed registry file cache, parallel registry fetching and the
native-only `--native-lockfile` target for read-only probes. Without `--registry`
the registry is Bazel's default `https://bcr.bazel.build/`. Fast warm probes of a
real workspace use `--lockfile_mode=update --native-lockfile=/private/MODULE.bazel.lock`
with a private `--cache-dir`: the checkout is never written, and hashed registry
files come from the cache. Native writes version-28 lockfiles without the
module-extension entries Bazel would regenerate.
[Build-setting defaults](BUILD_SETTINGS.md) execute genuine implementations
and propagate native template-variable providers to explicit consumers; command-line
setting values (`--//pkg:flag=value`), `flag_values` matching and `label_flag`/`label_setting`
analysis follow [CONFIGURATION.md](CONFIGURATION.md); implicit Make expansion remains
unsupported.
[Ordered dictionary attributes](STRING_LIST_DICT.md) preserve typed values,
snapshot timing and frozen ownership across rules, repositories and extension tags.
[Label dictionaries and computed defaults](ATTR_DICTS_COMPUTED_DEFAULTS.md)
cover `attr.string_keyed_label_dict`, `attr.label_list_dict`, private function
defaults and the retained `analysis_test_transition`.
[Glob symlinks and label-keyed repository dictionaries](GLOB_SYMLINKS.md)
follow links in `glob()` like Bazel (cycles and infinite expansions included,
host-path reads only for repository-rule-generated repositories such as
`local_jdk`) and accept `attr.label_keyed_string_dict` in repository rules and tags.
[Runfiles](RUNFILES.md) cover the analysis of `runfiles`, `ctx.runfiles`,
DefaultInfo runfiles/executables, FilesToRunProvider and executable/test rules;
[runfiles trees and `run`](RUNFILES_TREES.md) build Bazel's runfiles
trees, `MANIFEST` and `_repo_mapping` files, stage tool runfiles into actions
and run executables (`bazel-rs run //target -- args`, `--script_path`).
[Genuine rules_shell](SH_BINARY.md) `sh_binary`, `sh_test` and `sh_library`
analyze and build: `attr.label_keyed_string_dict` rule values, `allow_rules`,
`flags`, `coverage_common.instrumented_files_info` and the private-API allowlist.
[The rule context surface](CTX_SURFACE.md) gives `ctx` Bazel's 36 members:
`ctx.fragments` with configuration fragments, `ctx.configuration`, output roots,
`ctx.var` and Make-variable expansion, with unmodelled members failing explicitly.
[Local repository metadata](LOCAL_REPOSITORIES.md) retains the local flag and
provides the compatibility version only in MODULE-loaded native bindings.
[Extension introspection](EXISTING_RULES.md) enforces active-callback phase
checks and preserves genuine `maybe()` duplicate-declaration behavior.
[Symbolic macros](SYMBOLIC_MACROS.md) have real expansion with user attributes,
inheritance, nesting and rule finalizers, definition ownership and
source/visibility checks.
[Labels and target patterns](LABEL_SYNTAX.md) follow Bazel 9.3's full
label grammar and error texts, `@repo` shorthand, `//...`/`:all`/`:*` patterns,
negative build patterns and package discovery over invalid directory names.
[Package specifications](PACKAGE_SPECIFICATIONS.md) connect native groups,
provider-constrained consumers, membership and visibility checks.
[`.bzl` load visibility](BZL_VISIBILITY.md) emulates `visibility()` and
per-requesting-package load checks with Bazel's exact diagnostics.
[Run-environment metadata](RUN_ENVIRONMENT_INFO.md) supports native snapshots
and nested transport to explicit consumers, not automatic run/test environments.
[Root MODULE validation](ROOT_MODULE_VALIDATION.md) records the root before
CLI target loading and reuses it without eagerly resolving unused declarations.
[Native sets](STARLARK_SETS.md) are available in BUILD, MODULE and `.bzl`,
including ordered File sets transported through custom providers.
[Provider initializers](PROVIDER_INIT.md) run `provider(init=...)` callbacks
and expose raw constructors that bypass them under the same provider key.
[Language-module globals](CC_COMMON_LOADING.md) give `.bzl` loading Bazel's
`cc_common`/`apple_common`/`platform_common` shapes; C++ analysis is unsupported.
[C++ toolchain features](CC_FEATURES.md) port Bazel's feature selection,
build-variable expansion and tool selection behind rules_cc's Starlark API.
[C++ toolchains](CC_TOOLCHAIN.md) analyze rules_cc's genuine `cc_toolchain`,
`cc_toolchain_alias` and `cc_toolchain_config` rules (host `@local_config_cc`,
zig configs) in target and exec configurations; compile/link remain unsupported.
[rules_go transitions](CONFIGURATION.md) run rules_go's genuine
`transition.bzl` with `--collect_code_coverage`, `--compilation_mode` and
`--platforms` as transition options; coverage instrumentation remains unsupported.
[rules_go cgo](CGO.md) runs every `go_library`'s `cgo_context_data_impl`
path against the host `@local_config_cc` toolchain: cgo libraries, their
binaries (external link), tests and the cgo standard library build
byte-identical to genuine Bazel; since N60 genuine `cc_import`/`cc_library`
compile and link through rules_cc's Starlark ([docs/CC_ACTIONS.md](CC_ACTIONS.md))
and the `c-archive`/`c-shared` go binaries build end to end (the c-shared
`.so` embeds its execroot path as the linker soname, so even genuine builds
differ across output roots).
[Scoped subrules](SUBRULES.md) execute declared zero-attribute helpers with
real actions and guarded contexts; private dependency attributes remain unsupported.
[String methods](STRING_METHODS.md) follow Bazel's UTF-8 byte-string case,
whitespace and `repr` rules, with invalid-UTF-8 result rows documented.
[Native JSON](JSON.md) provides a dedicated bounded codec with exact numeric
handling rather than the interpreter's incompatible generic serialization path.
[Repository environment inputs](REPOSITORY_ENVIRONMENT.md) track declared
and dynamic named reads without exposing a fabricated OS environment dictionary.
[Scalar string dictionaries](STRING_DICT.md) preserve insertion order and
snapshot semantics through rule, tag and repository attribute consumers.
[Callback host metadata](HOST_OS.md) provides the verified Linux x86_64
and aarch64 name/architecture view and explicit host-dependent repository fingerprints.
[Resolved Label repository names](LABEL_REPO_NAME.md) expose canonical
identity without changing owner mappings or hiding invalid-label timing limits.
[Label passthrough](LABEL_PASSTHROUGH.md) preserves existing Label identity
across lexical contexts while retaining explicit invalid-label timing limits.
[Genuine built-in modules](BUILTIN_MODULES.md) are injected by default,
like Bazel 9.3, using the complete verified Bazel 9.3.1 resources of the
binary's platform (Linux x86-64 or arm64); the native-only
`--experimental-builtin-modules=false` selects the explicit-module profile
(no `@bazel_tools` contents). Load caching is per package evaluation,
not a persistent incremental graph.
Action logs spool to temporary files and bounded tails are replayed to stderr.


## Behavior changes

* **Nested `MODULE.bazel`/`REPO.bazel` are no longer boundaries (N28d).** Only
  `BUILD`/`BUILD.bazel` files delimit packages, as in Bazel 9.3, which has no
  nested repositories: directories below a nested `MODULE.bazel` or
  `REPO.bazel` (an example or vendored module, test fixtures) are now part of
  the enclosing repository, so `//...` patterns and `glob()` see their
  packages and files. List such directories in `.bazelignore` (or match them
  with `ignore_directories()` in the root `REPO.bazel`) to keep them out, as
  with Bazel (docs/IGNORED_DIRECTORIES.md, docs/GLOB_SYMLINKS.md).
* **`glob()` follows symlinks (N28d).** A main-repository glob reaching a link
  to a host path fails explicitly (see docs/GLOB_SYMLINKS.md); the `bazel-*`
  convenience links (bazel-rs's and Bazel's) are skipped instead.

