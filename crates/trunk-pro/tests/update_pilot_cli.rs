//! Real enrolled binary + inherited socket protocol, isolated generated SQLite
//! state. No release/network download; these do not count as a version upgrade.
#![cfg(all(target_os="linux", target_arch="x86_64"))]
use std::fs;
use std::io::{Read,Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child,Command,Stdio};
use std::time::Duration;
use serde_json::{Value,json};
struct Fixture { base:PathBuf, root:PathBuf }
impl Fixture {
    fn new(name:&str)->Self {
        let base=std::env::temp_dir().join(format!("trp-pilot-cli-{}-{name}",std::process::id())); fs::create_dir(&base).unwrap();
        fs::set_permissions(&base,fs::Permissions::from_mode(0o700)).unwrap(); let root=base.join("target");
        let listener=std::net::TcpListener::bind("127.0.0.1:0").unwrap(); let port=listener.local_addr().unwrap().port(); drop(listener);
        let out=Command::new(env!("CARGO_BIN_EXE_trunk-pro")).args(["update","pilot","init","--root"]).arg(&root).args(["--port",&port.to_string()]).output().unwrap();
        assert!(out.status.success(),"{}",String::from_utf8_lossy(&out.stdout));
        Self{base,root}
    }
    fn child(&self)->(Running,UnixStream) {
        let (parent,child)=UnixStream::pair().unwrap(); parent.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let fd=child.as_raw_fd(); let mut cmd=Command::new(self.root.join("trunk-pro"));
        cmd.args(["serve","--no-open","--config"]).arg(self.root.join("data/config.json")).env("TRP_PILOT_FD",fd.to_string()).stdout(Stdio::null()).stderr(Stdio::null());
        unsafe{cmd.pre_exec(move||{libc::umask(0o077);if libc::fcntl(fd,libc::F_SETFD,0)<0{return Err(std::io::Error::last_os_error())}Ok(())});}
        let process=Running(cmd.spawn().unwrap()); drop(child); (process,parent)
    }
}
impl Drop for Fixture {fn drop(&mut self){let _=fs::set_permissions(self.root.join("data"),fs::Permissions::from_mode(0o700));let _=fs::remove_dir_all(&self.base);}}
struct Running(Child);
impl Drop for Running {fn drop(&mut self){let _=self.0.kill();let _=self.0.wait();}}
fn send(s:&mut UnixStream,v:Value){let b=serde_json::to_vec(&v).unwrap();s.write_all(&(b.len() as u32).to_be_bytes()).unwrap();s.write_all(&b).unwrap();}
fn recv(s:&mut UnixStream)->std::io::Result<Value>{let mut n=[0;4];s.read_exact(&mut n)?;let n=u32::from_be_bytes(n)as usize;assert!(n<=4096);let mut b=vec![0;n];s.read_exact(&mut b)?;Ok(serde_json::from_slice(&b).unwrap())}
fn ready(f:&Fixture,s:&mut UnixStream){send(s,json!({"root":f.root,"nonce":"0123456789abcdef0123456789abcdef"}));assert_eq!(recv(s).unwrap()["ready"],true);}
fn drain(s:&mut UnixStream,n:&str){send(s,json!({"nonce":n,"action":"drain"}));}
fn wait(child:&mut Child)->std::process::ExitStatus {let start=std::time::Instant::now();loop{if let Some(s)=child.try_wait().unwrap(){return s}assert!(start.elapsed()<Duration::from_secs(25),"child did not stop");std::thread::sleep(Duration::from_millis(50));}}
#[test]
fn real_idle_recorder_acknowledges_config_and_store_before_exit(){
    let f=Fixture::new("drain");let before=fs::read(f.root.join("data/config.json")).unwrap();let (mut c,mut s)=f.child();ready(&f,&mut s);
    drain(&mut s,"0123456789abcdef0123456789abcdef");assert_eq!(recv(&mut s).unwrap()["drained"],true);assert!(wait(&mut c.0).success());
    assert_eq!(fs::read(f.root.join("data/config.json")).unwrap(),before);
    let db=rusqlite::Connection::open(f.root.join("data/trunk-pro.sqlite")).unwrap();let kept:i64=db.query_row("select count(*) from kept where kind='pilot'",[],|r|r.get(0)).unwrap();assert_eq!(kept,1);
}
#[test]
fn stale_nonce_and_failed_config_save_never_acknowledge_persistence(){
    for failed_save in [false,true]{let f=Fixture::new(if failed_save{"save-fail"}else{"nonce"});let (mut c,mut s)=f.child();ready(&f,&mut s);
        if failed_save{fs::set_permissions(f.root.join("data"),fs::Permissions::from_mode(0o500)).unwrap();}
        drain(&mut s,if failed_save{"0123456789abcdef0123456789abcdef"}else{"fedcba9876543210fedcba9876543210"});assert!(recv(&mut s).is_err());assert!(!wait(&mut c.0).success());
    }
}
#[test]
fn disabled_database_and_changed_config_refuse_readiness(){
    for bad_config in [false,true]{let f=Fixture::new(if bad_config{"config-change"}else{"locked-store"});
        let lock=fs::OpenOptions::new().write(true).open(f.root.join("data/trunk-pro.sqlite.lock")).unwrap();
        if bad_config{let p=f.root.join("data/config.json");let mut v:Value=serde_json::from_slice(&fs::read(&p).unwrap()).unwrap();v["server"]["autoStart"]=json!(true);fs::write(p,serde_json::to_vec(&v).unwrap()).unwrap();}else{lock.try_lock().unwrap();}
        let (mut c,mut s)=f.child();send(&mut s,json!({"root":f.root,"nonce":"0123456789abcdef0123456789abcdef"}));assert!(recv(&mut s).is_err());assert!(!wait(&mut c.0).success());
    }
}
#[test]
fn invalid_arguments_and_existing_install_are_never_adopted(){
    let f=Fixture::new("arguments");let cfg=fs::read(f.root.join("data/config.json")).unwrap();
    for args in [vec!["init","--port","48421"],vec!["status","--url","https://invalid.example"],vec!["apply","--version","0.7.2","--archive","/missing","--fail-after","unknown"]]{
        let out=Command::new(env!("CARGO_BIN_EXE_trunk-pro")).args(["update","pilot"]).args(args).arg("--root").arg(&f.root).output().unwrap();assert!(!out.status.success());
    }
    assert_eq!(fs::read(f.root.join("data/config.json")).unwrap(),cfg);
}
