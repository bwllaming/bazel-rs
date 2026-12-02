# Implicit prerequisites in the repo mapping manifest (OSS corpus B93)

`tests/repo_mapping_implicit_deps.rs` builds `//:plain //:rule //:output
//:group` and compares each `bazel-bin/<target>.repo_mapping` with
`genuine/<target>.repo_mapping`, captured from genuine Bazel 9.3.1 on a copy
of `workspace/`:

```
bazel-9.3.1 --batch --ignore_all_rc_files --output_user_root=PRIVATE build \
  --registry=file://REPO/tests/fixtures/builtin_modules/registry \
  --lockfile_mode=off //:plain //:rule //:output //:group
```

The root module is named `zlib`, a module bazel_tools depends on, so
bazel_tools' repository mapping names the root (`zlib` -> `_main`) and the
compact manifest lists `bazel_tools,zlib,_main` exactly when bazel_tools is
one of the target's transitive repositories. A genrule's `$genrule_setup`
(`@bazel_tools//tools/genrule:genrule-setup.sh`) is such a dependency in
genuine, for the genrule's label, its output file and a filegroup over it
alike; `plain` has no genrule and lists only the main repository.

## Coverage (OSS corpus B94)

`coverage_workspace/` (same root module name) builds `//:t` (a test rule)
and `//:m` (a test rule with `_lcov_merger =
configuration_field("coverage", "output_generator")`, executable, exec),
without and with `--collect_code_coverage`; `genuine/plain_*` and
`genuine/coverage_*` are genuine 9.3.1's manifests (same command line as
above, plus `--collect_code_coverage` for the second). The root overrides
bazel_tools' `remote_coverage_tools` with a local repository (`fake_cov`,
`override_repo`): its `coverage_report_generator` is a tool without
dependencies, its `lcov_merger` one with a file of a second repository
(`other`, a `new_local_repository`, so the compact manifest keeps the two
apart). Under coverage, every test rule's late-bound
`:coverage_report_generator` adds `fake_cov`, and `//:m`'s `_lcov_merger`
adds `other` too; without coverage both are null. (With the real
`@remote_coverage_tools`, a rules_java `java_binary`, genuine's manifests
gain its repositories and the Java toolchains' — `rules_java+`,
`rules_java++toolchains+*`, `local_config_xcode` — which the native
analysis now reaches the same way; corpus-rerun3's repro, docs/OSS_CORPUS.md.)
