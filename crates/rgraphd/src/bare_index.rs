use crate::git::{oid_to_bytes, walk_gix_tree};
use crate::parse::{extract_facts, extract_spanned};
use crate::resolve::build_csr_snapshot;
use crate::store::{BlobStore, GraphSnapshot};
use crate::types::{EdgeKind, FLAG_IS_TEST, Lang, RawSymbol, hex_encode};
use anyhow::{Context, Result, ensure};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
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

pub(crate) struct Index {
    pub root: PathBuf,
    pub cache: PathBuf,
    pub cache_bytes: usize,
    locks: Vec<Mutex<()>>,
    snapshots: Mutex<lru::LruCache<String, Arc<GraphSnapshot>>>,
}

impl Index {
    pub fn new(root: PathBuf, cache: PathBuf, cache_bytes: usize, capacity: NonZeroUsize) -> Self {
        Self {
            root,
            cache,
            cache_bytes,
            locks: (0..64).map(|_| Mutex::new(())).collect(),
            snapshots: Mutex::new(lru::LruCache::new(capacity)),
        }
    }

    pub fn lock(&self, id: &str) -> parking_lot::MutexGuard<'_, ()> {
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
    ) -> Result<Arc<GraphSnapshot>> {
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
        let tree = commit_tree(repo, &oid)?;
        let dir = self.cache.join(id);
        fs::create_dir_all(&dir)?;
        let path = dir.join(filename);
        if !path.exists() {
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
            let store = BlobStore::open_bare(&store_dir, self.cache_bytes)?;
            let keys: Vec<_> = entries.iter().map(|e| (e.blob_hash, e.lang)).collect();
            let mut facts = store.get_facts_batch(&keys)?;
            let mut fresh = Vec::new();
            for (hash, lang) in keys {
                if let std::collections::hash_map::Entry::Vacant(entry) = facts.entry((hash, lang))
                {
                    let source = repo
                        .find_object(object_ids[&hash])?
                        .try_into_blob()?
                        .take_data();
                    let parsed = extract_facts(lang, &source);
                    entry.insert(parsed.clone());
                    fresh.push((hash, lang, parsed));
                }
            }
            store.put_facts_batch(&fresh)?;
            let commit = oid_to_bytes(gix::ObjectId::from_hex(oid.as_bytes())?);
            build_csr_snapshot(commit, &entries, &facts).write_atomic(&path)?;
        }
        let snapshot = Arc::new(GraphSnapshot::open(id.into(), repo.git_dir().into(), path)?);
        self.snapshots.lock().put(id.into(), Arc::clone(&snapshot));
        Ok(snapshot)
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
        matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid commit OID"
    );
    Ok(())
}

fn commit_tree<'a>(repo: &'a gix::Repository, oid: &str) -> Result<gix::Tree<'a>> {
    validate_oid(oid)?;
    let oid = gix::ObjectId::from_hex(oid.as_bytes())?;
    Ok(repo.find_object(oid)?.try_into_commit()?.tree()?)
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

fn fingerprints(path: &str, source: &[u8]) -> BTreeMap<String, Vec<Vec<u8>>> {
    let Some(lang) = Lang::from_path(Path::new(path)) else {
        return BTreeMap::new();
    };
    let (facts, ranges) = extract_spanned(lang, source);
    let mut result = BTreeMap::<_, Vec<_>>::new();
    for (symbol, range) in facts.symbols.into_iter().zip(ranges) {
        result
            .entry(symbol_name(&symbol))
            .or_default()
            .push(normalize_source(&source[range]));
    }
    result
}

pub(crate) fn impact(
    index: &Index,
    snapshot: &GraphSnapshot,
    repo: &gix::Repository,
    base_oid: &str,
    head_oid: &str,
    paths: &[String],
) -> Result<Value> {
    let base = (!base_oid.is_empty())
        .then(|| commit_tree(repo, base_oid))
        .transpose()?;
    let head = commit_tree(repo, head_oid)?;
    let mut changed = BTreeSet::new();
    let mut files = BTreeSet::new();
    let mut targets = BTreeSet::new();
    let mut pending = Vec::new();
    let mut deleted = Vec::new();
    for path in paths {
        validate_path(path)?;
        let before = base
            .as_ref()
            .map(|tree| blob(tree, path))
            .transpose()?
            .flatten();
        let after = blob(&head, path)?;
        if before == after {
            continue;
        }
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
        pending.extend(seeds(snapshot, path, &names));
        let removed: BTreeSet<String> = names
            .into_iter()
            .filter(|name| !after.contains_key(*name))
            .map(str::to_owned)
            .collect();
        if !removed.is_empty() {
            deleted.push((path, removed));
        }
    }
    let mut impacted = BTreeSet::new();
    let mut graphs = vec![(None, pending)];
    if !deleted.is_empty() {
        let base_snapshot = index.snapshot(&snapshot.repo_name, repo, base_oid)?;
        let pending = deleted
            .into_iter()
            .flat_map(|(path, names)| {
                let names = names.iter().map(String::as_str).collect();
                seeds(&base_snapshot, path, &names)
            })
            .collect();
        graphs.push((Some(base_snapshot), pending));
    }
    for (graph, mut pending) in graphs {
        let graph = graph.as_deref().unwrap_or(snapshot);
        let mut seen = HashSet::new();
        while let Some(id) = pending.pop() {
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
    let tree = commit_tree(repo, oid)?;
    let source = blob(&tree, path)?.context("source file missing")?;
    let (facts, ranges) = extract_spanned(lang, &source);
    let lines: Vec<_> = source.split(|b| *b == b'\n').collect();
    hunks.iter().map(|hunk| {
        let Hunk { start_line, end_line } = *hunk;
        ensure!(start_line > 0 && end_line >= start_line, "invalid hunk");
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
