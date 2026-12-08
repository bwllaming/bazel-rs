def _mut_impl(target, ctx):
    which = ctx.attr.which
    if which.startswith("files."):
        value = getattr(ctx.rule.files, which[len("files."):])
    else:
        value = getattr(ctx.rule.attr, which)
    print("MUT %s %s %s %s" % (target.label, which, type(value), len(value)))
    if type(value) == "list":
        value.append(None)
    else:
        value["k"] = "v"
    print("MUTATED %s %s" % (target.label, which))
    return []

mut = aspect(
    implementation = _mut_impl,
    attrs = {"which": attr.string(values = [
        "_action_listener",
        "_implicit_tests",
        "define_values",
        "features",
        "files.srcs",
        "flag_values",
        "outs",
        "srcs",
        "tags",
        "tests",
        "values",
        "visibility",
    ])},
)

def _probe_impl(ctx):
    return []

probe = rule(_probe_impl, attrs = {
    "deps": attr.label_list(aspects = [mut]),
    "which": attr.string(),
})

def _flag_impl(ctx):
    return []

flag = rule(_flag_impl, build_setting = config.string(flag = True))
