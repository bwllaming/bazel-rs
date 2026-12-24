def _tree_impl(ctx):
    out = ctx.actions.declare_directory(ctx.label.name)
    ctx.actions.run_shell(
        outputs = [out],
        # An entry ending in "/" is an (empty) directory, any other a file
        # holding its own path.
        command = """
set -e
root="$1"
shift
mkdir -p "$root"
for entry in "$@"; do
  case "$entry" in
    */) mkdir -p "$root/$entry" ;;
    *) mkdir -p "$root/$(dirname "$entry")"; echo "$entry" > "$root/$entry" ;;
  esac
done
""",
        arguments = [out.path] + ctx.attr.entries,
        mnemonic = "MakeTree",
    )
    return [DefaultInfo(files = depset([out]))]

make_tree = rule(
    implementation = _tree_impl,
    attrs = {"entries": attr.string_list()},
)

def _probe_test_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".sh")
    ctx.actions.write(
        out,
        "\n".join([
            "#!/bin/bash",
            "# What a test sees of its tree runfiles (probe.sh), printed to its log.",
            "trees=()",
            "for tree in %s; do trees+=(\"$PWD/$tree\"); done" % " ".join([f.short_path for f in ctx.files.trees]),
            "probe=\"$PWD/%s\"" % ctx.file.probe.short_path,
            "cd \"$TEST_TMPDIR\"",
            "bash \"$probe\" probe.txt test \"${trees[@]}\"",
            "cat probe.txt",
            "",
        ]),
        is_executable = True,
    )
    return [DefaultInfo(
        executable = out,
        runfiles = ctx.runfiles(files = ctx.files.trees + [ctx.file.probe]),
    )]

probe_test = rule(
    implementation = _probe_test_impl,
    test = True,
    attrs = {
        "trees": attr.label_list(),
        "probe": attr.label(allow_single_file = True),
    },
)
