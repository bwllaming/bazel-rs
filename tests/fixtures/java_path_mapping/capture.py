#!/usr/bin/env python3
"""Capture genuine Bazel 9.3.1's native Java actions under path mapping
(`--experimental_output_paths=strip`) on the fixture workspace into
reference_receipt.json (docs/PATH_MAPPING.md "Native Java actions").

Usage: capture.py GENUINE_BAZEL SCRATCH_DIR

The workspace's JDK is a stand-in (`jdk/bin/java`, a shell script that
writes each output as its expanded argv and the `.jdeps` from its
classpath), so the outputs show the mapped command lines and the `.jdeps`
the unmapping. The cases run in order in one output base; tests/
java_path_mapping.rs replays them natively.
"""

import glob
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))

COMMON = [
    "--extra_toolchains=//:registered",
    "--experimental_output_paths=strip",
    # The stand-in JavaBuilder is no persistent worker; `local` (//pkg:l)
    # cannot run sandboxed.
    "--strategy=Javac=sandboxed,local",
]

# (name, argv, kind)
CASES = [
    (
        "build_a",
        ["build", *COMMON, "--disk_cache=<DISK_CACHE>", "--execution_log_json_file=<LOG>", "//pkg:l"],
        "outputs",
    ),
    # Another configuration (output directory k8-fastbuild-b): the mapped
    # spawns are build_a's (disk cache hits); their `.jdeps` are unmapped to
    # this configuration's paths.
    (
        "build_b",
        [
            "build",
            *COMMON,
            "--platform_suffix=b",
            "--remote_download_all",
            "--disk_cache=<DISK_CACHE>",
            "--execution_log_json_file=<LOG>",
            "//pkg:l",
        ],
        "outputs",
    ),
    # The same with Build without the Bytes (toplevel): the `.jdeps` of the
    # cache hits are still unmapped (the outputs genuine materializes are
    # compared, natively a superset).
    (
        "build_c",
        [
            "build",
            *COMMON,
            "--platform_suffix=c",
            "--disk_cache=<DISK_CACHE>",
            "//pkg:l",
        ],
        "materialized",
    ),
    # A mapped Javac spawn cannot run standalone.
    (
        "local_strategy",
        [
            "build",
            "--extra_toolchains=//:registered",
            "--experimental_output_paths=strip",
            "--strategy=Javac=local",
            "--platform_suffix=d",
            "//pkg:c",
        ],
        "message",
    ),
]

OUTPUTS = ["*/bin/pkg/*.jar", "*/bin/pkg/*.jdeps", "*/bin/pkg/*_manifest_proto"]


def read_outputs(out):
    """Exec path -> sha256 of the output's bytes."""
    result = {}
    for pattern in OUTPUTS:
        for path in sorted(glob.glob(os.path.join(out, pattern))):
            exec_path = "bazel-out/" + os.path.relpath(path, out)
            result[exec_path] = hashlib.sha256(open(path, "rb").read()).hexdigest()
    return result


def spawns(log):
    """Every spawn of a JSON execution log, the compared fields, by output."""
    decoder = json.JSONDecoder()
    text = open(log).read()
    index = 0
    result = []
    while index < len(text):
        while index < len(text) and text[index].isspace():
            index += 1
        if index >= len(text):
            break
        entry, index = decoder.raw_decode(text, index)
        digest = entry.get("digest")
        result.append(
            {
                "mnemonic": entry.get("mnemonic"),
                "runner": entry.get("runner"),
                "commandArgs": entry.get("commandArgs"),
                "listedOutputs": entry.get("listedOutputs"),
                "digest": digest["hash"] if digest else None,
                "inputs": sorted([i["path"], i["digest"]["hash"]] for i in entry.get("inputs", [])),
                "actualOutputs": [
                    [o["path"], o.get("digest", {}).get("hash")] for o in entry.get("actualOutputs", [])
                ],
            }
        )
    result.sort(key=lambda spawn: spawn["listedOutputs"][0])
    return result


def summary(stderr):
    for line in stderr.splitlines():
        if re.match(r"INFO: \d+ process", line):
            return line
    return None


def main():
    genuine, scratch = sys.argv[1], os.path.abspath(sys.argv[2])
    if os.path.exists(scratch):
        subprocess.run(["chmod", "-R", "u+w", scratch], check=False)
        shutil.rmtree(scratch)
    ws = os.path.join(scratch, "ws")
    shutil.copytree(os.path.join(HERE, "ws"), ws, symlinks=True)
    home = os.path.join(scratch, "home")
    tmp = os.path.join(scratch, "tmp")
    os.makedirs(home)
    os.makedirs(tmp)
    env = {"PATH": "/usr/bin:/bin", "HOME": home, "TMPDIR": tmp, "LANG": "C.UTF-8", "LC_ALL": "C.UTF-8"}
    startup = ["--batch", "--ignore_all_rc_files", f"--output_user_root={scratch}/out"]
    disk_cache = os.path.join(scratch, "disk_cache")
    cases = {}
    for name, argv, kind in CASES:
        log = os.path.join(scratch, f"{name}.log.json")
        concrete = [arg.replace("<DISK_CACHE>", disk_cache).replace("<LOG>", log) for arg in argv]
        flags = ["--noshow_progress", "--color=no", "--curses=no"]
        process = subprocess.run(
            [genuine, *startup, concrete[0], *flags, *concrete[1:]],
            cwd=ws,
            env=env,
            capture_output=True,
            text=True,
        )
        stderr = process.stderr.replace(ws, "<WS>")
        case = {"argv": argv, "kind": kind, "exit_code": process.returncode}
        if kind == "message":
            case["message"] = next(
                line.split(" failed: ", 1)[1] for line in stderr.splitlines() if " failed: " in line
            )
        else:
            out = os.path.realpath(os.path.join(ws, "bazel-out"))
            outputs = read_outputs(out)
            if kind == "materialized":
                outputs = {path: digest for path, digest in outputs.items() if "-fastbuild-c/" in path}
            case["outputs"] = outputs
            case["summary"] = summary(stderr)
            if os.path.exists(log):
                case["spawns"] = spawns(log)
        cases[name] = case
    files = {}
    for root, _, names in sorted(os.walk(os.path.join(HERE, "ws"))):
        for name in sorted(names):
            path = os.path.join(root, name)
            files[os.path.relpath(path, HERE)] = hashlib.sha256(open(path, "rb").read()).hexdigest()
    receipt = {
        "schema": "java-path-mapping-reference-receipt/v1",
        "fixture": "java_path_mapping",
        "purpose": "native Java actions (Javac, Turbine, JavaResourceJar) under --experimental_output_paths=strip: mapped spawns (argv, parameter files, staged inputs, outputs at bazel-out/cfg), the .jdeps unmapping, a `local` target unmapped, one disk cache entry for two configurations, the sandboxing requirement",
        "reference": {
            "binary": os.path.basename(genuine),
            "sha256": hashlib.sha256(open(genuine, "rb").read()).hexdigest(),
            "startup": "--batch --ignore_all_rc_files --output_user_root=<private scratch>",
            "command_flags": "<command> --noshow_progress --color=no --curses=no <argv>",
            "environment": "env -i PATH=/usr/bin:/bin HOME/TMPDIR private LANG=C.UTF-8 LC_ALL=C.UTF-8; one workspace and output base, the cases in order; ws/MODULE.bazel: platforms 1.0.0 and rules_java 9.1.0 from bcr.bazel.build",
        },
        "fixture_files_sha256": files,
        "cases": cases,
    }
    with open(os.path.join(HERE, "reference_receipt.json"), "w") as handle:
        json.dump(receipt, handle, indent=2, sort_keys=False)
        handle.write("\n")


if __name__ == "__main__":
    main()
