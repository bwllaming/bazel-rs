# A repository like a downloaded archive: files with their own modes and
# modification times, and a relative symlink (rules_python's toolchain:
# bin/python3 -> python3.11).
def _modes_repo(rctx):
    rctx.file("BUILD.bazel", 'exports_files(glob(["r_*"]))\n')
    rctx.file("r_file.txt", "r_file\n", executable = False)
    rctx.file("r_exec.sh", "#!/bin/sh\necho r_exec\n", executable = True)
    rctx.file("r_664.txt", "r_664\n", executable = False)
    rctx.file("real.txt", "real\n", executable = False)
    result = rctx.execute(["sh", "-c", " && ".join([
        "chmod 0664 r_664.txt",
        "ln -s real.txt r_link.txt",
        "touch -h -d @1000000000 r_file.txt r_exec.sh r_664.txt real.txt r_link.txt",
    ])])
    if result.return_code:
        fail(result.stderr)

modes_repo = repository_rule(implementation = _modes_repo)
