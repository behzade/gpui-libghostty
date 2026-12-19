#!/usr/bin/env bash
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.."
test_dir=$(mktemp -d "${TMPDIR:-/tmp}/gpui-macos.XXXXXX")
trap 'rm -rf -- "$test_dir"' EXIT
ghostty_source=$(cargo run --quiet --locked -p xtask -- check-ghostty)
# Use the archive Cargo selected, even if other native builds share the target directory.
out_dir=$(cargo check --locked -p gpui-libghostty --message-format=json |
  jq -er 'select(.reason == "build-script-executed" and (.package_id | contains("gpui-libghostty"))) | .out_dir')

"${CC:-clang}" -Wall -Wextra -Werror -fblocks -I "$ghostty_source/include" \
  crates/gpui-ghostty/tests/macos.m "$out_dir/libghostty-internal.a" -lc++ -lobjc \
  -framework AppKit -framework Carbon -framework CoreFoundation -framework CoreGraphics \
  -framework CoreText -framework CoreVideo -framework Foundation -framework IOSurface \
  -framework Metal -framework QuartzCore -o "$test_dir/macos"
"$test_dir/macos"
