#!/usr/bin/env python3
"""Capture tests/fixtures/linked_build_file/reference_receipt.json with genuine Bazel.

Usage: capture.py --bazel /path/to/bazel-9.3.1 --scratch DIR > reference_receipt.json

B89 (docs/OSS_CORPUS.md): `new_local_repository(build_file = "//pkg:r.BUILD")`
links the repository's BUILD.bazel to a file of the main repository. The
steps run in order in one copy of workspace/ (--batch, no rc files, private
HOME and output user root): a build and a query, then pkg/r.BUILD is
replaced by pkg/r.BUILD.edited (the package @r must load again), and the
build and query once more. Each step records the exit code, the stdout (a
query's) and the content of the named outputs below bazel-out.
tests/linked_build_file.rs replays the steps natively.
"""

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
# (name, edit before the step, command, flags, targets, outputs)
STEPS = [
    ('build', False, 'build', [], ['//:show'], ['show.txt']),
    ('query', False, 'query', [], ['@r//:all'], []),
    ('build_edited', True, 'build', [], ['//:show'], ['show.txt']),
    ('query_edited', False, 'query', [], ['@r//:all'], []),
]


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--bazel', required=True)
    parser.add_argument('--scratch', required=True)
    args = parser.parse_args()
    scratch = os.path.abspath(args.scratch)
    shutil.rmtree(scratch, ignore_errors=True)
    workspace = os.path.join(scratch, 'ws')
    shutil.copytree(os.path.join(HERE, 'workspace'), workspace)
    home = os.path.join(scratch, 'home')
    os.makedirs(home)
    env = dict(PATH='/usr/bin:/bin', HOME=home, TMPDIR=home)
    steps = []
    for name, edit, command, flags, targets, outputs in STEPS:
        if edit:
            shutil.copyfile(os.path.join(workspace, 'pkg/r.BUILD.edited'),
                            os.path.join(workspace, 'pkg/r.BUILD'))
        argv = ([args.bazel, '--batch', '--ignore_all_rc_files',
                 f'--output_user_root={scratch}/our', command] + flags + targets)
        result = subprocess.run(argv, cwd=workspace, env=env, capture_output=True, text=True)
        files = {}
        out = os.path.join(workspace, 'bazel-out')
        for top, _, names in os.walk(out):
            for file in names:
                if file in outputs:
                    path = os.path.join(top, file)
                    files[os.path.relpath(path, out)] = open(path).read()
        steps.append(dict(name=name, edit=edit, command=command, flags=flags, targets=targets,
                          exit=result.returncode, stdout=result.stdout, outputs=files))
    digest = hashlib.sha256(open(args.bazel, 'rb').read()).hexdigest()
    json.dump(dict(bazel='9.3.1', elf_sha256=digest, steps=steps), sys.stdout, indent=1,
              sort_keys=True)
    print()


if __name__ == '__main__':
    main()
