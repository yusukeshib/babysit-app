#!/bin/bash
# The entitlements to sign the app with, from its provisioning profile:
#   scripts/entitlements.sh mac|ios PROFILE BUNDLE_ID > entitlements.plist
# Both apps get the same iCloud key-value store, which carries the plugins
# from the Mac to iOS. A profile without iCloud gives none (iOS, for a
# development build) or is an error (Mac, which has the profile only for it).
set -euo pipefail
kind=$1 profile=$2 bundle_id=$3
store=dev.yusukeshib.babysit
kv=com.apple.developer.ubiquity-kvstore-identifier
id_key=application-identifier
[ "$kind" = mac ] && id_key=com.apple.application-identifier

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
buddy() { /usr/libexec/PlistBuddy "$@"; }
security cms -D -i "$profile" > "$work/profile.plist"
buddy -x -c 'Print :Entitlements' "$work/profile.plist" > "$work/out.plist"

# A wildcard profile (`TEAM.*`) signs this app as `TEAM.<bundle id>`.
app_id=$(buddy -c "Print :$id_key" "$work/out.plist")
case "$app_id" in
  *'*')
    app_id="${app_id%\*}$bundle_id"
    buddy -c "Set :$id_key $app_id" "$work/out.plist"
    ;;
esac
case "$app_id" in
  *".$bundle_id") ;;
  *) echo "the profile is for $app_id, not $bundle_id" >&2; exit 1 ;;
esac

if buddy -c "Print :$kv" "$work/out.plist" >/dev/null 2>&1; then
  buddy -c "Set :$kv ${app_id%%.*}.$store" "$work/out.plist"
elif [ "$kind" = mac ]; then
  echo "the profile has no iCloud key-value storage" >&2
  exit 1
fi
# The app uses no iCloud container; the profile lists them as wildcards.
for key in icloud-services icloud-container-identifiers icloud-container-environment \
  icloud-container-development-container-identifiers ubiquity-container-identifiers; do
  buddy -c "Delete :com.apple.developer.$key" "$work/out.plist" >/dev/null 2>&1 || true
done
cat "$work/out.plist"
