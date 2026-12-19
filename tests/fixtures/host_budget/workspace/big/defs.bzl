"""A large but legitimate package: list attributes, a package_group and a
JSON round trip well above the former fixed host budgets (100,000 nodes,
64 MiB weighted; json.decode 250,000 nodes, 8 MiB of input)."""

N = 110000

def big_files(name):
    native.filegroup(name = name, srcs = ["f%d.txt" % i for i in range(N)])

def _strings_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".txt")
    ctx.actions.write(out, "%d %s\n" % (len(ctx.attr.values), ctx.attr.values[-1]))
    return [DefaultInfo(files = depset([out]))]

strings_rule = rule(implementation = _strings_impl, attrs = {"values": attr.string_list()})

def big_strings(name):
    strings_rule(name = name, values = ["value_%d" % i for i in range(N)])

def big_group(name):
    native.package_group(
        name = name,
        packages = ["//consumer"] + ["//generated/p%d" % i for i in range(N)],
    )

def json_roundtrip():
    data = {"k%d" % i: ["v" * 24, i] for i in range(240000)}
    text = json.encode(data)
    back = json.decode(text)
    print("json: %d bytes, %d keys, %s" % (len(text), len(back), back["k239999"]))
