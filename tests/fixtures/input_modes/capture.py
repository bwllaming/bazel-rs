#!/usr/bin/env python3
"""Genuine (or native) capture of what an action presents for each kind of
input (B34): sources with the modes 0644, 0664, 0755 and 0444 and a source
that is a relative symlink, files of a repository (modes 0644, 0755, 0664,
a relative symlink), a generated file, a tree artifact's file, an
actions.symlink alias of a source and an unresolved symlink; as an action's
inputs, an action tool's runfiles and a test's runfiles, under each
strategy (standalone/local, sandboxed). Every source and repository file
has the modification time 1000000000. The action also copies its inputs
with cp and cp -p and archives the sources and repository files with tar
and zip (following links); the probe lines (workspace/probe.py) report the
link kinds and texts, the modes and mtimes `stat` shows, the copies' modes
and the archives' members and hashes.

  capture.py --bazel <genuine bazel 9.3.1> --scratch <dir>     (genuine)
  capture.py --native <bazel-rs> --scratch <dir>               (native)
"""
import argparse, json, os, re, shutil, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
FIXED = 1000000000
MODES = {"s644.txt": 0o644, "s664.txt": 0o664, "s755.sh": 0o755, "s444.txt": 0o444}
KEYS = ("input_", "tool_runfile_", "test_runfile_", "tar_", "zip_")


def prepare(ws):
    shutil.copytree(os.path.join(HERE, "workspace"), ws, symlinks=True)
    for name, mode in MODES.items():
        os.chmod(os.path.join(ws, name), mode)
    for name in os.listdir(ws):
        os.utime(os.path.join(ws, name), (FIXED, FIXED), follow_symlinks=False)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bazel")
    parser.add_argument("--native")
    parser.add_argument("--scratch", required=True)
    parser.add_argument("--strategies", default="standalone,sandboxed")
    args = parser.parse_args()
    scratch = os.path.abspath(args.scratch)
    if os.path.exists(scratch):
        subprocess.run(["chmod", "-R", "u+w", scratch], check=True)
        shutil.rmtree(scratch)
    os.makedirs(scratch)
    ws = os.path.join(scratch, "ws")
    prepare(ws)
    home = os.path.join(scratch, "home")
    os.makedirs(home)
    rows = []
    for strategy in args.strategies.split(","):
        env = {"PATH": "/usr/bin:/bin", "HOME": home}
        case = os.path.join(scratch, strategy)
        if args.bazel:
            prefix = [args.bazel, "--nosystem_rc", "--nohome_rc", "--noworkspace_rc",
                      f"--output_user_root={case}", "--batch"]
            argv = prefix + ["test", f"--repository_cache={scratch}/repocache"]
        else:
            prefix = [args.native, "--ignore_all_rc_files", f"--cache-dir={case}"]
            argv = prefix + ["test"]
        argv += [f"--spawn_strategy={strategy}", "--test_output=all", "//:all"]
        run = subprocess.run(argv, cwd=ws, env=env, capture_output=True, text=True)
        if run.returncode != 0:
            sys.exit(f"{strategy}: exit {run.returncode}\n{run.stdout}{run.stderr}")
        bin_dir = subprocess.run(prefix + ["info", "bazel-bin"], cwd=ws, env=env,
                                 capture_output=True, text=True, check=True).stdout.strip()
        outputs = "".join(open(os.path.join(bin_dir, name)).read()
                          for name in ("input_probe.txt", "tool_probe.txt"))
        lines = [line for line in (run.stdout + run.stderr + outputs).splitlines()
                 if line.startswith(KEYS)]
        rows.append({"strategy": strategy, "lines": sorted(set(lines))})
    version = subprocess.run([args.bazel, "--version"], capture_output=True,
                             text=True).stdout.strip() if args.bazel else "native"
    json.dump({"reference": version, "rows": rows}, sys.stdout, indent=1)
    print()


if __name__ == "__main__":
    main()
