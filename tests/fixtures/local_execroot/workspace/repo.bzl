# A generated repository (a repository rule's own files, published by
# bazel-rs into its repository store).
def _gen_repo(rctx):
    rctx.file("BUILD.bazel", 'exports_files(["g.txt"])\n')
    rctx.file("g.txt", "g\n")

gen_repo = repository_rule(implementation = _gen_repo)
