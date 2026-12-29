def _script_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".sh")
    ctx.actions.write(out, "#!/bin/sh\nexit 0\n", is_executable = True)
    return [DefaultInfo(executable = out, runfiles = ctx.runfiles(files = ctx.files.data))]

script_test = rule(
    implementation = _script_impl,
    attrs = {"data": attr.label_list(allow_files = True)},
    test = True,
)

def _impl_fail_impl(ctx):
    fail("impl error of " + ctx.label.name)

impl_fail = rule(implementation = _impl_fail_impl)
