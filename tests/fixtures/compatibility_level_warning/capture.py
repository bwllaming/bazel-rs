#!/usr/bin/env python3
"""Genuine (or native) capture of B114: the root module's
`compatibility_level` no-op warnings.

Genuine 9.3.1 warns `LOCATION: The attribute 'compatibility_level' in
module() is a no-op and will be removed in a future Bazel release. Please
remove it from your MODULE.bazel file.` when the root module sets
`compatibility_level` to anything but its default -1, and the same for
`max_compatibility_level` in each bazel_dep() of the root module (also in an
include()d segment), at the call's left parenthesis
(ModuleFileGlobals.java:160-167, 291-298); never for another module. The
warnings are reported once the root module file ran
(ModuleFileFunction.execModuleFile, :686-688): after its print()s, before
resolution's `--check_direct_dependencies` warnings, and not at all when the
file fails.

The workspace (workspace/) sets compatibility_level in module(),
max_compatibility_level in a root bazel_dep() (2), in an include()d one (0)
and an explicit -1 in a third; its dependency dep_a sets both (no warning)
and requires regdep 2.0 against the root's 1.0 (a `--check_direct_dependencies`
warning). Cases, each on a fresh output base (genuine) or cache (native),
`query //:all` with the offline built-in registry and registry/ (copied to
the scratch directory): the default, `--check_direct_dependencies=off` and
`=error`, the same query again on the first one's output base (a `--batch`
command evaluates the root module every time), and a root module that
fails after module(). Rows: the exit code, stdout, and stderr's DEBUG,
WARNING and ERROR lines. B118/B119 add a workspace whose BUILD file names
no other module's label (`ws_mainonly`): genuine resolves the module graph
for the main repository mapping all the same, with its direct dependency
warnings (or, under `=error`, its failure: also of `build` and `cquery`).

  capture.py --bazel <genuine bazel 9.3.1> --scratch <dir>     (genuine)
  capture.py --native <bazel-rs> --scratch <dir>               (native)

The workspace path is <WS>, the scratch directory <S>.
"""
import argparse, json, os, re, shutil, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(os.path.dirname(os.path.dirname(HERE)))

# (case, output base, workspace, flags)
CASES = [
    ("query", "query", "ws", []),
    ("query_off", "query_off", "ws", ["--check_direct_dependencies=off"]),
    ("query_error", "query_error", "ws", ["--check_direct_dependencies=error"]),
    ("query_again", "query", "ws", []),
    ("broken", "broken", "ws_broken", []),
    # B119: a query whose BUILD files name no other module's label.
    ("query_mainonly", "query_mainonly", "ws_mainonly", []),
    ("query_mainonly_error", "query_mainonly_error", "ws_mainonly",
     ["--check_direct_dependencies=error"]),
    # B118: the failed check fails every command that computes the main
    # repository mapping alike.
    ("build_mainonly_error", "build_mainonly_error", "ws_mainonly",
     ["--check_direct_dependencies=error"]),
    ("cquery_mainonly_error", "cquery_mainonly_error", "ws_mainonly",
     ["--check_direct_dependencies=error"]),
]
# The command of a case: `query`, but for the cases named after another.
def command(case):
    return case.split("_")[0] if case.split("_")[0] in ("build", "cquery") else "query"

MAINONLY = 'filegroup(\n    name = "all_files",\n    srcs = ["BUILD.bazel"],\n)\n'
BROKEN = 'module(\n    name = "broken",\n    compatibility_level = 1,\n)\n\nfail("broken module file")\n'
KEPT = re.compile(r"^(DEBUG|WARNING|ERROR): ")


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
    shutil.copytree(os.path.join(HERE, "workspace"), os.path.join(scratch, "ws"))
    shutil.copytree(os.path.join(HERE, "workspace"), os.path.join(scratch, "ws_broken"))
    with open(os.path.join(scratch, "ws_broken", "MODULE.bazel"), "w") as f:
        f.write(BROKEN)
    shutil.copytree(os.path.join(HERE, "workspace"), os.path.join(scratch, "ws_mainonly"))
    with open(os.path.join(scratch, "ws_mainonly", "BUILD.bazel"), "w") as f:
        f.write(MAINONLY)
    shutil.copytree(os.path.join(HERE, "registry"), os.path.join(scratch, "registry"))
    home = os.path.join(scratch, "home")
    os.makedirs(home)
    env = {"PATH": "/usr/bin:/bin", "HOME": home}
    registries = [f"--registry=file://{REPO}/tests/fixtures/builtin_modules/registry",
                  f"--registry=file://{scratch}/registry"]
    rows = {}
    for case, base, workspace, flags in CASES:
        ws = os.path.join(scratch, workspace)
        output_base = os.path.join(scratch, "cases", base)
        if args.bazel:
            argv = [args.bazel, "--nosystem_rc", "--nohome_rc", "--noworkspace_rc",
                    f"--output_user_root={scratch}/our", f"--output_base={output_base}",
                    "--batch", "--host_jvm_args=-Xmx2g", command(case),
                    f"--repository_cache={scratch}/repocache", "--lockfile_mode=off"]
        else:
            argv = [args.native, "--ignore_all_rc_files", f"--cache-dir={output_base}", command(case),
                    "--experimental-builtin-modules", "--lockfile_mode=off"]
        argv += registries + flags + ["//:all"]
        run = subprocess.run(argv, cwd=ws, env=env, capture_output=True, text=True)

        def normalize(text):
            return text.replace(ws, "<WS>").replace(scratch, "<S>").replace(REPO, "<REPO>")
        rows[case] = {
            "argv": [command(case)] + flags + ["//:all"],
            "exit_code": run.returncode,
            "stdout": normalize(run.stdout).splitlines(),
            "stderr": [line for line in normalize(run.stderr).splitlines() if KEPT.match(line)],
        }
        print(f"{case}: {run.returncode}", file=sys.stderr)
    version = subprocess.run([args.bazel, "--version"], capture_output=True,
                             text=True).stdout.strip() if args.bazel else "native"
    subprocess.run(["chmod", "-R", "u+w", scratch])
    json.dump({"reference": version, "rows": rows}, sys.stdout, indent=1)
    print()


if __name__ == "__main__":
    main()
