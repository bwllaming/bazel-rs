#!/usr/bin/env python3
"""Genuine (or native) capture of B104: which spawns an explicitly
requested sandbox strategy refuses.

Genuine's sandbox runners execute only spawns that may be sandboxed
(AbstractSandboxSpawnRunner.canExec = Spawns.mayBeSandboxed: no
`no-sandbox`, `nosandbox` or `local` execution requirement; a genrule's
`local = True` and a `local` tag become the `local` requirement). With
`--spawn_strategy=processwrapper-sandbox` (or `--strategy=<M>=` /
`--genrule_strategy=` naming it) and nothing after it, such a spawn fails
with SpawnStrategyResolver's "cannot be executed with any of the available
strategies" error; a later strategy of the list (`,local`) runs it.

The workspace (workspace/) has genrules with each requirement, a plain one,
a Starlark action (mnemonic `Custom`) with and without
`execution_requirements = {"no-sandbox": "1"}`, and tests with the `local`,
`no-sandbox` and `nosandbox` tags and without (a test's `nosandbox` tag is no
legal execution-info key: genuine runs it sandboxed). Every case runs on a fresh output base (genuine) or cache
(native); the row records the exit code and the console lines that do not
depend on timing or package loading (ERROR/FAILED lines, the build result,
the process summary, the test summary), from stdout and stderr apart; for
the rows of BEP, the failure-bearing build events too.

  capture.py --bazel <genuine bazel 9.3.1> --scratch <dir>     (genuine)
  capture.py --native <bazel-rs> --scratch <dir>               (native)

The workspace path is <WS>; test times are <T>.
"""
import argparse, json, os, re, shutil, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))

PWS = "--spawn_strategy=processwrapper-sandbox"
# (row name, command, flags, targets)
CASES = [
    ("pws_nosb", "build", [PWS], ["//:nosb"]),
    ("pws_nosandbox", "build", [PWS], ["//:nosandbox"]),
    ("pws_local_attr", "build", [PWS], ["//:local_attr"]),
    ("pws_local_tag", "build", [PWS], ["//:local_tag"]),
    ("pws_plain", "build", [PWS], ["//:plain"]),
    ("pws_custom_nosb", "build", [PWS], ["//:custom_nosb"]),
    ("pws_custom_plain", "build", [PWS], ["//:custom_plain"]),
    ("pws_keep_going", "build", [PWS, "--keep_going"],
     ["//:plain", "//:nosb", "//:local_attr"]),
    ("pws_then_local_nosb", "build", ["--spawn_strategy=processwrapper-sandbox,local"],
     ["//:nosb"]),
    ("strategy_genrule_nosb", "build", ["--strategy=Genrule=processwrapper-sandbox"],
     ["//:nosb"]),
    ("genrule_strategy_nosb", "build", ["--genrule_strategy=processwrapper-sandbox"],
     ["//:nosb"]),
    ("strategy_custom_nosb", "build", ["--strategy=Custom=processwrapper-sandbox"],
     ["//:custom_nosb"]),
    ("sandboxed_nosb", "build", ["--spawn_strategy=sandboxed"], ["//:nosb"]),
    ("sandboxed_then_pws_nosb", "build",
     ["--spawn_strategy=sandboxed,processwrapper-sandbox"], ["//:nosb"]),
    ("pws_local_test", "test", [PWS], ["//:local_test"]),
    ("pws_plain_test", "test", [PWS], ["//:plain_test"]),
    ("default_nosb_test", "test", [], ["//:nosb_test"]),
    ("pws_nosb_test", "test", [PWS], ["//:nosb_test"]),
    ("default_nosandbox_test", "test", [], ["//:nosandbox_test"]),
    ("pws_nosandbox_test", "test", [PWS], ["//:nosandbox_test"]),
]

# Rows whose build event protocol is recorded too (`bep`: the
# ActionExecuted, TargetComplete and BuildFinished events' exit codes and
# failure details).
BEP = {"pws_nosb"}

KEEP = re.compile(r"^(ERROR: |FAILED: |INFO: Build |INFO: \d+ process|INFO: Found |Target //|"
                  r"  bazel-bin/|//:|Executed |There were tests|Couldn't start|"
                  r"Use --verbose_failures)")


def console(text, ws):
    lines = []
    for line in text.splitlines():
        line = line.replace(ws, "<WS>")
        if not KEEP.match(line):
            continue
        line = re.sub(r" in \d+\.\d+s$", " in <T>s", line)
        lines.append(line)
    return lines


def bep_events(path):
    """The failure-bearing events of a build event JSON file."""
    events = []
    with open(path) as f:
        for line in f:
            event = json.loads(line)
            if "action" in event:
                action = event["action"]
                events.append({"event": "action", "label": action.get("label"),
                               "type": action.get("type"), "exitCode": action.get("exitCode"),
                               "failureDetail": action.get("failureDetail")})
            elif "completed" in event:
                events.append({"event": "completed",
                               "label": event["id"]["targetCompleted"]["label"],
                               "success": event["completed"].get("success", False),
                               "failureDetail": event["completed"].get("failureDetail")})
            elif "finished" in event:
                events.append({"event": "finished",
                               "exitCode": event["finished"].get("exitCode"),
                               "failureDetail": event["finished"].get("failureDetail")})
    return events


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bazel")
    parser.add_argument("--native")
    parser.add_argument("--scratch", required=True)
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
    env = {"PATH": "/usr/bin:/bin", "HOME": home}
    for name in ("HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"):
        if name in os.environ:
            env[name] = os.environ[name]
    rows = {}
    for name, command, flags, targets in CASES:
        case = os.path.join(scratch, "cases", name)
        if args.bazel:
            argv = [args.bazel, "--nosystem_rc", "--nohome_rc", "--noworkspace_rc",
                    f"--output_user_root={scratch}/our", f"--output_base={case}", "--batch",
                    "--host_jvm_args=-Xmx6g", command, f"--repository_cache={scratch}/repocache",
                    "--lockfile_mode=off"]
        else:
            argv = [args.native, "--ignore_all_rc_files", f"--cache-dir={case}", command]
            argv += os.environ.get("NATIVE_FLAGS", "").split()
        bep = os.path.join(scratch, "bep", name + ".json")
        if name in BEP:
            os.makedirs(os.path.dirname(bep), exist_ok=True)
            argv.append(f"--build_event_json_file={bep}")
        argv += flags + targets
        run = subprocess.run(argv, cwd=ws, env=env, capture_output=True, text=True)
        rows[name] = {
            "argv": [command] + flags + targets,
            "exit_code": run.returncode,
            "stdout": console(run.stdout, ws),
            "stderr": console(run.stderr, ws),
        }
        if name in BEP:
            rows[name]["bep"] = bep_events(bep)
    version = subprocess.run([args.bazel, "--version"], capture_output=True,
                             text=True).stdout.strip() if args.bazel else "native"
    subprocess.run(["chmod", "-R", "u+w", scratch])
    json.dump({"reference": version, "rows": rows}, sys.stdout, indent=1)
    print()


if __name__ == "__main__":
    main()
