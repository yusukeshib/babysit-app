#!/bin/sh
# Builds Babysit.app (release) so the app opens from Finder, the Dock and
# Spotlight like any Mac app.
#
#   scripts/bundle.sh             # -> target/release/bundle/Babysit.app
#   scripts/bundle.sh --install   # ... and replace ~/Applications/Babysit.app
#
# BABYSIT_APP_VERSION sets CFBundleShortVersionString and BABYSIT_APP_BUILD_NUMBER
# sets CFBundleVersion (both default to the workspace version in Cargo.toml).
# The bundle gets an ad-hoc signature; scripts/release.sh re-signs it with a
# Developer ID for distribution.
#
# The app icon, icon/AppIcon.icon (an Icon Composer document), is compiled
# with Xcode's actool (Xcode 26 or later; the Command Line Tools have no
# actool) into Assets.car and AppIcon.icns.
#
# Started this way, the app gets launchd's minimal PATH; it then takes
# PATH from your login shell to find babysit (see adopt_login_shell_path).
set -eu
cd "$(dirname "$0")/.."

if [ -z "${DEVELOPER_DIR:-}" ] && ! xcrun --find actool >/dev/null 2>&1; then
  export DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer
fi

install=false
case "${1:-}" in
  --install) install=true ;;
  "") ;;
  *) echo "usage: scripts/bundle.sh [--install]" >&2; exit 2 ;;
esac

scripts/patch-deps.sh >/dev/null
cargo build --release --locked -p babysit-app

version=${BABYSIT_APP_VERSION:-$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)}
build_number=${BABYSIT_APP_BUILD_NUMBER:-$version}
app=target/release/bundle/Babysit.app
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp target/release/babysit-app "$app/Contents/MacOS/babysit-app"
cat > "$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>Babysit</string>
  <key>CFBundleDisplayName</key><string>Babysit</string>
  <key>CFBundleIdentifier</key><string>dev.yusukeshib.babysit</string>
  <key>CFBundleExecutable</key><string>babysit-app</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleVersion</key><string>$build_number</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
  <key>CFBundleURLTypes</key>
  <array>
    <dict>
      <key>CFBundleURLName</key><string>dev.yusukeshib.babysit</string>
      <key>CFBundleURLSchemes</key><array><string>babysit</string></array>
    </dict>
  </array>
</dict>
</plist>
EOF
# The icon, and the icon keys (CFBundleIconFile, CFBundleIconName) actool
# adds to Info.plist. actool exits 0 even when it fails (it reports errors
# in its output) and does not find a relative .icon path, hence the
# absolute paths and the check of what it wrote.
icon_plist=$(mktemp)
trap 'rm -f "$icon_plist"' EXIT
xcrun actool "$PWD/icon/AppIcon.icon" --compile "$PWD/$app/Contents/Resources" \
  --platform macosx --minimum-deployment-target 13.0 --app-icon AppIcon \
  --output-partial-info-plist "$icon_plist" >/dev/null
[ -f "$app/Contents/Resources/Assets.car" ] && [ -f "$app/Contents/Resources/AppIcon.icns" ] ||
  { echo "actool did not compile icon/AppIcon.icon" >&2; exit 1; }
/usr/libexec/PlistBuddy -c "Merge $icon_plist" "$app/Contents/Info.plist" >/dev/null
plutil -lint "$app/Contents/Info.plist" >/dev/null
# Ad-hoc signature: Apple silicon refuses to run unsigned binaries.
codesign --force --sign - "$app" >/dev/null 2>&1
echo "built $app ($version)"

if $install; then
  mkdir -p "$HOME/Applications"
  rm -rf "$HOME/Applications/Babysit.app"
  cp -R "$app" "$HOME/Applications/Babysit.app"
  echo "installed $HOME/Applications/Babysit.app"
fi
