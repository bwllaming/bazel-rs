#!/usr/bin/env python3
"""Genuine (or native) capture of B107: the console and exit code of
`build` and `query` over BUILD and .bzl files with syntax errors
(docs/STARLARK_VENDOR.md "Syntax errors").

The workspace (workspace/) has one package per error: `b_*` packages hold
the error in their BUILD file, `z_*` packages in the `defs.bzl` their BUILD
file loads (an unclosed call or list, a missing comma, a bad indentation,
an unterminated string, an invalid character, `=` for `==`, a trailing
operator, a function definition or a late load in a BUILD file, a load
inside a function, a tab in the indentation, a Python keyword, two errors
in one file, a non-ASCII character outside a string, a non-ASCII string in
an error). Each package's `x` target is built and queried; two
packages also through patterns, and (B110) `build`, `test` and `query` of
the missing-comma packages through `:all`, `:x` and `/...`, with and
without --keep_going.

Every case runs on a fresh output base (genuine) or cache (native) with
`--curses=no` (`build`: and a build event JSON file); a row records the
exit code, stdout and stderr without the lines that depend on timing,
loading progress or the host (see `console`), and for `build` the build
events that tell how the command ended (see `bep_events`).

  capture.py --bazel <genuine bazel 9.3.1 binary> --scratch <dir>     (genuine)
  capture.py --native <bazel-rs> --scratch <dir>               (native)

The workspace path is <WS>, the scratch directory <S>.
"""
import argparse, json, os, re, shutil, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))

PACKAGES = sorted(
    name for name in os.listdir(os.path.join(HERE, "workspace"))
    if name.startswith(("b_", "z_")))

# (row name, command, flags, targets)
CASES = []
for package in PACKAGES:
    CASES.append((f"build_{package}", "build", [], [f"//{package}:x"]))
    CASES.append((f"query_{package}", "query", [], [f"//{package}:x"]))
CASES += [
    ("build_pattern_recursive", "build", [], ["//b_missing_comma/..."]),
    ("query_pattern_all", "query", [], ["//b_missing_comma:all"]),
    ("build_keep_going", "build", ["--keep_going"], ["//b_missing_comma:x", "//ok:x"]),
    ("query_keep_going", "query", ["--keep_going"], ["//z_missing_comma:x + //ok:x"]),
]
# B110: `build`, `test` and `query` of a package whose BUILD file (and one
# whose loaded .bzl file) does not compile, through each pattern form —
# its targets (`:all`), one target, the directory (`/...`) — with and
# without --keep_going.
# The failing package below the pattern's directory (`n_nested/sub`):
# `error loading package under directory 'n_nested'`.
for command in ("build", "test", "query"):
    for flags, tail in (([], ""), (["--keep_going"], "_kg")):
        CASES.append((f"{command}_n_nested_dots{tail}", command, flags, ["//n_nested/..."]))
for command in ("build", "test", "query"):
    for package in ("b_missing_comma", "z_missing_comma"):
        for form, suffix in (("all", ":all"), ("x", ":x"), ("dots", "/...")):
            for flags, tail in (([], ""), (["--keep_going"], "_kg")):
                CASES.append((f"{command}_{package}_{form}{tail}", command, flags,
                              [f"//{package}{suffix}"]))

# Lines that depend on timing, loading or the host.
DROP = re.compile(r"^(INFO: Analyzed |INFO: Found |INFO: Elapsed time|INFO: Invocation ID|"
                  r"Loading:|Analyzing:|Computing main repo mapping|INFO: From |"
                  r"\[\d+ / \d+\]|DEBUG: |INFO: Reading |INFO: Current date|"
                  r"Extracting Bazel installation|Starting local Bazel server|"
                  r"OpenJDK 64-Bit Server VM warning|\s*no actions running$)")


def console(text, ws, scratch):
    lines = []
    for line in text.splitlines():
        line = line.replace(ws, "<WS>").replace(scratch, "<S>")
        if DROP.match(re.sub(r"\x1b\[[0-9;]*m", "", line)):
            continue
        line = re.sub(r"Elapsed time: \d+\.\d+s", "Elapsed time: <T>s", line)
        lines.append(line)
    return lines


def id_text(event_id):
    """An event id as `kind` or `kind LABEL`."""
    (kind, body), = event_id.items()
    label = body.get("label") if isinstance(body, dict) else None
    if kind == "pattern" or kind == "patternSkipped":
        return f"{kind} {' '.join(body.get('pattern', []))}"
    return f"{kind} {label}" if label else kind


def bep_events(path, ws, scratch):
    """The events that tell how the command ended: the pattern expansion,
    the targets configured and completed, the failed actions, the tests,
    the Aborted events and BuildFinished, each in a short form (paths as
    <WS>/<S>)."""
    if not os.path.exists(path):
        return None
    events = []
    with open(path) as f:
        text = f.read().replace(ws, "<WS>").replace(scratch, "<S>")
    for line in text.splitlines():
        event = json.loads(line)
        ident = id_text(event["id"])
        if "aborted" in event:
            events.append({"aborted": ident, "reason": event["aborted"].get("reason"),
                           "description": event["aborted"].get("description")})
        elif "expanded" in event:
            events.append({"expanded": ident})
        elif "configured" in event:
            events.append({"configured": ident})
        elif "completed" in event:
            events.append({"completed": ident,
                           "success": event["completed"].get("success", False),
                           "failureDetail": event["completed"].get("failureDetail")})
        elif "action" in event:
            action = event["action"]
            events.append({"action": action.get("label"), "type": action.get("type"),
                           "exitCode": action.get("exitCode"),
                           "failureDetail": action.get("failureDetail")})
        elif "testSummary" in event:
            events.append({"testSummary": ident,
                           "status": event["testSummary"].get("overallStatus")})
        elif "finished" in event:
            events.append({"finished": event["finished"].get("exitCode"),
                           "failureDetail": event["finished"].get("failureDetail")})
    return events


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bazel")
    parser.add_argument("--native")
    parser.add_argument("--scratch", required=True)
    parser.add_argument("--only", help="comma-separated row names")
    args = parser.parse_args()
    scratch = os.path.abspath(args.scratch)
    if os.path.exists(scratch):
        subprocess.run(["chmod", "-R", "u+w", scratch], check=True)
        shutil.rmtree(scratch)
    os.makedirs(scratch)
    ws = os.path.join(scratch, "ws")
    shutil.copytree(os.path.join(HERE, "workspace"), ws)
    home = os.path.join(scratch, "home")
    os.makedirs(home)
    env = {"PATH": "/usr/bin:/bin", "HOME": home, "BAZEL_RS_MAX_MEMORY_MB": "4096"}
    for name in ("HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"):
        if name in os.environ:
            env[name] = os.environ[name]
    only = set(args.only.split(",")) if args.only else None
    rows = {}
    for name, command, flags, targets in CASES:
        if only and name not in only:
            continue
        case = os.path.join(scratch, "cases", name)
        if args.bazel:
            argv = [args.bazel, "--nosystem_rc", "--nohome_rc", "--noworkspace_rc",
                    f"--output_user_root={scratch}/our", f"--output_base={case}", "--batch",
                    "--host_jvm_args=-Xmx6g", command, f"--repository_cache={scratch}/repocache",
                    "--lockfile_mode=off"]
        else:
            argv = [args.native, "--ignore_all_rc_files", f"--cache-dir={case}", command]
            argv += os.environ.get("NATIVE_FLAGS", "").split()
        argv.append("--curses=no")
        bep = os.path.join(scratch, "bep", name + ".json")
        if command in ("build", "test"):
            os.makedirs(os.path.dirname(bep), exist_ok=True)
            argv.append(f"--build_event_json_file={bep}")
        argv += flags + targets
        run = subprocess.run(argv, cwd=ws, env=env, capture_output=True)
        # Genuine writes an event's text as ISO-8859-1 (blaze.cc): the
        # bytes of the file's chars. A byte that is no UTF-8 sequence
        # (`invalid character: 'Ã'`: one byte of `é`) is read as U+FFFD, as
        # the native replay reads both consoles (String::from_utf8_lossy).
        run.stdout = run.stdout.decode("utf-8", errors="replace")
        run.stderr = run.stderr.decode("utf-8", errors="replace")
        rows[name] = {
            "argv": [command] + flags + targets,
            "exit_code": run.returncode,
            "stdout": console(run.stdout, ws, scratch),
            "stderr": console(run.stderr, ws, scratch),
        }
        if command in ("build", "test"):
            rows[name]["bep"] = bep_events(bep, ws, scratch)
        print(f"{name}: {run.returncode}", file=sys.stderr)
    version = subprocess.run([args.bazel, "--version"], capture_output=True,
                             text=True).stdout.strip() if args.bazel else "native"
    subprocess.run(["chmod", "-R", "u+w", scratch])
    json.dump({"reference": version, "rows": rows}, sys.stdout, indent=1)
    print()


if __name__ == "__main__":
    main()
