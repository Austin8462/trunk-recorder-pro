//! Pilot child network restriction, Linux x86_64 only. Not a hostile-code
//! sandbox: this merely prevents the real app's DNS/mDNS/outbound probes in a
//! synthetic fixture while retaining its loopback listener and inherited IPC.
//! Kernel ABI: seccomp_data { nr@0, arch@4, args@16 }, little-endian x86_64.
//! https://docs.kernel.org/userspace-api/seccomp_filter.html
#![cfg(all(target_os="linux",target_arch="x86_64"))]

pub(crate) fn restrict() -> std::io::Result<()> {
    const LD:u16=0x20; const JEQ:u16=0x15; const JSET:u16=0x45; const AND:u16=0x54; const RET:u16=0x06;
    const ALLOW:u32=0x7fff0000; const KILL:u32=0x80000000; const DENY:u32=0x00050000|libc::EPERM as u32;
    const fn i(code:u16,k:u32,jt:u8,jf:u8)->libc::sock_filter {libc::sock_filter{code,jt,jf,k}}
    let mut program=[
        i(LD,4,0,0),i(JEQ,0xc000003e,1,0),i(RET,KILL,0,0), // AUDIT_ARCH_X86_64
        i(LD,0,0,0),i(JSET,0x40000000,0,1),i(RET,KILL,0,0), // reject x32 ABI
        i(JEQ,libc::SYS_connect as u32,0,1),i(RET,DENY,0,0),
        // No io_uring alternate networking path; the app uses epoll.
        i(JEQ,libc::SYS_io_uring_setup as u32,0,1),i(RET,DENY,0,0),
        i(JEQ,libc::SYS_io_uring_enter as u32,0,1),i(RET,DENY,0,0),
        i(JEQ,libc::SYS_io_uring_register as u32,0,1),i(RET,DENY,0,0),
        i(JEQ,libc::SYS_socket as u32,1,0),i(RET,ALLOW,0,0),
        i(LD,16,0,0),i(JEQ,libc::AF_UNIX as u32,0,1),i(RET,ALLOW,0,0),
        i(JEQ,libc::AF_INET as u32,1,0),i(RET,DENY,0,0),
        i(LD,24,0,0),i(AND,0xf,0,0),i(JEQ,libc::SOCK_STREAM as u32,1,0),i(RET,DENY,0,0),i(RET,ALLOW,0,0),
    ];
    let filter=libc::sock_fprog{len:program.len() as u16,filter:program.as_mut_ptr()};
    // Called only in the post-fork child, before executing a known verified ELF.
    // Failure is fatal to spawn; never silently run an unrestrained fixture.
    if unsafe{libc::prctl(libc::PR_SET_NO_NEW_PRIVS,1,0,0,0)}!=0 ||
        unsafe{libc::prctl(libc::PR_SET_SECCOMP,libc::SECCOMP_MODE_FILTER,&filter)}!=0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    #[test]
    fn network_filter_child() {
        if std::env::var_os("TRP_NETWORK_FILTER_CHILD").is_none(){return}
        super::restrict().unwrap();
        assert!(std::net::TcpListener::bind("127.0.0.1:0").is_ok());
        assert_eq!(std::net::UdpSocket::bind("127.0.0.1:0").unwrap_err().kind(),std::io::ErrorKind::PermissionDenied);
        assert_eq!(std::net::TcpStream::connect("127.0.0.1:9").unwrap_err().kind(),std::io::ErrorKind::PermissionDenied);
        assert!(std::os::unix::net::UnixStream::pair().is_ok());
    }
    #[test]
    fn fixture_restricts_outbound_sockets_in_an_actual_child() {
        let out=std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact","update_pilot_network::tests::network_filter_child","--nocapture"])
            .env("TRP_NETWORK_FILTER_CHILD","1").output().unwrap();
        assert!(out.status.success(),"{}{}",String::from_utf8_lossy(&out.stdout),String::from_utf8_lossy(&out.stderr));
    }
}
