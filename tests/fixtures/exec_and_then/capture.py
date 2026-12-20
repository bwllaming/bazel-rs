#!/usr/bin/env python3
"""Capture tests/fixtures/exec_and_then/reference_receipt.json with genuine Bazel.

Usage: capture.py --bazel /path/to/bazel-9.3.1 --scratch DIR > reference_receipt.json

`transition.and_then` (ConfigurationTransitionApi.andThen, ComposedConfigurationTransition,
ComposedTransitionMaterializer, ComposingTransitionFactory) — `config.exec(...)` followed by a
Starlark transition and the other compositions — and `--experimental_propagate_custom_flag`
(CoreOptions, CoreOptionConverters.CustomFlagConverter,
FunctionTransitionUtil.getExecPropagatingStarlarkFlags). Each case runs once in a fresh copy of
workspace/ (--batch, no rc files, private HOME, one output user root shared by the cases) and records the exit code,
the stdout (configuration checksums in cquery output replaced by `(HASH)`), the stderr lines
matching the case's patterns (the workspace path replaced by <WS>) and the content of the named
outputs by their path below bazel-out. tests/exec_and_then.rs replays the cases natively.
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
BUILD = ['--platforms=//:p', '--host_platform=//:p']
EXCLUDE = '--incompatible_exclude_starlark_flags_from_exec_config'
PROPAGATE = '--experimental_propagate_custom_flag='
FLAGS = ['--//flags:plain=p', '--//flags:kept=k', '--//flags:universal=u', '--//flags:target=t',
         '--//flags/sub:x=x', '--//flags/subtle:y=y']
TOOL = ['tool.txt']

# name: (command, flags, targets, stderr patterns, outputs)
CASES = {
    'exec': ('build', BUILD, ['//t:exec'], [], TOOL),
    'exec_patch': ('build', BUILD, ['//t:exec_patch'], [], TOOL),
    'exec_patch_fastbuild': ('build', BUILD, ['//t:exec_patch_fastbuild'], [], TOOL),
    'exec_copt_patch': ('build', BUILD, ['//t:exec_copt_patch'], [], TOOL),
    # A Starlark transition composed with config.exec() (before or after it)
    # that reads or writes a Starlark flag crashes genuine 9.3.1
    # (VerifyException: No scope info available for Starlark flag,
    # FunctionTransitionUtil.java:234): exit 37.
    'exec_flag_patch_crash': ('build', BUILD, ['//e_exec_flag:x'], [r'^Caused by'], []),
    'writer_exec_crash': ('build', BUILD, ['//e_writer_exec:x'], [r'^Caused by'], []),
    'exec_group_patch': ('build', BUILD, ['//t:exec_group_patch'], [], TOOL),
    'patch_exec': ('build', BUILD, ['//t:patch_exec'], [], TOOL),
    'chain': ('build', BUILD, ['//t:chain'], [], TOOL),
    'chain3': ('build', BUILD, ['//t:chain3'], [], TOOL),
    'target_patch': ('build', BUILD, ['//t:target_patch'], [], TOOL),
    'split_chain': ('build', BUILD, ['//t:split_chain'], [r'split keys'], TOOL),
    'composed_rule': ('build', BUILD, ['//t:composed'], [], ['composed.txt']),
    'all': ('build', BUILD, ['//t:all'], [r'split keys'], TOOL + ['composed.txt']),
    'all_compilation_mode_opt': ('build', BUILD + ['-c', 'opt'], ['//t:all'], [],
                                 TOOL + ['composed.txt']),
    'cquery_exec_patch': ('cquery', BUILD, ['deps(//t:exec_patch)'], [], []),
    'cquery_split_chain': ('cquery', BUILD, ['deps(//t:split_chain)'], [], []),
    'cquery_exec': ('cquery', BUILD, ['deps(//t:exec)'], [], []),
    'cquery_transitions_exec_patch': ('cquery', BUILD + ['--output=transitions',
                                                         '--transitions=lite'], ['//t:exec_patch'],
                                      [], []),
    'cquery_transitions_exec_group_patch': (
        'cquery', BUILD + ['--output=transitions', '--transitions=lite'], ['//t:exec_group_patch'],
        [], []),
    'cquery_transitions_chain': ('cquery', BUILD + ['--output=transitions', '--transitions=full'],
                                 ['//t:chain'], [], []),
    'cquery_transitions_split_chain': (
        'cquery', BUILD + ['--output=transitions', '--transitions=lite'], ['//t:split_chain'], [],
        []),
    'cquery_transitions_composed_rule': ('cquery', BUILD + ['--output=transitions',
                                                            '--transitions=lite'],
                                         ['//t:composed'], [], []),
    'flags_propagate_by_default': ('build', BUILD + FLAGS, ['//t:exec'], [], TOOL),
    'flags_excluded': ('build', BUILD + FLAGS + [EXCLUDE], ['//t:exec'], [], TOOL),
    'propagate_label': ('build', BUILD + FLAGS + [EXCLUDE, PROPAGATE + '//flags:kept'],
                        ['//t:exec'], [], TOOL),
    'propagate_labels_repeated': (
        'build', BUILD + FLAGS + [EXCLUDE, PROPAGATE + '//flags:kept', PROPAGATE + '//flags:plain'],
        ['//t:exec'], [], TOOL),
    'propagate_canonical_forms': (
        'build', BUILD + FLAGS + [EXCLUDE, PROPAGATE + '@@//flags:kept', PROPAGATE + '@//flags:plain'],
        ['//t:exec'], [], TOOL),
    'propagate_relative_form': (
        'build', BUILD + FLAGS + [EXCLUDE, PROPAGATE + '//flags'], ['//t:exec'], [], TOOL),
    'propagate_pattern': ('build', BUILD + FLAGS + [EXCLUDE, PROPAGATE + '//flags/sub/...'],
                          ['//t:exec'], [], TOOL),
    'propagate_root_pattern': ('build', BUILD + FLAGS + [EXCLUDE, PROPAGATE + '//...'],
                               ['//t:exec'], [], TOOL),
    'propagate_target_scope': ('build', BUILD + FLAGS + [EXCLUDE, PROPAGATE + '//flags:target'],
                               ['//t:exec'], [], TOOL),
    'propagate_without_exclusion': ('build', BUILD + FLAGS + [PROPAGATE + '//flags:kept'],
                                    ['//t:exec'], [], TOOL),
    'propagate_with_and_then': (
        'build', BUILD + FLAGS + [EXCLUDE, PROPAGATE + '//flags:kept'], ['//t:exec_patch'],
        [], TOOL),
    'propagate_exec_patch_all': (
        'build', BUILD + FLAGS + [EXCLUDE, PROPAGATE + '//flags:kept'], ['//t:all'],
        [r'split keys'], TOOL + ['composed.txt']),
    'define_propagates_by_default': ('build', BUILD + ['--define=a=b'], ['//t:exec'], [], TOOL),
    'define_excluded': (
        'build', BUILD + ['--define=a=b', '--experimental_exclude_defines_from_exec_config'],
        ['//t:exec'], [], TOOL),
    'define_propagated': (
        'build', BUILD + ['--define=a=b', '--experimental_exclude_defines_from_exec_config',
                          PROPAGATE + 'a'], ['//t:exec'], [], TOOL),
    'propagate_invalid_label': ('build', BUILD + [PROPAGATE + '//flags:a:b'], ['//t:exec'],
                                [r'experimental_propagate_custom_flag'], []),
    'propagate_define_and_label': (
        'build', BUILD + FLAGS + ['--define=a=b', '--experimental_exclude_defines_from_exec_config',
                                  EXCLUDE, PROPAGATE + 'a', PROPAGATE + '//flags/subtle/...'],
        ['//t:exec'], [], TOOL),
    'query_tool_deps_exec_patch': ('query', [], ['deps(//t:exec_patch)'], [], []),
    'query_notool_deps_exec_patch': ('query', ['--notool_deps'], ['deps(//t:exec_patch)'], [], []),
    'query_notool_deps_exec': ('query', ['--notool_deps'], ['deps(//t:exec)'], [], []),
    'query_notool_deps_chain': ('query', ['--notool_deps'], ['deps(//t:chain)'], [], []),
    # The crash needs a touched Starlark flag missing from the starting
    # configuration (StarlarkTransitionCache.addDefaultStarlarkOptions
    # copies scope info only from it): with both set it succeeds.
    'exec_flag_after_set': ('build', BUILD + ['--//flags:kept=k', '--//flags:patched=x'],
                            ['//exec_flag:after'], [], TOOL),
    'exec_flag_after_kept_only': ('build', BUILD + ['--//flags:kept=k'], ['//exec_flag:after'],
                                  [r'^Caused by'], []),
    'exec_flag_before_set': ('build', BUILD + ['--//flags:patched=x'], ['//exec_flag:before'],
                             [], TOOL),
    'exec_flag_before_unset': ('build', BUILD, ['//exec_flag:before'], [r'^Caused by'], []),
    # The execution platform's flags are no difference from the exec baseline
    # (BaselineOptionsFunction maps it through the key producer): no ST- hash;
    # a transition's own --copt is overridden by them.
    'exec_platform_flags': ('build', ['--platforms=//:p', '--host_platform=//:pf'],
                            ['//t:exec', '//t:exec_patch', '//t:exec_copt_patch'], [], TOOL),
    # Another execution platform than the host platform, which has flags: the
    # exec baseline is mapped with the host platform's flags first, then with
    # the execution platform's (none): the exec configuration differs.
    'exec_other_platform_host_flags': ('build', ['--platforms=//:p', '--host_platform=//:pf',
                                                 '--extra_execution_platforms=//:p'],
                                       ['//t:exec'], [], TOOL),
    # The top-level platform's flags (a default-scoped Starlark flag, a
    # --define) reach the exec configuration but not the exec baseline
    # (adjustForExec of the raw options).
    'exec_top_platform_flag': ('build', ['--platforms=//:pt_flag', '--host_platform=//:p'],
                               ['//t:exec'], [], TOOL),
    'exec_top_platform_define': ('build', ['--platforms=//:pt_define', '--host_platform=//:p'],
                                 ['//t:exec'], [], TOOL),
    # config.none() is a tool transition: composed with exec it is a second one.
    'e_exec_none': ('build', BUILD, ['//e_exec_none:x'], [r'Error|ERROR: .*BUILD|compose'], []),
    'query_none_deps': ('query', [], ['deps(//none_dep:x)'], [], []),
    'query_notool_none_deps': ('query', ['--notool_deps'], ['deps(//none_dep:x)'], [], []),
    # The last configuration-changing element is an exec transition of a rule
    # without an execution platform: the final options still get the target
    # platform's flags.
    'exec_noop_last_platform_flags': ('build', ['--platforms=//:pf', '--host_platform=//:p'],
                                      ['//nt:setting'], [], TOOL),
    # A later element reads an option the execution platform's flags set.
    'exec_platform_flags_then_patch': ('build', ['--platforms=//:p', '--host_platform=//:pf'],
                                       ['//plat:x'], [], TOOL),
    'propagate_subpackages_label': (
        'build', BUILD + FLAGS + [EXCLUDE, PROPAGATE + '//flags/sub:__subpackages__'],
        ['//t:exec'], [], TOOL),
    'e_and_then_noarg': ('build', BUILD, ['//e_and_then_noarg:x'], [r'and_then'], []),
    'e_and_then_two': ('build', BUILD, ['//e_and_then_two:x'], [r'and_then'], []),
    'e_and_then_kw': ('build', BUILD, ['//e_and_then_kw:x'], [r'and_then'], []),
    'and_then_named': ('build', BUILD, ['//and_then_named:x'], [r'Error in'], []),
    # A rule transition composing config_common.config_feature_flag_transition.
    'ff_composed': ('build', BUILD, ['//ff:plain', '//ff:first'], [], ['plain.ff.txt', 'first.ff.txt']),
    'ff_composed_values': ('build', BUILD, ['//ff:set'], [r'ERROR'], ['set.ff.txt']),
    'e_double_exec': ('build', BUILD, ['//e_double_exec:x'], [r'composed|exec'], []),
    'e_rule_exec': ('build', BUILD, ['//e_rule_exec:x'], [r'composed|cfg'], []),
    'e_bad_arg': ('build', BUILD, ['//e_bad_arg:x'], [r'and_then'], []),
    'e_none': ('build', BUILD, ['//e_none:x'], [r'composed|ERROR'], []),
    'e_analysis_test': ('test', BUILD, ['//e_analysis_test:x'], [r'composed|ERROR|PASSED'], []),
    'repr': ('build', BUILD, ['//repr:x'], [r'DEBUG'], []),
}

HASH = re.compile(r'\((?:[0-9a-f]{7,64})\)')


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--bazel', required=True)
    parser.add_argument('--scratch', required=True)
    args = parser.parse_args()
    scratch = os.path.abspath(args.scratch)
    shutil.rmtree(scratch, ignore_errors=True)
    cases = {}
    for index, (name, (command, flags, targets, patterns, outputs)) in enumerate(CASES.items()):
        root = os.path.join(scratch, str(index))
        workspace = os.path.join(root, 'ws')
        shutil.copytree(os.path.join(HERE, 'workspace'), workspace)
        home = os.path.join(root, 'home')
        os.makedirs(home)
        env = dict(PATH='/usr/bin:/bin', HOME=home, TMPDIR=home)
        argv = ([args.bazel, '--batch', '--ignore_all_rc_files', f'--output_user_root={scratch}/our',
                 '--host_jvm_args=-Xmx2g', command] + flags + targets)
        result = subprocess.run(argv, cwd=workspace, env=env, capture_output=True, text=True,
                                timeout=900)
        lines = [line.replace(workspace, '<WS>') for line in result.stderr.splitlines()]
        matched = []
        for pattern in patterns:
            found = [line for line in lines if re.search(pattern, line)]
            matched.append(dict(pattern=pattern, lines=found))
        files = {}
        out = os.path.join(workspace, 'bazel-out')
        for top, dirs, names in os.walk(out):
            dirs[:] = [d for d in dirs if not d.endswith('.runfiles')]
            for file in names:
                if file in outputs:
                    path = os.path.join(top, file)
                    files[os.path.relpath(path, out)] = open(path).read()
        stdout = result.stdout.replace(workspace, '<WS>')
        if command == 'cquery':
            stdout = HASH.sub('(HASH)', stdout)
        cases[name] = dict(command=command, flags=flags, targets=targets,
                           exit=result.returncode, stdout=stdout, stderr=matched,
                           stderr_full=lines, outputs=files)
    digest = hashlib.sha256(open(args.bazel, 'rb').read()).hexdigest()
    json.dump(dict(bazel='9.3.1', elf_sha256=digest,
                   script='tests/fixtures/exec_and_then/capture.py',
                   script_sha256=hashlib.sha256(open(__file__, 'rb').read()).hexdigest(),
                   cases=cases), sys.stdout, indent=1, sort_keys=True)
    print()


if __name__ == '__main__':
    main()
