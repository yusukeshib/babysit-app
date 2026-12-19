#!/bin/sh
# Rewrites patches/<name>/ from the commits after `base` in vendor/<name>/
# (staged by scripts/patch-deps.sh). Usage: scripts/export-patches.sh <name>...
set -eu
cd "$(dirname "$0")/.."
[ $# -gt 0 ] || { echo "usage: $0 <name>... (for example gpui-kit gpui_platform_macos)" >&2; exit 1; }
for name in "$@"; do
  dest="vendor/$name"
  [ -d "$dest/.git" ] || { echo "export-patches: $dest is not staged; run scripts/patch-deps.sh" >&2; exit 1; }
  rm -rf "patches/$name"
  mkdir -p "patches/$name"
  git -C "$dest" format-patch -q --no-signature --zero-commit --no-stat \
    --full-index -o "$PWD/patches/$name" base..HEAD
  # Keep the staged tree current, so patch-deps.sh does not restage it.
  sum=$(cat "patches/$name"/*.patch 2>/dev/null | { shasum 2>/dev/null || sha1sum; } | cut -c1-12)
  old=$(cat "$dest/.git/patch-key")
  echo "${old%-*}-$sum" > "$dest/.git/patch-key"
  ls "patches/$name"
done
