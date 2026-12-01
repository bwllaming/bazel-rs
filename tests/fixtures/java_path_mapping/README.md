# Native Java actions under path mapping

`capture.py` runs genuine Bazel 9.3.1 (`--batch --ignore_all_rc_files`, a
private output user root, `env -i`) on `ws/` (rules_java 9.1.0 and platforms
1.0.0 from bcr.bazel.build) and records `reference_receipt.json`;
`tests/java_path_mapping.rs` replays every case natively with the same
rules_java Starlark offline (tests/support/java_scaffold.rs;
docs/PATH_MAPPING.md "Native Java actions").

The main-repository `java_toolchain` uses a stand-in JDK: `jdk/bin/java` is a
shell script standing in for `java -jar JavaBuilder|Turbine` (it expands the
`@params` files, checks that every classpath, source and direct-dependency
entry is staged, writes each output as its expanded argv and the `.jdeps`
output from its classpath, deps.proto with kind EXPLICIT), `singlejar` one
for singlejar. So the outputs show the mapped command lines
(`bazel-out/cfg/...`) and the `.jdeps` the unmapping
(JavaCompileAction.createFullOutputDeps). The other tool files fail if
executed.

- `build_a`: `//pkg:l` with `--experimental_output_paths=strip` and a disk
  cache: Turbine, Javac and JavaResourceJar run mapped (`pkg:a` has a derived
  resource and a javacopt naming an output path), `pkg:l` (`local`)
  unmapped; every spawn of the JSON execution log (argv, staged inputs,
  outputs, runner, remote action digest) and the outputs' bytes.
- `build_b`: the same in another configuration (`--platform_suffix=b`,
  `--remote_download_all`): the mapped spawns are disk cache hits of
  `build_a`'s, their `.jdeps` unmapped to `k8-fastbuild-b` paths.
- `build_c`: the same with Build without the Bytes (`--platform_suffix=c`):
  the outputs genuine materializes, the cache hits' `.jdeps` unmapped.
- `local_strategy`: a mapped Javac spawn with `--strategy=Javac=local` fails
  with genuine's "requires sandboxing due to path mapping" message.

Natively, cache hits of Java compilations materialize every output, and an
empty `.jdeps` of a cache hit is written (genuine keeps it in memory): the
test compares the outputs genuine has.

Recapture: `python3 capture.py <bazel-9.3.1> <scratch dir>`.
