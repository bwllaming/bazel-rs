#!/usr/bin/env python3
"""Genuine (or native) capture of B108: the test summary, console, exit
code and build events of `test` (and `build`) when a test's dependency
fails to build (an action that exits 1): a `data` dependency, a
runfiles-only dependency, a dependency's dependency, and two tests sharing
the failing dependency, each beside passing tests, with and without
`--keep_going`.

The passing tests depend on a genrule that sleeps 3 s: without
`--keep_going` the failure comes first and they never run. B111: `fast1`
and `fast2` (two shards) have no such dependency, so they finish building
before the failure stops the build and are skipped after a successful
TargetComplete (also with `--runs_per_test=2`). That order is fixed, not
timed (b115): the failing genrule starts only once both are built (it
depends on `:fast_built`, an action with their executables, runfiles
trees and the trees' MANIFESTs as inputs), and both tests take 5 s, so
they are still running when the failure comes tens of milliseconds later.

Every case runs on a fresh output base (genuine) or cache (native) with
`--curses=no` and a build event JSON file; a row records the exit code,
stdout and stderr without the lines that depend on timing, loading or the
host (see `console`), and the build events that tell how the command ended
(see `bep_events`; TargetComplete with its output groups' names and its
children's ids), the order of the stream's end (see `bep_order`) and of the
failed actions and completed targets before it (see `exec_order`, B123:
two actions failing together, and one failing four seconds after another).

  capture.py --bazel <genuine bazel 9.3.1 binary> --scratch <dir>     (genuine)
  capture.py --native <bazel-rs> --scratch <dir>               (native)

The workspace path is <WS>, the scratch directory <S>.
"""
import argparse, json, os, re, shutil, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))

KG = "--keep_going"

# (row name, command, flags, targets)
CASES = []
for name, targets in [
    ("data", ["//:t_data", "//:ok1", "//:ok2"]),
    ("runfiles", ["//:t_runfiles", "//:ok1"]),
    ("dep_dep", ["//:t_dep_dep", "//:ok1"]),
    ("shared", ["//:t_share1", "//:t_share2", "//:ok1"]),
]:
    CASES.append((f"test_{name}", "test", [], targets))
    CASES.append((f"test_{name}_kg", "test", [KG], targets))
CASES += [
    ("test_alone", "test", [], ["//:t_data"]),
    ("test_all_kg", "test", [KG], ["//:all"]),
    ("build_data", "build", [], ["//:t_data", "//:ok1"]),
    # B111: tests built before the failure, skipped.
    ("test_built", "test", [], ["//:fast1", "//:t_data", "//:fast2"]),
    ("test_built_runs", "test", ["--runs_per_test=2"], ["//:fast1", "//:t_data"]),
    ("test_built_kg", "test", [KG], ["//:fast1", "//:t_data", "//:fast2"]),
    # A test the tag filter excludes, the command successful.
    ("test_tag_filtered", "test", ["--test_tag_filters=-skipme"], ["//:fast1", "//:fast_tagged"]),
    # B123: the order of failed actions' and completed targets' events.
    ("build_two_fail_kg", "build", [KG], ["//order:f1", "//order:f2", "//order:quick"]),
    ("build_late_fail_kg", "build", [KG], ["//order:f1", "//order:f_late", "//order:quick"]),
    # ... successful actions' events (published) and tests' results by time.
    ("build_publish_all_kg", "build", [KG, "--build_event_publish_all_actions"],
     ["//order:quick", "//order:slow_ok", "//order:f_late"]),
    ("test_order", "test", [], ["//order:t_quick", "//order:t_slow", "//order:slower_ok"]),
]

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
        line = re.sub(r" in \d+\.\d+s", " in <T>s", line)
        line = re.sub(r"Elapsed time: \d+\.\d+s", "Elapsed time: <T>s", line)
        lines.append(line)
    return lines


def id_text(event_id):
    """An event id as `kind` or `kind LABEL`."""
    (kind, body), = event_id.items()
    label = body.get("label") if isinstance(body, dict) else None
    if kind == "pattern" or kind == "patternSkipped":
        return f"{kind} {' '.join(body.get('pattern', []))}"
    if kind == "testResult":
        return (f"{kind} {label} run {body.get('run')} shard {body.get('shard')}"
                f" attempt {body.get('attempt')}")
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
                           "failureDetail": event["completed"].get("failureDetail"),
                           "outputGroups": [group.get("name") for group in
                                            event["completed"].get("outputGroup", [])],
                           "children": sorted(id_text(child)
                                              for child in event.get("children", []))})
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


def bep_order(path, ws, scratch):
    """How the stream ends: the ids from BuildFinished on, in order."""
    if not os.path.exists(path):
        return None
    ids = []
    with open(path) as f:
        for line in f:
            event = json.loads(line)
            ident = id_text(event["id"])
            if ident == "buildFinished" or ids:
                if not ident.startswith("progress"):
                    ids.append(ident + (" (aborted)" if "aborted" in event else ""))
    return ids


def exec_order(path, ws, scratch):
    """B123: the ActionExecuted, TargetComplete, TestResult and TestSummary
    ids before BuildFinished, in stream order (genuine's follows timing: an
    action's event when it ends, a target's completion when Skyframe
    completes it, a test's result and summary when it ends)."""
    if not os.path.exists(path):
        return None
    ids = []
    with open(path) as f:
        for line in f:
            event = json.loads(line)
            ident = id_text(event["id"])
            if ident == "buildFinished":
                break
            if ident.startswith(("actionCompleted ", "targetCompleted ", "testResult ",
                                 "testSummary ")):
                ids.append(ident)
    return ids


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
        bep = os.path.join(scratch, "bep", name + ".json")
        os.makedirs(os.path.dirname(bep), exist_ok=True)
        if args.bazel:
            argv = [args.bazel, "--nosystem_rc", "--nohome_rc", "--noworkspace_rc",
                    f"--output_user_root={scratch}/our", f"--output_base={case}", "--batch",
                    "--host_jvm_args=-Xmx6g", command, f"--repository_cache={scratch}/repocache",
                    "--lockfile_mode=off"]
        else:
            argv = [args.native, "--ignore_all_rc_files", f"--cache-dir={case}", command]
            argv += os.environ.get("NATIVE_FLAGS", "").split()
        argv.append("--curses=no")
        # (Native `cquery` writes no build event files.)
        if command != "cquery":
            argv.append(f"--build_event_json_file={bep}")
        argv += flags + targets
        run = subprocess.run(argv, cwd=ws, env=env, capture_output=True, text=True)
        rows[name] = {
            "argv": [command] + flags + targets,
            "exit_code": run.returncode,
            "stdout": console(run.stdout, ws, scratch),
            "stderr": console(run.stderr, ws, scratch),
            "bep": bep_events(bep, ws, scratch),
            "bep_order": bep_order(bep, ws, scratch),
            "exec_order": exec_order(bep, ws, scratch),
        }
        print(f"{name}: {run.returncode}", file=sys.stderr)
    version = subprocess.run([args.bazel, "--version"], capture_output=True,
                             text=True).stdout.strip() if args.bazel else "native"
    subprocess.run(["chmod", "-R", "u+w", scratch])
    json.dump({"reference": version, "rows": rows}, sys.stdout, indent=1)
    print()


if __name__ == "__main__":
    main()
