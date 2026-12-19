#!/usr/bin/env python3
"""Capture tests/fixtures/startup_javabase/reference_receipt.json with genuine Bazel.

Usage: capture.py --bazel /path/to/bazel-9.3.1 --scratch DIR > reference_receipt.json

The `--[no]autodetect_server_javabase` startup option (docs/BAZELRC.md,
"Server JVM options"; StartupOptions.autodetect_server_javabase,
startup_options.cc:129-130). Like tests/fixtures/startup_batch/capture.py:
every case runs, in the order below, in ONE scratch copy of the tiny
workspace below with one private output user root, HOME and TMPDIR (`env -i`,
plus the case's variables), so a case sees the previous cases' state. A case
may set the workspace `.bazelrc` (removed otherwise). The receipt keeps each
case's exit code, stdout and stderr with the scratch paths replaced (`<WS>`,
`<ROOT>`, `<SCRATCH>`), the system JDK the client finds through `javac` on
PATH replaced by `<SYSTEM_JAVABASE>`, the elapsed and critical path times by
`<T>` and a `[FATAL ...]` or `[INFO ...]` timestamp by `<TIME>`. An env value may name
`<SCRATCH>`. The server-mode cases come last and the last one shuts the
server down. tests/startup_javabase.rs replays the cases natively.
"""

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys

MODULE = 'module(name = "javabasews")\n'
BUILD = '''genrule(
    name = "x",
    outs = ["x.txt"],
    cmd = "echo x > $@",
)
'''

JRE = {'JAVA_HOME': '/nonexistent-jre'}
JDK = {'JAVA_HOME': '<SCRATCH>/jdk'}
BUILD_X = ['build', '//:x']

# (name, rc file content or None, startup options, command and arguments,
#  extra client environment)
CASES = [
    ('batch_version_autodetect', None, ['--batch', '--autodetect_server_javabase'],
     ['version'], {}),
    ('batch_version_noautodetect', None, ['--batch', '--noautodetect_server_javabase'],
     ['version'], {}),
    ('batch_build_autodetect', None, ['--batch', '--autodetect_server_javabase'], BUILD_X, {}),
    ('batch_build_noautodetect', None, ['--batch', '--noautodetect_server_javabase'], BUILD_X,
     {}),
    ('batch_quiet_build_noautodetect', None,
     ['--batch', '--quiet', '--noautodetect_server_javabase'], BUILD_X, {}),
    ('rc_startup_noautodetect', 'startup --noautodetect_server_javabase\n', ['--batch'],
     BUILD_X, {}),
    ('rc_startup_linux_autodetect_command_line_no',
     'startup:linux --autodetect_server_javabase\n',
     ['--batch', '--noautodetect_server_javabase'], BUILD_X, {}),
    ('batch_value_error', None, ['--batch', '--autodetect_server_javabase=false'], BUILD_X, {}),
    ('rc_value_error', 'startup --noautodetect_server_javabase=1\n', ['--batch'], BUILD_X, {}),
    # JAVA_HOME without bin/javac: the client's GetSystemJavabase
    # (blaze_util_linux.cc:132-159) warns whenever autodetection is on
    # (GetServerExeArgs, blaze.cc:515-517).
    ('batch_java_home_jre_build', None, ['--batch'], BUILD_X, JRE),
    ('batch_java_home_jre_autodetect_build', None, ['--batch', '--autodetect_server_javabase'],
     BUILD_X, JRE),
    ('batch_java_home_jre_noautodetect_build', None,
     ['--batch', '--noautodetect_server_javabase'], BUILD_X, JRE),
    ('batch_java_home_jre_rc_noautodetect_build', 'startup --noautodetect_server_javabase\n',
     ['--batch'], BUILD_X, JRE),
    ('batch_java_home_jre_quiet_build', None, ['--batch', '--quiet'], BUILD_X, JRE),
    ('batch_java_home_jre_ignored_rc_warning', None,
     ['--ignore_all_rc_files', '--bazelrc=x', '--batch'], BUILD_X, JRE),
    ('batch_java_home_jre_version', None, ['--batch'], ['version'], JRE),
    ('batch_java_home_jre_noautodetect_version', None,
     ['--batch', '--noautodetect_server_javabase'], ['version'], JRE),
    ('batch_java_home_jre_rc_noautodetect_version', 'startup --noautodetect_server_javabase\n',
     ['--batch'], ['version'], JRE),
    ('batch_java_home_jre_help', None, ['--batch'], ['help'], JRE),
    ('batch_java_home_jre_query', None, ['--batch'], ['query', '//:x'], JRE),
    ('batch_java_home_jre_option_error', None, ['--batch'], ['build', '--zzqqxx', '//:x'], JRE),
    ('batch_java_home_jre_startup_error', None, ['--batch', '--bogus'], BUILD_X, JRE),
    ('batch_java_home_jre_shutdown', None, ['--batch'], ['shutdown'], JRE),
    ('batch_java_home_jdk_build', None, ['--batch'], BUILD_X, JDK),
    # Relative to the client's working directory: <WS>/jdk has no bin/javac.
    # (A relative JAVA_HOME that names a JDK crashes genuine's server:
    # `Paths must be absolute`, exit 37; not captured.)
    ('batch_java_home_relative_jre_build', None, ['--batch'], BUILD_X, {'JAVA_HOME': 'jdk'}),
    ('batch_java_home_empty_build', None, ['--batch'], BUILD_X, {'JAVA_HOME': ''}),
    # Server mode from here on (the first one starts the server).
    ('nobatch_build_noautodetect', None, ['--noautodetect_server_javabase'], BUILD_X, {}),
    ('nobatch_build_autodetect', None, ['--autodetect_server_javabase'], BUILD_X, {}),
    ('nobatch_java_home_jre_build', None, [], BUILD_X, JRE),
    ('nobatch_java_home_jre_quiet_build', None, ['--quiet'], BUILD_X, JRE),
    ('nobatch_java_home_jre_version', None, [], ['version'], JRE),
    ('nobatch_java_home_jre_help', None, [], ['help'], JRE),
    ('nobatch_java_home_jre_noautodetect_build', None, ['--noautodetect_server_javabase'],
     BUILD_X, JRE),
    ('nobatch_version_noautodetect', None, ['--noautodetect_server_javabase'], ['version'], {}),
    ('nobatch_java_home_jre_noautodetect_version', None, ['--noautodetect_server_javabase'],
     ['version'], JRE),
    # The running server has --noautodetect_server_javabase: this shutdown
    # warns about JAVA_HOME, then kills the server; the next one finds none
    # (blaze.cc:1542-1548) and prints nothing.
    ('server_shutdown_java_home_jre', None, [], ['shutdown'], JRE),
    ('no_server_shutdown_java_home_jre', None, [], ['shutdown'], JRE),
]


def sha256(path):
    with open(path, 'rb') as f:
        return hashlib.sha256(f.read()).hexdigest()


def system_javabase():
    javac = shutil.which('javac', path='/usr/bin:/bin')
    if not javac:
        return None
    return os.path.dirname(os.path.dirname(os.path.realpath(javac)))


def normalize(text, ws, root, scratch, javabase):
    text = text.replace(ws, '<WS>').replace(root, '<ROOT>').replace(scratch, '<SCRATCH>')
    if javabase:
        text = text.replace(javabase, '<SYSTEM_JAVABASE>')
    text = re.sub(r'Elapsed time: [0-9.]+s, Critical Path: [0-9.]+s',
                  'Elapsed time: <T>s, Critical Path: <T>s', text)
    return re.sub(r'\[(FATAL|INFO) [0-9:.]+ ', r'[\1 <TIME> ', text)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--bazel', required=True)
    parser.add_argument('--scratch', required=True)
    args = parser.parse_args()
    scratch = os.path.abspath(args.scratch)
    if os.path.exists(scratch):
        shutil.rmtree(scratch)
    ws, root = os.path.join(scratch, 'ws'), os.path.join(scratch, 'root')
    home, tmp = os.path.join(scratch, 'home'), os.path.join(scratch, 'tmp')
    for path in (ws, root, home, tmp, os.path.join(scratch, 'jdk', 'bin')):
        os.makedirs(path)
    javac = os.path.join(scratch, 'jdk', 'bin', 'javac')
    with open(javac, 'w') as f:
        f.write('#!/bin/sh\nexit 1\n')
    os.chmod(javac, 0o755)
    for name, content in (('MODULE.bazel', MODULE), ('BUILD.bazel', BUILD)):
        with open(os.path.join(ws, name), 'w') as f:
            f.write(content)
    scratch = os.path.realpath(scratch)
    ws, root = os.path.realpath(ws), os.path.realpath(root)
    javabase = system_javabase()
    # Capture-only startup options: no system/home rc file, a private output
    # user root, a bounded server lifetime and heap.
    common = ['--nosystem_rc', '--nohome_rc', '--output_user_root=' + root, '--max_idle_secs=120',
              '--host_jvm_args=-Xmx2g']
    cases = []
    for name, rc, startup, command, extra in CASES:
        rc_path = os.path.join(ws, '.bazelrc')
        if rc is None:
            if os.path.exists(rc_path):
                os.remove(rc_path)
        else:
            with open(rc_path, 'w') as f:
                f.write(rc)
        case_env = {key: value.replace('<SCRATCH>', scratch) for key, value in extra.items()}
        env = {'PATH': '/usr/bin:/bin', 'HOME': home, 'TMPDIR': tmp, **case_env}
        result = subprocess.run([args.bazel, *common, *startup, *command], cwd=ws, env=env,
                                capture_output=True, text=True, timeout=600)
        cases.append({
            'name': name,
            'rc': rc,
            'startup': startup,
            'command': command,
            'env': extra,
            'exit_code': result.returncode,
            'stdout': normalize(result.stdout, ws, root, scratch, javabase),
            'stderr': normalize(result.stderr, ws, root, scratch, javabase),
        })
    real = os.path.realpath(args.bazel)
    receipt = {
        'schema': 'startup-javabase-reference-receipt/v1',
        'purpose': 'Genuine Bazel 9.3.1 consoles of the --[no]autodetect_server_javabase startup '
                   'option and the client JAVA_HOME check it controls, replayed by '
                   'tests/startup_javabase.rs.',
        'reference': {
            'binary': os.path.basename(real),
            'sha256': sha256(real),
            'startup': ' '.join(['--nosystem_rc', '--nohome_rc', '--output_user_root=<ROOT>',
                                 '--max_idle_secs=120', '--host_jvm_args=-Xmx2g'])
            + ' (capture only), then the case startup options',
            'env': 'env -i PATH=/usr/bin:/bin, private HOME and TMPDIR, plus the case env; '
                   '<SCRATCH>/jdk/bin/javac is an executable file',
            'system_javabase': '<SYSTEM_JAVABASE>' if javabase else None,
        },
        'script': 'tests/fixtures/startup_javabase/capture.py',
        'script_sha256': sha256(os.path.abspath(__file__)),
        'workspace': {'MODULE.bazel': MODULE, 'BUILD.bazel': BUILD},
        'cases': cases,
    }
    json.dump(receipt, sys.stdout, indent=1, sort_keys=False)
    sys.stdout.write('\n')


if __name__ == '__main__':
    main()
