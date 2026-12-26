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

def _dep_rule_impl(ctx):
    return []

# A rule whose `deps` take no files.
dep_rule = rule(
    implementation = _dep_rule_impl,
    attrs = {"deps": attr.label_list()},
)

def _failing_impl(ctx):
    fail("the rule implementation failed")

failing_rule = rule(implementation = _failing_impl)

def _needs_toolchain_impl(ctx):
    return []

needs_toolchain = rule(
    implementation = _needs_toolchain_impl,
    toolchains = ["//:tc_type"],
)

def failing_macro(name):
    fail("the macro failed for " + name)
