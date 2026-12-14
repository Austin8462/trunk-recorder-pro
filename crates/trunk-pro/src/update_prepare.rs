//! Internal package preparation for the future installer. No public apply path.
//! Only the executable is extracted; release install scripts are never run.
#![cfg_attr(not(test), allow(dead_code))]

use std::collections::BTreeSet;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use cap_std::fs::{Dir, DirBuilder, File, OpenOptions};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::update_plan::{Fault, Package, Plan, fault};

const MAX_UNPACKED: u64 = 2 << 30;
const MAX_ENTRIES: usize = 128;
const PREPARE_TIME: Duration = Duration::from_secs(300);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Bytes { pub size: u64, pub sha256: String }
impl Bytes {
    pub(crate) fn valid(&self) -> bool {
        self.size > 0 && self.size <= crate::update_download::MAX_ARCHIVE &&
            self.sha256.len() == 64 && self.sha256.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }
}

/// Facts copied from the selected internal plan, not accepted from diagnostic JSON.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Binding {
    pub release_id: u64, pub tag: String, pub asset_id: u64,
    pub package: String, pub filename: String, pub archive: Bytes, pub executable: Bytes,
}
impl Binding {
    pub(crate) fn valid(&self) -> bool {
        let Some(version) = Some(self.tag.strip_prefix('v').unwrap_or(&self.tag))
            .and_then(|s| semver::Version::parse(s).ok()).filter(|v| v.pre.is_empty()) else { return false };
        self.tag.len() <= 129 && self.release_id > 0 && self.asset_id > 0 &&
            ["linux-x86_64", "linux-aarch64"].contains(&self.package.as_str()) &&
            self.filename == format!("trunk-pro-{version}-{}.tar.gz", self.package) &&
            crate::update_plan::safe_filename(&self.filename) && self.archive.valid() && self.executable.valid()
    }
}

pub(crate) fn invalid() -> Fault { fault("invalidPackage", "Package contents are invalid, unsupported or exceed preparation limits.", 1) }
fn storage() -> Fault { fault("preparationError", "Could not prepare a private package candidate; installation was not attempted.", 1) }

fn check(stop: &AtomicBool, began: Instant) -> Result<(), Fault> {
    if stop.load(Ordering::Acquire) { return Err(fault("cancelled", "Package preparation cancelled; installation was not attempted.", 130)); }
    if began.elapsed() >= PREPARE_TIME { return Err(fault("deadline", "Package preparation exceeded its time limit.", 1)); }
    Ok(())
}

pub(crate) fn create(dir: &Dir, name: &str) -> std::io::Result<File> {
    let mut options = OpenOptions::new(); options.write(true).read(true).create_new(true);
    #[cfg(unix)] { use cap_std::fs::OpenOptionsExt; options.mode(0o600); }
    dir.open_with(name, &options)
}

pub(crate) fn private_dir(parent: &Dir, name: &str) -> std::io::Result<Dir> {
    let mut options = DirBuilder::new();
    #[cfg(unix)] { use cap_std::fs::DirBuilderExt; options.mode(0o700); }
    parent.create_dir_with(name, &options)?;
    parent.open_dir(name)
}

/// Reject special files before reading. The selected roots must be trusted and
/// not concurrently writable by another actor; this is not same-user isolation.
pub(crate) fn regular(dir: &Dir, name: &str) -> std::io::Result<File> {
    if !dir.symlink_metadata(name)?.is_file() { return Err(std::io::Error::other("not a regular file")); }
    let mut options = OpenOptions::new(); options.read(true);
    #[cfg(unix)] { use cap_std::fs::OpenOptionsExt; options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK); }
    let file = dir.open_with(name, &options)?;
    if !file.metadata()?.is_file() { return Err(std::io::Error::other("not a regular file")); }
    Ok(file)
}

pub(crate) fn digest(reader: &mut dyn Read, max: u64) -> std::io::Result<Bytes> {
    let mut hash = Sha256::new(); let mut size = 0; let mut buffer = [0u8; 64 << 10];
    loop {
        let n = reader.read(&mut buffer)?;
        if n == 0 { break; }
        size += n as u64;
        if size > max { return Err(std::io::Error::other("file exceeds bound")); }
        hash.update(&buffer[..n]);
    }
    Ok(Bytes { size, sha256: crate::toolkit::hex(&hash.finalize()) })
}

pub(crate) struct Prepared { parent: Dir, name: String, dir: Option<Dir>, pub binding: Binding }
impl Prepared {
    fn directory(&self) -> &Dir { self.dir.as_ref().expect("prepared directory is live until Drop") }
    pub(crate) fn executable(&self) -> std::io::Result<File> { regular(self.directory(), "candidate") }
}
impl Drop for Prepared {
    fn drop(&mut self) {
        if let Some(dir) = self.dir.take() {
            let _ = dir.remove_file("candidate"); let _ = dir.remove_file("archive");
            // Windows directory handles intentionally deny FILE_SHARE_DELETE.
            // Close ours before removing the now-empty preparation directory.
            drop(dir);
        }
        let _ = self.parent.remove_dir(&self.name);
    }
}

/// The internal plan supplies source facts. A future worker must separately bind
/// an enrolled target and obtain drain/restore-point acknowledgements.
pub(crate) fn linux(plan: &Plan, archive: &Path, output: &Path, stop: &AtomicBool) -> Result<Prepared, Fault> {
    if plan.exit_code != 0 || plan.source.is_none() { return Err(invalid()); }
    let package = plan.package.as_ref().ok_or_else(invalid)?;
    let target = plan.target.as_ref().ok_or_else(invalid)?;
    prepare(package, target.id, &target.tag, archive, output, stop)
}

fn prepare(package: &Package, release: u64, tag: &str, archive: &Path, output: &Path, stop: &AtomicBool) -> Result<Prepared, Fault> {
    let mut binding = Binding { release_id: release, tag: tag.into(), asset_id: package.asset_id,
        package: package.id.clone(), filename: package.filename.clone(),
        archive: Bytes { size: package.size, sha256: package.sha256.clone() }, executable: Bytes { size: 1, sha256: "0".repeat(64) } };
    if !binding.valid() { return Err(invalid()); }
    let began = Instant::now(); check(stop, began)?;
    let parent = Dir::open_ambient_dir(output, cap_std::ambient_authority()).map_err(|_| storage())?;
    let mut random = [0u8; 16]; getrandom::fill(&mut random).map_err(|_| storage())?;
    let name = format!(".trp-prepare-{}", crate::toolkit::hex(&random));
    let dir = private_dir(&parent, &name).map_err(|_| storage())?;
    let mut prepared = Prepared { parent, name, dir: Some(dir), binding: binding.clone() };
    // Snapshot into our private directory while verifying. Both archive passes
    // read that snapshot, so a later change of the supplied path is irrelevant.
    let input_parent = Dir::open_ambient_dir(archive.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")), cap_std::ambient_authority()).map_err(|_| storage())?;
    let input_name = archive.file_name().and_then(|s| s.to_str()).ok_or_else(invalid)?;
    let mut input = regular(&input_parent, input_name).map_err(|_| storage())?;
    let mut snapshot = create(prepared.directory(), "archive").map_err(|_| storage())?;
    crate::update_download::copy_verified(&mut input, &mut snapshot, package.size, &package.sha256, stop, &|| began.elapsed())?;
    snapshot.seek(SeekFrom::Start(0)).map_err(|_| storage())?;
    let root = package.filename.strip_suffix(".tar.gz").ok_or_else(invalid)?;
    let expected = inspect(&mut snapshot, root, None, stop, began, MAX_UNPACKED, MAX_ENTRIES)?;
    snapshot.seek(SeekFrom::Start(0)).map_err(|_| storage())?;
    let mut candidate = create(prepared.directory(), "candidate").map_err(|_| storage())?;
    let actual = inspect(&mut snapshot, root, Some(&mut candidate), stop, began, MAX_UNPACKED, MAX_ENTRIES)?;
    if expected != actual { return Err(invalid()); }
    candidate.sync_all().map_err(|_| storage())?; check(stop, began)?;
    binding.executable = actual; prepared.binding = binding;
    Ok(prepared)
}

/// Bound decompressed headers/padding as well as declared file sizes. Raw entry
/// iteration deliberately rejects GNU/PAX extensions rather than interpreting
/// hidden link/path/size overrides. Current Linux release packages need neither.
struct Limited<'a, R> { reader: R, left: u64, stop: &'a AtomicBool, began: Instant }
impl<R: Read> Read for Limited<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if check(self.stop, self.began).is_err() { return Err(std::io::Error::other("preparation interrupted")); }
        let length = buffer.len().min(self.left.saturating_add(1).min(64 << 10) as usize);
        let n = self.reader.read(&mut buffer[..length])?;
        if n as u64 > self.left { return Err(std::io::Error::other("expanded archive exceeds bound")); }
        self.left -= n as u64; Ok(n)
    }
}

fn inspect(reader: &mut dyn Read, root: &str, mut output: Option<&mut dyn Write>, stop: &AtomicBool, began: Instant, max: u64, count: usize) -> Result<Bytes, Fault> {
    let decoder = flate2::read::MultiGzDecoder::new(reader);
    let mut tar = tar::Archive::new(Limited { reader: decoder, left: max + 1_048_576, stop, began });
    // Continue through zero padding to validate trailers/concatenated members,
    // including a hidden second tar after a normal tar end marker.
    tar.set_ignore_zeros(true);
    let mut names = BTreeSet::new(); let mut total = 0u64; let mut candidate = None;
    let entries = tar.entries().map_err(|_| invalid())?.raw(true);
    for (i, entry) in entries.enumerate() {
        check(stop, began)?;
        if i >= count { return Err(invalid()); }
        let mut entry = entry.map_err(|_| invalid())?;
        let header = entry.header(); let kind = header.entry_type();
        // USTAR path decoding normalizes backslashes: reject them in the raw
        // header first, so path aliases are not silently repaired.
        if header.as_old().name.contains(&b'\\') || header.as_ustar().is_some_and(|h| h.prefix.contains(&b'\\')) { return Err(invalid()); }
        let path = entry.path_bytes(); let path = std::str::from_utf8(&path).map_err(|_| invalid())?;
        let size = entry.size();
        let name = if kind.is_dir() && path == format!("{root}/") || kind.is_dir() && path == root {
            if size != 0 { return Err(invalid()); } ""
        } else {
            let name = path.strip_prefix(root).and_then(|p| p.strip_prefix('/')).ok_or_else(invalid)?;
            if !kind.is_file() || !crate::update_plan::safe_filename(name) || name.contains('/') || size > crate::update_download::MAX_ARCHIVE { return Err(invalid()); }
            name
        };
        if !names.insert(name.to_ascii_lowercase()) { return Err(invalid()); }
        total = total.checked_add(size).filter(|n| *n <= max).ok_or_else(invalid)?;
        let selected = name == "trunk-pro";
        // The selected executable is case-sensitive even on a case-insensitive FS.
        if name.eq_ignore_ascii_case("trunk-pro") && !selected { return Err(invalid()); }
        let mut hash = Sha256::new(); let mut read = 0u64; let mut buffer = [0u8; 64 << 10];
        loop {
            check(stop, began)?;
            let n = entry.read(&mut buffer).map_err(|_| check(stop, began).err().unwrap_or_else(invalid))?;
            if n == 0 { break; }
            read += n as u64;
            if selected {
                hash.update(&buffer[..n]);
                if let Some(writer) = output.as_deref_mut() { writer.write_all(&buffer[..n]).map_err(|_| storage())?; }
            }
        }
        if read != size { return Err(invalid()); }
        if selected {
            if size == 0 { return Err(invalid()); }
            candidate = Some(Bytes { size, sha256: crate::toolkit::hex(&hash.finalize()) });
        }
    }
    check(stop, began)?;
    candidate.ok_or_else(invalid)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const ROOT: &str = "trunk-pro-1.2.3-linux-x86_64";
    pub(crate) fn archive(entries: &[(&str, u8, &[u8])]) -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        for (path, kind, bytes) in entries {
            let mut h = tar::Header::new_gnu(); h.set_mode(0o6777); h.set_size(bytes.len() as u64);
            // Raw paths allow deterministic malicious fixtures that Builder's
            // convenience path setter would refuse or normalize.
            assert!(path.len() < 100); h.as_mut_bytes()[..100].fill(0);
            h.as_mut_bytes()[..path.len()].copy_from_slice(path.as_bytes());
            h.set_entry_type(tar::EntryType::new(*kind)); h.set_cksum();
            tar.append(&h, *bytes).unwrap();
        }
        let raw = tar.into_inner().unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&raw).unwrap(); gz.finish().unwrap()
    }
    pub(crate) fn package(bytes: &[u8]) -> Package {
        Package { id: "linux-x86_64".into(), asset_id: 2, filename: format!("{ROOT}.tar.gz"), size: bytes.len() as u64,
            sha256: crate::toolkit::hex(&Sha256::digest(bytes)), download_url: "unused".into(), updated_at: "unused".into() }
    }
    pub(crate) fn prepared(root: &Path) -> Prepared {
        let bytes = archive(&[(&format!("{ROOT}/trunk-pro"), b'0', b"new executable")]);
        let path = root.join("package.tar.gz"); std::fs::write(&path, &bytes).unwrap();
        // Exercise the actual shared planner-to-preparer boundary offline.
        let sums = format!("{}  {ROOT}.tar.gz\n", crate::toolkit::hex(&Sha256::digest(&bytes))).into_bytes();
        let mut detail = crate::update_plan::tests::published(&sums);
        let asset = detail["assets"].as_array_mut().unwrap().iter_mut().find(|a| a["name"] == format!("{ROOT}.tar.gz")).unwrap();
        asset["size"] = bytes.len().into(); asset["digest"] = format!("sha256:{}", crate::toolkit::hex(&Sha256::digest(&bytes))).into();
        let response = |body| crate::store::HttpResponse { status: 200, headers: Default::default(), body, body_complete: true };
        let (plan, calls) = crate::update_plan::tests::run(vec![response(serde_json::to_vec(&detail).unwrap()), response(sums), response(serde_json::to_vec(&detail).unwrap())]);
        assert_eq!(plan.exit_code, 0); assert_eq!(calls.len(), 3); assert!(!plan.archive_bytes_verified);
        linux(&plan, &path, root, &AtomicBool::new(false)).unwrap()
    }
    #[test]
    fn prepares_only_the_executable_and_reverifies_the_archive() {
        let temp = crate::db::TestDir::new("prepare-valid");
        let bytes = archive(&[(&format!("{ROOT}/"), b'5', b""), (&format!("{ROOT}/install.sh"), b'0', b"never run"),
            (&format!("{ROOT}/trunk-pro"), b'0', b"new executable"), (&format!("{ROOT}/LICENSE"), b'0', b"license")]);
        let path = temp.join("package.tar.gz"); std::fs::write(&path, &bytes).unwrap(); let package = package(&bytes);
        let p = prepare(&package, 1, "v1.2.3", &path, &temp, &AtomicBool::new(false)).unwrap();
        assert_eq!(digest(&mut p.executable().unwrap(), 100).unwrap(), p.binding.executable);
        assert_eq!(p.directory().entries().unwrap().count(), 2);
        #[cfg(unix)] {
            use cap_std::fs::PermissionsExt;
            assert_eq!(p.executable().unwrap().metadata().unwrap().permissions().mode() & 0o7777, 0o600);
            assert_eq!(p.directory().dir_metadata().unwrap().permissions().mode() & 0o777, 0o700);
        }
        let name = p.name.clone(); drop(p); assert!(!temp.join(name).exists());
        std::fs::write(&path, b"modified since download").unwrap();
        assert!(prepare(&package, 1, "v1.2.3", &path, &temp, &AtomicBool::new(false)).is_err());
        assert_eq!(std::fs::read_dir(&*temp).unwrap().count(), 1);
    }
    #[test]
    fn rejects_paths_links_duplicates_extensions_and_missing_candidates() {
        let valid = format!("{ROOT}/trunk-pro");
        for (path, kind) in [("../outside".into(), b'0'), (format!("{ROOT}/../escape"), b'0'),
            (format!("{ROOT}/nested/file"), b'0'), (format!("{ROOT}/bad\\file"), b'0'),
            (format!("{ROOT}/CON"), b'0'), (format!("{ROOT}/Trunk-pro"), b'0'),
            (format!("{ROOT}/link"), b'1'), (format!("{ROOT}/link"), b'2'),
            (format!("{ROOT}/pipe"), b'6'), (format!("{ROOT}/dev"), b'3'),
            (format!("{ROOT}/pax"), b'x'), (format!("{ROOT}/long"), b'L'), ("other/trunk-pro".into(), b'0')] {
            let bytes = archive(&[(&valid, b'0', b"new"), (&path, kind, b"bad")]);
            assert!(inspect(&mut &bytes[..], ROOT, None, &AtomicBool::new(false), Instant::now(), 1024, 128).is_err(), "{path}/{kind}");
        }
        for entries in [vec![(&valid[..], b'0', &b"new"[..]), (&valid[..], b'0', &b"new"[..])], vec![], vec![(&valid[..], b'0', &b""[..])]] {
            let bytes = archive(&entries);
            assert!(inspect(&mut &bytes[..], ROOT, None, &AtomicBool::new(false), Instant::now(), 1024, 128).is_err());
        }
    }
    #[test]
    fn bounds_expansion_entries_time_and_cancellation_and_checks_gzip_trailers() {
        let bytes = archive(&[(&format!("{ROOT}/trunk-pro"), b'0', b"new executable")]);
        let stop = AtomicBool::new(false);
        assert!(inspect(&mut &bytes[..], ROOT, None, &stop, Instant::now(), 2, 128).is_err());
        assert!(inspect(&mut &bytes[..], ROOT, None, &stop, Instant::now(), 1024, 0).is_err());
        assert!(inspect(&mut &bytes[..], ROOT, None, &stop, Instant::now() - PREPARE_TIME, 1024, 128).is_err());
        stop.store(true, Ordering::Release);
        assert_eq!(inspect(&mut &bytes[..], ROOT, None, &stop, Instant::now(), 1024, 128).unwrap_err().exit, 130);
        stop.store(false, Ordering::Release);
        let mut corrupt = bytes.clone(); let n = corrupt.len(); corrupt[n-5] ^= 1;
        assert!(inspect(&mut &corrupt[..], ROOT, None, &stop, Instant::now(), 1024, 128).is_err());
        let mut hidden = bytes.clone(); hidden.extend(archive(&[("elsewhere/trunk-pro", b'0', b"bad")]));
        assert!(inspect(&mut &hidden[..], ROOT, None, &stop, Instant::now(), 1024, 128).is_err());
        let mut decoder = flate2::read::GzDecoder::new(&bytes[..]); let mut padded = Vec::new(); decoder.read_to_end(&mut padded).unwrap();
        padded.resize((2 << 20) + padded.len(), 0);
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()); gz.write_all(&padded).unwrap();
        let padded = gz.finish().unwrap();
        assert!(inspect(&mut &padded[..], ROOT, None, &stop, Instant::now(), 1024, 128).is_err());
        struct Full;
        impl Write for Full { fn write(&mut self, _: &[u8]) -> std::io::Result<usize> { Err(std::io::Error::other("disk full")) } fn flush(&mut self) -> std::io::Result<()> { Ok(()) } }
        assert!(inspect(&mut &bytes[..], ROOT, Some(&mut Full), &stop, Instant::now(), 1024, 128).is_err());
    }
    #[cfg(unix)]
    #[test]
    fn denied_output_leaves_the_archive_and_destination_unchanged() {
        use std::os::unix::fs::PermissionsExt;
        let temp = crate::db::TestDir::new("prepare-denied");
        let bytes = archive(&[(&format!("{ROOT}/trunk-pro"), b'0', b"new")]);
        let path = temp.join("archive.tar.gz"); std::fs::write(&path, &bytes).unwrap();
        let out = temp.join("denied"); std::fs::create_dir(&out).unwrap();
        std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o500)).unwrap();
        let result = prepare(&package(&bytes), 1, "v1.2.3", &path, &out, &AtomicBool::new(false));
        std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(result.is_err()); assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(std::fs::read_dir(out).unwrap().count(), 0);
    }
    #[test]
    fn refuses_non_linux_bindings_and_special_input_files() {
        let temp = crate::db::TestDir::new("prepare-input"); let p = prepared(&temp);
        let mut binding = p.binding.clone(); binding.package = "windows-x86_64".into(); assert!(!binding.valid());
        let path = temp.join("package.tar.gz"); let mut package = package(&std::fs::read(&path).unwrap()); package.sha256 = "F".repeat(64);
        assert!(prepare(&package, 1, "v1.2.3", &path, &temp, &AtomicBool::new(false)).is_err());
        #[cfg(unix)] {
            let link = temp.join("link"); std::os::unix::fs::symlink(&path, &link).unwrap();
            let package = self::package(&std::fs::read(&path).unwrap());
            assert!(prepare(&package, 1, "v1.2.3", &link, &temp, &AtomicBool::new(false)).is_err());
        }
    }
}
