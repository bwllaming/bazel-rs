def _lib_impl(ctx):
    src = ctx.file.src
    custom = ctx.actions.declare_file(ctx.label.name + ".custom")
    ctx.actions.run_shell(
        outputs = [custom],
        inputs = [src],
        command = "touch $1",
        arguments = [custom.path],
        mnemonic = "Custom",
        progress_message = "Custom %{label} -> %{output} from %{input}",
    )
    default = ctx.actions.declare_file(ctx.label.name + ".default")
    ctx.actions.run_shell(outputs = [default], command = "touch " + default.path)
    named = ctx.actions.declare_file(ctx.label.name + ".named")
    ctx.actions.run_shell(outputs = [named], command = "touch " + named.path, mnemonic = "Named")
    plain = ctx.actions.declare_file(ctx.label.name + ".plain")
    ctx.actions.run_shell(
        outputs = [plain],
        command = "touch " + plain.path,
        progress_message = "No placeholders",
    )
    written = ctx.actions.declare_file(ctx.label.name + ".txt")
    ctx.actions.write(written, "x")
    script = ctx.actions.declare_file(ctx.label.name + ".sh")
    ctx.actions.write(script, "#!/bin/sh\n", is_executable = True)
    expanded = ctx.actions.declare_file(ctx.label.name + ".expanded")
    ctx.actions.expand_template(template = src, output = expanded, substitutions = {"a": "b"})
    link = ctx.actions.declare_file(ctx.label.name + ".link")
    ctx.actions.symlink(output = link, target_file = written)
    link2 = ctx.actions.declare_file(ctx.label.name + ".link2")
    ctx.actions.symlink(output = link2, target_file = written, progress_message = "Linking %{output} for %{label}")
    return [DefaultInfo(files = depset([custom, default, named, plain, written, script, expanded, link, link2]))]

lib = rule(_lib_impl, attrs = {"src": attr.label(allow_single_file = True)})

def _bin_impl(ctx):
    script = ctx.actions.declare_file(ctx.label.name)
    ctx.actions.write(script, "#!/bin/sh\n", is_executable = True)
    return [DefaultInfo(executable = script, runfiles = ctx.runfiles(files = ctx.files.data))]

bin = rule(_bin_impl, executable = True, attrs = {"data": attr.label_list(allow_files = True)})

def _describe(target):
    lines = []
    for action in target.actions:
        lines.append("%s %s | repr=%s | str=%s | fmt=%s" % (
            target.label,
            action.mnemonic,
            repr(action),
            str(action),
            "%s" % action,
        ))
    lines.append("%s list=%s" % (target.label, repr(target.actions[:1])))
    return lines

def _reader_impl(ctx):
    lines = []
    for dep in ctx.attr.deps + ctx.attr.tools:
        lines += _describe(dep)
    out = ctx.actions.declare_file(ctx.label.name + ".txt")
    ctx.actions.write(out, "\n".join(lines) + "\n")
    return [DefaultInfo(files = depset([out]))]

reader = rule(_reader_impl, attrs = {
    "deps": attr.label_list(),
    "tools": attr.label_list(cfg = "exec"),
})

def _reader_test_impl(ctx):
    lines = []
    for dep in ctx.attr.deps + ctx.attr.tools:
        lines += _describe(dep)
    print("ACTIONS\n" + "\n".join(lines))
    return [AnalysisTestResultInfo(success = True, message = "")]

# An analysis test keeps every action view (a native genrule's too).
reader_test = rule(_reader_test_impl, analysis_test = True, attrs = {
    "deps": attr.label_list(),
    "tools": attr.label_list(cfg = "exec"),
})
