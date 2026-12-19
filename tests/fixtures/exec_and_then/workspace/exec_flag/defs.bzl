MODE = "//command_line_option:compilation_mode"

def _flag_patch_impl(settings, attr):
    return {"//flags:patched": "patched-" + str(settings[MODE]) + "-" + settings["//flags:kept"]}

flag_patch = transition(
    implementation = _flag_patch_impl,
    inputs = [MODE, "//flags:kept"],
    outputs = ["//flags:patched"],
)

def _flag_writer_impl(settings, attr):
    return {"//flags:patched": "written-before-exec"}

flag_writer = transition(implementation = _flag_writer_impl, inputs = [], outputs = ["//flags:patched"])

def _impl(ctx):
    return [DefaultInfo(files = depset(ctx.files.tool))]

after = rule(implementation = _impl, attrs = {"tool": attr.label(cfg = config.exec().and_then(flag_patch))})
before = rule(implementation = _impl, attrs = {"tool": attr.label(cfg = flag_writer.and_then(config.exec()))})
