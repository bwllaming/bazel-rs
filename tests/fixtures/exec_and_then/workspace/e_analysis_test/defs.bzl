MODE = "//command_line_option:compilation_mode"

def _patch_impl(settings, attr):
    return {MODE: "dbg"}

patch = transition(implementation = _patch_impl, inputs = [], outputs = [MODE])

def _impl(ctx):
    return []

def _test_impl(ctx):
    return [AnalysisTestResultInfo(success = True, message = "ok")]

r_test = rule(
    implementation = _test_impl,
    analysis_test = True,
    attrs = {"tool": attr.label(cfg = analysis_test_transition(settings = {MODE: "opt"}).and_then(patch))},
)
