#!/bin/sh
# Stages patched dependency sources under patches/<crate>/ (gitignored).
# The committed patches/<crate>.patch files are the source of truth; Cargo.toml
# points `[patch."<git url>"]` at the staged trees. Run before cargo (CI does).
#
# gpui-component-macros: GPUI Kit's macros crate inherits `gpui` from its
# workspace with `default-features = false` (a dev-dependency), which cargo
# rejects, so cargo cannot load the crate from the git source. The patch makes
# its manifest standalone. The revision is read from crates/babysit-app/Cargo.toml.
#
# Every tarball is checked against the SHA-256 pinned below for its revision
# before it is unpacked; a download that differs (a changed or tampered
# archive) stops the script. After changing the gpui-kit rev, set
# gpui_kit_rev to it and run the script: it stops with the new tarball's
# SHA-256, which goes into gpui_kit_sha256 once you trust that revision.
set -eu
cd "$(dirname "$0")/.."

rev=$(sed -n 's/^gpui-kit = .*rev = "\([0-9a-f]*\)".*/\1/p' crates/babysit-app/Cargo.toml)
[ -n "$rev" ] || { echo "patch-deps: no gpui-kit rev in crates/babysit-app/Cargo.toml" >&2; exit 1; }

# The pinned revision and the SHA-256 of its tarball from codeload.github.com.
gpui_kit_rev=38686fcff7d9c1224bfe327c2cf4c4c9d9bd337f
gpui_kit_sha256=360c70ed3667f8cf3c311e4457d07e622493a64a551f88028f4f7fbe4b551496

sha256() { # file
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | cut -d' ' -f1
  else
    shasum -a 256 "$1" | cut -d' ' -f1
  fi
}

stage() { # crate, upstream tarball URL, its SHA-256, path inside the tarball
  crate=$1 url=$2 expected=$3 sub=$4
  patch_file="patches/$crate.patch"
  sha=$( (shasum "$patch_file" 2>/dev/null || sha1sum "$patch_file") | cut -c1-12)
  key="$rev-$sha"
  dest="patches/$crate"
  if [ "$(cat "$dest/.patch-key" 2>/dev/null)" = "$key" ]; then
    echo "$dest is current ($key)"
    return
  fi
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  curl -fsSL -o "$tmp/src.tar.gz" "$url"
  actual=$(sha256 "$tmp/src.tar.gz")
  if [ "$actual" != "$expected" ]; then
    echo "patch-deps: $url has SHA-256 $actual, expected $expected" >&2
    exit 1
  fi
  mkdir "$tmp/src"
  tar -xzf "$tmp/src.tar.gz" -C "$tmp/src"
  src=$(echo "$tmp"/src/*/"$sub")
  (cd "$src" && patch -p1 --quiet < "$OLDPWD/$patch_file")
  rm -rf "$dest"
  mkdir -p "$dest"
  cp -R "$src/." "$dest/"
  echo "$key" > "$dest/.patch-key"
  rm -rf "$tmp"
  trap - EXIT
  echo "staged $dest ($key)"
}

[ "$rev" = "$gpui_kit_rev" ] || {
  echo "patch-deps: crates/babysit-app/Cargo.toml pins gpui-kit $rev, but the SHA-256 in scripts/patch-deps.sh is for $gpui_kit_rev; update gpui_kit_rev and gpui_kit_sha256" >&2
  exit 1
}

stage gpui-component-macros \
  "https://codeload.github.com/longbridge/gpui-kit/tar.gz/$rev" \
  "$gpui_kit_sha256" \
  crates/component-macros
