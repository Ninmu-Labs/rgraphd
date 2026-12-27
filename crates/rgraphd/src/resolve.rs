//! Two-tier cross-file name resolution:
//! 1. Base graph CSR builder (anchored at HEAD / primary checkout).
//! 2. Lazy per-worktree overlay with bounded reverse-import invalidation and LRU cache.

use crate::git::{self, BaseFileEntry};
use crate::parse;
use crate::store::{
    BlobStore, EdgeRecord, FileRecord, GraphSnapshot, HashEntry, NodeRecord, SnapshotBuilder,
};
use crate::store::{MODULE_IMPORT_INDEX, module_import_hash};
use crate::types::{
    BlobHash, EdgeKind, FLAG_EXPORTED, FLAG_IS_TEST, FileFacts, Lang, SymKind, WorktreeManifest,
    blob_u32_id, fnv1a_64,
};
use anyhow::Result;
use lru::LruCache;
use parking_lot::Mutex;
use rayon::prelude::*;
use roaring::RoaringBitmap;
use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const MAX_OVERLAY_CACHE: usize = 64;
/// How long an overlay is served before its worktree is looked at again.
const OVERLAY_FRESH_TTL: Duration = Duration::from_secs(2);
const OVERLAY_IDLE_TTL: Duration = Duration::from_secs(600);

/// String interner used while building a CSR snapshot.
struct Interner {
    map: HashMap<String, u32>,
    data: Vec<u8>,
    offsets: Vec<u32>,
}

impl Interner {
    fn new() -> Self {
        let mut s = Self {
            map: HashMap::new(),
            data: Vec::new(),
            offsets: vec![0],
        };
        s.intern("");
        s
    }

    fn intern(&mut self, val: &str) -> u32 {
        if let Some(&id) = self.map.get(val) {
            return id;
        }
        let id = (self.offsets.len() - 1) as u32;
        self.data.extend_from_slice(val.as_bytes());
        self.offsets.push(self.data.len() as u32);
        self.map.insert(val.to_string(), id);
        id
    }
}

/// Index a repository at its HEAD using content-addressed `BlobStore` + bounded `rayon` pool,
/// then build and atomically write its immutable `mmap` CSR snapshot.
pub fn index_repository(
    repo_name: &str,
    repo_root: &Path,
    store: &BlobStore,
    snapshot_path: &Path,
    parse_pool: &rayon::ThreadPool,
) -> Result<(Arc<GraphSnapshot>, IndexStats)> {
    let t0 = Instant::now();
    let (commit_oid, mut entries) = git::list_base_files(repo_root)?;
    entries.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

    let keys: Vec<(BlobHash, Lang)> = entries.iter().map(|e| (e.blob_hash, e.lang)).collect();
    let mut cached = store.get_facts_batch(&keys)?;
    let cache_hits = cached.len();

    // Deduplicate uncached blobs so identical files are parsed once.
    let mut missing: Vec<(BlobHash, Lang, String)> = Vec::new();
    let mut seen_missing: HashSet<(BlobHash, Lang)> = HashSet::new();
    for e in &entries {
        if !cached.contains_key(&(e.blob_hash, e.lang))
            && seen_missing.insert((e.blob_hash, e.lang))
        {
            missing.push((e.blob_hash, e.lang, e.rel_path.clone()));
        }
    }

    // Parse missing blobs in parallel on the QOS_CLASS_UTILITY bounded rayon pool.
    // Open one `gix::Repository` per worker thread instead of once per file.
    let newly_parsed: Vec<(BlobHash, Lang, FileFacts)> = parse_pool.install(|| {
        missing
            .par_iter()
            .map_init(
                || gix::open(repo_root).ok(),
                |repo_opt, (hash, lang, rel_path)| {
                    let bytes = repo_opt
                        .as_ref()
                        .and_then(|r| git::read_blob_from_open_repo(r, *hash))
                        .or_else(|| std::fs::read(repo_root.join(rel_path)).ok())?;
                    let facts = parse::extract_facts(*lang, &bytes);
                    Some((*hash, *lang, facts))
                },
            )
            .flatten()
            .collect()
    });

    let parsed_count = newly_parsed.len();
    store.put_facts_batch(&newly_parsed)?;
    for (hash, lang, facts) in newly_parsed {
        cached.insert((hash, lang), facts);
    }

    let builder = build_csr_snapshot(commit_oid, &entries, &cached);
    let node_count = builder.nodes.len();
    let edge_count = builder.fwd_edges.len();
    builder.write_atomic(snapshot_path)?;

    let snap = Arc::new(GraphSnapshot::open(
        repo_name.to_string(),
        repo_root.to_path_buf(),
        snapshot_path.to_path_buf(),
    )?);

    Ok((
        snap,
        IndexStats {
            files: entries.len(),
            nodes: node_count,
            edges: edge_count,
            parsed_blobs: parsed_count,
            cached_blobs: cache_hits,
            elapsed_ms: t0.elapsed().as_millis() as u64,
        },
    ))
}

#[derive(Debug, Clone)]
pub struct IndexStats {
    pub files: usize,
    pub nodes: usize,
    pub edges: usize,
    pub parsed_blobs: usize,
    pub cached_blobs: usize,
    pub elapsed_ms: u64,
}

/// Pure function: resolve `FileFacts` across all files into a compact CSR `SnapshotBuilder`.
pub fn build_csr_snapshot(
    commit_oid: BlobHash,
    entries: &[BaseFileEntry],
    facts_map: &HashMap<(BlobHash, Lang), FileFacts>,
) -> SnapshotBuilder {
    let mut interner = Interner::new();
    let mut files = Vec::with_capacity(entries.len());
    let mut nodes = Vec::new();
    let mut name_index = Vec::new();
    let mut path_index = Vec::with_capacity(entries.len());

    // Resolution indices
    let mut by_name: HashMap<String, Vec<u32>> = HashMap::new();
    let mut by_qual: HashMap<String, Vec<u32>> = HashMap::new();
    let mut by_file_and_name: HashMap<(u32, String), u32> = HashMap::new();
    let mut rev_imports: HashMap<u64, Vec<u32>> = HashMap::new();
    rev_imports.insert(fnv1a_64(MODULE_IMPORT_INDEX), Vec::new());
    let file_paths: HashSet<_> = entries
        .iter()
        .map(|entry| entry.rel_path.as_str())
        .collect();
    let mut type_aliases: HashMap<String, String> = HashMap::new();
    let mut fn_return_types: HashMap<String, String> = HashMap::new();

    for (file_idx, entry) in entries.iter().enumerate() {
        let file_id = file_idx as u32;
        let path_str = interner.intern(&entry.rel_path);
        path_index.push(HashEntry {
            hash: fnv1a_64(entry.rel_path.as_bytes()),
            id: file_id,
            _pad: 0,
        });

        let sym_start = nodes.len() as u32;
        let facts = facts_map.get(&(entry.blob_hash, entry.lang));
        let line_count = facts.map_or(0, |f| f.line_count);

        if let Some(f) = facts {
            for sym in &f.symbols {
                let sym_id = nodes.len() as u32;
                let qual = match &sym.parent {
                    Some(p) if !p.is_empty() => format!("{p}::{}", sym.name),
                    _ => sym.name.clone(),
                };
                let name_str = interner.intern(&sym.name);
                let qual_str = interner.intern(&qual);
                let sig_str = interner.intern(&sym.signature);
                let doc_str = interner.intern(&sym.doc);
                let mut flags = 0u8;
                if sym.exported {
                    flags |= FLAG_EXPORTED;
                }
                if sym.is_test {
                    flags |= FLAG_IS_TEST;
                }
                nodes.push(NodeRecord {
                    file_id,
                    name_str,
                    qual_str,
                    sig_str,
                    doc_str,
                    start_line: sym.start_line,
                    end_line: sym.end_line,
                    kind: sym.kind as u8,
                    flags,
                    _pad: [0; 2],
                });
                name_index.push(HashEntry {
                    hash: fnv1a_64(sym.name.to_ascii_lowercase().as_bytes()),
                    id: sym_id,
                    _pad: 0,
                });
                by_name.entry(sym.name.clone()).or_default().push(sym_id);
                by_qual.entry(qual).or_default().push(sym_id);
                by_file_and_name.insert((file_id, sym.name.clone()), sym_id);
            }

            // Record reverse symbol-import index for O(affected) worktree invalidation.
            for imp in &f.imports {
                if matches!(entry.lang, Lang::JavaScript | Lang::TypeScript | Lang::Tsx)
                    && let Some(target) = relative_module(&entry.rel_path, &imp.path, &file_paths)
                {
                    rev_imports
                        .entry(module_import_hash(target))
                        .or_default()
                        .push(file_id);
                }
                for name in &imp.names {
                    rev_imports
                        .entry(fnv1a_64(name.as_bytes()))
                        .or_default()
                        .push(file_id);
                }
            }
            for (alias, target) in &f.type_aliases {
                type_aliases
                    .entry(alias.clone())
                    .or_insert_with(|| target.clone());
            }
            for (fn_name, ret_ty) in &f.fn_return_types {
                fn_return_types
                    .entry(fn_name.clone())
                    .or_insert_with(|| ret_ty.clone());
            }
        }

        let sym_end = nodes.len() as u32;
        files.push(FileRecord {
            path_str,
            sym_start,
            sym_end,
            line_count,
            blob_hash: entry.blob_hash,
            lang: entry.lang as u8,
            _pad: [0; 3],
        });
    }

    // Resolve edges across files.
    let num_nodes = nodes.len();
    let mut fwd_adj: Vec<Vec<EdgeRecord>> = vec![Vec::new(); num_nodes];
    let mut rev_adj: Vec<Vec<EdgeRecord>> = vec![Vec::new(); num_nodes];

    // Blood files by the last segment of their namespace: `rgraphd.text` is called as `text.split`.
    let mut blood_spaces: HashMap<&str, Vec<u32>> = HashMap::new();
    for (file_idx, entry) in entries.iter().enumerate() {
        if entry.lang == Lang::Blood
            && let Some(f) = facts_map.get(&(entry.blob_hash, entry.lang))
        {
            for sym in f.symbols.iter().filter(|s| s.kind == SymKind::Module) {
                let last = sym.name.rsplit('.').next().unwrap_or(&sym.name);
                blood_spaces.entry(last).or_default().push(file_idx as u32);
            }
        }
    }

    for (file_idx, entry) in entries.iter().enumerate() {
        let file_id = file_idx as u32;
        let sym_start = files[file_idx].sym_start;
        let Some(f) = facts_map.get(&(entry.blob_hash, entry.lang)) else {
            continue;
        };

        // Collect imported names in this file for scope-preferential disambiguation.
        let imported_names: HashSet<&str> = f
            .imports
            .iter()
            .flat_map(|i| i.names.iter().map(String::as_str))
            .collect();

        for r in &f.refs {
            let Some(from_local) = r.from_sym else {
                // Impl edges (`impl Trait for Type`) may be at file scope; attach to Type symbol.
                if r.kind == EdgeKind::Implements
                    && let Some(ref impl_type) = r.qualifier
                    && let Some(&from_id) = by_file_and_name
                        .get(&(file_id, impl_type.clone()))
                        .or_else(|| by_name.get(impl_type).and_then(|v| v.first()))
                    && let Some(target_id) = resolve_target(
                        &r.target_name,
                        None,
                        file_id,
                        &imported_names,
                        &by_file_and_name,
                        &by_qual,
                        &by_name,
                    )
                {
                    fwd_adj[from_id as usize].push(EdgeRecord::new(target_id, r.kind, r.line));
                    rev_adj[target_id as usize].push(EdgeRecord::new(from_id, r.kind, r.line));
                }
                continue;
            };
            let from_id = sym_start + from_local;
            if (from_id as usize) >= num_nodes {
                continue;
            }
            let norm_qual = r.qualifier.as_deref().map(|q| {
                let base = if let Some(fn_name) = q.strip_prefix("@ret:") {
                    fn_return_types
                        .get(fn_name)
                        .map(String::as_str)
                        .unwrap_or(q)
                } else {
                    q
                };
                resolve_type_alias(base, &type_aliases)
            });
            // A namespace in front says where to look, even if a symbol has the same name.
            let spaces = match norm_qual.as_deref() {
                Some(q) if entry.lang == Lang::Blood => blood_spaces.get(q),
                _ => None,
            };
            let target = match spaces {
                Some(ids) => ids
                    .iter()
                    .find_map(|&id| by_file_and_name.get(&(id, r.target_name.clone())).copied()),
                None => resolve_target(
                    &r.target_name,
                    norm_qual.as_deref(),
                    file_id,
                    &imported_names,
                    &by_file_and_name,
                    &by_qual,
                    &by_name,
                ),
            };
            if let Some(target_id) = target
                && target_id != from_id
            {
                fwd_adj[from_id as usize].push(EdgeRecord::new(target_id, r.kind, r.line));
                rev_adj[target_id as usize].push(EdgeRecord::new(from_id, r.kind, r.line));
            }
        }
    }

    // Deduplicate edges per node and flatten to CSR.
    let (fwd_offsets, fwd_edges) = flatten_csr(fwd_adj);
    let (rev_offsets, rev_edges) = flatten_csr(rev_adj);

    name_index.sort_unstable_by_key(|e| (e.hash, e.id));
    path_index.sort_unstable_by_key(|e| (e.hash, e.id));

    // Flatten reverse import index into sorted CSR.
    let mut rev_imp_keys: Vec<u64> = rev_imports.keys().copied().collect();
    rev_imp_keys.sort_unstable();
    let mut rev_imp_index = Vec::with_capacity(rev_imp_keys.len());
    let mut rev_imp_files = Vec::new();
    for h in rev_imp_keys {
        let start = rev_imp_files.len() as u32;
        rev_imp_index.push(HashEntry {
            hash: h,
            id: start,
            _pad: 0,
        });
        if let Some(mut fids) = rev_imports.remove(&h) {
            fids.sort_unstable();
            fids.dedup();
            rev_imp_files.extend_from_slice(&fids);
        }
    }

    SnapshotBuilder {
        commit_oid,
        str_data: interner.data,
        str_offsets: interner.offsets,
        files,
        nodes,
        fwd_offsets,
        fwd_edges,
        rev_offsets,
        rev_edges,
        name_index,
        path_index,
        rev_imp_index,
        rev_imp_files,
    }
}

fn relative_module<'a>(
    importer: &str,
    specifier: &str,
    paths: &HashSet<&'a str>,
) -> Option<&'a str> {
    if specifier != "."
        && specifier != ".."
        && !specifier.starts_with("./")
        && !specifier.starts_with("../")
    {
        return None;
    }
    let mut parts: Vec<_> = importer.split('/').collect();
    parts.pop();
    for part in specifier.split('/') {
        match part {
            "." | "" => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    let dir_only = specifier == "."
        || specifier == ".."
        || specifier.ends_with('/')
        || specifier.ends_with("/.")
        || specifier.ends_with("/..");
    let path = parts.join("/");
    if !path.is_empty() && !dir_only {
        if let Some(&target) = paths.get(path.as_str()) {
            return Some(target);
        }
        let stem = path
            .strip_suffix(".js")
            .or_else(|| path.strip_suffix(".jsx"))
            .unwrap_or(&path);
        for extension in ["ts", "tsx", "js", "jsx", "mjs", "cjs"] {
            if let Some(&target) = paths.get(format!("{stem}.{extension}").as_str()) {
                return Some(target);
            }
        }
    }
    for extension in ["ts", "tsx", "js", "jsx", "mjs", "cjs"] {
        let candidate = if path.is_empty() {
            format!("index.{extension}")
        } else {
            format!("{path}/index.{extension}")
        };
        if let Some(&target) = paths.get(candidate.as_str()) {
            return Some(target);
        }
    }
    None
}

fn resolve_type_alias(ty: &str, aliases: &HashMap<String, String>) -> String {
    let mut cur = ty;
    for _ in 0..8 {
        if let Some(next) = aliases.get(cur) {
            cur = next.as_str();
        } else {
            break;
        }
    }
    cur.to_string()
}

fn resolve_target(
    name: &str,
    qualifier: Option<&str>,
    file_id: u32,
    imported_names: &HashSet<&str>,
    by_file_and_name: &HashMap<(u32, String), u32>,
    by_qual: &HashMap<String, Vec<u32>>,
    by_name: &HashMap<String, Vec<u32>>,
) -> Option<u32> {
    // 1. Exact qualified match (`Type::method` or `Trait::method` or `mod::func`).
    if let Some(q) = qualifier
        && !q.starts_with("@ret:")
    {
        let qual = format!("{q}::{name}");
        if let Some(ids) = by_qual.get(&qual) {
            return ids.first().copied();
        }
        // If `q` is a known type/trait symbol in the graph, do not fall back to an
        // unrelated type's method with the same name (prevents false positives on overloads).
        if by_name.contains_key(q) {
            return None;
        }
    }
    // 2. Same-file definition.
    if let Some(&id) = by_file_and_name.get(&(file_id, name.to_string())) {
        return Some(id);
    }
    // 3. Unique or imported global name (capped ambiguity to avoid noisy edges on `new`/`get`).
    let candidates = by_name.get(name)?;
    if candidates.len() == 1 {
        return Some(candidates[0]);
    }
    if imported_names.contains(name) && candidates.len() <= 8 {
        return Some(candidates[0]);
    }
    if qualifier.is_some() && candidates.len() <= 4 {
        return Some(candidates[0]);
    }
    None
}

fn flatten_csr(adj: Vec<Vec<EdgeRecord>>) -> (Vec<u32>, Vec<EdgeRecord>) {
    let mut offsets = Vec::with_capacity(adj.len() + 1);
    let mut edges = Vec::new();
    offsets.push(0);
    for mut list in adj {
        list.sort_unstable_by_key(|e| (e.target, e.kind_and_line));
        list.dedup_by_key(|e| (e.target, e.kind() as u8));
        edges.extend_from_slice(&list);
        offsets.push(edges.len() as u32);
    }
    (offsets, edges)
}

// -----------------------------------------------------------------------------
// Tier 2: Lazy per-worktree overlay + LRU cache
// -----------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct OverlaySymbol {
    pub id_str: String,
    pub path: String,
    pub name: String,
    pub qual_name: String,
    pub kind: SymKind,
    pub signature: String,
    pub doc: String,
    pub start_line: u32,
    pub end_line: u32,
    pub exported: bool,
    pub is_test: bool,
}

#[derive(Debug, Clone)]
pub struct OverlayEdge {
    pub from_id: String,
    pub to_id: String,
    pub kind: EdgeKind,
    pub line: u32,
}

/// Compact in-memory overlay for a single active worktree (typically a few KB).
pub struct WorktreeOverlay {
    pub worktree_root: PathBuf,
    pub base_commit: BlobHash,
    pub manifest: WorktreeManifest,
    /// Base `FileId`s whose outgoing edges are tombstoned and replaced by `overlay_edges`.
    pub tombstoned_files: RoaringBitmap,
    /// Active `blob_u32_id` bitmap for Tantivy text search filtering.
    pub active_blobs: RoaringBitmap,
    pub overlay_symbols: Vec<OverlaySymbol>,
    pub overlay_edges: Vec<OverlayEdge>,
    pub changed_symbol_summary: Vec<String>,
}

struct CachedOverlay {
    overlay: Arc<WorktreeOverlay>,
    /// `git::worktree_fingerprint` from just before the build; `None` if it was unknown.
    fingerprint: Option<u64>,
    /// When the overlay was last known to match the worktree.
    checked: Instant,
    last_used: Instant,
}

pub struct OverlayCache {
    /// By worktree and repo name: a repo can be tracked under two names, each with its own snapshot.
    lru: Mutex<LruCache<(PathBuf, String), CachedOverlay>>,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl Default for OverlayCache {
    fn default() -> Self {
        Self::new()
    }
}

impl OverlayCache {
    pub fn new() -> Self {
        Self {
            lru: Mutex::new(LruCache::new(NonZeroUsize::new(MAX_OVERLAY_CACHE).unwrap())),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    /// Return the overlay for a worktree, rebuilding it only if the worktree or `base` changed.
    /// Edits are noticed once the cached overlay is older than `OVERLAY_FRESH_TTL`.
    pub fn get_or_build(
        &self,
        worktree_root: &Path,
        base: &GraphSnapshot,
        store: &BlobStore,
    ) -> Result<Arc<WorktreeOverlay>> {
        let canon =
            std::fs::canonicalize(worktree_root).unwrap_or_else(|_| worktree_root.to_path_buf());
        let key = (canon.clone(), base.repo_name.clone());
        let now = Instant::now();
        let mut stale = None;
        if let Some(c) = self.lru.lock().get_mut(&key)
            && c.overlay.base_commit == base.commit_oid()
            && c.last_used.elapsed() < OVERLAY_IDLE_TTL
        {
            c.last_used = now;
            if c.checked.elapsed() < OVERLAY_FRESH_TTL {
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Ok(Arc::clone(&c.overlay));
            }
            stale = Some((Arc::clone(&c.overlay), c.fingerprint));
        }

        // Taken before the build and without the lock: an edit during the build then shows up as
        // a difference at the next check, and other worktrees aren't held up by the file stats.
        let fingerprint = git::worktree_fingerprint(&canon);
        if let Some((overlay, built_from)) = stale
            && fingerprint.is_some()
            && fingerprint == built_from
        {
            if let Some(c) = self.lru.lock().peek_mut(&key)
                && Arc::ptr_eq(&c.overlay, &overlay)
            {
                c.checked = now;
            }
            self.hits.fetch_add(1, Ordering::Relaxed);
            return Ok(overlay);
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        let overlay = Arc::new(build_worktree_overlay(&canon, base, store)?);
        let _ = store.save_manifest(&overlay.manifest);
        self.lru.lock().put(
            key,
            CachedOverlay {
                overlay: Arc::clone(&overlay),
                fingerprint,
                checked: now,
                last_used: Instant::now(),
            },
        );
        Ok(overlay)
    }

    pub fn invalidate(&self, worktree_root: &Path) {
        let canon =
            std::fs::canonicalize(worktree_root).unwrap_or_else(|_| worktree_root.to_path_buf());
        self.remove_if(|(root, _), _| *root == canon);
    }

    pub fn evict_idle(&self) {
        self.remove_if(|_, c| c.last_used.elapsed() >= OVERLAY_IDLE_TTL);
    }

    fn remove_if(&self, gone: impl Fn(&(PathBuf, String), &CachedOverlay) -> bool) {
        let mut guard = self.lru.lock();
        let keys: Vec<_> = guard
            .iter()
            .filter(|(k, c)| gone(k, c))
            .map(|(k, _)| k.clone())
            .collect();
        for k in keys {
            guard.pop(&k);
        }
    }

    /// Collect all blob hashes currently referenced by active worktree overlays (GC roots).
    pub fn live_blobs(&self) -> Vec<BlobHash> {
        let guard = self.lru.lock();
        guard
            .iter()
            .flat_map(|(_, c)| c.overlay.manifest.changed_files.values().copied())
            .collect()
    }

    pub fn active_count(&self) -> usize {
        self.lru.lock().len()
    }

    pub fn hit_rate(&self) -> f64 {
        let h = self.hits.load(Ordering::Relaxed);
        let m = self.misses.load(Ordering::Relaxed);
        if h + m == 0 {
            1.0
        } else {
            h as f64 / (h + m) as f64
        }
    }
}

fn build_worktree_overlay(
    worktree_root: &Path,
    base: &GraphSnapshot,
    store: &BlobStore,
) -> Result<WorktreeOverlay> {
    let base_map = base.base_file_map();
    let delta = git::worktree_delta(worktree_root, &base_map)?;

    let mut tombstoned_files = RoaringBitmap::new();
    let mut active_blobs = RoaringBitmap::new();
    let deleted_set: HashSet<&str> = delta.deleted.iter().map(String::as_str).collect();

    for (fid, f) in base.files().iter().enumerate() {
        let path = base.get_str(f.path_str);
        if deleted_set.contains(path) || delta.changed.contains_key(path) {
            tombstoned_files.insert(fid as u32);
        } else {
            active_blobs.insert(blob_u32_id(&f.blob_hash));
        }
    }

    // Parse only changed blobs not already in redb.
    let mut keys = Vec::new();
    for (path, (hash, _)) in &delta.changed {
        if let Some(lang) = Lang::from_path(Path::new(path)) {
            keys.push((*hash, lang));
        }
    }
    let mut cached = store.get_facts_batch(&keys)?;
    let mut to_store = Vec::new();
    let open_repo = gix::open(worktree_root).ok();
    for (path, (hash, maybe_bytes)) in &delta.changed {
        active_blobs.insert(blob_u32_id(hash));
        let Some(lang) = Lang::from_path(Path::new(path)) else {
            continue;
        };
        cached.entry((*hash, lang)).or_insert_with(|| {
            let bytes = match maybe_bytes {
                Some(b) => b.clone(),
                None => open_repo
                    .as_ref()
                    .and_then(|r| git::read_blob_from_open_repo(r, *hash))
                    .or_else(|| std::fs::read(worktree_root.join(path)).ok())
                    .unwrap_or_default(),
            };
            let facts = parse::extract_facts(lang, &bytes);
            to_store.push((*hash, lang, facts.clone()));
            facts
        });
    }
    let _ = store.put_facts_batch(&to_store);

    // Compare exported symbols vs base; invalidate reverse importers if exports changed (capped at 10%).
    let max_affected = (base.files().len() / 10).max(32);
    let mut overlay_symbols = Vec::new();
    let mut overlay_edges = Vec::new();
    let mut changed_symbol_summary = Vec::new();

    for (path, (hash, _)) in &delta.changed {
        let Some(lang) = Lang::from_path(Path::new(path)) else {
            continue;
        };
        let Some(facts) = cached.get(&(*hash, lang)) else {
            continue;
        };

        let base_exports: HashSet<String> = base
            .find_file_by_path(path)
            .map(|fid| {
                let f = &base.files()[fid as usize];
                (f.sym_start..f.sym_end)
                    .filter(|&sid| (base.nodes()[sid as usize].flags & FLAG_EXPORTED) != 0)
                    .map(|sid| {
                        base.get_str(base.nodes()[sid as usize].name_str)
                            .to_string()
                    })
                    .collect()
            })
            .unwrap_or_default();

        let new_exports: HashSet<String> = facts
            .symbols
            .iter()
            .filter(|s| s.exported)
            .map(|s| s.name.clone())
            .collect();

        for diff_name in base_exports.symmetric_difference(&new_exports) {
            if (tombstoned_files.len() as usize) < max_affected {
                for &imp_fid in base.files_importing_name(diff_name) {
                    tombstoned_files.insert(imp_fid);
                }
            }
        }

        for sym in &facts.symbols {
            let qual = match &sym.parent {
                Some(p) if !p.is_empty() => format!("{p}::{}", sym.name),
                _ => sym.name.clone(),
            };
            let id_str = format!("{path}::{qual}");
            if changed_symbol_summary.len() < 32 {
                changed_symbol_summary.push(format!("{} ({})", id_str, sym.kind.as_str()));
            }
            overlay_symbols.push(OverlaySymbol {
                id_str,
                path: path.clone(),
                name: sym.name.clone(),
                qual_name: qual,
                kind: sym.kind,
                signature: sym.signature.clone(),
                doc: sym.doc.clone(),
                start_line: sym.start_line,
                end_line: sym.end_line,
                exported: sym.exported,
                is_test: sym.is_test,
            });
        }

        for r in &facts.refs {
            let Some(local_idx) = r.from_sym else {
                continue;
            };
            let Some(from_sym) = facts.symbols.get(local_idx as usize) else {
                continue;
            };
            let from_qual = match &from_sym.parent {
                Some(p) if !p.is_empty() => format!("{p}::{}", from_sym.name),
                _ => from_sym.name.clone(),
            };
            let from_id = format!("{path}::{from_qual}");
            if let Some(target_sid) = base.find_symbols_by_name(&r.target_name).into_iter().next() {
                overlay_edges.push(OverlayEdge {
                    from_id,
                    to_id: base.node_id_string(target_sid),
                    kind: r.kind,
                    line: r.line,
                });
            }
        }
    }

    let manifest = WorktreeManifest {
        repo_name: base.repo_name.clone(),
        worktree_root: worktree_root.to_path_buf(),
        base_commit: base.commit_oid(),
        changed_files: delta
            .changed
            .into_iter()
            .map(|(k, (h, _))| (k, h))
            .collect(),
        deleted_files: delta.deleted,
    };

    Ok(WorktreeOverlay {
        worktree_root: worktree_root.to_path_buf(),
        base_commit: base.commit_oid(),
        manifest,
        tombstoned_files,
        active_blobs,
        overlay_symbols,
        overlay_edges,
        changed_symbol_summary,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_module_resolves_dot_and_dotdot_directory_indexes() {
        let paths: HashSet<&str> = [
            "index.ts",
            "src.ts",
            "src/index.ts",
            "src/app.ts",
            "src/nested.ts",
            "src/nested/index.ts",
            "src/nested/leaf.ts",
        ]
        .into_iter()
        .collect();
        assert_eq!(
            relative_module("src/app.ts", ".", &paths),
            Some("src/index.ts")
        );
        assert_eq!(
            relative_module("src/app.ts", "./", &paths),
            Some("src/index.ts")
        );
        assert_eq!(
            relative_module("src/app.ts", "..", &paths),
            Some("index.ts")
        );
        assert_eq!(
            relative_module("src/nested/leaf.ts", ".", &paths),
            Some("src/nested/index.ts")
        );
        assert_eq!(
            relative_module("src/nested/leaf.ts", "..", &paths),
            Some("src/index.ts")
        );
        assert_eq!(
            relative_module("src/nested/leaf.ts", "./.", &paths),
            Some("src/nested/index.ts")
        );
        assert_eq!(
            relative_module("src/nested/leaf.ts", "../.", &paths),
            Some("src/index.ts")
        );
        assert_eq!(
            relative_module("src/nested/leaf.ts", "../..", &paths),
            Some("index.ts")
        );
        assert_eq!(relative_module("index.ts", "..", &paths), None);
    }
}
