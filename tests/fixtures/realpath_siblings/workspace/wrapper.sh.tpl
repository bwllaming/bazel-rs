#!/bin/bash
# The path computation of toolchains_llvm 1.8.0's toolchain/cc_wrapper.sh.tpl
# (tests/fixtures/realpath_siblings): an absolute invocation is resolved with
# realpath, made relative to the working directory when below it, and the
# sibling repository is entered from two directories above the script's.
set -euo pipefail
if [[ "${BASH_SOURCE[0]}" == "/"* ]]; then
  bash_source_abs="$(realpath "${BASH_SOURCE[0]}")"
  pwd_abs="$(realpath ".")"
  bash_source_rel=${bash_source_abs#"${pwd_abs}/"}
else
  bash_source_rel="${BASH_SOURCE[0]}"
fi
script_dir=$(dirname "${bash_source_rel}")
prefix="%{sibling_prefix}"
prefix="$(dirname "$(dirname "${script_dir}")")/${prefix#external/}"
if [[ ! -f ${prefix}bin/tool ]]; then
  echo "could not find the sibling tool"
  exit 5
fi
exec "${prefix}bin/tool"
