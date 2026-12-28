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
