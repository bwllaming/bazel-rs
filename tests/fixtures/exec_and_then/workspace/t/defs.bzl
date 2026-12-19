"""config.exec().and_then(...) and transition.and_then() compositions."""

load("//flags:defs.bzl", "FlagInfo")

MODE = "//command_line_option:compilation_mode"

def _patch_impl(settings, attr):
    return {MODE: attr.mode}

# Reads the declaring rule's `mode` attribute.
patch = transition(implementation = _patch_impl, inputs = [], outputs = [MODE])

def _flag_patch_impl(settings, attr):
    return {"//flags:patched": "patched-" + str(settings[MODE]) + "-" + settings["//flags:kept"]}

flag_patch = transition(
    implementation = _flag_patch_impl,
    inputs = [MODE, "//flags:kept"],
    outputs = ["//flags:patched"],
)

COPT = "//command_line_option:copt"

def _copt_patch_impl(settings, attr):
    return {COPT: ["-DPATCHED"]}

# A second native-option patch (its value enters the ST- hash).
copt_patch = transition(implementation = _copt_patch_impl, inputs = [], outputs = [COPT])

def _split_impl(settings, attr):
    return {"a": {MODE: "dbg"}, "b": {MODE: "fastbuild"}}

split = transition(implementation = _split_impl, inputs = [], outputs = [MODE])

def _flag_text(ctx, name):
    return name + "=" + getattr(ctx.attr, "_" + name)[FlagInfo].value

def _tool_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".txt")
    lines = [
        "mode=" + ctx.var["COMPILATION_MODE"],
        "bin=" + ctx.bin_dir.path,
        "selected=" + ctx.attr.selected,
        "define_a=" + ctx.var.get("a", "unset"),
    ] + [_flag_text(ctx, name) for name in ["plain", "kept", "patched", "universal", "target", "sub", "subtle"]]
    ctx.actions.write(out, "\n".join(lines) + "\n")
    return [DefaultInfo(files = depset([out]))]

tool = rule(
    implementation = _tool_impl,
    attrs = {
        "selected": attr.string(),
        "_plain": attr.label(default = "//flags:plain"),
        "_kept": attr.label(default = "//flags:kept"),
        "_patched": attr.label(default = "//flags:patched"),
        "_universal": attr.label(default = "//flags:universal"),
        "_target": attr.label(default = "//flags:target"),
        "_sub": attr.label(default = "//flags/sub:x"),
        "_subtle": attr.label(default = "//flags/subtle:y"),
    },
)

def _use_impl(ctx):
    return [DefaultInfo(files = depset(ctx.files.tool))]

def _use_split_impl(ctx):
    print("%s split keys %s" % (ctx.label.name, sorted(ctx.split_attr.tool.keys())))
    return [DefaultInfo(files = depset(ctx.files.tool))]

def _use_rule(cfg, exec_groups = None, implementation = _use_impl):
    return rule(
        implementation = implementation,
        attrs = {
            "tool": attr.label(cfg = cfg),
            "mode": attr.string(default = "dbg"),
        },
        exec_groups = exec_groups,
    )

use_exec = _use_rule(config.exec())
use_exec_patch = _use_rule(config.exec().and_then(patch))
use_exec_copt_patch = _use_rule(config.exec().and_then(copt_patch))
use_exec_group_patch = _use_rule(config.exec("g").and_then(patch), exec_groups = {"g": exec_group()})
use_patch_exec = _use_rule(patch.and_then(config.exec()))
use_chain = _use_rule(patch.and_then(flag_patch))
use_chain3 = _use_rule(config.exec().and_then(patch).and_then(copt_patch))
use_target_patch = _use_rule(config.target().and_then(patch))
use_split_chain = _use_rule(split.and_then(flag_patch), implementation = _use_split_impl)

def _rule_patch_impl(settings, attr):
    return {MODE: "dbg"}

rule_patch = transition(implementation = _rule_patch_impl, inputs = [], outputs = [MODE])

def _passthrough_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".txt")
    ctx.actions.write(out, "mode=" + ctx.var["COMPILATION_MODE"] + "\nbin=" + ctx.bin_dir.path + "\npatched=" + ctx.attr._patched[FlagInfo].value + "\n")
    return [DefaultInfo(files = depset([out]))]

composed_rule = rule(
    implementation = _passthrough_impl,
    cfg = rule_patch.and_then(flag_patch),
    attrs = {"_patched": attr.label(default = "//flags:patched")},
)
