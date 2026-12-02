load("@rules_python//:flag.bzl", "FlagInfo")

def _impl(ctx):
    f = ctx.fragments
    values = " ".join(["%s=%s" % (t.label.name, t[FlagInfo].value) for t in ctx.attr._flags])
    print("%s zip_selected=%s %s" % (ctx.label.name, ctx.attr.zip, values))
    print("%s py=%s bazel_py=%s" % (ctx.label.name, hasattr(f, "py"), hasattr(f, "bazel_py")))
    return []

probe = rule(
    implementation = _impl,
    fragments = ["py", "bazel_py"],
    attrs = {
        "tool": attr.label(cfg = "exec"),
        "zip": attr.string(),
        "_flags": attr.label_list(default = [
            "@rules_python//python/config_settings:build_python_zip",
            "@rules_python//python/config_settings:incompatible_default_to_explicit_init_py",
            "@rules_python//python/config_settings:experimental_python_import_all_repositories",
            "@rules_python//python/config_settings:python_path",
        ]),
    },
)
