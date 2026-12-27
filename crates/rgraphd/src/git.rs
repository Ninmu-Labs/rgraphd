//! In-process Git reading via `gix` (zero `git` subprocesses).
//!
//! Reads HEAD trees and blobs directly from `.git/objects`, and computes
//! worktree deltas in milliseconds using the git index + file mtime/size stat.

use crate::parse::git_blob_hash;
use crate::types::{BlobHash, Lang, is_ignored_path};
use anyhow::{Context, Result};
use gix::bstr::ByteSlice;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use walkdir::WalkDir;

/// Two writes this close together can get the same mtime (kernel timestamps advance in ticks).
const MTIME_TICK: Duration = Duration::from_millis(20);

#[derive(Debug, Clone)]
pub struct BaseFileEntry {
    pub rel_path: String,
    pub blob_hash: BlobHash,
    pub lang: Lang,
}

#[derive(Debug, Clone)]
pub struct WorktreeDelta {
    pub head_commit: BlobHash,
    /// Files added or modified relative to base (with their current blob hash + optional disk bytes if dirty).
    pub changed: HashMap<String, (BlobHash, Option<Vec<u8>>)>,
    /// Files present in base but absent in this worktree.
    pub deleted: Vec<String>,
}

/// Open a git repository or linked worktree via `gix`.
pub fn open_repo(path: &Path) -> Result<gix::Repository> {
    gix::discover(path).with_context(|| format!("failed to open git repo at {}", path.display()))
}

/// Resolve any path (primary checkout or linked worktree) to its primary repo root.
/// A worktree of a bare repository has no primary checkout and resolves to itself.
pub fn primary_repo_root(path: &Path) -> Result<PathBuf> {
    let repo = open_repo(path)?;
    // In a linked worktree this path ends in `../..`, which hides the directory's name.
    let common = fs::canonicalize(repo.common_dir())?;
    if repo.git_dir() != repo.common_dir() {
        let primary = gix::open(&common)?;
        let root = primary.workdir().or(repo.workdir()).unwrap_or(path);
        return Ok(fs::canonicalize(root)?);
    }
    let root = if common.file_name().is_some_and(|n| n == ".git") {
        common.parent().unwrap_or(&common).to_path_buf()
    } else {
        repo.workdir().unwrap_or(path).to_path_buf()
    };
    Ok(fs::canonicalize(&root).unwrap_or(root))
}

/// The Git directory that a repository shares with all its linked worktrees.
pub fn shared_git_dir(path: &Path) -> Option<PathBuf> {
    let dot_git = path.join(".git");
    if dot_git.is_dir() {
        return fs::canonicalize(dot_git).ok();
    }
    fs::canonicalize(gix::discover(path).ok()?.common_dir()).ok()
}

/// Read the 20-byte HEAD commit OID, or zeroed bytes for non-git / unborn repos.
pub fn head_commit_oid(repo: &gix::Repository) -> Result<BlobHash> {
    let id = repo.head_id().context("HEAD has no commit")?;
    Ok(oid_to_bytes(id.detach()))
}

pub(crate) fn oid_to_bytes(id: gix::ObjectId) -> BlobHash {
    let mut out = [0u8; 20];
    let slice = id.as_bytes();
    let n = slice.len().min(20);
    out[..n].copy_from_slice(&slice[..n]);
    out
}

/// List all supported source files at HEAD directly from the git tree (no disk reads!).
/// Falls back to a filtered filesystem walk if the directory is not a git repo.
pub fn list_base_files(repo_root: &Path) -> Result<(BlobHash, Vec<BaseFileEntry>)> {
    if let Ok(repo) = gix::open(repo_root)
        && let Ok(head_id) = repo.head_id()
    {
        let commit_oid = oid_to_bytes(head_id.detach());
        let commit = head_id.object()?.into_commit();
        let tree = commit.tree()?;
        let mut files = Vec::new();
        walk_gix_tree(&repo, &tree, "", &mut files, &mut |_, _| {})?;
        return Ok((commit_oid, files));
    }

    // Fallback for non-git or unborn repos: walk working tree.
    let mut files = Vec::new();
    for entry in WalkDir::new(repo_root)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            !crate::types::IGNORED_DIRS.contains(&name.as_ref())
        })
        .flatten()
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(repo_root) else {
            continue;
        };
        let Some(lang) = Lang::from_path(rel) else {
            continue;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if is_ignored_path(&rel_str) {
            continue;
        }
        if let Ok(bytes) = fs::read(entry.path()) {
            files.push(BaseFileEntry {
                rel_path: rel_str,
                blob_hash: git_blob_hash(&bytes),
                lang,
            });
        }
    }
    Ok(([0u8; 20], files))
}

pub(crate) fn walk_gix_tree(
    repo: &gix::Repository,
    tree: &gix::Tree<'_>,
    prefix: &str,
    out: &mut Vec<BaseFileEntry>,
    record_oid: &mut impl FnMut(BlobHash, gix::ObjectId),
) -> Result<()> {
    for entry in tree.iter() {
        let entry = entry?;
        let name = entry.filename().to_str_lossy();
        if crate::types::IGNORED_DIRS.contains(&name.as_ref()) {
            continue;
        }
        let rel = if prefix.is_empty() {
            name.into_owned()
        } else {
            format!("{prefix}/{name}")
        };
        let mode = entry.mode();
        if mode.is_tree() {
            let sub = find_tree(repo, entry.oid())?;
            walk_gix_tree(repo, &sub, &rel, out, record_oid)?;
        } else if mode.is_blob()
            && let Some(lang) = Lang::from_path(Path::new(&rel))
        {
            let oid = entry.oid().to_owned();
            let blob_hash = oid_to_bytes(oid);
            record_oid(blob_hash, oid);
            out.push(BaseFileEntry {
                rel_path: rel,
                blob_hash,
                lang,
            });
        }
    }
    Ok(())
}

/// Read blob bytes from an already-open `gix::Repository` (avoids re-parsing pack indices per file).
pub fn read_blob_from_open_repo(repo: &gix::Repository, hash: BlobHash) -> Option<Vec<u8>> {
    let oid = gix::ObjectId::Sha1(hash);
    let obj = repo.find_object(oid).ok()?;
    Some(obj.data.clone())
}

/// Read blob bytes directly from `.git/objects` (opens repo once; prefer `read_blob_from_open_repo` in loops).
pub fn read_blob_from_git(repo_root: &Path, hash: BlobHash) -> Option<Vec<u8>> {
    let repo = gix::open(repo_root).ok()?;
    read_blob_from_open_repo(&repo, hash)
}

/// Cheap summary of everything `worktree_delta` depends on: HEAD, plus the staged blob, size and
/// mtime of each tracked source file. Reads no file contents.
///
/// `None` means unknown: Git could not be read, or a file was written so recently that another
/// write could leave its mtime unchanged.
pub fn worktree_fingerprint(worktree_root: &Path) -> Option<u64> {
    let repo = gix::open(worktree_root).ok()?;
    let mut hasher = DefaultHasher::new();
    repo.head_id().ok()?.detach().hash(&mut hasher);
    let index = repo.index().ok()?;
    for entry in index.entries() {
        let rel = entry.path(&index).to_str_lossy();
        if is_ignored_path(&rel) || Lang::from_path(Path::new(rel.as_ref())).is_none() {
            continue;
        }
        rel.hash(&mut hasher);
        entry.id.hash(&mut hasher);
        // Taken before the stat, so a slow scan can't make a fresh write look settled.
        let now = SystemTime::now();
        let stat = match fs::metadata(worktree_root.join(rel.as_ref())) {
            Ok(meta) => {
                let mtime = meta.modified().ok()?;
                let age = now
                    .duration_since(mtime)
                    .unwrap_or_else(|ahead| ahead.duration());
                if age < MTIME_TICK {
                    return None;
                }
                Some((meta.len(), mtime))
            }
            Err(_) => None,
        };
        stat.hash(&mut hasher);
    }
    Some(hasher.finish())
}

/// Compute the delta between a worktree (its HEAD + dirty working files) and a base file map.
///
/// Zero `git` subprocesses: compares HEAD tree OIDs in-memory, then stats index entries
/// to detect dirty working-tree files in milliseconds.
pub fn worktree_delta(
    worktree_root: &Path,
    base_files: &HashMap<String, BlobHash>,
) -> Result<WorktreeDelta> {
    let repo = gix::open(worktree_root)
        .with_context(|| format!("failed to open worktree at {}", worktree_root.display()))?;
    let head_id = repo.head_id().context("worktree HEAD has no commit")?;
    let head_commit = oid_to_bytes(head_id.detach());
    let tree = head_id.object()?.into_commit().tree()?;

    let mut head_entries = Vec::new();
    walk_gix_tree(&repo, &tree, "", &mut head_entries, &mut |_, _| {})?;

    let mut head_map: HashMap<String, BlobHash> = HashMap::with_capacity(head_entries.len());
    let mut changed: HashMap<String, (BlobHash, Option<Vec<u8>>)> = HashMap::new();

    for e in head_entries {
        if base_files.get(&e.rel_path) != Some(&e.blob_hash) {
            changed.insert(e.rel_path.clone(), (e.blob_hash, None));
        }
        head_map.insert(e.rel_path, e.blob_hash);
    }

    let mut deleted: Vec<String> = base_files
        .keys()
        .filter(|p| !head_map.contains_key(*p))
        .cloned()
        .collect();

    // Check git index against working tree via fast stat (mtime + size).
    let mut deleted_set: HashSet<String> = deleted.iter().cloned().collect();
    if let Ok(index) = repo.index() {
        let written = index.timestamp();
        let index_time = (written.unix_seconds(), written.nanoseconds());
        for entry in index.entries() {
            let rel = entry.path(&index).to_str_lossy();
            if is_ignored_path(&rel) || Lang::from_path(Path::new(rel.as_ref())).is_none() {
                continue;
            }
            let full = worktree_root.join(rel.as_ref());
            match fs::metadata(&full) {
                Ok(meta) => {
                    let mtime = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .unwrap_or_default();
                    let size = meta.len() as u32;
                    let stat = &entry.stat;
                    let idx_hash = oid_to_bytes(entry.id);
                    // Some Git implementations leave the nanoseconds in the index at 0.
                    let same_mtime = mtime.as_secs() as u32 == stat.mtime.secs
                        && (stat.mtime.nsecs == 0 || mtime.subsec_nanos() == stat.mtime.nsecs);
                    // A file as new as the index may have changed right after Git looked at it.
                    let racy = (mtime.as_secs() as i64, mtime.subsec_nanos()) >= index_time;
                    // Staged change (index != base) or dirty working tree (mtime/size != index).
                    if size != stat.size || !same_mtime || racy {
                        if let Ok(bytes) = fs::read(&full) {
                            let disk_hash = git_blob_hash(&bytes);
                            if base_files.get(rel.as_ref()) != Some(&disk_hash) {
                                changed.insert(rel.into_owned(), (disk_hash, Some(bytes)));
                            } else {
                                changed.remove(rel.as_ref());
                            }
                        }
                    } else if base_files.get(rel.as_ref()) != Some(&idx_hash) {
                        changed.insert(rel.into_owned(), (idx_hash, None));
                    }
                }
                Err(_) => {
                    // Deleted in working tree.
                    let rel_owned = rel.into_owned();
                    changed.remove(&rel_owned);
                    if base_files.contains_key(&rel_owned) && deleted_set.insert(rel_owned.clone())
                    {
                        deleted.push(rel_owned);
                    }
                }
            }
        }
    }

    Ok(WorktreeDelta {
        head_commit,
        changed,
        deleted,
    })
}

fn find_tree(repo: &gix::Repository, oid: impl Into<gix::ObjectId>) -> Result<gix::Tree<'_>> {
    Ok(repo.find_object(oid)?.try_into_tree()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_lookup_rejects_a_blob() {
        let dir = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(dir.path()).unwrap();
        let blob = repo.write_blob(b"ordinary file").unwrap();
        assert!(find_tree(&repo, blob).is_err());
    }
}
