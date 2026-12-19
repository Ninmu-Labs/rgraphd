use crate::bare_cache::DiskCache;
use crate::git::{oid_to_bytes, walk_gix_tree};
use crate::parse::{extract_facts, extract_spanned};
use crate::resolve::build_csr_snapshot;
use crate::store::{BlobStore, GraphSnapshot, write_atomic};
use crate::types::{EdgeKind, FLAG_IS_TEST, Lang, RawSymbol, SymKind, hex_encode};
use anyhow::{Context, Result, ensure};
use parking_lot::{Condvar, Mutex};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const RESULT_LIMIT: usize = 512;

#[derive(Deserialize)]
pub(crate) struct RepoRef {
    pub repo_id: String,
    pub storage_path: String,
}

#[derive(Deserialize)]
pub(crate) struct Hunk {
    start_line: u32,
    end_line: u32,
}

pub(crate) struct MappedSnapshot {
    inner: Option<GraphSnapshot>,
    disk: Arc<Mutex<DiskCache>>,
    entry_id: u64,
}

impl std::ops::Deref for MappedSnapshot {
    type Target = GraphSnapshot;

    fn deref(&self) -> &Self::Target {
        self.inner.as_ref().expect("snapshot available until drop")
    }
}

impl Drop for MappedSnapshot {
    fn drop(&mut self) {
        // Release the memory mapping first so the kernel can reclaim unlinked blocks
        // before crediting the bytes back to DiskCache.
        drop(self.inner.take());
        self.disk.lock().unpin(self.entry_id);
    }
}

pub(crate) struct Index {
    pub root: PathBuf,
    disk: Arc<Mutex<DiskCache>>,
    cache_bytes: usize,
    cold_indexes: ColdIndexes,
    locks: Vec<Mutex<()>>,
    snapshots: Mutex<lru::LruCache<String, Arc<MappedSnapshot>>>,
}

impl Index {
    pub fn new(
        root: PathBuf,
        disk: DiskCache,
        cache_bytes: usize,
        capacity: NonZeroUsize,
        max_concurrent_indexes: NonZeroUsize,
    ) -> Self {
        Self {
            root,
            disk: Arc::new(Mutex::new(disk)),
            cache_bytes,
            cold_indexes: ColdIndexes {
                available: Mutex::new(max_concurrent_indexes.get()),
                ready: Condvar::new(),
            },
            locks: (0..64).map(|_| Mutex::new(())).collect(),
            snapshots: Mutex::new(lru::LruCache::new(capacity)),
        }
    }

    fn lock(&self, id: &str) -> parking_lot::MutexGuard<'_, ()> {
        self.locks[(crate::types::fnv1a_64(id.as_bytes()) % 64) as usize].lock()
    }

    pub fn open(&self, request: &RepoRef) -> Result<gix::Repository> {
        validate_id(&request.repo_id)?;
        validate_path(&request.storage_path)?;
        let path = self.root.join(&request.storage_path).canonicalize()?;
        ensure!(
            path != self.root && path.starts_with(&self.root),
            "repository outside root"
        );
        let repo = gix::open_opts(&path, gix::open::Options::isolated().open_path_as_is(true))?;
        ensure!(
            repo.is_bare() && repo.git_dir() == path,
            "expected bare repository"
        );
        Ok(repo)
    }

    pub fn snapshot(
        &self,
        id: &str,
        repo: &gix::Repository,
        oid: &str,
    ) -> Result<Arc<MappedSnapshot>> {
        validate_oid(oid)?;
        let oid = oid.to_ascii_lowercase();
        let _guard = self.lock(id);
        let filename = format!("{oid}.csr");
        if let Some(snapshot) = self.snapshots.lock().get(id)
            && snapshot.repo_root == repo.git_dir()
            && snapshot
                .path
                .file_name()
                .is_some_and(|name| name == filename.as_str())
        {
            return Ok(Arc::clone(snapshot));
        }
        let (dir, path, hit) = {
            let mut disk = self.disk.lock();
            let dir = disk.repo_dir(id)?;
            let path = dir.join(filename);
            if disk.has(&path) {
                let mapped = self.open_pinned(&mut disk, id, repo.git_dir(), path.clone())?;
                if mapped.has_module_import_index() {
                    (dir, path, Some(mapped))
                } else {
                    let evict = disk.evict(&path);
                    // Drop `disk` before `mapped` even on eviction failure to avoid self-deadlock.
                    drop(disk);
                    drop(mapped);
                    evict?;
                    let disk = self.disk.lock();
                    (disk.repo_dir(id)?, path, None)
                }
            } else {
                (dir, path, None)
            }
        };
        if let Some(mapped) = hit {
            lookup_commit(repo, &oid)?.tree()?;
            return Ok(self.remember(id, mapped));
        }

        let _permit = self.cold_indexes.acquire();
        let tree = lookup_commit(repo, &oid)?.tree()?;
        let mut entries = Vec::new();
        let mut object_ids = HashMap::new();
        walk_gix_tree(repo, &tree, "", &mut entries, &mut |key, oid| {
            object_ids.insert(key, oid);
        })?;
        entries.sort_unstable_by(|a, b| a.rel_path.cmp(&b.rel_path));
        let store_dir = if oid.len() == 64 {
            dir.join("sha256")
        } else {
            dir
        };
        let store_path = store_dir.join("store.redb");
        let keys: Vec<_> = entries.iter().map(|e| (e.blob_hash, e.lang)).collect();
        let mut facts = {
            let disk = self.disk.lock();
            if disk.has(&store_path) {
                BlobStore::open_bare(&store_dir, self.cache_bytes)?.get_facts_batch(&keys)?
            } else {
                HashMap::new()
            }
        };
        let mut fresh = Vec::new();
        for (hash, lang) in keys {
            if let std::collections::hash_map::Entry::Vacant(entry) = facts.entry((hash, lang)) {
                let source = repo.find_object(object_ids[&hash])?.try_into_blob()?;
                entry.insert(extract_facts(lang, &source.data));
                fresh.push((hash, lang));
            }
        }
        drop(object_ids);
        if !fresh.is_empty() {
            let mut evicted_idle = Vec::new();
            let (accounted, result) = {
                let mut disk = self.disk.lock();
                let allowance = disk.blob_write_allowance(&store_path)?;
                let mut encoded_bytes = 0;
                let mut cacheable = Vec::new();
                for key in fresh {
                    encoded_bytes += bincode::serialized_size(&facts[&key])? + 64;
                    if encoded_bytes > allowance {
                        break;
                    }
                    cacheable.push(key);
                }
                if !cacheable.is_empty() {
                    let result =
                        BlobStore::open_bare(&store_dir, self.cache_bytes).and_then(|store| {
                            store.put_facts(cacheable.into_iter().map(|key| (key, &facts[&key])))
                        });
                    let accounted = disk.update_blob_store(&store_path);
                    evicted_idle = self.detach_evicted_snapshots(&disk);
                    (accounted, result)
                } else {
                    (Ok(()), Ok(()))
                }
            };
            drop(evicted_idle);
            accounted?;
            result?;
        }
        let commit = oid_to_bytes(gix::ObjectId::from_hex(oid.as_bytes())?);
        let builder = build_csr_snapshot(commit, &entries, &facts);
        drop(facts);
        drop(entries);
        let mapped = self.write_with_reclaim(
            &path,
            builder.disk_size(),
            || builder.write_atomic(&path),
            |disk| self.open_pinned(disk, id, repo.git_dir(), path.clone()),
        )?;
        Ok(self.remember(id, mapped))
    }

    fn open_pinned(
        &self,
        disk: &mut DiskCache,
        id: &str,
        repo_root: &Path,
        path: PathBuf,
    ) -> Result<MappedSnapshot> {
        let entry_id = disk.pin(&path)?;
        match GraphSnapshot::open(id.into(), repo_root.into(), path) {
            Ok(inner) => Ok(MappedSnapshot {
                inner: Some(inner),
                disk: Arc::clone(&self.disk),
                entry_id,
            }),
            Err(error) => {
                disk.unpin(entry_id);
                Err(error)
            }
        }
    }

    fn write_with_reclaim<T>(
        &self,
        path: &Path,
        bytes: u64,
        mut write: impl FnMut() -> Result<()>,
        after: impl FnOnce(&mut DiskCache) -> Result<T>,
    ) -> Result<T> {
        if self.disk.lock().needs_trim(bytes, Some(path)) {
            self.reclaim_idle_snapshots();
        }
        for attempt in 0..2 {
            let (saved, evicted_idle): (Result<()>, _) = {
                let mut disk = self.disk.lock();
                let saved = disk.write(path, bytes, &mut write);
                let evicted_idle = self.detach_evicted_snapshots(&disk);
                match saved {
                    Ok(()) => {
                        let value = after(&mut disk);
                        drop(disk);
                        drop(evicted_idle);
                        return value;
                    }
                    Err(error) => (Err(error), evicted_idle),
                }
            };
            drop(evicted_idle);
            if attempt == 0 && self.reclaim_idle_snapshots() {
                continue;
            }
            return Err(saved.unwrap_err());
        }
        unreachable!()
    }

    fn reclaim_idle_snapshots(&self) -> bool {
        let idle: Vec<Arc<MappedSnapshot>> = {
            let mut snapshots = self.snapshots.lock();
            let keys: Vec<String> = snapshots
                .iter()
                .filter(|(_, snapshot)| Arc::strong_count(snapshot) == 1)
                .map(|(id, _)| id.clone())
                .collect();
            keys.into_iter()
                .filter_map(|id| snapshots.pop(&id))
                .collect()
        };
        let reclaimed = !idle.is_empty();
        drop(idle);
        reclaimed
    }

    fn remember(&self, id: &str, snapshot: MappedSnapshot) -> Arc<MappedSnapshot> {
        let snapshot = Arc::new(snapshot);
        // Use `push` so any LRU-displaced mapping drops after releasing `self.snapshots`.
        let displaced = self.snapshots.lock().push(id.into(), Arc::clone(&snapshot));
        drop(displaced);
        snapshot
    }

    fn detach_evicted_snapshots(&self, disk: &DiskCache) -> Vec<Arc<MappedSnapshot>> {
        let mut snapshots = self.snapshots.lock();
        let evicted: Vec<_> = snapshots
            .iter()
            .filter(|(_, snapshot)| !disk.has(&snapshot.path))
            .map(|(id, _)| id.clone())
            .collect();
        evicted
            .into_iter()
            .filter_map(|id| snapshots.pop(&id))
            .collect()
    }

    pub fn persist_scip(&self, id: &str, oid: &str, bytes: &[u8]) -> Result<()> {
        let destination = self
            .disk
            .lock()
            .repo_dir(id)?
            .join(format!("{}.scip", oid.to_ascii_lowercase()));
        self.write_with_reclaim(
            &destination,
            bytes.len() as u64,
            || write_atomic(&destination, "scip.tmp", |file| file.write_all(bytes)),
            |_| Ok(()),
        )
    }
}

struct ColdIndexes {
    available: Mutex<usize>,
    ready: Condvar,
}

impl ColdIndexes {
    fn acquire(&self) -> ColdIndexPermit<'_> {
        let mut available = self.available.lock();
        while *available == 0 {
            self.ready.wait(&mut available);
        }
        *available -= 1;
        ColdIndexPermit(self)
    }
}

struct ColdIndexPermit<'a>(&'a ColdIndexes);

impl Drop for ColdIndexPermit<'_> {
    fn drop(&mut self) {
        *self.0.available.lock() += 1;
        self.0.ready.notify_one();
    }
}

pub(crate) fn validate_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id.len() <= 64
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "invalid repository ID"
    );
    Ok(())
}

pub(crate) fn validate_path(path: &str) -> Result<()> {
    ensure!(
        !path.contains(['\\', '\0']) && path.split('/').all(|p| !matches!(p, "" | "." | "..")),
        "invalid relative path"
    );
    Ok(())
}

pub(crate) fn validate_oid(oid: &str) -> Result<()> {
    ensure!(
        matches!(oid.len(), 40 | 64)
            && oid.bytes().all(|b| b.is_ascii_hexdigit())
            && !oid.bytes().all(|b| b == b'0'),
        "invalid commit OID"
    );
    Ok(())
}

fn validate_repo_oid(repo: &gix::Repository, oid: &str) -> Result<()> {
    validate_oid(oid)?;
    ensure!(
        oid.len() == repo.object_hash().len_in_hex(),
        "commit OID length does not match repository object format"
    );
    Ok(())
}

fn lookup_commit<'a>(repo: &'a gix::Repository, oid: &str) -> Result<gix::Commit<'a>> {
    validate_repo_oid(repo, oid)?;
    let oid = gix::ObjectId::from_hex(oid.as_bytes())?;
    Ok(repo.find_object(oid)?.try_into_commit()?)
}

fn blob(tree: &gix::Tree<'_>, path: &str) -> Result<Option<Vec<u8>>> {
    let Some(entry) = tree.lookup_entry_by_path(path)? else {
        return Ok(None);
    };
    if !entry.mode().is_blob() {
        return Ok(None);
    }
    Ok(Some(entry.object()?.try_into_blob()?.take_data()))
}

fn qualified(path: &str, qual: &str) -> String {
    let (stem, ext) = path.rsplit_once('.').unwrap_or((path, ""));
    if ext == "rs" {
        let module = stem.strip_prefix("src/").unwrap_or(stem);
        let module = module.strip_suffix("/mod").unwrap_or(module);
        if matches!(module, "lib" | "main") {
            format!("crate::{qual}")
        } else {
            format!("crate::{}::{qual}", module.replace('/', "::"))
        }
    } else {
        format!("{}::{qual}", stem.replace('/', "::"))
    }
}

fn symbol_name(symbol: &RawSymbol) -> String {
    match &symbol.parent {
        Some(parent) => format!("{parent}::{}", symbol.name),
        None => symbol.name.clone(),
    }
}

fn normalized(lines: &[&[u8]], start: u32, end: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    for line in lines
        .iter()
        .take(end as usize)
        .skip(start.saturating_sub(1) as usize)
    {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        bytes.extend_from_slice(line);
        bytes.push(b'\n');
    }
    bytes
}

fn normalize_source(bytes: &[u8]) -> Vec<u8> {
    let mut normalized = Vec::new();
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        if let Some(line) = line.strip_suffix(b"\r\n") {
            normalized.extend_from_slice(line);
            normalized.push(b'\n');
        } else {
            normalized.extend_from_slice(line);
        }
    }
    normalized
}

#[derive(PartialEq, Eq)]
struct SymbolFingerprint {
    kind: SymKind,
    exported: bool,
    signature: String,
    source: Vec<u8>,
}

fn fingerprints(path: &str, source: &[u8]) -> BTreeMap<String, Vec<SymbolFingerprint>> {
    let Some(lang) = Lang::from_path(Path::new(path)) else {
        return BTreeMap::new();
    };
    let (facts, ranges) = extract_spanned(lang, source);
    let mut result = BTreeMap::<_, Vec<_>>::new();
    for (symbol, range) in facts.symbols.into_iter().zip(ranges) {
        result
            .entry(symbol_name(&symbol))
            .or_default()
            .push(SymbolFingerprint {
                kind: symbol.kind,
                exported: symbol.exported,
                signature: symbol.signature,
                source: normalize_source(&source[range]),
            });
    }
    result
}

const EMPTY_TREE_SHA1: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const EMPTY_TREE_SHA256: &str = "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321";

fn is_empty_tree(repo: &gix::Repository, oid: &str) -> bool {
    match repo.object_hash() {
        gix::hash::Kind::Sha1 => oid.eq_ignore_ascii_case(EMPTY_TREE_SHA1),
        gix::hash::Kind::Sha256 => oid.eq_ignore_ascii_case(EMPTY_TREE_SHA256),
        _ => false,
    }
}

pub(crate) fn impact(
    index: &Index,
    repo_id: &str,
    repo: &gix::Repository,
    base_oid: &str,
    head_oid: &str,
    paths: &[String],
) -> Result<Value> {
    validate_repo_oid(repo, head_oid)?;
    validate_repo_oid(repo, base_oid)?;
    let head = lookup_commit(repo, head_oid)?.tree()?;
    let base = if is_empty_tree(repo, base_oid) {
        None
    } else {
        Some(lookup_commit(repo, base_oid)?.tree()?)
    };
    let snapshot = index.snapshot(repo_id, repo, head_oid)?;
    let mut changed = BTreeSet::new();
    let mut files = BTreeSet::new();
    let mut targets = BTreeSet::new();
    let mut pending = Vec::new();
    let mut modules = Vec::new();
    let mut deleted = Vec::new();
    for path in paths {
        validate_path(path)?;
        let before = match &base {
            Some(tree) => blob(tree, path)?,
            None => None,
        };
        let after = blob(&head, path)?;
        if before == after {
            continue;
        }
        let removed_file = after.is_none();
        let before = before
            .map(|bytes| fingerprints(path, &bytes))
            .unwrap_or_default();
        let after = after
            .map(|bytes| fingerprints(path, &bytes))
            .unwrap_or_default();
        let names: BTreeSet<&str> = before
            .keys()
            .chain(after.keys())
            .filter(|name| before.get(*name) != after.get(*name))
            .map(String::as_str)
            .collect();
        files.insert(path.clone());
        changed.extend(names.iter().map(|name| qualified(path, name)));
        pending.extend(seeds(&snapshot, path, &names));
        if !removed_file {
            modules.extend_from_slice(snapshot.files_importing_module(path));
        }
        let removed: BTreeSet<String> = names
            .into_iter()
            .filter(|name| !after.contains_key(*name))
            .map(str::to_owned)
            .collect();
        if removed_file || !removed.is_empty() {
            deleted.push((path, removed));
        }
    }
    let mut impacted = BTreeSet::new();
    traverse_impact(
        &snapshot,
        pending,
        modules,
        &changed,
        &mut impacted,
        &mut files,
        &mut targets,
    );
    // Drop the head snapshot before loading base so impact never pins both mappings at once.
    drop(snapshot);
    if !deleted.is_empty() {
        let base_snapshot = index.snapshot(repo_id, repo, base_oid)?;
        let mut pending = Vec::new();
        let mut modules = Vec::new();
        for (path, names) in deleted {
            let names = names.iter().map(String::as_str).collect();
            pending.extend(seeds(&base_snapshot, path, &names));
            modules.extend_from_slice(base_snapshot.files_importing_module(path));
        }
        traverse_impact(
            &base_snapshot,
            pending,
            modules,
            &changed,
            &mut impacted,
            &mut files,
            &mut targets,
        );
    }
    let mut manifests = HashSet::new();
    for path in &files {
        if path.starts_with("tests/")
            || path.contains("/tests/")
            || [".test.ts", ".test.tsx", ".test.js", ".test.jsx"]
                .iter()
                .any(|suffix| path.ends_with(suffix))
        {
            targets.insert(path.clone());
        }
        if path.ends_with(".rs") {
            for dir in Path::new(path).ancestors().skip(1) {
                let manifest = dir.join("Cargo.toml").to_string_lossy().into_owned();
                if !manifests.insert(manifest.clone()) {
                    break;
                }
                if let Some(bytes) = blob(&head, &manifest)?
                    && let Ok(source) = std::str::from_utf8(&bytes)
                    && let Ok(toml) = source.parse::<toml::Table>()
                    && let Some(name) = toml
                        .get("package")
                        .and_then(|pkg| pkg.get("name"))
                        .and_then(toml::Value::as_str)
                {
                    targets.insert(name.to_owned());
                    break;
                }
            }
        }
    }
    Ok(json!({
        "changed_symbols": capped(changed), "impacted_symbols": capped(impacted),
        "affected_files": capped(files), "affected_targets": capped(targets)
    }))
}

fn traverse_impact(
    graph: &GraphSnapshot,
    mut pending: Vec<u32>,
    mut modules: Vec<u32>,
    changed: &BTreeSet<String>,
    impacted: &mut BTreeSet<String>,
    files: &mut BTreeSet<String>,
    targets: &mut BTreeSet<String>,
) {
    let mut seen = HashSet::new();
    let mut imported = HashSet::new();
    while !pending.is_empty() || !modules.is_empty() {
        while let Some(file_id) = modules.pop() {
            if imported.insert(file_id) {
                let path = graph.file_path(file_id);
                files.insert(path.to_owned());
                let file = &graph.files()[file_id as usize];
                pending.extend(file.sym_start..file.sym_end);
                modules.extend_from_slice(graph.files_importing_module(path));
            }
        }
        let Some(id) = pending.pop() else { break };
        if !seen.insert(id) {
            continue;
        }
        let node = &graph.nodes()[id as usize];
        let path = graph.file_path(node.file_id);
        let name = qualified(path, graph.get_str(node.qual_str));
        if !changed.contains(&name) {
            impacted.insert(name.clone());
        }
        if node.flags & FLAG_IS_TEST != 0 {
            targets.insert(name);
        }
        files.insert(path.to_owned());
        modules.extend_from_slice(graph.files_importing_module(path));
        // The original name index provides an approximation for languages whose
        // imports are not resolved to repository-relative paths.
        if !matches!(
            Lang::from_path(Path::new(path)),
            Some(Lang::TypeScript | Lang::Tsx | Lang::JavaScript)
        ) {
            modules.extend(
                graph
                    .files_importing_name(graph.get_str(node.name_str))
                    .iter()
                    .copied()
                    .filter(|file| *file != node.file_id),
            );
        }
        pending.extend(
            graph
                .node_incoming(id)
                .iter()
                .filter(|edge| {
                    matches!(
                        edge.kind(),
                        EdgeKind::Calls | EdgeKind::References | EdgeKind::Imports
                    )
                })
                .map(|edge| edge.target),
        );
    }
}

fn seeds(graph: &GraphSnapshot, path: &str, names: &BTreeSet<&str>) -> Vec<u32> {
    let Some(id) = graph.find_file_by_path(path) else {
        return Vec::new();
    };
    let file = &graph.files()[id as usize];
    (file.sym_start..file.sym_end)
        .filter(|id| names.contains(graph.get_str(graph.nodes()[*id as usize].qual_str)))
        .collect()
}

fn capped(values: BTreeSet<String>) -> Vec<String> {
    values
        .into_iter()
        .take(RESULT_LIMIT)
        .map(|mut value| {
            value.truncate(value.floor_char_boundary(512));
            value
        })
        .collect()
}

pub(crate) fn hunk_symbols(
    repo: &gix::Repository,
    oid: &str,
    path: &str,
    hunks: &[Hunk],
) -> Result<Vec<Value>> {
    validate_path(path)?;
    let lang = Lang::from_path(Path::new(path)).context("unsupported source file")?;
    let tree = lookup_commit(repo, oid)?.tree()?;
    let source = blob(&tree, path)?.context("source file missing")?;
    let (facts, ranges) = extract_spanned(lang, &source);
    let lines: Vec<_> = source.split(|b| *b == b'\n').collect();
    let line_count = if source.is_empty() {
        0
    } else if source.ends_with(b"\n") {
        lines.len() - 1
    } else {
        lines.len()
    };
    hunks.iter().map(|hunk| {
        let Hunk { start_line, end_line } = *hunk;
        ensure!(
            start_line > 0 && end_line >= start_line && (end_line as usize) <= line_count,
            "invalid hunk: line range out of bounds"
        );
        let mut digest = Sha256::new();
        let mut names = BTreeSet::new();
        for (symbol, range) in facts.symbols.iter().zip(&ranges) {
            if symbol.start_line <= end_line && symbol.end_line >= start_line {
                let name = qualified(path, &symbol_name(symbol));
                let bytes = normalize_source(&source[range.clone()]);
                digest.update((name.len() as u64).to_be_bytes());
                digest.update(name.as_bytes());
                digest.update((bytes.len() as u64).to_be_bytes());
                digest.update(bytes);
                names.insert(name);
            }
        }
        let bytes = normalized(&lines, start_line, end_line);
        digest.update(bytes);
        Ok(json!({"start_line": start_line, "end_line": end_line, "symbols": names, "ast_hunk_sha256": hex_encode(&digest.finalize())}))
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn cold_index_permit_blocks_a_second_build_until_released() {
        let indexes = ColdIndexes {
            available: Mutex::new(1),
            ready: Condvar::new(),
        };
        let first = indexes.acquire();
        std::thread::scope(|scope| {
            let (starting, started) = mpsc::channel();
            let (acquired, acquired_rx) = mpsc::channel();
            let indexes = &indexes;
            scope.spawn(move || {
                starting.send(()).unwrap();
                let _second = indexes.acquire();
                acquired.send(()).unwrap();
            });
            started.recv().unwrap();
            let blocked = acquired_rx.recv_timeout(Duration::from_millis(30));
            drop(first);
            assert_eq!(blocked, Err(mpsc::RecvTimeoutError::Timeout));
            acquired_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        });
    }
}
