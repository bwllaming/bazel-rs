"""Build settings of the exec-propagation cases."""

FlagInfo = provider(fields = ["value"])

def _flag_impl(ctx):
    return [FlagInfo(value = ctx.build_setting_value)]

# No `scope` attribute: Scope.ScopeType.DEFAULT.
string_flag = rule(implementation = _flag_impl, build_setting = config.string(flag = True))

scoped_flag = rule(
    implementation = _flag_impl,
    build_setting = config.string(flag = True),
    attrs = {"scope": attr.string()},
)
