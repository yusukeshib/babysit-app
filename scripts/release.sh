#!/bin/bash
# Builds the distributable babysit DMG for Apple silicon:
# build -> bundle -> sign the app (Developer ID, hardened runtime) ->
# notarize the app -> staple it -> DMG -> sign the DMG -> notarize the DMG
# -> staple it -> Gatekeeper check.
#
#   scripts/release.sh              # all of it, signed and notarized
#   scripts/release.sh --build      # only build and bundle Babysit.app
#   scripts/release.sh --sign       # sign, notarize and staple what --build made
#   scripts/release.sh --unsigned   # local check: ad-hoc app, unsigned DMG
#   scripts/release.sh --check      # only check that the credentials are set
#
# The build runs third-party code (cargo build scripts and proc macros), so
# it never sees the signing and notarization secrets: --build reads none,
# and CI runs --sign in a job of its own, on another runner, the only one
# that gets them. Without an option, the build
# runs with those variables removed from its environment and before the
# signing identity is imported.
#
# Both the app and the DMG are notarized and get their tickets stapled: the
# DMG so the download opens offline, the app so it passes Gatekeeper offline
# once copied out of the DMG (the updater checks a copy with spctl before
# offering it).
#
# Output: target/release/dist/babysit-app-<version>-arm64.dmg (with
# "-unsigned" before ".dmg" in --unsigned mode). When GITHUB_OUTPUT is set,
# the path is also written there as `dmg`. --build leaves the app in
# target/release/bundle/Babysit.app, where --sign takes it.
#
# Version: BABYSIT_APP_VERSION (CFBundleShortVersionString) and
# BABYSIT_APP_BUILD_NUMBER (CFBundleVersion). Without them: the Cargo.toml
# workspace version and `git rev-list --count HEAD`. --sign checks that the bundle has them.
#
# Signing, one of:
#   MACOS_CERTIFICATE (base64 .p12 with the "Developer ID Application"
#   identity) and MACOS_CERTIFICATE_PASSWORD: imported into a temporary
#   keychain that is deleted on exit.
#   BABYSIT_APP_SIGN_IDENTITY: an identity already in your keychains (name or
#   SHA-1), for local use.
# iCloud (the copy of the plugins):
#   MACOS_PROVISIONING_PROFILE: base64 of a Developer ID provisioning profile
#   for the app with iCloud key-value storage.
# Notarization, one of:
#   APPLE_API_KEY (base64 .p8), APPLE_API_KEY_ID, APPLE_API_ISSUER_ID
#   (App Store Connect API key; preferred).
#   APPLE_ID, APPLE_APP_PASSWORD (app-specific password), APPLE_TEAM_ID:
#   stored as a notarytool profile in a temporary keychain that is deleted
#   on exit.
#
# Secret values are never printed. The API key and the certificate go
# through files that only this user can read, but two secrets are command
# line arguments for a moment, where other processes on the machine can
# read them (`ps`): MACOS_CERTIFICATE_PASSWORD while `security import` runs
# (it takes the password no other way), and APPLE_APP_PASSWORD while
# `notarytool store-credentials` stores it. The long `notarytool submit`
# reads the stored profile instead.
set -euo pipefail
cd "$(dirname "$0")/.."

usage() { echo "usage: scripts/release.sh [--build | --sign | --unsigned | --check]"; }
die() { echo "release: error: $*" >&2; exit 1; }
step() { echo "==> $*"; }

# What runs: build (build and bundle), sign (sign, notarize and staple the
# app and the DMG), unsigned_dmg (an unsigned DMG), check (only the
# credentials).
build=false sign=false unsigned_dmg=false check=false
case "${1:-}" in
  "") build=true sign=true ;;
  --build) build=true ;;
  --sign) sign=true ;;
  --unsigned) build=true unsigned_dmg=true ;;
  --check) check=true ;;
  -h | --help) usage; exit 0 ;;
  *) usage >&2; exit 2 ;;
esac

team_id=${BABYSIT_APP_TEAM_ID:-4TZUUASNPN}

# Every variable that carries a signing or notarization secret.
secret_vars=(MACOS_CERTIFICATE MACOS_CERTIFICATE_PASSWORD MACOS_PROVISIONING_PROFILE
  APPLE_API_KEY APPLE_API_KEY_ID APPLE_API_ISSUER_ID
  APPLE_ID APPLE_APP_PASSWORD APPLE_TEAM_ID)

# --- Credentials (checked before the long build) ----------------------------

set_() { [ -n "${!1:-}" ]; }

notary=""
check_credentials() {
  local missing=""
  if ! set_ BABYSIT_APP_SIGN_IDENTITY; then
    set_ MACOS_CERTIFICATE || missing="$missing MACOS_CERTIFICATE"
    set_ MACOS_CERTIFICATE_PASSWORD || missing="$missing MACOS_CERTIFICATE_PASSWORD"
  fi
  set_ MACOS_PROVISIONING_PROFILE || missing="$missing MACOS_PROVISIONING_PROFILE"
  if set_ APPLE_API_KEY || set_ APPLE_API_KEY_ID || set_ APPLE_API_ISSUER_ID; then
    notary=api
    for v in APPLE_API_KEY APPLE_API_KEY_ID APPLE_API_ISSUER_ID; do
      set_ "$v" || missing="$missing $v"
    done
  elif set_ APPLE_ID || set_ APPLE_APP_PASSWORD || set_ APPLE_TEAM_ID; then
    notary=apple-id
    for v in APPLE_ID APPLE_APP_PASSWORD APPLE_TEAM_ID; do
      set_ "$v" || missing="$missing $v"
    done
  else
    missing="$missing (APPLE_API_KEY APPLE_API_KEY_ID APPLE_API_ISSUER_ID)"
    missing="$missing or (APPLE_ID APPLE_APP_PASSWORD APPLE_TEAM_ID)"
  fi
  if [ -n "$missing" ]; then
    echo "release: error: signing/notarization credentials are not set:" >&2
    echo "  missing:$missing" >&2
    echo "  A signed release needs a Developer ID Application certificate and" >&2
    echo "  notarization credentials (see the header of scripts/release.sh)." >&2
    echo "  For a local, unsigned DMG run: scripts/release.sh --unsigned" >&2
    exit 1
  fi
  echo "credentials: signing $(set_ BABYSIT_APP_SIGN_IDENTITY && echo BABYSIT_APP_SIGN_IDENTITY || echo MACOS_CERTIFICATE), notarization $notary"
}

if $sign || $check; then
  check_credentials
fi
$check && exit 0

[ "$(uname -s)" = Darwin ] || die "macOS only"
[ "$(uname -m)" = arm64 ] || die "the release is arm64 only; run on Apple silicon"

if ! set_ BABYSIT_APP_VERSION; then
  BABYSIT_APP_VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
  BABYSIT_APP_BUILD_NUMBER=${BABYSIT_APP_BUILD_NUMBER:-$(git rev-list --count HEAD)}
fi
BABYSIT_APP_BUILD_NUMBER=${BABYSIT_APP_BUILD_NUMBER:-$BABYSIT_APP_VERSION}
export BABYSIT_APP_VERSION BABYSIT_APP_BUILD_NUMBER
version=$BABYSIT_APP_VERSION
app=target/release/bundle/Babysit.app

work=$(mktemp -d)
keychain=""
keychain_password=""
original_keychains=""
# shellcheck disable=SC2329 # invoked by the EXIT trap
cleanup() {
  if [ -n "$keychain" ]; then
    eval "security list-keychains -d user -s $original_keychains" || true
    security delete-keychain "$keychain" 2>/dev/null || true
  fi
  rm -rf "$work"
}
trap cleanup EXIT

# --- Build and bundle ---------------------------------------------------------

if $build; then
  step "Building Babysit.app $version ($BABYSIT_APP_BUILD_NUMBER)"
  # Without the secrets: cargo runs build scripts and proc macros of every
  # dependency.
  unset_secrets=()
  for v in "${secret_vars[@]}"; do unset_secrets+=(-u "$v"); done
  env "${unset_secrets[@]}" scripts/bundle.sh
fi

[ -d "$app" ] || die "$app does not exist; build it first (scripts/release.sh --build)"
grep -qw arm64 <<<"$(lipo -archs "$app/Contents/MacOS/babysit-app")" ||
  die "$app is not an arm64 binary"
plist_value() { /usr/libexec/PlistBuddy -c "Print :$1" "$app/Contents/Info.plist"; }
[ "$(plist_value CFBundleShortVersionString)" = "$version" ] &&
  [ "$(plist_value CFBundleVersion)" = "$BABYSIT_APP_BUILD_NUMBER" ] ||
  die "$app is not version $version ($BABYSIT_APP_BUILD_NUMBER); build it again with the same BABYSIT_APP_VERSION and BABYSIT_APP_BUILD_NUMBER"

if ! $sign && ! $unsigned_dmg; then
  echo "built $app $version ($BABYSIT_APP_BUILD_NUMBER), not signed"
  exit 0
fi

# --- DMG ----------------------------------------------------------------------

dist=target/release/dist
mkdir -p "$dist"
if $sign; then
  dmg="$dist/babysit-app-$version-arm64.dmg"
else
  dmg="$dist/babysit-app-$version-arm64-unsigned.dmg"
fi

# Packs the app into $dmg with an /Applications link.
make_dmg() {
  rm -f "$dmg"
  step "Creating $dmg"
  local stage="$work/dmg"
  rm -rf "$stage"
  mkdir -p "$stage"
  ditto "$app" "$stage/Babysit.app"
  ln -s /Applications "$stage/Applications"
  # hdiutil sometimes fails with "Resource busy" on CI machines; retry.
  local attempt
  for attempt in 1 2 3; do
    if hdiutil create -volname Babysit -srcfolder "$stage" -fs HFS+ \
      -format UDZO -ov "$dmg"; then
      break
    fi
    [ "$attempt" = 3 ] && die "hdiutil create failed"
    sleep 5
  done
  hdiutil verify -quiet "$dmg"
}

if $unsigned_dmg; then
  make_dmg
  echo "built $dmg"
  echo "UNSIGNED: ad-hoc app, unsigned DMG, not notarized. For local checks" \
    "only; Gatekeeper blocks it on other Macs."
  [ -n "${GITHUB_OUTPUT:-}" ] && echo "dmg=$dmg" >> "$GITHUB_OUTPUT"
  exit 0
fi

# --- Signing identity ---------------------------------------------------------

# The temporary keychain (with a random password) for the imported
# certificate and the notarization profile; created once, deleted on exit.
create_keychain() {
  [ -n "$keychain" ] && return
  original_keychains=$(security list-keychains -d user | tr '\n' ' ')
  keychain="$work/babysit-app-signing.keychain-db"
  keychain_password=$(openssl rand -hex 24)
  security create-keychain -p "$keychain_password" "$keychain"
  security set-keychain-settings -lut 21600 "$keychain"
  security unlock-keychain -p "$keychain_password" "$keychain"
}

identity=""
setup_identity() {
  if set_ BABYSIT_APP_SIGN_IDENTITY; then
    identity=$BABYSIT_APP_SIGN_IDENTITY
    return
  fi
  step "Importing the Developer ID certificate into a temporary keychain"
  create_keychain
  (umask 077 && printf '%s' "$MACOS_CERTIFICATE" | base64 --decode > "$work/cert.p12") ||
    die "MACOS_CERTIFICATE is not valid base64"
  security import "$work/cert.p12" -k "$keychain" -f pkcs12 \
    -P "$MACOS_CERTIFICATE_PASSWORD" -T /usr/bin/codesign >/dev/null ||
    die "could not import MACOS_CERTIFICATE (wrong MACOS_CERTIFICATE_PASSWORD?)"
  rm -f "$work/cert.p12"
  # The Developer ID intermediate, in case the .p12 lacks it and the machine
  # does not have it (codesign then cannot build the chain).
  if curl -fsSL -o "$work/DeveloperIDG2CA.cer" \
    https://www.apple.com/certificateauthority/DeveloperIDG2CA.cer; then
    security import "$work/DeveloperIDG2CA.cer" -k "$keychain" >/dev/null 2>&1 || true
  else
    echo "warning: could not download the Developer ID G2 intermediate" >&2
  fi
  security set-key-partition-list -S apple-tool:,apple:,codesign: -s \
    -k "$keychain_password" "$keychain" >/dev/null
  eval "security list-keychains -d user -s \"\$keychain\" $original_keychains"
  identity=$(security find-identity -v -p codesigning "$keychain" |
    awk -v team="($team_id)" 'index($0, "\"Developer ID Application:") && index($0, team) { print $2; exit }')
  [ -n "$identity" ] ||
    die "MACOS_CERTIFICATE has no valid \"Developer ID Application: ... ($team_id)\" identity"
}

setup_identity

# --- Sign the app -------------------------------------------------------------

# The one entitlement is iCloud's key-value store, shared with the iOS app;
# the embedded profile allows it. None for the hardened runtime: Metal compiles GPUI's shaders in
# Apple's own compiler service, and the app needs no JIT, unsigned
# executable memory, DYLD variables or third-party libraries.
step "Signing Babysit.app (Developer ID, hardened runtime)"
profile="$app/Contents/embedded.provisionprofile"
printf '%s' "$MACOS_PROVISIONING_PROFILE" | base64 --decode > "$profile" ||
  die "MACOS_PROVISIONING_PROFILE is not valid base64"
scripts/entitlements.sh mac "$profile" dev.yusukeshib.babysit > "$work/entitlements.plist" ||
  die "MACOS_PROVISIONING_PROFILE does not fit the app"
codesign --force --options runtime --timestamp --sign "$identity" \
  --entitlements "$work/entitlements.plist" "$app"
codesign --verify --deep --strict --verbose=2 "$app"
details=$(codesign --display --verbose=2 "$app" 2>&1)
grep -q '^Authority=Developer ID Application:' <<<"$details" ||
  die "Babysit.app is not signed with a Developer ID Application identity"
grep -q "^TeamIdentifier=$team_id\$" <<<"$details" ||
  die "Babysit.app is not signed by team $team_id"
grep -q 'flags=.*runtime' <<<"$details" ||
  die "Babysit.app lacks the hardened runtime"

# --- Notarization -------------------------------------------------------------

if [ "$notary" = api ]; then
  (umask 077 && printf '%s' "$APPLE_API_KEY" | base64 --decode > "$work/AuthKey.p8") ||
    die "APPLE_API_KEY is not valid base64"
  notary_auth=(--key "$work/AuthKey.p8" --key-id "$APPLE_API_KEY_ID"
    --issuer "$APPLE_API_ISSUER_ID")
else
  # The app-specific password is on a command line only for this short
  # call, not for the whole `submit --wait`.
  step "Storing the notarization credentials in the temporary keychain"
  create_keychain
  xcrun notarytool store-credentials babysit-app --keychain "$keychain" \
    --apple-id "$APPLE_ID" --team-id "$APPLE_TEAM_ID" \
    --password "$APPLE_APP_PASSWORD" >/dev/null ||
    die "could not store the notarization credentials (wrong APPLE_ID, APPLE_TEAM_ID or APPLE_APP_PASSWORD?)"
  notary_auth=(--keychain-profile babysit-app --keychain "$keychain")
fi

# Submits $1 (a zip, DMG or package) for notarization and waits for Apple's
# verdict; $2 names it in the output.
notarize() {
  local file=$1 what=$2 plist="$work/notary-$(basename "$1").plist" status submission
  step "Notarizing $what (waits for Apple)"
  xcrun notarytool submit "$file" "${notary_auth[@]}" --wait --timeout 1h \
    --output-format plist > "$plist" || true
  status=$(/usr/libexec/PlistBuddy -c 'Print :status' "$plist" 2>/dev/null) ||
    die "notarytool submit failed for $what (see its output above)"
  submission=$(/usr/libexec/PlistBuddy -c 'Print :id' "$plist" 2>/dev/null || true)
  echo "notarization of $what $submission: $status"
  if [ "$status" != Accepted ]; then
    [ -n "$submission" ] && xcrun notarytool log "$submission" "${notary_auth[@]}" >&2 || true
    die "notarization of $what was not accepted ($status)"
  fi
}

# The app goes to Apple as a zip (notarytool takes no bare bundle); the
# ticket is then stapled to the app itself, so the copy inside the DMG
# carries it.
ditto -c -k --keepParent "$app" "$work/Babysit.zip"
notarize "$work/Babysit.zip" Babysit.app
rm -f "$work/Babysit.zip"
step "Stapling the ticket to Babysit.app"
xcrun stapler staple "$app"
xcrun stapler validate "$app"

# --- DMG: sign, notarize, staple ----------------------------------------------

make_dmg

step "Signing the DMG"
codesign --force --timestamp --sign "$identity" "$dmg"
codesign --verify --strict --verbose=2 "$dmg"

notarize "$dmg" "the DMG"
step "Stapling the ticket to the DMG"
xcrun stapler staple "$dmg"
xcrun stapler validate "$dmg"

step "Gatekeeper checks"
spctl --assess --type open --context context:primary-signature -vv "$dmg"
spctl --assess --type execute -vv "$app"

echo "built $dmg (signed, notarized, stapled)"
[ -n "${GITHUB_OUTPUT:-}" ] && echo "dmg=$dmg" >> "$GITHUB_OUTPUT"
exit 0
