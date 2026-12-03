_PROBE = """#!/bin/bash
root="{root}"
for w in "$root"/*/bin/wrapper; do :; done
abs="$(cd "$(dirname "$w")" && pwd)/wrapper"
echo "{kind}_ran=$("$abs" 2>&1 || echo "exit $?")"
"""

def _probe(ctx, kind, root):
    exe = ctx.actions.declare_file(ctx.label.name + ".sh")
    ctx.actions.write(exe, _PROBE.format(kind = kind, root = root), is_executable = True)
    files = [ctx.file.wrapper, ctx.file.sibling]
    return [DefaultInfo(executable = exe, runfiles = ctx.runfiles(files = files))]

_ATTRS = {
    "sibling": attr.label(allow_single_file = True),
    "wrapper": attr.label(allow_single_file = True),
}

def _probe_test(ctx):
    return _probe(ctx, "test_runfile_absolute", "$TEST_SRCDIR")

probe_test = rule(implementation = _probe_test, test = True, attrs = _ATTRS)

def _runner(ctx):
    return _probe(ctx, "tool_runfile_absolute", "$0.runfiles")

runner = rule(implementation = _runner, executable = True, attrs = _ATTRS)
