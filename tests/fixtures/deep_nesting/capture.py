#!/usr/bin/env python3
"""Genuine (or native) capture of B109: the console, exit code and (for
`build`) build events of `build` and `query` over valid BUILD and .bzl
files nested deeper than Bazel's parser recurses (docs/STARLARK_VENDOR.md
"Deep nesting").

The packages are generated (see PACKAGES; tests/deep_nesting.rs writes the
same files): `d_KIND` holds the nesting in its BUILD file, `e_KIND` in the
`defs.bzl` its BUILD file loads, each a chain of `not`, `if`/`else`,
`lambda`, unary `-` (50,000 deep), parentheses or lists (20,000 deep), and
`ok` a shallow chain. Genuine reports each as `internal error: stack
overflow in Starlark parser…` at the token where its JVM stack overflowed,
followed by a Java stack trace; the trace's lines are not recorded (see
DROP).

Every case runs on a fresh output base (genuine) or cache (native) with
`--curses=no`; a row records the exit code, stdout and stderr without the
lines that depend on timing, loading progress or the host (see `console`).

  capture.py --bazel <genuine bazel 9.3.1 binary> --scratch <dir>     (genuine)
  capture.py --native <bazel-rs> --scratch <dir>               (native)

The workspace path is <WS>, the scratch directory <S>.
"""
import argparse, json, os, re, shutil, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))

# The chains, by kind: (depth, the chain at that depth).
KINDS = {
    "not": (50000, lambda n: "not " * n + "True"),
    "ifelse": (50000, lambda n: "1 if True else " * n + "1"),
    "lambda": (50000, lambda n: "lambda: " * n + "1"),
    "minus": (50000, lambda n: "-" * n + "1"),
    "paren": (20000, lambda n: "(" * n + "1" + ")" * n),
    "list": (20000, lambda n: "[" * n + "1" + "]" * n),
}

GENRULE = 'genrule(\n    name = "x",\n    outs = ["x.txt"],\n    cmd = "touch $@",\n)\n'


def packages():
    """The generated files: {relative path: content}."""
    files = {"ok/BUILD.bazel": "X = " + "not " * 50 + "True\n\n" + GENRULE}
    for kind, (depth, chain) in KINDS.items():
        files[f"d_{kind}/BUILD.bazel"] = f"X = {chain(depth)}\n\n" + GENRULE
        files[f"e_{kind}/BUILD.bazel"] = 'load(":defs.bzl", "V")\n\n' + GENRULE
        files[f"e_{kind}/defs.bzl"] = f"V = {chain(depth)}\n"
    return files


# (row name, command, flags, targets)
CASES = []
for kind in KINDS:
    for package in (f"d_{kind}", f"e_{kind}"):
        CASES.append((f"build_{package}", "build", [], [f"//{package}:x"]))
        CASES.append((f"query_{package}", "query", [], [f"//{package}:x"]))
CASES += [
    ("build_ok", "build", [], ["//ok:x"]),
    ("build_keep_going", "build", ["--keep_going"], ["//d_not:x", "//ok:x"]),
    ("query_keep_going", "query", ["--keep_going"], ["//e_not:x + //ok:x"]),
    ("query_all", "query", [], ["//d_paren:all"]),
]

# Lines that depend on timing, loading or the host.
DROP = re.compile(r"^(INFO: Analyzed |INFO: Found |INFO: Elapsed time|INFO: Invocation ID|"
                  r"Loading:|Analyzing:|Computing main repo mapping|INFO: From |"
                  r"\[\d+ / \d+\]|DEBUG: |INFO: Reading |INFO: Current date|"
                  r"Extracting Bazel installation|Starting local Bazel server|"
                  r"OpenJDK 64-Bit Server VM warning|\s*no actions running$|"
                  # The Java stack trace after `internal error: stack overflow`.
                  r"\tat |\t\.\.\. \d+ more$|java\.lang\.StackOverflowError$)")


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
    for path, content in packages().items():
        os.makedirs(os.path.dirname(os.path.join(ws, path)), exist_ok=True)
        with open(os.path.join(ws, path), "w") as f:
            f.write(content)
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
        if command == "build":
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
        if command == "build":
            rows[name]["bep"] = bep_events(bep, ws, scratch)
        print(f"{name}: {run.returncode}", file=sys.stderr)
    version = subprocess.run([args.bazel, "--version"], capture_output=True,
                             text=True).stdout.strip() if args.bazel else "native"
    subprocess.run(["chmod", "-R", "u+w", scratch])
    json.dump({"reference": version, "rows": rows}, sys.stdout, indent=1)
    print()


if __name__ == "__main__":
    main()
