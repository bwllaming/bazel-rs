"""Symbolic macro finalizers (macro(finalizer = True)) for the genuine capture."""

def _names(rules):
    return sorted(rules.keys())

def print_rules(what):
    print("%s: %s" % (what, _names(native.existing_rules())))

def _collect_impl(name, visibility):
    rules = native.existing_rules()
    print("collect %s sees %s" % (name, _names(rules)))
    native.genrule(
        name = name,
        outs = [name + ".txt"],
        srcs = [":" + r for r in _names(rules) if rules[r]["kind"] == "genrule"],
        cmd = "cat $(SRCS) > $@",
        visibility = visibility,
    )

collect = macro(implementation = _collect_impl, finalizer = True)

def _plain_impl(name, visibility):
    print("plain %s runs" % name)
    native.filegroup(name = name + "_rule", visibility = visibility)

plain = macro(implementation = _plain_impl)

def _announce_impl(name, visibility):
    print("announce %s sees %s" % (name, _names(native.existing_rules())))
    native.filegroup(name = name + "_t", visibility = visibility)

announce = macro(implementation = _announce_impl, finalizer = True)

def _inner_impl(name, visibility):
    print("inner %s sees %s" % (name, _names(native.existing_rules())))
    native.filegroup(name = name)

inner_fin = macro(implementation = _inner_impl, finalizer = True)

def _outer_impl(name, visibility):
    print("outer %s start" % name)
    inner_fin(name = name + "_inner")
    plain(name = name + "_plain")
    native.filegroup(name = name + "_own")
    print("outer %s end sees %s" % (name, _names(native.existing_rules())))

outer = macro(implementation = _outer_impl, finalizer = True)

def legacy_wrapper(name):
    native.genrule(name = name + "_gen", outs = [name + ".out"], cmd = "touch $@")
    announce(name = name + "_fin")

def _wraps_finalizer_impl(name, visibility):
    announce(name = name + "_fin")

wraps_finalizer = macro(implementation = _wraps_finalizer_impl)

def _legacy_announce(name):
    announce(name = name + "_fin")

def _wraps_legacy_impl(name, visibility):
    _legacy_announce(name)

wraps_legacy = macro(implementation = _wraps_legacy_impl)

def _peek_impl(name, visibility):
    native.existing_rules()

peek = macro(implementation = _peek_impl)

def _calls_peek_impl(name, visibility):
    peek(name = name + "_peek")

calls_peek = macro(implementation = _calls_peek_impl, finalizer = True)

def _legacy_view(name):
    rules = native.existing_rules()
    a = native.existing_rule("a")
    print("legacy view in %s: %s, a is %s" % (name, _names(rules), a["kind"] if a else None))

def _legacy_in_finalizer_impl(name, visibility):
    _legacy_view(name)
    native.filegroup(name = name)

legacy_in_finalizer = macro(implementation = _legacy_in_finalizer_impl, finalizer = True)

def _probe_impl(name, visibility):
    native.filegroup(name = name + "_own")
    for probe in ["a", "late", "first_t", name + "_own", "first", name]:
        rule = native.existing_rule(probe)
        print("probe %s: existing_rule(%r) = %s" % (name, probe, rule["kind"] if rule else None))

probe = macro(implementation = _probe_impl, finalizer = True)

def _boom_impl(name, visibility):
    print("boom %s runs" % name)
    native.filegroup(name = name + "_before")
    fail("boom from " + name)

boom = macro(implementation = _boom_impl, finalizer = True)

def _mandatory_impl(name, visibility, needed):
    pass

mandatory = macro(implementation = _mandatory_impl, attrs = {"needed": attr.string(mandatory = True)})

def _attrs_impl(name, visibility, deps, msg, flag, opt, count):
    print("attrs %s: visibility=%s deps=%s msg=%r flag=%s opt=%s count=%s" % (name, visibility, deps, msg, flag, opt, count))
    native.filegroup(name = name, srcs = deps, visibility = visibility)

attrs_fin = macro(
    implementation = _attrs_impl,
    finalizer = True,
    attrs = {
        "deps": attr.label_list(),
        "msg": attr.string(configurable = False),
        "flag": attr.bool(default = True),
        "opt": attr.label(),
        "count": attr.int(default = 3),
    },
)

def _selfrec_impl(name, visibility):
    print("selfrec %s runs" % name)
    selfrec(name = name + "_again")

selfrec = macro(implementation = _selfrec_impl, finalizer = True)

def _make_taken_impl(name, visibility):
    native.filegroup(name = "taken")

make_taken = macro(implementation = _make_taken_impl, finalizer = True)

def _hard_fin_impl(name, visibility):
    native.filegroup(name = name, srcs = ["//vis_dep:secret"])

hard_fin = macro(implementation = _hard_fin_impl, finalizer = True)

def _hard_plain_impl(name, visibility):
    native.filegroup(name = name, srcs = ["//vis_dep:secret"])

hard_plain = macro(implementation = _hard_plain_impl)

def _returns_impl(name, visibility):
    native.filegroup(name = name)
    return 1

returns = macro(implementation = _returns_impl, finalizer = True)

def _globber_impl(name, visibility):
    native.glob(["*.txt"], allow_empty = True)

globber = macro(implementation = _globber_impl, finalizer = True)

def _outputs_impl(name, visibility):
    native.genrule(name = name, outs = [name + ".out"], cmd = "echo finalized > $@", visibility = visibility)

outputs = macro(implementation = _outputs_impl, finalizer = True)

def _outer_boom_impl(name, visibility):
    boom(name = name + "_inner")

outer_boom = macro(implementation = _outer_boom_impl, finalizer = True)

def _labels_impl(ctx):
    return []

labels_rule = rule(implementation = _labels_impl, attrs = {"deps": attr.label_list()})
