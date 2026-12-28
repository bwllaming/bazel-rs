#!/usr/bin/env python3
"""Genuine (or native) capture of B112: tree outputs an action leaves
read-only.

bazel-skylib's `copy_directory` of an `empty_directory` copies a tree
without files with `cp -fR`; a spawn sees such a tree read-only (0555: in
genuine's sandbox a link to the published tree, unsandboxed the published
tree itself), so the copy is read-only too. Genuine publishes it like any
other tree: AbstractSandboxSpawnRunner moves a sandboxed spawn's outputs
out of the sandbox (SandboxHelpers.moveOutputs: a rename, else a copy) and
ActionOutputMetadataStore makes every entry of a tree 0555 before it lists
a directory (TreeArtifactValue.visitTree), so read-only, unreadable and
hardlinked entries are all fine.

The workspace (workspace/) has trees made read-only in every way (defs.bzl
`tree`): `copy_of_empty` (skylib's `rm -rf "$2" && cp -fR "$1/" "$2"` of
`empty`), `ro_root` (`chmod -R 555`), `ro_empty` (`chmod 555` of a tree
without files), `ro_nested` (`chmod 555` of a nested directory holding a
file with the content of one before it), `ro_links` (two hardlinks of one
file in a read-only directory of a read-only root) and `unreadable_sub`
(`chmod 000` of a directory), and a genrule `consume` (probe.sh) listing
them as its inputs. Cases, each on a fresh output base (genuine) or cache
(native): the default (sandboxed) strategy, `--spawn_strategy=local` and
`--spawn_strategy=standalone`, building `consume` and every tree; rows: the
exit code, the `INFO: N processes` line, the consumer's listing and the
published trees under bazel-bin (links followed: `<tree> root: <mode>`,
`<tree> <path>: d <mode>` or `f <mode> <content>`). Then `flaky`, which
leaves its tree read-only and fails with `--define=fail=1`: built failing
(sandboxed with `--sandbox_debug`, which keeps the sandbox; and
`--spawn_strategy=local`, which leaves the tree in the execution root),
then built again without the define; rows: both exit codes and the
published tree.

The review of B112 added outputs in a rule output directory the action
leaves read-only (`chmod -R 555` of it: a tree, a genrule's and a Starlark
rule's file, an unresolved symlink output) and file outputs that are links
to a file (another output, a host file), built with the trees (row
`other_outputs`), and file outputs that are a dangling link, a link to a
directory or a directory (two: only the first is reported), built one by
one, sandboxed and local (rows `bad_*/TARGET`: the exit code and the ERROR,
`Target` and `--verbose_failures` lines).

  capture.py --bazel <genuine bazel 9.3.1> --scratch <dir>     (genuine)
  capture.py --native <bazel-rs> --scratch <dir>               (native)
"""
import argparse, hashlib, json, os, re, shutil, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))

TREES = ["empty", "copy_of_empty", "ro_root", "ro_empty", "ro_nested", "ro_links",
         "unreadable_sub"]
TARGETS = ["//:consume"] + ["//:" + tree for tree in TREES]
# Outputs in a rule output directory the action leaves read-only, and file
# outputs that are links to a file (the review of B112): built with the
# trees; listed as a tree, files (mode, content), a link's text, and a link
# to a host file by its content's digest (its mode is the host file's).
OTHER_TARGETS = ["//rodir_tree:t", "//rodir_file:f", "//rodir_sfile:s", "//rodir_link:l",
                 "//bad:g_link_sibling", "//bad:s_link_sibling", "//bad:g_link_abs",
                 "//bad:s_link_abs"]
OTHER_TREES = ["rodir_tree/t"]
OTHER_FILES = ["rodir_file/f.txt", "rodir_sfile/s.txt", "bad/g_link_sibling.txt",
               "bad/s_link_sibling.txt"]
OTHER_LINKS = ["rodir_link/l"]
HOST_LINKS = ["bad/g_link_abs.txt", "bad/s_link_abs.txt"]
# File outputs an action makes something else than a file, each built alone
# (a failure): (row, target). A FIFO is not captured: genuine 9.3.1 blocks
# reading it (its digest) and never ends.
BAD = ["//bad:g_dangling", "//bad:s_dangling", "//bad:g_link_dir", "//bad:s_link_dir",
       "//bad:g_dirs", "//bad:s_dir"]
BAD_CASES = [
    ("bad_sandboxed", []),
    ("bad_local", ["--spawn_strategy=local"]),
]
BAD_LINE = re.compile(r"^(ERROR: |Target //|Use --verbose_failures)")
# (case, flags)
CASES = [
    ("sandboxed", []),
    ("local", ["--spawn_strategy=local"]),
    ("standalone", ["--spawn_strategy=standalone"]),
]
# (case, flags of the failing build, flags of the build after it)
FAIL_CASES = [
    ("sandboxed_fail", ["--sandbox_debug"], []),
    ("local_fail", ["--spawn_strategy=local"], ["--spawn_strategy=local"]),
]


def listing(bin_dir, trees):
    """The published trees, links followed."""
    lines = []
    for tree in trees:
        root = os.path.join(bin_dir, tree)
        if not os.path.exists(root):
            lines.append(f"{tree}: missing")
            continue
        lines.append(f"{tree} root: {os.stat(root).st_mode & 0o7777:o}")
        entries = []
        for directory, names, files in os.walk(root, followlinks=True):
            for name in names + files:
                path = os.path.join(directory, name)
                entries.append(os.path.relpath(path, root))
        for entry in sorted(entries):
            path = os.path.join(root, entry)
            mode = f"{os.stat(path).st_mode & 0o7777:o}"
            if os.path.isdir(path):
                lines.append(f"{tree} {entry}: d {mode}")
            else:
                with open(path) as f:
                    lines.append(f"{tree} {entry}: f {mode} {f.read().strip()}")
    return lines


def other_listing(bin_dir):
    """The other outputs (OTHER_TARGETS), links followed but a link output's."""
    lines = listing(bin_dir, OTHER_TREES)
    for name in OTHER_FILES:
        path = os.path.join(bin_dir, name)
        with open(path) as f:
            lines.append(f"{name}: f {os.stat(path).st_mode & 0o7777:o} {f.read().strip()}")
    for name in OTHER_LINKS:
        lines.append(f"{name}: l {os.readlink(os.path.join(bin_dir, name))}")
    for name in HOST_LINKS:
        with open(os.path.join(bin_dir, name), "rb") as f:
            lines.append(f"{name}: sha256 {hashlib.sha256(f.read()).hexdigest()}")
    return lines


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bazel")
    parser.add_argument("--native")
    parser.add_argument("--scratch", required=True)
    args = parser.parse_args()
    scratch = os.path.abspath(args.scratch)
    if os.path.exists(scratch):
        subprocess.run(["chmod", "-R", "u+rwx", scratch], check=True)
        shutil.rmtree(scratch)
    os.makedirs(scratch)
    home = os.path.join(scratch, "home")
    os.makedirs(home)
    env = {"PATH": "/usr/bin:/bin", "HOME": home}
    for name in ("HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"):
        if name in os.environ:
            env[name] = os.environ[name]

    def run(case, argv_tail, ws):
        base = os.path.join(scratch, "cases", case)
        if args.bazel:
            prefix = [args.bazel, "--nosystem_rc", "--nohome_rc", "--noworkspace_rc",
                      f"--output_user_root={scratch}/our", f"--output_base={base}", "--batch",
                      "--host_jvm_args=-Xmx6g"]
            command, rest = argv_tail[0], argv_tail[1:]
            argv = prefix + [command, f"--repository_cache={scratch}/repocache",
                             "--lockfile_mode=off"] + rest
        else:
            prefix = [args.native, "--ignore_all_rc_files", f"--cache-dir={base}"]
            command, rest = argv_tail[0], argv_tail[1:]
            argv = prefix + [command] + os.environ.get("NATIVE_FLAGS", "").split() + rest
        return subprocess.run(argv, cwd=ws, env=env, capture_output=True, text=True)

    def workspace(case):
        ws = os.path.join(scratch, "ws", case)
        shutil.copytree(os.path.join(HERE, "workspace"), ws)
        return ws

    rows = {}
    for case, flags in CASES:
        ws = workspace(case)
        result = run(case, ["build", "--jobs=1"] + flags + TARGETS + OTHER_TARGETS, ws)
        rows[f"{case}/exit"] = [str(result.returncode)]
        if result.returncode != 0:
            sys.exit(f"{case}: exit {result.returncode}\n{result.stdout}{result.stderr}")
        rows[f"{case}/processes"] = [line for line in result.stderr.splitlines()
                                     if re.match(r"INFO: \d+ process", line)]
        bin_dir = os.path.join(ws, "bazel-bin")
        with open(os.path.join(bin_dir, "consume.txt")) as f:
            rows[f"{case}/consume"] = f.read().splitlines()
        rows[f"{case}/outputs"] = listing(bin_dir, TREES)
        rows[f"{case}/other_outputs"] = other_listing(bin_dir)
    for case, failing, after in FAIL_CASES:
        ws = workspace(case)
        first = run(case, ["build", "--jobs=1", "--define=fail=1"] + failing + ["//:flaky"], ws)
        second = run(case, ["build", "--jobs=1"] + after + ["//:flaky"], ws)
        rows[f"{case}/exit"] = [str(first.returncode), str(second.returncode)]
        if first.returncode != 1 or second.returncode != 0:
            sys.exit(f"{case}: exits {first.returncode}, {second.returncode}\n"
                     f"{first.stderr}\n{second.stderr}")
        rows[f"{case}/outputs"] = listing(os.path.join(ws, "bazel-bin"), ["flaky"])
    for case, flags in BAD_CASES:
        ws = workspace(case)
        for target in BAD:
            result = run(case, ["build", "--jobs=1"] + flags + [target], ws)
            rows[f"{case}/{target}"] = [str(result.returncode)] + [
                line.replace(ws, "<WS>") for line in result.stderr.splitlines()
                if BAD_LINE.match(line)]
    version = subprocess.run([args.bazel, "--version"], capture_output=True,
                             text=True).stdout.strip() if args.bazel else "native"
    subprocess.run(["chmod", "-R", "u+rwx", scratch])
    json.dump({"reference": version, "rows": rows}, sys.stdout, indent=1)
    print()


if __name__ == "__main__":
    main()
