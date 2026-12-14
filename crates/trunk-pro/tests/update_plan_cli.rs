//! Real CLI failures must remain JSON-readable and require no recorder/config.
use std::process::Command;
use serde_json::Value;

#[test]
fn invalid_planner_requests_report_exit_two_and_structured_unknowns() {
    for args in [vec!["update","plan","--json","--version","1.2.3-rc.1"],
        vec!["update","--json","plan","--version"],vec!["update","plan","--json","--url","https://invalid.example"],
        vec!["update","plan","extra","--json"],vec!["update","download","--json"],
        vec!["update","download","--output","--json"],vec!["update","download","--output",".","--version","1.0.0-rc.1","--json"],
        vec!["update","plan","--output",".","--json"]] {
        let out=Command::new(env!("CARGO_BIN_EXE_trunk-pro")).args(&args).output().unwrap();
        assert_eq!(out.status.code(),Some(2),"{args:?}");
        let v:Value=serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["exitCode"],2);assert_eq!(v["archiveBytesVerified"],false);assert_eq!(v["publisherAuthentication"],"notEstablished");
        assert_eq!(v["check"],Value::Null);assert_eq!(v["package"],Value::Null);assert!(out.stderr.is_empty());
    }
}
#[test]
fn planner_help_and_version_preserve_existing_cli_behavior() {
    let binary=env!("CARGO_BIN_EXE_trunk-pro");
    let out=Command::new(binary).arg("--help").output().unwrap();assert!(out.status.success());assert!(String::from_utf8(out.stdout).unwrap().contains("update plan [--version VERSION] [--json]"));
    let out=Command::new(binary).arg("--version").output().unwrap();assert!(out.status.success());assert_eq!(String::from_utf8(out.stdout).unwrap().trim(),concat!("trunk-pro ",env!("CARGO_PKG_VERSION")));
    let out=Command::new(binary).args(["update","plan","--version","bad"]).output().unwrap();assert_eq!(out.status.code(),Some(2));let text=String::from_utf8(out.stdout).unwrap();assert!(text.contains("stable SemVer"));assert!(text.contains("does not authorize installation"));
}

#[test]
fn download_output_errors_are_structured_before_any_network_or_file_write() {
    let binary=env!("CARGO_BIN_EXE_trunk-pro");
    let mut random=[0;16];getrandom::fill(&mut random).unwrap();let path=std::env::temp_dir().join(format!("trp-missing-output-{:x}",u128::from_le_bytes(random)));
    let out=Command::new(binary).args(["update","download","--output"]).arg(&path).arg("--json").output().unwrap();
    assert_eq!(out.status.code(),Some(1));let v:Value=serde_json::from_slice(&out.stdout).unwrap();assert_eq!(v["schemaVersion"],2);assert_eq!(v["assessment"]["code"],"outputError");
    assert_eq!(v["check"],Value::Null);assert_eq!(v["stagedPath"],Value::Null);assert_eq!(v["archiveBytesVerified"],false);assert!(!path.exists());assert!(out.stderr.is_empty());
}
