MODE = "//command_line_option:compilation_mode"
COPT = "//command_line_option:copt"

def _copt_reader_impl(settings, attr):
    # Whether the execution platform's flags are already applied.
    return {MODE: "dbg" if "-DFROMPLATFORM" in settings[COPT] else "fastbuild"}

copt_reader = transition(implementation = _copt_reader_impl, inputs = [COPT], outputs = [MODE])

def _impl(ctx):
    return [DefaultInfo(files = depset(ctx.files.tool))]

r = rule(implementation = _impl, attrs = {"tool": attr.label(cfg = config.exec().and_then(copt_reader))})
