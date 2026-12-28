#!/bin/bash
# probe.sh <out> <tree>...: each tree input as the spawn sees it, links
# followed: "<tree> root: <mode>", then "<tree> <path>: <d|f> <mode>
# [<content>]" per entry in path order.
out="$1"
shift
exec 3>"$out"
for tree in "$@"; do
  name=$(basename "$tree")
  echo "$name root: $(stat -L -c %a "$tree")" >&3
  (cd "$tree" && find -L . -mindepth 1 | LC_ALL=C sort) | while IFS= read -r entry; do
    entry="${entry#./}"
    path="$tree/$entry"
    if [ -d "$path" ]; then
      echo "$name $entry: d $(stat -L -c %a "$path")" >&3
    else
      echo "$name $entry: f $(stat -L -c %a "$path") $(cat "$path")" >&3
    fi
  done
done
exit 0
