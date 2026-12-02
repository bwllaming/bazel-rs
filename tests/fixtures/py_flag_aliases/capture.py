#!/usr/bin/env python3
"""Capture tests/fixtures/py_flag_aliases/reference.json with genuine Bazel 9.3.1.

usage: capture.py BAZEL SCRATCH

Every case runs in a fresh copy of workspace/ (with its rules_python variant
written to rp/MODULE.bazel and its optional .bazelrc) under one private
output user root, with the offline built-in registry fixture:

    BAZEL --batch [--ignore_all_rc_files | --nohome_rc --nosystem_rc]
          --output_user_root=SCRATCH/root COMMAND
          --registry=file://REPO/tests/fixtures/builtin_modules/registry
          --lockfile_mode=off ARGS

A `config` case first runs `cquery 'set(//:p //:t)'` and then `config ID`
for each listed configuration (same output base, so not --batch).
Recorded per case: the exit code and the comparable stderr lines (see
tests/py_flag_aliases.rs `comparable`), or the configurations' `flag_alias`
and `is exec configuration` lines.
"""
import json
import os
import re
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
REGISTRY = "--registry=file://" + os.path.join(REPO, "tests/fixtures/builtin_modules/registry")

# rules_python 1.7.0's non-dev bazel_deps, so the selected graph (and the
# registry's source.json set) is the real one's.
DEPS = (
    'bazel_dep(name = "bazel_features", version = "1.21.0")\n'
    'bazel_dep(name = "bazel_skylib", version = "1.8.2")\n'
    'bazel_dep(name = "rules_cc", version = "0.1.5")\n'
    'bazel_dep(name = "platforms", version = "0.0.11")\n'
    'bazel_dep(name = "protobuf", version = "29.0-rc2", repo_name = "com_google_protobuf")\n'
    'bazel_dep(name = "stardoc", version = "0.7.2", repo_name = "io_bazel_stardoc")\n'
)
VARIANTS = {
    "v170": 'module(name = "rules_python", version = "1.7.0")\n\n' + DEPS,
    "v160": 'module(name = "rules_python", version = "1.6.0")\n\n' + DEPS,
    "v000": 'module(name = "rules_python", version = "0.0.0")\n\n' + DEPS,
    "own": 'module(name = "rules_python", version = "1.7.0")\n\n'
    + DEPS
    + '\nflag_alias(\n    name = "python_path",\n'
    '    starlark_flag = "//python/config_settings:python_path",\n)\n',
}

SET = [
    "--incompatible_default_to_explicit_init_py",
    "--build_python_zip",
    "--python_path=/x",
    "--experimental_python_import_all_repositories=false",
]
RC = "common --incompatible_default_to_explicit_init_py --build_python_zip=true\n"

# (id, variant, rc file or None, command, args)
CASES = [
    ("default", "v170", None, "build", ["//:p"]),
    ("set", "v170", None, "build", ["//:p"] + SET),
    (
        "no_forms",
        "v170",
        None,
        "build",
        [
            "//:p",
            "--nobuild_python_zip",
            "--noexperimental_python_import_all_repositories",
            "--noincompatible_default_to_explicit_init_py",
        ],
    ),
    ("auto", "v170", None, "build", ["//:p", "--build_python_zip=auto"]),
    ("bogus", "v170", None, "cquery", ["//:p", "--build_python_zip=bogus"]),
    ("rc_build", "v170", RC, "build", ["//:p"]),
    ("rc_query", "v170", RC, "query", ["//:p"]),
    ("query_cli", "v170", None, "query", ["//:p", "--build_python_zip"]),
    (
        "info_cli",
        "v170",
        None,
        "info",
        [
            "--build_python_zip",
            "--nobuild_python_zip",
            "--python_path=x",
            "--incompatible_default_to_explicit_init_py",
            "--noexperimental_python_import_all_repositories",
            "workspace",
        ],
    ),
    ("v160_set", "v160", None, "build", ["//:p"] + SET),
    ("v000_set", "v000", None, "build", ["//:p"] + SET),
    ("own_set", "own", None, "build", ["//:p"] + SET),
    ("config", "v170", None, "config", []),
    ("v160_config", "v160", None, "config", []),
    ("own_config", "own", None, "config", []),
]


def prepare(scratch, case_id, variant, rc):
    ws = os.path.join(scratch, "ws", case_id)
    shutil.rmtree(ws, ignore_errors=True)
    shutil.copytree(os.path.join(HERE, "workspace"), ws)
    with open(os.path.join(ws, "rp", "MODULE.bazel"), "w") as f:
        f.write(VARIANTS[variant])
    if rc is not None:
        with open(os.path.join(ws, ".bazelrc"), "w") as f:
            f.write(rc)
    return ws


def run(bazel, scratch, ws, rc, command, args, batch=True):
    home = os.path.join(scratch, "home")
    os.makedirs(home, exist_ok=True)
    startup = ["--nohome_rc", "--nosystem_rc"] if rc is not None else ["--ignore_all_rc_files"]
    if batch:
        startup.append("--batch")
    startup += ["--output_user_root=" + os.path.join(scratch, "root"), "--host_jvm_args=-Xmx2g"]
    common = [REGISTRY, "--lockfile_mode=off"] if command not in ("info",) else []
    proc = subprocess.run(
        [bazel] + startup + [command] + common + args,
        cwd=ws,
        env={"PATH": "/usr/bin:/bin", "HOME": home},
        capture_output=True,
        text=True,
    )
    return proc


def comparable(stderr):
    """The DEBUG prints (without their location), the Option warnings and
    the ERROR lines (without the `ERROR: ` prefix)."""
    lines = []
    for line in stderr.splitlines():
        if line.startswith("DEBUG: "):
            lines.append("DEBUG " + re.sub(r"^DEBUG: .*?defs\.bzl:\d+:\d+: ", "", line))
        elif line.startswith("WARNING: Option "):
            lines.append(line)
        elif line.startswith("ERROR: "):
            lines.append("ERROR " + line[len("ERROR: "):])
    return lines


def main():
    bazel, scratch = sys.argv[1], os.path.abspath(sys.argv[2])
    os.makedirs(scratch, exist_ok=True)
    cases = []
    for case_id, variant, rc, command, args in CASES:
        ws = prepare(scratch, case_id, variant, rc)
        entry = {"id": case_id, "variant": variant, "rc": rc, "command": command, "args": args}
        if command == "config":
            q = run(bazel, scratch, ws, rc, "cquery", ["set(//:p //:t)"], batch=False)
            configs = []
            for line in sorted(q.stdout.splitlines()):
                label, _, cfg = line.partition(" (")
                cfg = cfg.rstrip(")")
                c = run(bazel, scratch, ws, rc, "config", [cfg], batch=False)
                keep = [
                    l.strip()
                    for l in c.stdout.splitlines()
                    if l.strip().startswith(("flag_alias:", "is exec configuration:"))
                ]
                configs.append({"label": label, "lines": keep})
            run(bazel, scratch, ws, rc, "shutdown", [], batch=False)
            entry["exit"] = q.returncode
            entry["configs"] = configs
        else:
            p = run(bazel, scratch, ws, rc, command, args)
            entry["exit"] = p.returncode
            entry["stderr"] = comparable(p.stderr)
        cases.append(entry)
        print(case_id, entry["exit"], file=sys.stderr)
    version = subprocess.run(
        [bazel, "--batch", "--output_user_root=" + os.path.join(scratch, "root"), "version"],
        capture_output=True,
        text=True,
        env={"PATH": "/usr/bin:/bin", "HOME": os.path.join(scratch, "home")},
        cwd=scratch,
    ).stdout.splitlines()[0]
    out = {
        "genuine": version,
        "variants": VARIANTS,
        "cases": cases,
    }
    with open(os.path.join(HERE, "reference.json"), "w") as f:
        json.dump(out, f, indent=1, sort_keys=False)
        f.write("\n")


if __name__ == "__main__":
    main()
