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
