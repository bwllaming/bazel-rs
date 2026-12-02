# Bazel 9.3's hard-coded rules_python flag aliases (OSS corpus B95)

`tests/py_flag_aliases.rs` runs every case of `reference.json` natively and
compares it with genuine Bazel 9.3.1, captured by `capture.py`:

```
python3 tests/fixtures/py_flag_aliases/capture.py \
  PATH/TO/bazel-9.3.1-linux-x86_64 SCRATCH_DIR
```

Each case copies `workspace/`, writes the case's rules_python variant to
`rp/MODULE.bazel` (and its optional `.bazelrc`) and runs with
`--registry=file://REPO/tests/fixtures/builtin_modules/registry
--lockfile_mode=off` (no network). `rp/` is a local stand-in for
rules_python (`local_path_override` from the root; bazel_tools' own
`rules_python@1.7.0` dependency resolves to it): the four
`//python/config_settings` Starlark flags Bazel aliases and rules_python
1.7.0's non-dev `bazel_dep`s, so the selected graph is the real one's. The
probe rule prints the flags' values (in a target and an exec
configuration), a `config_setting(values = {"build_python_zip": "true"})`
select and `hasattr(ctx.fragments, "py"/"bazel_py")`.

What genuine shows (SkyframeExecutor.getFlagAliases,
BlazeCommandDispatcher.java:670-722, PythonConfiguration/BazelPythonConfiguration):

* rules_python `1.7.0` and `0.0.0` (any version above `1.6.100` or not
  starting with `1.`): `--build_python_zip`,
  `--incompatible_default_to_explicit_init_py`, `--python_path` and
  `--experimental_python_import_all_repositories` set the Starlark flags,
  from the command line or a `common` rc line; config_setting `values`
  follow the alias; target and exec configurations list the four aliases
  (`config`); `ctx.fragments.py`/`bazel_py` are absent.
* `--nobuild_python_zip`/`--noexperimental_python_import_all_repositories`
  are not aliased (only `--NAME[=VALUE]` is): native no-ops.
  `--build_python_zip` warns its deprecation on every parse (also `info`);
  `--build_python_zip=auto` reaches the Starlark bool flag and fails;
  `query` does not know the options.
* rules_python `1.6.0`: no aliases, the native options are native (the
  config_setting matches the native value) and the native fragments exist.
* rules_python declaring its own `flag_alias` (here `python_path`): only
  that alias; the hard-coded ones are suppressed.

Declared divergence: the native profile never has `ctx.fragments.py` or
`bazel_py` (crate::subrule_fragments). Genuine keeps them where the
hard-coded aliases do not apply; real rules_python <= 1.6.x reads them
unconditionally and so fails loudly natively. The test expects
`py=False bazel_py=False` in those variants.
