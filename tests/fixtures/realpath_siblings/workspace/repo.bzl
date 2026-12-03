def _sibling(rctx):
    rctx.file("bin/tool", "#!/bin/sh\necho sibling-tool-ran\n", executable = True)
    rctx.file("BUILD.bazel", 'exports_files(["bin/tool"])\n')

sibling_repo = repository_rule(implementation = _sibling)

def _wrapper(rctx):
    # toolchains_llvm's cc_wrapper.sh.tpl: %{toolchain_path_prefix} is the
    # sibling repository's execution path, external/<canonical name>/.
    rctx.template(
        "bin/wrapper",
        Label("//:wrapper.sh.tpl"),
        {"%{sibling_prefix}": "external/" + rctx.attr.sibling.repo_name + "/"},
        executable = True,
    )
    rctx.file("BUILD.bazel", 'exports_files(["bin/wrapper"])\n')

wrapper_repo = repository_rule(
    implementation = _wrapper,
    attrs = {"sibling": attr.label()},
)
