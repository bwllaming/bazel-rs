# What a standalone spawn sees of its execution root (B103).
# probe.sh <out> <gen> <gen2> <tree> <local repo file> <generated repo file> <tool>
out=$1 gen=$2 gen2=$3 tree=$4 repo=$5 grepo=$6 tool=$7
before=$(test -e "$out" && echo yes || echo no)
{
echo "pwd_P: $(pwd -P)"
echo "PWD: $PWD"
find . -mindepth 1 -maxdepth 1 -printf 'top: %y %P %l\n' | sed 's/local-spawn-runner\.[0-9]*/local-spawn-runner.N/' | sort
if [ -e external ]; then
  echo "external_kind: $(stat -c %F external)"
  find external/ -mindepth 1 -maxdepth 1 -printf 'external: %y %P %l\n' | sort
else
  echo "external_kind: missing"
fi
echo "bazel_out_kind: $(stat -c %F bazel-out)"
echo "out_dir_kind: $(stat -c %F "$(dirname "$out")")"
echo "out_exists_before: $before"
echo "dockerfile_kind: $(stat -c %F docker/Dockerfile)"
echo "dockerfile_followed: $(stat -L -c %F docker/Dockerfile)"
echo "docker_dir_kind: $(stat -c %F docker)"
echo "src_kind: $(stat -c %F src)"
echo "src_data_kind: $(stat -c %F src/data.txt)"
echo "realpath_source: $(realpath src/data.txt)"
echo "realpath_gen: $(realpath "$gen")"
echo "realpath_tree_file: $(realpath "$tree/sub/f.txt")"
echo "realpath_local_repo_file: $(realpath "$repo")"
echo "realpath_gen_repo_file: $(realpath "$grepo")"
echo "gen_kind: $(stat -c %F "$gen")"
echo "tree_kind: $(stat -c %F "$tree")"
find "$tree" -printf 'tree: %y %P %l\n' | sort
echo "tool_kind: $(stat -c %F "$tool")"
if [ -e "$tool.runfiles" ]; then
  echo "runfiles_kind: $(stat -c %F "$tool.runfiles")"
  find "$tool.runfiles" -printf 'runfiles: %y %P %l\n' | sort
else
  echo "runfiles_kind: missing"
fi
echo "repo_mapping_beside_tool: $(test -e "$tool.repo_mapping" && echo yes || echo no)"
echo "runfiles_manifest_beside_tool: $(test -e "$tool.runfiles_manifest" && echo yes || echo no)"
echo "undeclared_read: $(cat undeclared/u.txt 2>&1 | sed 's/^.*No such file.*$/missing/')"
echo "undeclared_ls_src: $(ls src 2>&1 | tr '\n' ' ')"
for name in .dotfile .git .bazelignore ignored_a ignored_b undeclared; do
  if [ -L "$name" ]; then kind=symlink; elif [ -e "$name" ]; then kind=$(stat -c %F "$name"); else kind=missing; fi
  echo "entry $name: $kind"
done
a=$(stat -c %i "$gen") b=$(stat -c %i "$gen2")
echo "gen_inodes_distinct: $(test "$a" != "$b" && echo yes || echo no)"
echo "gen_nlink: $(stat -c %h "$gen") $(stat -c %h "$gen2")"
echo "gen_mode: $(stat -c %a "$gen")"
echo "gen_writable: $(test -w "$gen" && echo yes || echo no)"
echo "tmpdir: ${TMPDIR:-unset}"
} > "$out"
