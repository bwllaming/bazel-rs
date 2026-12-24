#!/bin/bash
# probe.sh <out> <label> <tree>...: what the spawn sees of each tree input.
# Lines: "<tree> root|entry <path>: lstat=<d|l|f> statL=<d|f> mode=<stat -L
# mode> link=<abs|rel|->", then whether writes into the tree work, what
# `cp -rL tree/. tmp` makes and whether `rm -rf tmp` removes it, and whether
# `cd tree; sed -i` (a no-op substitution) works on its first file.
out="$1"
label="$2"
shift 2
exec 3>"$out"
kind() { if [ -L "$1" ]; then echo l; elif [ -d "$1" ]; then echo d; elif [ -f "$1" ]; then echo f; else echo -; fi; }
kind_l() { if [ -d "$1" ]; then echo d; elif [ -f "$1" ]; then echo f; else echo -; fi; }
link() { if [ -L "$1" ]; then case "$(readlink "$1")" in /*) echo abs ;; *) echo rel ;; esac; else echo -; fi; }
describe() { echo "lstat=$(kind "$1") statL=$(kind_l "$1") mode=$(stat -L -c %a "$1") link=$(link "$1")"; }
try() { if "$@" 2>/dev/null; then echo ok; else echo denied; fi; }
echo "umask: $(umask)" >&3
for tree in "$@"; do
  name=$(basename "$tree")
  echo "$name root: $(describe "$tree")" >&3
  (cd "$tree" && find -L . -mindepth 1 | LC_ALL=C sort) | while IFS= read -r entry; do
    entry="${entry#./}"
    echo "$name entry $entry: $(describe "$tree/$entry")" >&3
  done
  echo "$name touch_root: $(try touch "$tree/x_$label")" >&3
  rm -f "$tree/x_$label" 2>/dev/null
  echo "$name mkdir_root: $(try mkdir "$tree/d_$label")" >&3
  rmdir "$tree/d_$label" 2>/dev/null
  sub=$(cd "$tree" && find -L . -mindepth 1 -type d | LC_ALL=C sort | head -1)
  if [ -n "$sub" ]; then
    sub="${sub#./}"
    echo "$name touch_sub $sub: $(try touch "$tree/$sub/x_$label")" >&3
    rm -f "$tree/$sub/x_$label" 2>/dev/null
  fi
  tmp="tmp_${label}_$name"
  echo "$name cp_rL: $(try cp -rL "$tree/." "$tmp")" >&3
  dirs=$(find "$tmp" -type d 2>/dev/null | LC_ALL=C sort | while IFS= read -r dir; do
    rel="${dir#"$tmp"}"
    printf ' %s=%s' "${rel:-.}" "$(stat -c %a "$dir")"
  done)
  echo "$name cp_rL_dirs:$dirs" >&3
  echo "$name cp_rL_rm: $(try rm -rf "$tmp")" >&3
  if [ -e "$tmp" ]; then chmod -R u+w "$tmp" && rm -rf "$tmp"; fi
  file=$(cd "$tree" && find -L . -type f | LC_ALL=C sort | head -1)
  if [ -n "$file" ]; then
    file="${file#./}"
    echo "$name sed_in_tree $file: $(try bash -c 'cd "$(dirname "$1")" && sed -i s/zzzNOMATCH/q/ "$(basename "$1")"' _ "$tree/$file")" >&3
  fi
done
exit 0
