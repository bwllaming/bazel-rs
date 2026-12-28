"""A tree artifact made by a shell command: `cmd` gets the paths of the
input tree `src` (if any) and of the output tree as $1 ($2)."""

def _tree_impl(ctx):
    out = ctx.actions.declare_directory(ctx.attr.name)
    inputs = [ctx.file.src] if ctx.file.src else []
    ctx.actions.run_shell(
        inputs = inputs,
        outputs = [out],
        command = ctx.attr.cmd,
        arguments = [f.path for f in inputs] + [out.path],
        mnemonic = "ReadOnlyTree",
        progress_message = "ReadOnlyTree %{label}",
    )
    return [DefaultInfo(files = depset([out]))]

tree = rule(_tree_impl, attrs = {
    "cmd": attr.string(),
    "src": attr.label(allow_single_file = True),
})

def _file_impl(ctx):
    out = ctx.actions.declare_file(ctx.attr.name + ".txt")
    outputs = [out]
    if ctx.attr.with_target:
        outputs.append(ctx.actions.declare_file(ctx.attr.name + "_target.txt"))
    ctx.actions.run_shell(
        outputs = outputs,
        command = ctx.attr.cmd,
        arguments = [f.path for f in outputs],
        mnemonic = "FileOutput",
        progress_message = "FileOutput %{label}",
    )
    return [DefaultInfo(files = depset(outputs))]

# A file output made by a shell command: `cmd` gets its path as $1 (and,
# with `with_target`, a second declared file's as $2).
file_out = rule(_file_impl, attrs = {
    "cmd": attr.string(),
    "with_target": attr.bool(),
})

def _symlink_impl(ctx):
    out = ctx.actions.declare_symlink(ctx.attr.name)
    ctx.actions.run_shell(
        outputs = [out],
        command = ctx.attr.cmd,
        arguments = [out.path],
        mnemonic = "SymlinkOutput",
        progress_message = "SymlinkOutput %{label}",
    )
    return [DefaultInfo(files = depset([out]))]

# An unresolved symlink output made by a shell command ($1).
symlink_out = rule(_symlink_impl, attrs = {"cmd": attr.string()})
