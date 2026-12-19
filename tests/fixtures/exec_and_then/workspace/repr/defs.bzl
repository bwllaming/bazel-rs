MODE = "//command_line_option:compilation_mode"

def _patch_impl(settings, attr):
    return {MODE: "dbg"}

patch = transition(implementation = _patch_impl, inputs = [], outputs = [MODE])

def _impl(ctx):
    return []

composed = config.exec().and_then(patch)
print("repr", repr(composed), type(composed), str(composed))
print("nested", repr(patch.and_then(patch).and_then(config.exec())), type(patch.and_then(config.target())))
print("dir", dir(composed))
print("exec dir", dir(config.exec()), repr(config.exec().and_then))

r = rule(implementation = _impl)
