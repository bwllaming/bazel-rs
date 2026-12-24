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
