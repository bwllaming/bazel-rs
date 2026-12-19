MODE = "//command_line_option:compilation_mode"

def _patch_impl(settings, attr):
    return {MODE: "dbg"}

patch = transition(implementation = _patch_impl, inputs = [], outputs = [MODE])

_ff = config_common.config_feature_flag_transition("feature_flags")

def _impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".ff.txt")
    ctx.actions.write(out, "\n".join([
        str(ctx.attr._whitelist_config_feature_flag_setter.label),
        str(ctx.attr._whitelist_config_feature_flag.label) if ctx.attr._whitelist_config_feature_flag else "None",
        ctx.var["COMPILATION_MODE"],
        ctx.bin_dir.path,
    ]) + "\n")
    return [DefaultInfo(files = depset([out]))]

# A rule transition composing the feature flag transition (before or after
# a Starlark transition): its allowlist attributes are added.
flagged = rule(
    implementation = _impl,
    cfg = _ff.and_then(patch),
    attrs = {"feature_flags": attr.label_keyed_string_dict()},
)

patched_first = rule(
    implementation = _impl,
    cfg = patch.and_then(_ff),
    attrs = {"feature_flags": attr.label_keyed_string_dict()},
)
