def _custom_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".txt")
    ctx.actions.run_shell(
        outputs = [out],
        command = "echo custom > $1",
        arguments = [out.path],
        mnemonic = "Custom",
        execution_requirements = ctx.attr.requirements,
    )
    return [DefaultInfo(files = depset([out]))]

custom = rule(
    implementation = _custom_impl,
    attrs = {"requirements": attr.string_dict()},
)

def _local_test_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".sh")
    ctx.actions.write(out, "#!/bin/sh\nexit 0\n", is_executable = True)
    return [DefaultInfo(executable = out)]

local_test = rule(implementation = _local_test_impl, test = True)
