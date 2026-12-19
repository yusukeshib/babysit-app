use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::*;

/// GitHub's `releases/latest` for v0.1.26, as recorded.
const LATEST: &str = include_str!("releases-latest.json");

fn latest() -> Value {
    serde_json::from_str(LATEST).unwrap()
}

/// Version `0.1.<n>`, as releases of the earlier scheme have.
fn v(n: u64) -> Version {
    Version {
        major: 0,
        minor: 1,
        patch: n,
    }
}

fn version(major: u64, minor: u64, patch: u64) -> Version {
    Version {
        major,
        minor,
        patch,
    }
}

fn newer(json: &Value, than: Version) -> Option<Release> {
    newer_release(json.to_string().as_bytes(), than).unwrap()
}

#[test]
fn tag_version_reads_v_major_minor_patch() {
    assert_eq!(tag_version("v0.1.26"), Some(v(26)));
    assert_eq!(tag_version("v0.1.166"), Some(v(166)));
    assert_eq!(tag_version("v0.1.0"), Some(v(0)));
    assert_eq!(tag_version("v0.2.0"), Some(version(0, 2, 0)));
    assert_eq!(tag_version("v12.34.56"), Some(version(12, 34, 56)));
    for tag in [
        "v0.1.",
        "v0.2",
        "v0..1",
        "v0.2.0.1",
        "0.2.0",
        "v0.2.0-beta",
        "v0.2.0+1",
        "v0.1.+3",
        "v0.1. 3",
        "V0.2.0",
        "v99999999999999999999.0.0",
        "nightly",
    ] {
        assert_eq!(tag_version(tag), None, "{tag}");
    }
}

#[test]
fn versions_are_ordered_by_their_numbers() {
    assert!(v(166) < version(0, 2, 0));
    assert!(v(9) < v(10));
    assert!(version(0, 9, 9) < version(1, 0, 0));
    assert!(version(1, 2, 3) == version(1, 2, 3));
    assert_eq!(version(1, 2, 3).to_string(), "1.2.3");
    assert_eq!(Version::parse("0.2.0"), Some(version(0, 2, 0)));
}

#[test]
fn a_newer_release_selects_its_arm64_dmg() {
    let r = newer_release(LATEST.as_bytes(), v(25)).unwrap().unwrap();
    assert_eq!(
        r,
        Release {
            version: v(26),
            asset: "babysit-app-0.1.26-arm64.dmg".into(),
            url: "https://github.com/yusukeshib/babysit-app/releases/download/v0.1.26/babysit-app-0.1.26-arm64.dmg".into(),
            size: 14105011,
            sha256: Some("fd0f9507f42131788dea111ab32d01ab35a0527164d0254aadb3b846f94a151a".into()),
        }
    );
    // Compared as numbers, not strings.
    assert!(newer_release(LATEST.as_bytes(), v(3)).unwrap().is_some());
}

#[test]
fn the_same_or_an_older_release_is_no_update() {
    assert_eq!(newer_release(LATEST.as_bytes(), v(26)).unwrap(), None);
    assert_eq!(newer_release(LATEST.as_bytes(), v(100)).unwrap(), None);
    assert_eq!(
        newer_release(LATEST.as_bytes(), version(0, 2, 0)).unwrap(),
        None
    );
}

/// A release of the version scheme: tag `vX.Y.Z`, DMG
/// `babysit-app-X.Y.Z-arm64.dmg`; it updates every `0.1.<N>` build.
#[test]
fn a_version_release_updates_the_earlier_scheme() {
    let mut j = latest();
    j["tag_name"] = json!("v0.2.0");
    j["assets"][0]["name"] = json!("babysit-app-0.2.0-arm64.dmg");
    let r = newer(&j, v(166)).unwrap();
    assert_eq!(r.version, version(0, 2, 0));
    assert_eq!(r.asset, "babysit-app-0.2.0-arm64.dmg");
    assert_eq!(newer(&j, version(0, 2, 0)), None);
    assert_eq!(newer(&j, version(0, 2, 1)), None);
    // Its tag with the DMG of another version: no release.
    j["assets"][0]["name"] = json!("babysit-app-0.1.26-arm64.dmg");
    assert_eq!(newer(&j, v(1)), None);
}

#[test]
fn drafts_prereleases_and_other_tags_are_ignored() {
    let mut j = latest();
    j["draft"] = json!(true);
    assert_eq!(newer(&j, v(1)), None);
    let mut j = latest();
    j["prerelease"] = json!(true);
    assert_eq!(newer(&j, v(1)), None);
    let mut j = latest();
    j["tag_name"] = json!("nightly");
    assert_eq!(newer(&j, v(1)), None);
    let mut j = latest();
    j["tag_name"] = json!("v0.2.0-beta");
    j["assets"][0]["name"] = json!("babysit-app-0.2.0-beta-arm64.dmg");
    assert_eq!(newer(&j, v(1)), None);
}

#[test]
fn only_the_uploaded_dmg_of_that_version_is_taken() {
    let mut j = latest();
    let dmg = j["assets"][0].clone();
    // Another version's DMG, other files, a DMG still uploading.
    let mut other = dmg.clone();
    other["name"] = json!("babysit-app-0.1.25-arm64.dmg");
    let mut unsigned = dmg.clone();
    unsigned["name"] = json!("babysit-app-0.1.26-arm64-unsigned.dmg");
    j["assets"] = json!([other, unsigned]);
    assert_eq!(newer(&j, v(1)), None);
    let mut uploading = dmg.clone();
    uploading["state"] = json!("open");
    j["assets"] = json!([uploading]);
    assert_eq!(newer(&j, v(1)), None);
    // The DMG among other assets; no digest.
    let mut plain = dmg.clone();
    plain.as_object_mut().unwrap().remove("digest");
    j["assets"] = json!([other, plain]);
    let r = newer(&j, v(1)).unwrap();
    assert_eq!(r.asset, "babysit-app-0.1.26-arm64.dmg");
    assert_eq!(r.sha256, None);
}

#[test]
fn up_to_date_or_available() {
    let latest = latest_release(LATEST.as_bytes()).unwrap().unwrap();
    assert_eq!(latest.version, v(26));
    assert!(is_update(v(1), &latest));
    assert!(is_update(v(25), &latest));
    assert!(!is_update(v(26), &latest));
    assert!(!is_update(v(27), &latest));
    assert!(!is_update(version(0, 2, 0), &latest));
}

#[test]
fn find_app_prefers_app_then_running_then_candidates() {
    let dir = TempDir::new("find");
    let explicit = dir.path().join("x.app");
    let user = dir.path().join("user/babysit.app");
    let system = dir.path().join("system/babysit.app");
    write_app(&explicit, "1", "x");
    write_app(&system, "2", "x");
    let candidates = [user.clone(), system.clone()];
    let running = PathBuf::from("/r/babysit.app");
    assert_eq!(
        find_app(Some(&explicit), Some(running.clone()), &candidates).unwrap(),
        explicit
    );
    assert!(find_app(Some(&dir.path().join("none.app")), None, &candidates).is_err());
    assert_eq!(
        find_app(None, Some(running.clone()), &candidates).unwrap(),
        running
    );
    // The first candidate that exists.
    assert_eq!(find_app(None, None, &candidates).unwrap(), system);
    write_app(&user, "3", "x");
    assert_eq!(find_app(None, None, &candidates).unwrap(), user);
    assert!(find_app(None, None, &[dir.path().join("no.app")]).is_err());
}

#[test]
fn running_pids_match_the_exact_executable() {
    let ps = "    1 /sbin/launchd\n  501 /A/babysit.app/Contents/MacOS/babysit-app\n  \
              502 /A/babysit.app/Contents/MacOS/babysit-app-helper\n  503 /B/babysit.app/Contents/MacOS/babysit-app\n  \
              504 /A/babysit.app/Contents/MacOS/babysit-app\n  505 /My Apps/babysit.app/Contents/MacOS/babysit-app\n";
    let exe = Path::new("/A/babysit.app/Contents/MacOS/babysit-app");
    assert_eq!(pids_running(ps, exe, 999), [501, 504]);
    // Never this process.
    assert_eq!(pids_running(ps, exe, 504), [501]);
    let spaced = Path::new("/My Apps/babysit.app/Contents/MacOS/babysit-app");
    assert_eq!(pids_running(ps, spaced, 1), [505]);
}

/// The releases list: the greatest usable version wins, whichever GitHub
/// marks latest (the `v0.1.<N>` bridge) and in whatever order.
#[test]
fn the_newest_release_of_the_list_is_taken() {
    let release = |tag: &str, dmg: &str| {
        let mut j = latest();
        j["tag_name"] = json!(tag);
        j["assets"][0]["name"] = json!(dmg);
        j
    };
    let bridge = release("v0.1.170", "babysit-app-0.1.170-arm64.dmg");
    let v020 = release("v0.2.0", "babysit-app-0.2.0-arm64.dmg");
    let v021 = release("v0.2.1", "babysit-app-0.2.1-arm64.dmg");
    let mut draft = release("v0.3.0", "babysit-app-0.3.0-arm64.dmg");
    draft["draft"] = json!(true);
    let no_dmg = release("v0.4.0", "other.zip");
    let list = json!([bridge, v021, draft, v020, no_dmg]).to_string();
    let r = newest_release(list.as_bytes()).unwrap().unwrap();
    assert_eq!(r.version, version(0, 2, 1));
    assert_eq!(r.asset, "babysit-app-0.2.1-arm64.dmg");
    assert_eq!(newest_release(b"[]").unwrap(), None);
    assert!(newest_release(LATEST.as_bytes()).is_err());
}

#[test]
fn malformed_json_is_an_error() {
    assert!(newer_release(b"{\"message\": \"API rate limit exceeded\"}", v(1)).is_err());
    assert!(newer_release(b"<html>", v(1)).is_err());
}

#[test]
fn info_plist_version() {
    let plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
  <key>CFBundleShortVersionString</key><string>0.1.26</string>
  <key>CFBundleVersion</key>
    <string> 26 </string>
</dict>
</plist>"#;
    assert_eq!(plist_string(plist, "CFBundleVersion"), Some("26"));
    assert_eq!(
        plist_string(plist, "CFBundleShortVersionString"),
        Some("0.1.26")
    );
    assert_eq!(plist_string("<dict></dict>", "CFBundleVersion"), None);
    assert_eq!(
        plist_string(
            "<key>CFBundleVersion</key><integer>3</integer>",
            "CFBundleVersion"
        ),
        None
    );
}

#[test]
fn bundle_version_reads_the_info_plist() {
    let dir = TempDir::new("plist");
    let app = dir.path().join("babysit.app");
    write_app(&app, "42", "x");
    assert_eq!(bundle_version(&app).unwrap(), v(42));
    write_info(&app, Some("0.2.0"), Some("170"));
    assert_eq!(bundle_version(&app).unwrap(), version(0, 2, 0));
    // A local build has the Cargo version as its CFBundleVersion: not a
    // release build number.
    write_info(&app, Some("0.1.0"), Some("0.1.0"));
    assert!(bundle_version(&app).is_err());
    // No version, or one that is not X.Y.Z.
    write_info(&app, None, Some("170"));
    assert!(bundle_version(&app).is_err());
    write_info(&app, Some("0.2"), Some("170"));
    assert!(bundle_version(&app).is_err());
    write_info(&app, Some("0.2.0"), None);
    assert!(bundle_version(&app).is_err());
    assert!(bundle_version(&dir.path().join("missing.app")).is_err());
}

/// A staged or installed copy must be a release build of the release's
/// version (after its signature, which [`verify`] checks first).
#[test]
fn the_bundle_version_must_be_the_release_version() {
    let dir = TempDir::new("verify-version");
    let app = dir.path().join("Babysit.app");
    write_info(&app, Some("0.2.0"), Some("170"));
    assert!(check_version(&app, version(0, 2, 0)).is_ok());
    let err = check_version(&app, version(0, 2, 1)).unwrap_err();
    assert_eq!(
        format!("{err:#}"),
        "its CFBundleShortVersionString is 0.2.0, not 0.2.1"
    );
    // The old scheme's build number alone does not identify the version.
    write_info(&app, Some("0.1.170"), Some("170"));
    assert!(check_version(&app, version(0, 2, 0)).is_err());
    // Not a release build.
    write_info(&app, Some("0.2.0"), Some("0.2.0"));
    assert!(check_version(&app, version(0, 2, 0)).is_err());
}

#[test]
fn bundle_of_executable_needs_an_app_bundle() {
    assert_eq!(
        bundle_of_executable(Path::new(
            "/Applications/babysit.app/Contents/MacOS/babysit-app"
        )),
        Some(PathBuf::from("/Applications/babysit.app"))
    );
    assert_eq!(
        bundle_of_executable(Path::new("/x/Other.app/Contents/MacOS/babysit-app")),
        Some(PathBuf::from("/x/Other.app"))
    );
    for exe in [
        "/repo/target/release/babysit-app",
        "/x/babysit.app/Contents/MacOS/other",
        "/x/babysit.app/Contents/Resources/babysit-app",
        "/x/babysit-app/Contents/MacOS/babysit-app",
        "babysit-app",
    ] {
        assert_eq!(bundle_of_executable(Path::new(exe)), None, "{exe}");
    }
}

/// codesign checks the team and the identifier against the signature:
/// the requirement is text (`=`), anchored at Apple's CA, with both.
#[test]
fn the_code_requirement_names_apple_the_team_and_the_identifier() {
    assert_eq!(
        code_requirement(),
        "=anchor apple generic and certificate leaf[subject.OU] = \"4TZUUASNPN\" \
         and identifier \"dev.yusukeshib.babysit\""
    );
}

#[test]
fn swap_replaces_the_bundle() {
    let dir = TempDir::new("swap");
    let bundle = dir.path().join("babysit.app");
    let incoming = dir.path().join(".babysit-app-update.app");
    write_app(&bundle, "1", "old");
    write_app(&incoming, "2", "new");
    let file_id = |p: &Path| {
        use std::os::unix::fs::MetadataExt as _;
        std::fs::metadata(p).unwrap().ino()
    };
    let before = file_id(&bundle);
    swap(&bundle, &incoming).unwrap();
    assert_eq!(bundle_version(&bundle).unwrap(), v(2));
    assert_eq!(binary(&bundle), "new");
    // The `.app` is the same file (the Dock refers to it by file).
    assert_eq!(file_id(&bundle), before);
    // Only the bundle is left: neither the incoming copy nor the old one.
    assert_eq!(entries(dir.path()), ["babysit.app"]);
}

/// Without an atomic exchange: renames, and the old `Contents` back when
/// moving the new one in fails.
#[test]
fn moving_in_puts_the_old_contents_back_on_failure() {
    let dir = TempDir::new("movein");
    let bundle = dir.path().join("babysit.app");
    let incoming = dir.path().join(".babysit-app-update.app");
    write_app(&bundle, "1", "old");
    write_app(&incoming, "2", "new");
    let old = incoming.join("Contents.old");
    move_in(&bundle.join("Contents"), &incoming.join("Contents"), &old).unwrap();
    assert_eq!(binary(&bundle), "new");
    assert!(old.join("Info.plist").exists());
    let err = move_in(
        &bundle.join("Contents"),
        &incoming.join("Missing"),
        &incoming.join("Contents.old2"),
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("moving"), "{err:#}");
    assert_eq!(binary(&bundle), "new");
}

#[test]
fn a_failed_swap_restores_the_old_bundle() {
    let dir = TempDir::new("restore");
    let bundle = dir.path().join("babysit.app");
    write_app(&bundle, "1", "old");
    // Moving the update into place fails (it is not there): the old bundle
    // is moved back.
    let err = swap(&bundle, &dir.path().join(".missing.app")).unwrap_err();
    assert!(format!("{err:#}").contains("has no Contents"), "{err:#}");
    assert_eq!(bundle_version(&bundle).unwrap(), v(1));
    assert_eq!(binary(&bundle), "old");
    assert_eq!(entries(dir.path()), ["babysit.app"]);
}

#[test]
fn a_swap_without_the_bundle_changes_nothing() {
    let dir = TempDir::new("nobundle");
    let incoming = dir.path().join(".babysit-app-update.app");
    write_app(&incoming, "2", "new");
    assert!(swap(&dir.path().join("babysit.app"), &incoming).is_err());
    assert_eq!(entries(dir.path()), [".babysit-app-update.app"]);
}

#[test]
fn an_installed_babysit_app_becomes_babysit_app_capitalized() {
    use std::os::unix::fs::MetadataExt as _;
    let dir = TempDir::new("rename");
    let bundle = dir.path().join("babysit.app");
    write_app(&bundle, "1", "old");
    let before = std::fs::metadata(&bundle).unwrap().ino();
    let renamed = rename_legacy(&bundle);
    assert_eq!(renamed, dir.path().join("Babysit.app"));
    assert_eq!(entries(dir.path()), ["Babysit.app"]);
    // The same file: the Dock still refers to it.
    assert_eq!(std::fs::metadata(&renamed).unwrap().ino(), before);
    // Already renamed: nothing to do.
    assert_eq!(rename_legacy(&renamed), renamed);
    assert_eq!(entries(dir.path()), ["Babysit.app"]);
}

#[test]
fn a_bundle_with_another_name_keeps_it() {
    let dir = TempDir::new("rename-other");
    let bundle = dir.path().join("babysit-dev.app");
    write_app(&bundle, "1", "old");
    assert_eq!(rename_legacy(&bundle), bundle);
    assert_eq!(entries(dir.path()), ["babysit-dev.app"]);
}

/// On a case-sensitive volume another `Babysit.app` can be there: neither
/// is touched.
#[test]
fn a_rename_onto_another_bundle_is_skipped() {
    let dir = TempDir::new("rename-taken");
    let bundle = dir.path().join("babysit.app");
    write_app(&bundle, "1", "old");
    let other = dir.path().join("Babysit.app");
    if other.exists() {
        // Case-insensitive volume (macOS): the case cannot arise.
        return;
    }
    write_app(&other, "2", "other");
    assert_eq!(rename_legacy(&bundle), bundle);
    assert_eq!(binary(&bundle), "old");
    assert_eq!(binary(&other), "other");
}

// ---------------------------------------------------------------------------

/// A bundle of version `0.1.<build>` with build number `build` and an
/// "executable" with `text`.
fn write_app(app: &Path, build: &str, text: &str) {
    write_info(app, Some(&format!("0.1.{build}")), Some(build));
    std::fs::write(app.join("Contents/MacOS/babysit-app"), text).unwrap();
}

/// The Info.plist of `app` with `CFBundleShortVersionString` `version` and
/// `CFBundleVersion` `build` (each left out when `None`).
fn write_info(app: &Path, version: Option<&str>, build: Option<&str>) {
    std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
    let mut keys = String::new();
    if let Some(version) = version {
        keys += &format!("<key>CFBundleShortVersionString</key><string>{version}</string>\n");
    }
    if let Some(build) = build {
        keys += &format!("<key>CFBundleVersion</key><string>{build}</string>\n");
    }
    std::fs::write(
        app.join("Contents/Info.plist"),
        format!("<?xml version=\"1.0\"?>\n<plist version=\"1.0\"><dict>\n{keys}</dict></plist>\n"),
    )
    .unwrap();
}

fn binary(app: &Path) -> String {
    std::fs::read_to_string(app.join("Contents/MacOS/babysit-app")).unwrap()
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// A directory removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "babysit-app-update-test-{}-{name}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn checks_stay_within_the_github_rate_limit() {
    // Unauthenticated: 60 requests an hour per IP. At worst every check
    // fails (no successful check, so every activation is due): the
    // periodic retries plus one activation check per throttle period.
    let hour = Duration::from_secs(60 * 60);
    let periodic = hour.as_secs() / RETRY.min(INTERVAL).as_secs();
    let activations = hour.as_secs() / ACTIVATION_THROTTLE.as_secs();
    assert!(periodic + activations + 1 < 60);
    // Failed checks back off up to the interval, no further.
    assert_eq!((RETRY * 2).min(INTERVAL), INTERVAL);
    assert_eq!(INTERVAL, Duration::from_secs(30 * 60));
}

#[test]
fn activation_checks_after_the_interval_and_not_more_often_than_the_throttle() {
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    let ago = |d: Duration| Some(now - d);
    let min = |m: u64| Duration::from_secs(m * 60);
    // Nothing checked yet (the first check failed): due once throttled.
    assert!(activation_due(now, None, None));
    assert!(activation_due(now, None, ago(min(5))));
    assert!(!activation_due(now, None, ago(min(4))));
    // A recent successful check: not due.
    assert!(!activation_due(now, ago(min(29)), ago(min(29))));
    // 30 minutes or more since the last successful check.
    assert!(activation_due(now, ago(min(30)), ago(min(30))));
    assert!(activation_due(now, ago(min(8 * 60)), ago(min(8 * 60))));
    // Old success, but a failed attempt within the throttle: not yet.
    assert!(!activation_due(now, ago(min(45)), ago(min(2))));
    assert!(activation_due(now, ago(min(45)), ago(min(5))));
    // The clock was set back: the times count as just now.
    let later = Some(now + min(60));
    assert!(!activation_due(now, later, later));
}

#[test]
fn wait_for_next_returns_early_only_when_an_activation_is_due() {
    let now = SystemTime::now();
    let long = Duration::from_secs(60);
    // Due: returns at once.
    let (tx, rx) = mpsc::channel();
    tx.send(Request::Activated).unwrap();
    let start = Instant::now();
    assert_eq!(wait_for_next(&rx, long, None, None), Wake::Due);
    assert!(start.elapsed() < Duration::from_secs(5));
    // Not due: the activation is dropped and the wait runs out.
    let short = Duration::from_millis(200);
    tx.send(Request::Activated).unwrap();
    let start = Instant::now();
    assert_eq!(wait_for_next(&rx, short, Some(now), Some(now)), Wake::Due);
    assert!(start.elapsed() >= short);
    assert!(rx.try_recv().is_err());
    // No window any more: still waits.
    drop(tx);
    let start = Instant::now();
    assert_eq!(wait_for_next(&rx, short, None, None), Wake::Due);
    assert!(start.elapsed() >= short);
}

/// Check for Updates… checks at once, even right after a check and
/// before the first periodic one, and says it was asked for.
#[test]
fn check_now_returns_at_once_and_is_manual() {
    let now = SystemTime::now();
    let (checker, rx) = Checker::channel();
    assert!(checker.check_now());
    let start = Instant::now();
    assert_eq!(
        wait_for_next(&rx, Duration::from_secs(60), Some(now), Some(now)),
        Wake::CheckNow
    );
    assert!(start.elapsed() < Duration::from_secs(5));
    // Before the first check: activations are dropped, a request is not.
    checker.activated();
    checker.check_now();
    let start = Instant::now();
    assert_eq!(wait_for_first(&rx), Wake::CheckNow);
    assert!(start.elapsed() < Duration::from_secs(5));
    // The thread is gone: no report will come.
    drop(rx);
    assert!(!checker.check_now());
}

/// An install that cannot reach its staged app asks for it to be staged
/// again ([`Checker::restage`]); the thread wakes for it.
#[test]
fn restage_wakes_the_thread_at_once() {
    let now = SystemTime::now();
    let (checker, rx) = Checker::channel();
    assert!(checker.restage());
    let start = Instant::now();
    assert_eq!(
        wait_for_next(&rx, Duration::from_secs(60), Some(now), Some(now)),
        Wake::Restage
    );
    assert!(start.elapsed() < Duration::from_secs(5));
    checker.restage();
    assert_eq!(wait_for_first(&rx), Wake::Restage);
}

// ---------------------------------------------------------------------------
// Checks and their reports

fn release(build: u64) -> Release {
    Release {
        version: v(build),
        asset: format!("babysit-app-0.1.{build}-arm64.dmg"),
        url: format!("https://example.com/babysit-app-0.1.{build}-arm64.dmg"),
        size: 4,
        sha256: Some("ab12".into()),
    }
}

fn staged(build: u64) -> Staged {
    Staged {
        version: v(build),
        app: PathBuf::from(format!("/cache/0.1.{build}/babysit.app")),
    }
}

fn reject(build: u64, why: &str) -> Result<Option<Staged>, Failure> {
    Err(Failure::Reject(v(build), anyhow!("{why}")))
}

#[test]
fn check_stages_only_a_newer_release() {
    let none = HashMap::new();
    let staged_7 = |r: &Release| Ok(staged(r.version.patch));
    assert_eq!(
        check(v(5), &none, Ok(Some(release(7))), staged_7).unwrap(),
        Some(staged(7))
    );
    let never = |_: &Release| -> Result<Staged, Failure> { panic!("nothing to stage") };
    assert_eq!(
        check(v(7), &none, Ok(Some(release(7))), never).unwrap(),
        None
    );
    assert_eq!(check(v(7), &none, Ok(None), never).unwrap(), None);
    assert!(matches!(
        check(v(7), &none, Err(anyhow!("offline")), never),
        Err(Failure::Retry(_))
    ));
}

/// A rejected latest build is not downloaded again, but the check says so
/// instead of finding nothing newer.
#[test]
fn check_reports_a_rejected_latest_build_again() {
    let rejected = HashMap::from([(v(7), "signed by team X, not 4TZUUASNPN".to_owned())]);
    let never =
        |_: &Release| -> Result<Staged, Failure> { panic!("rejected builds are not staged") };
    match check(v(5), &rejected, Ok(Some(release(7))), never) {
        Err(Failure::Reject(version, e)) if version == v(7) => {
            assert_eq!(format!("{e:#}"), "signed by team X, not 4TZUUASNPN")
        }
        other => panic!("{other:?}"),
    }
    // Older than the running build: nothing newer, rejected or not.
    assert_eq!(
        check(v(8), &rejected, Ok(Some(release(7))), never).unwrap(),
        None
    );
}

/// Check for Updates… with a rejected latest build reports why; periodic
/// checks stay quiet. The reason is the first one.
#[test]
fn a_manual_check_reports_a_rejected_build() {
    let mut checks = Checks::new(v(5));
    let (report, wait) = checks.finish(reject(7, "bad signature"), false);
    assert_eq!(report, None);
    assert_eq!(wait, INTERVAL);
    assert_eq!(
        checks.rejected.get(&v(7)).map(String::as_str),
        Some("bad signature")
    );
    // The next manual check finds the same build rejected.
    let again = check(
        checks.offered,
        &checks.rejected,
        Ok(Some(release(7))),
        |_| panic!("rejected builds are not staged"),
    );
    let (report, _) = checks.finish(again, true);
    assert_eq!(
        report,
        Some(Report::Failed(
            "0.1.7 failed verification: bad signature".into()
        ))
    );
    assert_eq!(checks.offered, v(5));
}

#[test]
fn checks_report_new_builds_and_manual_results() {
    let mut checks = Checks::new(v(5));
    // Nothing newer: only a manual check hears it, with the running version.
    assert_eq!(checks.finish(Ok(None), false), (None, INTERVAL));
    assert_eq!(
        checks.finish(Ok(None), true).0,
        Some(Report::UpToDate {
            version: "0.1.5".into()
        })
    );
    // A verified build is reported by any check and becomes the offered one.
    let (report, _) = checks.finish(Ok(Some(staged(7))), false);
    assert_eq!(report, Some(Report::Ready(staged(7))));
    assert_eq!(checks.offered, v(7));
    // Failed checks back off; a manual one reports the error.
    let offline = || Err(Failure::Retry(anyhow!("offline")));
    assert_eq!(checks.finish(offline(), false), (None, RETRY));
    assert_eq!(
        checks.finish(offline(), true),
        (Some(Report::Failed("offline".into())), INTERVAL)
    );
    assert_eq!(checks.finish(Ok(None), false), (None, INTERVAL));
    assert_eq!(checks.retry, RETRY);
}

/// Gatekeeper refusing a build whose signature passed is retried (spctl
/// may need Apple's online service), quietly and with the back-off of
/// other failed checks, and rejects the build at the last of
/// GATEKEEPER_TRIES; then it is never staged again.
#[test]
fn a_gatekeeper_refusal_is_retried_a_few_times_then_rejects_the_build() {
    let mut checks = Checks::new(v(5));
    let refused = || Err(Failure::Gatekeeper(v(7), anyhow!("spctl: offline")));
    assert_eq!(checks.finish(refused(), false), (None, RETRY));
    let (report, wait) = checks.finish(refused(), true);
    assert_eq!(wait, RETRY * 2);
    match report {
        Some(Report::Failed(why)) => {
            assert!(why.contains("2 of 3 tries"), "{why}");
            assert!(why.contains("spctl: offline"), "{why}");
        }
        other => panic!("{other:?}"),
    }
    assert!(checks.rejected.is_empty());
    // Another build's refusals are counted apart.
    checks.finish(Err(Failure::Gatekeeper(v(8), anyhow!("offline"))), false);
    assert!(checks.rejected.is_empty());
    let (report, wait) = checks.finish(refused(), true);
    assert_eq!(wait, INTERVAL);
    match report {
        Some(Report::Failed(why)) => {
            assert!(why.starts_with("0.1.7 failed verification"), "{why}");
            assert!(why.contains("refused it 3 times"), "{why}");
        }
        other => panic!("{other:?}"),
    }
    assert!(checks.rejected.contains_key(&v(7)));
    let never =
        |_: &Release| -> Result<Staged, Failure> { panic!("rejected builds are not staged") };
    assert!(matches!(
        check(v(5), &checks.rejected, Ok(Some(release(7))), never),
        Err(Failure::Reject(version, _)) if version == v(7)
    ));
}

/// The command line reports a Gatekeeper refusal as an error that can pass.
#[test]
fn a_gatekeeper_refusal_says_it_can_pass() {
    let e = Failure::Gatekeeper(v(7), anyhow!("spctl failed")).into_error();
    assert_eq!(
        format!("{e:#}"),
        "Gatekeeper refused 0.1.7 (this can pass; try again later): spctl failed"
    );
}

/// After a restage request the offered build is offered again by the next
/// check.
#[test]
fn restage_offers_the_same_build_again() {
    let mut checks = Checks::new(v(5));
    checks.finish(Ok(Some(staged(7))), false);
    let never = |_: &Release| -> Result<Staged, Failure> { panic!("already offered") };
    assert_eq!(
        check(
            checks.offered,
            &checks.rejected,
            Ok(Some(release(7))),
            never
        )
        .unwrap(),
        None
    );
    checks.restage();
    let result = check(
        checks.offered,
        &checks.rejected,
        Ok(Some(release(7))),
        |r| Ok(staged(r.version.patch)),
    );
    assert_eq!(
        checks.finish(result, false).0,
        Some(Report::Ready(staged(7)))
    );
}

// ---------------------------------------------------------------------------
// Downloads and the cache directory

#[test]
fn a_missing_or_short_download_is_retried() {
    let dir = TempDir::new("download");
    let release = release(7);
    let hash = |_: &Path| Ok("AB12".to_owned());
    let file = dir.path().join("dmg");
    // Gone (another process removed it): retry, not reject.
    assert!(matches!(
        check_download(&release, &file, &hash),
        Err(Failure::Retry(_))
    ));
    // Cut short.
    std::fs::write(&file, b"abc").unwrap();
    assert!(matches!(
        check_download(&release, &file, &hash),
        Err(Failure::Retry(_))
    ));
    // The size and the hash (in any case) of the release.
    std::fs::write(&file, b"abcd").unwrap();
    assert!(check_download(&release, &file, &hash).is_ok());
    // Hashing failed: retry.
    let broken = |_: &Path| Err(anyhow!("shasum failed"));
    assert!(matches!(
        check_download(&release, &file, &broken),
        Err(Failure::Retry(_))
    ));
}

#[test]
fn a_download_of_another_file_rejects_the_build() {
    let dir = TempDir::new("download-bad");
    let release = release(7);
    let file = dir.path().join("dmg");
    std::fs::write(&file, b"abcd").unwrap();
    let other = |_: &Path| Ok("ffff".to_owned());
    match check_download(&release, &file, &other) {
        Err(Failure::Reject(version, e)) if version == v(7) => {
            assert!(format!("{e}").contains("SHA-256"), "{e}")
        }
        other => panic!("{other:?}"),
    }
    std::fs::write(&file, b"abcde").unwrap();
    let hash = |_: &Path| Ok("ab12".to_owned());
    assert!(matches!(
        check_download(&release, &file, &hash),
        Err(Failure::Reject(version, _)) if version == v(7)
    ));
}

#[test]
fn leftover_names_carry_the_pid() {
    assert_eq!(leftover("mount-123"), Some((Leftover::Mount, Some(123))));
    assert_eq!(
        leftover(&part_name("babysit-app-0.1.7-arm64.dmg", 42)),
        Some((Leftover::Part, Some(42)))
    );
    // Names of older versions, without a pid.
    assert_eq!(
        leftover("babysit-app-0.1.7-arm64.dmg.part"),
        Some((Leftover::Part, None))
    );
    assert_eq!(leftover("babysit-app-0.1.7-arm64.dmg"), None);
    assert_eq!(leftover("0.1.7"), None);
    assert_eq!(leftover(".lock"), None);
}

/// Only the leftovers of processes that no longer run are cleaned up:
/// another app process's download or mount in progress stays.
#[test]
fn leftovers_of_live_processes_are_kept() {
    let dir = TempDir::new("leftovers");
    for name in [
        "mount-100",
        "mount-200",
        "babysit-app-0.1.7-arm64.dmg.100.part",
        "babysit-app-0.1.7-arm64.dmg.200.part",
        "babysit-app-0.1.6-arm64.dmg.part",
        "babysit-app-0.1.7-arm64.dmg",
        ".lock",
    ] {
        std::fs::write(dir.path().join(name), b"").unwrap();
    }
    std::fs::create_dir(dir.path().join("0.1.7")).unwrap();
    let alive = |pid: u32| pid == 100;
    let mut found: Vec<(String, Leftover)> = leftovers(dir.path(), &alive)
        .into_iter()
        .map(|(p, k)| (p.file_name().unwrap().to_string_lossy().into_owned(), k))
        .collect();
    found.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        found,
        [
            (
                "babysit-app-0.1.6-arm64.dmg.part".to_owned(),
                Leftover::Part
            ),
            (
                "babysit-app-0.1.7-arm64.dmg.200.part".to_owned(),
                Leftover::Part
            ),
            ("mount-200".to_owned(), Leftover::Mount),
        ]
    );
}

#[test]
fn this_process_is_alive() {
    assert!(process_alive(std::process::id()));
    assert!(!process_alive(0));
    assert!(!process_alive(u32::MAX));
}

#[test]
fn other_versions_are_removed_under_the_lock() {
    let dir = TempDir::new("versions");
    for name in [
        "babysit-app-0.1.6-arm64.dmg",
        "babysit-app-0.1.7-arm64.dmg",
        "babysit-app-0.1.7-arm64.dmg.100.part",
        "notes.txt",
    ] {
        std::fs::write(dir.path().join(name), b"").unwrap();
    }
    // Staged apps of either scheme; directories that are no version stay.
    for name in ["0.1.6", "0.1.7", "0.2.0", "1.0", "0.2.0-beta"] {
        std::fs::create_dir(dir.path().join(name)).unwrap();
    }
    let lock = CacheLock::acquire(dir.path(), &|_| {}).unwrap();
    remove_other_versions(&lock, &release(7));
    assert_eq!(
        entries(dir.path()),
        [
            ".lock",
            "0.1.7",
            "0.2.0-beta",
            "1.0",
            "babysit-app-0.1.7-arm64.dmg",
            "babysit-app-0.1.7-arm64.dmg.100.part",
            "notes.txt"
        ]
    );
}

/// The cache lock is exclusive between open files (as between processes):
/// a second taker waits until the first lets go, and hears that it waits.
#[test]
fn the_cache_lock_waits_for_its_holder() {
    let dir = TempDir::new("lock");
    let held = CacheLock::acquire(dir.path(), &|_| {}).unwrap();
    let path = dir.path().to_path_buf();
    let (tx, rx) = mpsc::channel();
    let waiter = std::thread::spawn(move || {
        let progress_tx = tx.clone();
        let lock = CacheLock::acquire(&path, &move |line| {
            progress_tx.send(format!("waiting: {line}")).unwrap();
        })
        .unwrap();
        tx.send("locked".to_owned()).unwrap();
        drop(lock);
    });
    let first = rx.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(first.starts_with("waiting:"), "{first}");
    assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    drop(held);
    assert_eq!(rx.recv_timeout(Duration::from_secs(10)).unwrap(), "locked");
    waiter.join().unwrap();
}

// ---------------------------------------------------------------------------
// Installing

/// A staged app that is gone (the cache was cleared) is an install error
/// that asks for the update to be staged again; the bundle is unchanged.
#[test]
fn an_install_whose_staged_app_is_gone_asks_to_stage_it_again() {
    let dir = TempDir::new("install-gone");
    let bundle = dir.path().join("Applications/babysit.app");
    write_app(&bundle, "5", "old");
    let cache = dir.path().join("cache");
    // The whole cache directory is gone.
    let staged = Staged {
        version: v(7),
        app: cache.join("0.1.7/babysit.app"),
    };
    let err = install(&bundle, &staged).unwrap_err();
    assert!(matches!(err, InstallError::Staged(_)), "{err:?}");
    // Only the staged app is gone.
    std::fs::create_dir_all(cache.join("0.1.7")).unwrap();
    let err = install(&bundle, &staged).unwrap_err();
    assert!(matches!(err, InstallError::Staged(_)), "{err:?}");
    assert!(format!("{:#}", err.into_error()).contains("is gone"));
    assert_eq!(binary(&bundle), "old");
    assert_eq!(entries(&dir.path().join("Applications")), ["babysit.app"]);
}

/// What an install cut short left (a copy named after a process that no
/// longer runs) is found; another process's install in progress, and
/// anything else, is not.
#[test]
fn stale_copies_of_updates_are_those_of_ended_processes() {
    let dir = TempDir::new("incoming");
    for name in [
        incoming_name(100),
        incoming_name(200),
        ".babysit-app-update-x.app".into(),
        ".babysit-app-update-300".into(),
        "Babysit.app".into(),
    ] {
        std::fs::create_dir(dir.path().join(name)).unwrap();
    }
    let alive = |pid: u32| pid == 100;
    assert_eq!(
        stale_incoming(dir.path(), &alive),
        [dir.path().join(".babysit-app-update-200.app")]
    );
    assert!(stale_incoming(&dir.path().join("missing"), &alive).is_empty());
}

/// An install removes the copies earlier installs left behind, even when
/// it fails itself.
#[test]
fn an_install_removes_stale_copies_of_updates() {
    let dir = TempDir::new("install-stale");
    let apps = dir.path().join("Applications");
    let bundle = apps.join("Babysit.app");
    write_app(&bundle, "5", "old");
    // A pid no process has.
    let stale = apps.join(incoming_name(999_999_999));
    write_app(&stale, "7", "new");
    let staged = Staged {
        version: v(7),
        app: dir.path().join("cache/0.1.7/Babysit.app"),
    };
    let err = install(&bundle, &staged).unwrap_err();
    assert!(matches!(err, InstallError::Staged(_)), "{err:?}");
    assert_eq!(entries(&apps), ["Babysit.app"]);
    assert_eq!(binary(&bundle), "old");
}

/// The bundle's directory is the problem, not the staged app: no restage.
#[test]
fn an_install_into_a_missing_directory_is_another_error() {
    let dir = TempDir::new("install-dir");
    let staged = staged(7);
    let err = install(&dir.path().join("missing/babysit.app"), &staged).unwrap_err();
    assert!(matches!(err, InstallError::Other(_)), "{err:?}");
}

/// Where the file system can, the swap is one exchange: both directories
/// exist at every moment.
#[cfg(target_os = "linux")]
#[test]
fn exchange_swaps_two_directories() {
    let dir = TempDir::new("exchange");
    let a = dir.path().join("a.app");
    let b = dir.path().join("b.app");
    write_app(&a, "1", "a");
    write_app(&b, "2", "b");
    match exchange(&a, &b) {
        Ok(()) => {
            assert_eq!(binary(&a), "b");
            assert_eq!(binary(&b), "a");
        }
        // A file system without RENAME_EXCHANGE: swap takes the two-step
        // path (covered by the swap tests).
        Err(e) if exchange_unsupported(&e) => {}
        Err(e) => panic!("{e}"),
    }
    // Something missing: an error, nothing moved.
    let err = exchange(&a, &dir.path().join("missing.app")).unwrap_err();
    assert!(!exchange_unsupported(&err), "{err}");
    assert_eq!(entries(dir.path()), ["a.app", "b.app"]);
}

// ---------------------------------------------------------------------------
// Restarting

#[test]
fn relaunch_passes_the_environment_and_arguments() {
    let env = |var: &str| (var == "HOME").then(|| OsString::from("/Users/me"));
    let bundle = Path::new("/Applications/babysit.app");
    let args = [OsString::from("--ui"), OsString::from("/tmp/ui.json")];
    let cmd = relaunch_command(bundle, env, &args);
    assert_eq!(cmd.get_program(), OPEN);
    let got: Vec<_> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        got,
        [
            "--env",
            "HOME=/Users/me",
            "/Applications/babysit.app",
            "--args",
            "--ui",
            "/tmp/ui.json"
        ]
    );
    // No arguments: no --args.
    let cmd = relaunch_command(bundle, |_| None, &[]);
    let got: Vec<_> = cmd.get_args().collect();
    assert_eq!(got, ["/Applications/babysit.app"]);
}

#[test]
fn the_relaunch_helper_waits_for_the_process_to_end() {
    let dir = TempDir::new("after-exit");
    let marker = dir.path().join("opened");
    let mut app = Command::new("/bin/sleep").arg("1").spawn().unwrap();
    let mut touch = Command::new("/usr/bin/touch");
    touch.arg(&marker);
    let mut helper = after_exit_command(app.id(), Duration::from_secs(30), &touch)
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(400));
    assert!(!marker.exists(), "opened while the process still ran");
    app.wait().unwrap();
    assert!(helper.wait().unwrap().success());
    assert!(marker.exists());
}

#[test]
fn the_relaunch_helper_gives_up_waiting() {
    let dir = TempDir::new("after-exit-wait");
    let marker = dir.path().join("opened");
    let mut app = Command::new("/bin/sleep").arg("30").spawn().unwrap();
    let mut touch = Command::new("/usr/bin/touch");
    touch.arg(&marker);
    let status = after_exit_command(app.id(), Duration::from_millis(300), &touch)
        .status()
        .unwrap();
    let _ = app.kill();
    let _ = app.wait();
    assert!(status.success());
    assert!(marker.exists());
}

/// `babysit-app update` quits the running instances and reopens the app.
#[test]
fn restart_quits_the_instances_and_reopens_the_app() {
    let app = Path::new("/Applications/Babysit.app");
    let mut report = json!({});
    let reopened = std::cell::Cell::new(false);
    restart(
        &[10, 11],
        app,
        |_| true,
        || {
            reopened.set(true);
            Ok(())
        },
        &|_| {},
        &mut report,
    );
    assert!(reopened.get());
    assert_eq!(
        report,
        json!({ "stopped": [10, 11], "relaunched": true, "warnings": [] })
    );
}

/// The update is installed already: an instance that does not quit is a
/// warning (it keeps the old version until it restarts), not an error, and
/// the app is not reopened while the old instance runs.
#[test]
fn restart_warns_when_an_instance_does_not_quit() {
    let app = Path::new("/Applications/Babysit.app");
    let mut report = json!({});
    restart(
        &[10, 11],
        app,
        |pid| pid == 10,
        || panic!("reopened while pid 11 runs"),
        &|_| {},
        &mut report,
    );
    assert_eq!(report["stopped"], json!([10]));
    assert_eq!(report["relaunched"], json!(false));
    let warnings = report["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(
        warnings[0]
            .as_str()
            .unwrap()
            .starts_with("pid 11 did not quit"),
        "{warnings:?}"
    );
}

/// A reopen that fails after the instances quit is a warning too.
#[test]
fn restart_warns_when_the_app_cannot_be_reopened() {
    let app = Path::new("/Applications/Babysit.app");
    let mut report = json!({});
    restart(
        &[10],
        app,
        |_| true,
        || Err(anyhow!("open failed")),
        &|_| {},
        &mut report,
    );
    assert_eq!(
        report,
        json!({
            "stopped": [10],
            "relaunched": false,
            "warnings": ["could not reopen /Applications/Babysit.app: open failed"],
        })
    );
}

#[test]
fn relaunch_keeps_only_the_ui_definition_made_absolute() {
    let args = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();
    let cwd = Path::new("/Users/me/src");
    assert_eq!(
        relaunch_args(args(&["--ui", "ui.json", "--session", "abc"]), cwd),
        args(&["--ui", "/Users/me/src/ui.json"])
    );
    assert_eq!(
        relaunch_args(args(&["--host", "h", "--ui=/etc/ui.json"]), cwd),
        args(&["--ui", "/etc/ui.json"])
    );
    assert!(relaunch_args(args(&["--session", "abc"]), cwd).is_empty());
    assert!(relaunch_args(args(&[]), cwd).is_empty());
}

/// A download's progress is the size of its partial file, read while curl
/// runs: every new size once, growing, the last one the whole file.
#[test]
fn download_progress_comes_from_the_part_file_size() {
    use std::io::Write as _;
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = std::env::temp_dir().join(format!("babysit-app-part-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let part = dir.join(part_name("babysit-app-0.1.9-arm64.dmg", 1));
    let _ = std::fs::remove_file(&part);
    let done = AtomicBool::new(false);
    let sizes = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|s| {
        s.spawn(|| {
            std::thread::sleep(Duration::from_millis(30));
            let mut f = std::fs::File::create(&part).unwrap();
            for _ in 0..4 {
                f.write_all(&[0u8; 1000]).unwrap();
                f.flush().unwrap();
                std::thread::sleep(Duration::from_millis(30));
            }
            done.store(true, Ordering::SeqCst);
        });
        watch_part(
            &part,
            &|| done.load(Ordering::SeqCst),
            &|n| sizes.lock().unwrap().push(n),
            Duration::from_millis(5),
        );
    });
    let sizes = sizes.into_inner().unwrap();
    assert_eq!(sizes.first(), Some(&0), "no file yet: {sizes:?}");
    assert_eq!(sizes.last(), Some(&4000), "{sizes:?}");
    assert!(sizes.windows(2).all(|w| w[0] < w[1]), "{sizes:?}");
    assert!(sizes.len() >= 3, "seen growing: {sizes:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A check the user asked for reports the download (against the
/// release's size) and the verification; lines to tell are not reported.
#[test]
fn progress_of_a_check_names_the_version() {
    let release = Release {
        version: v(9),
        asset: "babysit-app-0.1.9-arm64.dmg".into(),
        url: "https://example.invalid/dmg".into(),
        size: 4000,
        sha256: None,
    };
    assert_eq!(progress_of(&release, Step::Say("Downloading")), None);
    assert_eq!(
        progress_of(
            &release,
            Step::Downloaded {
                received: 1000,
                total: 4000
            }
        ),
        Some(Progress::Downloading {
            version: "0.1.9".into(),
            received: 1000,
            total: 4000
        })
    );
    assert_eq!(
        progress_of(&release, Step::Verifying),
        Some(Progress::Verifying {
            version: "0.1.9".into()
        })
    );
}
