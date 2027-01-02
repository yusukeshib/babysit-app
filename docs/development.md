# Development

## Build and run

Rust 1.100.0 is pinned in `rust-toolchain.toml` (gpui-macros 0.3.0 needs it).

```sh
# Once after cloning (stages patched dependencies):
scripts/patch-deps.sh

cargo run --release -p babysit-app

# Or open a session right away:
cargo run --release -p babysit-app -- --host ts://yusuke-t4-3 --session 084946d1
```

`--host` takes what babysit takes: `local` (default), an SSH destination, or
`ts://<name>`. The `babysit` binary comes from `$PATH`, or from
`BABYSIT_APP_BABYSIT`. Settings live in `~/.config/babysit-app` (`state.json` for the
filter, collapsed hosts, collapsibles toggled per session and the session opened last, which reopens at the
next start unless `--session` is given; `window.json` for the window's
position and size and the sidebar's width; `settings.json` for what babysit > Settings… (⌘,) changes: the
text size (⌘+ / ⌘-) and the fonts; `plugins/` for your own UI
components; `store/` for what the app keeps between runs: the session
list, prompts not sent yet, the dialogs' state and the transcripts of
the sessions opened last (at most 20 sessions and 200 MB, in
`store/mirrors/`), see [architecture.md](architecture.md), The store and
Mirrors). Deleting `store/` while the app is not running starts it afresh
from the hosts, losing only prompts not sent yet. One app process uses `store/` at a time; another one started
meanwhile keeps nothing and says so.

To open the app like any Mac app (double-click, Dock, Spotlight), build and
install the bundle:

```sh
scripts/bundle.sh --install   # -> ~/Applications/Babysit.app
```

Started this way the app gets launchd's minimal `PATH`. When `babysit` is not
on it and `BABYSIT_APP_BABYSIT` is unset, the app takes `PATH` from your login
shell (`$SHELL -l -i`), as a terminal would have it.

## iOS

The same window runs on iPhone and iPad. It reaches only babysit hosts on
your tailnet (`ts://<name>`, `babysit serve`), through the Tailscale app;
there is no `local` host and nothing is started on the device. It runs on
iOS 16 and later. Building it needs
Xcode (`DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer` when
`xcode-select` points at the Command Line Tools) and the iOS targets of the
pinned toolchain (`rustup target add aarch64-apple-ios aarch64-apple-ios-sim`).

```sh
scripts/ios-bundle.sh sim     # -> target/ios/sim/Babysit.app
xcrun simctl install booted target/ios/sim/Babysit.app
xcrun simctl launch booted dev.yusukeshib.babysit.ios

# A device: an Apple Development identity and a provisioning profile for
# dev.yusukeshib.babysit.ios that lists the device.
scripts/ios-bundle.sh device "Apple Development: …" path/to/profile.mobileprovision
xcrun devicectl device install app --device <id> target/ios/device/Babysit.app

# TestFlight by hand (releases upload on their own, see Releases): an Apple
# Distribution identity and an App Store profile for
# dev.yusukeshib.babysit.ios; every upload gets a new build number
# (BABYSIT_APP_BUILD_NUMBER, default the UTC time).
scripts/ios-bundle.sh appstore "Apple Distribution: …" path/to/appstore.mobileprovision
xcrun altool --upload-app -t ios -f target/ios/babysit.ipa \
  --apiKey KEY_ID --apiIssuer ISSUER_ID   # key in ~/.appstoreconnect/private_keys/
```

The app icon is the one the Mac app has (see App icon below).

CI (`.github/workflows/ios.yml`, macOS) runs clippy for `aarch64-apple-ios` and builds the simulator bundle when the app's sources change. It and the release's iOS jobs run on GitHub's `xcode-27` runner: from April 2027, App Store Connect takes only builds with the iOS 27 SDK or later.

The simulator uses this Mac's network, so the Mac's Tailscale reaches the
hosts. At first the app has no host: enter one in the list, as
`ts://<name>` or `<name>`; it is kept only if it answers. One host is enough: the others it knows are
found through it. The app has no other way to add or remove hosts. On an iPhone the list and a session take turns (the list
button at the top right, or the leading edge swipe, returns to the list). The iOS app is a limited
edition: it has no Rename or Stop; a run is interrupted
with the composer's stop button. Its settings and
store are in the app's container (`Library/Application Support/babysit-app`);
going to the background, it writes its store at once, since iOS may end it
there without notice. Back in the foreground, the
app connects again at once; when the network path changes (Wi-Fi, cellular, back in
coverage), it tries at once the connections waiting to be tried again. A dial
that goes unanswered (sent before the Tailscale tunnel works again) is not
waited out: another starts alongside it every 2 s (two wait at most, the
oldest is dropped), a network change replaces the waiting ones with a new
one, and the first to connect is used. Lifecycle phases, network changes,
slow or failed connects and the open session's connection state go to the
unified log (Console.app: the device, process `babysit`, search
`babysit-app`), with the seconds since the first such line. The fonts embedded for iOS (`ios/fonts`) are Noto Sans and
Noto Sans Mono; Lato (`fonts/lato`, from Google Fonts) is embedded on both
platforms. All are under the SIL Open Font License.

## App icon

`icon/AppIcon.icon` is an Icon Composer document (Xcode 26 or later,
Xcode > Open Developer Tool > Icon Composer) shared by the Mac and iOS
apps; `scripts/bundle.sh` and `scripts/ios-bundle.sh` compile it with
`actool`, which also writes the flat icons older systems use. Its layers,
from the top:

- `face.svg`: the eyes, a navy gradient.
- `body.svg`: the robot of the sidebar's agent icon (Lucide's bot) as one
  filled shape, in glass with a white to translucent white gradient.
- `background.png`: a cool gradient (mint at the top right, then aqua,
  blue, indigo and violet), made with ImageMagick:

  ```sh
  magick -size 1024x1024 xc: -sparse-color Shepards \
    "860,110 #5CF2D6 540,90 #22C3F0 960,520 #2E8BFF 140,170 #4E7BFF 90,470 #6A5CFF 80,940 #9A6BFF 512,960 #5A6CFF 940,930 #2F9BFF 512,512 #4A86FF" \
    -blur 0x40 -colorspace sRGB PNG24:icon/AppIcon.icon/Assets/background.png
  ```

Preview a rendition without building the app:

```sh
"/Applications/Xcode.app/Contents/Applications/Icon Composer.app/Contents/Executables/ictool" \
  icon/AppIcon.icon --export-image --output-file /tmp/icon.png \
  --platform macOS --rendition Default --width 512 --height 512 --scale 1
```

## Tests

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

The core integration test (`crates/babysit-app-core/tests/session.rs`) runs a
fake pi RPC server (`tests/fake_pi.py`, needs `python3`) under local babysit
and covers opening from the end of the output (and joining earlier output
to it), commands, dialogs, and resume by offset after the connection drops
mid-line. Without `babysit` on `PATH` it is skipped, unless
`BABYSIT_APP_REQUIRE_BABYSIT` is set (as in CI).

CI (GitHub Actions, ubuntu): fmt, clippy, core tests (with babysit installed),
and the app tests with GPUI's Linux system libraries. When something the
Mac app builds from changes (`crates/`, the Cargo manifests and lockfile,
`rust-toolchain.toml`, `patches/`, `scripts/patch-deps.sh`, `fonts/`, the
workflow), a macOS job also runs clippy for `aarch64-apple-darwin`, so the
code only macOS compiles is linted before a release, and the updater's
tests (`update::`). Releases: see below.

## GPUI and GPUI Kit

- `gpui` / `gpui_platform` 0.3.0 from crates.io (through GPUI Kit's facade).
- GPUI Kit (longbridge/gpui-kit) is pinned to upstream `main`
  `38686fcff7d9c1224bfe327c2cf4c4c9d9bd337f`.
- Local patches. GPUI Kit, `gpui_platform_macos` and `gpui_platform_ios`
  carry changes that are
  kept here and not sent upstream (like babysit's tailscale-rs patches).
  Each patch series lives in `patches/<name>/NNNN-*.patch` (`git
  format-patch` files). `scripts/patch-deps.sh` downloads each pinned source
  (the GPUI Kit tarball for `gpui_kit_rev`, `gpui_platform_macos` and
  `gpui_platform_ios` from crates.io), checks it against the SHA-256 pinned in the script (it stops
  on any other), and stages it in `vendor/<name>/` (gitignored) as a git
  repository: a `base` commit with the upstream source, then one commit
  per patch. The workspace `Cargo.toml` points `[patch]` entries at those
  trees and excludes `vendor/` from the workspace. **Run
  `scripts/patch-deps.sh` once after cloning and after any change to
  `patches/` or a pin** (CI runs it; it restages only when a pin or a patch
  changed).
- To change a patch, edit and commit in `vendor/<name>/` (amend, add or
  rebase commits after `base`), then run `scripts/export-patches.sh <name>`,
  which rewrites `patches/<name>/` from `base..HEAD`. Commit the result.
- Changing the GPUI Kit rev also takes the new `gpui_kit_rev` and
  `gpui_kit_sha256` in the script: with only `gpui_kit_rev` updated, the
  script stops and prints the tarball's SHA-256. If a patch no longer
  applies, the script stops inside `vendor/<name>/`; resolve it with `git
  am`, then export.
- Current patches:
  - `gpui_platform_macos` 0001: forwards the window's focused accessibility
    element to AccessKit, so assistive apps see the focused text field or
    document rather than the window.
  - `gpui-kit` 0001: a TextView's document node (text runs and the
    selection, mapped through its source range) is its focusable box.
  - `gpui-kit` 0002: SelectableText is a focusable label with text runs and
    its painted selection; a selection gesture focuses it.
  - `gpui-kit` 0003: `TextSelection::is_selecting`, so the window does not
    move focus back to the composer during a selection gesture.
  - `gpui-kit` 0004: an input's `selection_bounds_for_range` gives a rect
    per visual row, so iOS places its handles and takes touches on every
    row of a multi-line input.
  - `gpui-kit` 0005 to 0008: `TextSelection::painted_texts`, the
    selectable texts of the frame with their layouts, and
    `set_native_touch_selection`, which leaves touches on them to the
    platform: `ios_text_selection.rs` puts a transparent `UITextInput` view
    with a read-only `UITextInteraction` on each.
  - `gpui-kit` 0009: a press on the list of a Select or Combobox starts no
    text selection. It focused the selectable text behind the list (0001,
    0002), so the list closed before the release and the click was lost.
  - `gpui` 0001: a list scrolls from the position set since its last paint.
  - `gpui` 0002: `pause_following_tail` also freezes a bottom-aligned list
    at its end, so a selection stays while a reply is written.
  - `gpui_platform_ios` 0001: the text input view answers UIKit's standard
    edit actions (cut, copy, paste, delete, select all).
  - `gpui_platform_ios` 0002: a focused input gets a `UITextInteraction`:
    UIKit's loupe, selection handles, edit menu and caret gestures, while
    GPUI keeps painting the caret and the highlight. The text input view
    covers GPUI's view and takes only touches on the focused text or near
    a selection end. `ios.rs` turns off GPUI Kit's own touch selection UI
    for inputs (`set_native_touch_selection`). Both patches are ported from
    xuckless/parallax patches 0036 and 0038 (Apache-2.0), which port parts
    of Flutter's iOS text input (BSD-3-Clause, `LICENSE-FLUTTER` in the
    patched crate).
- Focus rule: the composer takes focus whenever nothing is selected; while
  a selection gesture runs or a selection lasts, the text it started in
  keeps focus, so macOS assistive apps read `AXSelectedText` from the
  focused element. Typing still goes to the composer.
- The app enables GPUI Kit's `test-support` feature: `ui render` needs its
  headless renderer.
- Optional `driver` feature: GPUI Kit's in-process driver for scripted checks
  of the real window (debug builds, `GPUI_KIT_DRIVER=stdin` or
  `socket:<path>`; see GPUI Kit's `docs/DRIVER.md`). It does not take focus
  or send global input. With the feature, `BABYSIT_APP_DRIVER_UPDATE=<X.Y.Z>`
  offers a fake update X.Y.Z at launch, so the update toast and the app
  menu's update items can be checked; its staged app does not exist, so
  Restart to Update fails without installing anything. Check for Updates…
  is enabled then and answers after a second with what
  `BABYSIT_APP_DRIVER_UPDATE_CHECK` says: `up_to_date` (the default),
  `failed`, or a version to offer (`BABYSIT_APP_DRIVER_UPDATE=0`, or any
  value that is no version, offers nothing at launch); the driver cannot open native menus, so
  `BABYSIT_APP_DRIVER_CHECK_NOW=1` runs Check for Updates… two seconds after
  launch. Example:

  ```sh
  cargo build -p babysit-app --features driver
  printf 'wait 8000\nscreenshot /tmp/shot.png\nquit\n' |
    GPUI_KIT_DRIVER=stdin ./target/debug/babysit-app --host ts://H --session ID
  ```

## Releases

A push to `main` that bumps the workspace version in `Cargo.toml`
publishes a release once its CI run succeeds
(`.github/workflows/release.yml`, started by the CI workflow's completion,
on an arm64 macOS runner); a commit that fails CI is never published, as
installed apps offer every release as an update. To release, bump
`version` in `[workspace.package]` (`MAJOR.MINOR.PATCH`) and merge:

- Version: the `Cargo.toml` workspace version; tag `v<version>`. The
  app's `CFBundleShortVersionString` is the version and `CFBundleVersion`
  is N, the number of commits on `main` (`git rev-list --count HEAD`),
  which only grows. When the tag exists already (no bump), the run
  publishes nothing, so other pushes and re-runs are safe. The release is
  built from the commit CI checked; when CI runs finish out of order, an
  older version published after a newer one does not go to TestFlight.
- These releases are not marked as GitHub's latest release. That stays
  the bridge release `v0.1.<N>`: apps 0.1.168 and older read
  `releases/latest`, and those before 0.1.168 only understand
  `v0.1.<N>` tags, so the bridge is the one release they can update to;
  from it on, apps read the releases list and take its greatest version.
  A manual run of the Release workflow on `main` with `bridge` set to N
  (greater than every `v0.1.<N>` tag) publishes main's macOS app as
  `v0.1.<N>` (version `0.1.N`, `CFBundleVersion` N), marked latest, and
  no iOS app. It is needed again only if the bridge must change.
- The `build` job runs `scripts/release.sh --build`, which builds the
  release and bundles `Babysit.app`. It holds none of the secrets below
  and no token that can write to the repository (the checkout keeps no
  credentials), since the build runs the build scripts and proc macros
  of every dependency; it uploads the unsigned app as an artifact. The
  `sign` job, on a fresh runner, runs no cargo and is the only one that
  gets the secrets and write access: `scripts/release.sh --sign` signs
  the app with the Developer ID Application identity (team `4TZUUASNPN`,
  hardened runtime, no entitlements), notarizes it with `notarytool` and
  staples the ticket to the app (so a copy taken out of the DMG passes
  Gatekeeper offline, as the updater checks it), packs it into a DMG with
  an `/Applications` link, signs, notarizes and staples the DMG, and
  checks both with `spctl`. The workflow then creates the GitHub Release
  with the DMG attached.
- The same version goes to TestFlight: `CFBundleShortVersionString`
  the version, `CFBundleVersion` `N`. The `ios-build` job runs
  `scripts/ios-release.sh --build` (`scripts/ios-bundle.sh appstore-build`:
  the optimized, unsigned iOS app) without secrets, as `build` does; the
  `testflight` job, on a fresh runner without cargo, runs
  `scripts/ios-release.sh --upload`, which signs the app with the Apple
  Distribution identity and the App Store profile, packs
  `target/ios/babysit.ipa` and uploads it with `altool` and the App Store
  Connect API key. TestFlight offers it once App Store Connect has
  processed it. It is skipped when the tag exists already (as the Mac
  release) or a newer version has been released, so an older build never
  arrives after a newer one. The iOS jobs run beside the Mac ones; either
  can fail without the other. A failed job is re-run on its own ("Re-run
  failed jobs"): App Store Connect takes each build number once.
- Pull requests that change the release tooling or what the builds
  depend on (`scripts/patch-deps.sh`, `patches/`, `icon/`, `ios/`, the Cargo
  manifests, `Cargo.lock`, `rust-toolchain.toml`) build an unsigned DMG and
  the unsigned iOS app in CI to check the builds and packaging; so does a
  manual run of the workflow.

Repository secrets the workflow needs (without them the run fails at its
"Signing secrets" or "TestFlight secrets" step and publishes nothing on
that platform):

| Secret | Value |
| --- | --- |
| `MACOS_CERTIFICATE` | base64 of the Developer ID Application `.p12` (certificate and private key) |
| `MACOS_CERTIFICATE_PASSWORD` | the `.p12` password |
| `MACOS_PROVISIONING_PROFILE` | base64 of the Developer ID provisioning profile for `dev.yusukeshib.babysit`, with iCloud key-value storage |
| `APPLE_API_KEY` | base64 of an App Store Connect API key (`AuthKey_….p8`) |
| `APPLE_API_KEY_ID` | that key's ID |
| `APPLE_API_ISSUER_ID` | the issuer ID of the App Store Connect team |
| `IOS_CERTIFICATE` | base64 of the Apple Distribution `.p12` (certificate and private key) |
| `IOS_CERTIFICATE_PASSWORD` | that `.p12`'s password |
| `IOS_PROVISIONING_PROFILE` | base64 of the App Store provisioning profile for `dev.yusukeshib.babysit.ios`, with iCloud key-value storage |

The TestFlight upload uses the same API key as notarization; its role
must allow uploading builds (App Manager, Developer or Admin in App Store
Connect).

Instead of the API key, notarization can use an Apple ID: `APPLE_ID`,
`APPLE_APP_PASSWORD` (an app-specific password) and `APPLE_TEAM_ID`,
stored as a `notarytool` profile in a temporary keychain.

Locally, `scripts/release.sh --unsigned` builds
`target/release/dist/babysit-app-<version>-arm64-unsigned.dmg` (ad-hoc app,
unsigned DMG, not notarized) to check packaging; the same environment
variables make a signed release with `scripts/release.sh` and no option,
which builds (with those variables removed from the build's environment)
and signs in one run (see the header of `scripts/release.sh`).

## Updates

Only the app bundle updates itself: when the app runs as
`<X>.app/Contents/MacOS/babysit-app` with a numeric `CFBundleVersion` (a
release build). `cargo run`, a local `scripts/bundle.sh` build (its
`CFBundleVersion` is the Cargo version) and a translocated copy never
check.

- **Check**: 15 s after launch and then every 30 minutes, the app asks
  the GitHub API (unauthenticated) for the 30 most recent `releases` of
  `yusukeshib/babysit-app` and takes the greatest version among them, not
  `releases/latest`: GitHub's latest release stays the `v0.1.<N>` bridge
  release (see Releases), the one apps from 0.1.168 and older can reach.
  It also checks when the
  window becomes active and the last successful check is 30 minutes old
  or older (for example after the Mac slept), at most once every 5
  minutes. Drafts, prereleases and tags other than `vX.Y.Z` are
  ignored; X.Y.Z is compared, component by component as numbers, with
  the running bundle's `CFBundleShortVersionString` (a bundle without a
  numeric `CFBundleVersion` is no release build and gets no checks).
  Tags `v0.1.<N>` of the earlier scheme are versions 0.1.N.
  When offline or rate limited it retries quietly after 15 minutes, then
  every 30 minutes. That stays well below GitHub's limit of 60
  unauthenticated requests an hour per IP.
- **Download and verify**: a newer release's `babysit-app-X.Y.Z-arm64.dmg`
  is downloaded in the background into `~/Library/Caches/babysit-app/updates`
  (size and SHA-256 from the API checked), mounted read-only
  (`hdiutil attach -nobrowse -readonly`), and `Babysit.app` is copied out
  and checked: `codesign --verify --deep --strict` with the requirement
  `anchor apple generic and certificate leaf[subject.OU] = "4TZUUASNPN"
  and identifier "dev.yusukeshib.babysit"` (Apple's CA, the signing team
  and the identifier, checked against the signature itself), its
  `CFBundleShortVersionString` is X.Y.Z with a numeric `CFBundleVersion`,
  and Gatekeeper accepts it as notarized
  (`spctl -a -t exec`). A build that fails any check is deleted and never
  offered (Check for Updates… then says why). A download that fails or is
  cut short, or a copy that fails, is retried at the next check. So is a
  build Gatekeeper refuses although its signature passed (spctl can need
  Apple's online service), up to 3 times for that build; the third refusal
  rejects it. Several
  babysit-app processes (the app, `babysit-app update`) share the directory: each
  downloads into a file of its own, and staging, removing other versions
  and installing take turns under a lock on its `.lock` file.
- **Check now**: babysit > Check for Updates… checks at once instead of
  waiting for the next check. Its toast shows at once ("Checking for
  Updates…"), then the download's progress ("Downloading babysit
  X.Y.Z…" with a bar: the size of curl's `.part` file against the
  release asset's size, read every 250 ms) and "Verifying babysit
  X.Y.Z…". A newer release is then offered as below; otherwise the toast
  says "babysit X.Y.Z is up to date", or why the check failed. Checks
  the app runs on its own report no progress. The item is disabled while a check runs, and
  always in builds that do not update themselves (not a release app
  bundle: `cargo run`, a local `scripts/bundle.sh` build, a translocated
  copy).
- **Apply**: a verified update shows a toast at the top center of the
  window, "babysit X.Y.Z is ready" with Restart to Update, and the app
  menu gets babysit > Restart to Update (X.Y.Z)…. The toast stays until it
  is applied or closed (✕); closing it hides it for that version until a
  newer one is ready, the app restarts or Check for Updates… finds it
  again, while the menu item stays. While it installs the toast says so
  and the menu item reads Installing Update…, disabled; a failed install
  shows its error in the toast (shown again if it was closed), and the
  toast's button or the menu item retries. A newer version that became
  ready during the install is offered instead of the error. When the
  staged update is gone (the cache was cleared, or another app process
  replaced it), the app stages it again and offers it anew. The app never
  restarts on its own. The click removes the copies of updates that
  installs cut short left next to the bundle (`.babysit-app-update-<pid>.app`
  of a process that no longer runs), copies the update next to the running
  bundle, checks its signature again against the same requirement and swaps the two bundles' `Contents`
  in one step (on APFS; elsewhere it moves the old `Contents` aside, moves
  the new one in and puts the old one back when that fails) and removes
  the old one. The `.app` directory itself stays the same file, so the
  Dock's item (which refers to the file, not the path) and Finder aliases
  keep working; the toast says why a step failed. A bundle still named
  `babysit.app` (installed before the app was `Babysit.app`) is renamed
  `Babysit.app`, which keeps it the same file too. Then it quits, and a
  helper process opens the bundle with `open` once the old process has
  ended (passing on `HOME`, `BABYSIT_APP_BABYSIT` and the `--ui` it was
  started with). Not `open -n` while the old one still runs: the Dock
  shows a second instance as an app of its own, next to the kept item.

The same updater runs from the command line:

```sh
babysit-app update --check   # installed and latest version; exit 0 up to date, 1 update available
babysit-app update           # download, verify, replace the bundle; quit and reopen it if it runs
babysit-app update --app ~/Applications/Babysit.app --no-restart --json
```

The bundle is `--app`, else the one the `babysit-app` executable runs from,
else `Babysit.app` or (installed before the rename) `babysit.app` in
`/Applications`, else in `~/Applications`. The download, checks, swap
and rename are the app's. The bundle's directory must be
writable by the user running it (no password prompt); otherwise it says so
and changes nothing. When that bundle is running
(a process whose executable is exactly its `Contents/MacOS/babysit-app`),
`babysit-app update` sends it SIGTERM, which the app takes as Quit (it stops
its attach processes), waits up to 5 s and reopens it with `open`
(without the arguments it was started with); `--no-restart` leaves it
running (it uses the update from its next start). An instance that does
not quit in time keeps running the old version and the app is not
reopened; that, like a reopen that fails, is a warning (on stderr, or in
the JSON's `warnings`), and the command still exits 0, since the update is
installed. `--json` prints one JSON object. Errors exit with 2.
