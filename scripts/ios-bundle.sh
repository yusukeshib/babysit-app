#!/bin/sh
# Builds Babysit.app for iOS.
#
#   scripts/ios-bundle.sh sim                        # simulator, ad-hoc signed
#   scripts/ios-bundle.sh device IDENTITY PROFILE    # an iPhone or iPad
#   scripts/ios-bundle.sh appstore IDENTITY PROFILE  # an .ipa for TestFlight
#
# sim: aarch64-apple-ios-sim; install with
#   xcrun simctl install booted target/ios/sim/Babysit.app
#   xcrun simctl launch booted dev.yusukeshib.babysit.ios
# device: aarch64-apple-ios, signed with IDENTITY (an "Apple Development"
# certificate in the keychain, see `security find-identity -p codesigning`)
# and PROFILE (a .mobileprovision for dev.yusukeshib.babysit.ios that lists
# the device); install with
#   xcrun devicectl device install app --device <id> target/ios/device/Babysit.app
# appstore: an optimized build signed with an "Apple Distribution"
# certificate and an App Store profile, packed as target/ios/babysit.ipa;
# upload it to App Store Connect (TestFlight) with
#   xcrun altool --upload-app -t ios -f target/ios/babysit.ipa \
#     --apiKey KEY_ID --apiIssuer ISSUER_ID
# (the key as ~/.appstoreconnect/private_keys/AuthKey_KEY_ID.p8). Every
# upload needs a new build number: BUILD (default: the UTC time,
# YYYYMMDDHHMM).
#
# Set PROFILE=release for an optimized build (default: debug; appstore is
# always release).
set -eu
cd "$(dirname "$0")/.."

kind=${1:-}
case "$kind" in
  sim) target=aarch64-apple-ios-sim platform=iPhoneSimulator sdk=iphonesimulator ;;
  device | appstore)
    target=aarch64-apple-ios platform=iPhoneOS sdk=iphoneos
    identity=${2:?$kind needs a signing identity}
    profile=${3:?$kind needs a provisioning profile}
    ;;
  *) echo "usage: $0 sim | device IDENTITY PROFILE | appstore IDENTITY PROFILE" >&2; exit 2 ;;
esac

# Xcode, not the Command Line Tools: they have no iOS SDK.
if [ -z "${DEVELOPER_DIR:-}" ] && ! xcrun --sdk iphoneos --show-sdk-path >/dev/null 2>&1; then
  export DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer
fi
export IPHONEOS_DEPLOYMENT_TARGET=15.0

build_profile=${PROFILE:-debug}
[ "$kind" = appstore ] && build_profile=release
flag=
[ "$build_profile" = release ] && flag=--release
scripts/patch-deps.sh >/dev/null
cargo build -p babysit-app --target "$target" $flag

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
build=$(echo "$version" | awk -F. '{print $NF}')
[ "$kind" = appstore ] && build=${BUILD:-$(date -u +%Y%m%d%H%M)}
app=target/ios/$kind/Babysit.app
rm -rf "$app"
mkdir -p "$app"
cp "target/$target/$build_profile/babysit-app" "$app/babysit-app"
sed -e "s/@VERSION@/$version/" -e "s/@BUILD@/$build/" -e "s/@PLATFORM@/$platform/" \
  ios/Info.plist > "$app/Info.plist"

# The app icon, icon/AppIcon.icon (shared with macOS), compiled into
# Assets.car (Xcode 26 or later), and the icon keys it adds to Info.plist.
# actool exits 0 even when it fails and does not find a relative .icon
# path, hence the absolute paths and the check of what it wrote.
icon_plist=$(mktemp)
trap 'rm -f "$icon_plist"' EXIT
xcrun actool "$PWD/icon/AppIcon.icon" --compile "$PWD/$app" --platform "$sdk" \
  --minimum-deployment-target "$IPHONEOS_DEPLOYMENT_TARGET" \
  --target-device iphone --target-device ipad --app-icon AppIcon \
  --output-partial-info-plist "$icon_plist" >/dev/null
[ -f "$app/Assets.car" ] || { echo "actool did not compile icon/AppIcon.icon" >&2; exit 1; }
/usr/libexec/PlistBuddy -c "Merge $icon_plist" "$app/Info.plist" >/dev/null

if [ "$kind" = appstore ]; then
  # What Xcode records about the build; App Store Connect checks them.
  sdk_version=$(xcrun --sdk "$sdk" --show-sdk-version)
  sdk_build=$(xcrun --sdk "$sdk" --show-sdk-build-version)
  # DTXcode is the version as Xcode writes it in its own Info.plist: two
  # digits of major, one of minor, one of patch (Xcode 27.3 -> 2730, 16.0.1
  # -> 1601).
  xcode=$(xcodebuild -version | awk 'NR==1 {split($2, v, "."); printf "%02d%d%d", v[1], v[2], v[3]}')
  xcode_build=$(xcodebuild -version | awk 'NR==2 {print $3}')
  for kv in "DTPlatformName string $sdk" "DTPlatformVersion string $sdk_version" \
    "DTSDKName string $sdk$sdk_version" "DTSDKBuild string $sdk_build" \
    "DTPlatformBuild string $sdk_build" "DTXcode string $xcode" \
    "DTXcodeBuild string $xcode_build" "DTCompiler string com.apple.compilers.llvm.clang.1_0" \
    "BuildMachineOSBuild string $(sw_vers -buildVersion)"; do
    set -- $kv
    /usr/libexec/PlistBuddy -c "Add :$1 $2 $3" "$app/Info.plist"
  done
  # Debug symbols stay out of the download.
  strip -x "$app/babysit-app"
fi
plutil -lint "$app/Info.plist" >/dev/null

if [ "$kind" = sim ]; then
  codesign --force --sign - "$app"
else
  cp "$profile" "$app/embedded.mobileprovision"
  entitlements=$(mktemp)
  trap 'rm -f "$icon_plist" "$entitlements"' EXIT
  security cms -D -i "$profile" > "$entitlements.full"
  /usr/libexec/PlistBuddy -x -c 'Print :Entitlements' "$entitlements.full" > "$entitlements"
  rm -f "$entitlements.full"
  # A wildcard profile (`TEAM.*`) signs this app as `TEAM.<bundle id>`.
  bundle_id=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$app/Info.plist")
  app_id=$(/usr/libexec/PlistBuddy -c 'Print :application-identifier' "$entitlements")
  case "$app_id" in
    *'*')
      app_id="${app_id%\*}$bundle_id"
      /usr/libexec/PlistBuddy -c "Set :application-identifier $app_id" "$entitlements"
      ;;
  esac
  case "$app_id" in
    *".$bundle_id") ;;
    *) echo "the profile is for $app_id, not $bundle_id" >&2; exit 1 ;;
  esac
  codesign --force --sign "$identity" --entitlements "$entitlements" "$app"
fi

if [ "$kind" = appstore ]; then
  ipa=target/ios/babysit.ipa
  staging=target/ios/ipa
  rm -rf "$staging" "$ipa"
  mkdir -p "$staging/Payload"
  cp -R "$app" "$staging/Payload/"
  (cd "$staging" && zip -qr -X ../babysit.ipa Payload)
  rm -rf "$staging"
  echo "$ipa (build $build)"
else
  echo "$app"
fi
