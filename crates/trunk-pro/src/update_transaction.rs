//! Internal transaction facts and conservative recovery, not an installer.
//! The Linux pilot adds persistence/restore-point facts before replacement.
#![cfg_attr(not(test), allow(dead_code))]

use serde::{Deserialize, Serialize};
use crate::update_prepare::{Binding, Bytes};

const MAX_RECORD: u64 = 16 << 10;
const MAX_RECORDS: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Phase { Prepared, Drained, BackedUp, SwitchIntent, Switched, Healthy, RestoreIntent, DataRestored, Restored, Recovered }
impl Phase {
    fn permits(self, next: Self) -> bool {
        matches!((self, next), (Self::Prepared, Self::Drained) | (Self::Drained, Self::BackedUp) |
            (Self::BackedUp, Self::SwitchIntent) | (Self::Prepared, Self::SwitchIntent) |
            (Self::SwitchIntent, Self::Switched) | (Self::SwitchIntent, Self::RestoreIntent) |
            (Self::Switched, Self::Healthy) | (Self::Switched, Self::RestoreIntent) |
            (Self::RestoreIntent, Self::DataRestored) | (Self::DataRestored, Self::Restored) |
            (Self::RestoreIntent, Self::Restored) | (Self::Restored, Self::Recovered))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    schema: u8, sequence: usize, previous: Option<String>,
    binding: Binding, old: Bytes, phase: Phase,
    target: Option<String>, restore: Option<Bytes>,
}
impl Record {
    fn follows(&self, previous: Option<(&Self, &str)>) -> bool {
        if self.schema != 2 || !self.binding.valid() || !self.old.valid() || self.old == self.binding.executable { return false; }
        if let Some(target) = &self.target {
            if target.len()!=32 || !target.bytes().all(|b|b.is_ascii_hexdigit()) ||
                ![Phase::Prepared,Phase::Drained].contains(&self.phase) && self.restore.is_none() ||
                previous.is_some_and(|(p,_)|self.phase==Phase::Restored && p.phase!=Phase::DataRestored) { return false; }
        }
        match previous {
            None => self.sequence == 0 && self.previous.is_none() && self.phase == Phase::Prepared && self.restore.is_none(),
            Some((p, hash)) => self.sequence == p.sequence + 1 && self.previous.as_deref() == Some(hash) &&
                self.binding == p.binding && self.old == p.old && self.target == p.target &&
                (self.restore == p.restore || p.restore.is_none() && self.restore.as_ref().is_some_and(Bytes::valid) &&
                    self.phase == Phase::BackedUp && p.phase == Phase::Drained) && p.phase.permits(self.phase),
        }
    }
}

/// Guidance only. In particular CheckCandidate never means the new recorder
/// started, persisted its data or passed an application health check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Recovery { Ready, FinishSwitch, CheckCandidate, FinishRestore, Restored, Manual }

fn reconcile(record: &Record, target: Option<&Bytes>, old: Option<&Bytes>, candidate: Option<&Bytes>) -> Recovery {
    if old != Some(&record.old) || candidate != Some(&record.binding.executable) { return Recovery::Manual; }
    let was_old = target == Some(&record.old); let is_new = target == Some(&record.binding.executable);
    match record.phase {
        Phase::Prepared | Phase::Drained | Phase::BackedUp if was_old => Recovery::Ready,
        Phase::SwitchIntent if was_old => Recovery::Ready,
        Phase::SwitchIntent if is_new => Recovery::FinishSwitch,
        Phase::Switched | Phase::Healthy if is_new => Recovery::CheckCandidate,
        Phase::RestoreIntent | Phase::DataRestored if is_new => Recovery::FinishRestore,
        Phase::RestoreIntent | Phase::DataRestored | Phase::Restored | Phase::Recovered if was_old => Recovery::Restored,
        _ => Recovery::Manual,
    }
}

/// Filesystem durability/replacement is platform-specific. Keep the record and
/// decision model portable; do not claim directory-fsync/rename semantics on an
/// untested platform by silently ignoring unsupported operations.
#[cfg(target_os = "linux")]
pub(crate) mod linux {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::atomic::AtomicBool;
    use std::time::Instant;
    use cap_std::fs::Dir;
    use crate::update_prepare::{self as prepare, Prepared};
    use crate::update_plan::{Fault, fault};

    const FOLDER: &str = ".trp-transaction";
    const LOCK: &str = ".trp-update.lock";
    fn failed() -> Fault { fault("transactionError", "Transaction state is unavailable or ambiguous; preserve the files for manual recovery.", 1) }

    /// Root is an explicitly granted, trusted, user-owned fixture target. There
    /// is deliberately no ambient target path or public apply/enrollment API.
    pub(crate) struct Operation {
        root: Dir, dir: Dir, _lock: std::fs::File,
        record: Record, hash: String, poisoned: bool,
    }
    pub(crate) fn sync(dir: &Dir) -> Result<(), Fault> {
        // Dir uses O_PATH on Linux: keep that capability for path resolution,
        // but open the same directory for reading to obtain a syncable fd.
        dir.open(".").and_then(|file| file.sync_all()).map_err(|_| failed())
    }
    fn lock(root: &Dir) -> Result<std::fs::File, Fault> {
        let file = match prepare::create(root, LOCK) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => prepare::regular(root, LOCK).map_err(|_| failed())?,
            Err(_) => return Err(failed()),
        }.into_std();
        file.try_lock().map_err(|_| fault("targetBusy", "Another operation holds this target's update lock.", 1))?;
        // Keep this stable inode forever. Unlinking it on Drop would allow two
        // processes to lock different files for the same target.
        sync(root)?; Ok(file)
    }
    fn file_bytes(dir: &Dir, name: &str) -> Result<Bytes, Fault> {
        prepare::digest(&mut prepare::regular(dir, name).map_err(|_| failed())?, crate::update_download::MAX_ARCHIVE).map_err(|_| failed())
    }
    fn copy(dir: &Dir, name: &str, source: &mut dyn Read, expected: &Bytes) -> Result<(), Fault> {
        let mut file = prepare::create(dir, name).map_err(|_| failed())?;
        let began = Instant::now();
        crate::update_download::copy_verified(source, &mut file, expected.size, &expected.sha256, &AtomicBool::new(false), &|| began.elapsed())?;
        file.sync_all().map_err(|_| failed())
    }
    fn write(dir: &Dir, record: &Record) -> Result<String, Fault> {
        let bytes = serde_json::to_vec(record).map_err(|_| failed())?;
        if bytes.len() as u64 > MAX_RECORD || record.sequence >= MAX_RECORDS { return Err(failed()); }
        let mut file = prepare::create(dir, &format!("{:04}.json", record.sequence)).map_err(|_| failed())?;
        // An incomplete new record is evidence, never a reason to truncate the
        // last good record or guess that a replacement succeeded.
        file.write_all(&bytes).and_then(|_| file.sync_all()).map_err(|_| failed())?;
        sync(dir)?;
        Ok(prepare::digest(&mut &bytes[..], MAX_RECORD).map_err(|_| failed())?.sha256)
    }
    impl Operation {
        pub(crate) fn begin(root: Dir, prepared: &Prepared) -> Result<Self, Fault> { Self::bound(root, prepared, None) }
        pub(crate) fn bound(root: Dir, prepared: &Prepared, target: Option<String>) -> Result<Self, Fault> {
            if !prepared.binding.valid() { return Err(failed()); }
            let lock = lock(&root)?;
            let old = file_bytes(&root, "trunk-pro")?;
            if !old.valid() || old == prepared.binding.executable { return Err(failed()); }
            // Existing operations are never overwritten. Recovery must resolve
            // their facts; this milestone does not prune/retire transactions.
            let dir = prepare::private_dir(&root, FOLDER).map_err(|_| failed())?;
            sync(&root)?;
            copy(&dir, "old", &mut prepare::regular(&root, "trunk-pro").map_err(|_| failed())?, &old)?;
            copy(&dir, "new", &mut prepared.executable().map_err(|_| failed())?, &prepared.binding.executable)?;
            sync(&dir)?;
            if file_bytes(&root, "trunk-pro")? != old { return Err(failed()); }
            let record = Record { schema: 2, sequence: 0, previous: None, binding: prepared.binding.clone(), old, phase: Phase::Prepared, target, restore: None };
            let hash = write(&dir, &record)?;
            Ok(Self { root, dir, _lock: lock, record, hash, poisoned: false })
        }
        pub(crate) fn resume(root: Dir) -> Result<Self, Fault> {
            let lock = lock(&root)?;
            if !root.symlink_metadata(FOLDER).map_err(|_| failed())?.is_dir() { return Err(failed()); }
            let dir = root.open_dir(FOLDER).map_err(|_| failed())?;
            let mut names = std::collections::BTreeSet::new();
            for entry in dir.entries().map_err(|_| failed())? {
                let name = entry.map_err(|_| failed())?.file_name().into_string().map_err(|_| failed())?;
                if names.len() >= MAX_RECORDS + 3 || !names.insert(name) { return Err(failed()); }
            }
            names.remove("restore");
            if !names.remove("old") || !names.remove("new") || names.is_empty() || names.len() > MAX_RECORDS { return Err(failed()); }
            let mut last: Option<(Record, String)> = None;
            for sequence in 0..names.len() {
                let name = format!("{sequence:04}.json"); if !names.contains(&name) { return Err(failed()); }
                let mut bytes = Vec::new();
                prepare::regular(&dir, &name).map_err(|_| failed())?.take(MAX_RECORD + 1).read_to_end(&mut bytes).map_err(|_| failed())?;
                if bytes.len() as u64 > MAX_RECORD { return Err(failed()); }
                let record: Record = serde_json::from_slice(&bytes).map_err(|_| failed())?;
                if !record.follows(last.as_ref().map(|(r, h)| (r, h.as_str()))) { return Err(failed()); }
                let hash = prepare::digest(&mut &bytes[..], MAX_RECORD).map_err(|_| failed())?.sha256;
                last = Some((record, hash));
            }
            let (record, hash) = last.ok_or_else(failed)?;
            Ok(Self { root, dir, _lock: lock, record, hash, poisoned: false })
        }
        pub(crate) fn phase(&self) -> Phase { self.record.phase }
        pub(crate) fn recovery(&self) -> Recovery {
            if self.poisoned { return Recovery::Manual; }
            reconcile(&self.record, file_bytes(&self.root, "trunk-pro").ok().as_ref(), file_bytes(&self.dir, "old").ok().as_ref(), file_bytes(&self.dir, "new").ok().as_ref())
        }
        pub(crate) fn binding(&self) -> &Binding { &self.record.binding }
        pub(crate) fn old(&self) -> &Bytes { &self.record.old }
        pub(crate) fn target(&self) -> Option<&str> { self.record.target.as_deref() }
        pub(crate) fn restore(&self) -> Option<&Bytes> { self.record.restore.as_ref() }
        pub(crate) fn directory(&self) -> &Dir { &self.dir }
        pub(crate) fn lease_fd(&self) -> std::os::fd::RawFd { use std::os::fd::AsRawFd; self._lock.as_raw_fd() }
        pub(crate) fn backup_record(&mut self, bytes: Bytes) -> Result<(), Fault> {
            if self.record.phase != Phase::Drained || !bytes.valid() { return Err(failed()); }
            self.append(Phase::BackedUp, Some(bytes))
        }
        /// Copy, verify and fsync a new inode, then atomically rename it. Never
        /// mutate a hard link to the retained old/new evidence.
        pub(crate) fn replace(&self, old: bool) -> Result<(), Fault> {
            let allowed = if old { [Recovery::FinishRestore, Recovery::Restored].contains(&self.recovery()) }
                else { self.record.phase == Phase::SwitchIntent && self.recovery() == Recovery::Ready };
            if !allowed { return Err(failed()); }
            let expected = if old { &self.record.old } else { &self.record.binding.executable };
            if self.root.symlink_metadata(".trp-next").is_ok() {
                if file_bytes(&self.root,".trp-next")? != *expected { return Err(failed()); }
            } else { copy(&self.root, ".trp-next", &mut prepare::regular(&self.dir, if old { "old" } else { "new" }).map_err(|_| failed())?, expected)?; }
            use cap_std::fs::PermissionsExt;
            let file = self.root.open(".trp-next").map_err(|_| failed())?;
            file.set_permissions(cap_std::fs::Permissions::from_mode(0o700)).and_then(|_| file.sync_all()).map_err(|_| failed())?;
            sync(&self.root)?;
            self.root.rename(".trp-next", &self.root, "trunk-pro").map_err(|_| failed())?;
            sync(&self.root)
        }
        pub(crate) fn record(&mut self, phase: Phase) -> Result<(), Fault> {
            self.append(phase, self.record.restore.clone())
        }
        fn append(&mut self, phase: Phase, restore: Option<Bytes>) -> Result<(), Fault> {
            let facts = self.recovery();
            let allowed = match phase {
                Phase::Drained | Phase::BackedUp | Phase::SwitchIntent => facts == Recovery::Ready,
                Phase::Switched => facts == Recovery::FinishSwitch,
                Phase::Healthy => facts == Recovery::CheckCandidate && self.record.restore.is_some(),
                Phase::DataRestored => [Recovery::FinishRestore, Recovery::Restored].contains(&facts),
                Phase::Recovered => facts == Recovery::Restored,
                Phase::RestoreIntent => [Recovery::Ready, Recovery::FinishSwitch, Recovery::CheckCandidate].contains(&facts),
                Phase::Restored => facts == Recovery::Restored,
                Phase::Prepared => false,
            };
            let bound = self.record.target.is_some();
            if bound && ((phase==Phase::SwitchIntent && (self.record.phase!=Phase::BackedUp || restore.is_none())) ||
                (phase==Phase::BackedUp && restore.is_none()) || (phase==Phase::Restored && self.record.phase!=Phase::DataRestored)) { return Err(failed()); }
            if !allowed || !self.record.phase.permits(phase) { return Err(failed()); }
            let record = Record { sequence: self.record.sequence + 1, previous: Some(self.hash.clone()), phase, restore, ..self.record.clone() };
            match write(&self.dir, &record) {
                Ok(hash) => { self.hash = hash; self.record = record; Ok(()) },
                Err(error) => { self.poisoned = true; Err(error) },
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::path::Path;

        fn root(path: &Path) -> Dir { Dir::open_ambient_dir(path, cap_std::ambient_authority()).unwrap() }
        fn fixture(path: &Path) -> Operation {
            std::fs::write(path.join("trunk-pro"), b"old executable").unwrap();
            Operation::begin(root(path), &prepare::tests::prepared(path)).unwrap()
        }
        // The only replacement implementation in this milestone lives in tests.
        // It consumes the real prepared bytes/journal and never executes them.
        fn replace(op: &Operation, name: &str) {
            op.dir.hard_link(name, &op.root, "next-fixture").unwrap();
            sync(&op.root).unwrap();
            op.root.rename("next-fixture", &op.root, "trunk-pro").unwrap(); sync(&op.root).unwrap();
        }
        #[test]
        fn interrupted_switch_and_restore_reconcile_from_real_file_facts() {
            for cut in 0..6 {
                let temp = crate::db::TestDir::new(&format!("transaction-cut-{cut}"));
                let mut op = fixture(&temp);
                if cut > 0 { op.record(Phase::SwitchIntent).unwrap(); }
                if cut > 1 { replace(&op, "new"); }
                if cut > 2 { op.record(Phase::Switched).unwrap(); }
                if cut > 3 { op.record(Phase::RestoreIntent).unwrap(); }
                if cut > 4 { replace(&op, "old"); }
                drop(op);
                let mut op = Operation::resume(root(&temp)).unwrap();
                let expected = [Recovery::Ready, Recovery::Ready, Recovery::FinishSwitch, Recovery::CheckCandidate, Recovery::FinishRestore, Recovery::Restored][cut];
                assert_eq!(op.recovery(), expected);
                // Reconcile again without mutation: the decision is idempotent.
                assert_eq!(op.recovery(), expected);
                // Replay from durable state, without knowing the interruption
                // point. A future worker supplies actual app validation here.
                for _ in 0..8 {
                    match (op.phase(), op.recovery()) {
                        (Phase::Prepared, Recovery::Ready) => op.record(Phase::SwitchIntent).unwrap(),
                        (Phase::SwitchIntent, Recovery::Ready) => replace(&op, "new"),
                        (Phase::SwitchIntent, Recovery::FinishSwitch) => op.record(Phase::Switched).unwrap(),
                        (Phase::Switched, Recovery::CheckCandidate) => op.record(Phase::RestoreIntent).unwrap(),
                        (Phase::RestoreIntent, Recovery::FinishRestore) => replace(&op, "old"),
                        (Phase::RestoreIntent, Recovery::Restored) => op.record(Phase::Restored).unwrap(),
                        (Phase::Restored, Recovery::Restored) => break,
                        other => panic!("unexpected replay state: {other:?}"),
                    }
                }
                assert_eq!(op.phase(), Phase::Restored); drop(op);
                assert_eq!(Operation::resume(root(&temp)).unwrap().recovery(), Recovery::Restored);
                assert_eq!(std::fs::read(temp.join("trunk-pro")).unwrap(), b"old executable");
            }
        }
        #[test]
        fn abrupt_exit_releases_lock_and_preserves_durable_switch_facts() {
            const CHILD: &str = "TRP_TRANSACTION_FIXTURE";
            if let Some(path) = std::env::var_os(CHILD) {
                let mut op = fixture(Path::new(&path));
                op.record(Phase::SwitchIntent).unwrap(); replace(&op, "new");
                // No Operation Drop or Rust unwinding: kernel releases the lock.
                std::process::exit(99);
            }
            let temp = crate::db::TestDir::new("transaction-abrupt");
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "update_transaction::linux::tests::abrupt_exit_releases_lock_and_preserves_durable_switch_facts", "--test-threads=1"])
                .env(CHILD, &*temp).status().unwrap();
            assert_eq!(status.code(), Some(99));
            let mut op = Operation::resume(root(&temp)).unwrap();
            assert_eq!(op.recovery(), Recovery::FinishSwitch);
            op.record(Phase::Switched).unwrap(); op.record(Phase::RestoreIntent).unwrap();
            replace(&op, "old"); op.record(Phase::Restored).unwrap();
        }
        #[test]
        fn opened_target_directory_survives_ambient_path_replacement() {
            let temp = crate::db::TestDir::new("transaction-root-rename"); let target = temp.join("target");
            std::fs::create_dir(&target).unwrap(); let mut op = fixture(&target);
            let saved = temp.join("saved"); std::fs::rename(&target, &saved).unwrap();
            std::fs::create_dir(&target).unwrap(); std::fs::write(target.join("trunk-pro"), b"unrelated target").unwrap();
            op.record(Phase::SwitchIntent).unwrap(); replace(&op, "new"); op.record(Phase::Switched).unwrap(); drop(op);
            assert_eq!(std::fs::read(target.join("trunk-pro")).unwrap(), b"unrelated target");
            assert_eq!(Operation::resume(root(&saved)).unwrap().recovery(), Recovery::CheckCandidate);
        }
        #[test]
        fn target_lock_is_exclusive_and_survives_handle_drop_without_inode_replacement() {
            let temp = crate::db::TestDir::new("transaction-lock"); let op = fixture(&temp);
            assert_eq!(Operation::resume(root(&temp)).err().unwrap().code, "targetBusy");
            use std::os::unix::fs::MetadataExt;
            let before = op._lock.metadata().unwrap(); drop(op);
            let op = Operation::resume(root(&temp)).unwrap();
            let after = op._lock.metadata().unwrap();
            assert_eq!((before.dev(), before.ino()), (after.dev(), after.ino()));
            assert_eq!(op.recovery(), Recovery::Ready);
        }
        #[test]
        fn drift_and_invalid_transitions_preserve_old_and_new() {
            for changed in ["trunk-pro", ".trp-transaction/new", ".trp-transaction/old"] {
                let temp = crate::db::TestDir::new(&format!("transaction-drift-{}", changed.replace('/', "-")));
                let mut op = fixture(&temp); assert!(op.record(Phase::Switched).is_err());
                std::fs::write(temp.join(changed), b"unexpected bytes").unwrap();
                assert_eq!(op.recovery(), Recovery::Manual);
                assert!(op.record(Phase::SwitchIntent).is_err());
                assert!(temp.join(".trp-transaction/new").exists() && temp.join(".trp-transaction/old").exists());
            }
        }
        #[test]
        fn failed_append_never_overwrites_evidence_or_permits_further_steps() {
            let temp = crate::db::TestDir::new("transaction-write-failure"); let mut op = fixture(&temp);
            let path = temp.join(".trp-transaction/0001.json"); std::fs::write(&path, b"partial record").unwrap();
            assert!(op.record(Phase::SwitchIntent).is_err()); assert_eq!(op.recovery(), Recovery::Manual);
            assert!(op.record(Phase::SwitchIntent).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), b"partial record"); drop(op);
            assert!(Operation::resume(root(&temp)).is_err());
            assert_eq!(std::fs::read(temp.join("trunk-pro")).unwrap(), b"old executable");
        }
        #[test]
        fn corrupt_truncated_unknown_and_oversized_records_fail_closed() {
            for (i, bad) in [b"{".to_vec(), vec![b' '; MAX_RECORD as usize + 1],
                br#"{"schema":999}"#.to_vec(), br#"{"schema":1,"schema":1}"#.to_vec()].into_iter().enumerate() {
                let temp = crate::db::TestDir::new(&format!("transaction-bad-{i}")); let op = fixture(&temp); drop(op);
                std::fs::write(temp.join(".trp-transaction/0001.json"), bad).unwrap();
                assert!(Operation::resume(root(&temp)).is_err());
                assert_eq!(std::fs::read(temp.join("trunk-pro")).unwrap(), b"old executable");
                assert!(temp.join(".trp-transaction/0000.json").exists());
            }
            let temp = crate::db::TestDir::new("transaction-gap"); let mut op = fixture(&temp); op.record(Phase::SwitchIntent).unwrap(); drop(op);
            std::fs::rename(temp.join(".trp-transaction/0001.json"), temp.join(".trp-transaction/0002.json")).unwrap();
            assert!(Operation::resume(root(&temp)).is_err());
        }
        #[test]
        fn rejects_modified_record_chain_existing_transaction_and_symlink_targets() {
            let temp = crate::db::TestDir::new("transaction-chain"); let mut op = fixture(&temp); op.record(Phase::SwitchIntent).unwrap(); drop(op);
            let path = temp.join(".trp-transaction/0001.json");
            let mut record: Record = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap(); record.previous = Some("0".repeat(64));
            std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap(); assert!(Operation::resume(root(&temp)).is_err());
            assert!(Operation::begin(root(&temp), &prepare::tests::prepared(&temp)).is_err());
            let temp = crate::db::TestDir::new("transaction-symlink");
            std::fs::write(temp.join("external"), b"preserve").unwrap();
            std::os::unix::fs::symlink(temp.join("external"), temp.join("trunk-pro")).unwrap();
            assert!(Operation::begin(root(&temp), &prepare::tests::prepared(&temp)).is_err());
            assert_eq!(std::fs::read(temp.join("external")).unwrap(), b"preserve");
        }
    }
}
