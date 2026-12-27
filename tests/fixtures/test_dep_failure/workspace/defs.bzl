def _script_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".sh")
    # (A sharded test advertises its sharding support.)
    script = "#!/bin/sh\n[ -z \"$TEST_SHARD_STATUS_FILE\" ] || touch \"$TEST_SHARD_STATUS_FILE\"\nexit %d\n"
    ctx.actions.write(out, script % ctx.attr.code, is_executable = True)
    runfiles = ctx.runfiles(files = ctx.files.data)
    for dep in ctx.attr.deps:
        runfiles = runfiles.merge(dep[DefaultInfo].default_runfiles)
    return [DefaultInfo(executable = out, runfiles = runfiles)]

script_test = rule(
    implementation = _script_impl,
    attrs = {
        "code": attr.int(),
        "data": attr.label_list(allow_files = True),
        "deps": attr.label_list(),
    },
    test = True,
)

def _runfiles_lib_impl(ctx):
    # Its files reach a consumer's runfiles only, never its files to build.
    return [DefaultInfo(runfiles = ctx.runfiles(files = ctx.files.srcs))]

runfiles_lib = rule(
    implementation = _runfiles_lib_impl,
    attrs = {"srcs": attr.label_list(allow_files = True)},
)
