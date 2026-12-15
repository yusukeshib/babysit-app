#!/bin/bash
# Builds the distributable babysit DMG for Apple silicon:
# build -> bundle -> sign (Developer ID, hardened runtime) -> DMG -> sign
# -> notarize -> staple -> Gatekeeper check.
#
#   scripts/release.sh              # signed and notarized (CI on main)
#   scripts/release.sh --unsigned   # local check: ad-hoc app, unsigned DMG
#   scripts/release.sh --check      # only check that the credentials are set
#
# Output: target/release/dist/babysit-app-<version>-arm64.dmg (with
# "-unsigned" before ".dmg" in --unsigned mode). When GITHUB_OUTPUT is set,
# the path is also written there as `dmg`.
#
# Version: BABYSIT_APP_VERSION (CFBundleShortVersionString) and
# BABYSIT_APP_BUILD_NUMBER (CFBundleVersion). Without them: 0.1.<N> and <N>,
# N = `git rev-list --count HEAD`.
#
# Signing, one of:
#   MACOS_CERTIFICATE (base64 .p12 with the "Developer ID Application"
#   identity) and MACOS_CERTIFICATE_PASSWORD: imported into a temporary
#   keychain that is deleted on exit.
#   BABYSIT_APP_SIGN_IDENTITY: an identity already in your keychains (name or
#   SHA-1), for local use.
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

usage() { echo "usage: scripts/release.sh [--unsigned | --check]"; }
die() { echo "release: error: $*" >&2; exit 1; }
step() { echo "==> $*"; }

mode=signed
case "${1:-}" in
  "") ;;
  --unsigned) mode=unsigned ;;
  --check) mode=check ;;
  -h | --help) usage; exit 0 ;;
  *) usage >&2; exit 2 ;;
esac

team_id=${BABYSIT_APP_TEAM_ID:-4TZUUASNPN}

# --- Credentials (checked before the long build) ----------------------------

set_() { [ -n "${!1:-}" ]; }

notary=""
check_credentials() {
  local missing=""
  if ! set_ BABYSIT_APP_SIGN_IDENTITY; then
    set_ MACOS_CERTIFICATE || missing="$missing MACOS_CERTIFICATE"
    set_ MACOS_CERTIFICATE_PASSWORD || missing="$missing MACOS_CERTIFICATE_PASSWORD"
  fi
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

if [ "$mode" != unsigned ]; then
  check_credentials
fi
[ "$mode" = check ] && exit 0

[ "$(uname -s)" = Darwin ] || die "macOS only"
[ "$(uname -m)" = arm64 ] || die "the release is arm64 only; run on Apple silicon"

if ! set_ BABYSIT_APP_VERSION; then
  n=$(git rev-list --count HEAD)
  BABYSIT_APP_VERSION=0.1.$n
  BABYSIT_APP_BUILD_NUMBER=${BABYSIT_APP_BUILD_NUMBER:-$n}
fi
BABYSIT_APP_BUILD_NUMBER=${BABYSIT_APP_BUILD_NUMBER:-$BABYSIT_APP_VERSION}
export BABYSIT_APP_VERSION BABYSIT_APP_BUILD_NUMBER
version=$BABYSIT_APP_VERSION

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

# --- Signing identity ---------------------------------------------------------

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

# --- Build and bundle ---------------------------------------------------------

if [ "$mode" = signed ]; then
  setup_identity
fi

step "Building Babysit.app $version ($BABYSIT_APP_BUILD_NUMBER)"
scripts/bundle.sh
app=target/release/bundle/Babysit.app
grep -qw arm64 <<<"$(lipo -archs "$app/Contents/MacOS/babysit-app")" ||
  die "$app is not an arm64 binary"

if [ "$mode" = signed ]; then
  # Hardened runtime, no entitlements: Metal compiles GPUI's shaders in
  # Apple's own compiler service, and the app needs no JIT, unsigned
  # executable memory, DYLD variables or third-party libraries.
  step "Signing Babysit.app (Developer ID, hardened runtime)"
  codesign --force --options runtime --timestamp --sign "$identity" "$app"
  codesign --verify --deep --strict --verbose=2 "$app"
  details=$(codesign --display --verbose=2 "$app" 2>&1)
  grep -q '^Authority=Developer ID Application:' <<<"$details" ||
    die "Babysit.app is not signed with a Developer ID Application identity"
  grep -q "^TeamIdentifier=$team_id\$" <<<"$details" ||
    die "Babysit.app is not signed by team $team_id"
  grep -q 'flags=.*runtime' <<<"$details" ||
    die "Babysit.app lacks the hardened runtime"
fi

# --- DMG ----------------------------------------------------------------------

dist=target/release/dist
mkdir -p "$dist"
if [ "$mode" = signed ]; then
  dmg="$dist/babysit-app-$version-arm64.dmg"
else
  dmg="$dist/babysit-app-$version-arm64-unsigned.dmg"
fi
rm -f "$dmg"

step "Creating $dmg"
stage="$work/dmg"
mkdir -p "$stage"
ditto "$app" "$stage/Babysit.app"
ln -s /Applications "$stage/Applications"
# hdiutil sometimes fails with "Resource busy" on CI machines; retry.
for attempt in 1 2 3; do
  if hdiutil create -volname Babysit -srcfolder "$stage" -fs HFS+ \
    -format UDZO -ov "$dmg"; then
    break
  fi
  [ "$attempt" = 3 ] && die "hdiutil create failed"
  sleep 5
done
hdiutil verify -quiet "$dmg"

if [ "$mode" = unsigned ]; then
  echo "built $dmg"
  echo "UNSIGNED: ad-hoc app, unsigned DMG, not notarized. For local checks" \
    "only; Gatekeeper blocks it on other Macs."
  [ -n "${GITHUB_OUTPUT:-}" ] && echo "dmg=$dmg" >> "$GITHUB_OUTPUT"
  exit 0
fi

step "Signing the DMG"
codesign --force --timestamp --sign "$identity" "$dmg"
codesign --verify --strict --verbose=2 "$dmg"

# --- Notarize and staple ------------------------------------------------------

# The DMG is the one thing notarized: Apple's ticket covers the DMG and the
# signed app inside it. The ticket is stapled to the DMG, so the download
# opens offline; the app copied out of it is checked online on first launch.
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

step "Notarizing the DMG (waits for Apple)"
xcrun notarytool submit "$dmg" "${notary_auth[@]}" --wait --timeout 1h \
  --output-format plist > "$work/notary.plist" || true
status=$(/usr/libexec/PlistBuddy -c 'Print :status' "$work/notary.plist" 2>/dev/null) ||
  die "notarytool submit failed (see its output above)"
submission=$(/usr/libexec/PlistBuddy -c 'Print :id' "$work/notary.plist" 2>/dev/null || true)
echo "notarization $submission: $status"
if [ "$status" != Accepted ]; then
  [ -n "$submission" ] && xcrun notarytool log "$submission" "${notary_auth[@]}" >&2 || true
  die "notarization was not accepted ($status)"
fi

step "Stapling the ticket to the DMG"
xcrun stapler staple "$dmg"
xcrun stapler validate "$dmg"

step "Gatekeeper checks"
spctl --assess --type open --context context:primary-signature -vv "$dmg"
spctl --assess --type execute -vv "$app"

echo "built $dmg (signed, notarized, stapled)"
[ -n "${GITHUB_OUTPUT:-}" ] && echo "dmg=$dmg" >> "$GITHUB_OUTPUT"
exit 0
