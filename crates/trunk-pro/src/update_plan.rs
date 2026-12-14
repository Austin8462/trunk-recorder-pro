//! Stable-release selection shared by read-only planning and verified acquisition.
//! Published checksums establish byte consistency, never permission to install.
use std::cell::Cell;
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use semver::Version;
use serde::de::{DeserializeSeed, Error as _, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::release_check::{self, ReleaseObservation, StableRelease, Status};
use crate::store::{self, HttpResponse};

const REPOSITORY: &str = "TrunkRecorder/trunk-recorder-pro";
const API: &str = "https://api.github.com/repos/TrunkRecorder/trunk-recorder-pro/releases";
const CHECKSUMS: &str = "SHA256SUMS";
const CHECKSUM_BYTES: u64 = 256 << 10;
const DETAIL_BYTES: u64 = 1 << 20;
const METADATA_TIME: Duration = Duration::from_secs(30);
const MAX_INTEGER: u64 = 9_007_199_254_740_991;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Assessment { code: &'static str, message: &'static str }

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ChecksumSource {
    asset_id: u64, url: String, updated_at: String, size: u64, sha256: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Package {
    pub id: String, pub asset_id: u64, pub filename: String, pub size: u64, pub sha256: String,
    pub download_url: String, pub updated_at: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Plan {
    schema_version: u8,
    repository: &'static str,
    created_at: f64,
    running_version: String,
    running_prerelease: Option<bool>,
    os: String,
    architecture: String,
    check: Option<Status>,
    snapshot_id: Option<String>,
    pub(crate) target: Option<StableRelease>,
    comparison: &'static str,
    assessment: Assessment,
    checksums: Option<ChecksumSource>,
    pub package: Option<Package>,
    pub staged_path: Option<std::path::PathBuf>,
    #[serde(skip)]
    pub source: Option<Source>,
    pub archive_bytes_verified: bool,
    publisher_authentication: &'static str,
    installed_provenance: &'static str,
    compatibility: &'static str,
    pub retry_after: Option<f64>,
    pub exit_code: u8,
}

#[derive(Debug)]
pub(crate) struct Fault { pub code: &'static str, message: &'static str, pub exit: u8, retry: Option<f64> }
pub(crate) fn fault(code: &'static str, message: &'static str, exit: u8) -> Fault { Fault { code, message, exit, retry: None } }
fn invalid() -> Fault { fault("invalidMetadata", "Release metadata is invalid or exceeds this planner's limits.", 1) }
pub(crate) fn changed() -> Fault { fault("sourceChanged", "The selected release or asset changed; make a new plan.", 1) }

impl Plan {
    fn new(running: &str, os: &str, arch: &str, at: f64) -> Self {
        Self { schema_version: 2, repository: REPOSITORY, created_at: at, running_version: running.into(),
            running_prerelease: Version::parse(running).ok().map(|v| !v.pre.is_empty()), os: os.into(), architecture: arch.into(),
            check: None, snapshot_id: None, target: None, comparison: "unknown",
            assessment: Assessment { code: "unknown", message: "No release observation is available." }, checksums: None, package: None, staged_path: None, source: None,
            archive_bytes_verified: false, publisher_authentication: "notEstablished", installed_provenance: "notEstablished",
            compatibility: "notAssessed", retry_after: None, exit_code: 0 }
    }
    pub(crate) fn report(&mut self, code: &'static str, message: &'static str) { self.assessment = Assessment { code, message }; }
    pub(crate) fn fail(&mut self, e: Fault) {
        self.report(e.code, e.message); self.exit_code = e.exit;
        if let Some(t) = e.retry { self.retry_after = Some(self.retry_after.unwrap_or(t).max(t)); }
    }
    fn output(&self, json: bool) -> String {
        if json { return serde_json::to_string_pretty(self).unwrap(); }
        let target = self.target.as_ref().map(|r| r.tag.as_str()).unwrap_or("none");
        let package = self.package.as_ref().map(|p| format!("\nPackage metadata: {} · {} bytes\nPublished SHA-256: {}", p.filename, p.size, p.sha256)).unwrap_or_default();
        let retry = self.retry_after.map(|t| format!("\nRetry no earlier than Unix time {t:.0}.")).unwrap_or_default();
        let staged = self.staged_path.as_ref().map(|p| format!("\nVerified archive: {}", p.display())).unwrap_or_default();
        let verified = if self.archive_bytes_verified { "verified against published SHA-256" } else { "not verified" };
        format!("Declared version: {}\nRuntime: {} / {}\nStable target: {} · {}\n{}: {}{}{}{}\nArchive bytes: {}. Publisher authentication and installed provenance: not established.\nCompatibility: not assessed. This result does not authorize installation.",
            self.running_version, self.os, self.architecture, target, self.comparison, self.assessment.code, self.assessment.message, package, retry, staged, verified)
    }
}

/// Exact requested SemVer; a leading v is accepted, as it is for release tags.
fn requested(a: &crate::Args) -> Result<Option<Version>, Fault> {
    let download = a.positional.first().is_some_and(|s| s == "download");
    if a.positional.len() != 1 || !a.positional.first().is_some_and(|s| ["plan", "download"].contains(&s.as_str())) ||
        a.opts.iter().any(|(k, v)| !["json", "version"].contains(&k.as_str()) && !(download && k == "output") || v.len() != 1) ||
        a.get("json").is_some_and(|v| !["0", "1"].contains(&v)) ||
        (download && a.get("output").is_none_or(|s| s.is_empty() || s == "1")) {
        return Err(fault("invalidArguments", "Usage: trunk-pro update plan [--version VERSION] [--json], or update download [--version VERSION] --output DIR [--json]", 2));
    }
    a.get("version").map(|v| {
        let v = v.strip_prefix('v').unwrap_or(v);
        if v.len() > 128 { return Err(fault("invalidTarget", "The requested version must be a stable SemVer.", 2)); }
        Version::parse(v).ok().filter(|v| v.pre.is_empty()).ok_or_else(|| fault("invalidTarget", "The requested version must be a stable SemVer.", 2))
    }).transpose()
}

pub fn cli(a: &crate::Args) {
    let plan = execute(a);
    println!("{}", plan.output(a.flag("json")));
    if plan.exit_code != 0 { std::process::exit(plan.exit_code as i32); }
}
fn execute(a: &crate::Args) -> Plan {
    let mut plan = Plan::new(env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH, crate::clock::unix_s());
    let want = match requested(a) { Ok(w) => w, Err(e) => { plan.fail(e); return plan; } };
    let download = a.positional[0] == "download";
    // Open the explicitly selected root before network I/O. Planning opens no files.
    let destination = if download {
        match crate::update_download::Destination::open(std::path::Path::new(a.get("output").unwrap())) {
            Ok(d) => Some(d), Err(e) => { plan.fail(e); return plan; }
        }
    } else { None };
    let stop = if download {
        match crate::update_download::Cancellation::install() { Ok(s) => Some(s), Err(e) => { plan.fail(e); return plan; } }
    } else { None };
    let observation = if let Some(stop) = &stop {
        let flag = stop.shared_flag();
        release_check::observe_for_plan_using(move |url, limit, timeout| {
            if flag.load(std::sync::atomic::Ordering::Acquire) { return Err("Cancelled".into()); }
            store::get_metadata_response(url, limit, timeout)
        })
    } else { release_check::observe_for_plan() };
    let began = Instant::now();
    plan = assess(plan, want.as_ref(), observation, &|url, limit, timeout| {
        if stop.as_ref().is_some_and(|s| s.flag().load(std::sync::atomic::Ordering::Acquire)) { return Err("Cancelled".into()); }
        store::get_metadata_response(url, limit, timeout)
    }, &|| began.elapsed(), &crate::clock::unix_s);
    if stop.as_ref().is_some_and(|s| s.flag().load(std::sync::atomic::Ordering::Acquire)) {
        plan.fail(crate::update_download::cancelled()); return plan;
    }
    if let (Some(destination), Some(stop)) = (destination, stop) {
        if plan.exit_code == 0 {
            if let Err(e) = crate::update_download::acquire(&mut plan, destination, stop.flag()) { plan.fail(e); }
        }
    }
    plan
}

/// A fresh internal plan for an explicitly requested local pilot target. The
/// caller still has to authorize enrollment, drain, backup and installation.
pub(crate) fn for_pilot(version: &semver::Version) -> Plan {
    let began = Instant::now();
    assess(Plan::new(env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH, crate::clock::unix_s()),
        Some(version), release_check::observe_for_plan(), &store::get_metadata_response, &|| began.elapsed(), &crate::clock::unix_s)
}

fn select(rows: &[StableRelease], want: Option<&Version>) -> Result<Option<StableRelease>, Fault> {
    let mut eligible = Vec::new();
    for r in rows {
        let v = Version::parse(&r.version).ok().filter(|v| v.pre.is_empty()).ok_or_else(invalid)?;
        if r.id == 0 || r.id > MAX_INTEGER { return Err(invalid()); }
        if want.is_none_or(|w| w == &v) { eligible.push((r, v)); }
    }
    if eligible.is_empty() {
        return if want.is_some() { Err(fault("targetMissing", "The requested stable version is absent from the complete release catalogue.", 2)) } else { Ok(None) };
    }
    let greatest = eligible.iter().map(|(_, v)| v).max_by(|a, b| a.cmp_precedence(b)).unwrap();
    let matches: Vec<_> = eligible.iter().filter(|(_, v)| v.cmp_precedence(greatest).is_eq()).collect();
    if matches.len() != 1 { return Err(fault("targetAmbiguous", "More than one release matches this target; no package was selected.", if want.is_some() { 2 } else { 1 })); }
    Ok(Some(matches[0].0.clone()))
}

/// The invoked CLI chooses NativeCli. OS alone must never select a DMG or browser bundle.
#[derive(Clone, Copy, PartialEq)]
enum PackageKind { NativeCli, MacosApp, Browser }
struct Mapping { id: &'static str, kind: PackageKind, os: &'static str, architectures: &'static [&'static str], suffix: &'static str }
const MAPPINGS: &[Mapping] = &[
    Mapping { id: "browser", kind: PackageKind::Browser, os: "browser", architectures: &["wasm32"], suffix: "browser.zip" },
    Mapping { id: "linux-aarch64", kind: PackageKind::NativeCli, os: "linux", architectures: &["aarch64"], suffix: "linux-aarch64.tar.gz" },
    Mapping { id: "linux-x86_64", kind: PackageKind::NativeCli, os: "linux", architectures: &["x86_64"], suffix: "linux-x86_64.tar.gz" },
    Mapping { id: "macos-app", kind: PackageKind::MacosApp, os: "macos", architectures: &["aarch64", "x86_64"], suffix: "macos.dmg" },
    Mapping { id: "macos-cli", kind: PackageKind::NativeCli, os: "macos", architectures: &["aarch64", "x86_64"], suffix: "macos-universal.tar.gz" },
    Mapping { id: "windows-x86_64", kind: PackageKind::NativeCli, os: "windows", architectures: &["x86_64"], suffix: "windows-x86_64.zip" },
];
fn package_mapping(kind: PackageKind, os: &str, arch: &str) -> Option<&'static Mapping> {
    MAPPINGS.iter().find(|m| m.kind == kind && m.os == os && m.architectures.contains(&arch))
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
struct Asset { id: u64, name: String, size: u64, state: String, browser_download_url: String, updated_at: String, digest: Option<String> }
#[derive(Debug, Deserialize, PartialEq)]
struct Detail { id: u64, tag_name: String, draft: bool, prerelease: bool, html_url: String, published_at: String, assets: Vec<Asset> }

fn detail(bytes: &[u8], target: &StableRelease) -> Result<Detail, Fault> {
    let d: Detail = serde_json::from_value(unique_json(bytes, DETAIL_BYTES)?).map_err(|_| invalid())?;
    if d.id != target.id || d.tag_name != target.tag || d.draft || d.prerelease || d.html_url != target.url ||
        chrono::DateTime::parse_from_rfc3339(&d.published_at).ok().map(|t| t.timestamp() as f64) != Some(target.published_at) { return Err(changed()); }
    if d.assets.len() > 1000 { return Err(invalid()); }
    let mut ids = BTreeSet::new();
    if d.assets.iter().any(|a| a.id == 0 || a.id > MAX_INTEGER || !ids.insert(a.id)) { return Err(invalid()); }
    Ok(d)
}

fn single_asset<'a>(d: &'a Detail, name: &str) -> Result<Option<&'a Asset>, Fault> {
    let mut matches = d.assets.iter().filter(|a| a.name == name);
    let found = matches.next(); if matches.next().is_some() { return Err(invalid()); } Ok(found)
}

fn uri(url: &str) -> Option<ureq::http::Uri> {
    if url.len() > 8192 || url.bytes().any(|b| b <= 32 || b >= 127 || b == b'\\' || b == b'#') { return None; }
    let u = url.parse::<ureq::http::Uri>().ok()?;
    (u.scheme_str() == Some("https")).then_some(u)
}

fn download_url(url: &str, tag: &str, filename: &str) -> bool {
    let Some(u) = uri(url) else { return false; };
    if u.authority().map(|a| a.as_str()) != Some("github.com") || u.query().is_some() { return false; }
    let Some(path) = u.path().strip_prefix("/TrunkRecorder/trunk-recorder-pro/releases/download/") else { return false; };
    let parts: Vec<_> = path.split('/').collect();
    parts.len() == 2 && percent_encoding::percent_decode_str(parts[0]).decode_utf8().is_ok_and(|s| s == tag) &&
        percent_encoding::percent_decode_str(parts[1]).decode_utf8().is_ok_and(|s| s == filename)
}

pub(crate) fn asset_destination(url: &str, initial: &str, browser: &str) -> bool {
    if url == initial || url == browser { return true; }
    let Some(u) = uri(url) else { return false; };
    if u.authority().map(|a| a.as_str()) != Some("release-assets.githubusercontent.com") { return false; }
    let Some(path) = u.path().strip_prefix("/github-production-release-asset/") else { return false; };
    let parts: Vec<_> = path.split('/').collect();
    parts.len() == 2 && !parts[0].is_empty() && parts[0].bytes().all(|b| b.is_ascii_digit()) &&
        !parts[1].is_empty() && parts[1].bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn validate_asset(a: &Asset, tag: &str) -> Result<(), Fault> {
    if !safe_filename(&a.name) || a.state != "uploaded" || a.size == 0 || a.size > MAX_INTEGER || a.name.len() > 192 ||
        !download_url(&a.browser_download_url, tag, &a.name) || chrono::DateTime::parse_from_rfc3339(&a.updated_at).is_err() { return Err(invalid()); }
    Ok(())
}
fn matches_digest(a: &Asset, sha: &str) -> bool { a.digest.as_ref().is_none_or(|d| d == &format!("sha256:{sha}")) }

pub(crate) type Fetch<'a> = dyn Fn(&str, u64, Duration) -> Result<HttpResponse, String> + 'a;
struct Phase<'a> {
    fetch: &'a Fetch<'a>, elapsed: &'a dyn Fn() -> Duration, unix: &'a dyn Fn() -> f64,
    retry_after: Option<f64>, cooldown: Option<Duration>,
}
impl Phase<'_> {
    fn read(&mut self, initial: &str, limit: u64, allowed: &dyn Fn(&str) -> bool) -> Result<HttpResponse, Fault> {
        let mut url = initial.to_string(); let mut seen = BTreeSet::new();
        for _ in 0..4 {
            if !allowed(&url) || !seen.insert(url.clone()) { return Err(fault("invalidMetadata", "Release metadata redirected outside the permitted source or repeated a location.", 1)); }
            let elapsed = (self.elapsed)();
            if self.cooldown.is_some_and(|until| elapsed < until) { return Err(self.limited()); }
            let remaining = METADATA_TIME.saturating_sub(elapsed);
            if remaining.is_zero() { return Err(fault("deadline", "Release metadata exceeded the planning time limit.", 1)); }
            let r = (self.fetch)(&url, limit, remaining.min(Duration::from_secs(20))).map_err(|_| fault("networkError", "Could not retrieve release metadata.", 1))?;
            let elapsed = (self.elapsed)();
            if elapsed >= METADATA_TIME { return Err(fault("deadline", "Release metadata exceeded the planning time limit.", 1)); }
            let mut wait = release_check::server_wait(&r, (self.unix)());
            if r.headers.get("x-ratelimit-remaining").is_some_and(|v| v == "0") { wait = wait.max(release_check::MIN_RETRY); }
            if !wait.is_zero() {
                self.retry_after = Some(self.retry_after.unwrap_or(0.0).max((self.unix)() + wait.as_secs_f64()));
                self.cooldown = Some(self.cooldown.unwrap_or(elapsed).max(elapsed + wait));
            }
            if [301, 302, 303, 307, 308].contains(&r.status) {
                url = r.headers.get("location").cloned().ok_or_else(invalid)?; continue;
            }
            if let Some(e) = release_check::response_failure(&r, (self.unix)()) {
                if e.kind == "rateLimited" { return Err(self.limited()); }
                return Err(if r.status == 404 { changed() } else { fault("networkError", "GitHub did not return the requested release metadata.", 1) });
            }
            if !r.body_complete || r.body.len() as u64 > limit { return Err(invalid()); }
            return Ok(r);
        }
        Err(fault("invalidMetadata", "Release metadata exceeded the redirect limit.", 1))
    }
    fn limited(&mut self) -> Fault {
        let retry = self.retry_after.unwrap_or(0.0).max((self.unix)() + release_check::MIN_RETRY.as_secs_f64()); self.retry_after = Some(retry);
        Fault { code: "rateLimited", message: "GitHub rate-limited release planning; wait until the retry time.", exit: 1, retry: Some(retry) }
    }
}

/// GNU sha256sum text/binary records, with flat portable names only. Ambiguous
/// duplicate records are errors even when their digests happen to be identical.
fn checksums(bytes: &[u8]) -> Result<std::collections::BTreeMap<String, String>, Fault> {
    if bytes.len() as u64 > CHECKSUM_BYTES { return Err(invalid()); }
    let text = std::str::from_utf8(bytes).map_err(|_| invalid())?;
    let mut sums = std::collections::BTreeMap::new();
    for line in text.lines() {
        if line.is_empty() { continue; }
        let b = line.as_bytes();
        if b.len() < 67 || !b[..64].iter().all(u8::is_ascii_hexdigit) || b[64] != b' ' || ![b' ', b'*'].contains(&b[65]) { return Err(invalid()); }
        let name = &line[66..];
        if !safe_filename(name) || sums.insert(name.into(), line[..64].to_ascii_lowercase()).is_some() || sums.len() > 1000 { return Err(invalid()); }
    }
    if sums.is_empty() { return Err(invalid()); }
    Ok(sums)
}
pub(crate) fn safe_filename(s: &str) -> bool {
    !s.is_empty() && s.len() <= 192 && s.as_bytes()[0].is_ascii_alphanumeric() &&
        s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.+".contains(&b)) && !s.ends_with('.') &&
        !["CON", "PRN", "AUX", "NUL", "COM0", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT0", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9"].contains(&s.split('.').next().unwrap().to_ascii_uppercase().as_str())
}

/// Only the relevant immutable observations participate in revalidation; adding
/// an unrelated platform asset is harmless. Replacing either selected asset isn't.
#[derive(Clone, Debug)]
pub(crate) struct Source { target: StableRelease, sums: Asset, package: Asset }
impl Source {
    pub(crate) fn api_url(&self) -> String { format!("{API}/assets/{}", self.package.id) }
    pub(crate) fn revalidate(&self, fetch: &Fetch<'_>, elapsed: &dyn Fn() -> Duration, unix: &dyn Fn() -> f64) -> Result<Option<f64>, Fault> {
        let mut phase = Phase { fetch, elapsed, unix, retry_after: None, cooldown: None };
        let result = self.read_again(&mut phase);
        result.map(|()| phase.retry_after)
    }
    fn read_again(&self, phase: &mut Phase<'_>) -> Result<(), Fault> {
        let url = format!("{API}/{}", self.target.id);
        let after = phase.read(&url, DETAIL_BYTES, &|u| u == url)?;
        let after = detail(&after.body, &self.target)?;
        if single_asset(&after, CHECKSUMS)? != Some(&self.sums) || single_asset(&after, &self.package.name)? != Some(&self.package) { return Err(changed()); }
        Ok(())
    }
}

fn assess(plan: Plan, want: Option<&Version>, observation: ReleaseObservation, fetch: &Fetch<'_>, elapsed: &dyn Fn() -> Duration, unix: &dyn Fn() -> f64) -> Plan {
    assess_kind(plan, PackageKind::NativeCli, want, observation, fetch, elapsed, unix)
}
fn assess_kind(mut plan: Plan, kind: PackageKind, want: Option<&Version>, observation: ReleaseObservation, fetch: &Fetch<'_>, elapsed: &dyn Fn() -> Duration, unix: &dyn Fn() -> f64) -> Plan {
    plan.retry_after = observation.status.retry_after.filter(|_| observation.status.error.is_some());
    plan.snapshot_id = observation.snapshot_id;
    plan.check = Some(observation.status);
    let mut phase = Phase { fetch, elapsed, unix, retry_after: None, cooldown: None };
    let result = (|| -> Result<(), Fault> {
        let check = plan.check.as_ref().unwrap();
        if let Some(e) = &check.error { return Err(Fault { code: e.kind, message: e.message, exit: 1, retry: plan.retry_after }); }
        if check.freshness != "fresh" || plan.snapshot_id.is_none() { return Err(fault("staleObservation", "A fresh complete release observation is required.", 1)); }
        let Some(target) = select(&observation.releases, want)? else { plan.report("noStable", "No eligible stable release was found."); return Ok(()); };
        plan.comparison = Version::parse(&plan.running_version).ok().map(|v| match Version::parse(&target.version).unwrap().cmp_precedence(&v) {
            std::cmp::Ordering::Greater => "upgrade", std::cmp::Ordering::Equal => "matching", std::cmp::Ordering::Less => "downgrade",
        }).unwrap_or("unknown");
        plan.target = Some(target.clone());
        if want.is_none() && ["matching", "downgrade"].contains(&plan.comparison) { plan.report("noUpgrade", "There is no newer stable version relative to this declared version."); return Ok(()); }
        let Some(mapping) = package_mapping(kind, &plan.os, &plan.architecture) else { plan.report("unsupportedPlatform", "No package mapping is supported for this runtime and package kind."); return Ok(()); };
        let detail_url = format!("{API}/{}", target.id);
        let before = phase.read(&detail_url, DETAIL_BYTES, &|u| u == detail_url)?;
        let before = detail(&before.body, &target)?;
        let filename = format!("trunk-pro-{}-{}", target.version, mapping.suffix);
        let Some(selected) = single_asset(&before, &filename)? else { plan.report("packageMissing", "No package for this runtime is published in the selected release."); return Ok(()); };
        validate_asset(selected, &target.tag)?;
        if selected.size > crate::update_download::MAX_ARCHIVE { return Err(invalid()); }
        let Some(asset) = single_asset(&before, CHECKSUMS)? else { plan.report("checksumsMissing", "The release has no SHA256SUMS; no verified package was selected."); return Ok(()); };
        validate_asset(asset, &target.tag)?;
        if asset.size > CHECKSUM_BYTES { return Err(invalid()); }
        let initial = format!("{API}/assets/{}", asset.id);
        let r = phase.read(&initial, CHECKSUM_BYTES, &|u| asset_destination(u, &initial, &asset.browser_download_url))?;
        let sha = crate::toolkit::sha256_hex(&r.body);
        if r.body.len() as u64 != asset.size || !matches_digest(asset, &sha) { return Err(invalid()); }
        let sums = checksums(&r.body)?;
        let sum = sums.get(&filename).ok_or_else(|| fault("checksumMissing", "SHA256SUMS has no exact record for the selected package.", 1))?;
        if !matches_digest(selected, sum) { return Err(invalid()); }
        let source = Source { target: target.clone(), sums: asset.clone(), package: selected.clone() };
        source.read_again(&mut phase)?;
        plan.checksums = Some(ChecksumSource { asset_id: asset.id, url: initial, updated_at: asset.updated_at.clone(), size: asset.size, sha256: sha });
        plan.package = Some(Package { id: mapping.id.into(), asset_id: selected.id, filename, size: selected.size, sha256: sum.clone(),
            download_url: selected.browser_download_url.clone(), updated_at: selected.updated_at.clone() });
        plan.source = Some(source);
        plan.report("packageMetadataAvailable", "The selected asset agrees with published checksums. Its archive bytes and installation requirements are not verified.");
        Ok(())
    })();
    if let Err(e) = result { plan.fail(e); }
    if let Some(t) = phase.retry_after { plan.retry_after = Some(plan.retry_after.unwrap_or(t).max(t)); }
    plan
}

// serde_json's normal Value decoder permits duplicate keys. Metadata needs one
// unambiguous interpretation, with a much smaller depth/node budget than its byte cap.
struct JsonSeed<'a> { depth: usize, nodes: &'a Cell<usize> }
impl<'de> DeserializeSeed<'de> for JsonSeed<'_> {
    type Value = Value;
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        if self.depth > 16 || self.nodes.get() >= 32_768 { return Err(D::Error::custom("JSON budget")); }
        self.nodes.set(self.nodes.get() + 1); d.deserialize_any(self)
    }
}
impl<'de> Visitor<'de> for JsonSeed<'_> {
    type Value = Value;
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { f.write_str("bounded JSON without duplicate keys") }
    fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Value, E> { Ok(Value::Bool(v)) }
    fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Value, E> { Ok(Value::Number(v.into())) }
    fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Value, E> { Ok(Value::Number(v.into())) }
    fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Value, E> { serde_json::Number::from_f64(v).map(Value::Number).ok_or_else(|| E::custom("non-finite number")) }
    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Value, E> { Ok(Value::String(v.into())) }
    fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Value, E> { Ok(Value::String(v)) }
    fn visit_unit<E: serde::de::Error>(self) -> Result<Value, E> { Ok(Value::Null) }
    fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Value, A::Error> {
        let mut v = Vec::new(); while let Some(x) = a.next_element_seed(JsonSeed { depth: self.depth + 1, nodes: self.nodes })? { v.push(x); } Ok(Value::Array(v))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Value, A::Error> {
        let mut v = Map::new(); while let Some(k) = a.next_key::<String>()? {
            if v.contains_key(&k) { return Err(A::Error::custom("duplicate JSON key")); }
            let x = a.next_value_seed(JsonSeed { depth: self.depth + 1, nodes: self.nodes })?; v.insert(k, x);
        } Ok(Value::Object(v))
    }
}
fn unique_json(bytes: &[u8], limit: u64) -> Result<Value, Fault> {
    if bytes.len() as u64 > limit { return Err(invalid()); }
    let nodes = Cell::new(0); let mut decoder = serde_json::Deserializer::from_slice(bytes);
    let value = JsonSeed { depth: 0, nodes: &nodes }.deserialize(&mut decoder).map_err(|_| invalid())?;
    decoder.end().map_err(|_| invalid())?; Ok(value)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::{BTreeMap, VecDeque};
    use serde_json::json;

    pub(crate) const GOLD: &[u8] = include_bytes!("../tests/fixtures/update-SHA256SUMS");
    pub(crate) const ARCHIVE: &[u8] = b"synthetic archive; never executed\n";
    fn target() -> StableRelease { StableRelease { id: 7, tag: "v1.2.3".into(), version: "1.2.3".into(),
        url: "https://github.com/TrunkRecorder/trunk-recorder-pro/releases/tag/v1.2.3".into(), published_at: 1000.0 } }
    fn observation() -> ReleaseObservation {
        let r = target();
        ReleaseObservation { snapshot_id: Some("fixture-snapshot".into()), releases: vec![r.clone()], status: Status {
            running_version: "1.0.0".into(), running_prerelease: Some(false), checking: false, last_attempt_at: Some(999.0), last_success_at: Some(1000.0),
            freshness: "fresh", latest_stable: Some(r), comparison: "newer", error: None, retry_after: Some(1060.0),
            history: release_check::HistoryStatus { snapshot_id: Some("fixture-snapshot".into()), release_count: Some(1), stable_version_count: Some(1) },
        } }
    }
    pub(crate) fn published(bytes: &[u8]) -> Value {
        let mut assets = vec![json!({"id":90,"name":CHECKSUMS,"size":bytes.len(),"state":"uploaded",
            "browser_download_url":format!("https://github.com/{REPOSITORY}/releases/download/v1.2.3/{CHECKSUMS}"),
            "updated_at":"1970-01-01T00:16:40Z","digest":format!("sha256:{}",crate::toolkit::sha256_hex(bytes))})];
        for (n, m) in MAPPINGS.iter().enumerate() {
            let filename = format!("trunk-pro-1.2.3-{}", m.suffix);
            assets.push(json!({"id":n+10,"name":filename,"size":ARCHIVE.len(),"state":"uploaded",
                "browser_download_url":format!("https://github.com/{REPOSITORY}/releases/download/v1.2.3/{filename}"),
                "updated_at":"1970-01-01T00:16:40Z","digest":format!("sha256:{}",crate::toolkit::sha256_hex(ARCHIVE))}));
        }
        json!({"id":7,"tag_name":"v1.2.3","draft":false,"prerelease":false,"html_url":target().url,
            "published_at":"1970-01-01T00:16:40Z","assets":assets})
    }
    fn raw(body: Vec<u8>) -> HttpResponse { HttpResponse { status: 200, headers: BTreeMap::new(), body, body_complete: true } }
    fn response(v: Value) -> HttpResponse { raw(serde_json::to_vec(&v).unwrap()) }
    pub(crate) fn responses(bytes: Vec<u8>) -> Vec<HttpResponse> { let d = published(&bytes); vec![response(d.clone()), raw(bytes), response(d)] }
    fn run_as(running: &str, os: &str, arch: &str, want: Option<&Version>, observation: ReleaseObservation, responses: Vec<HttpResponse>) -> (Plan, Vec<String>) {
        let queue = RefCell::new(VecDeque::from(responses)); let calls = RefCell::new(Vec::new());
        let out = assess(Plan::new(running, os, arch, 1000.0), want, observation, &|url, limit, timeout| {
            assert!(limit <= DETAIL_BYTES); assert!(timeout <= Duration::from_secs(20) && !timeout.is_zero());
            calls.borrow_mut().push(url.to_string()); Ok(queue.borrow_mut().pop_front().expect("unexpected request"))
        }, &|| Duration::ZERO, &|| 1000.0);
        (out, calls.into_inner())
    }
    pub(crate) fn run(rs: Vec<HttpResponse>) -> (Plan, Vec<String>) { run_as("1.0.0", "linux", "x86_64", None, observation(), rs) }
    fn code(out: &Plan, expected: &str, exit: u8) { assert_eq!(out.assessment.code, expected); assert_eq!(out.exit_code, exit); }

    #[test]
    fn checksum_fixture_selects_native_cli_without_archive_requests() {
        for (os,arch,id) in [("linux","x86_64","linux-x86_64"),("linux","aarch64","linux-aarch64"),("windows","x86_64","windows-x86_64"),("macos","aarch64","macos-cli"),("macos","x86_64","macos-cli")] {
            let(out,calls)=run_as("0.6.2",os,arch,None,observation(),responses(GOLD.to_vec()));code(&out,"packageMetadataAvailable",0);
            assert_eq!(out.package.as_ref().unwrap().id,id);assert_eq!(calls,[format!("{API}/7"),format!("{API}/assets/90"),format!("{API}/7")]);
            assert!(!out.archive_bytes_verified);assert_eq!(out.installed_provenance,"notEstablished");assert_eq!(out.compatibility,"notAssessed");
        }
        for m in MAPPINGS { for arch in m.architectures {
            let queue=RefCell::new(VecDeque::from(responses(GOLD.to_vec())));
            let out=assess_kind(Plan::new("1.0.0",m.os,arch,1000.0),m.kind,None,observation(),&|_,_,_|Ok(queue.borrow_mut().pop_front().unwrap()),&||Duration::ZERO,&||1000.0);
            code(&out,"packageMetadataAvailable",0);assert_eq!(out.package.unwrap().id,m.id);
        } }
        assert!(package_mapping(PackageKind::NativeCli,"browser","wasm32").is_none());
        assert!(package_mapping(PackageKind::NativeCli,"docker","amd64").is_none());
    }
    #[test]
    fn text_and_json_explain_observations_without_install_or_authentication_claims() {
        let (out,_) = run(responses(GOLD.to_vec())); let text = out.output(false); let v: Value = serde_json::from_str(&out.output(true)).unwrap();
        assert!(text.contains("Published SHA-256")); assert!(text.contains("does not authorize installation"));
        assert_eq!(v["publisherAuthentication"],"notEstablished"); assert_eq!(v["archiveBytesVerified"],false);
        assert_eq!(v["check"]["lastSuccessAt"],1000.0); assert_eq!(v["snapshotId"],"fixture-snapshot");
        assert_eq!(v["package"]["assetId"],12); assert_eq!(v["package"]["id"],"linux-x86_64"); assert_eq!(v["retryAfter"],Value::Null);
    }
    #[test]
    fn missing_checksums_or_package_are_explicit_diagnostics() {
        for (index,expected) in [(0,"checksumsMissing"),(3,"packageMissing")] {
            let mut d=published(GOLD);d["assets"].as_array_mut().unwrap().remove(index);
            let(out,calls)=run(vec![response(d)]);code(&out,expected,0);assert_eq!(calls.len(),1);assert!(out.package.is_none());assert!(out.checksums.is_none());
        }
    }
    #[test]
    fn unsupported_platform_does_not_fetch_assets() {
        for (os,arch) in [("linux","arm"),("windows","aarch64"),("freebsd","x86_64"),("browser","wasm32")] {
            let (out,calls)=run_as("1.0.0",os,arch,None,observation(),vec![]);code(&out,"unsupportedPlatform",0);assert!(calls.is_empty());
        }
    }
    #[test]
    fn only_selected_platform_presence_and_facts_are_required() {
        let mut d=published(GOLD);d["assets"].as_array_mut().unwrap().retain(|a| a["name"]==CHECKSUMS || a["name"]=="trunk-pro-1.2.3-linux-x86_64.tar.gz");
        let mut after=d.clone();after["assets"].as_array_mut().unwrap().push(json!({"id":999,"name":"future-package","size":0,"state":"new","updated_at":"bad","browser_download_url":"bad"}));
        let(out,_)=run(vec![response(d),raw(GOLD.to_vec()),response(after)]);code(&out,"packageMetadataAvailable",0);
    }
    #[test]
    fn checksum_text_rejects_ambiguity_malformed_records_and_missing_exact_name() {
        for bytes in [b"".to_vec(),vec![255],b"# comment".to_vec(),format!("{} ./archive.zip\n","a".repeat(64)).into_bytes(),
            [GOLD,GOLD].concat(),format!("{}  a.zip\n{}  a.zip\n","a".repeat(64),"b".repeat(64)).into_bytes(),
            format!("{} a.zip\n","a".repeat(64)).into_bytes(),format!("{}  a.zip\n","g".repeat(64)).into_bytes()] {
            let(out,_)=run(responses(bytes));code(&out,"invalidMetadata",1);assert!(out.package.is_none());
        }
        let sums=format!("{}  other.zip\n",crate::toolkit::sha256_hex(ARCHIVE));let(out,_)=run(responses(sums.into_bytes()));code(&out,"checksumMissing",1);
        let sums=String::from_utf8(GOLD.to_vec()).unwrap().lines().map(|l|format!("{}{}\n",l[..64].to_ascii_uppercase(),&l[64..])).collect::<String>();
        assert!(checksums(sums.as_bytes()).is_ok());
        let(out,_)=run(responses(sums.into_bytes()));code(&out,"packageMetadataAvailable",0);
        assert!(checksums(String::from_utf8(GOLD.to_vec()).unwrap().replace("  "," *").replace('\n',"\r\n").as_bytes()).is_ok());
    }
    #[test]
    fn unsafe_checksum_names_are_rejected() {
        for name in ["../escape","/escape","a/b","a\\b","a:b","a b",".hidden","a.","CON.zip","NUL","COM1.zip","a\t.zip","a%2f.zip","é.zip"] {
            let bytes=format!("{}  {name}\n","a".repeat(64));assert!(checksums(bytes.as_bytes()).is_err(),"{name}");
        }
    }
    #[test]
    fn duplicate_json_keys_and_parser_budgets_are_bounded() {
        for body in [br#"{"a":1,"a":1}"#.to_vec(),br#"{"nested":{"a":1,"a":2}}"#.to_vec(),b"{} {}".to_vec(),
            [vec![b'[';18],b"null".to_vec(),vec![b']';18]].concat(),format!("[{}null]","null,".repeat(32_768)).into_bytes(),vec![b' ';DETAIL_BYTES as usize+1]] { assert!(unique_json(&body,DETAIL_BYTES).is_err()); }
        let mut rs=responses(GOLD.to_vec());rs[1].body_complete=false;let(out,_)=run(rs);code(&out,"invalidMetadata",1);
        let(out,_)=run(responses(vec![b' ';CHECKSUM_BYTES as usize+1]));code(&out,"invalidMetadata",1);
    }
    #[test]
    fn release_identity_and_eligibility_must_match_the_pinned_catalogue() {
        for (key,value) in [("id",json!(8)),("tag_name",json!("v1.2.4")),("draft",json!(true)),("prerelease",json!(true)),
            ("html_url",json!("https://evil.example/release")),("published_at",json!("1970-01-01T00:16:41Z"))] {
            let mut d=published(GOLD);d[key]=value;let(out,calls)=run(vec![response(d)]);code(&out,"sourceChanged",1);assert_eq!(calls.len(),1);
        }
    }
    #[test]
    fn github_asset_identity_size_digest_and_state_are_bound() {
        for (index,key,value) in [(0,"digest",json!(format!("sha256:{}","0".repeat(64)))),(0,"size",json!(GOLD.len()+1)),
            (0,"state",json!("new")),(0,"size",json!(CHECKSUM_BYTES+1)),(3,"size",json!(0)),(3,"digest",json!("sha256:invalid")),
            (3,"browser_download_url",json!("https://evil.example/archive")),(0,"id",json!(0)),(0,"updated_at",json!("not a time"))] {
            let mut d=published(GOLD);d["assets"][index][key]=value;let rs=vec![response(d.clone()),raw(GOLD.to_vec()),response(d)];let(out,_)=run(rs);code(&out,"invalidMetadata",1);assert!(out.package.is_none());
        }
        for duplicate in ["id","name"] {let mut d=published(GOLD);d["assets"][1][duplicate]=d["assets"][0][duplicate].clone();let(out,_)=run(vec![response(d)]);code(&out,"invalidMetadata",1);}
    }
    #[test]
    fn missing_legacy_github_digests_do_not_invent_byte_verification() {
        let mut d=published(GOLD);for a in d["assets"].as_array_mut().unwrap(){a.as_object_mut().unwrap().remove("digest");}
        let(out,_)=run(vec![response(d.clone()),raw(GOLD.to_vec()),response(d)]);code(&out,"packageMetadataAvailable",0);assert!(!out.archive_bytes_verified);
    }
    #[test]
    fn replacements_are_detected_before_a_package_is_exposed() {
        for index in [0,3] {let before=published(GOLD);let mut after=before.clone();after["assets"][index]["updated_at"]=json!("1970-01-01T00:16:41Z");
            let(out,calls)=run(vec![response(before),raw(GOLD.to_vec()),response(after)]);code(&out,"sourceChanged",1);assert_eq!(calls.len(),3);assert!(out.package.is_none());}
    }
    fn redirect(location:&str)->HttpResponse {let mut r=raw(vec![]);r.status=302;r.headers.insert("location".into(),location.into());r}
    #[test]
    fn approved_asset_redirects_do_not_leak_temporary_query_strings() {
        let destination="https://release-assets.githubusercontent.com/github-production-release-asset/123/a-b?fixtureSecret=opaque";
        let mut rs=responses(GOLD.to_vec());rs.insert(1,redirect(destination));let(out,calls)=run(rs);code(&out,"packageMetadataAvailable",0);assert_eq!(calls.len(),4);
        assert_eq!(calls[2],destination);assert!(!out.output(true).contains("fixtureSecret"));assert!(!out.output(false).contains("fixtureSecret"));
        assert!(download_url("https://github.com/TrunkRecorder/trunk-recorder-pro/releases/download/v1.2.3%2Bbuild/trunk-pro-1.2.3%2Bbuild-linux-x86_64.tar.gz","v1.2.3+build","trunk-pro-1.2.3+build-linux-x86_64.tar.gz"));
    }
    #[test]
    fn hostile_destinations_are_rejected_before_the_next_request() {
        for url in ["http://release-assets.githubusercontent.com/github-production-release-asset/123/a-b", "https://github.com@evil.example/archive",
            "https://release-assets.githubusercontent.com.evil.example/github-production-release-asset/123/a-b","https://127.0.0.1/secret",
            "https://release-assets.githubusercontent.com/github-production-release-asset/123/%2e%2e","https://release-assets.githubusercontent.com:443/github-production-release-asset/123/a-b",
            "https://release-assets.githubusercontent.com/github-production-release-asset/123/a-b#fragment","/relative/location"] {
            let mut rs=responses(GOLD.to_vec());rs.insert(1,redirect(url));let(out,calls)=run(rs);code(&out,"invalidMetadata",1);assert_eq!(calls.len(),2);assert!(out.package.is_none());
        }
    }
    #[test]
    fn redirect_loops_and_hop_limits_are_explicit_failures() {
        let mut rs=responses(GOLD.to_vec());rs.insert(1,redirect(&format!("{API}/assets/90")));let(out,calls)=run(rs);code(&out,"invalidMetadata",1);assert_eq!(calls.len(),2);
        let mut rs=vec![response(published(GOLD))];for n in 0..4 {rs.push(redirect(&format!("https://release-assets.githubusercontent.com/github-production-release-asset/123/a-{n}")));}
        let(out,calls)=run(rs);code(&out,"invalidMetadata",1);assert_eq!(calls.len(),5);
    }
    #[test]
    fn the_metadata_deadline_is_shared_across_all_requests() {
        let elapsed=Cell::new(Duration::ZERO);let calls=Cell::new(0);let rs=RefCell::new(VecDeque::from(responses(GOLD.to_vec())));
        let out=assess(Plan::new("1.0.0","linux","x86_64",1000.0),None,observation(),&|_,_,timeout| {
            let n=calls.get();calls.set(n+1);if n==1 {assert!(timeout<=Duration::from_secs(11));}
            elapsed.set(Duration::from_secs(if n==0 {19}else{30}));Ok(rs.borrow_mut().pop_front().unwrap())
        },&||elapsed.get(),&||1000.0);
        code(&out,"deadline",1);assert_eq!(calls.get(),2);assert!(out.package.is_none());
    }
    #[test]
    fn rate_limits_retain_the_greatest_retry_time_even_with_an_unreadable_body() {
        for status in [403,429] {let mut r=raw(br#"{"message":"rate limit private text"}"#.to_vec());r.status=status;r.body_complete=false;
            r.headers.insert("retry-after".into(),"120".into());r.headers.insert("x-ratelimit-reset".into(),"1300".into());r.headers.insert("x-ratelimit-remaining".into(),"0".into());
            let(out,calls)=run(vec![r]);code(&out,"rateLimited",1);assert_eq!(out.retry_after,Some(1300.0));assert_eq!(calls.len(),1);assert!(!out.output(true).contains("private text"));}
        let mut r=raw(br#"{"message":"secondary rate limit private text"}"#.to_vec());r.status=403;let(out,_)=run(vec![r]);code(&out,"rateLimited",1);assert_eq!(out.retry_after,Some(1060.0));
    }
    #[test]
    fn successful_exhaustion_headers_prevent_the_next_metadata_request() {
        let mut r=response(published(GOLD));r.headers.insert("x-ratelimit-remaining".into(),"0".into());r.headers.insert("x-ratelimit-reset".into(),"1300".into());
        let(out,calls)=run(vec![r]);code(&out,"rateLimited",1);assert_eq!(calls.len(),1);assert_eq!(out.retry_after,Some(1300.0));
    }
    #[test]
    fn final_source_observation_can_be_valid_but_exhaust_quota() {
        let mut rs=responses(GOLD.to_vec());rs[2].headers.insert("x-ratelimit-remaining".into(),"0".into());rs[2].headers.insert("x-ratelimit-reset".into(),"1300".into());
        let(out,calls)=run(rs);code(&out,"packageMetadataAvailable",0);assert_eq!(out.retry_after,Some(1300.0));assert!(out.package.is_some());assert_eq!(calls.len(),3);
    }
    #[test]
    fn no_upgrade_and_explicit_downgrade_inspection_are_distinct() {
        for running in ["1.2.3","2.0.0-dev.1"] {let(out,calls)=run_as(running,"linux","x86_64",None,observation(),vec![]);code(&out,"noUpgrade",0);assert!(calls.is_empty());}
        let want=Version::parse("1.2.3").unwrap();let(out,_)=run_as("2.0.0","linux","x86_64",Some(&want),observation(),responses(GOLD.to_vec()));code(&out,"packageMetadataAvailable",0);assert_eq!(out.comparison,"downgrade");assert!(!out.archive_bytes_verified);
        let(out,_)=run_as("unknown","linux","x86_64",None,observation(),responses(GOLD.to_vec()));assert_eq!(out.comparison,"unknown");assert_eq!(out.running_prerelease,None);
    }
    #[test]
    fn stable_ambiguity_requires_an_exact_unique_requested_version() {
        let mut rows=vec![target(),target()];rows[0].version="1.2.3+one".into();rows[0].tag="v1.2.3+one".into();rows[1].version="1.2.3+two".into();rows[1].id=8;
        assert_eq!(select(&rows,None).unwrap_err().code,"targetAmbiguous");let want=Version::parse("1.2.3+one").unwrap();assert_eq!(select(&rows,Some(&want)).unwrap().unwrap().tag,"v1.2.3+one");
        assert_eq!(select(&rows,Some(&Version::parse("1.2.3").unwrap())).unwrap_err().code,"targetMissing");
        rows[1]=rows[0].clone();rows[1].id=9;assert_eq!(select(&rows,Some(&want)).unwrap_err().exit,2);
    }
    #[test]
    fn incomplete_stale_and_empty_observations_never_fetch_package_metadata() {
        let mut o=observation();o.status.freshness="stale";let(out,calls)=run_as("1.0.0","linux","x86_64",None,o,vec![]);code(&out,"staleObservation",1);assert!(calls.is_empty());
        let mut o=observation();o.releases.clear();o.status.latest_stable=None;let(out,calls)=run_as("1.0.0","linux","x86_64",None,o,vec![]);code(&out,"noStable",0);assert!(calls.is_empty());
        let mut o=observation();let mut r=raw(vec![]);r.status=429;o.status.error=release_check::response_failure(&r,1000.0);o.status.retry_after=Some(1300.0);
        let(out,calls)=run_as("1.0.0","linux","x86_64",None,o,vec![]);code(&out,"rateLimited",1);assert_eq!(out.retry_after,Some(1300.0));assert!(calls.is_empty());
    }
    #[test]
    fn planner_arguments_are_validated_before_discovery() {
        let parse=|s:&[&str]|crate::Args::parse(&s.iter().map(|s|s.to_string()).collect::<Vec<_>>());
        for args in [vec!["plan"],vec!["--json","plan"],vec!["plan","--json=0"],vec!["--version","v1.2.3","plan","--json"]] {assert!(requested(&parse(&args)).is_ok());}
        for args in [vec!["plan","--version"],vec!["plan","--version","01.2.3"],vec!["plan","--version","1.2.3-rc.1"],vec!["plan","--url","https://evil.example"],
            vec!["plan","extra"],vec!["plan","--json=other"],vec!["plan","--version=1.2.3","--version=1.2.4"]] {assert_eq!(requested(&parse(&args)).unwrap_err().exit,2);}
    }

    #[test]
    fn short_retry_after_respects_the_shared_minimum() {
        let mut r=raw(vec![]);r.status=429;r.headers.insert("retry-after".into(),"1".into());
        let(out,calls)=run(vec![r]);code(&out,"rateLimited",1);assert_eq!(out.retry_after,Some(1060.0));assert_eq!(calls.len(),1);
    }
    #[test]
    fn failed_transport_and_http_errors_are_sanitized() {
        let out=assess(Plan::new("1.0.0","linux","x86_64",1000.0),None,observation(),&|_,_,_|Err("private transport diagnostic ?token=fixture".into()),&||Duration::ZERO,&||1000.0);
        code(&out,"networkError",1);assert!(!out.output(true).contains("token="));
        for (status,expected) in [(404,"sourceChanged"),(500,"networkError")] {let mut r=raw(vec![]);r.status=status;let(out,calls)=run(vec![r]);code(&out,expected,1);assert_eq!(calls.len(),1);}
    }
    #[test]
    fn stable_build_metadata_and_reordered_assets_remain_valid() {
        let bytes=String::from_utf8(GOLD.to_vec()).unwrap().replace("1.2.3","1.2.3+build").into_bytes();let mut d=published(&bytes);
        let mut t=target();t.tag="v1.2.3+build".into();t.version="1.2.3+build".into();t.url.push_str("+build");d["tag_name"]=json!(t.tag);d["html_url"]=json!(t.url);
        for a in d["assets"].as_array_mut().unwrap(){a["name"]=json!(a["name"].as_str().unwrap().replace("1.2.3","1.2.3+build"));a["browser_download_url"]=json!(a["browser_download_url"].as_str().unwrap().replace("1.2.3","1.2.3+build"));}
        let mut after=d.clone();after["assets"].as_array_mut().unwrap().reverse();let mut o=observation();o.releases=vec![t.clone()];o.status.latest_stable=Some(t);
        let(out,_)=run_as("1.0.0","linux","x86_64",None,o,vec![response(d),raw(bytes),response(after)]);code(&out,"packageMetadataAvailable",0);
    }
}
