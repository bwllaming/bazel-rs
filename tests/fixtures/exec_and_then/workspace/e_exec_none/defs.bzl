def _impl(ctx):
    return []

r = rule(implementation = _impl, attrs = {"tool": attr.label(cfg = config.exec().and_then(config.none()))})
