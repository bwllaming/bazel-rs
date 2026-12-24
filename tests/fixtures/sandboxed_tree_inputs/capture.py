#!/usr/bin/env python3
"""Genuine (or native) capture of B105: how a spawn sees tree-artifact
inputs, sandboxed and not.

Genuine's SpawnInputExpander expands a tree input into its files
(TreeArtifactValue holds no directories), and its sandboxes
(SymlinkedSandboxedSpawn) create each file's parent directories with
mkdir(0777) under the umask and link each file to its execution-root path.
So a sandboxed spawn sees real 0755 directories, no empty subdirectory, and
symlinks to the 0555 files. A tree with no files is kept as the tree
artifact itself, and its sandbox entry is a symlink to the published,
read-only (0555) tree directory. An unsandboxed spawn sees the published
tree in the execution root: 0555 directories, empty ones included.

The workspace (workspace/) has three trees: `full` (files, an empty
top-level directory, an empty directory beside files, a directory holding
only empty directories), `empty_tree` (nothing) and `dirs_only` (only empty
directories). Three genrules run workspace/probe.sh on all three trees:
`probe_sb` and `probe_sb2` (sandboxed; with `--jobs=1` the second may reuse
the first's execution root) and `probe_nosb` (`no-sandbox`). Cases: the
default strategy (processwrapper-sandbox on hosts without user namespaces),
an explicit `--spawn_strategy=processwrapper-sandbox`, and
`--spawn_strategy=local`; and a test (`probe_test`, the trees as runfiles,
its log printing the probe's lines) under the default strategy and under
`--spawn_strategy=local`: a runfile links the tree's execution-root path,
which for a tree without files is the published read-only tree in both.
Each case runs on a fresh output base (genuine) or cache (native).

  capture.py --bazel <genuine bazel 9.3.1> --scratch <dir>     (genuine)
  capture.py --native <bazel-rs> --scratch <dir>               (native)
"""
import argparse, json, os, re, shutil, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))

# (case, flags, probes)
CASES = [
    ("default", [], ["probe_sb", "probe_sb2", "probe_nosb"]),
    ("processwrapper", ["--spawn_strategy=processwrapper-sandbox"], ["probe_sb", "probe_sb2"]),
    ("local", ["--spawn_strategy=local"], ["probe_sb", "probe_nosb"]),
]
# `test` cases: the probe_test's log (its tree runfiles), sandboxed and not.
TEST_CASES = [
    ("test_default", []),
    ("test_local", ["--spawn_strategy=local"]),
]
PROBE_LINE = re.compile(r"^(umask: |full |empty_tree |dirs_only )")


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
    for case, flags, probes in CASES:
        base = os.path.join(scratch, "cases", case)
        if args.bazel:
            prefix = [args.bazel, "--nosystem_rc", "--nohome_rc", "--noworkspace_rc",
                      f"--output_user_root={scratch}/our", f"--output_base={base}", "--batch",
                      "--host_jvm_args=-Xmx6g"]
            extra = [f"--repository_cache={scratch}/repocache", "--lockfile_mode=off"]
        else:
            prefix = [args.native, "--ignore_all_rc_files", f"--cache-dir={base}"]
            extra = os.environ.get("NATIVE_FLAGS", "").split()
        argv = prefix + ["build"] + extra + ["--jobs=1"] + flags + [f"//:{p}" for p in probes]
        run = subprocess.run(argv, cwd=ws, env=env, capture_output=True, text=True)
        if run.returncode != 0:
            sys.exit(f"{case}: exit {run.returncode}\n{run.stdout}{run.stderr}")
        rows[f"{case}/processes"] = [line for line in run.stderr.splitlines()
                                     if re.match(r"INFO: \d+ process", line)]
        bin_dir = os.path.join(ws, "bazel-bin")
        for probe in probes:
            with open(os.path.join(bin_dir, probe + ".txt")) as f:
                rows[f"{case}/{probe}"] = f.read().splitlines()
    for case, flags in TEST_CASES:
        base = os.path.join(scratch, "cases", case)
        if args.bazel:
            prefix = [args.bazel, "--nosystem_rc", "--nohome_rc", "--noworkspace_rc",
                      f"--output_user_root={scratch}/our", f"--output_base={base}", "--batch",
                      "--host_jvm_args=-Xmx6g"]
            extra = [f"--repository_cache={scratch}/repocache", "--lockfile_mode=off"]
        else:
            prefix = [args.native, "--ignore_all_rc_files", f"--cache-dir={base}"]
            extra = os.environ.get("NATIVE_FLAGS", "").split()
        argv = prefix + ["test"] + extra + ["--test_output=all"] + flags + ["//:probe_test"]
        run = subprocess.run(argv, cwd=ws, env=env, capture_output=True, text=True)
        if run.returncode != 0:
            sys.exit(f"{case}: exit {run.returncode}\n{run.stdout}{run.stderr}")
        rows[f"{case}/probe_test"] = [line for line in run.stdout.splitlines()
                                      if PROBE_LINE.match(line)]
    version = subprocess.run([args.bazel, "--version"], capture_output=True,
                             text=True).stdout.strip() if args.bazel else "native"
    subprocess.run(["chmod", "-R", "u+w", scratch])
    json.dump({"reference": version, "rows": rows}, sys.stdout, indent=1)
    print()


if __name__ == "__main__":
    main()
