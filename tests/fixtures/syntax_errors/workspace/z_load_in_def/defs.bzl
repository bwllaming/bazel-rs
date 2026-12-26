# A load statement inside a function.
def f():
    load(":other.bzl", "y")
    return y

V = "v"
