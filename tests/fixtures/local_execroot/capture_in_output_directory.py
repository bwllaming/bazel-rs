#!/usr/bin/env python3
"""Genuine capture of a command run inside the execution root (B103 review
S5): a scratch workspace built once, then `build //:g`, `info` and `query
//:g` with the working directory `bazel-ws`, the convenience link to
`<output_base>/execroot/_main`, whose symlink forest links MODULE.bazel.
Genuine refuses them (BlazeOptionHandler.checkCwdInWorkspace,
IN_OUTPUT_DIRECTORY, exit 2). Writes in_output_directory.json's content.

  capture_in_output_directory.py --bazel <genuine bazel 9.3.1> --scratch <dir>
"""
import argparse, json, os, shutil, subprocess, sys


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bazel", required=True)
    parser.add_argument("--scratch", required=True)
    args = parser.parse_args()
    scratch = os.path.abspath(args.scratch)
    if os.path.exists(scratch):
        subprocess.run(["chmod", "-R", "u+w", scratch], check=True)
        shutil.rmtree(scratch)
    ws = os.path.join(scratch, "ws")
    home = os.path.join(scratch, "home")
    os.makedirs(ws)
    os.makedirs(home)
    with open(os.path.join(ws, "MODULE.bazel"), "w") as f:
        f.write('module(name = "s5")\n')
    with open(os.path.join(ws, "BUILD.bazel"), "w") as f:
        f.write('genrule(name = "g", outs = ["g.txt"], cmd = "echo g > $@", local = True)\n')
    env = {"PATH": "/usr/bin:/bin", "HOME": home}
    for name in ("HTTPS_PROXY", "https_proxy"):
        if name in os.environ:
            env[name] = os.environ[name]
    prefix = [args.bazel, "--nosystem_rc", "--nohome_rc", "--noworkspace_rc",
              f"--output_user_root={scratch}/our", "--batch", "--host_jvm_args=-Xmx6g"]
    subprocess.run(prefix + ["build", f"--repository_cache={scratch}/repocache", "//:g"],
                   cwd=ws, env=env, check=True, capture_output=True)
    rows = []
    for argv in (["build", "//:g"], ["info"], ["query", "//:g"]):
        run = subprocess.run(prefix + argv, cwd=os.path.join(ws, "bazel-ws"), env=env,
                             capture_output=True, text=True)
        lines = [line.replace(ws, "<WS>") for line in run.stderr.splitlines()
                 if not line.startswith("OpenJDK")]
        rows.append({"argv": argv, "exit": run.returncode, "stderr": lines})
    json.dump({"reference": "bazel 9.3.1", "rows": rows}, sys.stdout, indent=1)
    print()


if __name__ == "__main__":
    main()
