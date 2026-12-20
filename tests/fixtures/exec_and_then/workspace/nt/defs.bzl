COPT = "//command_line_option:copt"

def _copt_impl(settings, attr):
    return {COPT: ["-DFROMTRANSITION"]}

copt = transition(implementation = _copt_impl, inputs = [], outputs = [COPT])

def _impl(ctx):
    return [DefaultInfo(files = depset(ctx.files.tool))]

# A build setting rule (no toolchain resolution) whose attribute composes a
# Starlark transition with an exec transition, last.
setting = rule(
    implementation = _impl,
    build_setting = config.string(flag = True),
    attrs = {"tool": attr.label(cfg = copt.and_then(config.exec()))},
)
