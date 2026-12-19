//! Updates of Babysit.app from GitHub Releases.
//!
//! Only when the app runs from an app bundle (`<X>.app/Contents/MacOS/babysit-app`)
//! with a numeric `CFBundleVersion` (a release build, see
//! `scripts/release.sh`); otherwise nothing here runs. A background thread
//! asks the GitHub API for the latest release shortly after launch, then
//! every 30 minutes, and when the window becomes active after 30 minutes
//! without a check, or at once for Check for Updates… in the app menu,
//! which reports its result either way (see [`Checker`]). When its version
//! X.Y.Z (tag `vX.Y.Z`, see [`Version`]) is greater than the running
//! bundle's `CFBundleShortVersionString`, it downloads the release's
//! `babysit-app-X.Y.Z-arm64.dmg` into `~/Library/Caches/babysit-app/updates`,
//! copies `Babysit.app` out of it and verifies the copy: a valid, strict
//! code signature that satisfies [`code_requirement`] (Apple's CA, team
//! `4TZUUASNPN`, identifier `dev.yusukeshib.babysit`),
//! `CFBundleShortVersionString` X.Y.Z with a numeric `CFBundleVersion`,
//! and accepted by Gatekeeper as notarized. Only then is it offered
//! ([`Staged`]); a build that fails any check is discarded and never
//! offered. A download that fails or is cut short, or a copy that fails,
//! is retried at the next check, and so is a build Gatekeeper refuses
//! although its signature passed (spctl may need Apple's online service),
//! up to [`GATEKEEPER_TRIES`] times.
//!
//! Installing ([`install`]) happens only when the user clicks Restart to
//! Update: leftovers of installs that were cut short are removed
//! ([`stale_incoming`]), the staged app is copied next to the running
//! bundle, its signature checked again against the same requirement
//! ([`verify`]), swapped in ([`swap`]: the bundle's `Contents` is replaced, so
//! the `.app` stays the same file and the Dock keeps it; one atomic
//! exchange where the volume supports it, else renames that put the old
//! `Contents` back when a step fails), a bundle still named `babysit.app`
//! is renamed `Babysit.app` ([`rename_legacy`]), and the app quits and is
//! reopened once it has ended ([`relaunch_after_exit`]). When the staged app
//! is gone by then, the update thread stages it again
//! ([`Checker::restage`]).
//!
//! The cache directory is shared by every babysit-app process (the app's
//! update thread, a second app, `babysit-app update`): each downloads into a
//! file of its own, and staging, removing other versions and copying a
//! staged app out to install it take turns under [`CacheLock`].
//!
//! `babysit-app update` ([`cli`]) runs the same steps from the command line:
//! the same release lookup, download and verification ([`prepare`]) and
//! install ([`install`]), then quits a running instance of that bundle and
//! reopens it.
//!
//! HTTP goes through `/usr/bin/curl`: the app has no HTTP client on macOS
//! (the `reqwest` in `Cargo.lock` is only built for other targets), and a
//! TLS stack for a request every 30 minutes is not worth its build time and
//! size, while curl is part of macOS and uses the system's certificates.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use serde::Deserialize;

/// The repository whose releases update the app.
const REPO: &str = "yusukeshib/babysit-app";
/// The Developer ID team every release is signed by.
pub const TEAM_ID: &str = "4TZUUASNPN";
/// The bundle identifier (and code signing identifier) of Babysit.app.
const BUNDLE_ID: &str = "dev.yusukeshib.babysit";
/// The app inside the release DMG, and the name an installed bundle gets.
/// The release DMG is HFS+ (case-insensitive), so builds from before the
/// rename, which look for `babysit.app` in it, still find it.
const APP_NAME: &str = "Babysit.app";
/// The bundle's name before it was `Babysit.app`; [`install`] renames a
/// bundle with exactly this name to [`APP_NAME`].
const LEGACY_APP_NAME: &str = "babysit.app";

/// The first check, after launch.
const FIRST_CHECK: Duration = Duration::from_secs(15);
/// Between checks. Short, so a release reaches running apps soon;
/// unauthenticated GitHub API requests are limited to 60 an hour per IP.
pub const INTERVAL: Duration = Duration::from_secs(30 * 60);
/// The first retry after a failed check (offline, rate limited); doubled
/// up to [`INTERVAL`] while checks keep failing.
pub const RETRY: Duration = Duration::from_secs(15 * 60);
/// The least time between checks started by the window becoming active.
pub const ACTIVATION_THROTTLE: Duration = Duration::from_secs(5 * 60);

const CURL: &str = "/usr/bin/curl";
const HDIUTIL: &str = "/usr/bin/hdiutil";
const DITTO: &str = "/usr/bin/ditto";
const CODESIGN: &str = "/usr/bin/codesign";
const SPCTL: &str = "/usr/sbin/spctl";
const PLUTIL: &str = "/usr/bin/plutil";
const SHASUM: &str = "/usr/bin/shasum";
const OPEN: &str = "/usr/bin/open";

/// A release version `major.minor.patch`: the Cargo workspace version a
/// release is cut from, its tag `v<version>` and the app's
/// `CFBundleShortVersionString`. Releases are ordered by it. Releases of
/// the earlier scheme, `v0.1.<N>` with N the commit count, are versions
/// like any other (0.1.N).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl Version {
    /// `major.minor.patch`: exactly three non-empty components of ASCII
    /// digits (no pre-release or build metadata).
    pub fn parse(s: &str) -> Option<Version> {
        let mut parts = s.split('.').map(|p| {
            (!p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
                .then(|| p.parse::<u64>().ok())
                .flatten()
        });
        let version = Version {
            major: parts.next()??,
            minor: parts.next()??,
            patch: parts.next()??,
        };
        parts.next().is_none().then_some(version)
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// The running app bundle.
#[derive(Debug, Clone, PartialEq)]
pub struct Bundle {
    /// `…/Babysit.app`.
    pub path: PathBuf,
    /// Its `CFBundleShortVersionString`.
    pub version: Version,
}

impl Bundle {
    /// The bundle the app runs from, when it runs from one that can be
    /// updated: not a plain binary (`cargo run`), not a translocated copy
    /// (read-only), with a numeric `CFBundleVersion` (what marks a release
    /// build: a local `scripts/bundle.sh` build has the Cargo version
    /// there) and a [`Version`] as its `CFBundleShortVersionString`.
    pub fn running() -> Option<Bundle> {
        let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
        let path = bundle_of_executable(&exe)?;
        if path
            .components()
            .any(|c| c.as_os_str() == "AppTranslocation")
        {
            log(format!(
                "{} runs translocated (read-only); move it to Applications to get updates",
                path.display()
            ));
            return None;
        }
        match bundle_version(&path) {
            Ok(version) => Some(Bundle { path, version }),
            Err(e) => {
                log(format!("no update checks for {}: {e:#}", path.display()));
                None
            }
        }
    }
}

/// The bundle of an executable at `<X>.app/Contents/MacOS/babysit-app`.
pub fn bundle_of_executable(exe: &Path) -> Option<PathBuf> {
    if exe.file_name()? != "babysit-app" {
        return None;
    }
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    let app = contents.parent()?;
    let is_app = app.extension().is_some_and(|e| e == "app");
    (macos.file_name()? == "MacOS" && contents.file_name()? == "Contents" && is_app)
        .then(|| app.to_path_buf())
}

/// The string value of `key` in an XML property list.
pub fn plist_string<'a>(plist: &'a str, key: &str) -> Option<&'a str> {
    let tag = format!("<key>{key}</key>");
    let start = plist.find(&tag)? + tag.len();
    let rest = plist[start..].trim_start();
    let value = rest.strip_prefix("<string>")?;
    let end = value.find("</string>")?;
    Some(value[..end].trim())
}

/// The version of the release build at `app`: its
/// `CFBundleShortVersionString`, when its `CFBundleVersion` is a build
/// number (numeric), which only release builds have.
pub fn bundle_version(app: &Path) -> Result<Version> {
    let path = app.join("Contents/Info.plist");
    let xml = read_plist(&path)?;
    let build = plist_string(&xml, "CFBundleVersion")
        .with_context(|| format!("no CFBundleVersion in {}", path.display()))?;
    ensure!(
        !build.is_empty() && build.bytes().all(|b| b.is_ascii_digit()),
        "CFBundleVersion {build:?} is not a release build number"
    );
    let version = plist_string(&xml, "CFBundleShortVersionString")
        .with_context(|| format!("no CFBundleShortVersionString in {}", path.display()))?;
    Version::parse(version)
        .with_context(|| format!("CFBundleShortVersionString {version:?} is not a release version"))
}

/// The property list at `path` as XML.
fn read_plist(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    // A binary property list (bundle.sh writes XML, but a copy may have
    // been converted) is converted to XML first.
    let xml = if bytes.starts_with(b"bplist") {
        let out = run(Command::new(PLUTIL).args([
            OsStr::new("-convert"),
            OsStr::new("xml1"),
            OsStr::new("-o"),
            OsStr::new("-"),
            path.as_os_str(),
        ]))?;
        String::from_utf8_lossy(&out.stdout).into_owned()
    } else {
        String::from_utf8_lossy(&bytes).into_owned()
    };
    Ok(xml)
}

// ---------------------------------------------------------------------------
// Releases

/// A release with its arm64 DMG.
#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    /// Of its tag `v<version>`.
    pub version: Version,
    /// The DMG's name, download URL, size and SHA-256 (when GitHub reports
    /// a digest).
    pub asset: String,
    pub url: String,
    pub size: u64,
    pub sha256: Option<String>,
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    size: u64,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    digest: Option<String>,
}

/// The version of a release tag `v<major>.<minor>.<patch>`.
pub fn tag_version(tag: &str) -> Option<Version> {
    Version::parse(tag.strip_prefix('v')?)
}

/// The release in `json` (GitHub's `releases/latest`) when it is newer than
/// version `than` and has the arm64 DMG; `None` for an older or equal
/// version or no usable release (see [`latest_release`]).
#[cfg(test)]
pub fn newer_release(json: &[u8], than: Version) -> Result<Option<Release>> {
    Ok(latest_release(json)?.filter(|r| is_update(than, r)))
}

/// Whether `release` updates version `installed`.
pub fn is_update(installed: Version, release: &Release) -> bool {
    release.version > installed
}

/// The release in `json` (one release of GitHub's API) with its arm64 DMG;
/// `None` for a draft, a prerelease, a tag that is not `v<version>` (see
/// [`tag_version`]), or no uploaded DMG.
#[cfg(test)]
pub fn latest_release(json: &[u8]) -> Result<Option<Release>> {
    let release: GhRelease = serde_json::from_slice(json).context("parsing the release")?;
    Ok(usable_release(release))
}

/// The release with the greatest version among those in `json` (GitHub's
/// `releases` list) that [`latest_release`] would take; `None` when there
/// is none.
///
/// The list, not `releases/latest`: GitHub's latest release stays a
/// `v0.1.<N>` bridge release, the only kind that apps from before
/// [`Version`] (0.1.167 and older, which read `releases/latest` and only
/// understand `v0.1.<N>` tags) and 0.1.168 (which reads `releases/latest`)
/// can update to; newer releases are published without being marked
/// latest, and apps from the bridge on find them here.
pub fn newest_release(json: &[u8]) -> Result<Option<Release>> {
    let releases: Vec<GhRelease> = serde_json::from_slice(json).context("parsing the releases")?;
    Ok(releases
        .into_iter()
        .filter_map(usable_release)
        .max_by_key(|r| r.version))
}

/// `release` with its arm64 DMG, see [`latest_release`].
fn usable_release(release: GhRelease) -> Option<Release> {
    if release.draft || release.prerelease {
        return None;
    }
    let version = tag_version(&release.tag_name)?;
    let name = format!("babysit-app-{version}-arm64.dmg");
    let asset = release
        .assets
        .into_iter()
        .find(|a| a.name == name && a.state.as_deref().is_none_or(|s| s == "uploaded"))?;
    let sha256 = asset
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
        .map(str::to_ascii_lowercase);
    Some(Release {
        version,
        asset: asset.name,
        url: asset.browser_download_url,
        size: asset.size,
        sha256,
    })
}

// ---------------------------------------------------------------------------
// Checking, downloading and verifying

/// A verified update, staged for [`install`].
#[derive(Debug, Clone, PartialEq)]
pub struct Staged {
    pub version: Version,
    /// The verified `Babysit.app`.
    pub app: PathBuf,
}

/// Why a check found no update.
#[derive(Debug)]
pub enum Failure {
    /// Try again later (offline, rate limited, a download that failed, was
    /// cut short or removed, a DMG that could not be mounted or copied).
    Retry(anyhow::Error),
    /// This version failed verification (a download larger than the
    /// release's or with another SHA-256, the signature, team,
    /// notarization or version): never offer it.
    Reject(Version, anyhow::Error),
    /// Gatekeeper refused this version although its signature passed
    /// ([`Assessment::Refused`]). That can be transient (spctl asks Apple
    /// online), so the update thread retries it like [`Failure::Retry`],
    /// and rejects the version once Gatekeeper refused it
    /// [`GATEKEEPER_TRIES`] times ([`Checks::finish`]).
    Gatekeeper(Version, anyhow::Error),
}

/// How many times Gatekeeper may refuse a build whose signature passed
/// before the update thread rejects it.
pub const GATEKEEPER_TRIES: u32 = 3;

impl Failure {
    pub fn into_error(self) -> anyhow::Error {
        match self {
            Failure::Retry(e) => e,
            Failure::Reject(version, e) => e.context(format!("{version} failed verification")),
            Failure::Gatekeeper(version, e) => e.context(format!(
                "Gatekeeper refused {version} (this can pass; try again later)"
            )),
        }
    }
}

/// What a check found, reported to the window.
#[derive(Debug, Clone, PartialEq)]
pub enum Report {
    /// A verified update newer than the last one offered (any check).
    Ready(Staged),
    /// Nothing newer than the newest version offered or running; `version`
    /// is the running one (`X.Y.Z`). Only for [`Checker::check_now`].
    UpToDate { version: String },
    /// The check failed. Only for [`Checker::check_now`] (periodic checks
    /// only log failures).
    Failed(String),
    /// How the check is going while it downloads and verifies a newer
    /// version. Only for [`Checker::check_now`] (periodic checks stay
    /// silent until a build is verified).
    Progress(Progress),
}

/// How a check the user asked for is going ([`Report::Progress`]).
#[derive(Debug, Clone, PartialEq)]
pub enum Progress {
    /// `version`'s DMG has `received` of `total` bytes (`total` 0:
    /// unknown).
    Downloading {
        version: String,
        received: u64,
        total: u64,
    },
    /// `version` is downloaded and being verified and staged.
    Verifying { version: String },
}

/// A request to the update thread.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Request {
    /// The window became active (see [`Checker::activated`]).
    Activated,
    /// Check for Updates…: check at once and report the result.
    CheckNow,
    /// The offered update could not be installed because its staged app is
    /// gone or broken (see [`Checker::restage`]).
    Restage,
}

/// Checks for updates of `bundle` on a background thread for as long as
/// the app runs; `report` gets every verified update newer than the last,
/// and the result of every check asked for with [`Checker::check_now`].
/// The returned [`Checker`] asks for an early check when the app becomes
/// active, or for one at once.
pub fn spawn(bundle: Bundle, report: impl Fn(Report) + Send + 'static) -> Checker {
    let (checker, rx) = Checker::channel();
    let spawned = std::thread::Builder::new()
        .name("babysit-app-update".into())
        .spawn(move || check_forever(bundle, rx, report));
    if let Err(e) = spawned {
        log(format!("could not start the update thread: {e}"));
    }
    checker
}

/// Sends [`Request`]s to the update thread.
#[derive(Clone)]
pub struct Checker {
    tx: mpsc::Sender<Request>,
}

impl Checker {
    /// A checker and the receiving end its requests go to.
    pub fn channel() -> (Checker, mpsc::Receiver<Request>) {
        let (tx, rx) = mpsc::channel();
        (Checker { tx }, rx)
    }

    /// The window became active: the update thread checks now when the
    /// last successful check is [`INTERVAL`] old or older (a Mac that slept
    /// does not run the periodic timer) and no check started in the last
    /// [`ACTIVATION_THROTTLE`] (see [`activation_due`]).
    pub fn activated(&self) {
        let _ = self.tx.send(Request::Activated);
    }

    /// Check for Updates…: the update thread checks at once (also before
    /// the first periodic check) and reports the result, whatever it is.
    /// False when the thread is gone (no report will come).
    pub fn check_now(&self) -> bool {
        self.tx.send(Request::CheckNow).is_ok()
    }

    /// The offered update could not be installed because its staged app is
    /// gone or no longer verifies (the cache was cleared, or another
    /// app process staged a newer build in its place): the update thread
    /// forgets what it offered and checks at once, so the latest build is
    /// staged and offered again. False when the thread is gone.
    pub fn restage(&self) -> bool {
        self.tx.send(Request::Restage).is_ok()
    }
}

/// Whether the window becoming active at `now` starts a check: the last
/// check that reached GitHub (`checked`) is at least [`INTERVAL`] old (or
/// none did yet), and the last attempt (`attempted`) at least
/// [`ACTIVATION_THROTTLE`] old. Wall-clock times, so time asleep counts; a
/// time in the future (the clock was set back) counts as just now.
pub fn activation_due(
    now: SystemTime,
    checked: Option<SystemTime>,
    attempted: Option<SystemTime>,
) -> bool {
    let age = |t: Option<SystemTime>| t.map(|t| now.duration_since(t).unwrap_or(Duration::ZERO));
    age(checked).is_none_or(|a| a >= INTERVAL)
        && age(attempted).is_none_or(|a| a >= ACTIVATION_THROTTLE)
}

/// `~/Library/Caches/babysit-app/updates`.
pub fn cache_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    home.join("Library/Caches/babysit-app/updates")
}

fn check_forever(bundle: Bundle, requests: mpsc::Receiver<Request>, report: impl Fn(Report)) {
    let dir = cache_dir();
    let mut checks = Checks::new(bundle.version);
    // Activations before the first check are dropped: it is recent. Check
    // for Updates… does not wait for it.
    let mut wake = wait_for_first(&requests);
    // The last check that reached GitHub, and the last attempt.
    let mut checked = None;
    let mut attempted;
    loop {
        if wake == Wake::Restage {
            checks.restage();
        }
        attempted = Some(SystemTime::now());
        let manual = wake == Wake::CheckNow;
        let result = check(
            checks.offered,
            &checks.rejected,
            fetch_latest(),
            |release| {
                prepare(release, &dir, &|step| {
                    if let Some(p) = manual.then(|| progress_of(release, step)).flatten() {
                        report(Report::Progress(p));
                    }
                })
            },
        );
        if !matches!(result, Err(Failure::Retry(_) | Failure::Gatekeeper(..))) {
            checked = attempted;
        }
        let (message, wait) = checks.finish(result, wake == Wake::CheckNow);
        if let Some(message) = message {
            report(message);
        }
        wake = wait_for_next(&requests, wait, checked, attempted);
    }
}

/// What a check the user asked for reports of `step` of preparing
/// `release` (nothing for a line to tell).
fn progress_of(release: &Release, step: Step<'_>) -> Option<Progress> {
    let version = release.version.to_string();
    match step {
        Step::Say(_) => None,
        Step::Downloaded { received, total } => Some(Progress::Downloading {
            version,
            received,
            total,
        }),
        Step::Verifying => Some(Progress::Verifying { version }),
    }
}

/// Why the update thread checks now.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Wake {
    /// The wait ran out, or the window became active and a check was due.
    Due,
    /// Check for Updates…: the result is reported, whatever it is.
    CheckNow,
    /// [`Request::Restage`]: what was offered is forgotten first.
    Restage,
}

/// What the update thread keeps between checks.
struct Checks {
    /// The running version.
    running: Version,
    /// The newest version offered (or running): only newer ones are
    /// offered.
    offered: Version,
    /// The versions that failed verification, with why: never offered
    /// again, and Check for Updates… says why when the latest is one of
    /// them.
    rejected: HashMap<Version, String>,
    /// How many times Gatekeeper refused each version whose signature
    /// passed ([`Failure::Gatekeeper`]).
    refused: HashMap<Version, u32>,
    /// The wait after the next failed check.
    retry: Duration,
}

impl Checks {
    fn new(running: Version) -> Checks {
        Checks {
            running,
            offered: running,
            rejected: HashMap::new(),
            refused: HashMap::new(),
            retry: RETRY,
        }
    }

    /// Forgets what was offered ([`Request::Restage`]): the next check
    /// stages the latest build and reports it again.
    fn restage(&mut self) {
        log("the offered update is gone, staging it again");
        self.offered = self.running;
    }

    /// Takes the result of a check: what to report to the window (a newly
    /// verified build always, anything else only for a check the user
    /// asked for, `manual`) and how long to wait for the next check. A
    /// Gatekeeper refusal is retried as long as the build has had fewer
    /// than [`GATEKEEPER_TRIES`] of them, and rejects it at the last.
    fn finish(
        &mut self,
        result: Result<Option<Staged>, Failure>,
        manual: bool,
    ) -> (Option<Report>, Duration) {
        match result {
            Ok(Some(staged)) => {
                log(format!(
                    "{} is verified and ready ({})",
                    staged.version,
                    staged.app.display()
                ));
                self.offered = staged.version;
                self.retry = RETRY;
                (Some(Report::Ready(staged)), INTERVAL)
            }
            Ok(None) => {
                self.retry = RETRY;
                let version = self.running.to_string();
                (manual.then_some(Report::UpToDate { version }), INTERVAL)
            }
            Err(Failure::Retry(e)) => {
                log(format!(
                    "check failed, retrying in {} min: {e:#}",
                    self.retry.as_secs() / 60
                ));
                let wait = self.retry;
                self.retry = (self.retry * 2).min(INTERVAL);
                (manual.then(|| Report::Failed(format!("{e:#}"))), wait)
            }
            Err(Failure::Reject(version, e)) => {
                if !self.rejected.contains_key(&version) {
                    log(format!(
                        "{version} discarded, it failed verification: {e:#}"
                    ));
                }
                let reason = self.rejected.entry(version).or_insert(format!("{e:#}"));
                self.retry = RETRY;
                let failed = || Report::Failed(format!("{version} failed verification: {reason}"));
                (manual.then(failed), INTERVAL)
            }
            Err(Failure::Gatekeeper(version, e)) => {
                let tries = self.refused.entry(version).or_insert(0);
                *tries += 1;
                let failure = if *tries >= GATEKEEPER_TRIES {
                    Failure::Reject(
                        version,
                        e.context(format!("Gatekeeper refused it {GATEKEEPER_TRIES} times")),
                    )
                } else {
                    Failure::Retry(e.context(format!(
                        "Gatekeeper refused {version} ({tries} of {GATEKEEPER_TRIES} tries)"
                    )))
                };
                self.finish(Err(failure), manual)
            }
        }
    }
}

/// Waits [`FIRST_CHECK`] (activations are dropped), or less on
/// [`Request::CheckNow`] or [`Request::Restage`].
fn wait_for_first(requests: &mpsc::Receiver<Request>) -> Wake {
    let deadline = Instant::now() + FIRST_CHECK;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match requests.recv_timeout(left) {
            Ok(Request::CheckNow) => return Wake::CheckNow,
            Ok(Request::Restage) => return Wake::Restage,
            Ok(Request::Activated) => {}
            Err(RecvTimeoutError::Timeout) => return Wake::Due,
            Err(RecvTimeoutError::Disconnected) => {
                std::thread::sleep(left);
                return Wake::Due;
            }
        }
    }
}

/// Waits `wait`, or less when the window becomes active and a check is
/// due (see [`activation_due`]), Check for Updates… asks for one, or an
/// install asks to stage the update again.
fn wait_for_next(
    requests: &mpsc::Receiver<Request>,
    wait: Duration,
    checked: Option<SystemTime>,
    attempted: Option<SystemTime>,
) -> Wake {
    let deadline = Instant::now() + wait;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match requests.recv_timeout(left) {
            Ok(Request::CheckNow) => {
                log("Check for Updates, checking now");
                return Wake::CheckNow;
            }
            Ok(Request::Restage) => return Wake::Restage,
            Ok(Request::Activated) if activation_due(SystemTime::now(), checked, attempted) => {
                log("the app became active, checking now");
                return Wake::Due;
            }
            Ok(Request::Activated) => {}
            Err(RecvTimeoutError::Timeout) => return Wake::Due,
            // The window is gone: only the timer remains.
            Err(RecvTimeoutError::Disconnected) => {
                std::thread::sleep(left);
                return Wake::Due;
            }
        }
    }
}

/// One check, given the latest release (or why it could not be read): the
/// release staged by `prepare` when it is newer than `than`, `None` when
/// it is not, and the rejection again for a version that failed
/// verification before (so Check for Updates… says why instead of "up to
/// date", while periodic checks stay quiet and do not download it again).
fn check(
    than: Version,
    rejected: &HashMap<Version, String>,
    latest: Result<Option<Release>>,
    prepare: impl FnOnce(&Release) -> Result<Staged, Failure>,
) -> Result<Option<Staged>, Failure> {
    let release = match latest.map_err(Failure::Retry)? {
        Some(r) if is_update(than, &r) => r,
        _ => return Ok(None),
    };
    if let Some(reason) = rejected.get(&release.version) {
        return Err(Failure::Reject(release.version, anyhow!("{reason}")));
    }
    prepare(&release).map(Some)
}

/// The newest release (GitHub API, unauthenticated) among the most recent
/// ones, see [`newest_release`].
pub fn fetch_latest() -> Result<Option<Release>> {
    let url = format!("https://api.github.com/repos/{REPO}/releases?per_page=30");
    let json = curl(&url, None, Duration::from_secs(60))?;
    newest_release(&json)
}

/// A step of [`prepare`], for its `progress`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Step<'a> {
    /// A line to tell (the CLI prints it).
    Say(&'a str),
    /// The download has `received` of `total` bytes (the release's size;
    /// 0: unknown), from the size of its partial file.
    Downloaded { received: u64, total: u64 },
    /// The download is complete: verifying and staging it.
    Verifying,
}

/// How often the size of a download's partial file is read.
const DOWNLOAD_POLL: Duration = Duration::from_millis(250);

/// Downloads `release` into `dir`, copies its app out and verifies it
/// (see [`verify`]); `progress` gets every step. A build that fails
/// verification is removed again.
///
/// The download goes to a file of this process's own; reusing a DMG that
/// is there already, putting the download in its place, staging and
/// removing other versions happen under [`CacheLock`], so another app process
/// process never removes or replaces what this one uses.
pub fn prepare(
    release: &Release,
    dir: &Path,
    progress: &dyn Fn(Step<'_>),
) -> Result<Staged, Failure> {
    let say = |m: &str| progress(Step::Say(m));
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating {}", dir.display()))
        .map_err(Failure::Retry)?;
    clean_leftovers(dir);
    let dmg = dir.join(&release.asset);
    let reusable = {
        let lock = CacheLock::acquire(dir, &say).map_err(Failure::Retry)?;
        check_download(release, &dmg, &shasum)
            .is_ok()
            .then_some(lock)
    };
    let lock = match reusable {
        Some(lock) => lock,
        None => {
            say(&format!("Downloading {}", release.asset));
            let total = release.size;
            let part = download(release, dir, &|received| {
                progress(Step::Downloaded { received, total })
            })?;
            let lock = CacheLock::acquire(dir, &say).map_err(Failure::Retry)?;
            if let Err(e) = std::fs::rename(&part, &dmg) {
                let _ = std::fs::remove_file(&part);
                let e = anyhow!(e).context(format!("renaming {}", part.display()));
                return Err(Failure::Retry(e));
            }
            lock
        }
    };
    say("Verifying (signature, team, notarization, version)");
    progress(Step::Verifying);
    let staged = stage(&lock, release, &dmg).inspect_err(|_| {
        let _ = std::fs::remove_file(&dmg);
        let _ = std::fs::remove_dir_all(dir.join(release.version.to_string()));
    })?;
    remove_other_versions(&lock, release);
    say(&format!("Verified {}", staged.app.display()));
    Ok(staged)
}

/// Downloads the release's DMG into a file of this process's own in
/// `dir` ([`part_name`]) and checks it ([`check_download`]); the file is
/// removed when that fails. `received` hears the file's size as it grows
/// (see [`watch_part`]).
fn download(release: &Release, dir: &Path, received: &dyn Fn(u64)) -> Result<PathBuf, Failure> {
    let part = dir.join(part_name(&release.asset, std::process::id()));
    let fetched = std::thread::scope(|scope| {
        let curl = scope.spawn(|| curl(&release.url, Some(&part), Duration::from_secs(30 * 60)));
        watch_part(&part, &|| curl.is_finished(), received, DOWNLOAD_POLL);
        curl.join()
            .unwrap_or_else(|_| Err(anyhow!("the download thread panicked")))
    });
    let downloaded = fetched
        .map_err(Failure::Retry)
        .and_then(|_| check_download(release, &part, &shasum));
    if let Err(e) = downloaded {
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    Ok(part)
}

/// Reads the size of the partial download `part` every `every` until
/// `done`, telling `received` each new size (the file may not exist yet),
/// and once more at the end.
fn watch_part(part: &Path, done: &dyn Fn() -> bool, received: &dyn Fn(u64), every: Duration) {
    let mut told = None;
    let mut tell = || {
        let size = std::fs::metadata(part).map(|m| m.len()).unwrap_or(0);
        if told != Some(size) {
            told = Some(size);
            received(size);
        }
    };
    tell();
    while !done() {
        std::thread::sleep(every);
        tell();
    }
    tell();
}

/// `<asset>.<pid>.part`: the partial download of process `pid`.
fn part_name(asset: &str, pid: u32) -> String {
    format!("{asset}.{pid}.part")
}

/// Checks a downloaded DMG against the release: its size, and its SHA-256
/// (`sha256`) when the release has one. A file that is gone or shorter
/// (cut short, or removed by another process) is worth another try; a
/// longer file or another hash is not the release's DMG, and the build is
/// rejected.
fn check_download(
    release: &Release,
    file: &Path,
    sha256: &dyn Fn(&Path) -> Result<String>,
) -> Result<(), Failure> {
    let size = std::fs::metadata(file)
        .with_context(|| format!("reading {}", file.display()))
        .map_err(Failure::Retry)?
        .len();
    if size != release.size {
        let e = anyhow!(
            "{} has {size} bytes, the release says {}",
            release.asset,
            release.size
        );
        return Err(if size < release.size {
            Failure::Retry(e)
        } else {
            Failure::Reject(release.version, e)
        });
    }
    if let Some(expected) = &release.sha256 {
        let actual = sha256(file).map_err(Failure::Retry)?;
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(Failure::Reject(
                release.version,
                anyhow!(
                    "{} has SHA-256 {actual}, the release says {expected}",
                    release.asset
                ),
            ));
        }
    }
    Ok(())
}

/// The SHA-256 of `file` in hex (`shasum -a 256`).
fn shasum(file: &Path) -> Result<String> {
    let out = run(Command::new(SHASUM)
        .args([OsStr::new("-a"), OsStr::new("256")])
        .arg(file))?;
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(text
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_owned())
}

/// Copies `Babysit.app` out of the DMG into `<dir>/<version>/` and
/// verifies it ([`verify`], then [`assess`]). Mounting or copying that
/// fails is retried later, and so is a Gatekeeper refusal of a copy whose
/// signature passed, a limited number of times ([`Failure::Gatekeeper`]);
/// any other failed check rejects the build.
fn stage(lock: &CacheLock, release: &Release, dmg: &Path) -> Result<Staged, Failure> {
    let version = release.version;
    let stage = lock.dir.join(version.to_string());
    let app = stage.join(APP_NAME);
    copy_out(&lock.dir, dmg, &stage, &app).map_err(Failure::Retry)?;
    verify(&app, version).map_err(|e| Failure::Reject(version, e))?;
    match assess(&app) {
        Assessment::Notarized => {}
        Assessment::Refused(e) => return Err(Failure::Gatekeeper(version, e)),
        Assessment::NotNotarized(e) => return Err(Failure::Reject(version, e)),
    }
    Ok(Staged { version, app })
}

/// Mounts `dmg` (at `<dir>/mount-<pid>`) and copies its `Babysit.app` to
/// `app` in a fresh `stage` directory.
fn copy_out(dir: &Path, dmg: &Path, stage: &Path, app: &Path) -> Result<()> {
    if stage.exists() {
        std::fs::remove_dir_all(stage).with_context(|| format!("removing {}", stage.display()))?;
    }
    std::fs::create_dir_all(stage)?;
    let mount = dir.join(format!("mount-{}", std::process::id()));
    std::fs::create_dir_all(&mount)?;
    run(Command::new(HDIUTIL)
        .args([
            "attach",
            "-nobrowse",
            "-readonly",
            "-noautoopen",
            "-quiet",
            "-mountpoint",
        ])
        .arg(&mount)
        .arg(dmg))
    .context("mounting the DMG")?;
    let copied = run(Command::new(DITTO).arg(mount.join(APP_NAME)).arg(app));
    detach(&mount);
    copied.context("copying Babysit.app out of the DMG")?;
    Ok(())
}

fn detach(mount: &Path) {
    let quiet = run(Command::new(HDIUTIL).args(["detach", "-quiet"]).arg(mount));
    if quiet.is_err()
        && let Err(e) = run(Command::new(HDIUTIL)
            .args(["detach", "-force", "-quiet"])
            .arg(mount))
    {
        log(format!("could not detach {}: {e:#}", mount.display()));
        return;
    }
    let _ = std::fs::remove_dir(mount);
}

/// Exclusive use of the DMGs and staged apps in the cache directory: an
/// advisory lock (`flock`) on its `.lock` file that every babysit-app process
/// takes while it stages a build and removes other versions
/// ([`prepare`]), and while [`install`] copies a staged app out. So no
/// process removes or replaces what another one is reading. The lock ends
/// with the process: a crash leaves none behind.
pub struct CacheLock {
    dir: PathBuf,
    _file: File,
}

impl CacheLock {
    /// Waits for the lock on `dir`; `progress` hears when another process
    /// holds it.
    fn acquire(dir: &Path, progress: &dyn Fn(&str)) -> Result<CacheLock> {
        let path = dir.join(".lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                progress("Waiting for another babysit-app process to finish staging or installing");
                file.lock()
                    .with_context(|| format!("locking {}", path.display()))?;
            }
            Err(TryLockError::Error(e)) => {
                return Err(anyhow!(e).context(format!("locking {}", path.display())));
            }
        }
        Ok(CacheLock {
            dir: dir.to_path_buf(),
            _file: file,
        })
    }
}

/// What a check that was cut short (the app quit or crashed) can leave in
/// the cache directory.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Leftover {
    /// `mount-<pid>`, where the DMG is mounted while its app is copied.
    Mount,
    /// `<asset>.<pid>.part` ([`part_name`]), a download.
    Part,
}

/// What `name` in the cache directory is, when a check can leave it
/// behind, and the pid of the process it belongs to (none for names that
/// older versions of the app used).
fn leftover(name: &str) -> Option<(Leftover, Option<u32>)> {
    if let Some(pid) = name.strip_prefix("mount-") {
        return Some((Leftover::Mount, pid.parse().ok()));
    }
    let stem = name.strip_suffix(".part")?;
    let pid = stem.rsplit_once('.').and_then(|(_, pid)| pid.parse().ok());
    Some((Leftover::Part, pid))
}

/// The leftovers in `dir` of processes that no longer run (`alive` says
/// which do): another app process's download or mount in progress is kept.
fn leftovers(dir: &Path, alive: &dyn Fn(u32) -> bool) -> Vec<(PathBuf, Leftover)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let (kind, pid) = leftover(&entry.file_name().to_string_lossy())?;
            (!pid.is_some_and(alive)).then(|| (entry.path(), kind))
        })
        .collect()
}

/// Removes the mount points and partial downloads that checks of
/// processes that no longer run left behind.
fn clean_leftovers(dir: &Path) {
    for (path, kind) in leftovers(dir, &process_alive) {
        match kind {
            Leftover::Mount => {
                // Unmounted already: detach fails and only the empty
                // directory is removed.
                let _ = run(Command::new(HDIUTIL)
                    .args(["detach", "-force", "-quiet"])
                    .arg(&path));
                let _ = std::fs::remove_dir(&path);
            }
            Leftover::Part => {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

/// Whether process `pid` runs (`kill(pid, 0)`; one of another user counts).
fn process_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 sends nothing; it only checks that the process
    // exists and may be signalled.
    pid > 0
        && (unsafe { libc::kill(pid, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

/// Removes the DMGs and staged apps (directories named after their
/// [`Version`]) of other versions than `release`.
fn remove_other_versions(lock: &CacheLock, release: &Release) {
    let Ok(entries) = std::fs::read_dir(&lock.dir) else {
        return;
    };
    let version = release.version.to_string();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == release.asset.as_str() || name == version.as_str() {
            continue;
        }
        let path = entry.path();
        if name.starts_with("babysit-app-") && name.ends_with(".dmg") {
            let _ = std::fs::remove_file(&path);
        } else if Version::parse(&name).is_some() && path.is_dir() {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

/// The code requirement a release satisfies, as `codesign -R` takes it
/// (`=` and the requirement's text): a certificate chain to Apple's root
/// (`anchor apple generic`), a leaf certificate of team [`TEAM_ID`] (its
/// subject's organizational unit) and the identifier [`BUNDLE_ID`].
/// codesign checks it against the signature itself, so neither can be
/// claimed by a signature that does not have them.
pub fn code_requirement() -> String {
    format!(
        "=anchor apple generic and certificate leaf[subject.OU] = \"{TEAM_ID}\" and identifier \"{BUNDLE_ID}\""
    )
}

/// Checks that `app` is a Babysit.app release build of `version` signed by
/// the release team: a valid, strict signature of the whole bundle that
/// satisfies [`code_requirement`], `CFBundleShortVersionString` `version`
/// and a numeric `CFBundleVersion` ([`bundle_version`]). Whether
/// Gatekeeper accepts it is [`assess`].
pub fn verify(app: &Path, version: Version) -> Result<()> {
    run(Command::new(CODESIGN)
        .args(["--verify", "--deep", "--strict", "-R"])
        .arg(code_requirement())
        .arg(app))
    .with_context(|| {
        format!("codesign --verify: no valid signature by team {TEAM_ID} as {BUNDLE_ID}")
    })?;
    check_version(app, version)
}

/// Checks that `app` is a release build ([`bundle_version`]) of `version`.
fn check_version(app: &Path, version: Version) -> Result<()> {
    let actual = bundle_version(app)?;
    ensure!(
        actual == version,
        "its CFBundleShortVersionString is {actual}, not {version}"
    );
    Ok(())
}

/// How Gatekeeper judges an app whose signature [`verify`] accepted.
#[derive(Debug)]
pub enum Assessment {
    /// Accepted as notarized.
    Notarized,
    /// spctl refused it or failed. That can pass: without a stapled ticket
    /// spctl asks Apple online, and it fails while offline or while Apple's
    /// service does (see [`Failure::Gatekeeper`]).
    Refused(anyhow::Error),
    /// Accepted, but not as notarized: that does not change.
    NotNotarized(anyhow::Error),
}

/// Whether Gatekeeper accepts `app` as notarized (`spctl -a -t exec`).
pub fn assess(app: &Path) -> Assessment {
    let out = match run(Command::new(SPCTL)
        .args(["-a", "-t", "exec", "-vv"])
        .arg(app))
    {
        Ok(out) => out,
        Err(e) => return Assessment::Refused(e.context("Gatekeeper (spctl) rejects it")),
    };
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    if text
        .lines()
        .any(|l| l.trim() == "source=Notarized Developer ID")
    {
        Assessment::Notarized
    } else {
        Assessment::NotNotarized(anyhow!(
            "Gatekeeper does not report it as notarized: {}",
            text.trim()
        ))
    }
}

// ---------------------------------------------------------------------------
// Installing

/// Why an install failed. The running bundle is unchanged either way.
#[derive(Debug)]
pub enum InstallError {
    /// The staged app is gone or its copy does not verify (the cache was
    /// cleared, or another app process staged a newer build in its place):
    /// retrying cannot help; stage it again ([`Checker::restage`]).
    Staged(anyhow::Error),
    /// Anything else (the bundle's directory, the swap, the restart):
    /// retrying may help.
    Other(anyhow::Error),
}

impl InstallError {
    pub fn into_error(self) -> anyhow::Error {
        match self {
            InstallError::Staged(e) | InstallError::Other(e) => e,
        }
    }
}

/// Replaces the bundle at `bundle` with the staged update: removes what
/// installs of processes that no longer run left in the bundle's
/// directory ([`stale_incoming`]), copies the update into that directory,
/// verifies the copy ([`verify`]: signature, team, identifier and version;
/// Gatekeeper accepted the staged app already) and swaps it in
/// ([`swap`]). The running bundle is unchanged when this fails. Then a
/// bundle named `babysit.app` is renamed to `Babysit.app`
/// ([`rename_legacy`]). Returns where the bundle is now.
pub fn install(bundle: &Path, staged: &Staged) -> Result<PathBuf, InstallError> {
    let dir = bundle
        .parent()
        .with_context(|| format!("{} has no parent directory", bundle.display()))
        .map_err(InstallError::Other)?;
    for stale in stale_incoming(dir, &process_alive) {
        if let Err(e) = std::fs::remove_dir_all(&stale) {
            log(format!("could not remove {}: {e}", stale.display()));
        }
    }
    let incoming = dir.join(incoming_name(std::process::id()));
    if incoming.exists() {
        std::fs::remove_dir_all(&incoming)
            .with_context(|| format!("removing {}", incoming.display()))
            .map_err(InstallError::Other)?;
    }
    // Fails without prompting when the directory is not writable (e.g.
    // /Applications owned by another user).
    if let Err(e) = std::fs::create_dir(&incoming) {
        let e = if e.kind() == std::io::ErrorKind::PermissionDenied {
            anyhow!(
                "cannot write to {} (permission denied); update as a user who can write there, or install the new DMG by hand",
                dir.display()
            )
        } else {
            anyhow!(e).context(format!("creating {}", incoming.display()))
        };
        return Err(InstallError::Other(e));
    }
    let result = copy_staged(staged, &incoming)
        .and_then(|()| verify(&incoming, staged.version).map_err(InstallError::Staged))
        .and_then(|()| swap(bundle, &incoming).map_err(InstallError::Other));
    if result.is_err() && incoming.exists() {
        let _ = std::fs::remove_dir_all(&incoming);
    }
    result.map(|()| rename_legacy(bundle))
}

/// `.babysit-app-update-<pid>.app`: where [`install`] in process `pid`
/// copies the update before it swaps it in.
fn incoming_name(pid: u32) -> String {
    format!(".babysit-app-update-{pid}.app")
}

/// The copies of updates ([`incoming_name`]) in `dir` of processes that no
/// longer run (`alive` says which do): an install cut short between the
/// copy and the swap (the app was killed or crashed) leaves its copy
/// behind, a whole hidden app bundle. Another process's install in
/// progress is kept, and so is anything else.
fn stale_incoming(dir: &Path, alive: &dyn Fn(u32) -> bool) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let pid: u32 = name
                .to_str()?
                .strip_prefix(".babysit-app-update-")?
                .strip_suffix(".app")?
                .parse()
                .ok()?;
            (!alive(pid)).then(|| entry.path())
        })
        .collect()
}

/// Renames a bundle named exactly `babysit.app` to `Babysit.app` in its
/// directory, so Finder, the Dock and Spotlight show the new name (they
/// show the file name of an app without localizations). A rename keeps
/// the `.app` the same file, so the Dock's item still refers to it. Any
/// other name (a copy the user renamed) stays. Not renamed when another
/// `Babysit.app` is there (on a case-sensitive volume) or the rename
/// fails; the update is installed either way. Returns where the bundle
/// is now.
pub fn rename_legacy(bundle: &Path) -> PathBuf {
    use std::os::unix::fs::MetadataExt as _;
    if bundle.file_name().is_none_or(|n| n != LEGACY_APP_NAME) {
        return bundle.to_path_buf();
    }
    let renamed = bundle.with_file_name(APP_NAME);
    // On a case-insensitive volume `Babysit.app` is the bundle itself.
    if let Ok(other) = std::fs::symlink_metadata(&renamed) {
        let same = std::fs::symlink_metadata(bundle)
            .is_ok_and(|b| (b.dev(), b.ino()) == (other.dev(), other.ino()));
        if !same {
            log(format!(
                "not renaming {}: {} exists",
                bundle.display(),
                renamed.display()
            ));
            return bundle.to_path_buf();
        }
    }
    match std::fs::rename(bundle, &renamed) {
        Ok(()) => renamed,
        Err(e) => {
            log(format!("could not rename {}: {e}", bundle.display()));
            bundle.to_path_buf()
        }
    }
}

/// Copies the staged app into `incoming` under [`CacheLock`], so no other
/// babysit-app process removes or replaces it meanwhile.
fn copy_staged(staged: &Staged, incoming: &Path) -> Result<(), InstallError> {
    let gone = || {
        InstallError::Staged(anyhow!(
            "the staged update {} is gone",
            staged.app.display()
        ))
    };
    // The cache directory: the app is staged at `<dir>/<version>/Babysit.app`
    // (see `stage`).
    let Some(cache) = staged
        .app
        .parent()
        .and_then(Path::parent)
        .filter(|dir| dir.is_dir())
    else {
        return Err(gone());
    };
    let _lock = CacheLock::acquire(cache, &|_| {}).map_err(InstallError::Other)?;
    if !staged.app.is_dir() {
        return Err(gone());
    }
    run(Command::new(DITTO).arg(&staged.app).arg(incoming))
        .with_context(|| format!("copying the update from {}", staged.app.display()))
        .map_err(InstallError::Staged)?;
    Ok(())
}

/// Puts the update `incoming` (a bundle in the same directory) in the
/// place of `bundle` by replacing the bundle's `Contents`, not the bundle:
/// the `.app` directory stays the same file, so what refers to it by file
/// (the Dock's item, Finder aliases, Login Items) still finds it after
/// the update. Where the volume supports it (APFS; most Linux file
/// systems, which the tests use), the two `Contents` are exchanged in one
/// step ([`exchange`]), so the bundle is whole at every moment. Elsewhere
/// the old `Contents` is moved into `incoming`, the new one into the
/// bundle, and the old one moved back when that fails. `incoming`, holding
/// the old `Contents` then, is removed.
pub fn swap(bundle: &Path, incoming: &Path) -> Result<()> {
    let current = bundle.join("Contents");
    let new = incoming.join("Contents");
    if !current.is_dir() {
        bail!("{} is not a bundle (no Contents)", bundle.display());
    }
    if !new.is_dir() {
        bail!(
            "moving the update to {}: {} has no Contents",
            bundle.display(),
            incoming.display()
        );
    }
    match exchange(&new, &current) {
        Ok(()) => {}
        Err(e) if !exchange_unsupported(&e) => {
            return Err(anyhow!(e).context(format!("moving the update to {}", bundle.display())));
        }
        Err(_) => move_in(&current, &new, &incoming.join("Contents.old"))
            .with_context(|| format!("moving the update to {}", bundle.display()))?,
    }
    if let Err(e) = std::fs::remove_dir_all(incoming) {
        log(format!("could not remove {}: {e}", incoming.display()));
    }
    Ok(())
}

/// Where [`exchange`] is not supported: moves `current` to `old`, then
/// `new` to `current`; when that fails, `old` back to `current`.
fn move_in(current: &Path, new: &Path, old: &Path) -> Result<()> {
    std::fs::rename(current, old).with_context(|| format!("moving {} aside", current.display()))?;
    if let Err(e) = std::fs::rename(new, current) {
        let e = anyhow!(e).context(format!("moving {} in", new.display()));
        return match std::fs::rename(old, current) {
            Ok(()) => Err(e),
            Err(r) => Err(e.context(format!(
                "and restoring {} from {} failed: {r}",
                current.display(),
                old.display()
            ))),
        };
    }
    Ok(())
}

/// Exchanges the directories `a` and `b` (both must exist) in one step:
/// `renamex_np` with `RENAME_SWAP` on macOS, `renameat2` with
/// `RENAME_EXCHANGE` on Linux.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn exchange(a: &Path, b: &Path) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    let c_path = |p: &Path| {
        CString::new(p.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))
    };
    let (a, b) = (c_path(a)?, c_path(b)?);
    // SAFETY: both are NUL-terminated paths that outlive the call.
    #[cfg(target_os = "macos")]
    let status = unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) };
    // SAFETY: as above; AT_FDCWD makes the paths relative to the current
    // directory, as rename(2) does.
    #[cfg(target_os = "linux")]
    let status = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            a.as_ptr(),
            libc::AT_FDCWD,
            b.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn exchange(_: &Path, _: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// Whether [`exchange`] failed because the volume (HFS+, some Linux file
/// systems) or the system cannot exchange: `ENOTSUP`, `ENOSYS`, or `EINVAL`
/// for an unsupported flag on Linux.
fn exchange_unsupported(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::Unsupported || e.raw_os_error() == Some(libc::EINVAL)
}

/// Opens `bundle` with `args` (see [`relaunch_args`]); for when no
/// instance of it runs any more.
pub fn relaunch(bundle: &Path, args: &[OsString]) -> Result<()> {
    run(&mut relaunch_command(
        bundle,
        |var| std::env::var_os(var),
        args,
    ))
    .context("open")?;
    Ok(())
}

/// The longest [`relaunch_after_exit`] waits for this process to end.
const RELAUNCH_WAIT: Duration = Duration::from_secs(30);

/// Opens `bundle` with `args` once this process has ended, from a
/// detached helper; the caller quits right after. Opening it while this
/// instance still runs would take `open -n`, and the Dock shows a second
/// instance as an app of its own, beside the item kept in the Dock, which
/// then no longer stands for the running app.
pub fn relaunch_after_exit(bundle: &Path, args: &[OsString]) -> Result<()> {
    let open = relaunch_command(bundle, |var| std::env::var_os(var), args);
    after_exit_command(std::process::id(), RELAUNCH_WAIT, &open)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("starting the relaunch helper")?;
    Ok(())
}

/// `/bin/sh` running `then` once `pid` has ended (or after `wait`), in a
/// process group of its own, so what stops this app's process group does
/// not stop it.
pub fn after_exit_command(pid: u32, wait: Duration, then: &Command) -> Command {
    use std::os::unix::process::CommandExt as _;
    const SCRIPT: &str = r#"pid=$1 tries=$2; shift 2
while [ "$tries" -gt 0 ] && kill -0 "$pid" 2>/dev/null; do
  sleep 0.1; tries=$((tries - 1))
done
exec "$@""#;
    let tries = wait.as_millis().div_ceil(100);
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", SCRIPT, "sh", &pid.to_string(), &tries.to_string()])
        .arg(then.get_program())
        .args(then.get_args())
        .process_group(0);
    cmd
}

/// `open <bundle> [--args <args>]`. The app gets the `HOME` and
/// `BABYSIT_APP_BABYSIT` this process has (`env`), so a copy started with
/// its own settings keeps them.
pub fn relaunch_command(
    bundle: &Path,
    env: impl Fn(&str) -> Option<OsString>,
    args: &[OsString],
) -> Command {
    let mut cmd = Command::new(OPEN);
    for var in ["HOME", "BABYSIT_APP_BABYSIT"] {
        if let Some(value) = env(var) {
            let mut arg = OsString::from(format!("{var}="));
            arg.push(value);
            cmd.arg("--env").arg(arg);
        }
    }
    cmd.arg(bundle);
    if !args.is_empty() {
        cmd.arg("--args").args(args);
    }
    cmd
}

/// The arguments the app restarts with after an update, from those it was
/// started with (`args`, without the program name): its UI definition
/// (`--ui`), made absolute against `cwd` because `open` starts the app in
/// `/`. Not `--session` or `--host`: like any start without them, the
/// restarted app reopens the session it showed last.
pub fn relaunch_args(args: impl IntoIterator<Item = OsString>, cwd: &Path) -> Vec<OsString> {
    use std::os::unix::ffi::OsStrExt as _;
    let mut args = args.into_iter();
    let mut ui = None;
    while let Some(arg) = args.next() {
        if arg == "--ui" {
            ui = args.next();
        } else if let Some(path) = arg.as_bytes().strip_prefix(b"--ui=") {
            ui = Some(OsStr::from_bytes(path).to_owned());
        }
    }
    match ui {
        Some(path) => vec!["--ui".into(), cwd.join(path).into_os_string()],
        None => Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// `babysit-app update`

/// The bundle `babysit-app update` acts on: `explicit` (`--app`), else the
/// bundle the running executable is in, else the first of `candidates`
/// (`/Applications/Babysit.app`, `~/Applications/Babysit.app`) that exists.
pub fn find_app(
    explicit: Option<&Path>,
    running: Option<PathBuf>,
    candidates: &[PathBuf],
) -> Result<PathBuf> {
    if let Some(app) = explicit {
        ensure!(
            app.join("Contents/Info.plist").is_file(),
            "{} is not an app bundle",
            app.display()
        );
        return Ok(app.to_path_buf());
    }
    if let Some(app) = running {
        return Ok(app);
    }
    candidates
        .iter()
        .find(|c| c.join("Contents/Info.plist").is_file())
        .cloned()
        .with_context(|| {
            let tried: Vec<_> = candidates.iter().map(|c| c.display().to_string()).collect();
            format!(
                "no Babysit.app found (tried {}); use --app",
                tried.join(", ")
            )
        })
}

/// The bundle of the app on this Mac ([`find_app`] with the bundle this
/// executable is in and the default places): what `babysit-app update`
/// updates and the CLI's `--launch` starts.
pub fn app_bundle(explicit: Option<&Path>) -> Result<PathBuf> {
    let running = std::env::current_exe()
        .ok()
        .and_then(|e| e.canonicalize().ok())
        .and_then(|e| bundle_of_executable(&e));
    find_app(explicit, running, &app_candidates())
}

/// The default places of the app, in order: `Babysit.app`, then
/// `babysit.app` (its name before an update renames it), in
/// `/Applications`, then `~/Applications`.
fn app_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut dirs = vec![PathBuf::from("/Applications")];
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(PathBuf::from(home).join("Applications"));
    }
    for dir in dirs {
        out.push(dir.join(APP_NAME));
        out.push(dir.join(LEGACY_APP_NAME));
    }
    out
}

/// Pids (other than this process) whose executable is exactly `exe`, from
/// `ps -axww -o pid=,comm=` output.
pub fn pids_running(ps: &str, exe: &Path, own: u32) -> Vec<u32> {
    let exe = exe.to_string_lossy();
    ps.lines()
        .filter_map(|l| {
            let (pid, comm) = l.trim_start().split_once(' ')?;
            let pid: u32 = pid.parse().ok()?;
            (comm.trim() == exe && pid != own).then_some(pid)
        })
        .collect()
}

fn running_instances(app: &Path) -> Result<Vec<u32>> {
    let out = run(Command::new("/bin/ps").args(["-axww", "-o", "pid=,comm="]))?;
    let exe = app.canonicalize().unwrap_or_else(|_| app.to_path_buf());
    Ok(pids_running(
        &String::from_utf8_lossy(&out.stdout),
        &exe.join("Contents/MacOS/babysit-app"),
        std::process::id(),
    ))
}

/// SIGTERM to `pid`; waits up to 5 s for it to end. True when it ended.
/// The app quits on SIGTERM as on Quit, so its quit handlers run (its
/// attach processes are stopped).
fn terminate(pid: u32) -> bool {
    let alive = || {
        Command::new("/bin/kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    let _ = run(Command::new("/bin/kill").args(["-TERM", &pid.to_string()]));
    for _ in 0..50 {
        if !alive() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    !alive()
}

/// `babysit-app update [--check] [--app PATH] [--no-restart] [--json]`. Exit
/// status: 0 up to date (or updated, also when a running instance did not
/// quit or could not be reopened: see [`restart`]; the warnings go to
/// stderr, or into the JSON report), 1 an update is available
/// (`--check`), 2 an error.
pub fn cli(check_only: bool, app: Option<&Path>, no_restart: bool, json: bool) -> u8 {
    let say = |line: &str| {
        if !json {
            println!("{line}");
        }
    };
    let result = cli_run(check_only, app, no_restart, &say);
    match result {
        Ok((code, report)) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&report).expect("json"));
            } else if let Some(warnings) = report["warnings"].as_array() {
                for warning in warnings.iter().filter_map(|w| w.as_str()) {
                    eprintln!("babysit-app update: warning: {warning}");
                }
            }
            code
        }
        Err(e) => {
            if json {
                println!("{}", serde_json::json!({ "error": format!("{e:#}") }));
            } else {
                eprintln!("babysit-app update: {e:#}");
            }
            2
        }
    }
}

fn cli_run(
    check_only: bool,
    app: Option<&Path>,
    no_restart: bool,
    say: &dyn Fn(&str),
) -> Result<(u8, serde_json::Value)> {
    let app = app_bundle(app)?;
    let installed = bundle_version(&app)?;
    say(&format!("Installed: {} ({installed})", app.display()));
    let latest = fetch_latest()?.context("the latest release has no arm64 DMG")?;
    say(&format!("Latest release: {}", latest.version));
    let mut report = serde_json::json!({
        "app": app,
        "installed": installed.to_string(),
        "latest": latest.version.to_string(),
        "update_available": is_update(installed, &latest),
    });
    if !is_update(installed, &latest) {
        say("Up to date.");
        return Ok((0, report));
    }
    if check_only {
        say(&format!("Update available: {}", latest.version));
        return Ok((1, report));
    }
    let progress = |step: Step<'_>| {
        if let Step::Say(m) = step {
            say(m)
        }
    };
    let staged = prepare(&latest, &cache_dir(), &progress).map_err(Failure::into_error)?;
    let pids = running_instances(&app)?;
    say(&format!("Installing into {}", app.display()));
    let app = install(&app, &staged).map_err(InstallError::into_error)?;
    report["app"] = serde_json::json!(app);
    say(&format!("Installed {}", staged.version));
    report["updated"] = true.into();
    report["stopped"] = serde_json::json!([]);
    report["relaunched"] = false.into();
    report["warnings"] = serde_json::json!([]);
    if pids.is_empty() {
        say("It was not running.");
    } else if no_restart {
        say("It is running; it uses the update from its next start (--no-restart).");
    } else {
        // The arguments the app was started with are unknown here.
        restart(
            &pids,
            &app,
            terminate,
            || relaunch(&app, &[]),
            say,
            &mut report,
        );
    }
    Ok((0, report))
}

/// After the update is installed into `app`: quits its running instances
/// `pids` (`terminate`, true when the instance ended) and, once all have
/// ended, reopens it (`reopen`). Records `stopped` (the pids that ended),
/// `relaunched` and `warnings` in `report`. The update is installed
/// whatever happens here, so an instance that does not quit (it keeps
/// running the old version until it restarts, and is not reopened) or a
/// reopen that fails is a warning, not an error: `babysit-app update`
/// still exits 0 and prints its report.
fn restart(
    pids: &[u32],
    app: &Path,
    terminate: impl Fn(u32) -> bool,
    reopen: impl FnOnce() -> Result<()>,
    say: &dyn Fn(&str),
    report: &mut serde_json::Value,
) {
    let mut stopped = Vec::new();
    let mut warnings = Vec::new();
    for &pid in pids {
        say(&format!("Quitting the running app (pid {pid})"));
        if terminate(pid) {
            stopped.push(pid);
        } else {
            warnings.push(format!(
                "pid {pid} did not quit within 5 s; it runs the old version until it is restarted"
            ));
        }
    }
    let mut relaunched = false;
    if stopped.len() == pids.len() {
        match reopen() {
            Ok(()) => {
                relaunched = true;
                say(&format!("Reopened {}", app.display()));
            }
            Err(e) => warnings.push(format!("could not reopen {}: {e:#}", app.display())),
        }
    } else {
        warnings.push(format!(
            "not reopening {} while an old instance still runs",
            app.display()
        ));
    }
    report["stopped"] = serde_json::json!(stopped);
    report["relaunched"] = relaunched.into();
    report["warnings"] = serde_json::json!(warnings);
}

// ---------------------------------------------------------------------------

/// Fetches `url` with curl (HTTPS only, redirects followed), into `out` or
/// returned.
fn curl(url: &str, out: Option<&Path>, max_time: Duration) -> Result<Vec<u8>> {
    let mut cmd = Command::new(CURL);
    cmd.args([
        "--fail",
        "--silent",
        "--show-error",
        "--location",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--connect-timeout",
        "20",
        "--max-time",
    ])
    .arg(max_time.as_secs().to_string())
    .args([
        "--header",
        "Accept: application/vnd.github+json",
        "--header",
        "X-GitHub-Api-Version: 2022-11-28",
        "--user-agent",
    ])
    .arg(format!("babysit-app/{}", env!("CARGO_PKG_VERSION")));
    if let Some(out) = out {
        cmd.arg("--output").arg(out);
    }
    let output = run(cmd.arg(url)).with_context(|| format!("GET {url}"))?;
    Ok(output.stdout)
}

/// Runs `cmd` to the end; an error (with its stderr) unless it succeeds.
fn run(cmd: &mut Command) -> Result<Output> {
    let program = cmd.get_program().to_string_lossy().into_owned();
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("running {program}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("{program} failed ({}): {}", out.status, stderr.trim());
    }
    Ok(out)
}

fn log(message: impl AsRef<str>) {
    eprintln!("babysit-app: update: {}", message.as_ref());
}

#[cfg(test)]
mod tests;
