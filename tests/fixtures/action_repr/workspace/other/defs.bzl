def _lib_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".custom")
    ctx.actions.run_shell(
        outputs = [out],
        inputs = [ctx.file.src],
        command = "touch $1",
        arguments = [out.path],
        mnemonic = "Custom",
        progress_message = "Custom %{label} -> %{output} from %{input}",
    )
    written = ctx.actions.declare_file(ctx.label.name + ".txt")
    ctx.actions.write(written, "x")
    return [DefaultInfo(files = depset([out, written]))]

lib = rule(_lib_impl, attrs = {"src": attr.label(allow_single_file = True)})
