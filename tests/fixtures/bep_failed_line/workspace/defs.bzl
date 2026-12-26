def _script_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".sh")
    ctx.actions.write(out, "#!/bin/sh\nexit %d\n" % ctx.attr.code, is_executable = True)
    return [DefaultInfo(executable = out, runfiles = ctx.runfiles(files = ctx.files.data))]

_ATTRS = {"code": attr.int(), "data": attr.label_list(allow_files = True)}

script_test = rule(
    implementation = _script_impl,
    attrs = _ATTRS,
    test = True,
)

script_binary = rule(
    implementation = _script_impl,
    attrs = _ATTRS,
    executable = True,
)

def _failing_binary_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".sh")
    ctx.actions.run_shell(outputs = [out], command = "exit 1", mnemonic = "Failing")
    return [DefaultInfo(executable = out)]

failing_binary = rule(
    implementation = _failing_binary_impl,
    executable = True,
)
