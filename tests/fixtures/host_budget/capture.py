#!/usr/bin/env python3
"""Capture tests/fixtures/host_budget/reference_receipt.json with genuine Bazel.

Usage: capture.py --bazel /path/to/bazel-9.3.1 --scratch DIR > reference_receipt.json

A large but legitimate package (workspace/big): a filegroup and a Starlark
rule with 110,000-element list attributes, a package_group of 110,001
packages that a consumer's visibility check resolves, and a json.encode /
json.decode round trip of a 240,000-key dict (10.8 MB). Bazel bounds none of
them; bazel-rs's former fixed host budgets (100,000 nodes / 64 MiB weighted
bytes; json.decode 250,000 nodes, 8 MiB input) rejected each one
(docs/MEMORY.md, "Host preparation budgets"). Every case runs `--batch
--ignore_all_rc_files` in ONE copy of workspace/ with one private output user
root, `env -i PATH=/usr/bin:/bin`, private HOME/TMPDIR, in the order below;
query/build commands get `--noshow_progress`. The receipt keeps each case's
argv, exit code, stdout (a large one as its line count and sha256), the DEBUG
lines (workspace path as <WS>) and the named outputs below bazel-bin.
tests/host_budget.rs replays the cases natively.
"""

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))

# name: (argv, outputs below bazel-bin)
CASES = {
    'query_label_kind': (['query', '//big:all + //big:group', '--output=label_kind'], []),
    # //consumer:c's dependency is visible through the package_group.
    'build': (['build', '//big:strings', '//consumer:c'], ['big/strings.txt']),
}


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--bazel', required=True)
    parser.add_argument('--scratch', required=True)
    args = parser.parse_args()
    scratch = os.path.abspath(args.scratch)
    shutil.rmtree(scratch, ignore_errors=True)
    ws = os.path.join(scratch, 'ws')
    root = os.path.join(scratch, 'root')
    home = os.path.join(scratch, 'home')
    shutil.copytree(os.path.join(HERE, 'workspace'), ws)
    os.makedirs(root)
    os.makedirs(home)
    ws, root = os.path.realpath(ws), os.path.realpath(root)
    env = dict(PATH='/usr/bin:/bin', HOME=home, TMPDIR=home, LANG='C.UTF-8')
    cases = {}
    for name, (argv, outputs) in CASES.items():
        full = ([args.bazel, '--batch', '--ignore_all_rc_files', f'--output_user_root={root}',
                 '--host_jvm_args=-Xmx4g', argv[0], '--noshow_progress'] + argv[1:])
        result = subprocess.run(full, cwd=ws, env=env, capture_output=True, timeout=1800)
        stdout = result.stdout.decode().replace(ws, '<WS>')
        stderr = result.stderr.decode().replace(ws, '<WS>')
        files = {}
        for output in outputs:
            path = os.path.join(ws, 'bazel-bin', output)
            files[output] = open(path).read() if os.path.exists(path) else None
        case = dict(argv=argv, exit=result.returncode,
                    debug=[line for line in stderr.splitlines() if line.startswith('DEBUG: ')],
                    errors=[line for line in stderr.splitlines() if line.startswith('ERROR: ')],
                    outputs=files)
        if len(stdout) > 4096:
            case['stdout_lines'] = len(stdout.splitlines())
            case['stdout_sha256'] = sha256(stdout.encode())
        else:
            case['stdout'] = stdout
        cases[name] = case
    subprocess.run([args.bazel, '--batch', '--ignore_all_rc_files', f'--output_user_root={root}',
                    'shutdown'], cwd=ws, env=env, capture_output=True)
    real = os.path.realpath(args.bazel)
    receipt = dict(
        schema='host-budget-reference-receipt/v1',
        purpose='Genuine Bazel 9.3.1 on a large but legitimate package, replayed by '
                'tests/host_budget.rs.',
        reference=dict(binary=os.path.basename(real), sha256=sha256(open(real, 'rb').read()),
                       startup='--batch --ignore_all_rc_files --output_user_root=<ROOT> '
                               '--host_jvm_args=-Xmx4g',
                       command_flags='<command> --noshow_progress <rest of argv>'),
        script='tests/fixtures/host_budget/capture.py',
        script_sha256=sha256(open(os.path.abspath(__file__), 'rb').read()),
        cases=cases,
    )
    json.dump(receipt, sys.stdout, indent=1, sort_keys=False)
    sys.stdout.write('\n')


if __name__ == '__main__':
    main()
