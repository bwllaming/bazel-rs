# MODULE flag aliases (Bazel 9.3)

`flag_alias(name = "flavor", starlark_flag = "//settings:flavor")` is retained
as typed module metadata and applied to real configuration consumers. It does
**not** generate repositories or BUILD `alias` targets.

## Ownership and precedence

* Labels normalize in the declaring module's namespace, including its own
  `repo_name`, relative labels and root `@//` references. Each selected module's
  full repository mapping resolves its destinations, including transitive-only
  dependencies and extension imports.
* Root then selected dependencies in breadth-first/declaration order contribute
  aliases; a later module replaces an earlier module's same-name alias. Unselected
  versions contribute none; overrides replace the supplying module normally.
* A duplicate name within one MODULE is an error. Calls are keyword-only,
  strings are required, labels are validated, and a later `module()` fails.
* Build/run/test/cquery inject MODULE aliases before the rc/CLI second parse.
  Explicit rc/CLI definitions override them for subsequent arguments. Like the
  actual 9.3 dispatcher, this parse starts with first-pass explicit aliases, so
  an otherwise unknown CLI name can precede its CLI definition. Substitutions
  follow parse order; values retain rc/config/CLI priority order.
* `--name=value` and bare boolean `--name` use the setting's actual type.
  `--noname` is **not** alias negation. A colliding native option's `--no` form
  and abbreviation still refer to that native option. Exact long names can
  shadow native options: aliased `--compilation_mode=opt` leaves native mode
  at `fastbuild` and sets the Starlark destination to `opt`.

Loading-only `query` accepts MODULE declarations but does not expose their
names as CLI options. Analyzing commands must resolve the selected module graph
even when the requested target is local: otherwise dependency aliases would be
silently lost. This intentionally replaces the previous explicit-module-profile
laziness for unused dependencies/overrides; loading-only query stays lazy.

## Consumers and identities

Resolved aliases are part of the native configuration (omitted from the
identity when empty, so old default identities do not change), visible in
cquery/config (`flag_alias: []` when empty, like genuine), and used by
`config_setting(values=...)` including its real prerequisites and configured
`:flag_alias_settings` attribute. Conflicting alias/explicit flag expectations
fail. Starlark transitions keep their given dictionary keys but read/write the
destination settings; conflicting writes fail. Exec configurations keep the
parent's aliases (ExecTransitionFinalizer.patch copies
`commandLineFlagAliases`, ExecutionTransitionFactory.java:224-226; genuine
`config` lists them on exec configurations); the settings themselves retain
their existing exec-scope rules.

## Bazel's hard-coded rules_python aliases (OSS corpus B95)

SkyframeExecutor.getFlagAliases also adds PY_FLAG_ALIASES and
BAZEL_PY_FLAG_ALIASES (SkyframeExecutor.java:3283-3310) when it reaches a
selected module named `rules_python` whose MODULE-declared version is above
`1.6.100` or does not start with `1.` (so `1.7.0`, prereleases of 1.7, `0.x`,
`2.x` and an empty version) and that declares no `flag_alias` itself:
`build_python_zip`, `incompatible_default_to_explicit_init_py` (both while
`--incompatible_remove_ctx_py_fragment`, default true) and `python_path`,
`experimental_python_import_all_repositories` (while
`--incompatible_remove_ctx_bazel_py_fragment`, default true) become
`@@<rules_python canonical name>//python/config_settings:<name>` (`@@//…`
for a root module named rules_python), inserted at that module's place in the
root-then-BFS order. bazel_tools depends on rules_python 1.7.0, so every
analyzing command of a MODULE workspace has them: `--build_python_zip`,
`--incompatible_default_to_explicit_init_py=…`, `--python_path=…` and
`--experimental_python_import_all_repositories=…` (command line, rc files,
`common` lines alike) set rules_python's Starlark flags, which rules_python
>= 1.7 reads because `ctx.fragments.py`/`bazel_py` are absent. The four native
options are table-driven configuration data (crate::configuration
VALUE_OPTIONS): the first parse, non-analyzing commands (`info`) and the
never-aliased `--nobuild_python_zip`/`--noexperimental_python_import_all_repositories`
accept them, `--build_python_zip` warns its deprecation on each parse, and
`query` reports them unrecognized. Genuine capture: tests/fixtures/py_flag_aliases.
Boundary: where genuine keeps the native fragments (rules_python 1.x <=
1.6.100 selected through an override, or its own `flag_alias`), the native
profile has none; rules_python <= 1.6 reads them unconditionally and fails
loudly. `--noincompatible_remove_ctx_{,bazel_}py_fragment` stay unsupported.

Resolution/reparsing takes place inside the existing snapshot recording window.
MODULE changes and selected graph inputs invalidate snapshots; alias destinations
and explicit definitions affect configuration identity. No new cache/store or
global action-key version is introduced. Lockfile registry hashes and extension
usage identities retain their existing representation.

## Explicit native boundaries

* Aliasing bootstrap/execution options is not implemented. Known
  non-configuration aliases (including unmodelled `disk_cache` and
  `compile_one_dependency`) fail even when unused instead of changing when
  unsupported command options are rejected. Names excluded from
  snapshot keys (for example `jobs`), plus rc/parser controls `config`,
  `enable_platform_specific_config`, and `flag_alias`, fail even when unused,
  preventing a warm snapshot from hiding an unsupported use.
  Genuine 9.3 **does** allow those collisions; this is an explicit native-profile
  limitation, not a claimed Bazel restriction.
* Unmodelled native configuration names wait for MODULE aliases only when their
  first-pass converter is supported (`Boolean`, `TriState`, `String`). Other
  native converters fail closed. Invalid native values still fail before MODULE
  resolution. An explicit CLI alias preceding the value bypasses the native
  converter like Bazel; later alias-definition errors never overtake earlier
  native conversion errors.
* Split values of aliased native options (`--compilation_mode opt`) fail explicitly;
  use `--compilation_mode=opt`. Starlark flags require equals syntax for values.
* CLI `--flag_alias` on non-analyzing commands is still unsupported, not accepted
  as a no-op. Platform-based flags remain unsupported by the existing platform
  consumer. Bazel's hard-coded rules_python aliases follow its version rule
  (above).
* Native diagnostics use the existing native exit codes and source formatting.
  Genuine 9.3 crashes with exit 37 on duplicate MODULE aliases and invalid MODULE
  alias names during injection; native reports ordinary errors instead.

## Evidence

`tests/module_flag_alias.rs` exercises root/dependency local-registry fixtures,
typed action outputs, native collisions, rc/config/CLI precedence, transitive
ownership, selected versions/overrides, warm changed destinations, cquery,
`select()` and transitions, declaration errors and fail-closed surfaces.
`tests/fixtures/module_flag_alias/reference.tsv` is a compact independent genuine
9.3 ELF capture; no genuine Bazel runs in these tests or on user repositories.
`followup_reference.tsv` pins additional first-pass ordering and collision cases.
Canonical-root tests assert actual snapshot save/hit/strict-verify behavior both
with and without aliases, and a MODULE destination change must miss then hit with
the changed output. A separate exact-main/candidate scratch comparison reproduced
the symlinked-cache cold key change on both binaries; no snapshot-key or path-
safety change was made for it here.

Pinned source: `ModuleFileGlobals.java:1187-1212,486-520`,
`ModuleBase.getFlagAliases`, `InterimModule.toModule`,
`SkyframeExecutor.getFlagAliases`, `BlazeCommandDispatcher.java:645-776`,
`OptionsParserImpl.swapShorthandAlias`, `CoreOptionConverters.FlagAliasConverter`,
`ConfigSetting.getSettings`, `ConfigRuleClasses.FLAG_ALIAS_REFERENCES`,
`FunctionTransitionUtil` and `builtin_exec_platforms.bzl`.
