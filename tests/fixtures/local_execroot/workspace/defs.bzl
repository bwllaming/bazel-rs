def _tree(ctx):
    out = ctx.actions.declare_directory(ctx.label.name)
    ctx.actions.run_shell(
        outputs = [out],
        command = "mkdir -p {d}/sub && echo f > {d}/sub/f.txt && echo g > {d}/g.txt".format(d = out.path),
    )
    return [DefaultInfo(files = depset([out]))]

tree = rule(implementation = _tree)

def _tool(ctx):
    exe = ctx.actions.declare_file(ctx.label.name + ".sh")
    ctx.actions.write(exe, "#!/bin/sh\necho tool\n", is_executable = True)
    return [DefaultInfo(executable = exe, runfiles = ctx.runfiles(files = ctx.files.data))]

tool = rule(
    implementation = _tool,
    executable = True,
    attrs = {"data": attr.label_list(allow_files = True)},
)
