def _flag_patch_impl(settings, attr):
    return {"//flags:patched": "patched"}

flag_patch = transition(implementation = _flag_patch_impl, inputs = [], outputs = ["//flags:patched"])

def _impl(ctx):
    return []

r = rule(implementation = _impl, attrs = {"tool": attr.label(cfg = config.exec().and_then(flag_patch))})
