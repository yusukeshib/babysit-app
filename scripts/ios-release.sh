#!/bin/bash
# Builds the iOS app for the App Store and uploads it to TestFlight:
# build (unsigned) -> sign (Apple Distribution, App Store profile) -> .ipa ->
# upload to App Store Connect.
#
#   scripts/ios-release.sh              # all of it
#   scripts/ios-release.sh --build      # only build the unsigned Babysit.app
#   scripts/ios-release.sh --upload     # sign, pack and upload what --build made
#   scripts/ios-release.sh --check      # only check that the credentials are set
#
# As in scripts/release.sh, the build runs third-party code (cargo build
# scripts and proc macros), so it never sees the secrets: --build reads
# none, and CI runs --upload in a job of its own, on another runner, the
# only one that gets them. Without an option, the build runs with those
# variables removed from its environment and before the identity is
# imported.
#
# --build leaves the app in target/ios/appstore/Babysit.app (see
# scripts/ios-bundle.sh appstore-build); --upload packs
# target/ios/babysit.ipa from it and uploads that.
#
# Version: BABYSIT_APP_VERSION (CFBundleShortVersionString) and
# BABYSIT_APP_BUILD_NUMBER (CFBundleVersion). Without them: the Cargo.toml
# workspace version and `git rev-list --count HEAD`, as the Mac release. --upload checks that
# the app has them. App Store Connect takes each version and build number
# once.
#
# Credentials (all required for --upload):
#   IOS_CERTIFICATE (base64 .p12 with the "Apple Distribution" identity) and
#   IOS_CERTIFICATE_PASSWORD: imported into a temporary keychain that is
#   deleted on exit.
#   IOS_PROVISIONING_PROFILE: base64 of an App Store provisioning profile
#   for dev.yusukeshib.babysit.ios.
#   APPLE_API_KEY (base64 .p8), APPLE_API_KEY_ID, APPLE_API_ISSUER_ID: an App
#   Store Connect API key that may upload builds (the one notarization uses
#   will do if its role allows uploads).
#
# Secret values are never printed. IOS_CERTIFICATE_PASSWORD is a command
# line argument while `security import` runs (it takes the password no
# other way), where other processes on the machine can read it (`ps`).
set -euo pipefail
cd "$(dirname "$0")/.."

usage() { echo "usage: scripts/ios-release.sh [--build | --upload | --check]"; }
die() { echo "ios-release: error: $*" >&2; exit 1; }
step() { echo "==> $*"; }

build=false upload=false check=false
case "${1:-}" in
  "") build=true upload=true ;;
  --build) build=true ;;
  --upload) upload=true ;;
  --check) check=true ;;
  -h | --help) usage; exit 0 ;;
  *) usage >&2; exit 2 ;;
esac

team_id=${BABYSIT_APP_TEAM_ID:-4TZUUASNPN}

# Every variable that carries a secret.
secret_vars=(IOS_CERTIFICATE IOS_CERTIFICATE_PASSWORD IOS_PROVISIONING_PROFILE
  APPLE_API_KEY APPLE_API_KEY_ID APPLE_API_ISSUER_ID)

set_() { [ -n "${!1:-}" ]; }

check_credentials() {
  local missing="" v
  for v in "${secret_vars[@]}"; do
    set_ "$v" || missing="$missing $v"
  done
  if [ -n "$missing" ]; then
    echo "ios-release: error: TestFlight credentials are not set:" >&2
    echo "  missing:$missing" >&2
    echo "  See the header of scripts/ios-release.sh." >&2
    exit 1
  fi
  echo "credentials: IOS_CERTIFICATE, IOS_PROVISIONING_PROFILE, App Store Connect API key"
}

if $upload || $check; then
  check_credentials
fi
$check && exit 0

[ "$(uname -s)" = Darwin ] || die "macOS only"

if ! set_ BABYSIT_APP_VERSION; then
  BABYSIT_APP_VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
  BABYSIT_APP_BUILD_NUMBER=${BABYSIT_APP_BUILD_NUMBER:-$(git rev-list --count HEAD)}
fi
set_ BABYSIT_APP_BUILD_NUMBER || die "BABYSIT_APP_VERSION is set without BABYSIT_APP_BUILD_NUMBER"
export BABYSIT_APP_VERSION BABYSIT_APP_BUILD_NUMBER
version=$BABYSIT_APP_VERSION
app=target/ios/appstore/Babysit.app

work=$(mktemp -d)
keychain=""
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

if $build; then
  step "Building Babysit.app (iOS) $version ($BABYSIT_APP_BUILD_NUMBER)"
  unset_secrets=()
  for v in "${secret_vars[@]}"; do unset_secrets+=(-u "$v"); done
  env "${unset_secrets[@]}" scripts/ios-bundle.sh appstore-build
fi

[ -f "$app/Info.plist" ] || die "$app does not exist; build it first (scripts/ios-release.sh --build)"
plist_value() { /usr/libexec/PlistBuddy -c "Print :$1" "$app/Info.plist"; }
[ "$(plist_value CFBundleShortVersionString)" = "$version" ] &&
  [ "$(plist_value CFBundleVersion)" = "$BABYSIT_APP_BUILD_NUMBER" ] ||
  die "$app is not version $version ($BABYSIT_APP_BUILD_NUMBER); build it again with the same BABYSIT_APP_VERSION and BABYSIT_APP_BUILD_NUMBER"

if ! $upload; then
  echo "built $app $version ($BABYSIT_APP_BUILD_NUMBER), not signed"
  exit 0
fi

# --- Signing identity and profile ---------------------------------------------

step "Importing the Apple Distribution certificate into a temporary keychain"
original_keychains=$(security list-keychains -d user | tr '\n' ' ')
keychain="$work/babysit-ios-signing.keychain-db"
keychain_password=$(openssl rand -hex 24)
security create-keychain -p "$keychain_password" "$keychain"
security set-keychain-settings -lut 21600 "$keychain"
security unlock-keychain -p "$keychain_password" "$keychain"
(umask 077 && printf '%s' "$IOS_CERTIFICATE" | base64 --decode > "$work/cert.p12") ||
  die "IOS_CERTIFICATE is not valid base64"
security import "$work/cert.p12" -k "$keychain" -f pkcs12 \
  -P "$IOS_CERTIFICATE_PASSWORD" -T /usr/bin/codesign >/dev/null ||
  die "could not import IOS_CERTIFICATE (wrong IOS_CERTIFICATE_PASSWORD?)"
rm -f "$work/cert.p12"
# The WWDR intermediate, in case the .p12 lacks it and the machine does not
# have it (codesign then cannot build the chain).
if curl -fsSL -o "$work/AppleWWDRCAG3.cer" \
  https://www.apple.com/certificateauthority/AppleWWDRCAG3.cer; then
  security import "$work/AppleWWDRCAG3.cer" -k "$keychain" >/dev/null 2>&1 || true
else
  echo "warning: could not download the Apple WWDR G3 intermediate" >&2
fi
security set-key-partition-list -S apple-tool:,apple:,codesign: -s \
  -k "$keychain_password" "$keychain" >/dev/null
eval "security list-keychains -d user -s \"\$keychain\" $original_keychains"
identity=$(security find-identity -v -p codesigning "$keychain" |
  awk -v team="($team_id)" 'index($0, "\"Apple Distribution:") && index($0, team) { print $2; exit }')
[ -n "$identity" ] ||
  die "IOS_CERTIFICATE has no valid \"Apple Distribution: ... ($team_id)\" identity"

profile="$work/appstore.mobileprovision"
(umask 077 && printf '%s' "$IOS_PROVISIONING_PROFILE" | base64 --decode > "$profile") ||
  die "IOS_PROVISIONING_PROFILE is not valid base64"
security cms -D -i "$profile" > "$work/profile.plist" ||
  die "IOS_PROVISIONING_PROFILE is not a provisioning profile"
# An App Store profile lists no devices and does not allow debugging.
if /usr/libexec/PlistBuddy -c 'Print :ProvisionedDevices' "$work/profile.plist" >/dev/null 2>&1 ||
  [ "$(/usr/libexec/PlistBuddy -c 'Print :Entitlements:get-task-allow' "$work/profile.plist" 2>/dev/null)" = true ]; then
  die "IOS_PROVISIONING_PROFILE is not an App Store distribution profile"
fi

# --- Sign and pack --------------------------------------------------------------

step "Signing Babysit.app (Apple Distribution) and packing the .ipa"
scripts/ios-bundle.sh appstore-sign "$identity" "$profile"
codesign --verify --strict --verbose=2 "$app"
ipa=target/ios/babysit.ipa

# --- Upload -------------------------------------------------------------------

# altool finds the key as AuthKey_<id>.p8 in API_PRIVATE_KEYS_DIR.
mkdir -m 700 "$work/keys"
(umask 077 && printf '%s' "$APPLE_API_KEY" | base64 --decode > "$work/keys/AuthKey_$APPLE_API_KEY_ID.p8") ||
  die "APPLE_API_KEY is not valid base64"
step "Uploading $ipa $version ($BABYSIT_APP_BUILD_NUMBER) to App Store Connect"
API_PRIVATE_KEYS_DIR="$work/keys" xcrun altool --upload-app -t ios -f "$ipa" \
  --apiKey "$APPLE_API_KEY_ID" --apiIssuer "$APPLE_API_ISSUER_ID" ||
  die "the upload failed (see altool's output above)"

echo "uploaded $ipa $version ($BABYSIT_APP_BUILD_NUMBER); TestFlight lists it once App Store Connect has processed it"
