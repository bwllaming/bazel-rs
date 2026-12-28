def _script_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".sh")
    # (A sharded test advertises its sharding support.)
    script = "#!/bin/sh\n[ -z \"$TEST_SHARD_STATUS_FILE\" ] || touch \"$TEST_SHARD_STATUS_FILE\"\n"
    if ctx.attr.sleep:
        script += "sleep %d\n" % ctx.attr.sleep
    script += "exit %d\n" % ctx.attr.code
    ctx.actions.write(out, script, is_executable = True)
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
        # Seconds the test runs (the failure it races always comes first).
        "sleep": attr.int(),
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

def _built_impl(ctx):
    # Done once the deps' executables and runfiles trees are: an action
    # with their FilesToRunProviders as tools and their runfiles trees'
    # MANIFESTs (the SymlinkTree actions' outputs) as inputs.
    out = ctx.actions.declare_file(ctx.label.name + ".stamp")
    ctx.actions.run_shell(
        outputs = [out],
        inputs = [dep[DefaultInfo].files_to_run.runfiles_manifest for dep in ctx.attr.deps],
        tools = [dep[DefaultInfo].files_to_run for dep in ctx.attr.deps],
        command = "touch \"$1\"",
        arguments = [out.path],
        mnemonic = "Built",
    )
    return [DefaultInfo(files = depset([out]))]

built = rule(
    implementation = _built_impl,
    attrs = {"deps": attr.label_list()},
)
