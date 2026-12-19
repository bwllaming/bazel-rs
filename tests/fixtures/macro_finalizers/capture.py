#!/usr/bin/env python3
"""Capture tests/fixtures/macro_finalizers/reference_receipt.json with genuine Bazel.

Usage: capture.py --bazel /path/to/bazel-9.3.1 --scratch DIR > reference_receipt.json

Symbolic macro finalizers (`macro(finalizer = True)`; MacroClass,
StarlarkRuleClassFunctions.MacroFunction.call, Package.Builder.expandAllRemainingMacros,
PackageFunction, StarlarkNativeModule.existing_rules, CommonPrerequisiteValidator).
Every case runs `--batch --ignore_all_rc_files` with one private output user root,
in ONE copy of workspace/ (the packages are independent), in the order below, with
`env -i PATH=/usr/bin:/bin` and a private HOME/TMPDIR; query and build commands get
`--noshow_progress`. The receipt keeps each case's argv (without the capture-only
flags), exit code, stdout and stderr with the workspace path replaced by `<WS>` and
the output user root by `<ROOT>`, the DEBUG lines, the ERROR lines (with their
tab-indented continuation lines) and the content of the named outputs below
bazel-bin. tests/macro_finalizers.rs replays the cases natively.
"""

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))

# name: (argv, outputs below bazel-bin)
CASES = {
    'basic_label_kind': (['query', '//basic:all', '--output=label_kind'], []),
    'basic_build_output': (['query', '//basic:all', '--output=build'], []),
    'basic_jsonproto': (['query', '//basic:all', '--output=streamed_jsonproto'], []),
    'basic_build': (['build', '//basic:all'], ['basic/collected.txt']),
    'order': (['query', '//order:all', '--output=label_kind'], []),
    'nested': (['query', '//nested:all', '--output=label_kind'], []),
    'nested_build_output': (['query', '//nested:all', '--output=build'], []),
    'nested_jsonproto': (['query', '//nested:all', '--output=streamed_jsonproto'], []),
    'legacy': (['query', '//legacy:all', '--output=label_kind'], []),
    'in_macro': (['query', '//in_macro:all'], []),
    'in_macro_legacy': (['query', '//in_macro_legacy:all'], []),
    'macro_existing_rules': (['query', '//macro_existing_rules:all'], []),
    'legacy_in_finalizer': (['query', '//legacy_in_finalizer:all'], []),
    'fail': (['query', '//fail:all'], []),
    'fail_keep_going': (['query', '--keep_going', '//fail:all'], []),
    'fail_build': (['build', '//fail:a'], []),
    'skipped_on_error': (['query', '//skipped_on_error:all'], []),
    'skipped_on_rule_error': (['query', '//skipped_on_rule_error:all'], []),
    'skipped_on_starlark_rule_error': (['query', '//skipped_on_starlark_rule_error:all'], []),
    'nested_fail': (['query', '//nested_fail:all'], []),
    'attrs': (['query', '//attrs:all', '--output=build'], []),
    'attrs_jsonproto': (['query', '//attrs:x', '--output=streamed_jsonproto'], []),
    'recursion': (['query', '//recursion:all'], []),
    'conflict': (['query', '//conflict:all'], []),
    'conflict_macro': (['query', '//conflict_macro:all'], []),
    'vis_fin': (['build', '--nobuild', '//vis_fin:f'], []),
    'vis_plain': (['build', '--nobuild', '//vis_plain:p'], []),
    'returns': (['query', '//returns:all'], []),
    'glob': (['query', '//glob:all'], []),
    'positional': (['query', '//positional:all'], []),
    'unknown_attr': (['query', '//unknown_attr:all'], []),
    'outputs_build': (['build', '//outputs:gen'], ['outputs/gen.out']),
}


def sha256(path):
    with open(path, 'rb') as f:
        return hashlib.sha256(f.read()).hexdigest()


def error_blocks(lines):
    """The ERROR lines, each with its tab-indented continuation lines."""
    blocks = []
    for line in lines:
        if line.startswith('ERROR: '):
            blocks.append(line)
        elif blocks and line.startswith('\t') and blocks[-1] is not None:
            blocks[-1] += '\n' + line
        else:
            if blocks and blocks[-1] is not None:
                blocks.append(None)
    return [block for block in blocks if block is not None]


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
        command = argv[0]
        extra = ['--noshow_progress'] if command in ('query', 'build') else []
        full = ([args.bazel, '--batch', '--ignore_all_rc_files', f'--output_user_root={root}']
                + argv[:1] + extra + argv[1:])
        result = subprocess.run(full, cwd=ws, env=env, capture_output=True, text=True,
                                timeout=600)
        norm = lambda text: text.replace(ws, '<WS>').replace(root, '<ROOT>')
        stderr = norm(result.stderr)
        lines = stderr.splitlines()
        files = {}
        for output in outputs:
            path = os.path.join(ws, 'bazel-bin', output)
            files[output] = open(path).read() if os.path.exists(path) else None
        cases[name] = dict(
            argv=argv,
            exit=result.returncode,
            stdout=norm(result.stdout),
            stderr=stderr,
            debug=[line for line in lines if line.startswith('DEBUG: ')],
            errors=error_blocks(lines),
            outputs=files,
        )
    subprocess.run([args.bazel, '--batch', '--ignore_all_rc_files', f'--output_user_root={root}',
                    'shutdown'], cwd=ws, env=env, capture_output=True)
    files = {}
    for top, _, names in os.walk(os.path.join(HERE, 'workspace')):
        for file in sorted(names):
            path = os.path.join(top, file)
            files[os.path.relpath(path, os.path.join(HERE, 'workspace'))] = sha256(path)
    real = os.path.realpath(args.bazel)
    receipt = dict(
        schema='macro-finalizers-reference-receipt/v1',
        purpose='Genuine Bazel 9.3.1 behaviour of symbolic macro finalizers '
                '(macro(finalizer = True)), replayed by tests/macro_finalizers.rs.',
        reference=dict(
            binary=os.path.basename(real),
            sha256=sha256(real),
            startup='--batch --ignore_all_rc_files --output_user_root=<ROOT>',
            command_flags='query/build: <command> --noshow_progress <rest of argv>',
            env='env -i PATH=/usr/bin:/bin HOME=TMPDIR=<private> LANG=C.UTF-8',
        ),
        script='tests/fixtures/macro_finalizers/capture.py',
        script_sha256=sha256(os.path.abspath(__file__)),
        workspace_sha256=dict(sorted(files.items())),
        cases=cases,
    )
    json.dump(receipt, sys.stdout, indent=1, sort_keys=False)
    sys.stdout.write('\n')


if __name__ == '__main__':
    main()
