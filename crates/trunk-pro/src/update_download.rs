//! Explicit acquisition only: stream a selected archive, verify, re-observe its
//! source, then publish without replacement. Never unpack or execute its bytes.
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use std::time::{Duration, Instant};

use cap_std::fs::{Dir, DirBuilder, File, OpenOptions};
use sha2::{Digest, Sha256};

use crate::store::{self, HttpResponse};
use crate::update_plan::{self, Fault, Plan, fault};

pub(crate) const MAX_ARCHIVE: u64 = 1 << 30;
const DOWNLOAD_TIME: Duration = Duration::from_secs(300);
const CHUNK: usize = 64 << 10;

fn output_error() -> Fault { fault("outputError", "Could not stage the archive in the selected directory; existing files were not replaced.", 1) }
pub(crate) fn cancelled() -> Fault { fault("cancelled", "Download cancelled; no verified archive was published.", 130) }
fn deadline() -> Fault { fault("deadline", "Archive acquisition exceeded its time limit.", 1) }

/// The chosen root is opened once. All subsequent writes and cleanup are relative
/// to this capability, including when the ambient path is renamed or redirected.
pub(crate) struct Destination { dir: Dir, display: PathBuf }
impl Destination {
    pub(crate) fn open(path: &Path) -> Result<Self, Fault> {
        let dir = Dir::open_ambient_dir(path, cap_std::ambient_authority()).map_err(|_| output_error())?;
        let display = std::path::absolute(path).map_err(|_| output_error())?;
        Ok(Self { dir, display })
    }
    fn stage(self, filename: &str) -> Result<Staging, Fault> {
        // The resolver owns filenames; defend the filesystem boundary independently.
        if !update_plan::safe_filename(filename) { return Err(output_error()); }
        match self.dir.symlink_metadata(filename) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {},
            _ => return Err(output_error()),
        }
        let mut random = [0u8; 16]; getrandom::fill(&mut random).map_err(|_| output_error())?;
        let name = format!(".trp-download-{}", random.iter().map(|b| format!("{b:02x}")).collect::<String>());
        let mut builder = DirBuilder::new();
        #[cfg(unix)] { use cap_std::fs::DirBuilderExt; builder.mode(0o700); }
        self.dir.create_dir_with(&name, &builder).map_err(|_| output_error())?;
        let mut stage = Staging { destination: self, temporary: name, directory: None, file: None };
        stage.directory = Some(stage.destination.dir.open_dir(&stage.temporary).map_err(|_| output_error())?);
        let mut options = OpenOptions::new(); options.write(true).create_new(true);
        #[cfg(unix)] { use cap_std::fs::OpenOptionsExt; options.mode(0o600); }
        stage.file = Some(stage.directory.as_ref().unwrap().open_with("archive.part", &options).map_err(|_| output_error())?);
        Ok(stage)
    }
}

struct Staging { destination: Destination, temporary: String, directory: Option<Dir>, file: Option<File> }
impl Staging {
    fn publish(mut self, filename: &str) -> Result<PathBuf, Fault> {
        // Link fails if ANY entry already exists, including a broken symlink.
        // No overwrite-prone rename fallback, even on filesystems lacking links.
        self.directory.as_ref().unwrap().hard_link("archive.part", &self.destination.dir, filename).map_err(|_| output_error())?;
        self.file.take();
        Ok(self.destination.display.join(filename))
    }
}
impl Drop for Staging {
    fn drop(&mut self) {
        self.file.take();
        if let Some(dir) = &self.directory { let _ = dir.remove_file("archive.part"); }
        self.directory.take();
        let _ = self.destination.dir.remove_dir(&self.temporary);
    }
}

/// Own only this command's signal listener; stop and join it before CLI return.
/// Hard kill/power loss cannot run Drop: a private .trp-download-* may remain.
pub(crate) struct Cancellation {
    flag: Arc<AtomicBool>, done: Option<tokio::sync::oneshot::Sender<()>>, thread: Option<std::thread::JoinHandle<()>>,
}
impl Cancellation {
    pub(crate) fn install() -> Result<Self, Fault> {
        let flag = Arc::new(AtomicBool::new(false)); let changed = flag.clone();
        let (done, end) = tokio::sync::oneshot::channel(); let (ready, start) = std::sync::mpsc::sync_channel(1);
        let thread = std::thread::Builder::new().name("update-cancel".into()).spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { let _ = ready.send(false); return; };
            rt.block_on(async {
                let Ok(signals) = signals() else { let _ = ready.send(false); return; };
                let _ = ready.send(true);
                tokio::select! { _ = signals => { changed.store(true, Ordering::Release); }, _ = end => {} }
            });
        }).map_err(|_| fault("signalError", "Could not start download cancellation handling.", 1))?;
        if start.recv() != Ok(true) { let _ = thread.join(); return Err(fault("signalError", "Could not register download cancellation handlers.", 1)); }
        Ok(Self { flag, done: Some(done), thread: Some(thread) })
    }
    pub(crate) fn flag(&self) -> &AtomicBool { &self.flag }
    pub(crate) fn shared_flag(&self) -> Arc<AtomicBool> { self.flag.clone() }
}
impl Drop for Cancellation {
    fn drop(&mut self) {
        if let Some(done) = self.done.take() { let _ = done.send(()); }
        if let Some(thread) = self.thread.take() { let _ = thread.join(); }
    }
}
#[cfg(unix)]
fn signals() -> std::io::Result<impl std::future::Future<Output = ()>> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut interrupt = signal(SignalKind::interrupt())?; let mut terminate = signal(SignalKind::terminate())?;
    Ok(async move { tokio::select! { _ = interrupt.recv() => {}, _ = terminate.recv() => {} } })
}
#[cfg(windows)]
fn signals() -> std::io::Result<impl std::future::Future<Output = ()>> {
    let mut interrupt = tokio::signal::windows::ctrl_c()?; let mut brk = tokio::signal::windows::ctrl_break()?;
    Ok(async move { tokio::select! { _ = interrupt.recv() => {}, _ = brk.recv() => {} } })
}
#[cfg(not(any(unix, windows)))]
fn signals() -> std::io::Result<impl std::future::Future<Output = ()>> { Ok(std::future::pending()) }

fn checkpoint(stop: &AtomicBool, elapsed: Duration) -> Result<Duration, Fault> {
    if stop.load(Ordering::Acquire) { return Err(cancelled()); }
    let remaining = DOWNLOAD_TIME.saturating_sub(elapsed);
    if remaining.is_zero() { return Err(deadline()); }
    Ok(remaining)
}

/// Reader injection keeps failures (including late corruption and cancellation)
/// deterministic without an archive server or a credential-bearing fixture URL.
pub(crate) fn copy_verified(reader: &mut dyn Read, writer: &mut dyn Write, size: u64, sha: &str, stop: &AtomicBool, elapsed: &dyn Fn() -> Duration) -> Result<(), Fault> {
    if size == 0 || size > MAX_ARCHIVE { return Err(fault("invalidMetadata", "Archive size exceeds the acquisition limit.", 1)); }
    let mut sum = Sha256::new(); let mut total = 0u64; let mut buffer = [0u8; CHUNK];
    loop {
        checkpoint(stop, elapsed())?;
        let read = reader.read(&mut buffer);
        checkpoint(stop, elapsed())?;
        let n = read.map_err(|_| fault("downloadError", "The archive stream could not be read completely.", 1))?;
        checkpoint(stop, elapsed())?;
        if n == 0 { break; }
        total += n as u64;
        if total > size { return Err(fault("sizeMismatch", "Archive bytes exceed the selected asset size.", 1)); }
        writer.write_all(&buffer[..n]).map_err(|_| output_error())?; sum.update(&buffer[..n]);
    }
    if total != size { return Err(fault("sizeMismatch", "Archive bytes do not match the selected asset size.", 1)); }
    if crate::toolkit::hex(&sum.finalize()) != sha { return Err(fault("checksumMismatch", "Archive bytes do not match the published SHA-256.", 1)); }
    Ok(())
}

struct Stream { response: HttpResponse, reader: Box<dyn Read> }
type Open<'a> = dyn Fn(&str, Duration) -> Result<Stream, String> + 'a;
fn open(url: &str, timeout: Duration) -> Result<Stream, String> {
    let r = store::release_response(url, timeout, Some(Duration::from_secs(10)))?;
    let response = store::response_head(&r);
    Ok(Stream { response, reader: Box::new(r.into_body().into_reader()) })
}

pub(crate) fn acquire(plan: &mut Plan, destination: Destination, stop: &AtomicBool) -> Result<(), Fault> {
    let began = Instant::now();
    acquire_with(plan, destination, stop, &open, &store::get_metadata_response, &|| began.elapsed(), &crate::clock::unix_s)
}
fn acquire_with(plan: &mut Plan, destination: Destination, stop: &AtomicBool, open: &Open<'_>, fetch: &update_plan::Fetch<'_>, elapsed: &dyn Fn() -> Duration, unix: &dyn Fn() -> f64) -> Result<(), Fault> {
    let package = plan.package.as_ref().ok_or_else(|| fault("packageUnavailable", "No verified download is available from this plan.", 1))?;
    let source = plan.source.as_ref().ok_or_else(update_plan::changed)?;
    // A successful metadata request may itself have exhausted the shared quota.
    if plan.retry_after.is_some_and(|t| t > unix()) {
        return Err(fault("rateLimited", "Wait until the reported retry time before downloading.", 1));
    }
    checkpoint(stop, elapsed())?;
    let mut stage = destination.stage(&package.filename)?;
    let initial = source.api_url(); let mut url = initial.clone(); let mut seen = std::collections::BTreeSet::new();
    for _ in 0..4 {
        if !update_plan::asset_destination(&url, &initial, &package.download_url) || !seen.insert(url.clone()) {
            return Err(fault("invalidMetadata", "Archive redirected outside the permitted source or repeated a location.", 1));
        }
        let remaining = checkpoint(stop, elapsed())?;
        let opened = open(&url, remaining);
        checkpoint(stop, elapsed())?;
        let mut stream = opened.map_err(|_| fault("networkError", "Could not retrieve the selected archive.", 1))?;
        let r = &mut stream.response;
        let mut wait = crate::release_check::server_wait(r, unix());
        if r.headers.get("x-ratelimit-remaining").is_some_and(|v| v == "0") { wait = wait.max(crate::release_check::MIN_RETRY); }
        // Only secondary-limit classification needs an error body. Read that
        // small diagnostic cooperatively; redirects/other errors never drain one.
        if r.status == 403 && wait.is_zero() {
            let mut buffer = [0u8; 4096];
            while r.body.len() < 64 << 10 {
                checkpoint(stop, elapsed())?;
                let read = stream.reader.read(&mut buffer);
                checkpoint(stop, elapsed())?;
                match read {
                    Ok(0) => { r.body_complete = true; break; },
                    Ok(n) => r.body.extend_from_slice(&buffer[..n]),
                    Err(_) => break,
                }
            }
        }
        let failure = crate::release_check::response_failure(r, unix());
        if failure.as_ref().is_some_and(|e| e.kind == "rateLimited") { wait = wait.max(crate::release_check::MIN_RETRY); }
        if !wait.is_zero() {
            plan.retry_after = Some(plan.retry_after.unwrap_or(0.0).max(unix() + wait.as_secs_f64()));
            return Err(fault("rateLimited", "Archive acquisition is rate-limited; wait until the reported retry time.", 1));
        }
        if [301,302,303,307,308].contains(&r.status) {
            url = r.headers.get("location").cloned().ok_or_else(|| fault("invalidMetadata", "Archive redirect has no location.", 1))?; continue;
        }
        if failure.is_some() || r.status != 200 {
            return Err(if r.status == 404 { update_plan::changed() } else { fault("networkError", "GitHub did not return the selected archive.", 1) });
        }
        copy_verified(&mut stream.reader, stage.file.as_mut().unwrap(), package.size, &package.sha256, stop, elapsed)?;
        // Re-observe AFTER bytes, without trusting a saved plan as a lock. Give the
        // detail read its normal metadata budget inside the overall acquisition cap.
        let remaining = checkpoint(stop, elapsed())?; let start = elapsed();
        let revalidated = source.revalidate(&|u, n, timeout| fetch(u, n, timeout.min(remaining)), &|| elapsed().saturating_sub(start), unix);
        checkpoint(stop, elapsed())?;
        if let Some(t) = revalidated? { plan.retry_after = Some(plan.retry_after.unwrap_or(t).max(t)); }
        stage.file.as_ref().unwrap().sync_all().map_err(|_| output_error())?;
        checkpoint(stop, elapsed())?;
        let path = stage.publish(&package.filename)?;
        plan.staged_path = Some(path); plan.archive_bytes_verified = true;
        plan.report("archiveVerified", "Archive size and SHA-256 verified against the observed release. Staged only; not installed or executed.");
        return Ok(());
    }
    Err(fault("invalidMetadata", "Archive exceeded the redirect limit.", 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update_plan::tests::{ARCHIVE, GOLD, published, responses, run};
    use std::cell::{Cell, RefCell};
    use std::collections::{BTreeMap, VecDeque};
    use serde_json::{Value, json};

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let mut bytes=[0;16];getrandom::fill(&mut bytes).unwrap();
            let path=std::env::temp_dir().join(format!("trp-acquisition-{}",bytes.iter().map(|b|format!("{b:02x}")).collect::<String>()));
            std::fs::create_dir(&path).unwrap();Self(path)
        }
        fn destination(&self) -> Destination { Destination::open(&self.0).unwrap() }
        fn entries(&self) -> Vec<PathBuf> { std::fs::read_dir(&self.0).unwrap().map(|e|e.unwrap().path()).collect() }
    }
    impl Drop for Fixture { fn drop(&mut self) { let _=std::fs::remove_dir_all(&self.0); } }
    fn plan() -> Plan { run(responses(GOLD.to_vec())).0 }
    fn head(status:u16) -> HttpResponse { HttpResponse {status,headers:BTreeMap::new(),body:vec![],body_complete:true} }
    fn stream(bytes:Vec<u8>) -> Stream { Stream {response:head(200),reader:Box::new(std::io::Cursor::new(bytes))} }
    fn detail_response(d:Value) -> HttpResponse { HttpResponse {body:serde_json::to_vec(&d).unwrap(),..head(200)} }
    fn outcome(p:&mut Plan, result:Result<(),Fault>) -> String {if let Err(e)=result {p.fail(e);}serde_json::to_value(p).unwrap()["assessment"]["code"].as_str().unwrap().into()}
    fn acquire_bytes(p:&mut Plan,d:Destination,bytes:Vec<u8>,after:Value) -> Result<(),Fault> {
        let bytes=RefCell::new(Some(bytes));
        acquire_with(p,d,&AtomicBool::new(false),&|_,timeout| {assert!(timeout<=DOWNLOAD_TIME);Ok(stream(bytes.borrow_mut().take().unwrap()))},
            &|_,_,_|Ok(detail_response(after.clone())),&||Duration::ZERO,&||1000.0)
    }

    #[test]
    fn verified_archive_is_published_after_size_hash_and_source_checks() {
        let f=Fixture::new();let mut p=plan();let calls=RefCell::new(Vec::new());let filename=p.package.as_ref().unwrap().filename.clone();
        acquire_with(&mut p,f.destination(),&AtomicBool::new(false),&|url,_| {calls.borrow_mut().push(url.to_string());assert!(f.entries().iter().all(|p|p.file_name().unwrap().to_str().unwrap().starts_with(".trp-download-")));Ok(stream(ARCHIVE.to_vec()))},
            &|url,_,_| {calls.borrow_mut().push(url.to_string());assert!(!f.0.join(&filename).exists());Ok(detail_response(published(GOLD)))},&||Duration::ZERO,&||1000.0).unwrap();
        assert_eq!(std::fs::read(f.0.join(&filename)).unwrap(),ARCHIVE);assert_eq!(f.entries().len(),1);assert!(p.archive_bytes_verified);
        assert_eq!(p.staged_path.as_ref().unwrap(),&f.0.join(&filename));assert!(calls.borrow()[0].ends_with("/assets/12"));assert!(calls.borrow()[1].ends_with("/releases/7"));
        let v=serde_json::to_value(&p).unwrap();assert_eq!(v["publisherAuthentication"],"notEstablished");assert_eq!(v["installedProvenance"],"notEstablished");assert_eq!(v["compatibility"],"notAssessed");
        #[cfg(unix)] {use std::os::unix::fs::PermissionsExt;assert_eq!(std::fs::metadata(f.0.join(&filename)).unwrap().permissions().mode()&0o777,0o600);}
    }
    #[test]
    fn short_excess_and_corrupted_streams_leave_no_file_or_partial() {
        for (bytes,expected) in [(ARCHIVE[..3].to_vec(),"sizeMismatch"),([ARCHIVE,b"extra"].concat(),"sizeMismatch"),(vec![b'x';ARCHIVE.len()],"checksumMismatch")] {
            let f=Fixture::new();let mut p=plan();let result=acquire_bytes(&mut p,f.destination(),bytes,published(GOLD));assert_eq!(outcome(&mut p,result),expected);
            assert!(f.entries().is_empty());assert!(!p.archive_bytes_verified);assert!(p.staged_path.is_none());
        }
    }
    #[test]
    fn source_replacement_after_bytes_discards_the_staged_archive() {
        for index in [0,3] {let f=Fixture::new();let mut p=plan();let mut after=published(GOLD);after["assets"][index]["updated_at"]=json!("1970-01-01T00:16:41Z");
            let result=acquire_bytes(&mut p,f.destination(),ARCHIVE.to_vec(),after);assert_eq!(outcome(&mut p,result),"sourceChanged");assert!(f.entries().is_empty());assert!(!p.archive_bytes_verified);}
    }
    #[test]
    fn existing_files_and_symlinks_are_never_replaced_or_followed() {
        let f=Fixture::new();let mut p=plan();let filename=p.package.as_ref().unwrap().filename.clone();let path=f.0.join(&filename);std::fs::write(&path,b"keep").unwrap();
        let result=acquire_bytes(&mut p,f.destination(),ARCHIVE.to_vec(),published(GOLD));assert_eq!(outcome(&mut p,result),"outputError");assert_eq!(std::fs::read(&path).unwrap(),b"keep");assert_eq!(f.entries().len(),1);
        #[cfg(unix)] {std::fs::remove_file(&path).unwrap();std::os::unix::fs::symlink("does-not-exist",&path).unwrap();let mut p=plan();
            let result=acquire_bytes(&mut p,f.destination(),ARCHIVE.to_vec(),published(GOLD));assert_eq!(outcome(&mut p,result),"outputError");assert!(std::fs::symlink_metadata(&path).unwrap().is_symlink());assert!(!f.0.join("does-not-exist").exists());}
    }
    #[test]
    fn file_created_during_download_is_preserved_by_final_no_clobber_link() {
        let f=Fixture::new();let mut p=plan();let path=f.0.join(&p.package.as_ref().unwrap().filename);
        let result=acquire_with(&mut p,f.destination(),&AtomicBool::new(false),&|_,_| {std::fs::write(&path,b"concurrent").unwrap();Ok(stream(ARCHIVE.to_vec()))},
            &|_,_,_|Ok(detail_response(published(GOLD))),&||Duration::ZERO,&||1000.0);
        assert_eq!(outcome(&mut p,result),"outputError");assert_eq!(std::fs::read(&path).unwrap(),b"concurrent");assert_eq!(f.entries().len(),1);
    }
    #[cfg(unix)]
    #[test]
    fn replacing_output_path_with_a_symlink_cannot_redirect_capability_writes() {
        let f=Fixture::new();let outside=Fixture::new();let root=f.0.join("root");std::fs::create_dir(&root).unwrap();let d=Destination::open(&root).unwrap();let moved=f.0.join("moved");
        std::fs::rename(&root,&moved).unwrap();std::os::unix::fs::symlink(&outside.0,&root).unwrap();let mut p=plan();let name=p.package.as_ref().unwrap().filename.clone();
        acquire_bytes(&mut p,d,ARCHIVE.to_vec(),published(GOLD)).unwrap();assert!(outside.entries().is_empty());assert_eq!(std::fs::read(moved.join(name)).unwrap(),ARCHIVE);
    }
    #[test]
    fn cancellation_and_time_limits_cleanup_before_success() {
        for stop_before in [false,true] {let f=Fixture::new();let mut p=plan();let stop=AtomicBool::new(stop_before);
            let result=acquire_with(&mut p,f.destination(),&stop,&|_,_| {stop.store(true,Ordering::Release);Ok(stream(ARCHIVE.to_vec()))},&|_,_,_|panic!("no metadata after cancel"),&||Duration::ZERO,&||1000.0);
            assert_eq!(outcome(&mut p,result),"cancelled");assert!(f.entries().is_empty());}
        let f=Fixture::new();let mut p=plan();let elapsed=Cell::new(Duration::ZERO);
        let result=acquire_with(&mut p,f.destination(),&AtomicBool::new(false),&|_,_| {elapsed.set(DOWNLOAD_TIME);Ok(stream(ARCHIVE.to_vec()))},&|_,_,_|panic!("no metadata after deadline"),&||elapsed.get(),&||1000.0);
        assert_eq!(outcome(&mut p,result),"deadline");assert!(f.entries().is_empty());
    }
    struct FailedRead;
    impl Read for FailedRead {fn read(&mut self,_:&mut[u8])->std::io::Result<usize>{Err(std::io::Error::other("synthetic private reader error"))}}
    struct FullDisk;
    impl Write for FullDisk {fn write(&mut self,_:&[u8])->std::io::Result<usize>{Err(std::io::Error::from(std::io::ErrorKind::StorageFull))}fn flush(&mut self)->std::io::Result<()>{Ok(())}}
    #[test]
    fn reader_and_writer_failures_and_cancel_during_streaming_are_bounded() {
        let stop=AtomicBool::new(false);assert_eq!(copy_verified(&mut FailedRead,&mut Vec::new(),1,&"0".repeat(64),&stop,&||Duration::ZERO).unwrap_err().code,"downloadError");
        assert_eq!(copy_verified(&mut &ARCHIVE[..],&mut FullDisk,ARCHIVE.len()as u64,&crate::toolkit::sha256_hex(ARCHIVE),&stop,&||Duration::ZERO).unwrap_err().code,"outputError");
        struct StopRead<'a>(&'a AtomicBool);impl Read for StopRead<'_>{fn read(&mut self,b:&mut[u8])->std::io::Result<usize>{self.0.store(true,Ordering::Release);b[0]=1;Ok(1)}}
        assert_eq!(copy_verified(&mut StopRead(&stop),&mut Vec::new(),1,&"0".repeat(64),&stop,&||Duration::ZERO).unwrap_err().code,"cancelled");
        assert!(copy_verified(&mut std::io::empty(),&mut Vec::new(),MAX_ARCHIVE+1,"",&AtomicBool::new(false),&||Duration::ZERO).is_err());
        let f=Fixture::new();let mut p=plan();let result=acquire_with(&mut p,f.destination(),&AtomicBool::new(false),&|_,_|Ok(Stream{response:head(200),reader:Box::new(FailedRead)}),&|_,_,_|panic!("no recheck"),&||Duration::ZERO,&||1000.0);
        assert_eq!(outcome(&mut p,result),"downloadError");assert!(f.entries().is_empty());
    }
    #[test]
    fn redirects_are_checked_before_requests_and_never_logged_in_results() {
        for location in ["http://evil.example/x","https://127.0.0.1/secret","https://release-assets.githubusercontent.com.evil.example/x","/relative"] {
            let f=Fixture::new();let mut p=plan();let calls=Cell::new(0);
            let result=acquire_with(&mut p,f.destination(),&AtomicBool::new(false),&|_,_| {calls.set(calls.get()+1);let mut r=head(302);r.headers.insert("location".into(),location.into());Ok(Stream{response:r,reader:Box::new(std::io::empty())})},&|_,_,_|panic!("no recheck"),&||Duration::ZERO,&||1000.0);
            assert_eq!(outcome(&mut p,result),"invalidMetadata");assert_eq!(calls.get(),1);assert!(f.entries().is_empty());
        }
        let f=Fixture::new();let mut p=plan();let location="https://release-assets.githubusercontent.com/github-production-release-asset/123/abc-def?fixtureSecret=opaque";let queue=RefCell::new(VecDeque::from([false,true]));
        acquire_with(&mut p,f.destination(),&AtomicBool::new(false),&|url,_|{if queue.borrow_mut().pop_front().unwrap(){assert_eq!(url,location);Ok(stream(ARCHIVE.to_vec()))}else{let mut r=head(302);r.headers.insert("location".into(),location.into());Ok(Stream{response:r,reader:Box::new(std::io::empty())})}},&|_,_,_|Ok(detail_response(published(GOLD))),&||Duration::ZERO,&||1000.0).unwrap();
        assert!(!serde_json::to_string(&p).unwrap().contains("fixtureSecret"));
    }
    #[test]
    fn rate_limit_headers_and_errors_stop_before_body_or_recheck() {
        let f=Fixture::new();let mut p=plan();p.retry_after=Some(1300.0);
        let result=acquire_with(&mut p,f.destination(),&AtomicBool::new(false),&|_,_|panic!("cooldown forbids archive request"),&|_,_,_|panic!("cooldown forbids recheck"),&||Duration::ZERO,&||1000.0);
        assert_eq!(outcome(&mut p,result),"rateLimited");assert!(f.entries().is_empty());
        for status in [200,302,403,429] {let f=Fixture::new();let mut p=plan();
            let result=acquire_with(&mut p,f.destination(),&AtomicBool::new(false),&|_,_|{let mut r=head(status);r.headers.insert("retry-after".into(),"120".into());r.headers.insert("x-ratelimit-remaining".into(),"0".into());r.headers.insert("x-ratelimit-reset".into(),"1300".into());Ok(Stream{response:r,reader:Box::new(FailedRead)})},&|_,_,_|panic!("no recheck"),&||Duration::ZERO,&||1000.0);
            assert_eq!(outcome(&mut p,result),"rateLimited");assert_eq!(p.retry_after,Some(1300.0));assert!(f.entries().is_empty());}
    }
    #[test]
    fn metadata_recheck_failure_or_deadline_never_publishes() {
        for status in [404,500,429] {let f=Fixture::new();let mut p=plan();
            let result=acquire_with(&mut p,f.destination(),&AtomicBool::new(false),&|_,_|Ok(stream(ARCHIVE.to_vec())),&|_,_,_|Ok(head(status)),&||Duration::ZERO,&||1000.0);
            let code=outcome(&mut p,result);assert_eq!(code,if status==404{"sourceChanged"}else if status==429{"rateLimited"}else{"networkError"});assert!(f.entries().is_empty());}
        let f=Fixture::new();let mut p=plan();let elapsed=Cell::new(Duration::ZERO);
        let result=acquire_with(&mut p,f.destination(),&AtomicBool::new(false),&|_,_|Ok(stream(ARCHIVE.to_vec())),&|_,_,_|{elapsed.set(DOWNLOAD_TIME);Ok(detail_response(published(GOLD)))},&||elapsed.get(),&||1000.0);
        assert_eq!(outcome(&mut p,result),"deadline");assert!(f.entries().is_empty());
    }
}

#[cfg(all(test, unix))]
mod signal_tests {
    use super::*;
    // Separate harness processes prevent these real signals reaching other
    // concurrently running tests or their tokio signal subscribers.
    #[test]
    fn signals_cancel_and_clean_private_staging() {
        const FLAG:&str="TRP_ACQUISITION_SIGNAL_FIXTURE";
        if let Ok(kind)=std::env::var(FLAG) {
            let mut random=[0;16];getrandom::fill(&mut random).unwrap();
            let root=std::env::temp_dir().join(format!("trp-signal-{:x}",u128::from_le_bytes(random)));std::fs::create_dir(&root).unwrap();
            let listener=Cancellation::install().unwrap();let stage=Destination::open(&root).unwrap().stage("fixture.zip").unwrap();
            let signal=if kind=="INT"{libc::SIGINT}else{libc::SIGTERM};
            // Only this disposable child, after both handlers are registered.
            assert_eq!(unsafe {libc::raise(signal)},0);
            let began=Instant::now();while !listener.flag().load(Ordering::Acquire) && began.elapsed()<Duration::from_secs(5) {std::thread::sleep(Duration::from_millis(10));}
            assert_eq!(checkpoint(listener.flag(),Duration::ZERO).unwrap_err().code,"cancelled");
            drop(stage);drop(listener);assert_eq!(std::fs::read_dir(&root).unwrap().count(),0);std::fs::remove_dir(root).unwrap();return;
        }
        for kind in ["INT","TERM"] {
            let out=std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact","update_download::signal_tests::signals_cancel_and_clean_private_staging","--nocapture"]).env(FLAG,kind).output().unwrap();
            assert!(out.status.success(),"{}{}",String::from_utf8_lossy(&out.stdout),String::from_utf8_lossy(&out.stderr));
        }
    }
}
