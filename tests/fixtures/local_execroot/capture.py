#!/usr/bin/env python3
"""Genuine (or native) capture of what a standalone spawn sees of its
execution root (B103): genuine runs `local = True` genrules, `no-sandbox`
spawns and every spawn under `--spawn_strategy=local` in the persistent
`<output_base>/execroot/_main` — a symlink forest of the workspace's
top-level entries, `external/<repo>` links and a real `bazel-out/`.

The workspace (workspace/, beside it repos/ with two local repositories)
has a top-level dotfile, a `.git` directory (made here: git cannot commit
one), a `.bazelignore`d and a REPO.bazel-ignored top-level directory, two
local and two generated repositories (one of each used), two generated
files with one content, a tree artifact, a tool with runfiles and a
Dockerfile source. Three probe genrules (probe.sh) record what they see:
`probe_local` (`local = True`) and `probe_nosandbox` (`tags =
["no-sandbox"]`) under the default strategy, `probe_plain` under
`--spawn_strategy=local`. The execution root is also listed after `build
--nobuild` and after each build, and every `$PWD` a probe recorded is
checked to exist after its build.

  capture.py --bazel <genuine bazel 9.3.1> --scratch <dir>     (genuine)
  capture.py --native <bazel-rs> --scratch <dir>               (native)

Paths are tokens: <X> the execution root, <OB> the output base, <WS> the
workspace, <REPOS> the local repositories' parent, <CACHE> the native
cache, <SCRATCH> the rest; `-ST-<hash>` of exec configurations is -ST-<H>.
"""
import argparse, json, os, re, shutil, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
TARGETS = ["//:probe_local", "//:probe_nosandbox"]


def prepare(scratch):
    ws = os.path.join(scratch, "ws")
    shutil.copytree(os.path.join(HERE, "workspace"), ws, symlinks=True)
    shutil.copytree(os.path.join(HERE, "repos"), os.path.join(scratch, "repos"), symlinks=True)
    os.makedirs(os.path.join(ws, ".git"))
    with open(os.path.join(ws, ".git", "HEAD"), "w") as f:
        f.write("ref: refs/heads/main\n")
    return ws


def listing(path, prefix):
    """`find -maxdepth 1` of a directory, without following links."""
    if not os.path.lexists(path):
        return [prefix + "missing"]
    out = subprocess.run(["find", path + "/", "-mindepth", "1", "-maxdepth", "1",
                          "-printf", prefix + "%y %P %l\\n"],
                         capture_output=True, text=True, check=True).stdout
    return sorted(out.splitlines())


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bazel")
    parser.add_argument("--native")
    parser.add_argument("--scratch", required=True)
    parser.add_argument("--raw", help="also write `ls -la` listings here")
    args = parser.parse_args()
    scratch = os.path.abspath(args.scratch)
    if os.path.exists(scratch):
        subprocess.run(["chmod", "-R", "u+w", scratch], check=True)
        shutil.rmtree(scratch)
    os.makedirs(scratch)
    ws = prepare(scratch)
    home = os.path.join(scratch, "home")
    os.makedirs(home)
    env = {"PATH": "/usr/bin:/bin", "HOME": home}
    for name in ("HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"):
        if name in os.environ:
            env[name] = os.environ[name]
    if args.bazel:
        prefix = [args.bazel, "--nosystem_rc", "--nohome_rc", "--noworkspace_rc",
                  f"--output_user_root={scratch}/our", "--batch", "--host_jvm_args=-Xmx6g"]
        extra = [f"--repository_cache={scratch}/repocache"]
    else:
        prefix = [args.native, "--ignore_all_rc_files", f"--cache-dir={scratch}/cache"]
        extra = []
        for flag in os.environ.get("NATIVE_FLAGS", "").split():
            extra.append(flag)

    def bazel(*argv, check=True):
        run = subprocess.run(prefix + list(argv), cwd=ws, env=env, capture_output=True,
                             text=True)
        if check and run.returncode != 0:
            sys.exit(f"{argv}: exit {run.returncode}\n{run.stdout}{run.stderr}")
        return run

    def info(key):
        return bazel("info", *extra, key).stdout.strip()

    raw = []
    rows = {}
    execroot = output_base = None

    def snapshot(label):
        nonlocal execroot, output_base
        execroot = execroot or info("execution_root")
        output_base = output_base or info("output_base")
        rows[label] = listing(execroot, "x: ") + listing(execroot + "/external", "external: ")
        if args.raw:
            for path in (execroot, execroot + "/external"):
                ls = subprocess.run(["ls", "-la", path], capture_output=True, text=True)
                raw.append(f"## {label}: ls -la {path}\n{ls.stdout}{ls.stderr}")

    bazel("build", *extra, "--nobuild", *TARGETS)
    snapshot("after_nobuild")
    builds = [("default", [], TARGETS), ("local", ["--spawn_strategy=local"], ["//:probe_plain"])]
    pwd_checks = []
    for label, flags, targets in builds:
        bazel("build", *extra, *flags, *targets)
        snapshot("after_build_" + label)
        bin_dir = info("bazel-bin")
        for target in targets:
            name = target.split(":")[1]
            lines = open(os.path.join(bin_dir, name + ".txt")).read().splitlines()
            rows[name] = lines
            pwd = next(line[len("PWD: "):] for line in lines if line.startswith("PWD: "))
            pwd_checks.append(f"{name}_pwd_exists_after_build: "
                              f"{'yes' if os.path.isdir(pwd) else 'no'}")
    rows["pwd_after_build"] = pwd_checks

    cache = os.path.join(scratch, "cache")
    replacements = [(execroot, "<X>"), (output_base, "<OB>"), (cache, "<CACHE>"),
                    (ws, "<WS>"), (os.path.join(scratch, "repos"), "<REPOS>"),
                    (scratch, "<SCRATCH>")]

    def normalize(line):
        for path, token in replacements:
            if path:
                line = line.replace(path, token)
        return re.sub(r"-ST-[0-9a-f]+", "-ST-<H>", line)

    rows = {key: [normalize(line) for line in lines] for key, lines in rows.items()}
    if args.raw:
        with open(args.raw, "w") as f:
            f.write("\n".join(normalize(chunk) for chunk in raw))
    version = subprocess.run([args.bazel, "--version"], capture_output=True,
                             text=True).stdout.strip() if args.bazel else "native"
    json.dump({"reference": version, "rows": rows}, sys.stdout, indent=1)
    print()


if __name__ == "__main__":
    main()
