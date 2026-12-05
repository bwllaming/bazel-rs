def _key(f):
    return f.basename

def _pairs(files, path):
    # key=path for every file, the tree artifact by its one file.
    pairs = []
    for f in files:
        if f.is_directory:
            pairs.append("tree_f.txt=" + path(f) + "/f.txt")
        else:
            pairs.append(_key(f) + "=" + path(f))
    return pairs

def _runfiles_path(f):
    return f.short_path

def _tree(ctx):
    out = ctx.actions.declare_directory(ctx.label.name)
    ctx.actions.run_shell(outputs = [out], command = "echo tree > %s/f.txt" % out.path)
    return [DefaultInfo(files = depset([out]))]

tree = rule(implementation = _tree)

def _alias(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".txt")
    ctx.actions.symlink(output = out, target_file = ctx.file.src)
    return [DefaultInfo(files = depset([out]))]

alias = rule(implementation = _alias, attrs = {"src": attr.label(allow_single_file = True)})

def _unresolved(ctx):
    out = ctx.actions.declare_symlink(ctx.label.name)
    ctx.actions.symlink(output = out, target_path = "dangling/target.txt")
    return [DefaultInfo(files = depset([out]))]

unresolved = rule(implementation = _unresolved)

_WRAPPER = """#!/bin/sh
exec python3 "{base}/probe.py" {kind} "{base}" "${{1:--}}" {pairs}
"""

def _wrapper(ctx, exe, kind, base):
    pairs = _pairs(ctx.files.data, _runfiles_path)
    ctx.actions.write(exe, _WRAPPER.format(base = base, kind = kind, pairs = " ".join(pairs)), is_executable = True)
    return ctx.runfiles(files = ctx.files.data + [ctx.file._probe])

def _probe_test(ctx):
    exe = ctx.actions.declare_file(ctx.label.name + ".sh")
    runfiles = _wrapper(ctx, exe, "test_runfile", "$TEST_SRCDIR/_main")
    return [DefaultInfo(executable = exe, runfiles = runfiles)]

_ATTRS = {
    "data": attr.label_list(allow_files = True),
    "_probe": attr.label(default = "//:probe.py", allow_single_file = True),
}

probe_test = rule(implementation = _probe_test, test = True, attrs = _ATTRS)

def _runner(ctx):
    exe = ctx.actions.declare_file(ctx.label.name + ".sh")
    runfiles = _wrapper(ctx, exe, "tool_runfile", "$0.runfiles/_main")
    return [DefaultInfo(executable = exe, runfiles = runfiles)]

runner = rule(implementation = _runner, executable = True, attrs = _ATTRS)

def _inputs(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".txt")
    tar = ctx.actions.declare_file(ctx.label.name + ".tar")
    zip = ctx.actions.declare_file(ctx.label.name + ".zip")
    symlink = ctx.file.symlink
    args = ["input", ".", out.path, "--tar", tar.path, "--zip", zip.path]
    args += ["--archived=" + _key(f) for f in ctx.files.archived]
    args += _pairs(ctx.files.data, lambda f: f.path) + ["ulink=" + symlink.path]
    ctx.actions.run(
        executable = "/usr/bin/python3",
        arguments = [ctx.file._probe.path] + args,
        inputs = ctx.files.data + [symlink, ctx.file._probe],
        outputs = [out, tar, zip],
    )
    return [DefaultInfo(files = depset([out, tar, zip]))]

inputs = rule(implementation = _inputs, attrs = _ATTRS | {
    "archived": attr.label_list(allow_files = True),
    "symlink": attr.label(allow_single_file = True),
})
