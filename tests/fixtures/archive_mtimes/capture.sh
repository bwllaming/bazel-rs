#!/bin/bash
# usage: capture.sh <genuine|rs> <TZ> ; prints the probe's lines
tool=$1; tz=$2
W=/tmp/opencode/w/b99-cap/$tool-${tz//\//_}
chmod -R u+w $W 2>/dev/null; rm -rf $W; mkdir -p $W/home $W/tmp; cp -r /tmp/opencode/w/bazel-b98-b99/tests/fixtures/archive_mtimes $W/ws
cd $W/ws
E="env -i PATH=/usr/bin:/bin HOME=$W/home TMPDIR=$W/tmp LANG=C.UTF-8 LC_ALL=C.UTF-8 TZ=$tz"
if [ $tool = genuine ]; then
  $E /home/coder/bazel/.direnv/reference/bazel-9.3.1-linux-x86_64 --batch --ignore_all_rc_files --output_user_root=$W/our --host_jvm_args=-Xmx2g query --noshow_progress --color=no --curses=no @post//:all > $W/out.txt 2> $W/err.txt
else
  $E BAZEL_RS_MAX_MEMORY_MB=4096 $RS --ignore_all_rc_files --cache-dir=$W/cache query --experimental-builtin-modules=false @post//:all > $W/out.txt 2> $W/err.txt
fi
echo "rc=$?"
grep -o "\(LISTING\|PUBLISHED\) .*" $W/err.txt
