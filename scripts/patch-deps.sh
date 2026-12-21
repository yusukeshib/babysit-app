#!/bin/sh
# Stages patched dependency sources under vendor/<name>/ (gitignored).
# The committed patch series in patches/<name>/NNNN-*.patch are the source of
# truth; Cargo.toml's [patch] sections point at the staged trees. Run before
# cargo (CI does). The changes are kept here, locally; they are not upstreamed.
#
# Each staged tree is a git repository: one base commit holding the pinned
# upstream source, then one commit per patch (applied with `git am`). To change
# a patch, commit in vendor/<name>/ and run scripts/export-patches.sh <name>,
# which rewrites patches/<name>/ from the commits after the base.
#
# - gpui-kit: the whole GPUI Kit workspace at the revision pinned in
#   crates/babysit-app/Cargo.toml (codeload tarball).
# - gpui: GPUI from crates.io.
# - gpui_platform_macos: GPUI's macOS platform crate from crates.io.
# - gpui_platform_ios: GPUI's iOS platform crate from crates.io.
#
# Every download is checked against the SHA-256 pinned below before it is
# unpacked. After changing the gpui-kit rev, set gpui_kit_rev to it and run
# the script: it stops with the new tarball's SHA-256, which goes into
# gpui_kit_sha256 once you trust that revision. Then rebase the series.
set -eu
cd "$(dirname "$0")/.."
root=$PWD

rev=$(sed -n 's/^gpui-kit = .*rev = "\([0-9a-f]*\)".*/\1/p' crates/babysit-app/Cargo.toml)
[ -n "$rev" ] || { echo "patch-deps: no gpui-kit rev in crates/babysit-app/Cargo.toml" >&2; exit 1; }

# Pinned sources and the SHA-256 of their archives.
gpui_kit_rev=38686fcff7d9c1224bfe327c2cf4c4c9d9bd337f
gpui_kit_sha256=360c70ed3667f8cf3c311e4457d07e622493a64a551f88028f4f7fbe4b551496
gpui_version=0.3.0
gpui_sha256=92c8921628e3982138048a3f759d156040a440ca299c99977a8472e4c311035c
gpui_platform_macos_version=0.3.0
gpui_platform_macos_sha256=c824aeadb7d718d6407c7cb61912844a89e948085419446b641af737657d3afd
gpui_platform_ios_version=0.3.0
gpui_platform_ios_sha256=68f752d40996a598e51779e512495de347f1e7320c496da2e203b7fc663e5bfd

sha256() { # file
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | cut -d' ' -f1
  else
    shasum -a 256 "$1" | cut -d' ' -f1
  fi
}

git_q() { # quiet git with a fixed identity, so staging never needs a config
  git -c user.name=patch-deps -c user.email=patch-deps@localhost \
    -c commit.gpgsign=false -c core.autocrlf=false "$@"
}

stage() { # name, archive URL, its SHA-256, version label
  name=$1 url=$2 expected=$3 version=$4
  series="patches/$name"
  dest="vendor/$name"
  sum=$(cat "$series"/*.patch 2>/dev/null | { shasum 2>/dev/null || sha1sum; } | cut -c1-12)
  key="$version-$sum"
  if [ "$(cat "$dest/.git/patch-key" 2>/dev/null)" = "$key" ]; then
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
  rm -rf "$dest"
  mkdir -p "$(dirname "$dest")"
  mv "$tmp"/src/* "$dest"
  rm -rf "$tmp"
  trap - EXIT
  (
    cd "$dest"
    git_q init -q
    git_q add -A -f
    git_q commit -q -m "$name $version (upstream)"
    git_q tag base
    for p in "$root/$series"/*.patch; do
      [ -e "$p" ] || continue
      git_q am -q --keep-cr "$p" || {
        echo "patch-deps: $p does not apply to $name $version; fix it in $dest (git am --continue) and export" >&2
        exit 1
      }
    done
    echo "$key" > .git/patch-key
  )
  echo "staged $dest ($key)"
}

[ "$rev" = "$gpui_kit_rev" ] || {
  echo "patch-deps: crates/babysit-app/Cargo.toml pins gpui-kit $rev, but the SHA-256 in scripts/patch-deps.sh is for $gpui_kit_rev; update gpui_kit_rev and gpui_kit_sha256" >&2
  exit 1
}

stage gpui-kit \
  "https://codeload.github.com/longbridge/gpui-kit/tar.gz/$rev" \
  "$gpui_kit_sha256" "$rev"
stage gpui \
  "https://static.crates.io/crates/gpui/gpui-$gpui_version.crate" \
  "$gpui_sha256" "$gpui_version"
stage gpui_platform_macos \
  "https://static.crates.io/crates/gpui_platform_macos/gpui_platform_macos-$gpui_platform_macos_version.crate" \
  "$gpui_platform_macos_sha256" "$gpui_platform_macos_version"
stage gpui_platform_ios \
  "https://static.crates.io/crates/gpui_platform_ios/gpui_platform_ios-$gpui_platform_ios_version.crate" \
  "$gpui_platform_ios_sha256" "$gpui_platform_ios_version"
