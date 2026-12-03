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
const MIN_RETRY: Duration = Duration::from_secs(60);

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

struct Discovery {
    latest: Option<StableRelease>,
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
}

#[derive(Default)]
struct State {
    automatic: bool,
    due: Option<Instant>,
    checking: bool,
    attempt: Option<Moment>,
    success: Option<Moment>,
    latest: Option<StableRelease>,
    error: Option<Failure>,
    not_before: Option<Instant>,
    rate_failures: u32,
}

pub struct Checker {
    running: String,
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
        Self { running: running.into(), state: Mutex::new(State::default()), clock, fetch }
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
                s.latest = found.latest;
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
        let freshness = match s.success {
            None => "never",
            Some(t) if s.error.is_some() || at.mono.saturating_duration_since(t.mono) >= DAY => "stale",
            Some(_) => "fresh",
        };
        Status {
            running_version: self.running.clone(), running_prerelease: version(&self.running).map(|v| !v.pre.is_empty()), checking: s.checking,
            last_attempt_at: s.attempt.map(|t| t.unix), last_success_at: s.success.map(|t| t.unix),
            freshness, latest_stable: s.latest.clone(),
            comparison: comparison(&self.running, s.latest.as_ref(), s.success.is_some()), error: s.error.clone(),
            retry_after: s.not_before.filter(|t| *t > at.mono).map(|t| at.unix + t.duration_since(at.mono).as_secs_f64()),
        }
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
}

fn discover() -> Result<Discovery, Failure> {
    let began = Instant::now();
    discover_with(&store::get_response, &|| began.elapsed(), &|| crate::clock::unix_s(), LIMITS)
}

fn discover_with(get: &dyn Fn(&str, u64, Duration) -> Result<HttpResponse, String>, elapsed: &dyn Fn() -> Duration, unix: &dyn Fn() -> f64, limits: Limits) -> Result<Discovery, Failure> {
    let mut url = API.to_string();
    let mut seen = BTreeSet::new();
    let mut bytes = 0usize;
    let mut latest: Option<(Version, StableRelease)> = None;
    let mut wait = Duration::ZERO;
    let result = (|| {
        for _ in 0..limits.pages {
            if !seen.insert(url.clone()) { return Err(failure("incomplete", "Release pagination repeated a page; the check is incomplete.")); }
            let remaining = limits.deadline.saturating_sub(elapsed());
            if remaining.is_zero() { return Err(failure("incomplete", "The release check exceeded its time limit.")); }
            let r = get(&url, limits.page_bytes, remaining.min(Duration::from_secs(20)))
                .map_err(|_| failure("network", "Could not read GitHub's release response; check connectivity and try again."))?;
            wait = wait.max(server_wait(&r, unix()));
            if r.status != 200 {
                let secondary = r.status == 403 && serde_json::from_slice::<serde_json::Value>(&r.body).ok()
                    .and_then(|v| v["message"].as_str().map(str::to_ascii_lowercase)).is_some_and(|m| m.contains("rate limit"));
                let limited = r.status == 429 || r.status == 403 && (secondary || wait > Duration::ZERO || r.headers.get("x-ratelimit-remaining").is_some_and(|v| v == "0"));
                let mut e = if limited { failure("rateLimited", "GitHub rate-limited the release check. Wait until the retry time.") }
                    else { failure("http", "GitHub did not return a release list; the check failed.") };
                e.wait = wait;
                return Err(e);
            }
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
                if !r.html_url.starts_with("https://github.com/TrunkRecorder/trunk-recorder-pro/releases/tag/") {
                    return Err(failure("invalidResponse", "A release page does not belong to the application repository."));
                }
                let better = latest.as_ref().is_none_or(|(best, item)| v.cmp_precedence(best).is_gt() || v.cmp_precedence(best).is_eq() && r.id > item.id);
                if better {
                    latest = Some((v.clone(), StableRelease { id: r.id, tag: r.tag_name, version: v.to_string(), url: r.html_url, published_at: published.timestamp() as f64 }));
                }
            }
            match next_page(r.headers.get("link").map(String::as_str))? {
                None => {
                    if elapsed() >= limits.deadline { return Err(failure("incomplete", "The release check exceeded its time limit.")); }
                    return Ok(Discovery { latest: latest.map(|(_, r)| r), wait });
                }
                Some(next) => url = next,
            }
        }
        Err(failure("incomplete", "The release list has more pages than this check allows; the result is incomplete."))
    })();
    result.map_err(|mut e: Failure| { e.wait = e.wait.max(wait); e })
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

fn server_wait(r: &HttpResponse, unix: f64) -> Duration {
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
    fn found(tag: &str) -> Result<Discovery, Failure> { Ok(Discovery { latest: Some(stable(tag)), wait: Duration::ZERO }) }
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
        start(&c); c.finish(Ok(Discovery { latest: None, wait: Duration::ZERO }));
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

    /// Optional real-network coverage, never required by the offline suite.
    #[test]
    #[ignore]
    fn live_stable_releases() { assert!(discover().unwrap().latest.is_some()); }
}
