MODE = "//command_line_option:compilation_mode"

def _patch_impl(settings, attr):
    return {MODE: "dbg"}

patch = transition(implementation = _patch_impl, inputs = [], outputs = [MODE])

def _impl(ctx):
    return []

r = rule(implementation = _impl, attrs = {"tool": attr.label(cfg = config.exec().and_then(transition = patch))})
