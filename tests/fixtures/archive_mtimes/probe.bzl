"""B99: extracted archive entries keep their archive mtimes (Bazel 9.3.1
CompressedTarFunction.java:152, ZipDecompressor.java:178)."""

# Regular files: time stamps (atime and mtime, setLastModifiedTime sets
# both); directories and symbolic links: whether they are newer than the
# archives' times (they get the extraction time).
_LIST = """
find . -path ./BUILD.bazel -prune -o -type f -printf '%P|%y|%T@|%A@\\n' | LC_ALL=C sort
find . -mindepth 1 ! -type f \\( -newermt @1700000000 -printf '%P|%y|recent\\n' -o -printf '%P|%y|old\\n' \\) | LC_ALL=C sort
"""

def _probe_impl(rctx):
    for archive in rctx.attr.archives:
        rctx.extract(archive)
    result = rctx.execute(["sh", "-c", _LIST])
    for line in result.stdout.splitlines():
        print("LISTING " + line)
    rctx.file("BUILD.bazel", 'exports_files(glob(["**"]))\n')

probe = repository_rule(
    implementation = _probe_impl,
    attrs = {"archives": attr.label_list()},
)

def _post_impl(rctx):
    # The published tree, as consumers see it.
    for label in rctx.attr.files:
        path = rctx.path(label)
        result = rctx.execute(["stat", "-L", "-c", "%Y", str(path)])
        print("PUBLISHED %s %s" % (label.name, result.stdout.strip()))
    rctx.file("BUILD.bazel", "")

post = repository_rule(
    implementation = _post_impl,
    attrs = {"files": attr.label_list()},
)
