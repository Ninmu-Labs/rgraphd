use crate::bare_index::{validate_id, validate_oid};
use crate::types::EXTRACTOR_VERSION;
use anyhow::{Context, Result, ensure};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const RETAIN_PER_KIND: usize = 4;
// Account for the space a tiny file and its directory entries still occupy.
const MIN_FILE_CHARGE: u64 = 4096;

struct Entry {
    id: u64,
    bytes: u64,
    written: u64,
}

pub(crate) struct DiskCache {
    root: PathBuf,
    limit: u64,
    bytes: u64,
    sequence: u64,
    files: BTreeMap<PathBuf, Entry>,
    oldest: BTreeMap<u64, PathBuf>,
    pinned: BTreeMap<u64, (usize, u64)>,
    unlinked_pinned: BTreeMap<u64, u64>,
    _lock: File,
}

impl DiskCache {
    pub fn open(root: PathBuf, limit: u64) -> Result<Self> {
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join(".serve-bare.lock"))?;
        fs2::FileExt::try_lock_exclusive(&lock)
            .context("bare cache directory is already in use")?;
        let mut cache = Self {
            root,
            limit,
            bytes: 0,
            sequence: 0,
            files: BTreeMap::new(),
            oldest: BTreeMap::new(),
            pinned: BTreeMap::new(),
            unlinked_pinned: BTreeMap::new(),
            _lock: lock,
        };
        // Snapshots of another extractor version lack what this one finds.
        let stamp = cache.root.join(".extractor-version");
        let current = EXTRACTOR_VERSION.to_string();
        let outdated = fs::read_to_string(&stamp).ok().as_deref() != Some(current.as_str());
        let mut files = Vec::new();
        for repo in fs::read_dir(&cache.root)? {
            let repo = repo?;
            if !repo.file_type()?.is_dir()
                || !repo
                    .file_name()
                    .to_str()
                    .is_some_and(|name| validate_id(name).is_ok())
            {
                continue;
            }
            let dir = repo.path();
            for file in fs::read_dir(&dir)? {
                let file = file?;
                if file.file_type()?.is_file() {
                    let name = file.file_name();
                    let name = name.to_str().unwrap_or_default();
                    let oid = name.split('.').next().unwrap_or_default();
                    if validate_oid(oid).is_ok()
                        && (name.ends_with(".csr.tmp")
                            || name.ends_with(".scip.tmp")
                            || (outdated && &name[oid.len()..] == ".csr"))
                    {
                        fs::remove_file(file.path())?;
                    } else if name == "store.redb"
                        || (validate_oid(oid).is_ok()
                            && matches!(&name[oid.len()..], ".csr" | ".scip"))
                    {
                        let meta = file.metadata()?;
                        files.push((
                            meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                            file.path(),
                            meta.len(),
                        ));
                    }
                } else if file.file_name() == "sha256" && file.file_type()?.is_dir() {
                    let path = file.path().join("store.redb");
                    if let Ok(meta) = fs::symlink_metadata(&path)
                        && meta.is_file()
                    {
                        files.push((
                            meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                            path,
                            meta.len(),
                        ));
                    }
                    cache.remove_empty_dir(&file.path());
                }
            }
            cache.remove_empty_dir(&dir);
        }
        if outdated {
            fs::write(&stamp, current)?;
        }
        files.sort_unstable();
        for (_, path, bytes) in files {
            if bytes.max(MIN_FILE_CHARGE) > limit {
                cache.evict(&path)?;
                continue;
            }
            cache.record(&path, bytes);
            cache.retain_recent(&path)?;
            cache.trim(0, None)?;
        }
        Ok(cache)
    }

    pub fn repo_dir(&self, id: &str) -> Result<PathBuf> {
        let dir = self.root.join(id);
        Self::check_dir(&dir)?;
        Ok(dir)
    }

    pub fn check_dir(dir: &Path) -> Result<()> {
        match fs::symlink_metadata(dir) {
            Ok(meta) => ensure!(meta.is_dir(), "invalid bare cache directory"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    pub fn write(
        &mut self,
        path: &Path,
        bytes: u64,
        write: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        ensure!(
            bytes.max(MIN_FILE_CHARGE) <= self.limit,
            "artifact exceeds bare disk cache budget"
        );
        self.trim(bytes.max(MIN_FILE_CHARGE), Some(path))?;
        let result = write();
        if result.is_ok() {
            self.record(path, bytes);
            self.retain_recent(path)?;
        }
        if let Some(parent) = path.parent() {
            self.remove_empty_dir(parent);
        }
        result
    }

    // redb updates its file in place. Account for its final size once the handle is
    // closed, including after an unsuccessful write transaction.
    pub fn update_blob_store(&mut self, path: &Path) -> Result<()> {
        match fs::metadata(path) {
            Ok(meta) if meta.len() > self.limit / 2 => return self.evict(path),
            Ok(meta) => self.record(path, meta.len()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        self.trim(0, None)
    }

    pub fn blob_write_allowance(&self, path: &Path) -> Result<u64> {
        Self::check_dir(path.parent().context("missing blob store directory")?)?;
        match fs::symlink_metadata(path) {
            Ok(meta) => ensure!(meta.is_file(), "invalid blob store cache file"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        // Leave space for page allocation and the existing redb file.
        let current = self.files.get(path).map_or(0, |entry| entry.bytes);
        let free = self
            .limit
            .saturating_sub(self.bytes)
            .saturating_sub(64 * 1024);
        Ok((self.limit / 2).saturating_sub(current).min(free) / 4)
    }

    pub fn has(&self, path: &Path) -> bool {
        self.files.contains_key(path)
    }

    pub fn pin(&mut self, path: &Path) -> Result<u64> {
        let entry = self
            .files
            .get(path)
            .context("cannot pin untracked bare cache file")?;
        let slot = self.pinned.entry(entry.id).or_insert((0, entry.bytes));
        slot.0 += 1;
        Ok(entry.id)
    }

    pub fn unpin(&mut self, entry_id: u64) {
        let mut released = false;
        if let Some((count, _)) = self.pinned.get_mut(&entry_id) {
            *count -= 1;
            if *count == 0 {
                released = true;
            }
        }
        if released {
            self.pinned.remove(&entry_id);
            if let Some(bytes) = self.unlinked_pinned.remove(&entry_id) {
                self.bytes -= bytes;
            }
        }
    }

    pub fn needs_trim(&self, bytes: u64, replacing: Option<&Path>) -> bool {
        let replaced = replacing
            .and_then(|path| self.files.get(path))
            .filter(|entry| !self.pinned.contains_key(&entry.id))
            .map_or(0, |entry| entry.bytes);
        self.bytes - replaced + bytes.max(MIN_FILE_CHARGE) > self.limit
    }

    pub fn is_pinned(&self, path: &Path) -> bool {
        self.files
            .get(path)
            .is_some_and(|entry| self.pinned.contains_key(&entry.id))
    }

    pub fn evict(&mut self, path: &Path) -> Result<()> {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        if let Some(entry) = self.files.remove(path) {
            self.oldest.remove(&entry.written);
            if self.pinned.contains_key(&entry.id) {
                // Active memory mappings retain the unlinked inode's disk blocks until unmapped.
                self.unlinked_pinned.insert(entry.id, entry.bytes);
            } else {
                self.bytes -= entry.bytes;
            }
        }
        for dir in path.ancestors().skip(1).take_while(|dir| *dir != self.root) {
            self.remove_empty_dir(dir);
        }
        Ok(())
    }

    fn record(&mut self, path: &Path, bytes: u64) {
        let bytes = bytes.max(MIN_FILE_CHARGE);
        self.sequence += 1;
        let id = self.sequence;
        let entry = Entry {
            id,
            bytes,
            written: id,
        };
        let previous = self.files.insert(path.to_owned(), entry);
        self.bytes += bytes;
        if let Some(previous) = previous {
            self.oldest.remove(&previous.written);
            if self.pinned.contains_key(&previous.id) {
                self.unlinked_pinned.insert(previous.id, previous.bytes);
            } else {
                self.bytes -= previous.bytes;
            }
        }
        self.oldest.insert(id, path.to_owned());
    }

    fn retain_recent(&mut self, path: &Path) -> Result<()> {
        let extension = path.extension();
        if !extension.is_some_and(|ext| ext == "csr" || ext == "scip") {
            return Ok(());
        }
        let parent = path.parent().context("missing artifact directory")?;
        let mut siblings: Vec<_> = self
            .files
            .range(parent.to_owned()..)
            .take_while(|(other, _)| other.starts_with(parent))
            .filter(|(other, _)| other.parent() == Some(parent) && other.extension() == extension)
            .map(|(other, entry)| (entry.written, other.clone()))
            .collect();
        siblings.sort_unstable();
        let excess = siblings.len().saturating_sub(RETAIN_PER_KIND);
        for (_, old) in siblings.into_iter().take(excess) {
            self.evict(&old)?;
        }
        Ok(())
    }

    fn trim(&mut self, bytes: u64, replacing: Option<&Path>) -> Result<()> {
        let replaced = replacing
            .and_then(|path| self.files.get(path))
            .filter(|entry| !self.pinned.contains_key(&entry.id))
            .map_or(0, |entry| entry.bytes);
        while self.bytes - replaced + bytes > self.limit {
            let path = self
                .oldest
                .values()
                .find(|path| Some(path.as_path()) != replacing && !self.is_pinned(path))
                .context("bare cache budget exhausted")?
                .clone();
            self.evict(&path)?;
        }
        Ok(())
    }

    fn remove_empty_dir(&self, dir: &Path) {
        let _ = fs::remove_dir(dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshots_of_another_extractor_version_are_dropped() {
        let root = tempfile::tempdir().unwrap();
        let open = || DiskCache::open(root.path().to_path_buf(), 1 << 20).unwrap();
        let csr = root
            .path()
            .join("repo")
            .join(format!("{}.csr", "a".repeat(40)));
        let scip = csr.with_extension("scip");
        fs::create_dir_all(csr.parent().unwrap()).unwrap();
        fs::write(&csr, "old").unwrap();
        fs::write(&scip, "upload").unwrap();
        drop(open());
        assert!(!csr.exists() && scip.exists());
        fs::write(&csr, "new").unwrap();
        drop(open());
        assert!(csr.exists());
        fs::write(root.path().join(".extractor-version"), "0").unwrap();
        drop(open());
        assert!(!csr.exists() && scip.exists());
    }

    #[test]
    fn evicted_pinned_file_keeps_disk_charge_until_unpinned() {
        let root = tempfile::tempdir().unwrap();
        let mut cache = DiskCache::open(root.path().to_path_buf(), 12 * 1024).unwrap();
        let dir = cache.repo_dir("repo").unwrap();
        fs::create_dir_all(&dir).unwrap();
        let first = dir.join(format!("{}.csr", "a".repeat(40)));
        let second = dir.join(format!("{}.csr", "b".repeat(40)));

        cache
            .write(&first, 8 * 1024, || {
                fs::write(&first, vec![1u8; 8 * 1024])?;
                Ok(())
            })
            .unwrap();
        let pin = cache.pin(&first).unwrap();

        // While `first` is pinned by an active mmap, a second 8 KiB file cannot exceed the 12 KiB budget.
        assert!(
            cache
                .write(&second, 8 * 1024, || {
                    fs::write(&second, vec![2u8; 8 * 1024])?;
                    Ok(())
                })
                .is_err()
        );
        // Even if explicitly unlinked, its disk blocks remain charged until unpinned.
        cache.evict(&first).unwrap();
        assert!(
            cache
                .write(&second, 8 * 1024, || {
                    fs::write(&second, vec![2u8; 8 * 1024])?;
                    Ok(())
                })
                .is_err()
        );

        // Once the mapping drops, the bytes are credited back and `second` fits.
        cache.unpin(pin);
        cache
            .write(&second, 8 * 1024, || {
                fs::create_dir_all(&dir)?;
                fs::write(&second, vec![2u8; 8 * 1024])?;
                Ok(())
            })
            .unwrap();
    }
}
