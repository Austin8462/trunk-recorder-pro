//! Read-only stable-release package metadata. A plan is never install permission.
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
const INVENTORY: &str = "release-inventory.json";
const INVENTORY_BYTES: u64 = 256 << 10;
const DETAIL_BYTES: u64 = 1 << 20;
const METADATA_TIME: Duration = Duration::from_secs(30);
const MAX_INTEGER: u64 = 9_007_199_254_740_991;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Assessment { code: &'static str, message: &'static str }

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct InventorySource {
    asset_id: u64, url: String, updated_at: String, size: u64, sha256: String,
    schema_version: u64, declared_source_commit: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Package {
    id: String, asset_id: u64, filename: String, size: u64, sha256: String,
    download_url: String, updated_at: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Plan {
    schema_version: u8,
    repository: &'static str,
    created_at: f64,
    running_version: String,
    running_prerelease: Option<bool>,
    os: String,
    architecture: String,
    check: Option<Status>,
    snapshot_id: Option<String>,
    target: Option<StableRelease>,
    comparison: &'static str,
    assessment: Assessment,
    inventory: Option<InventorySource>,
    package: Option<Package>,
    archive_bytes_verified: bool,
    publisher_authentication: &'static str,
    installed_provenance: &'static str,
    compatibility: &'static str,
    retry_after: Option<f64>,
    exit_code: u8,
}

#[derive(Debug)]
struct Fault { code: &'static str, message: &'static str, exit: u8, retry: Option<f64> }
fn fault(code: &'static str, message: &'static str, exit: u8) -> Fault { Fault { code, message, exit, retry: None } }
fn invalid() -> Fault { fault("invalidMetadata", "Release metadata is invalid or exceeds this planner's limits.", 1) }
fn changed() -> Fault { fault("sourceChanged", "The selected release or asset changed; make a new plan.", 1) }

impl Plan {
    fn new(running: &str, os: &str, arch: &str, at: f64) -> Self {
        Self { schema_version: 1, repository: REPOSITORY, created_at: at, running_version: running.into(),
            running_prerelease: Version::parse(running).ok().map(|v| !v.pre.is_empty()), os: os.into(), architecture: arch.into(),
            check: None, snapshot_id: None, target: None, comparison: "unknown",
            assessment: Assessment { code: "unknown", message: "No release observation is available." }, inventory: None, package: None,
            archive_bytes_verified: false, publisher_authentication: "notEstablished", installed_provenance: "notEstablished",
            compatibility: "notAssessed", retry_after: None, exit_code: 0 }
    }
    fn report(&mut self, code: &'static str, message: &'static str) { self.assessment = Assessment { code, message }; }
    fn fail(&mut self, e: Fault) {
        self.report(e.code, e.message); self.exit_code = e.exit;
        if let Some(t) = e.retry { self.retry_after = Some(self.retry_after.unwrap_or(t).max(t)); }
    }
    fn output(&self, json: bool) -> String {
        if json { return serde_json::to_string_pretty(self).unwrap(); }
        let target = self.target.as_ref().map(|r| r.tag.as_str()).unwrap_or("none");
        let package = self.package.as_ref().map(|p| format!("\nPackage metadata: {} · {} bytes\nPublished SHA-256: {}", p.filename, p.size, p.sha256)).unwrap_or_default();
        let retry = self.retry_after.map(|t| format!("\nRetry no earlier than Unix time {t:.0}.")).unwrap_or_default();
        format!("Declared version: {}\nRuntime: {} / {}\nStable target: {} · {}\n{}: {}{}{}\nArchive bytes: not verified. Publisher authentication and installed provenance: not established.\nCompatibility: not assessed. This read-only plan does not authorize installation.",
            self.running_version, self.os, self.architecture, target, self.comparison, self.assessment.code, self.assessment.message, package, retry)
    }
}

/// Exact requested SemVer; a leading v is accepted, as it is for release tags.
fn requested(a: &crate::Args) -> Result<Option<Version>, Fault> {
    if a.positional.iter().map(String::as_str).collect::<Vec<_>>() != ["plan"] ||
        a.opts.iter().any(|(k, v)| !["json", "version"].contains(&k.as_str()) || v.len() != 1) ||
        a.get("json").is_some_and(|v| !["0", "1"].contains(&v)) {
        return Err(fault("invalidArguments", "Usage: trunk-pro update plan [--version VERSION] [--json]", 2));
    }
    a.get("version").map(|v| {
        let v = v.strip_prefix('v').unwrap_or(v);
        if v.len() > 128 { return Err(fault("invalidTarget", "The requested version must be a stable SemVer.", 2)); }
        Version::parse(v).ok().filter(|v| v.pre.is_empty()).ok_or_else(|| fault("invalidTarget", "The requested version must be a stable SemVer.", 2))
    }).transpose()
}

pub fn cli(a: &crate::Args) {
    let mut plan = Plan::new(env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH, crate::clock::unix_s());
    match requested(a) {
        Err(e) => plan.fail(e),
        Ok(want) => {
            let observation = release_check::observe_for_plan();
            let began = Instant::now();
            plan = assess(plan, want.as_ref(), observation, &store::get_metadata_response, &|| began.elapsed(), &crate::clock::unix_s);
        }
    }
    println!("{}", plan.output(a.flag("json")));
    if plan.exit_code != 0 { std::process::exit(plan.exit_code as i32); }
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

fn native_package(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("linux", "x86_64") => Some("linux-x86_64"), ("linux", "aarch64") => Some("linux-aarch64"),
        ("windows", "x86_64") => Some("windows-x86_64"), ("macos", "x86_64" | "aarch64") => Some("macos-cli"), _ => None,
    }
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

fn inventory_destination(url: &str, initial: &str, browser: &str) -> bool {
    if url == initial || url == browser { return true; }
    let Some(u) = uri(url) else { return false; };
    if u.authority().map(|a| a.as_str()) != Some("release-assets.githubusercontent.com") { return false; }
    let Some(path) = u.path().strip_prefix("/github-production-release-asset/") else { return false; };
    let parts: Vec<_> = path.split('/').collect();
    parts.len() == 2 && !parts[0].is_empty() && parts[0].bytes().all(|b| b.is_ascii_digit()) &&
        !parts[1].is_empty() && parts[1].bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn validate_asset(a: &Asset, tag: &str) -> Result<(), Fault> {
    if a.state != "uploaded" || a.size == 0 || a.size > MAX_INTEGER || a.name.len() > 192 ||
        !download_url(&a.browser_download_url, tag, &a.name) || chrono::DateTime::parse_from_rfc3339(&a.updated_at).is_err() { return Err(invalid()); }
    Ok(())
}
fn matches_digest(a: &Asset, sha: &str) -> bool { a.digest.as_ref().is_none_or(|d| d == &format!("sha256:{sha}")) }

type Fetch<'a> = dyn Fn(&str, u64, Duration) -> Result<HttpResponse, String> + 'a;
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

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Inventory {
    schema_version: u64, repository: String, source_commit: String, declared_version: String,
    package_version: String, tag: Option<String>, channel: String, artifacts: Vec<Item>,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Item { id: String, runtime: String, platform: Option<String>, architectures: Vec<String>, format: String, filename: String, size: u64, sha256: String }

struct Mapping { id: &'static str, runtime: &'static str, platform: Option<&'static str>, architectures: &'static [&'static str], format: &'static str, suffix: &'static str }
const MAPPINGS: &[Mapping] = &[
    Mapping { id: "browser", runtime: "browser", platform: None, architectures: &["wasm32"], format: "zip", suffix: "browser.zip" },
    Mapping { id: "linux-aarch64", runtime: "native", platform: Some("linux"), architectures: &["aarch64"], format: "tar.gz", suffix: "linux-aarch64.tar.gz" },
    Mapping { id: "linux-x86_64", runtime: "native", platform: Some("linux"), architectures: &["x86_64"], format: "tar.gz", suffix: "linux-x86_64.tar.gz" },
    Mapping { id: "macos-app", runtime: "native", platform: Some("macos"), architectures: &["aarch64", "x86_64"], format: "dmg", suffix: "macos.dmg" },
    Mapping { id: "macos-cli", runtime: "native", platform: Some("macos"), architectures: &["aarch64", "x86_64"], format: "tar.gz", suffix: "macos-universal.tar.gz" },
    Mapping { id: "windows-x86_64", runtime: "native", platform: Some("windows"), architectures: &["x86_64"], format: "zip", suffix: "windows-x86_64.zip" },
];

fn inventory(bytes: &[u8], target: &StableRelease, d: &Detail) -> Result<Inventory, Fault> {
    let raw = unique_json(bytes, INVENTORY_BYTES)?;
    if raw.get("tag").is_none() || raw.get("artifacts").and_then(Value::as_array).is_none_or(|items| items.iter().any(|i| i.get("platform").is_none())) { return Err(invalid()); }
    let i: Inventory = serde_json::from_value(raw).map_err(|_| invalid())?;
    let version = Version::parse(&i.package_version).ok().filter(|v| v.pre.is_empty());
    if i.schema_version != 1 || !i.repository.eq_ignore_ascii_case(REPOSITORY) || i.source_commit.len() != 40 || !lower_hex(&i.source_commit) ||
        i.declared_version.len() > 128 || i.package_version.len() > 128 || i.declared_version != i.package_version || version.as_ref().map(ToString::to_string).as_deref() != Some(target.version.as_str()) ||
        i.tag.as_deref() != Some(target.tag.as_str()) || target.tag.strip_prefix('v') != Some(i.package_version.as_str()) || i.channel != "stable" || i.artifacts.len() != 6 { return Err(invalid()); }
    let mut ids = BTreeSet::new(); let mut names = BTreeSet::new();
    for a in &i.artifacts {
        let m = MAPPINGS.iter().find(|m| m.id == a.id).ok_or_else(invalid)?;
        if !ids.insert(&a.id) || !names.insert(&a.filename) || a.runtime != m.runtime || a.platform.as_deref() != m.platform || a.architectures.iter().map(String::as_str).collect::<Vec<_>>() != m.architectures ||
            a.format != m.format || a.filename != format!("trunk-pro-{}-{}", i.package_version, m.suffix) || a.size == 0 || a.size > MAX_INTEGER || a.sha256.len() != 64 || !lower_hex(&a.sha256) { return Err(invalid()); }
        let published = single_asset(d, &a.filename)?.ok_or_else(invalid)?;
        validate_asset(published, &target.tag)?;
        if published.size != a.size || !matches_digest(published, &a.sha256) { return Err(invalid()); }
    }
    Ok(i)
}
fn lower_hex(s: &str) -> bool { s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) }

fn assess(mut plan: Plan, want: Option<&Version>, observation: ReleaseObservation, fetch: &Fetch<'_>, elapsed: &dyn Fn() -> Duration, unix: &dyn Fn() -> f64) -> Plan {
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
        let Some(package_id) = native_package(&plan.os, &plan.architecture) else { plan.report("unsupportedPlatform", "No native CLI package mapping is supported for this runtime."); return Ok(()); };
        let detail_url = format!("{API}/{}", target.id);
        let before = phase.read(&detail_url, DETAIL_BYTES, &|u| u == detail_url)?;
        let before = detail(&before.body, &target)?;
        let Some(asset) = single_asset(&before, INVENTORY)? else { plan.report("inventoryMissing", "No package inventory was found in this release metadata; release browsing remains available."); return Ok(()); };
        validate_asset(asset, &target.tag)?;
        if asset.size > INVENTORY_BYTES { return Err(invalid()); }
        let initial = format!("{API}/assets/{}", asset.id);
        let r = phase.read(&initial, INVENTORY_BYTES, &|u| inventory_destination(u, &initial, &asset.browser_download_url))?;
        let sha = crate::toolkit::sha256_hex(&r.body);
        if r.body.len() as u64 != asset.size || !matches_digest(asset, &sha) { return Err(invalid()); }
        let raw = unique_json(&r.body, INVENTORY_BYTES)?;
        let schema = raw.get("schemaVersion").and_then(Value::as_u64).filter(|n| *n > 0 && *n <= MAX_INTEGER).ok_or_else(invalid)?;
        plan.inventory = Some(InventorySource { asset_id: asset.id, url: initial, updated_at: asset.updated_at.clone(), size: asset.size, sha256: sha,
            schema_version: schema, declared_source_commit: None });
        if schema != 1 { plan.report("inventoryUnsupported", "This inventory schema is not supported; no package was selected."); return Ok(()); }
        let inventory = inventory(&r.body, &target, &before)?;
        plan.inventory.as_mut().unwrap().declared_source_commit = Some(inventory.source_commit);
        let item = inventory.artifacts.iter().find(|a| a.id == package_id).unwrap();
        let selected = single_asset(&before, &item.filename)?.unwrap();
        let after = phase.read(&detail_url, DETAIL_BYTES, &|u| u == detail_url)?;
        if detail(&after.body, &target)? != before { return Err(changed()); }
        plan.package = Some(Package { id: item.id.clone(), asset_id: selected.id, filename: item.filename.clone(), size: item.size, sha256: item.sha256.clone(),
            download_url: selected.browser_download_url.clone(), updated_at: selected.updated_at.clone() });
        plan.report("packageMetadataAvailable", "Published metadata identifies a package. Its archive bytes and installation requirements are not verified.");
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
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::{BTreeMap, VecDeque};
    use serde_json::json;

    // Generated by the independently pinned inventory producer from six synthetic
    // byte files. Its sourceCommit is synthetic, not an installed-build claim.
    const GOLD: &[u8] = include_bytes!("../tests/fixtures/release-inventory-v1.json");
    fn golden() -> Value { serde_json::from_slice(GOLD).unwrap() }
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
    fn published(bytes: &[u8]) -> Value {
        let mut assets = vec![json!({"id":90,"name":INVENTORY,"size":bytes.len(),"state":"uploaded",
            "browser_download_url":format!("https://github.com/{REPOSITORY}/releases/download/v1.2.3/{INVENTORY}"),
            "updated_at":"1970-01-01T00:16:40Z","digest":format!("sha256:{}",crate::toolkit::sha256_hex(bytes))})];
        for (n, a) in golden()["artifacts"].as_array().unwrap().iter().enumerate() {
            assets.push(json!({"id":n+10,"name":a["filename"],"size":a["size"],"state":"uploaded",
                "browser_download_url":format!("https://github.com/{REPOSITORY}/releases/download/v1.2.3/{}",a["filename"].as_str().unwrap()),
                "updated_at":"1970-01-01T00:16:40Z","digest":format!("sha256:{}",a["sha256"].as_str().unwrap())}));
        }
        json!({"id":7,"tag_name":"v1.2.3","draft":false,"prerelease":false,"html_url":target().url,
            "published_at":"1970-01-01T00:16:40Z","assets":assets})
    }
    fn raw(body: Vec<u8>) -> HttpResponse { HttpResponse { status: 200, headers: BTreeMap::new(), body, body_complete: true } }
    fn response(v: Value) -> HttpResponse { raw(serde_json::to_vec(&v).unwrap()) }
    fn responses(bytes: Vec<u8>) -> Vec<HttpResponse> { let d = published(&bytes); vec![response(d.clone()), raw(bytes), response(d)] }
    fn run_as(running: &str, os: &str, arch: &str, want: Option<&Version>, observation: ReleaseObservation, responses: Vec<HttpResponse>) -> (Plan, Vec<String>) {
        let queue = RefCell::new(VecDeque::from(responses)); let calls = RefCell::new(Vec::new());
        let out = assess(Plan::new(running, os, arch, 1000.0), want, observation, &|url, limit, timeout| {
            assert!(limit <= DETAIL_BYTES); assert!(timeout <= Duration::from_secs(20) && !timeout.is_zero());
            calls.borrow_mut().push(url.to_string()); Ok(queue.borrow_mut().pop_front().expect("unexpected request"))
        }, &|| Duration::ZERO, &|| 1000.0);
        (out, calls.into_inner())
    }
    fn run(rs: Vec<HttpResponse>) -> (Plan, Vec<String>) { run_as("1.0.0", "linux", "x86_64", None, observation(), rs) }
    fn code(out: &Plan, expected: &str, exit: u8) { assert_eq!(out.assessment.code, expected); assert_eq!(out.exit_code, exit); }

    #[test]
    fn producer_fixture_selects_each_native_cli_mapping_without_archive_requests() {
        for (os, arch, id) in [("linux","x86_64","linux-x86_64"),("linux","aarch64","linux-aarch64"),
            ("windows","x86_64","windows-x86_64"),("macos","aarch64","macos-cli"),("macos","x86_64","macos-cli")] {
            let (out, calls) = run_as("0.6.2", os, arch, None, observation(), responses(GOLD.to_vec()));
            code(&out,"packageMetadataAvailable",0); assert_eq!(out.package.as_ref().unwrap().id,id);
            assert_eq!(calls, [format!("{API}/7"),format!("{API}/assets/90"),format!("{API}/7")]);
            assert_eq!(out.inventory.as_ref().unwrap().declared_source_commit.as_deref(),Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
            assert!(!out.archive_bytes_verified); assert_eq!(out.installed_provenance,"notEstablished"); assert_eq!(out.compatibility,"notAssessed");
        }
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
    fn missing_inventory_is_an_expected_legacy_result() {
        let mut d=published(GOLD);d["assets"].as_array_mut().unwrap().remove(0);
        let (out,calls)=run(vec![response(d)]);code(&out,"inventoryMissing",0);assert_eq!(calls.len(),1);assert!(out.package.is_none());assert!(out.inventory.is_none());
    }
    #[test]
    fn unsupported_platform_does_not_fetch_assets() {
        for (os,arch) in [("linux","arm"),("windows","aarch64"),("freebsd","x86_64"),("browser","wasm32")] {
            let (out,calls)=run_as("1.0.0",os,arch,None,observation(),vec![]);code(&out,"unsupportedPlatform",0);assert!(calls.is_empty());
        }
    }
    #[test]
    fn unknown_schema_is_distinct_from_invalid_v1() {
        let mut v=golden();v["schemaVersion"]=json!(2);let (out,calls)=run(responses(serde_json::to_vec(&v).unwrap()));
        code(&out,"inventoryUnsupported",0);assert_eq!(calls.len(),2);assert_eq!(out.inventory.unwrap().schema_version,2);assert!(out.package.is_none());
        for n in [json!(null),json!(0),json!(1.0),json!("1"),json!(true)] {
            let mut v=golden();v["schemaVersion"]=n;let (out,_)=run(responses(serde_json::to_vec(&v).unwrap()));code(&out,"invalidMetadata",1);
        }
    }
    #[test]
    fn invalid_inventory_identity_and_version_relationships_are_rejected() {
        for (key,value) in [("repository",json!("evil/trunk-recorder-pro")),("repository",json!("https://github.com/TrunkRecorder/trunk-recorder-pro")),
            ("sourceCommit",json!("A".repeat(40))),("sourceCommit",json!("abc")),("declaredVersion",json!("1.0.0")),("declaredVersion",json!("v1.2.3")),
            ("packageVersion",json!("1.2.3-dev.aaaaaaa")),("packageVersion",json!("1.2.3+other")),("tag",json!(null)),("tag",json!("v1.2.4")),
            ("channel",json!("development")),("unexpected",json!(1))] {
            let mut v=golden();v[key]=value;let(out,_)=run(responses(serde_json::to_vec(&v).unwrap()));code(&out,"invalidMetadata",1);assert!(out.package.is_none());
        }
        let mut v=golden();v.as_object_mut().unwrap().remove("tag");let(out,_)=run(responses(serde_json::to_vec(&v).unwrap()));code(&out,"invalidMetadata",1);
    }
    #[test]
    fn artifact_types_mappings_names_sizes_and_hashes_are_strict() {
        for (key,value) in [("id",json!("other")),("runtime",json!("native")),("platform",json!("linux")),("architectures",json!(["x86_64"])),
            ("format",json!("tar.gz")),("filename",json!("../evil.zip")),("filename",json!("trunk-pro-1.2.3-browser.zip/extra")),
            ("size",json!(0)),("size",json!(-1)),("size",json!(1.5)),("size",json!(9_007_199_254_740_992u64)),
            ("sha256",json!("A".repeat(64))),("sha256",json!("0".repeat(63))),("extra",json!(true))] {
            let mut v=golden();v["artifacts"][0][key]=value;let(out,_)=run(responses(serde_json::to_vec(&v).unwrap()));code(&out,"invalidMetadata",1);
        }
        for missing in ["platform","runtime","sha256"] {let mut v=golden();v["artifacts"][0].as_object_mut().unwrap().remove(missing);let(out,_)=run(responses(serde_json::to_vec(&v).unwrap()));code(&out,"invalidMetadata",1);}
        for extra in [false,true] {let mut v=golden();if extra {let a=v["artifacts"][0].clone();v["artifacts"].as_array_mut().unwrap().push(a);} else {v["artifacts"].as_array_mut().unwrap().pop();}let(out,_)=run(responses(serde_json::to_vec(&v).unwrap()));code(&out,"invalidMetadata",1);}
        let mut v=golden();v["artifacts"][1]=v["artifacts"][0].clone();let(out,_)=run(responses(serde_json::to_vec(&v).unwrap()));code(&out,"invalidMetadata",1);
    }
    #[test]
    fn duplicate_keys_trailing_json_depth_nodes_and_byte_limits_are_bounded() {
        for body in [br#"{"a":1,"a":1}"#.to_vec(),br#"{"nested":{"a":1,"a":2}}"#.to_vec(),b"{} {}".to_vec(),
            [vec![b'[';18],b"null".to_vec(),vec![b']';18]].concat(),format!("[{}null]","null,".repeat(32_768)).into_bytes(),vec![b' ';INVENTORY_BYTES as usize+1]] {
            assert!(unique_json(&body,INVENTORY_BYTES).is_err());
        }
        let dup=String::from_utf8(GOLD.to_vec()).unwrap().replacen("\"schemaVersion\": 1","\"schemaVersion\": 1, \"schemaVersion\": 1",1);
        let(out,_)=run(responses(dup.into_bytes()));code(&out,"invalidMetadata",1);
        let mut rs=responses(GOLD.to_vec());rs[1].body_complete=false;let(out,_)=run(rs);code(&out,"invalidMetadata",1);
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
            (0,"state",json!("new")),(0,"size",json!(INVENTORY_BYTES+1)),(3,"size",json!(1)),(3,"digest",json!("sha256:invalid")),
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
    fn stable_build_metadata_and_reordered_records_remain_valid() {
        let mut v=golden();v["declaredVersion"]=json!("1.2.3+build");v["packageVersion"]=json!("1.2.3+build");v["tag"]=json!("v1.2.3+build");
        for a in v["artifacts"].as_array_mut().unwrap(){a["filename"]=json!(a["filename"].as_str().unwrap().replace("1.2.3","1.2.3+build"));}
        v["artifacts"].as_array_mut().unwrap().reverse();let bytes=serde_json::to_vec(&v).unwrap();let mut d=published(&bytes);
        let mut t=target();t.tag="v1.2.3+build".into();t.version="1.2.3+build".into();t.url.push_str("+build");d["tag_name"]=json!(t.tag);d["html_url"]=json!(t.url);
        for a in d["assets"].as_array_mut().unwrap(){a["name"]=json!(a["name"].as_str().unwrap().replace("1.2.3","1.2.3+build"));a["browser_download_url"]=json!(a["browser_download_url"].as_str().unwrap().replace("1.2.3","1.2.3+build"));}
        assert!(inventory(&bytes,&t,&serde_json::from_value(d).unwrap()).is_ok());
    }
}
