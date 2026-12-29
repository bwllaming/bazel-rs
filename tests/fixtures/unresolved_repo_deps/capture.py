#!/usr/bin/env python3
"""Genuine (or native) capture of B113: how a command ends when a
dependency's repository cannot be resolved.

A dependency's package lookup that fails with a NoSuchPackageException (an
apparent repository name nothing maps — `@emojis` —, a module of the graph
the main module does not depend on — `@hidden_mod` —, a canonical name no
repository has, the same from another module's package, a package that
does not exist) is an analysis root cause (MissingEdgeError:
AnalysisFailedCause), so a `--keep_going` command ends with `ERROR: command
succeeded, but not all targets were analyzed`; a missing target of a
package that loads (NoSuchTargetException) and a target of a package with
errors are loading root causes (LoadingFailedCause: `there were loading
phase errors`, which wins when both occur; BuildView
.createAnalysisFailureDetail). Each dependency is requested by a genrule
under `build`, with and without `--keep_going` (beside a good target), and
the repository ones by a test's `data` under `test`.

Every case runs on a fresh output base (genuine) or cache (native) with
`--curses=no` and a build event JSON file; a row records the exit code,
stdout and stderr without the lines that depend on timing, loading or the
host (see `console`), and the build events that tell how the command ended
(see `bep_events`), the order of the stream's end (see `bep_order`;
B117) and each failed target's root causes (see `bep_children`). B120 adds, without `--keep_going`, a good target beside each
failing one (`build_two_*`, `test_two_*`), and B116 a target the package
with errors never declared (`broken_pkg_missing`). B121 adds a rule with
several missing dependencies and rules sharing them (`*multi*`), B122 three
packages depending on a package that does not parse and on the package with
errors (`*_three*`), B123 rule implementation errors (`*impl_error*`).

  capture.py --bazel <genuine bazel 9.3.1 binary> --scratch <dir>     (genuine)
  capture.py --native <bazel-rs> --scratch <dir>               (native)

The workspace path is <WS>, the scratch directory <S>.
"""
import argparse, json, os, re, shutil, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))

KG = "--keep_going"

DEPENDENCIES = [
    "unknown_repo",
    "invisible_repo",
    "unknown_canonical",
    "dep_unknown_in_dep",
    "dep_hidden_in_dep",
    "missing_pkg",
    "missing_target",
    "broken_pkg",
    "broken_pkg_missing",
]

# (row name, command, flags, targets)
CASES = []
for name in DEPENDENCIES:
    CASES.append((f"build_{name}", "build", [], [f"//:{name}"]))
    CASES.append((f"build_{name}_kg", "build", [KG], [f"//:{name}", "//:ok"]))
CASES += [
    ("build_repo_and_target_kg", "build", [KG],
     ["//:unknown_repo", "//:missing_target", "//:ok"]),
    ("build_repo_and_pkg_kg", "build", [KG], ["//:unknown_repo", "//:missing_pkg", "//:ok"]),
    ("test_unknown_repo", "test", [], ["//:t_unknown_repo"]),
    ("test_unknown_repo_kg", "test", [KG], ["//:t_unknown_repo", "//:t_pass"]),
    ("test_invisible_repo", "test", [], ["//:t_invisible_repo"]),
    ("test_invisible_repo_kg", "test", [KG], ["//:t_invisible_repo", "//:t_pass"]),
    ("test_missing_target_kg", "test", [KG], ["//:t_missing_target", "//:t_pass"]),
    ("test_repo_and_target_kg", "test", [KG],
     ["//:t_unknown_repo", "//:t_missing_target", "//:t_pass"]),
]
# B120: without --keep_going, a good target beside the one whose dependency
# does not resolve: genuine reports no `Target L failed to build` for it.
for name in DEPENDENCIES:
    if name != "dep_hidden_in_dep":
        CASES.append((f"build_two_{name}", "build", [], ["//:ok", f"//:{name}"]))
# B121: every missing edge of a rule, each loading event once.
CASES += [
    ("build_multi_missing", "build", [], ["//:multi_missing"]),
    ("build_multi_missing_kg", "build", [KG], ["//:multi_missing", "//:ok"]),
    ("build_multi_shared_kg", "build", [KG],
     ["//:uses_multi_a", "//:uses_multi_b", "//:missing_target", "//:nope_again", "//:ok"]),
    ("test_multi_shared_kg", "test", [KG],
     ["//:t_missing_target", "//:uses_multi_a", "//:nope_again", "//:t_pass"]),
]
# B122: three packages depending on one that does not parse (and on one
# whose BUILD file fails): its errors once.
CASES += [
    ("build_syntax_three", "build", [], ["//refs/a:g", "//refs/b:g", "//refs/c:g"]),
    ("build_syntax_three_kg", "build", [KG], ["//refs/a:g", "//refs/b:g", "//refs/c:g", "//:ok"]),
    ("build_broken_three_kg", "build", [KG], ["//refs/a:h", "//refs/b:h", "//refs/c:h", "//:ok"]),
    # The target pattern phase reports the package's errors first: once.
    ("build_syntax_pattern_kg", "build", [KG], ["//syntax/...", "//refs/a:g", "//refs/b:g"]),
]
# B123: a rule implementation error's root cause (the target itself).
CASES += [
    ("build_impl_error", "build", [], ["//:impl_error"]),
    ("build_impl_error_kg", "build", [KG],
     ["//:impl_error", "//:uses_impl_error", "//:impl_error2", "//:ok"]),
    ("test_impl_error_kg", "test", [KG], ["//:t_impl_error", "//:t_pass"]),
]
CASES += [
    ("build_two_unknown_repo_first", "build", [], ["//:unknown_repo", "//:ok"]),
    ("test_two_unknown_repo", "test", [], ["//:t_pass", "//:t_unknown_repo"]),
    ("test_two_missing_target", "test", [], ["//:t_pass", "//:t_missing_target"]),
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
    """How the stream ends: the ids from BuildFinished on, in order (B117)."""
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


def child_text(child):
    """A child id as `id_text`, a ConfiguredLabel's with whether it names a
    configuration."""
    text = id_text(child)
    body = child.get("configuredLabel")
    if body is not None:
        configured = bool(body.get("configuration", {}).get("id"))
        text += " (configuration)" if configured else " (no configuration)"
    return text


def bep_children(path, ws, scratch):
    """Each aborted TargetConfigured's children, sorted: the target's own
    root causes (B117, AnalysisFailureEvent)."""
    if not os.path.exists(path):
        return None
    children = {}
    with open(path) as f:
        for line in f:
            event = json.loads(line)
            ident = id_text(event["id"])
            if ident.startswith("targetConfigured ") and "aborted" in event:
                children[ident] = sorted(child_text(child)
                                         for child in event.get("children", []))
    return children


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
            "children": bep_children(bep, ws, scratch),
        }
        print(f"{name}: {run.returncode}", file=sys.stderr)
    version = subprocess.run([args.bazel, "--version"], capture_output=True,
                             text=True).stdout.strip() if args.bazel else "native"
    subprocess.run(["chmod", "-R", "u+w", scratch])
    json.dump({"reference": version, "rows": rows}, sys.stdout, indent=1)
    print()


if __name__ == "__main__":
    main()
