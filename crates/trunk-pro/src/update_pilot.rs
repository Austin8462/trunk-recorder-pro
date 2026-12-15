//! Opt-in Linux x86_64 installation laboratory. Enrollment creates a NEW idle,
//! synthetic recorder; it never adopts an existing installation or runs scripts.
//! The controller owns the lifetime of both versions and retains recovery files.
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, mpsc};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};
use cap_std::fs::Dir;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use crate::update_prepare::{self as prepare, Bytes};
use crate::update_transaction::{Phase, Recovery, linux::Operation};

type Result<T> = std::result::Result<T, String>;
const LIMIT: u64 = 256 << 20;
const MAX_FILES: usize = 1024;
const TIMEOUT: Duration = Duration::from_secs(45);
fn err(e: impl std::fmt::Display) -> String { e.to_string() }
fn sync(path: &Path) -> Result<()> { File::open(path).and_then(|f| f.sync_all()).map_err(err) }
fn nonce() -> Result<String> { let mut b = [0; 16]; getrandom::fill(&mut b).map_err(err)?; Ok(crate::toolkit::hex(&b)) }
fn bounded(path: &Path, max: u64) -> Result<Vec<u8>> {
    safe(path, false)?;
    let mut b = Vec::new(); OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)
        .map_err(err)?.take(max + 1).read_to_end(&mut b).map_err(err)?;
    if b.len() as u64 > max { return Err("file exceeds pilot bound".into()); } Ok(b)
}
fn bytes(path: &Path) -> Result<Bytes> {
    safe(path, false)?;
    prepare::digest(&mut OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).map_err(err)?, crate::update_download::MAX_ARCHIVE).map_err(err)
}
fn safe(path: &Path, directory: bool) -> Result<fs::Metadata> {
    let m = fs::symlink_metadata(path).map_err(err)?;
    if m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o077 != 0 ||
        (if directory { !m.is_dir() } else { !m.is_file() || m.nlink() != 1 }) {
        return Err("pilot requires private, owned directories and regular single-link files".into());
    }
    Ok(m)
}
fn ancestors(path: &Path) -> Result<()> {
    // The OS account and its primary group must be trusted. Refuse other
    // writable ancestors; root-owned sticky /tmp permits private test roots.
    for p in path.ancestors() {
        let m=fs::symlink_metadata(p).map_err(err)?;
        if !m.is_dir() || ![0,unsafe{libc::geteuid()}].contains(&m.uid()) ||
            (m.mode() & 0o002 != 0 || m.mode() & 0o020 != 0 &&
                !(m.uid()==unsafe{libc::geteuid()} && m.gid()==unsafe{libc::getegid()})) &&
                !(m.uid()==0 && m.mode() & 0o1000 != 0) {
            return Err("pilot path has an untrusted or writable ancestor".into());
        }
    }
    Ok(())
}
fn private(path: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().mode(0o700).create(path).map_err(err)?; sync(path.parent().ok_or("no parent")?)
}
fn write_new(path: &Path, data: &[u8]) -> Result<()> {
    let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(path).map_err(err)?;
    f.write_all(data).and_then(|_| f.sync_all()).map_err(err)?; sync(path.parent().ok_or("no parent")?)
}
fn cap(path: &Path) -> Result<Dir> { Dir::open_ambient_dir(path, cap_std::ambient_authority()).map_err(err) }
fn copied(from: &Path, to: &Path, expected: &Bytes, executable: bool) -> Result<()> {
    safe(from, false)?;
    let mut input = File::open(from).map_err(err)?;
    let mut output = OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(to).map_err(err)?;
    let began = Instant::now();
    if expected.size == 0 {
        // Empty lock/WAL files are valid mutable state, unlike release archives.
        if prepare::digest(&mut input,LIMIT).map_err(err)? != *expected { return Err("empty file changed".into()); }
    } else {
        crate::update_download::copy_verified(&mut input, &mut output, expected.size, &expected.sha256, &AtomicBool::new(false), &|| began.elapsed()).map_err(|e| format!("copy refused: {}", e.code))?;
    }
    output.set_permissions(fs::Permissions::from_mode(if executable { 0o700 } else { 0o600 })).and_then(|_| output.sync_all()).map_err(err)
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Enrollment { schema: u8, id: String, dev: u64, ino: u64, old: Bytes, config: Bytes, port: u16 }
struct Target { root: PathBuf, enrollment: Enrollment }
impl Target {
    fn load(path: &Path) -> Result<Self> {
        // No aliases: changing a pathname cannot silently select another install.
        if !path.is_absolute() || path.canonicalize().map_err(err)? != path { return Err("use the canonical absolute enrolled path".into()); }
        ancestors(path)?; safe(path.parent().ok_or("no target parent")?,true)?;
        let m = safe(path, true)?;
        let e: Enrollment = serde_json::from_slice(&bounded(&path.join("enrollment.json"), 4096)?).map_err(err)?;
        if e.schema != 1 || e.dev != m.dev() || e.ino != m.ino() || e.id.len() != 32 || !e.id.bytes().all(|b| b.is_ascii_hexdigit()) ||
            e.port == 0 || !e.old.valid() || !e.config.valid() { return Err("enrollment identity changed or invalid".into()); }
        Ok(Self { root: path.into(), enrollment: e })
    }
    fn identity(&self) -> Result<()> {
        let now = Self::load(&self.root)?;
        if serde_json::to_vec(&now.enrollment).map_err(err)? != serde_json::to_vec(&self.enrollment).map_err(err)? { return Err("enrollment changed".into()); } Ok(())
    }
    fn data(&self) -> PathBuf { self.root.join("data") }
    fn fixture(&self) -> Result<()> {
        self.identity()?; safe(&self.data(), true)?;
        if bytes(&self.data().join("config.json"))? != self.enrollment.config { return Err("pilot configuration changed; existing/custom layouts are unsupported".into()); }
        // This exact generated config has no sources, plugins, external paths,
        // PostgreSQL, autostart or write-capable anonymous network access.
        inventory(&self.data())?; Ok(())
    }
    fn recovery_locks(&self) -> Result<Vec<File>> {
        let mut locks=Vec::new();
        for name in ["data","failed-data"] {
            let folder=self.root.join(name);
            match folder.symlink_metadata() {
                Err(e) if e.kind()==std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(err(e)), Ok(_) => {}
            }
            safe(&folder,true)?;
            let path=folder.join("trunk-pro.sqlite.lock"); safe(&path,false)?;
            let lock=OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOFOLLOW).open(path).map_err(err)?;
            lock.try_lock().map_err(|_|"another recorder holds recovery data; no files were replaced".to_string())?;
            locks.push(lock);
        }
        if locks.is_empty() { return Err("no identified data tree remains; manual recovery required".into()); }
        Ok(locks)
    }
    fn db_lock(&self) -> Result<File> {
        let p = self.data().join("trunk-pro.sqlite.lock"); safe(&p, false)?;
        let f = OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOFOLLOW).open(p).map_err(err)?;
        f.try_lock().map_err(|_| "another recorder holds the enrolled store".to_string())?; Ok(f)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry { path: String, directory: bool, content: Option<Bytes> }
fn inventory(root: &Path) -> Result<Vec<Entry>> {
    fn walk(root: &Path, rel: &str, out: &mut Vec<Entry>, total: &mut u64) -> Result<()> {
        let directory=safe(&root.join(rel), true)?;
        if directory.mode() & 0o7777 != 0o700 { return Err("unsupported mutable-directory permissions".into()); }
        let mut names=Vec::new();
        for entry in fs::read_dir(root.join(rel)).map_err(err)? {
            if names.len()>=MAX_FILES { return Err("pilot directory exceeds entry bound".into()); }
            names.push(entry.map_err(err)?.file_name());
        }
        names.sort();
        for name in names {
            let name = name.to_str().ok_or("non-UTF8 pilot path")?;
            if name.is_empty() || name.len() > 200 || name.contains(['/', '\\']) || name == "." || name == ".." { return Err("invalid pilot path".into()); }
            let path = if rel.is_empty() { name.into() } else { format!("{rel}/{name}") };
            if path.len() > 1024 || path.split('/').count() > 8 || out.len() >= MAX_FILES { return Err("pilot inventory exceeds bound".into()); }
            let m = fs::symlink_metadata(root.join(&path)).map_err(err)?;
            let content = if m.is_dir() { None } else {
                safe(&root.join(&path), false)?;
                if m.mode() & 0o7777 != 0o600 { return Err("unsupported mutable-file permissions".into()); }
                *total = total.checked_add(m.len()).ok_or("size overflow")?;
                if *total > LIMIT { return Err("pilot data exceeds bound".into()); }
                Some(bytes(&root.join(&path))?)
            };
            out.push(Entry { path: path.clone(), directory: m.is_dir(), content });
            if m.is_dir() { walk(root, &path, out, total)?; }
        }
        Ok(())
    }
    let mut entries = Vec::new(); walk(root, "", &mut entries, &mut 0)?; Ok(entries)
}
fn clone_tree(from: &Path, to: &Path, entries: &[Entry]) -> Result<()> {
    private(to)?;
    for e in entries {
        let p = Path::new(&e.path);
        if p.is_absolute() || p.components().any(|c| !matches!(c, std::path::Component::Normal(_))) { return Err("invalid restore path".into()); }
        if e.directory { private(&to.join(p))?; }
        else { copied(&from.join(p), &to.join(p), e.content.as_ref().ok_or("missing file facts")?, false)?; }
    }
    for e in entries.iter().rev().filter(|e| e.directory) { sync(&to.join(&e.path))?; }
    sync(to)?;
    if inventory(from)? != entries || inventory(to)? != entries { return Err("data changed during snapshot".into()); } Ok(())
}
fn sqlite_health(data: &Path, id: &str) -> Result<()> {
    safe(&data.join("trunk-pro.sqlite"), false)?;
    let db = rusqlite::Connection::open_with_flags(data.join("trunk-pro.sqlite"), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(err)?;
    db.busy_timeout(Duration::from_secs(2)).map_err(err)?;
    let good: String = db.query_row("pragma quick_check", [], |r| r.get(0)).map_err(err)?;
    let schema: u32 = db.query_row("pragma user_version", [], |r| r.get(0)).map_err(err)?;
    let saved: String = db.query_row("select value from kept where kind='pilot' and key='target'", [], |r| r.get(0)).map_err(err)?;
    let calls: i64 = db.query_row("select count(*) from calls where path='pilot/fixture' and talkgroup=123", [], |r| r.get(0)).map_err(err)?;
    if good != "ok" || schema != 10 || saved != id || calls != 1 { return Err("SQLite fixture schema/integrity/record preservation failed".into()); } Ok(())
}
fn backup(target: &Target, op: &mut Operation) -> Result<()> {
    let _db = target.db_lock()?; target.fixture()?; sqlite_health(&target.data(), &target.enrollment.id)?;
    let folder = target.root.join(".trp-transaction/restore"); private(&folder)?;
    let entries = inventory(&target.data())?; clone_tree(&target.data(), &folder.join("data"), &entries)?;
    let manifest = serde_json::to_vec(&entries).map_err(err)?; write_new(&folder.join("manifest.json"), &manifest)?;
    sync(&folder)?; crate::update_transaction::linux::sync(op.directory()).map_err(|e| e.code.to_string())?;
    op.backup_record(bytes(&folder.join("manifest.json"))?).map_err(|e| e.code.to_string())
}
fn restore_manifest(target: &Target, op: &Operation) -> Result<Vec<Entry>> {
    if op.target() != Some(target.enrollment.id.as_str()) { return Err("operation belongs to another target".into()); }
    let folder = target.root.join(".trp-transaction/restore"); safe(&folder, true)?;
    if Some(&bytes(&folder.join("manifest.json"))?) != op.restore() { return Err("restore-point binding changed".into()); }
    let e: Vec<Entry> = serde_json::from_slice(&bounded(&folder.join("manifest.json"), 1 << 20)?).map_err(err)?;
    if inventory(&folder.join("data"))? != e { return Err("restore point changed".into()); }
    Ok(e)
}

/// Parent and child speak only over this inherited socket pair. No listener,
/// pathname request queue, arbitrary process command or remotely callable apply.
fn send(stream: &mut UnixStream, value: Value) -> Result<()> {
    let data = serde_json::to_vec(&value).map_err(err)?;
    if data.len() > 4096 { return Err("control frame too large".into()); }
    stream.write_all(&(data.len() as u32).to_be_bytes()).and_then(|_| stream.write_all(&data)).map_err(err)
}
fn receive(stream: &mut UnixStream) -> Result<Value> {
    let mut size = [0; 4]; stream.read_exact(&mut size).map_err(err)?; let size = u32::from_be_bytes(size) as usize;
    if size > 4096 { return Err("control frame too large".into()); }
    let mut b = vec![0; size]; stream.read_exact(&mut b).map_err(err)?; serde_json::from_slice(&b).map_err(err)
}
fn channel(stream: &UnixStream) -> Result<()> {
    let mut peer: libc::ucred = unsafe { std::mem::zeroed() }; let mut len = std::mem::size_of_val(&peer) as libc::socklen_t;
    if unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&mut peer as *mut libc::ucred).cast(), &mut len) } != 0 ||
        peer.uid != unsafe { libc::geteuid() } { return Err("control peer is not this OS user".into()); }
    stream.set_read_timeout(Some(TIMEOUT)).and_then(|_| stream.set_write_timeout(Some(TIMEOUT))).map_err(err)
}

pub(crate) struct RecorderChannel { stream: UnixStream, nonce: String, request: mpsc::Receiver<Result<()>> }
impl RecorderChannel {
    pub(crate) fn attach(ctx: &Arc<crate::runtime::Ctx>) -> Result<Option<Self>> {
        let Ok(fd) = std::env::var("TRP_PILOT_FD") else { return Ok(None) };
        let fd: i32 = fd.parse().map_err(err)?;
        if fd < 3 || unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 { return Err("invalid inherited control fd".into()); }
        // The OS descriptor was deliberately inherited by the controller.
        let mut stream = unsafe { UnixStream::from_raw_fd(fd) }; channel(&stream)?;
        let hello = receive(&mut stream)?;
        let root = hello["root"].as_str().ok_or("missing target")?;
        let target = Target::load(Path::new(root))?; target.fixture()?;
        let nonce = hello["nonce"].as_str().filter(|n| n.len() == 32).ok_or("missing operation nonce")?.to_string();
        if ctx.config_path != target.data().join("config.json") || bytes(&std::env::current_exe().map_err(err)?)? != target.enrollment.old { return Err("recorder does not match enrollment".into()); }
        ctx.update_pilot_ready()?;
        crate::update_pilot_network::restrict().map_err(err)?;
        send(&mut stream, json!({"nonce":nonce,"ready":true,"version":env!("CARGO_PKG_VERSION")}))?;
        let mut reader = stream.try_clone().map_err(err)?; let n = nonce.clone(); let c = ctx.clone();
        let (tx, request) = mpsc::channel();
        std::thread::Builder::new().name("pilot-drain".into()).spawn(move || {
            let result = receive(&mut reader).and_then(|v| {
                if v != json!({"nonce":n,"action":"drain"}) { return Err("stale or invalid operation".into()); }
                c.drain_update_pilot()
            });
            let _ = tx.send(result); c.quit.notify_one();
        }).map_err(err)?;
        Ok(Some(Self { stream, nonce, request }))
    }
    pub(crate) fn finish(mut self, ctx: &crate::runtime::Ctx) -> Result<()> {
        self.request.recv_timeout(Duration::from_secs(1)).map_err(err)??;
        ctx.update_pilot_ready()?;
        // Save failures in the normal UI can be nonfatal. A pilot drain cannot
        // acknowledge them as durable: save and read back the exact config.
        ctx.config.lock().map_err(err)?.save(&ctx.config_path).map_err(err)?;
        ctx.db.confirm_persistence()?;
        send(&mut self.stream, json!({"nonce":self.nonce,"drained":true}))
    }
}

struct Process { child: Child, stream: Option<UnixStream>, nonce: String }
impl Drop for Process {
    fn drop(&mut self) { let _ = self.child.kill(); let _ = self.child.wait(); }
}
impl Process {
    fn start(target: &Target, op: &Operation, controlled: bool) -> Result<Self> {
        target.fixture()?;
        let expected = if controlled { &target.enrollment.old } else { &op.binding().executable };
        if bytes(&target.root.join("trunk-pro"))? != *expected || controlled && op.old() != expected {
            return Err("executable does not match the enrolled transaction".into());
        }
        elf(&mut File::open(target.root.join("trunk-pro")).map_err(err)?)?;
        let log_path=target.root.join("recorder.log");
        if log_path.symlink_metadata().is_ok() { safe(&log_path,false)?; }
        let log = OpenOptions::new().append(true).create(true).mode(0o600).custom_flags(libc::O_NOFOLLOW|libc::O_NONBLOCK).open(&log_path).map_err(err)?;
        if !log.metadata().map_err(err)?.is_file() { return Err("recorder log is not a regular file".into()); }
        let mut cmd = Command::new(target.root.join("trunk-pro"));
        cmd.args(["serve", "--no-open", "--config"]).arg(target.data().join("config.json"))
            .current_dir(&target.root).env_remove("TRP_PILOT_FD").stdin(Stdio::null()).stdout(Stdio::from(log.try_clone().map_err(err)?)).stderr(Stdio::from(log));
        let pair = if controlled { Some(UnixStream::pair().map_err(err)?) } else { None };
        let inherited = pair.as_ref().map(|(_, child)| child.as_raw_fd());
        if let Some(fd) = inherited { cmd.env("TRP_PILOT_FD", fd.to_string()); }
        let lease = op.lease_fd(); let parent = std::process::id();
        // Only async-signal-safe operations in the post-fork child. The inherited
        // lease prevents a new controller racing a still-exiting orphan. Death
        // of this controller kills the recorder; recovery always restores data.
        unsafe { cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 || libc::getppid() as u32 != parent { return Err(std::io::Error::other("controller exited")); }
            for fd in [Some(lease), inherited].into_iter().flatten() {
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 { return Err(std::io::Error::last_os_error()); }
            }
            crate::update_pilot_network::restrict()?;
            Ok(())
        }); }
        let nonce = nonce()?;
        let child = cmd.spawn().map_err(err)?;
        let mut process = Self { child, stream: pair.map(|(s, _)| s), nonce };
        if let Some(s) = &mut process.stream {
            channel(s)?; send(s, json!({"root":target.root,"nonce":process.nonce}))?;
            let v = receive(s)?;
            if v["nonce"] != process.nonce || v["ready"] != true || v["version"] != env!("CARGO_PKG_VERSION") { return Err("recorder readiness acknowledgement failed".into()); }
        }
        Ok(process)
    }
    fn wait(&mut self) -> Result<()> {
        let began = Instant::now();
        loop {
            if let Some(s) = self.child.try_wait().map_err(err)? { return if s.success() { Ok(()) } else { Err(format!("recorder exited {s}")) }; }
            if began.elapsed() >= TIMEOUT { return Err("recorder exit deadline exceeded".into()); }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    fn drain(mut self) -> Result<()> {
        let s = self.stream.as_mut().ok_or("target has no positive drain protocol")?;
        send(s, json!({"nonce":self.nonce,"action":"drain"}))?;
        if receive(s)? != json!({"nonce":self.nonce,"drained":true}) { return Err("persistence acknowledgement refused".into()); }
        self.wait()
    }
    fn stop(mut self) -> Result<()> {
        // This is our unreaped child, never a PID recovered from a file. The
        // official release has no experimental drain protocol; it is only the
        // target of this one-shot proof, not eligible for another pilot apply.
        if unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) } != 0 { return Err("could not stop candidate".into()); }
        self.wait()
    }
    fn owns_listener(&self, port: u16) -> Result<bool> {
        let sockets = fs::read_dir(format!("/proc/{}/fd",self.child.id())).map_err(err)?
            .filter_map(|e| e.ok()).filter_map(|e| fs::read_link(e.path()).ok())
            .filter_map(|p| p.to_str().and_then(|s|s.strip_prefix("socket:[").and_then(|s|s.strip_suffix(']'))).map(str::to_string))
            .collect::<std::collections::BTreeSet<_>>();
        let tcp=fs::read_to_string(format!("/proc/{}/net/tcp",self.child.id())).map_err(err)?;
        Ok(tcp.lines().skip(1).any(|l| { let f=l.split_whitespace().collect::<Vec<_>>();
            f.len()>9 && f[1]==format!("0100007F:{port:04X}") && f[3]=="0A" && sockets.contains(f[9]) }))
    }
    fn health(&mut self, target: &Target, expected: &Bytes, version: &str) -> Result<()> {
        let began = Instant::now();
        let agent: ureq::Agent = ureq::Agent::config_builder().proxy(None).max_redirects(0).timeout_global(Some(Duration::from_secs(2))).build().into();
        loop {
            if self.child.try_wait().map_err(err)?.is_some() { return Err("candidate exited before readiness".into()); }
            let exe = PathBuf::from(format!("/proc/{}/exe", self.child.id()));
            // Compare device/inode, not the spelling of a PID or version alone.
            let running = fs::metadata(&exe).map_err(err)?; let installed = fs::metadata(target.root.join("trunk-pro")).map_err(err)?;
            if (running.dev(), running.ino()) != (installed.dev(), installed.ino()) || bytes(&target.root.join("trunk-pro"))? != *expected { return Err("running executable identity changed".into()); }
            let get = |path: &str| -> Result<Value> {
                let mut r = agent.get(format!("http://127.0.0.1:{}{path}", target.enrollment.port)).call().map_err(err)?;
                let mut b = Vec::new(); r.body_mut().as_reader().take(65537).read_to_end(&mut b).map_err(err)?;
                if b.len() > 65536 { return Err("health response exceeds bound".into()); } serde_json::from_slice(&b).map_err(err)
            };
            if self.owns_listener(target.enrollment.port)? {
            if let (Ok(v), Ok(s), Ok(c), Ok(p)) = (get("/api/version"), get("/api/v1/storage"), get("/api/v1/calls?limit=1"), get("/api/v1/problems")) {
                if v["version"] == version && s["backend"] == "sqlite" && s["schemaVersion"] == 10 && c.get("error").is_none_or(Value::is_null) &&
                    store_ready(&p) && began.elapsed()>=Duration::from_secs(3) {
                    sqlite_health(&target.data(), &target.enrollment.id)?; target.fixture()?; return Ok(());
                }
            }
            }
            if began.elapsed() >= TIMEOUT { return Err("version/recorder/store health deadline exceeded".into()); }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn store_ready(value: &Value) -> bool {
    let Ok(problems)=serde_json::from_value::<Vec<trunk_recorder_plugin::Problem>>(value["problems"].clone()) else { return false };
    problems.iter().all(|p| !matches!(p.about,trunk_recorder_plugin::About::Store|trunk_recorder_plugin::About::Other))
}
fn elf(reader: &mut dyn Read) -> Result<()> {
    let mut h = [0;64]; reader.read_exact(&mut h).map_err(err)?;
    if &h[..7] != b"\x7fELF\x02\x01\x01" || ![2,3].contains(&u16::from_le_bytes([h[16],h[17]])) ||
        u16::from_le_bytes([h[18],h[19]]) != 62 { return Err("candidate is not a supported Linux x86_64 ELF executable".into()); } Ok(())
}
fn enroll(root: &Path, port: u16) -> Result<Value> {
    if unsafe { libc::geteuid() } == 0 || port == 0 { return Err("pilot requires an unprivileged user and explicit port".into()); }
    let parent = root.parent().ok_or("no parent")?; ancestors(parent)?; safe(parent, true)?;
    if parent.canonicalize().map_err(err)? != parent { return Err("use a canonical private parent".into()); }
    private(root)?; private(&root.join("data"))?; private(&root.join("data/calls"))?;
    let id = nonce()?;
    let cfg = json!({"sources":[],"systems":[],"conventional":[],"plugins":{},
        "recording":{"captureDir":root.join("data/calls")},
        "server":{"bind":"127.0.0.1","port":port,"autoStart":false,"advertise":false,
            "auth":{"enabled":true,"anonymous":"listen","users":{"pilot-disabled-admin":{"access":"control","token":{"hash":nonce()? + &nonce()?,"created":1}}}}},
        "storage":{"backend":"sqlite","retentionDays":0},"monitor":{"networkChecks":false,"checkUpdates":false},
        "log":{"file":false,"syslog":false}});
    // Save through Config once so the child's positive save uses the same form.
    let mut cfg = crate::config::Config::from_value(cfg).map_err(err)?;
    // The generated stored call owns system id1; freeze its normal startup
    // floor before binding the config hash, rather than accepting later drift.
    cfg.keep_ids_from(2);
    cfg.save(&root.join("data/config.json")).map_err(err)?;
    fs::set_permissions(root.join("data/config.json"), fs::Permissions::from_mode(0o600)).map_err(err)?;
    let source = std::env::current_exe().map_err(err)?;
    // The invoked feature binary is an explicit enrollment source, never a path
    // accepted from a remote request or diagnostic JSON.
    let old = prepare::digest(&mut File::open(&source).map_err(err)?, crate::update_download::MAX_ARCHIVE).map_err(err)?;
    let mut input = File::open(source).map_err(err)?;
    let mut dest = OpenOptions::new().write(true).create_new(true).mode(0o700).open(root.join("trunk-pro")).map_err(err)?;
    let began = Instant::now(); crate::update_download::copy_verified(&mut input, &mut dest, old.size, &old.sha256, &AtomicBool::new(false), &|| began.elapsed()).map_err(|e| e.code.to_string())?; dest.sync_all().map_err(err)?;
    crate::db::pilot_fixture(&root.join("data/trunk-pro.sqlite"), &id)?;
    let m = safe(root, true)?;
    let e = Enrollment { schema:1,id,dev:m.dev(),ino:m.ino(),old,config:bytes(&root.join("data/config.json"))?,port };
    write_new(&root.join("enrollment.json"), &serde_json::to_vec(&e).map_err(err)?)?; sync(root)?;
    Ok(json!({"enrolled":e.id,"root":root,"version":env!("CARGO_PKG_VERSION"),"idleFixtureOnly":true,"installed":false}))
}

fn restore_files(target: &Target, op: &mut Operation) -> Result<()> {
    target.identity()?;
    // Refuse an independently launched writer before renaming its live data.
    // Retain these inode locks through all filesystem restoration steps.
    let _locks=target.recovery_locks()?;
    let entries = restore_manifest(target, op)?;
    if op.phase() == Phase::Healthy || ![Recovery::Ready,Recovery::FinishSwitch,Recovery::CheckCandidate,Recovery::FinishRestore,Recovery::Restored].contains(&op.recovery()) { return Err("ambiguous/complete operation; preserve evidence for manual review".into()); }
    if ![Phase::RestoreIntent,Phase::DataRestored,Phase::Restored,Phase::Recovered].contains(&op.phase()) { op.record(Phase::RestoreIntent).map_err(|e| e.code.to_string())?; }
    if op.phase() == Phase::RestoreIntent && target.root.join("failed-data").exists() &&
        !target.root.join("restore-work").exists() && target.data().exists() && inventory(&target.data())? == entries {
        // Crash after the data rename but before its durable acknowledgement.
        sync(&target.root)?; op.record(Phase::DataRestored).map_err(|e| e.code.to_string())?;
    }
    if op.phase() == Phase::RestoreIntent {
        let work = target.root.join("restore-work"); let failed = target.root.join("failed-data");
        if !work.exists() { clone_tree(&target.root.join(".trp-transaction/restore/data"), &work, &entries)?; }
        if inventory(&work)? != entries { return Err("incomplete restore work; preserve for manual recovery".into()); }
        if target.data().exists() {
            if failed.exists() { return Err("ambiguous restore directories".into()); }
            safe(&target.data(), true)?; fs::rename(target.data(), &failed).map_err(err)?; sync(&target.root)?;
        }
        fs::rename(&work, target.data()).map_err(err)?; sync(&target.root)?;
        op.record(Phase::DataRestored).map_err(|e| e.code.to_string())?;
    }
    if op.phase() == Phase::DataRestored {
        if inventory(&target.data())? != entries { return Err("restored data differs".into()); }
        op.replace(true).map_err(|e| e.code.to_string())?; op.record(Phase::Restored).map_err(|e| e.code.to_string())?;
    }
    Ok(())
}
fn recover(target: &Target, op: &mut Operation) -> Result<()> {
    restore_files(target, op)?;
    if op.phase() == Phase::Restored {
        let mut old = Process::start(target, op, true)?;
        old.health(target, op.old(), env!("CARGO_PKG_VERSION"))?; old.drain()?;
        sqlite_health(&target.data(), &target.enrollment.id)?;
        op.record(Phase::Recovered).map_err(|e| e.code.to_string())?;
    }
    Ok(())
}
fn apply(target: &Target, version: &str, archive: &Path, fail: Option<&str>) -> Result<Value> {
    let v = semver::Version::parse(version.strip_prefix('v').unwrap_or(version)).map_err(err)?;
    if !v.pre.is_empty() || !v.cmp_precedence(&semver::Version::parse(env!("CARGO_PKG_VERSION")).map_err(err)?).is_gt() { return Err("pilot requires a newer stable release".into()); }
    target.fixture()?;
    if bytes(&target.root.join("trunk-pro"))? != target.enrollment.old { return Err("baseline identity differs; official targets cannot repeat this experimental protocol".into()); }
    let plan = crate::update_plan::for_pilot(&v);
    if plan.exit_code != 0 || plan.package.is_none() { return Err(format!("fresh canonical package plan refused (exit {})", plan.exit_code)); }
    let prepared = prepare::linux(&plan, archive, &target.root, &AtomicBool::new(false)).map_err(|e| e.code.to_string())?;
    if prepared.binding.package != "linux-x86_64" { return Err("pilot supports Linux x86_64 only".into()); }
    elf(&mut prepared.executable().map_err(err)?)?;
    let mut op = Operation::bound(cap(&target.root)?, &prepared, Some(target.enrollment.id.clone())).map_err(|e| e.code.to_string())?;
    if op.old() != &target.enrollment.old { return Err("baseline changed during preparation".into()); }
    let old = Process::start(target, &op, true)?;
    if fail == Some("drain") { return Err("injected drain refusal; no replacement".into()); }
    old.drain()?; target.fixture()?;
    op.record(Phase::Drained).map_err(|e| e.code.to_string())?;
    if fail == Some("backup") { return Err("injected backup refusal; no replacement".into()); }
    backup(target, &mut op)?;
    let install = (|| -> Result<()> {
        target.fixture()?; restore_manifest(target, &op)?;
        let began=Instant::now();
        let retry=plan.source.as_ref().ok_or("missing canonical source")?.revalidate(&crate::store::get_metadata_response,&||began.elapsed(),&crate::clock::unix_s).map_err(|e|e.code.to_string())?;
        if retry.is_some_and(|t|t>crate::clock::unix_s()) { return Err("canonical source quota exhausted; retry later".into()); }
        op.record(Phase::SwitchIntent).map_err(|e| e.code.to_string())?;
        op.replace(false).map_err(|e| e.code.to_string())?;
        if fail == Some("crash") { std::process::exit(99); }
        op.record(Phase::Switched).map_err(|e| e.code.to_string())?;
        if fail == Some("switch") { return Err("injected replacement/start failure".into()); }
        let mut candidate = Process::start(target, &op, false)?;
        candidate.health(target, &op.binding().executable, &v.to_string())?;
        if fail == Some("child-crash") { std::process::exit(99); }
        if fail == Some("health") { return Err("injected health failure".into()); }
        candidate.stop()?;
        sqlite_health(&target.data(), &target.enrollment.id)?; target.fixture()?;
        op.record(Phase::Healthy).map_err(|e| e.code.to_string())?;
        Ok(())
    })();
    if let Err(failure) = install {
        let restored = recover(target, &mut op);
        return Err(format!("{failure}; recovery: {}", restored.map(|_| "old binary and matching fixture data restored; old recorder passed readiness".into()).unwrap_or_else(|e| format!("MANUAL: {e}"))));
    }
    Ok(json!({"installed":true,"version":v.to_string(),"target":target.enrollment.id,"package":op.binding(),"phase":"healthy",
        "recorderAndStoreReady":true,"recorderStoppedAfterProof":true,"experimentalUpdaterPresentInOfficialTarget":false}))
}

pub(crate) fn cli(a: &crate::Args) {
    // This command only creates synthetic private state; no caller secrets.
    unsafe { libc::umask(0o077); }
    let run = || -> Result<Value> {
        if a.positional.len() != 2 || a.positional[0] != "pilot" || a.opts.iter().any(|(k,v)| !["root","port","version","archive","fail-after","json"].contains(&k.as_str()) || v.len()!=1) { return Err("usage: update pilot init|apply|recover|status --root ABSOLUTE_PRIVATE_PATH [--port PORT] [--version VERSION --archive ARCHIVE] [--fail-after drain|backup|switch|health|crash|child-crash]".into()); }
        let allowed: &[&str] = match a.positional[1].as_str() {
            "init" => &["root","port","json"], "apply" => &["root","version","archive","fail-after","json"],
            "status" | "recover" => &["root","json"], _ => return Err("unknown pilot action".into()),
        };
        if a.opts.keys().any(|k| !allowed.contains(&k.as_str())) || a.get("json").is_some_and(|v| !["0","1"].contains(&v)) { return Err("invalid options for pilot action".into()); }
        let root = Path::new(a.get("root").filter(|r| *r != "1").ok_or("explicit --root required")?);
        match a.positional[1].as_str() {
            "init" => enroll(root, a.get("port").ok_or("explicit --port required")?.parse().map_err(err)?),
            "apply" => {
                let failure=a.get("fail-after"); if failure.is_some_and(|s| !["drain","backup","switch","health","crash","child-crash"].contains(&s)) { return Err("unknown fault point".into()); }
                apply(&Target::load(root)?, a.get("version").ok_or("explicit --version required")?, Path::new(a.get("archive").ok_or("explicit --archive required")?), failure)
            }
            "recover" | "status" => {
                let target = Target::load(root)?;
                if a.positional[1] == "status" && !root.join(".trp-transaction").exists() {
                    target.fixture()?;
                    return Ok(json!({"target":target.enrollment.id,"phase":"enrolled","binary":bytes(&root.join("trunk-pro"))?,"installed":false}));
                }
                let mut op = Operation::resume(cap(root)?).map_err(|e| e.code.to_string())?;
                if op.target()!=Some(target.enrollment.id.as_str()) { return Err("operation target does not match enrollment".into()); }
                if a.positional[1] == "recover" { recover(&target, &mut op)?; }
                Ok(json!({"target":target.enrollment.id,"phase":format!("{:?}",op.phase()),"recovery":format!("{:?}",op.recovery()),"binary":bytes(&root.join("trunk-pro"))?,"noRecorderLeftRunningByThisCommand":true}))
            }
            _ => Err("unknown pilot action".into()),
        }
    };
    match run() { Ok(value) => println!("{}",serde_json::to_string_pretty(&value).unwrap()), Err(e) => { println!("{}",json!({"pilotError":e,"success":false})); std::process::exit(1); } }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn temp(name: &str) -> crate::db::TestDir {
        let t=crate::db::TestDir::new(name); fs::set_permissions(&*t,fs::Permissions::from_mode(0o700)).unwrap(); t
    }
    fn private_files(path: &Path) {
        for e in fs::read_dir(path).unwrap() { let p=e.unwrap().path(); if p.is_dir() { private_files(&p); } else { fs::set_permissions(p,fs::Permissions::from_mode(0o600)).unwrap(); } }
    }
    #[test]
    fn recovery_restores_matching_data_before_the_old_binary_and_replays() {
        let t=temp("pilot-data-recovery"); let root=t.join("enrolled"); private(&root).unwrap(); private(&root.join("data")).unwrap();
        write_new(&root.join("trunk-pro"),b"previous binary").unwrap(); write_new(&root.join("data/config.json"),b"fixture config").unwrap();
        crate::db::pilot_fixture(&root.join("data/trunk-pro.sqlite"),"0123456789abcdef0123456789abcdef").unwrap(); private_files(&root.join("data"));
        let m=fs::metadata(&root).unwrap();
        let enrollment=Enrollment{schema:1,id:"0123456789abcdef0123456789abcdef".into(),dev:m.dev(),ino:m.ino(),old:bytes(&root.join("trunk-pro")).unwrap(),config:bytes(&root.join("data/config.json")).unwrap(),port:48421};
        write_new(&root.join("enrollment.json"),&serde_json::to_vec(&enrollment).unwrap()).unwrap();
        let target=Target::load(&root).unwrap(); let candidate=crate::update_prepare::tests::prepared(&root);
        let mut op=Operation::bound(cap(&root).unwrap(),&candidate,Some(target.enrollment.id.clone())).unwrap();
        op.record(Phase::Drained).unwrap(); backup(&target,&mut op).unwrap();
        op.record(Phase::SwitchIntent).unwrap(); op.replace(false).unwrap(); op.record(Phase::Switched).unwrap();
        fs::write(root.join("data/config.json"),b"failed migration").unwrap();
        let db=rusqlite::Connection::open(root.join("data/trunk-pro.sqlite")).unwrap(); db.execute_batch("delete from kept; pragma user_version=999").unwrap(); drop(db);
        drop(op); let mut op=Operation::resume(cap(&root).unwrap()).unwrap();
        let busy=File::options().read(true).write(true).open(root.join("data/trunk-pro.sqlite.lock")).unwrap(); busy.try_lock().unwrap();
        assert!(restore_files(&target,&mut op).unwrap_err().contains("another recorder"));
        assert_eq!(op.phase(),Phase::Switched); assert_ne!(bytes(&root.join("trunk-pro")).unwrap(),target.enrollment.old);
        assert_eq!(fs::read(root.join("data/config.json")).unwrap(),b"failed migration");
        drop(busy);
        restore_files(&target,&mut op).unwrap(); assert_eq!(op.phase(),Phase::Restored);
        assert_eq!(bytes(&root.join("trunk-pro")).unwrap(),target.enrollment.old);
        let snapshot=inventory(&root.join(".trp-transaction/restore/data")).unwrap(); assert_eq!(inventory(&target.data()).unwrap(),snapshot);
        sqlite_health(&target.data(),&target.enrollment.id).unwrap(); target.fixture().unwrap();
        // A second filesystem reconciliation neither starts a synthetic binary
        // nor replaces already restored fixture state.
        restore_files(&target,&mut op).unwrap(); assert_eq!(op.phase(),Phase::Restored);
        fs::write(root.join(".trp-transaction/restore/manifest.json"),b"tampered").unwrap(); assert!(restore_files(&target,&mut op).is_err());
    }
    #[test]
    fn full_snapshot_keeps_uncheckpointed_wal_and_nested_state() {
        let t=temp("pilot-wal"); let source=t.join("source"); private(&source).unwrap();
        let db=rusqlite::Connection::open(source.join("trunk-pro.sqlite")).unwrap();
        db.execute_batch("pragma journal_mode=wal; pragma wal_autocheckpoint=0; create table kept(kind text,key text,value text); pragma user_version=10; insert into kept values('pilot','target','identity'); create table calls(path text,talkgroup integer); insert into calls values('pilot/fixture',123);").unwrap();
        private(&source.join("nested")).unwrap(); write_new(&source.join("nested/config"),b"configuration").unwrap(); private_files(&source);
        assert!(source.join("trunk-pro.sqlite-wal").metadata().unwrap().len()>32);
        let entries=inventory(&source).unwrap(); clone_tree(&source,&t.join("snapshot"),&entries).unwrap();
        // SQLite must consume the snapshot's own WAL, not the live source file.
        drop(db); fs::rename(&source,t.join("unavailable-source")).unwrap();
        sqlite_health(&t.join("snapshot"),"identity").unwrap();
        assert_eq!(bounded(&t.join("snapshot/nested/config"),100).unwrap(),b"configuration");
    }
    #[test]
    fn inventory_refuses_links_special_files_public_modes_and_size() {
        let t=temp("pilot-files"); write_new(&t.join("file"),b"state").unwrap();
        std::os::unix::fs::symlink("file",t.join("alias")).unwrap(); assert!(inventory(&t).is_err()); fs::remove_file(t.join("alias")).unwrap();
        fs::hard_link(t.join("file"),t.join("alias")).unwrap(); assert!(inventory(&t).is_err()); fs::remove_file(t.join("alias")).unwrap();
        fs::set_permissions(t.join("file"),fs::Permissions::from_mode(0o644)).unwrap(); assert!(inventory(&t).is_err());
        fs::set_permissions(t.join("file"),fs::Permissions::from_mode(0o600)).unwrap();
        let name=std::ffi::CString::new(t.join("fifo").as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe{libc::mkfifo(name.as_ptr(),0o600)},0); assert!(inventory(&t).is_err()); fs::remove_file(t.join("fifo")).unwrap();
        File::options().write(true).open(t.join("file")).unwrap().set_len(LIMIT+1).unwrap(); assert!(inventory(&t).is_err());
    }
    #[test]
    fn changed_snapshot_and_unbound_restore_never_become_authority() {
        let t=temp("pilot-snapshot-change"); let source=t.join("data"); private(&source).unwrap(); write_new(&source.join("config"),b"one").unwrap();
        let e=inventory(&source).unwrap(); fs::write(source.join("config"),b"two").unwrap();
        assert!(clone_tree(&source,&t.join("copy"),&e).is_err());
        let unknown=t.join("not-enrolled"); private(&unknown).unwrap(); assert!(Target::load(&unknown).is_err());
        let m=fs::metadata(&unknown).unwrap(); let digest=bytes(&source.join("config")).unwrap();
        let enrollment=Enrollment{schema:1,id:"0123456789abcdef0123456789abcdef".into(),dev:m.dev(),ino:m.ino(),old:digest.clone(),config:digest,port:48421};
        let record=serde_json::to_vec(&enrollment).unwrap(); write_new(&unknown.join("enrollment.json"),&record).unwrap();
        let selected=Target::load(&unknown).unwrap(); fs::rename(&unknown,t.join("original-target")).unwrap(); private(&unknown).unwrap();
        write_new(&unknown.join("enrollment.json"),&record).unwrap(); assert!(Target::load(&unknown).is_err()); assert!(selected.identity().is_err());
        let mut value=serde_json::to_value(enrollment).unwrap(); let current=fs::metadata(&unknown).unwrap();
        value["dev"]=json!(current.dev()); value["ino"]=json!(current.ino());
        fs::write(unknown.join("enrollment.json"),serde_json::to_vec(&value).unwrap()).unwrap(); assert!(Target::load(&unknown).is_ok());
        value["pid"]=json!(std::process::id());
        fs::write(unknown.join("enrollment.json"),serde_json::to_vec(&value).unwrap()).unwrap(); assert!(Target::load(&unknown).is_err());
    }
    #[test]
    fn local_frames_are_bounded_and_elf_scripts_are_refused() {
        assert!(store_ready(&json!({"problems":[]})));
        assert!(!store_ready(&json!({"problems":["malformed"]})));
        let problem=trunk_recorder_plugin::Problem{about:trunk_recorder_plugin::About::Store,level:trunk_recorder_plugin::Level::Error,
            what:trunk_recorder_plugin::What::WriterStopped,since:0.0};
        assert!(!store_ready(&json!({"problems":[problem]})));
        let (mut a,mut b)=UnixStream::pair().unwrap(); channel(&a).unwrap(); channel(&b).unwrap();
        send(&mut a,json!({"nonce":"one","action":"drain"})).unwrap();
        assert_ne!(receive(&mut b).unwrap(),json!({"nonce":"two","action":"drain"}));
        a.write_all(&4097u32.to_be_bytes()).unwrap(); assert!(receive(&mut b).is_err());
        assert!(elf(&mut &b"#!/bin/sh\necho not an executable"[..]).is_err());
        let mut h=[0;64]; h[..7].copy_from_slice(b"\x7fELF\x02\x01\x01"); h[16]=3;h[18]=62;
        assert!(elf(&mut &h[..]).is_ok()); h[18]=183;assert!(elf(&mut &h[..]).is_err());
    }
    #[test]
    fn positive_drain_refuses_disabled_or_failed_store() {
        let t=temp("pilot-drain-store");
        let mut config=crate::config::Config::default(); config.sources.clear();
        let ctx=crate::protocol_tests::ctx_with(config,&t, |_| crate::db::Db::failed("injected writer failure"));
        assert!(ctx.update_pilot_ready().unwrap_err().contains("store")); assert!(ctx.drain_update_pilot().unwrap_err().contains("store"));

    }
}
