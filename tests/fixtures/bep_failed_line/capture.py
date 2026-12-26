#!/usr/bin/env python3
"""Genuine (or native) capture of the bare `FAILED: ` line (docs/BEP.md).

Genuine's UI keeps its progress bar up after BuildCompleteEvent while a
build event transport is still open (UiStateTracker.hasActivities: the
open transports count as activities; UiEventHandler.buildComplete then
refreshes once, ignoring the rate limit). The bar of a completed build is
SkymeldUiStateTracker.writeProgressBar's BUILD_COMPLETED case:
writeBaseProgress(ok ? "INFO" : "FAILED", additionalMessage) with the
message emptied by UiStateTracker.buildComplete, so after a failed build
(`ok` false: BuildResult not successful) the console gets `FAILED: ` and a
newline right after `ERROR: Build did NOT complete successfully`, before
the transports close (`INFO: Build Event Protocol files produced
successfully.`). A successful build's bar would be `INFO: `; whether it is
printed is what the `*_ok` rows record.

Every case runs on a fresh output base (genuine) or cache (native); a row
records the exit code and stdout/stderr without the lines that depend on
timing, loading progress or the host (see `console`).

  capture.py --bazel <genuine bazel 9.3.1> --scratch <dir>     (genuine)
  capture.py --native <bazel-rs> --scratch <dir>               (native)

The workspace path is <WS>, the scratch directory <S>.
"""
import argparse, json, os, re, shutil, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))

JSON = "--build_event_json_file=<S>/bep.json"
BINARY = "--build_event_binary_file=<S>/bep.bin"
TEXT = "--build_event_text_file=<S>/bep.txt"
# (row name, command, flags, targets)
CASES = [
    ("build_ok_json", "build", [JSON], ["//:ok"]),
    ("build_ok_none", "build", [], ["//:ok"]),
    ("build_fail_none", "build", [], ["//:bad"]),
    ("build_fail_json", "build", [JSON], ["//:bad"]),
    ("build_fail_binary", "build", [BINARY], ["//:bad"]),
    ("build_fail_text", "build", [TEXT], ["//:bad"]),
    ("build_fail_json_binary", "build", [JSON, BINARY], ["//:bad"]),
    ("build_fail_json_keep_going", "build", [JSON, "--keep_going"], ["//:bad", "//:ok"]),
    ("build_fail_json_noshow_progress", "build", [JSON, "--noshow_progress"], ["//:bad"]),
    ("build_fail_json_curses_no", "build", [JSON, "--curses=no"], ["//:bad"]),
    ("build_fail_json_color", "build", [JSON, "--color=yes"], ["//:bad"]),
    ("build_ok_json_color", "build", [JSON, "--color=yes"], ["//:ok"]),
    ("build_fail_json_explain", "build", [JSON, "--explain=<S>/explain.txt"], ["//:bad"]),
    ("analysis_fail_json", "build", [JSON], ["//:broken"]),
    ("analysis_fail_none", "build", [], ["//:broken"]),
    ("analysis_fail_json_keep_going", "build", [JSON, "--keep_going"], ["//:broken", "//:ok"]),
    ("loading_fail_json", "build", [JSON], ["//nothere:x"]),
    ("nobuild_ok_json", "build", [JSON, "--nobuild"], ["//:ok"]),
    ("nobuild_ok_none", "build", ["--nobuild"], ["//:ok"]),
    ("nobuild_analysis_fail_json", "build", [JSON, "--nobuild"], ["//:broken"]),
    ("nobuild_loading_fail_json", "build", [JSON, "--nobuild"], ["//nothere:x"]),
    ("test_pass_json", "test", [JSON], ["//:pass_test"]),
    ("test_fail_json", "test", [JSON], ["//:fail_test"]),
    ("test_fail_none", "test", [], ["//:fail_test"]),
    ("test_build_fail_json", "test", [JSON], ["//:bad_data_test"]),
    ("test_analysis_fail_json", "test", [JSON], ["//:broken"]),
    ("run_ok_json", "run", [JSON], ["//:bin"]),
    ("run_build_fail_json", "run", [JSON], ["//:failing_bin"]),
    ("run_data_fail_json", "run", [JSON], ["//:bad_bin"]),
    ("run_not_executable_json", "run", [JSON], ["//:ok"]),
    ("run_analysis_fail_json", "run", [JSON], ["//:broken"]),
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
        # Genuine's install base / output base in a few messages.
        if DROP.match(re.sub(r"\x1b\[[0-9;]*m", "", line)):
            continue
        line = re.sub(r" in \d+\.\d+s", " in <T>s", line)
        # `run`'s command line names the executable in the output tree.
        line = re.sub(r"^(INFO|bazel-rs): Running command line: .*", "<RUNNING>", line)
        line = re.sub(r"Elapsed time: \d+\.\d+s", "Elapsed time: <T>s", line)
        lines.append(line)
    return lines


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
    env = {"PATH": "/usr/bin:/bin", "HOME": home, "BAZEL_RS_MAX_MEMORY_MB": "4096"}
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
        argv += [flag.replace("<S>", scratch) for flag in flags] + targets
        run = subprocess.run(argv, cwd=ws, env=env, capture_output=True, text=True)
        rows[name] = {
            "argv": [command] + flags + targets,
            "exit_code": run.returncode,
            "stdout": console(run.stdout, ws, scratch),
            "stderr": console(run.stderr, ws, scratch),
        }
        for bep in ("bep.json", "bep.bin", "bep.txt"):
            path = os.path.join(scratch, bep)
            if os.path.exists(path):
                os.remove(path)
    version = subprocess.run([args.bazel, "--version"], capture_output=True,
                             text=True).stdout.strip() if args.bazel else "native"
    subprocess.run(["chmod", "-R", "u+w", scratch])
    json.dump({"reference": version, "rows": rows}, sys.stdout, indent=1)
    print()


if __name__ == "__main__":
    main()
