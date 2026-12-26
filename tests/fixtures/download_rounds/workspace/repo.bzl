def _impl(rctx):
    rctx.download(url = rctx.attr.urls, output = "f", sha256 = 64 * "0")
    rctx.file("BUILD.bazel", "")

r = repository_rule(
    implementation = _impl,
    attrs = {"urls": attr.string_list()},
)
