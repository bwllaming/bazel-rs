def _impl(ctx):
    return []

# A no-config attribute (NoConfigTransition.Factory.isTool: a tool dependency).
r = rule(implementation = _impl, attrs = {
    "dep": attr.label(cfg = config.none()),
    "plain": attr.label(),
})
