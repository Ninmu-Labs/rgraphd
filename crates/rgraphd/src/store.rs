//! `redb` content-addressed blob store + zero-copy `mmap` CSR graph snapshots.

use crate::types::{
    BlobHash, EXTRACTOR_VERSION, EdgeKind, FileFacts, Lang, SCHEMA_VERSION, TrackedRepo,
    WorktreeManifest, fnv1a_64,
};
use anyhow::{Context, Result, bail};
use memmap2::Mmap;
use redb::{Database, ReadableTable, ReadableTableMetadata, TableDefinition};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

const BLOBS_TABLE: TableDefinition<&[u8; 23], &[u8]> = TableDefinition::new("blobs");
const META_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");
const MANIFESTS_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("manifests");

const CSR_MAGIC: &[u8; 8] = b"RGRPHCSR";

pub(crate) const MODULE_IMPORT_INDEX: &[u8] = b"\0module-import-index-v1";

pub(crate) fn module_import_hash(path: &str) -> u64 {
    fnv1a_64(format!("\0path:{path}").as_bytes())
}

pub fn blob_key(hash: BlobHash, lang: Lang) -> [u8; 23] {
    let mut k = [0u8; 23];
    k[0..20].copy_from_slice(&hash);
    k[20] = lang as u8;
    k[21..23].copy_from_slice(&EXTRACTOR_VERSION.to_le_bytes());
    k
}

// -----------------------------------------------------------------------------
// redb transactional metadata & content-addressed blob store
// -----------------------------------------------------------------------------

pub struct BlobStore {
    db: Database,
    path: PathBuf,
}

const REDB_CACHE_BYTES: usize = 32 * 1024 * 1024; // Cap redb page cache at 32 MiB (default is 1 GiB)

impl BlobStore {
    /// Open or create `store.redb`. Wipes and rebuilds cleanly on schema mismatch or corruption.
    pub fn open(data_dir: &Path) -> Result<Self> {
        Self::open_inner(data_dir, REDB_CACHE_BYTES, true)
    }

    pub(crate) fn open_bare(data_dir: &Path, cache_bytes: usize) -> Result<Self> {
        Self::open_inner(data_dir, cache_bytes, false)
    }

    fn open_inner(data_dir: &Path, cache_bytes: usize, rebuild: bool) -> Result<Self> {
        fs::create_dir_all(data_dir)?;
        let path = data_dir.join("store.redb");
        if path.exists() {
            match Self::try_open(&path, cache_bytes) {
                Ok(store) => return Ok(store),
                Err(_) if rebuild => fs::remove_file(&path)?,
                Err(error) => return Err(error),
            }
        }
        let db = Database::builder()
            .set_cache_size(cache_bytes)
            .create(&path)
            .with_context(|| format!("failed to create redb at {}", path.display()))?;
        let wtx = db.begin_write()?;
        {
            let _ = wtx.open_table(BLOBS_TABLE)?;
            let _ = wtx.open_table(MANIFESTS_TABLE)?;
            let mut meta = wtx.open_table(META_TABLE)?;
            meta.insert("schema_version", SCHEMA_VERSION.to_le_bytes().as_slice())?;
        }
        wtx.commit()?;
        Ok(Self { db, path })
    }

    fn try_open(path: &Path, cache_bytes: usize) -> Result<Self> {
        let db = Database::builder().set_cache_size(cache_bytes).open(path)?;
        let rtx = db.begin_read()?;
        let meta = rtx.open_table(META_TABLE)?;
        let ver_bytes = meta
            .get("schema_version")?
            .context("missing schema_version")?;
        let v = ver_bytes.value();
        if v.len() != 4 || u32::from_le_bytes([v[0], v[1], v[2], v[3]]) != SCHEMA_VERSION {
            bail!("schema version mismatch");
        }
        drop(meta);
        drop(rtx);
        Ok(Self {
            db,
            path: path.to_path_buf(),
        })
    }

    /// Batch-fetch cached `FileFacts` for a list of `(BlobHash, Lang)` keys.
    pub fn get_facts_batch(
        &self,
        keys: &[(BlobHash, Lang)],
    ) -> Result<HashMap<(BlobHash, Lang), FileFacts>> {
        let rtx = self.db.begin_read()?;
        let table = rtx.open_table(BLOBS_TABLE)?;
        let mut out = HashMap::with_capacity(keys.len());
        for &(hash, lang) in keys {
            if out.contains_key(&(hash, lang)) {
                continue;
            }
            let k = blob_key(hash, lang);
            if let Some(val) = table.get(&k)?
                && let Ok(facts) = bincode::deserialize::<FileFacts>(val.value())
            {
                out.insert((hash, lang), facts);
            }
        }
        Ok(out)
    }

    /// Batch-insert newly parsed `FileFacts` in a single atomic commit.
    pub fn put_facts_batch(&self, items: &[(BlobHash, Lang, FileFacts)]) -> Result<()> {
        self.put_facts(
            items
                .iter()
                .map(|(hash, lang, facts)| ((*hash, *lang), facts)),
        )
    }

    pub(crate) fn put_facts<'a>(
        &self,
        items: impl Iterator<Item = ((BlobHash, Lang), &'a FileFacts)>,
    ) -> Result<()> {
        let mut items = items.peekable();
        if items.peek().is_none() {
            return Ok(());
        }
        let wtx = self.db.begin_write()?;
        {
            let mut table = wtx.open_table(BLOBS_TABLE)?;
            for ((hash, lang), facts) in items {
                let k = blob_key(hash, lang);
                let encoded = bincode::serialize(facts)?;
                table.insert(&k, encoded.as_slice())?;
            }
        }
        wtx.commit()?;
        Ok(())
    }

    pub fn load_tracked_repos(&self) -> Result<Vec<TrackedRepo>> {
        let rtx = self.db.begin_read()?;
        let meta = rtx.open_table(META_TABLE)?;
        let Some(val) = meta.get("tracked_repos")? else {
            return Ok(Vec::new());
        };
        Ok(bincode::deserialize(val.value()).unwrap_or_default())
    }

    pub fn save_tracked_repos(&self, repos: &[TrackedRepo]) -> Result<()> {
        let encoded = bincode::serialize(repos)?;
        let wtx = self.db.begin_write()?;
        {
            let mut meta = wtx.open_table(META_TABLE)?;
            meta.insert("tracked_repos", encoded.as_slice())?;
        }
        wtx.commit()?;
        Ok(())
    }

    pub fn save_manifest(&self, manifest: &WorktreeManifest) -> Result<()> {
        let key = manifest.worktree_root.to_string_lossy().into_owned();
        let encoded = bincode::serialize(manifest)?;
        let wtx = self.db.begin_write()?;
        {
            let mut table = wtx.open_table(MANIFESTS_TABLE)?;
            table.insert(key.as_str(), encoded.as_slice())?;
        }
        wtx.commit()?;
        Ok(())
    }

    pub fn remove_manifest(&self, worktree_root: &Path) -> Result<()> {
        let key = worktree_root.to_string_lossy().into_owned();
        let wtx = self.db.begin_write()?;
        {
            let mut table = wtx.open_table(MANIFESTS_TABLE)?;
            table.remove(key.as_str())?;
        }
        wtx.commit()?;
        Ok(())
    }

    /// Mark-and-sweep dead blobs not referenced by any active snapshot or worktree.
    pub fn gc_blobs(&self, live: &HashSet<BlobHash>) -> Result<usize> {
        let mut dead_keys = Vec::new();
        {
            let rtx = self.db.begin_read()?;
            let table = rtx.open_table(BLOBS_TABLE)?;
            let total = table.len()? as usize;
            if total == 0 {
                return Ok(0);
            }
            for entry in table.iter()? {
                let (k, _) = entry?;
                let mut hash = [0u8; 20];
                hash.copy_from_slice(&k.value()[0..20]);
                if !live.contains(&hash) {
                    dead_keys.push(*k.value());
                }
            }
            // Only sweep if dead blobs exceed 30% of store or DB exceeds 256 MB.
            let db_bytes = fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
            if dead_keys.len() * 100 < total * 30 && db_bytes < 256 * 1024 * 1024 {
                return Ok(0);
            }
        }
        if dead_keys.is_empty() {
            return Ok(0);
        }
        let removed = dead_keys.len();
        let wtx = self.db.begin_write()?;
        {
            let mut table = wtx.open_table(BLOBS_TABLE)?;
            for k in &dead_keys {
                table.remove(k)?;
            }
        }
        wtx.commit()?;
        Ok(removed)
    }

    pub fn stats(&self) -> (u64, u64) {
        let blobs = self
            .db
            .begin_read()
            .ok()
            .and_then(|r| r.open_table(BLOBS_TABLE).ok())
            .and_then(|t| t.len().ok())
            .unwrap_or(0);
        let bytes = fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        (blobs, bytes)
    }
}

// -----------------------------------------------------------------------------
// Zero-copy mmap CSR graph snapshot
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct FileRecord {
    pub path_str: u32,
    pub sym_start: u32,
    pub sym_end: u32,
    pub line_count: u32,
    pub blob_hash: [u8; 20],
    pub lang: u8,
    pub _pad: [u8; 3],
}

#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct NodeRecord {
    pub file_id: u32,
    pub name_str: u32,
    pub qual_str: u32,
    pub sig_str: u32,
    pub doc_str: u32,
    pub start_line: u32,
    pub end_line: u32,
    pub kind: u8,
    pub flags: u8,
    pub _pad: [u8; 2],
}

/// Packed 8-byte edge: `target: u32` + `(kind << 28 | line)`.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct EdgeRecord {
    pub target: u32,
    pub kind_and_line: u32,
}

impl EdgeRecord {
    #[inline]
    pub fn new(target: u32, kind: EdgeKind, line: u32) -> Self {
        let k = ((kind as u32) & 0x0f) << 28;
        let l = line & 0x0fff_ffff;
        Self {
            target,
            kind_and_line: k | l,
        }
    }

    #[inline]
    pub fn kind(self) -> EdgeKind {
        EdgeKind::from_u8(((self.kind_and_line >> 28) & 0x0f) as u8)
    }

    #[inline]
    pub fn line(self) -> u32 {
        self.kind_and_line & 0x0fff_ffff
    }
}

#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct HashEntry {
    pub hash: u64,
    pub id: u32,
    pub _pad: u32,
}

#[derive(Debug, Clone, Copy)]
#[repr(C)]
struct CsrHeader {
    magic: [u8; 8],
    schema_version: u32,
    _pad: u32,
    commit_oid: [u8; 20],
    _pad2: [u8; 4],
    // (byte_offset, count) pairs for each section
    str_data_off: u64,
    str_data_len: u64,
    str_offsets_off: u64,
    str_offsets_len: u64,
    files_off: u64,
    files_len: u64,
    nodes_off: u64,
    nodes_len: u64,
    fwd_offsets_off: u64,
    fwd_offsets_len: u64,
    fwd_edges_off: u64,
    fwd_edges_len: u64,
    rev_offsets_off: u64,
    rev_offsets_len: u64,
    rev_edges_off: u64,
    rev_edges_len: u64,
    name_index_off: u64,
    name_index_len: u64,
    path_index_off: u64,
    path_index_len: u64,
    rev_imp_index_off: u64,
    rev_imp_index_len: u64,
    rev_imp_files_off: u64,
    rev_imp_files_len: u64,
}

/// Raw sections assembled in memory before writing an immutable mmap CSR snapshot.
pub struct SnapshotBuilder {
    pub commit_oid: BlobHash,
    pub str_data: Vec<u8>,
    pub str_offsets: Vec<u32>,
    pub files: Vec<FileRecord>,
    pub nodes: Vec<NodeRecord>,
    pub fwd_offsets: Vec<u32>,
    pub fwd_edges: Vec<EdgeRecord>,
    pub rev_offsets: Vec<u32>,
    pub rev_edges: Vec<EdgeRecord>,
    pub name_index: Vec<HashEntry>,
    pub path_index: Vec<HashEntry>,
    pub rev_imp_index: Vec<HashEntry>,
    pub rev_imp_files: Vec<u32>,
}

impl SnapshotBuilder {
    fn sections(&self) -> [&[u8]; 12] {
        [
            &self.str_data,
            as_bytes(&self.str_offsets),
            as_bytes(&self.files),
            as_bytes(&self.nodes),
            as_bytes(&self.fwd_offsets),
            as_bytes(&self.fwd_edges),
            as_bytes(&self.rev_offsets),
            as_bytes(&self.rev_edges),
            as_bytes(&self.name_index),
            as_bytes(&self.path_index),
            as_bytes(&self.rev_imp_index),
            as_bytes(&self.rev_imp_files),
        ]
    }

    fn layout(&self) -> ([u64; 12], u64) {
        let mut size = size_of::<CsrHeader>() as u64;
        let offsets = self.sections().map(|section| {
            let offset = size.next_multiple_of(8);
            size = offset + section.len() as u64;
            offset
        });
        (offsets, size)
    }

    pub(crate) fn disk_size(&self) -> u64 {
        self.layout().1
    }

    /// Atomically write to a temporary file, fsync, and rename to the destination.
    pub fn write_atomic(&self, path: &Path) -> Result<()> {
        let (
            [
                str_data_off,
                str_offsets_off,
                files_off,
                nodes_off,
                fwd_offsets_off,
                fwd_edges_off,
                rev_offsets_off,
                rev_edges_off,
                name_index_off,
                path_index_off,
                rev_imp_index_off,
                rev_imp_files_off,
            ],
            _,
        ) = self.layout();
        let header = CsrHeader {
            magic: *CSR_MAGIC,
            schema_version: SCHEMA_VERSION,
            _pad: 0,
            commit_oid: self.commit_oid,
            _pad2: [0; 4],
            str_data_off,
            str_data_len: self.str_data.len() as u64,
            str_offsets_off,
            str_offsets_len: self.str_offsets.len() as u64,
            files_off,
            files_len: self.files.len() as u64,
            nodes_off,
            nodes_len: self.nodes.len() as u64,
            fwd_offsets_off,
            fwd_offsets_len: self.fwd_offsets.len() as u64,
            fwd_edges_off,
            fwd_edges_len: self.fwd_edges.len() as u64,
            rev_offsets_off,
            rev_offsets_len: self.rev_offsets.len() as u64,
            rev_edges_off,
            rev_edges_len: self.rev_edges.len() as u64,
            name_index_off,
            name_index_len: self.name_index.len() as u64,
            path_index_off,
            path_index_len: self.path_index.len() as u64,
            rev_imp_index_off,
            rev_imp_index_len: self.rev_imp_index.len() as u64,
            rev_imp_files_off,
            rev_imp_files_len: self.rev_imp_files.len() as u64,
        };
        write_atomic(path, "csr.tmp", |file| {
            file.write_all(as_bytes(std::slice::from_ref(&header)))?;
            let mut position = size_of::<CsrHeader>() as u64;
            for section in self.sections() {
                let padding = (position.next_multiple_of(8) - position) as usize;
                if padding != 0 {
                    file.write_all(&[0; 7][..padding])?;
                }
                file.write_all(section)?;
                position += padding as u64 + section.len() as u64;
            }
            Ok(())
        })
    }
}

pub(crate) fn write_atomic(
    path: &Path,
    temporary_extension: &str,
    write: impl FnOnce(&mut File) -> std::io::Result<()>,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(temporary_extension);
    let result = (|| {
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)?;
        let result = write(&mut file).and_then(|()| file.sync_all());
        drop(file);
        result.and_then(|()| fs::rename(&tmp, path))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    Ok(result?)
}

/// Immutable, lock-free memory-mapped CSR snapshot.
pub struct GraphSnapshot {
    pub repo_name: String,
    pub repo_root: PathBuf,
    pub path: PathBuf,
    mmap: Mmap,
    header: CsrHeader,
}

impl GraphSnapshot {
    pub fn open(repo_name: String, repo_root: PathBuf, path: PathBuf) -> Result<Self> {
        let file = File::open(&path)
            .with_context(|| format!("failed to open CSR snapshot {}", path.display()))?;
        // SAFETY: Snapshot files are written atomically to a tmp file and never mutated in place.
        let mmap = unsafe { Mmap::map(&file)? };
        if mmap.len() < size_of::<CsrHeader>() {
            bail!("CSR snapshot too small");
        }
        // SAFETY: CsrHeader is #[repr(C)] POD and buffer length is checked above.
        let header: CsrHeader = unsafe { std::ptr::read_unaligned(mmap.as_ptr().cast()) };
        if &header.magic != CSR_MAGIC || header.schema_version != SCHEMA_VERSION {
            bail!("CSR snapshot magic/version mismatch");
        }
        Ok(Self {
            repo_name,
            repo_root,
            path,
            mmap,
            header,
        })
    }

    #[inline]
    pub fn commit_oid(&self) -> BlobHash {
        self.header.commit_oid
    }

    #[inline]
    pub fn disk_bytes(&self) -> u64 {
        self.mmap.len() as u64
    }

    fn slice<T: Copy>(&self, off: u64, len: u64) -> &[T] {
        if len == 0 {
            return &[];
        }
        let start = off as usize;
        let byte_len = (len as usize) * size_of::<T>();
        debug_assert!(start + byte_len <= self.mmap.len());
        // SAFETY: All sections are 8-byte aligned during `write_atomic` and bounds-checked.
        unsafe {
            std::slice::from_raw_parts(self.mmap.as_ptr().add(start).cast::<T>(), len as usize)
        }
    }

    #[inline]
    pub fn files(&self) -> &[FileRecord] {
        self.slice(self.header.files_off, self.header.files_len)
    }

    #[inline]
    pub fn nodes(&self) -> &[NodeRecord] {
        self.slice(self.header.nodes_off, self.header.nodes_len)
    }

    #[inline]
    pub fn fwd_offsets(&self) -> &[u32] {
        self.slice(self.header.fwd_offsets_off, self.header.fwd_offsets_len)
    }

    #[inline]
    pub fn fwd_edges(&self) -> &[EdgeRecord] {
        self.slice(self.header.fwd_edges_off, self.header.fwd_edges_len)
    }

    #[inline]
    pub fn rev_offsets(&self) -> &[u32] {
        self.slice(self.header.rev_offsets_off, self.header.rev_offsets_len)
    }

    #[inline]
    pub fn rev_edges(&self) -> &[EdgeRecord] {
        self.slice(self.header.rev_edges_off, self.header.rev_edges_len)
    }

    #[inline]
    pub fn get_str(&self, id: u32) -> &str {
        let offsets: &[u32] = self.slice(self.header.str_offsets_off, self.header.str_offsets_len);
        let idx = id as usize;
        if idx + 1 >= offsets.len() {
            return "";
        }
        let s = offsets[idx] as usize;
        let e = offsets[idx + 1] as usize;
        let data = self.slice::<u8>(self.header.str_data_off, self.header.str_data_len);
        std::str::from_utf8(&data[s..e]).unwrap_or("")
    }

    #[inline]
    pub fn file_path(&self, file_id: u32) -> &str {
        self.files()
            .get(file_id as usize)
            .map(|f| self.get_str(f.path_str))
            .unwrap_or("")
    }

    #[inline]
    pub fn node_outgoing(&self, sym_id: u32) -> &[EdgeRecord] {
        let offs = self.fwd_offsets();
        let idx = sym_id as usize;
        if idx + 1 >= offs.len() {
            return &[];
        }
        &self.fwd_edges()[offs[idx] as usize..offs[idx + 1] as usize]
    }

    #[inline]
    pub fn node_incoming(&self, sym_id: u32) -> &[EdgeRecord] {
        let offs = self.rev_offsets();
        let idx = sym_id as usize;
        if idx + 1 >= offs.len() {
            return &[];
        }
        &self.rev_edges()[offs[idx] as usize..offs[idx + 1] as usize]
    }

    /// O(log N) lookup of a file ID by exact repo-relative path.
    pub fn find_file_by_path(&self, rel_path: &str) -> Option<u32> {
        let idx: &[HashEntry] = self.slice(self.header.path_index_off, self.header.path_index_len);
        let h = fnv1a_64(rel_path.as_bytes());
        let pos = idx.partition_point(|e| e.hash < h);
        for entry in &idx[pos..] {
            if entry.hash != h {
                break;
            }
            if self.file_path(entry.id) == rel_path {
                return Some(entry.id);
            }
        }
        None
    }

    /// O(log N) lookup of all symbol IDs with matching lowercase name.
    pub fn find_symbols_by_name(&self, name: &str) -> Vec<u32> {
        let idx: &[HashEntry] = self.slice(self.header.name_index_off, self.header.name_index_len);
        let lower = name.to_ascii_lowercase();
        let h = fnv1a_64(lower.as_bytes());
        let pos = idx.partition_point(|e| e.hash < h);
        let mut out = Vec::new();
        for entry in &idx[pos..] {
            if entry.hash != h {
                break;
            }
            if let Some(n) = self.nodes().get(entry.id as usize)
                && self.get_str(n.name_str).eq_ignore_ascii_case(name)
            {
                out.push(entry.id);
            }
        }
        out
    }

    /// O(log N) lookup of files that import a given exported symbol name (for worktree invalidation).
    pub fn files_importing_name(&self, name: &str) -> &[u32] {
        self.files_importing_hash(fnv1a_64(name.as_bytes()))
    }

    pub(crate) fn files_importing_module(&self, path: &str) -> &[u32] {
        self.files_importing_hash(module_import_hash(path))
    }

    pub(crate) fn has_module_import_index(&self) -> bool {
        let idx: &[HashEntry] =
            self.slice(self.header.rev_imp_index_off, self.header.rev_imp_index_len);
        idx.binary_search_by_key(&fnv1a_64(MODULE_IMPORT_INDEX), |entry| entry.hash)
            .is_ok()
    }

    fn files_importing_hash(&self, h: u64) -> &[u32] {
        let idx: &[HashEntry] =
            self.slice(self.header.rev_imp_index_off, self.header.rev_imp_index_len);
        let files: &[u32] =
            self.slice(self.header.rev_imp_files_off, self.header.rev_imp_files_len);
        let pos = idx.partition_point(|e| e.hash < h);
        if pos >= idx.len() || idx[pos].hash != h {
            return &[];
        }
        let start = idx[pos].id as usize;
        let end = if pos + 1 < idx.len() {
            idx[pos + 1].id as usize
        } else {
            files.len()
        };
        if start <= end && end <= files.len() {
            &files[start..end]
        } else {
            &[]
        }
    }

    /// Format canonical node ID compatible with gortex: `<rel_path>::<qual_name>`.
    pub fn node_id_string(&self, sym_id: u32) -> String {
        let Some(n) = self.nodes().get(sym_id as usize) else {
            return String::new();
        };
        let path = self.file_path(n.file_id);
        let qual = self.get_str(n.qual_str);
        format!("{path}::{qual}")
    }

    /// Resolve a gortex-style node ID (`path::QualName` or `repo/path::QualName` or bare `Name`).
    pub fn resolve_node_id(&self, id: &str) -> Option<u32> {
        let cleaned = id
            .strip_prefix(&format!("{}/", self.repo_name))
            .unwrap_or(id);
        if let Some((path, qual)) = cleaned.split_once("::") {
            let file_id = self.find_file_by_path(path)?;
            let f = self.files().get(file_id as usize)?;
            for sym_id in f.sym_start..f.sym_end {
                let n = &self.nodes()[sym_id as usize];
                if self.get_str(n.qual_str) == qual || self.get_str(n.name_str) == qual {
                    return Some(sym_id);
                }
            }
            return None;
        }
        self.find_symbols_by_name(cleaned).into_iter().next()
    }

    /// Build a `(rel_path -> BlobHash)` map for worktree diffing.
    pub fn base_file_map(&self) -> HashMap<String, BlobHash> {
        let files = self.files();
        let mut map = HashMap::with_capacity(files.len());
        for f in files {
            map.insert(self.get_str(f.path_str).to_string(), f.blob_hash);
        }
        map
    }
}

fn as_bytes<T: Copy>(slice: &[T]) -> &[u8] {
    // SAFETY: T is Copy POD (`#[repr(C)]` or primitive) and slice is valid.
    unsafe { std::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), std::mem::size_of_val(slice)) }
}
