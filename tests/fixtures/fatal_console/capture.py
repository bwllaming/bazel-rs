#!/usr/bin/env python3
"""Genuine (or native) capture of B106: the console, exit code and build
events of the loading, analysis and early execution failures that end a
command (docs/PROGRESS.md "Failed builds").

Genuine reports a failure without `--keep_going` through its events: the
errors (`ERROR: LOCATION: MESSAGE`), `ERROR: Analysis of target 'L' failed;
build aborted: …` or the loading phase's `Skipping`, then the closing
summary (`INFO: N processes.`, `ERROR: Build did NOT complete
successfully`) and the command's own tail (`test`: `Couldn't start the
build. Unable to run tests` / `No test targets were found, yet testing was
requested`; `run`: `Build failed. Not running target`). The workspace
(workspace/) has one target or package per failure kind: a BUILD syntax
error, a load of a missing .bzl, a missing dependency in another package
and in the same one, a visibility error, fail() in a rule implementation
and in a macro, an unknown target, patterns that match nothing, a genrule
with a missing source file, a non-executable target for `run`, an
incompatible target, a cycle, a toolchain resolution failure, select()
failures (no match, a condition that is no config_setting, a duplicate
label, a config_setting whose flag is missing), a missing `--platforms`
target and a pattern that does not parse. Each runs
under `build` with and without `--keep_going` and with `--nobuild`, the
relevant ones under `test`, `run` and `cquery`, three with `--color=yes`
(no terminal), five with `--attempt_to_print_relative_paths=true`; four
request two targets, one of which fails (which one the abort message
names, which ones are configured).

Every case runs on a fresh output base (genuine) or cache (native) with
`--curses=no` and, but for `cquery`, a build event JSON file; a row records the exit code,
stdout and stderr without the lines that depend on timing, loading
progress or the host (see `console`), and the build events that tell how
the command ended (see `bep_events`).

  capture.py --bazel <genuine bazel 9.3.1 binary> --scratch <dir>     (genuine)
  capture.py --native <bazel-rs> --scratch <dir>               (native)

The workspace path is <WS>, the scratch directory <S>.
"""
import argparse, json, os, re, shutil, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))

KG = "--keep_going"
NOBUILD = "--nobuild"
COLOR = "--color=yes"
REL = "--attempt_to_print_relative_paths=true"

# (failure kind, target) under build, build --keep_going and build --nobuild.
FAILURES = [
    ("syntax", "//syntax:x"),
    ("missing_bzl", "//missing_bzl:x"),
    ("dep_other_pkg", "//:dep_other_pkg"),
    ("dep_same_pkg", "//:dep_same_pkg"),
    ("visibility", "//:invisible"),
    ("impl_fail", "//:impl_fail"),
    ("macro_fail", "//macro_fail:x"),
    ("unknown_target", "//sub:nothere"),
    ("no_match", "//empty/..."),
    ("no_match_all", "//empty:all"),
    ("missing_src", "//:missing_src"),
    ("incompatible", "//:incompatible"),
    ("cycle", "//:cycle_a"),
    ("toolchain", "//:no_toolchain"),
]

# (row name, command, flags, targets)
CASES = []
for kind, target in FAILURES:
    CASES.append((f"build_{kind}", "build", [], [target]))
    CASES.append((f"build_{kind}_kg", "build", [KG], [target]))
    CASES.append((f"nobuild_{kind}", "build", [NOBUILD], [target]))
CASES += [
    ("test_syntax", "test", [], ["//syntax:x"]),
    ("test_missing_bzl", "test", [], ["//missing_bzl:x"]),
    ("test_macro_fail", "test", [], ["//macro_fail:x"]),
    ("test_unknown_target", "test", [], ["//sub:nothere"]),
    ("test_impl_fail", "test", [], ["//:impl_fail_test"]),
    ("test_impl_fail_kg", "test", [KG], ["//:impl_fail_test", "//:pass_test"]),
    ("test_missing_src", "test", [], ["//:missing_src_test"]),
    ("test_missing_src_kg", "test", [KG], ["//:missing_src_test", "//:pass_test"]),
    ("test_missing_src_two", "test", [], ["//:missing_src_test", "//:pass_test"]),
    # Two requested targets: the failing one is named, whichever comes
    # first (a dependency's rule error; a visibility error between them).
    ("build_two_dep_fail", "build", [], ["//:ok", "//:uses_invisible"]),
    ("build_two_visibility", "build", [], ["//sub:private", "//:invisible"]),
    ("build_two_fail_first", "build", [], ["//:uses_invisible", "//:ok"]),
    ("test_two_impl_fail", "test", [], ["//:pass_test", "//:impl_fail_test"]),
    # Event locations relative to the workspace.
    ("build_rel_dep_other_pkg", "build", [REL], ["//:dep_other_pkg"]),
    ("build_rel_visibility", "build", [REL], ["//:invisible"]),
    ("build_rel_missing_src", "build", [REL], ["//:missing_src"]),
    ("build_rel_unknown_target", "build", [REL], ["//sub:nothere"]),
    ("build_rel_select_bad_keys", "build", [REL], ["//select_errors:bad_keys"]),
    ("test_incompatible", "test", [], ["//:incompatible_test"]),
    ("test_toolchain", "test", [], ["//:no_toolchain"]),
    ("test_nobuild_impl_fail", "test", [NOBUILD], ["//:impl_fail_test"]),
    ("run_not_executable", "run", [], ["//:ok"]),
    ("run_not_executable_kg", "run", [KG], ["//:ok"]),
    ("run_syntax", "run", [], ["//syntax:x"]),
    ("run_unknown_target", "run", [], ["//sub:nothere"]),
    ("run_impl_fail", "run", [], ["//:impl_fail_bin"]),
    ("run_impl_fail_kg", "run", [KG], ["//:impl_fail_bin"]),
    ("run_visibility", "run", [], ["//:invisible_bin"]),
    ("run_missing_src", "run", [], ["//:missing_src_bin"]),
    ("run_incompatible", "run", [], ["//:incompatible_test"]),
    ("cquery_syntax", "cquery", [], ["//syntax:x"]),
    ("cquery_syntax_kg", "cquery", [KG], ["//syntax:x"]),
    ("cquery_unknown_target", "cquery", [], ["//sub:nothere"]),
    ("cquery_dep_other_pkg", "cquery", [], ["//:dep_other_pkg"]),
    ("cquery_visibility", "cquery", [], ["//:invisible"]),
    ("cquery_impl_fail", "cquery", [], ["//:impl_fail"]),
    ("cquery_impl_fail_kg", "cquery", [KG], ["//:impl_fail"]),
    ("cquery_incompatible", "cquery", [], ["//:incompatible"]),
    ("cquery_cycle", "cquery", [], ["//:cycle_a"]),
    ("cquery_toolchain", "cquery", [], ["//:no_toolchain"]),
    ("build_select_no_match", "build", [], ["//select_errors:no_match"]),
    ("build_select_bad_condition", "build", [], ["//select_errors:bad_condition"]),
    ("build_select_duplicate", "build", [], ["//duplicate:duplicate"]),
    ("build_select_bad_keys", "build", [], ["//select_errors:bad_keys"]),
    ("build_bad_platform", "build", ["--platforms=//sub:nothere"], ["//:ok"]),
    ("build_bad_pattern", "build", [], ["//sub:bad:name"]),
    ("test_bad_pattern", "test", [], ["//sub:bad:name"]),
    ("color_impl_fail", "build", [COLOR], ["//:impl_fail"]),
    ("color_syntax", "build", [COLOR], ["//syntax:x"]),
    ("color_missing_src", "build", [COLOR], ["//:missing_src"]),
]

# Lines that depend on timing, loading or the host.
DROP = re.compile(r"^(INFO: Analyzed |INFO: Found |INFO: Elapsed time|INFO: Invocation ID|"
                  r"Loading:|Analyzing:|Computing main repo mapping|INFO: From |"
                  r"\[\d+ / \d+\]|DEBUG: |INFO: Reading |INFO: Current date|"
                  r"Extracting Bazel installation|Starting local Bazel server|"
                  r"OpenJDK 64-Bit Server VM warning)")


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
        }
        print(f"{name}: {run.returncode}", file=sys.stderr)
    version = subprocess.run([args.bazel, "--version"], capture_output=True,
                             text=True).stdout.strip() if args.bazel else "native"
    subprocess.run(["chmod", "-R", "u+w", scratch])
    json.dump({"reference": version, "rows": rows}, sys.stdout, indent=1)
    print()


if __name__ == "__main__":
    main()
