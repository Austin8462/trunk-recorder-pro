//! Read-only application release discovery, shared by the CLI and dashboard.
//! Add-on registries keep their own selection and installation policy in store.rs.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use semver::Version;
use serde::{Deserialize, Serialize};

use crate::store::{self, HttpResponse};

const API: &str = "https://api.github.com/repos/TrunkRecorder/trunk-recorder-pro/releases?per_page=100";
const DAY: Duration = Duration::from_secs(24 * 3600);
pub(crate) const MIN_RETRY: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StableRelease {
    pub id: u64,
    pub tag: String,
    pub version: String,
    pub url: String,
    pub published_at: f64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Failure {
    pub kind: &'static str,
    pub message: &'static str,
    #[serde(skip)]
    wait: Duration,
}

fn failure(kind: &'static str, message: &'static str) -> Failure {
    Failure { kind, message, wait: Duration::ZERO }
}

const NOTES_BYTES: usize = 64 << 10;
const HISTORY_BYTES: usize = 128 << 10;
const NOTES_RESPONSE_BYTES: usize = 512 << 10;
const PAGE_ENTRIES: usize = 20;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReleaseEntry {
    #[serde(flatten)]
    release: StableRelease,
    title: String,
    title_truncated: bool,
    notes_truncated: bool,
}

#[derive(Clone)]
struct Record { entry: ReleaseEntry, version: Version, notes: String }
struct Catalog { id: String, records: Vec<Record>, latest: Option<StableRelease>, versions: usize }

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryStatus {
    pub(crate) snapshot_id: Option<String>,
    pub(crate) release_count: Option<usize>,
    pub(crate) stable_version_count: Option<usize>,
}

/// One immutable cache observation for platform-side read-only consumers.
pub(crate) struct ReleaseObservation {
    pub status: Status,
    pub snapshot_id: Option<String>,
    pub releases: Vec<StableRelease>,
}

struct Discovery {
    latest: Option<StableRelease>,
    records: Vec<Record>,
    wait: Duration,
}

#[derive(Clone, Copy)]
struct Limits { pages: usize, page_bytes: u64, total_bytes: usize, deadline: Duration }
const LIMITS: Limits = Limits { pages: 10, page_bytes: 4 << 20, total_bytes: 16 << 20, deadline: Duration::from_secs(60) };

type Fetch = dyn Fn() -> Result<Discovery, Failure> + Send + Sync;
type Clock = dyn Fn() -> Moment + Send + Sync;

#[derive(Clone, Copy)]
struct Moment { mono: Instant, unix: f64 }
fn now() -> Moment { Moment { mono: Instant::now(), unix: crate::clock::unix_s() } }

/// API timestamps identify what was checked, not what artifact is installed.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub running_version: String,
    pub running_prerelease: Option<bool>,
    pub checking: bool,
    pub last_attempt_at: Option<f64>,
    pub last_success_at: Option<f64>,
    pub freshness: &'static str,
    pub latest_stable: Option<StableRelease>,
    pub comparison: &'static str,
    pub error: Option<Failure>,
    pub retry_after: Option<f64>,
    pub history: HistoryStatus,
}

#[derive(Default)]
struct State {
    automatic: bool,
    due: Option<Instant>,
    checking: bool,
    attempt: Option<Moment>,
    success: Option<Moment>,
    catalog: Option<Arc<Catalog>>,
    generation: u64,
    error: Option<Failure>,
    not_before: Option<Instant>,
    rate_failures: u32,
}

pub struct Checker {
    running: String,
    instance: String,
    state: Mutex<State>,
    clock: Arc<Clock>,
    fetch: Arc<Fetch>,
}

#[derive(Debug, PartialEq)]
pub enum Request { Started, Checking, Cooldown }
impl Request {
    pub fn message(&self) -> &'static str {
        match self {
            Self::Started => "Checking for a stable application release…",
            Self::Checking => "An application release check is already running.",
            Self::Cooldown => "Application release checks are paused; see Platform for the retry time.",
        }
    }
}

impl Default for Checker {
    fn default() -> Self { Self::new(env!("CARGO_PKG_VERSION"), Arc::new(now), Arc::new(discover)) }
}

impl Checker {
    fn new(running: &str, clock: Arc<Clock>, fetch: Arc<Fetch>) -> Self {
        static INSTANCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = INSTANCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // Identity only, never an authorization token. Distinct across checkers/restarts.
        let epoch = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        let instance = format!("{epoch:x}-{}-{n}", std::process::id());
        Self { running: running.into(), instance, state: Mutex::new(State::default()), clock, fetch }
    }

    /// The monitor schedules, but never performs network I/O on its tick.
    pub fn tick(self: &Arc<Self>, automatic: bool) {
        let at = (self.clock)();
        let mut s = self.state.lock().unwrap();
        if automatic && !s.automatic && !s.checking { s.due = Some(at.mono); }
        s.automatic = automatic;
        if automatic && s.due.is_some_and(|due| at.mono >= due) {
            drop(s);
            self.request();
        }
    }

    fn begin(&self, s: &mut State, at: Moment) -> Request {
        if s.checking { return Request::Checking; }
        if s.not_before.is_some_and(|t| at.mono < t) { return Request::Cooldown; }
        s.checking = true;
        s.attempt = Some(at);
        s.not_before = Some(at.mono + MIN_RETRY);
        s.due = Some(at.mono + DAY);
        Request::Started
    }

    /// All callers join the same operation. No lock is held across the fetch.
    pub fn request(self: &Arc<Self>) -> Request {
        let at = (self.clock)();
        let result = self.begin(&mut self.state.lock().unwrap(), at);
        if result != Request::Started { return result; }
        let checker = self.clone();
        if std::thread::Builder::new().name("update-check".into()).spawn(move || checker.perform()).is_err() {
            self.finish(Err(failure("unavailable", "Could not start the release check.")));
        }
        result
    }

    fn perform(&self) {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.fetch)()))
            .unwrap_or_else(|_| Err(failure("unavailable", "The release check did not finish.")));
        self.finish(result);
    }

    fn finish(&self, result: Result<Discovery, Failure>) {
        let at = (self.clock)();
        let mut s = self.state.lock().unwrap();
        s.checking = false;
        let wait = match result {
            Ok(found) => {
                s.success = Some(at);
                s.generation += 1;
                s.catalog = Some(Arc::new(Catalog { id: format!("{}-{}", self.instance, s.generation),
                    versions: version_count(found.records.iter()), records: found.records, latest: found.latest }));
                s.error = None;
                s.rate_failures = 0;
                found.wait
            }
            Err(mut e) => {
                if e.kind == "rateLimited" {
                    let fallback = MIN_RETRY * (1u32 << s.rate_failures.min(6));
                    s.rate_failures = s.rate_failures.saturating_add(1);
                    e.wait = e.wait.max(fallback.min(Duration::from_secs(3600)));
                }
                let wait = e.wait;
                s.error = Some(e);
                wait
            }
        };
        // A slow attempt still gets a full cooldown after it finishes. Server
        // instructions are lower bounds, including exhausted quota on a 200.
        s.not_before = Some(s.not_before.unwrap_or(at.mono).max(at.mono + MIN_RETRY.max(wait)));
    }

    pub fn status(&self) -> Status {
        let at = (self.clock)();
        let s = self.state.lock().unwrap();
        self.status_at(&s, at)
    }

    fn status_at(&self, s: &State, at: Moment) -> Status {
        let latest = s.catalog.as_ref().and_then(|c| c.latest.clone());
        let freshness = match s.success {
            None => "never",
            Some(t) if s.error.is_some() || at.mono.saturating_duration_since(t.mono) >= DAY => "stale",
            Some(_) => "fresh",
        };
        Status {
            running_version: self.running.clone(), running_prerelease: version(&self.running).map(|v| !v.pre.is_empty()), checking: s.checking,
            last_attempt_at: s.attempt.map(|t| t.unix), last_success_at: s.success.map(|t| t.unix),
            freshness, comparison: comparison(&self.running, latest.as_ref(), s.success.is_some()), latest_stable: latest, error: s.error.clone(),
            retry_after: s.not_before.filter(|t| *t > at.mono).map(|t| at.unix + t.duration_since(at.mono).as_secs_f64()),
            history: HistoryStatus { snapshot_id: s.catalog.as_ref().map(|c| c.id.clone()),
                release_count: s.catalog.as_ref().map(|c| c.records.len()), stable_version_count: s.catalog.as_ref().map(|c| c.versions) },
        }
    }

    /// Cached public data only: neither read starts a worker or changes check times.
    pub fn history(&self, id: u64, snapshot: Option<&str>, cursor: Option<&str>) -> trunk_app::protocol::ToClient {
        use serde_json::json;
        use trunk_app::protocol::{body, ToClient};
        let s = self.state.lock().unwrap();
        let error = |reason| ToClient::ReleaseHistoryResult(body(json!({ "id": id, "page": null, "error": reason })));
        let Some(c) = &s.catalog else { return error("unavailable"); };
        if snapshot.is_some_and(|v| v != c.id) { return error("snapshotChanged"); }
        let check = self.status_at(&s, (self.clock)());
        let have = version(&self.running);
        let scope = match check.comparison { "newer" => "intervening", "matching" => "matching", _ => "catalogue" };
        let rows: Vec<_> = c.records.iter().filter(|r| match (scope, &have) {
            ("intervening", Some(v)) => r.version.cmp_precedence(v).is_gt(),
            ("matching", Some(v)) => r.version.cmp_precedence(v).is_eq(),
            _ => true,
        }).collect();
        let start = match cursor {
            None => 0,
            Some(v) => {
                let offset = v.strip_prefix(&format!("{}.", c.id)).and_then(|v| v.parse::<usize>().ok());
                let Some(n) = offset.filter(|n| *n > 0 && *n < rows.len() && v == format!("{}.{n}", c.id) && snapshot.is_some()) else { return error("invalidRequest"); };
                n
            }
        };
        let mut end = (start + PAGE_ENTRIES).min(rows.len());
        loop {
            let next = (end < rows.len()).then(|| format!("{}.{end}", c.id));
            let entries: Vec<_> = rows[start..end].iter().map(|r| &r.entry).collect();
            let result = ToClient::ReleaseHistoryResult(body(json!({ "id": id, "error": null, "page": {
                "check": check, "snapshotId": c.id, "scope": scope, "releaseCount": rows.len(),
                "stableVersionCount": version_count(rows.iter().copied()), "entries": entries, "nextCursor": next,
            } })));
            if result.to_json().len() <= HISTORY_BYTES { return result; }
            if end <= start + 1 { return error("invalidRequest"); }
            end -= 1;
        }
    }

    pub fn notes(&self, id: u64, snapshot: &str, release: u64) -> trunk_app::protocol::ToClient {
        use serde_json::json;
        use trunk_app::protocol::{body, ToClient};
        let s = self.state.lock().unwrap();
        let error = |reason| ToClient::ReleaseNotesResult(body(json!({ "id": id, "note": null, "error": reason })));
        let Some(c) = &s.catalog else { return error("unavailable"); };
        if snapshot != c.id { return error("snapshotChanged"); }
        let Some(r) = c.records.iter().find(|r| r.entry.release.id == release) else { return error("invalidRequest"); };
        let result = ToClient::ReleaseNotesResult(body(json!({ "id": id, "error": null, "note": {
            "snapshotId": c.id, "releaseId": release, "body": r.notes, "notesTruncated": r.entry.notes_truncated, "url": r.entry.release.url,
        } })));
        if result.to_json().len() > NOTES_RESPONSE_BYTES { return error("invalidRequest"); }
        result
    }

    pub(crate) fn observation(&self) -> ReleaseObservation {
        let s = self.state.lock().unwrap();
        ReleaseObservation { status: self.status_at(&s, (self.clock)()), snapshot_id: s.catalog.as_ref().map(|c| c.id.clone()),
            releases: s.catalog.as_ref().map(|c| c.records.iter().map(|r| r.entry.release.clone()).collect()).unwrap_or_default() }
    }

    /// Standalone CLI: no recorder, config files, sockets or persistent cache.
    fn once(&self) -> Status {
        self.begin(&mut self.state.lock().unwrap(), (self.clock)());
        self.perform();
        self.status()
    }
}

fn version(tag: &str) -> Option<Version> { Version::parse(tag.strip_prefix('v').unwrap_or(tag)).ok() }
fn comparison(running: &str, latest: Option<&StableRelease>, checked: bool) -> &'static str {
    let Some(have) = version(running) else { return "unknown"; };
    let Some(latest) = latest else { return if checked { "noStable" } else { "unknown" }; };
    let Some(want) = version(&latest.version) else { return "unknown"; };
    match want.cmp_precedence(&have) {
        std::cmp::Ordering::Greater => "newer",
        std::cmp::Ordering::Equal => "matching",
        std::cmp::Ordering::Less => "ahead",
    }
}

#[derive(Deserialize)]
struct Release {
    id: u64, tag_name: String, html_url: String, draft: bool, prerelease: bool, published_at: Option<String>,
    name: Option<String>, body: Option<String>,
}

fn discover() -> Result<Discovery, Failure> { discover_using(&store::get_response) }

fn discover_using(get: &dyn Fn(&str, u64, Duration) -> Result<HttpResponse, String>) -> Result<Discovery, Failure> {
    let began = Instant::now();
    discover_with(get, &|| began.elapsed(), &|| crate::clock::unix_s(), LIMITS)
}

/// The planner uses the same complete discovery with redirects disabled. It has
/// independent CLI state, and never replaces a running recorder's successful cache.
pub(crate) fn observe_for_plan() -> ReleaseObservation { observe_for_plan_using(store::get_metadata_response) }

/// Acquisition can stop between requests without changing the recorder's checker.
pub(crate) fn observe_for_plan_using(get: impl Fn(&str, u64, Duration) -> Result<HttpResponse, String> + Send + Sync + 'static) -> ReleaseObservation {
    let checker = Checker::new(env!("CARGO_PKG_VERSION"), Arc::new(now), Arc::new(move || discover_using(&get)));
    checker.once(); checker.observation()
}

fn discover_with(get: &dyn Fn(&str, u64, Duration) -> Result<HttpResponse, String>, elapsed: &dyn Fn() -> Duration, unix: &dyn Fn() -> f64, limits: Limits) -> Result<Discovery, Failure> {
    let mut url = API.to_string();
    let mut seen = BTreeSet::new();
    let mut bytes = 0usize;
    let mut records: Vec<Record> = Vec::new();
    let mut ids = BTreeSet::new();
    let mut wait = Duration::ZERO;
    let result = (|| {
        for _ in 0..limits.pages {
            if !seen.insert(url.clone()) { return Err(failure("incomplete", "Release pagination repeated a page; the check is incomplete.")); }
            let remaining = limits.deadline.saturating_sub(elapsed());
            if remaining.is_zero() { return Err(failure("incomplete", "The release check exceeded its time limit.")); }
            let r = get(&url, limits.page_bytes, remaining.min(Duration::from_secs(20)))
                .map_err(|_| failure("network", "Could not read GitHub's release response; check connectivity and try again."))?;
            wait = wait.max(server_wait(&r, unix()));
            if let Some(e) = response_failure_with_wait(&r, wait) { return Err(e); }
            if !r.body_complete { return Err(failure("incomplete", "GitHub's release response was not read completely.")); }
            bytes = bytes.saturating_add(r.body.len());
            if bytes > limits.total_bytes || r.body.len() as u64 > limits.page_bytes || elapsed() >= limits.deadline {
                return Err(failure("incomplete", "The release check exceeded its response or time limit."));
            }
            let releases: Vec<Release> = serde_json::from_slice(&r.body).map_err(|_| failure("invalidResponse", "GitHub's release list is not readable."))?;
            for r in releases {
                if r.draft || r.prerelease { continue; }
                let Some(v) = version(&r.tag_name).filter(|v| v.pre.is_empty()) else { continue; };
                let published = r.published_at.as_deref().and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
                    .ok_or_else(|| failure("invalidResponse", "A published release has no valid publication time."))?;
                let page = r.html_url.parse::<ureq::http::Uri>().ok();
                if r.id > 9_007_199_254_740_991 || r.tag_name.len() > 512 || r.html_url.len() > 2048 || !r.html_url.starts_with("https://github.com/TrunkRecorder/trunk-recorder-pro/releases/tag/") ||
                    !page.is_some_and(|p| p.authority().is_some_and(|a| a.as_str() == "github.com") && p.path().len() > "/TrunkRecorder/trunk-recorder-pro/releases/tag/".len()) {
                    return Err(failure("invalidResponse", "A release has invalid identity or page metadata."));
                }
                if !ids.insert(r.id) { continue; }
                if records.len() == 1000 { return Err(failure("incomplete", "The release catalogue exceeded its entry limit.")); }
                let (title, title_truncated) = bounded_text(r.name.unwrap_or_default(), 1024);
                let (notes, notes_truncated) = bounded_text(r.body.unwrap_or_default(), NOTES_BYTES);
                records.push(Record { entry: ReleaseEntry { release: StableRelease { id: r.id, tag: r.tag_name, version: v.to_string(), url: r.html_url, published_at: published.timestamp() as f64 },
                    title, title_truncated, notes_truncated }, version: v, notes });
            }
            match next_page(r.headers.get("link").map(String::as_str))? {
                None => {
                    if elapsed() >= limits.deadline { return Err(failure("incomplete", "The release check exceeded its time limit.")); }
                    records.sort_by(|a, b| a.version.cmp_precedence(&b.version).then(a.entry.release.id.cmp(&b.entry.release.id)));
                    return Ok(Discovery { latest: records.last().map(|r| r.entry.release.clone()), records, wait });
                }
                Some(next) => url = next,
            }
        }
        Err(failure("incomplete", "The release list has more pages than this check allows; the result is incomplete."))
    })();
    result.map_err(|mut e: Failure| { e.wait = e.wait.max(wait); e })
}

fn bounded_text(mut text: String, limit: usize) -> (String, bool) {
    let shortened = text.len() > limit;
    if shortened {
        let mut end = limit;
        while !text.is_char_boundary(end) { end -= 1; }
        text.truncate(end);
    }
    (text, shortened)
}

fn version_count<'a>(rows: impl Iterator<Item = &'a Record>) -> usize {
    let mut versions = BTreeSet::new();
    for r in rows { versions.insert((r.version.major, r.version.minor, r.version.patch)); }
    versions.len()
}

fn next_page(link: Option<&str>) -> Result<Option<String>, Failure> {
    let mut next = None;
    for part in link.unwrap_or("").split(',').filter(|s| !s.trim().is_empty()) {
        let mut fields = part.trim().split(';');
        let url = fields.next().unwrap_or("").trim();
        let rels: Vec<_> = fields.filter_map(|p| p.trim().split_once('=').filter(|(k, _)| k.trim() == "rel").map(|(_, v)| v.trim().trim_matches('"'))).collect();
        if rels.is_empty() || !url.starts_with('<') || !url.ends_with('>') {
            return Err(failure("incomplete", "GitHub returned an unreadable release pagination link."));
        }
        if !rels.iter().any(|v| v.split_whitespace().any(|r| r == "next")) { continue; }
        let valid = url.strip_prefix('<').and_then(|s| s.strip_suffix('>')).and_then(|u| u.parse::<ureq::http::Uri>().ok());
        let Some(uri) = valid.filter(|u| u.scheme_str() == Some("https") && u.authority().is_some_and(|a| a.as_str() == "api.github.com") && u.path().ends_with("/releases")) else {
            return Err(failure("incomplete", "GitHub returned an invalid release pagination link."));
        };
        if next.replace(uri.to_string()).is_some() { return Err(failure("incomplete", "GitHub returned conflicting release pagination links.")); }
    }
    Ok(next)
}

/// Shared GitHub error classification; bodies are inspected but never reported.
pub(crate) fn response_failure(r: &HttpResponse, unix: f64) -> Option<Failure> { response_failure_with_wait(r, server_wait(r, unix)) }

fn response_failure_with_wait(r: &HttpResponse, wait: Duration) -> Option<Failure> {
    if r.status == 200 { return None; }
    let secondary = r.status == 403 && serde_json::from_slice::<serde_json::Value>(&r.body).ok()
        .and_then(|v| v["message"].as_str().map(str::to_ascii_lowercase)).is_some_and(|m| m.contains("rate limit"));
    let limited = r.status == 429 || r.status == 403 && (secondary || wait > Duration::ZERO || r.headers.get("x-ratelimit-remaining").is_some_and(|v| v == "0"));
    let mut e = if limited { failure("rateLimited", "GitHub rate-limited the release check. Wait until the retry time.") }
        else { failure("http", "GitHub did not return a release list; the check failed.") };
    e.wait = wait; Some(e)
}

pub(crate) fn server_wait(r: &HttpResponse, unix: f64) -> Duration {
    let until = |t: f64| Duration::from_secs_f64((t - unix).max(0.0).min(365.0 * 86400.0));
    let retry = r.headers.get("retry-after").map(|s| {
        s.parse::<u64>().ok().map(|n| Duration::from_secs(n.min(365 * 86400)))
            .or_else(|| chrono::DateTime::parse_from_rfc2822(s).ok().map(|t| until(t.timestamp() as f64))).unwrap_or_default()
    }).unwrap_or_default();
    let reset = if r.headers.get("x-ratelimit-remaining").is_some_and(|v| v == "0") {
        r.headers.get("x-ratelimit-reset").and_then(|v| v.parse::<u64>().ok()).map(|n| until(n as f64)).unwrap_or_default()
    } else { Duration::ZERO };
    retry.max(reset)
}

pub fn cli(a: &crate::Args) {
    if a.positional.iter().map(String::as_str).collect::<Vec<_>>() != ["check"] || a.opts.keys().any(|k| k != "json") {
        crate::die("trunk-pro update check [--json] — check the invoked binary's declared version; no installation");
    }
    let status = Checker::default().once();
    println!("{}", cli_output(&status, a.flag("json")));
    if status.error.is_some() { std::process::exit(1); }
}

fn cli_output(s: &Status, json: bool) -> String {
    if json { return serde_json::to_string_pretty(s).unwrap(); }
    let result = match s.comparison {
        "newer" => "A newer stable release is available.",
        "matching" => "The declared version matches the latest stable release.",
        "ahead" => "The declared version is ahead of the latest stable release.",
        "noStable" => "No eligible stable release was found.",
        _ => "The version comparison is unknown.",
    };
    let latest = s.latest_stable.as_ref().map(|r| format!("\nLatest stable: {} · {}", r.version, r.url)).unwrap_or_default();
    let error = s.error.as_ref().map(|e| format!("\nCheck failed: {}", e.message)).unwrap_or_default();
    let retry = s.retry_after.filter(|_| s.error.is_some()).map(|t| format!("\nRetry no earlier than Unix time {t:.0}.")).unwrap_or_default();
    let kind = if s.running_prerelease == Some(true) { " (prerelease)" } else { "" };
    let at = |t: Option<f64>| t.map(|t| format!("{t:.0}")).unwrap_or_else(|| "never".into());
    format!("Declared version: {}{}{}\n{}{}{}\nLast attempted check: {} · last successful check: {} (Unix seconds).\nVersion comparison does not establish official package provenance.", s.running_version, kind, latest, result, error, retry, at(s.last_attempt_at), at(s.last_success_at))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::{BTreeMap, VecDeque};
    use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
    use serde_json::{json, Value};

    fn release(tag: &str, id: u64) -> Value {
        json!({ "id": id, "tag_name": tag, "html_url": format!("https://github.com/TrunkRecorder/trunk-recorder-pro/releases/tag/{tag}"),
            "draft": false, "prerelease": false, "published_at": "2026-11-01T00:00:00Z" })
    }
    fn response(items: Vec<Value>, next: Option<&str>) -> HttpResponse {
        let mut headers = BTreeMap::new();
        if let Some(next) = next { headers.insert("link".into(), format!("<{next}>; rel=\"next\"")); }
        HttpResponse { status: 200, headers, body: serde_json::to_vec(&items).unwrap(), body_complete: true }
    }
    fn scan(pages: Vec<HttpResponse>) -> Result<Discovery, Failure> {
        let pages = RefCell::new(VecDeque::from(pages));
        discover_with(&|_, _, _| Ok(pages.borrow_mut().pop_front().expect("unexpected HTTP request")), &|| Duration::ZERO, &|| 1000.0, LIMITS)
    }
    fn stable(tag: &str) -> StableRelease {
        scan(vec![response(vec![release(tag, 1)], None)]).unwrap().latest.unwrap()
    }

    #[test]
    fn strict_stable_tags_and_semver_precedence() {
        let invalid = ["nightly", "vv1.2.3", "V1.2.3", "1.2", "1.2.3.4", "01.2.3", "1.02.3", "1.2.03", "1.2.3-", "1.2.3+", " 1.2.3", "1.2.3 ", "1.2.3-01", "1.2.3-a_b"];
        for tag in invalid { assert!(version(tag).is_none(), "{tag}"); }
        let mut flagged = release("9.0.0", 100); flagged["prerelease"] = json!(true);
        let mut draft = release("8.0.0", 101); draft["draft"] = json!(true);
        let mut items: Vec<_> = invalid.iter().enumerate().map(|(i, t)| release(t, i as u64)).collect();
        items.extend([release("v1.9.0", 20), release("1.10.0", 21), release("2.0.0-rc.1", 22), flagged, draft]);
        assert_eq!(scan(vec![response(items, None)]).unwrap().latest.unwrap().version, "1.10.0");
        let r = stable("1.0.0+release");
        assert_eq!(comparison("1.0.0+source", Some(&r), true), "matching");
        assert_eq!(comparison("1.0.0-rc.10", Some(&r), true), "newer");
        assert_eq!(comparison("2.0.0-dev.1", Some(&r), true), "ahead");
        assert_eq!(comparison("unknown", Some(&r), true), "unknown");
        assert!(version("1.0.0-rc.10").unwrap().cmp_precedence(&version("1.0.0-rc.2").unwrap()).is_gt());
        assert_eq!(comparison("1.0.0", None, false), "unknown");
        assert_eq!(comparison("1.0.0", None, true), "noStable");
    }

    #[test]
    fn selection_visits_every_page_and_breaks_equal_precedence_ties_by_id() {
        let next = "https://api.github.com/repos/TrunkRecorder/trunk-recorder-pro/releases?per_page=100&page=2";
        let pages = RefCell::new(VecDeque::from([
            response(vec![release("1.0.0", 1), release("0.1.0", 2)], Some(next)),
            response(vec![release("3.0.0+one", 30), release("v3.0.0+two", 31)], None),
        ]));
        let urls = RefCell::new(Vec::new());
        let found = discover_with(&|u, limit, timeout| {
            assert_eq!(limit, 4 << 20); assert!(timeout <= Duration::from_secs(20));
            urls.borrow_mut().push(u.to_string()); Ok(pages.borrow_mut().pop_front().unwrap())
        }, &|| Duration::ZERO, &|| 1000.0, LIMITS).unwrap();
        assert_eq!(urls.into_inner(), vec![API, next]);
        assert_eq!(found.latest.unwrap().id, 31);
    }

    #[test]
    fn incomplete_or_unreadable_scans_never_return_a_candidate() {
        let next = "https://api.github.com/repos/TrunkRecorder/trunk-recorder-pro/releases?page=2";
        let mut bad = response(vec![], None); bad.body = b"not JSON".to_vec();
        assert_eq!(scan(vec![response(vec![release("5.0.0", 1)], Some(next)), bad]).err().unwrap().kind, "invalidResponse");
        assert_eq!(scan(vec![response(vec![], Some(API))]).err().unwrap().kind, "incomplete");
        assert!(next_page(Some("<http://api.github.com/releases>; rel=\"next\"")).is_err());
        assert!(next_page(Some("<https://evil.example/releases>; rel=next")).is_err());
        assert!(next_page(Some("<https://api.github.com@evil.example/releases>; rel=next")).is_err());
        assert!(next_page(Some("not-a-link; rel=next")).is_err());
        let get = |_: &str, _: u64, _: Duration| Ok(response(vec![], Some(next)));
        assert_eq!(discover_with(&get, &|| Duration::ZERO, &|| 0.0, Limits { pages: 1, ..LIMITS }).err().unwrap().kind, "incomplete");
        assert!(discover_with(&get, &|| Duration::from_secs(60), &|| 0.0, LIMITS).is_err());
        let get = |_: &str, _: u64, _: Duration| Ok(response(vec![release("1.0.0", 1)], None));
        assert!(discover_with(&get, &|| Duration::ZERO, &|| 0.0, Limits { total_bytes: 1, ..LIMITS }).is_err());
        assert!(discover_with(&get, &|| Duration::ZERO, &|| 0.0, Limits { page_bytes: 1, ..LIMITS }).is_err());
        let elapsed = Cell::new(Duration::ZERO);
        let slow = |_: &str, _: u64, _: Duration| { elapsed.set(Duration::from_secs(61)); Ok(response(vec![], None)) };
        assert_eq!(discover_with(&slow, &|| elapsed.get(), &|| 0.0, LIMITS).err().unwrap().kind, "incomplete");
        let mut missing = release("1.0.0", 1); missing.as_object_mut().unwrap().remove("draft");
        assert_eq!(scan(vec![response(vec![missing], None)]).err().unwrap().kind, "invalidResponse");
        let mut untrusted = release("1.0.0", 1); untrusted["html_url"] = json!("javascript:alert(1)");
        assert!(scan(vec![response(vec![untrusted], None)]).is_err());
        assert!(scan(vec![response(vec![], None)]).unwrap().latest.is_none());
        assert!(next_page(Some("broken header")).is_err());
        let mut truncated = response(vec![], None); truncated.body_complete = false;
        truncated.headers.insert("retry-after".into(), "600".into());
        let e = scan(vec![truncated]).err().unwrap(); assert_eq!(e.kind, "incomplete"); assert_eq!(e.wait.as_secs(), 600);
        let mut malformed = response(vec![], None); malformed.body = b"bad JSON".to_vec();
        malformed.headers.insert("retry-after".into(), "500".into());
        assert_eq!(scan(vec![malformed]).err().unwrap().wait.as_secs(), 500, "failed scans retain server cooldowns");
    }

    #[test]
    fn rate_limit_headers_and_error_statuses_are_preserved_without_exposing_body_text() {
        let mut r = response(vec![], None);
        r.status = 429; r.headers.insert("retry-after".into(), "120".into());
        r.headers.insert("x-ratelimit-remaining".into(), "0".into()); r.headers.insert("x-ratelimit-reset".into(), "1300".into());
        let e = scan(vec![r]).err().unwrap(); assert_eq!(e.kind, "rateLimited"); assert_eq!(e.wait.as_secs(), 300);
        let mut r = response(vec![], None); r.status = 403; r.body = br#"{"message":"API rate limit exceeded: private debug text"}"#.to_vec();
        let e = scan(vec![r]).err().unwrap(); assert_eq!(e.kind, "rateLimited"); assert!(!e.message.contains("private debug"));
        for status in [304, 403, 404, 500] {
            let mut r = response(vec![], None); r.status = status;
            assert_eq!(scan(vec![r]).err().unwrap().kind, "http");
        }
        let mut r = response(vec![], None); r.headers.insert("retry-after".into(), "Thu, 01 Jan 1970 00:20:00 GMT".into());
        assert_eq!(server_wait(&r, 1000.0).as_secs(), 200);
        r.headers.insert("retry-after".into(), "bad date".into()); assert_eq!(server_wait(&r, 1000.0), Duration::ZERO);
        r.headers.insert("x-ratelimit-remaining".into(), "0".into()); r.headers.insert("x-ratelimit-reset".into(), "2000".into());
        assert_eq!(scan(vec![r]).unwrap().wait.as_secs(), 1000, "quota can be exhausted by a successful response");
    }

    fn checker(fetch: Arc<Fetch>) -> (Arc<Checker>, Arc<AtomicU64>, Arc<AtomicI64>) {
        let elapsed = Arc::new(AtomicU64::new(0)); let wall = Arc::new(AtomicI64::new(1000));
        let (e, w, base) = (elapsed.clone(), wall.clone(), Instant::now());
        let clock = Arc::new(move || Moment { mono: base + Duration::from_secs(e.load(Ordering::SeqCst)), unix: w.load(Ordering::SeqCst) as f64 });
        (Arc::new(Checker::new("0.5.3", clock, fetch)), elapsed, wall)
    }
    fn start(c: &Checker) -> Request { c.begin(&mut c.state.lock().unwrap(), (c.clock)()) }
    fn found(tag: &str) -> Result<Discovery, Failure> { scan(vec![response(vec![release(tag, 1)], None)]) }
    fn settled(c: &Checker) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while c.status().checking { assert!(Instant::now() < deadline, "worker did not finish"); std::thread::yield_now(); }
    }

    #[test]
    fn last_success_survives_failure_ages_monotonically_and_is_replaced_on_recovery() {
        let (c, elapsed, wall) = checker(Arc::new(|| found("0.6.2")));
        assert_eq!(c.status().freshness, "never");
        start(&c); c.finish(Err(failure("network", "Offline")));
        assert_eq!(c.status().last_success_at, None); assert_eq!(c.status().comparison, "unknown");
        elapsed.store(60, Ordering::SeqCst); wall.store(1060, Ordering::SeqCst);
        start(&c); c.finish(found("0.6.2"));
        assert_eq!(c.status().freshness, "fresh"); assert_eq!(c.status().last_success_at, Some(1060.0));
        elapsed.store(120, Ordering::SeqCst); wall.store(1120, Ordering::SeqCst);
        start(&c); c.finish(Err(failure("incomplete", "Second page failed")));
        let s = c.status(); assert_eq!(s.last_attempt_at, Some(1120.0)); assert_eq!(s.last_success_at, Some(1060.0));
        assert_eq!(s.latest_stable.unwrap().version, "0.6.2"); assert_eq!(s.freshness, "stale");
        elapsed.store(180, Ordering::SeqCst); start(&c); c.finish(found("0.5.3"));
        assert_eq!(c.status().comparison, "matching"); assert_eq!(c.status().freshness, "fresh"); assert!(c.status().error.is_none());
        wall.store(999999999, Ordering::SeqCst); assert_eq!(c.status().freshness, "fresh", "wall jumps do not age results");
        elapsed.store(180 + DAY.as_secs(), Ordering::SeqCst); wall.store(1, Ordering::SeqCst);
        assert_eq!(c.status().freshness, "stale", "a backwards clock cannot keep a result fresh");
        start(&c); c.finish(Ok(Discovery { latest: None, records: vec![], wait: Duration::ZERO }));
        assert!(c.status().latest_stable.is_none()); assert_eq!(c.status().comparison, "noStable");
    }

    #[test]
    fn simultaneous_requests_coalesce_and_manual_checks_work_with_automatic_off() {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel(); let release_rx = Mutex::new(release_rx);
        let calls = Arc::new(AtomicUsize::new(0)); let count = calls.clone();
        let (c, elapsed, _) = checker(Arc::new(move || {
            count.fetch_add(1, Ordering::SeqCst); entered_tx.send(()).unwrap();
            release_rx.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap(); found("0.6.2")
        }));
        c.tick(false); assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(c.request(), Request::Started); entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        std::thread::scope(|scope| { for _ in 0..8 { let c = c.clone(); scope.spawn(move || assert_eq!(c.request(), Request::Checking)); } });
        c.tick(true); c.tick(false);
        assert_eq!(calls.load(Ordering::SeqCst), 1); release_tx.send(()).unwrap(); settled(&c);
        assert!(c.state.lock().unwrap().due.unwrap() > (c.clock)().mono, "enabling during a check must not schedule a duplicate");
        let at = c.status().last_attempt_at; assert_eq!(c.request(), Request::Cooldown); assert_eq!(c.status().last_attempt_at, at);
        elapsed.store(59, Ordering::SeqCst); assert_eq!(c.request(), Request::Cooldown);
        // Do not leave another worker blocked: switch to direct begin/finish for boundary checks.
        elapsed.store(60, Ordering::SeqCst); assert_eq!(start(&c), Request::Started); c.finish(found("0.6.2"));
    }

    #[test]
    fn daily_schedule_and_rate_cooldown_cannot_be_bypassed() {
        let calls = Arc::new(AtomicUsize::new(0)); let n = calls.clone();
        let (c, elapsed, wall) = checker(Arc::new(move || { n.fetch_add(1, Ordering::SeqCst); found("0.6.2") }));
        c.tick(true); settled(&c); assert_eq!(calls.load(Ordering::SeqCst), 1);
        elapsed.store(100, Ordering::SeqCst); c.tick(true); assert_eq!(calls.load(Ordering::SeqCst), 1);
        elapsed.store(DAY.as_secs(), Ordering::SeqCst); c.tick(true); settled(&c); assert_eq!(calls.load(Ordering::SeqCst), 2);
        elapsed.store(DAY.as_secs() + 60, Ordering::SeqCst); start(&c);
        let mut e = failure("rateLimited", "Limited"); e.wait = Duration::from_secs(300); c.finish(Err(e));
        elapsed.store(DAY.as_secs() + 120, Ordering::SeqCst); wall.store(10, Ordering::SeqCst);
        assert_eq!(c.request(), Request::Cooldown); assert_eq!(c.status().retry_after, Some(250.0));
        elapsed.store(DAY.as_secs() + 360, Ordering::SeqCst); assert_eq!(start(&c), Request::Started);
        c.finish(Err(failure("rateLimited", "Limited")));
        elapsed.store(DAY.as_secs() + 420, Ordering::SeqCst); assert_eq!(c.request(), Request::Cooldown, "repeated limits increase the fallback");
    }

    #[test]
    fn cli_json_and_human_output_are_read_only_and_do_not_claim_official_provenance() {
        let (c, _, _) = checker(Arc::new(|| found("0.6.2")));
        let s = c.once(); let json: Value = serde_json::from_str(&cli_output(&s, true)).unwrap();
        assert_eq!(json["runningVersion"], "0.5.3"); assert_eq!(json["comparison"], "newer"); assert_eq!(json["freshness"], "fresh");
        let text = cli_output(&s, false); assert!(text.contains("newer stable")); assert!(text.contains("does not establish official package provenance"));
        assert_eq!(crate::Args::parse(&["check".into(), "--json".into()]).positional, ["check"]);
    }

    #[test]
    fn cached_catalogue_orders_versions_deduplicates_ids_and_counts_precedence() {
        let next = "https://api.github.com/repos/TrunkRecorder/trunk-recorder-pro/releases?page=2";
        let mut oldest = release("0.5.4", 4); oldest["published_at"] = json!("2026-12-01T00:00:00Z");
        let pages = vec![response(vec![release("0.6.2+one", 62), release("0.1.0", 1), oldest], Some(next)),
            response(vec![release("0.6.2+two", 63), release("0.6.2+one", 62), release("0.6.0", 60)], None)];
        let (c, _, _) = checker(Arc::new(|| panic!("cached reads must not fetch")));
        start(&c); c.finish(scan(pages));
        let before = serde_json::to_value(c.status()).unwrap();
        let reply = c.history(1, None, None).to_value();
        crate::protocol_tests::check("FromRecorder", &reply).unwrap();
        let page = reply["page"].clone();
        assert_eq!(page["scope"], "intervening");
        assert_eq!(page["check"]["latestStable"]["id"], 63);
        assert_eq!(page["check"]["history"]["releaseCount"], 5);
        assert_eq!(page["check"]["history"]["stableVersionCount"], 4);
        assert_eq!(page["releaseCount"], 4); assert_eq!(page["stableVersionCount"], 3);
        let ids: Vec<_> = page["entries"].as_array().unwrap().iter().map(|x| x["id"].as_u64().unwrap()).collect();
        assert_eq!(ids, [4, 60, 62, 63], "SemVer order, independent of dates, missing running tag and build metadata");
        let snapshot = page["snapshotId"].as_str().unwrap();
        std::thread::scope(|scope| { for _ in 0..8 { let c = &c; scope.spawn(move || {
            assert_eq!(c.history(2, Some(snapshot), None).to_value()["page"]["snapshotId"], snapshot);
            assert_eq!(c.notes(3, snapshot, 63).to_value()["note"]["body"], "");
        }); } });
        assert_eq!(serde_json::to_value(c.status()).unwrap(), before, "cache reads don't alter attempts, success, cooldown or freshness");
        let canonical = "https://api.github.com/repositories/1395133400/releases?per_page=100&page=2";
        assert_eq!(next_page(Some(&format!("<{canonical}>; rel=next"))).unwrap().as_deref(), Some(canonical));
        assert_eq!(scan(vec![response(vec![release("1.0.0", 1)], Some(canonical)), response(vec![release("2.0.0", 2)], None)]).unwrap().latest.unwrap().version, "2.0.0");
    }

    #[test]
    fn snapshots_page_coherently_and_retain_old_success_after_failure() {
        let (c, _, _) = checker(Arc::new(|| panic!("unexpected fetch")));
        assert_eq!(c.history(0, None, None).to_value()["error"], "unavailable");
        let items = (0..45).map(|i| release(&format!("1.0.{i}"), i + 1)).collect();
        start(&c); c.finish(scan(vec![response(items, None)]));
        let first = c.history(1, None, None).to_value()["page"].clone();
        let snapshot = first["snapshotId"].as_str().unwrap();
        let cursor = first["nextCursor"].as_str().unwrap();
        assert_eq!(first["entries"].as_array().unwrap().len(), 20);
        assert_eq!(c.history(2, Some(snapshot), Some(cursor)).to_value()["page"]["entries"].as_array().unwrap().len(), 20);
        assert_eq!(c.history(2, None, Some(cursor)).to_value()["error"], "invalidRequest");
        for bad in ["bad".to_string(), format!("{snapshot}.0"), format!("{snapshot}.45"), format!("{snapshot}.020")] {
            assert_eq!(c.history(2, Some(snapshot), Some(&bad)).to_value()["error"], "invalidRequest");
        }
        assert_eq!(c.notes(3, snapshot, 999).to_value()["error"], "invalidRequest");
        let success = c.status().last_success_at;
        c.finish(Err(failure("incomplete", "Later page failed")));
        assert_eq!(c.status().last_success_at, success);
        assert_eq!(c.history(4, Some(snapshot), Some(cursor)).to_value()["page"]["check"]["freshness"], "stale");
        c.finish(found("2.0.0"));
        assert_eq!(c.history(5, Some(snapshot), Some(cursor)).to_value()["error"], "snapshotChanged");
        assert_eq!(c.notes(6, snapshot, 1).to_value()["error"], "snapshotChanged");
        let (other, _, _) = checker(Arc::new(|| found("2.0.0"))); other.once();
        assert_eq!(other.notes(7, snapshot, 1).to_value()["error"], "snapshotChanged", "server restart/checker has a separate identity");
        c.finish(scan(vec![response(vec![], None)]));
        let empty = c.history(8, None, None).to_value();
        assert_eq!(empty["page"]["releaseCount"], 0); assert_eq!(empty["page"]["check"]["comparison"], "noStable");
    }

    #[test]
    fn unicode_notes_and_json_escaping_obey_wire_budgets_without_reducing_scan_coverage() {
        let (c, _, _) = checker(Arc::new(|| panic!("unexpected fetch")));
        let mut unicode = release("1.0.0", 1); unicode["body"] = json!(format!("{}😀tail", "x".repeat(NOTES_BYTES - 1)));
        let mut escaped = release("1.0.1", 2); escaped["body"] = json!("\u{1}".repeat(NOTES_BYTES + 1));
        escaped["name"] = json!("\u{1}".repeat(2048));
        let mut items = vec![unicode, escaped];
        items.extend((2..100).map(|i| release(&format!("1.0.{i}"), i + 1)));
        c.finish(scan(vec![response(items, None)]));
        let h = c.history(u64::MAX, None, None); assert!(h.to_json().len() <= HISTORY_BYTES);
        let value = h.to_value(); let snapshot = value["page"]["snapshotId"].as_str().unwrap();
        let u = c.notes(1, snapshot, 1).to_value();
        crate::protocol_tests::check("FromRecorder", &u).unwrap();
        assert_eq!(u["note"]["body"].as_str().unwrap().len(), NOTES_BYTES - 1);
        assert_eq!(u["note"]["notesTruncated"], true);
        let n = c.notes(u64::MAX, snapshot, 2); assert!(n.to_json().len() <= NOTES_RESPONSE_BYTES);
        assert_eq!(n.to_value()["note"]["body"].as_str().unwrap().len(), NOTES_BYTES);
        assert_eq!(value["page"]["entries"][1]["titleTruncated"], true);
        assert_eq!(value["page"]["check"]["history"]["releaseCount"], 100);
        let crowded = (0..25).map(|i| {
            let mut r = release(&format!("1.0.{i}+{}", "a".repeat(450)), i + 1);
            r["name"] = json!("\u{1}".repeat(1024)); r
        }).collect();
        c.finish(scan(vec![response(crowded, None)]));
        let compact = c.history(1, None, None);
        assert!(compact.to_json().len() <= HISTORY_BYTES);
        assert!(compact.to_value()["page"]["entries"].as_array().unwrap().len() < 20, "encoded budget reduces only the display page");
        assert_eq!(compact.to_value()["page"]["check"]["history"]["releaseCount"], 25);
        let mut huge = release(&format!("1.0.0+{}", "a".repeat(520)), 1);
        assert_eq!(scan(vec![response(vec![huge.clone()], None)]).err().unwrap().kind, "invalidResponse");
        huge["tag_name"] = json!("1.0.0"); huge["body"] = json!({"bad":true});
        assert_eq!(scan(vec![response(vec![huge], None)]).err().unwrap().kind, "invalidResponse");
        let mut too_many = (0..1001).map(|i| release("1.0.0", i)).collect::<Vec<_>>();
        assert_eq!(scan(vec![response(std::mem::take(&mut too_many), None)]).err().unwrap().kind, "incomplete");
    }

    #[test]
    fn matching_ahead_and_unknown_versions_have_truthful_review_ranges() {
        for (running, scope, count) in [("1.0.0+local", "matching", 2), ("2.0.0-dev.1", "catalogue", 3), ("unknown", "catalogue", 3)] {
            let c = Checker::new(running, Arc::new(now), Arc::new(|| panic!("unexpected fetch")));
            c.finish(scan(vec![response(vec![release("0.9.0", 1), release("v1.0.0", 2), release("1.0.0+publisher", 3)], None)]));
            let h = c.history(1, None, None).to_value();
            assert_eq!(h["page"]["scope"], scope); assert_eq!(h["page"]["releaseCount"], count);
        }
    }

    #[test]
    fn platform_observations_are_coherent_immutable_and_cache_only() {
        let (c, _, _) = checker(Arc::new(|| panic!("observations must not fetch")));
        c.finish(found("1.2.3")); let old = c.observation();
        std::thread::scope(|scope| {
            for _ in 0..8 { let c = c.clone(); scope.spawn(move || { for _ in 0..100 {
                let o = c.observation(); assert_eq!(o.snapshot_id, o.status.history.snapshot_id);
                assert_eq!(o.releases.last().unwrap().version, o.status.latest_stable.unwrap().version);
            } }); }
            c.finish(found("2.0.0"));
        });
        assert_eq!(old.releases[0].version, "1.2.3"); assert_eq!(old.status.latest_stable.unwrap().version, "1.2.3");
        let current = c.observation(); assert_ne!(old.snapshot_id, current.snapshot_id);
        c.finish(Err(failure("network", "fixture failed"))); let failed = c.observation();
        assert_eq!(failed.snapshot_id, current.snapshot_id); assert_eq!(failed.releases[0].version, "2.0.0"); assert_eq!(failed.status.freshness, "stale");
    }

    #[test]
    fn earlier_page_retry_instructions_keep_the_existing_error_classification() {
        let mut first = response(vec![], Some("https://api.github.com/repos/TrunkRecorder/trunk-recorder-pro/releases?per_page=100&page=2"));
        first.headers.insert("retry-after".into(), "5".into());
        let mut second = response(vec![], None); second.status = 403;
        let error = scan(vec![first, second]).err().unwrap(); assert_eq!(error.kind, "rateLimited"); assert_eq!(error.wait, Duration::from_secs(5));
    }

    /// Optional real-network coverage, never required by the offline suite.
    #[test]
    #[ignore]
    fn live_stable_releases() { assert!(discover().unwrap().latest.is_some()); }
}
