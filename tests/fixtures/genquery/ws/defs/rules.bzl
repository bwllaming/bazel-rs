load("//other:extra.bzl", "SRCS")

def my_rule(name):
    native.filegroup(name = name, srcs = SRCS)
