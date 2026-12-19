def _flag_writer_impl(settings, attr):
    return {"//flags:patched": "written-before-exec"}

flag_writer = transition(implementation = _flag_writer_impl, inputs = [], outputs = ["//flags:patched"])

def _impl(ctx):
    return []

r = rule(implementation = _impl, attrs = {"tool": attr.label(cfg = flag_writer.and_then(config.exec()))})
