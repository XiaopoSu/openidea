//! The API generations and change log of the source sets checked in *one*
//! outer Java build. Downstream source sets need not repeatedly parse the
//! upstream's full class graph. Never persist this memo or trust a path stamp
//! alone: another process can replace even a same-size, same-mtime record.
use super::{ApiLog, SetState, load_state};
use crate::compile::fingerprint::{GuardedFileKey, guarded_file, guarded_key};
use serde::de::DeserializeOwned;
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub(in crate::jbuild) struct ApiLogMemo {
    entries: Mutex<HashMap<PathBuf, (GuardedFileKey, Arc<ApiLog>)>>,
}

impl ApiLogMemo {
    fn lock_entries(&self) -> Option<std::sync::MutexGuard<'_, HashMap<PathBuf, (GuardedFileKey, Arc<ApiLog>)>>> {
        match self.entries.lock() {
            Ok(guard) => Some(guard),
            Err(poisoned) => {
                // Disposable in-memory memo: discard everything after a panic
                // rather than trusting partially updated state.
                poisoned.into_inner().clear();
                self.entries.clear_poison();
                None
            }
        }
    }

    fn forget(&self, path: &Path) {
        if let Some(mut entries) = self.lock_entries() {
            entries.remove(path);
        }
    }

    /// Start checking a source set. Capture the identity from the very handle
    /// we deserialize, so a later atomic replacement cannot bind an old graph
    /// to a new file. A changed/unsupported handle always takes the original
    /// read path without enabling reuse.
    pub fn load_set_state(&self, path: &Path) -> (Option<SetState>, Option<GuardedFileKey>) {
        // This source set is about to be checked (and may clear, restamp, or
        // replace the record). Any earlier observed generation is invalid.
        self.forget(path);
        let Some((mut file, before)) = guarded_file(path) else { return (load_state(path), None) };
        let state = read_json(&mut file);
        if guarded_key(&file).as_ref() != Some(&before) {
            return (load_state(path), None);
        }
        let key = state.is_some().then_some(before);
        (state, key)
    }

    /// Publish from the full SetState the source set just validated, without
    /// rereading its graph. Only the unchanged-state branch may use this: a
    /// write must remain invalidated, so the first downstream reader observes
    /// the actual new file and subsequent readers may share its log.
    pub fn remember_loaded(&self, path: &Path, state: &SetState, key: Option<GuardedFileKey>) {
        let Some(key) = key else { return };
        let log = Arc::new(ApiLog { generation: state.generation, changes: state.changes.clone() });
        if let Some(mut entries) = self.lock_entries() {
            entries.insert(path.to_path_buf(), (key, log));
        }
    }

    /// `(log, reused)`; on unsupported volumes or while a writer owns the file,
    /// read it as before and decline memoization. A failed parse/removal never
    /// leaves a stale entry available.
    pub fn read(&self, path: &Path) -> (Option<Arc<ApiLog>>, bool) {
        let Some((mut file, before)) = guarded_file(path) else {
            self.forget(path);
            return (ApiLog::load(path).map(Arc::new), false);
        };
        if let Some(entries) = self.lock_entries()
            && let Some((key, log)) = entries.get(path)
            && key == &before
        {
            return (Some(log.clone()), true);
        }
        self.forget(path);
        let log: Option<ApiLog> = read_json(&mut file);
        if guarded_key(&file).as_ref() != Some(&before) {
            return (ApiLog::load(path).map(Arc::new), false);
        }
        let Some(log) = log.map(Arc::new) else { return (None, false) };
        if let Some(mut entries) = self.lock_entries() {
            entries.insert(path.to_path_buf(), (before, log.clone()));
        }
        (Some(log), false)
    }
}

fn read_json<T: DeserializeOwned>(file: &mut File) -> Option<T> {
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{Duration, Instant};

    fn state(generation: u64) -> SetState {
        SetState { generation, success: true, ..Default::default() }
    }

    fn write(path: &Path, state: &SetState) {
        super::super::super::model::write_json(path, state).unwrap();
    }

    #[test]
    fn api_log_memo_reuses_the_already_loaded_set_state() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("compile.json");
        write(&path, &state(100));
        let memo = ApiLogMemo::default();
        let (loaded, key) = memo.load_set_state(&path);
        let supported = key.is_some();
        memo.remember_loaded(&path, &loaded.unwrap(), key);
        let (first, reused) = memo.read(&path);
        let (second, reused_again) = memo.read(&path);
        assert_eq!(first.as_ref().unwrap().generation, 100);
        assert_eq!(second.as_ref().unwrap().generation, 100);
        if supported {
            assert!(reused && reused_again);
            assert!(Arc::ptr_eq(&first.unwrap(), &second.unwrap()));
        } else {
            assert!(!reused && !reused_again, "unsupported volumes must not reuse state");
        }
    }

    #[test]
    fn api_log_memo_detects_replaced_or_mtime_preserving_records() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("compile.json");
        write(&path, &state(100));
        let memo = ApiLogMemo::default();
        assert_eq!(memo.read(&path).0.unwrap().generation, 100);
        let original = fs::metadata(&path).unwrap();
        // An atomic replacement with identical byte count and restored mtime
        // still has a different file identity.
        write(&path, &state(200));
        fs::File::options().write(true).open(&path).unwrap().set_modified(original.modified().unwrap()).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), original.len());
        let (log, reused) = memo.read(&path);
        assert_eq!(log.unwrap().generation, 200);
        assert!(!reused);
        // An in-place edit must also invalidate even if identity, size, and
        // last-write time are retained. Wait until the guarded file key
        // (including ChangeTime/ctime) actually advances instead of assuming a
        // fixed sleep crosses a filesystem clock tick.
        let before = guarded_file(&path).map(|(_, key)| key);
        let edited = serde_json::to_vec(&state(300)).unwrap();
        let write_in_place = || {
            fs::write(&path, &edited).unwrap();
            fs::File::options().write(true).open(&path).unwrap().set_modified(original.modified().unwrap()).unwrap();
            assert_eq!(fs::metadata(&path).unwrap().len(), original.len());
        };
        write_in_place();
        if let Some(before) = before {
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut changed = guarded_file(&path).is_some_and(|(_, key)| key != before);
            while !changed && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
                write_in_place();
                changed = guarded_file(&path).is_some_and(|(_, key)| key != before);
            }
            assert!(changed, "filesystem change time did not advance after in-place rewrite");
        }
        let (log, reused) = memo.read(&path);
        assert_eq!(log.unwrap().generation, 300);
        assert!(!reused);
    }

    #[test]
    fn api_log_memo_drops_corrupt_and_missing_records() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("compile.json");
        write(&path, &state(100));
        let memo = ApiLogMemo::default();
        assert_eq!(memo.read(&path).0.unwrap().generation, 100);
        fs::write(&path, "invalid state").unwrap();
        assert!(memo.read(&path).0.is_none());
        fs::remove_file(&path).unwrap();
        assert!(memo.read(&path).0.is_none());
        assert!(memo.entries.lock().unwrap().is_empty());
        write(&path, &state(200));
        let (log, reused) = memo.read(&path);
        assert_eq!(log.unwrap().generation, 200);
        assert!(!reused);
    }

    #[test]
    fn api_log_memo_never_relabels_a_producer_generation_after_replacement() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("compile.json");
        write(&path, &state(100));
        let memo = ApiLogMemo::default();
        let (loaded, key) = memo.load_set_state(&path);
        // Simulate another producer writing between our load and cache publish.
        write(&path, &state(200));
        memo.remember_loaded(&path, &loaded.unwrap(), key);
        let (log, reused) = memo.read(&path);
        assert_eq!(log.unwrap().generation, 200);
        assert!(!reused);
        // Checking this producer again invalidates its old entry, whether or
        // not the successful compilation changes its generation.
        let (loaded, _) = memo.load_set_state(&path);
        assert_eq!(loaded.unwrap().generation, 200);
        assert!(memo.entries.lock().unwrap().is_empty());
        write(&path, &state(300));
        let (log, reused) = memo.read(&path);
        assert_eq!(log.unwrap().generation, 300);
        assert!(!reused);
    }

    #[test]
    fn api_log_memo_clears_entries_and_recovers_after_poison() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("compile.json");
        write(&path, &state(100));
        let memo = ApiLogMemo::default();
        assert_eq!(memo.read(&path).0.unwrap().generation, 100);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = memo.entries.lock().unwrap();
            panic!("simulated worker panic");
        }));
        assert!(memo.entries.is_poisoned());
        let (log, reused) = memo.read(&path);
        assert_eq!(log.unwrap().generation, 100);
        assert!(!reused);
        assert!(!memo.entries.is_poisoned());
        let (log, reused) = memo.read(&path);
        assert_eq!(log.unwrap().generation, 100);
        if guarded_file(&path).is_some() {
            assert!(reused);
        }
    }
}
