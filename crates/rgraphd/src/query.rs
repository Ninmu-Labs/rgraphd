//! Drop-in compatible implementation of all 21 `gortex mcp --tools nav` MCP tools.

use crate::git;
use crate::resolve::{OverlayCache, WorktreeOverlay};
use crate::store::{BlobStore, GraphSnapshot};
use crate::text::TextIndex;
use crate::types::{
    BlobHash, EdgeKind, FLAG_EXPORTED, FLAG_IS_TEST, SymKind, blob_u32_id, hex_encode,
};
use anyhow::{Context, Result, bail};
use globset::Glob;
use parking_lot::RwLock;
use roaring::RoaringBitmap;
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Shared read-only query state accessed lock-free by the query thread pool.
pub struct QueryEngine {
    pub data_dir: PathBuf,
    pub store: Arc<BlobStore>,
    pub text: Arc<TextIndex>,
    pub snapshots: RwLock<HashMap<String, Arc<GraphSnapshot>>>,
    pub overlays: OverlayCache,
}

impl QueryEngine {
    pub fn new(data_dir: PathBuf, store: Arc<BlobStore>, text: Arc<TextIndex>) -> Self {
        Self {
            data_dir,
            store,
            text,
            snapshots: RwLock::new(HashMap::new()),
            overlays: OverlayCache::new(),
        }
    }

    pub fn insert_snapshot(&self, snap: Arc<GraphSnapshot>) {
        self.snapshots.write().insert(snap.repo_name.clone(), snap);
    }

    pub fn remove_snapshot(&self, repo_name: &str) {
        self.snapshots.write().remove(repo_name);
    }

    pub fn active_snapshots(&self, repo_filter: Option<&str>) -> Vec<Arc<GraphSnapshot>> {
        let guard = self.snapshots.read();
        guard
            .values()
            .filter(|s| repo_filter.is_none_or(|r| s.repo_name == r))
            .cloned()
            .collect()
    }

    /// Resolve an optional `view.root` / `view.worktree` path into a cached `WorktreeOverlay`.
    /// `None` if the worktree belongs to another repository than `snap`.
    fn resolve_overlay(&self, args: &Value, snap: &GraphSnapshot) -> Option<Arc<WorktreeOverlay>> {
        let wt_path = view_path(args)?;
        if !wt_path.exists() {
            let _ = self.store.remove_manifest(wt_path);
            self.overlays.invalidate(wt_path);
            return None;
        }
        if git::shared_git_dir(wt_path) != git::shared_git_dir(&snap.repo_root) {
            return None;
        }
        self.overlays.get_or_build(wt_path, snap, &self.store).ok()
    }

    /// Dispatch any of the 21 gortex-compatible MCP tools.
    pub fn call_tool(&self, name: &str, args: &Value) -> Result<Value> {
        match name {
            "explore" => self.tool_explore(args),
            "smart_context" => self.tool_smart_context(args),
            "get_symbol" => self.tool_get_symbol(args),
            "get_symbol_source" => self.tool_get_symbol_source(args),
            "get_callers" => self.tool_get_callers(args),
            "get_call_chain" => self.tool_get_call_chain(args),
            "find_usages" => self.tool_find_usages(args),
            "find_implementations" => self.tool_find_implementations(args),
            "find_overrides" => self.tool_find_overrides(args),
            "get_editing_context" => self.tool_get_editing_context(args),
            "search_symbols" => self.tool_search_symbols(args),
            "search_text" => self.tool_search_text(args),
            "find_files" => self.tool_find_files(args),
            "get_file_summary" => self.tool_get_file_summary(args),
            "get_repo_outline" => self.tool_get_repo_outline(args),
            "get_dependencies" => self.tool_get_dependencies(args),
            "get_dependents" => self.tool_get_dependents(args),
            "read_file" => self.tool_read_file(args),
            "graph_stats" => self.tool_graph_stats(),
            "tool_profile" => self.tool_profile(args),
            "tools_search" => self.tool_tools_search(args),
            _ => bail!("unknown tool: {name}"),
        }
    }

    // -------------------------------------------------------------------------
    // Navigation & graph tools (10)
    // -------------------------------------------------------------------------

    fn tool_explore(&self, args: &Value) -> Result<Value> {
        let task = req_str(args, "task")?;
        let max_symbols = arg_usize(args, "max_symbols", 10);
        let token_budget = arg_usize(args, "token_budget", 1600);
        let repo = arg_str(args, "repo");
        let path_filter = arg_str(args, "path");

        let ranked = self.rank_symbols(task, repo, path_filter, None, max_symbols);
        let mut char_budget = token_budget * 4;
        let mut symbols_out = Vec::new();
        let mut changed_summary = Vec::new();

        for (snap, sym_id, score) in ranked {
            if let Some(ov) = self.resolve_overlay(args, &snap)
                && changed_summary.is_empty()
            {
                changed_summary = ov.changed_symbol_summary.clone();
            }
            let n = &snap.nodes()[sym_id as usize];
            let rel_path = snap.file_path(n.file_id);
            let mut item = format_node_brief(&snap, sym_id);
            item["score"] = json!(score);
            if char_budget > 120
                && let Ok(snippet) = read_lines_from_disk(
                    &snap.repo_root.join(rel_path),
                    n.start_line,
                    n.end_line,
                    0,
                )
            {
                let take = snippet.floor_char_boundary(snippet.len().min(char_budget));
                item["source"] = json!(&snippet[..take]);
                char_budget = char_budget.saturating_sub(take);
            }
            symbols_out.push(item);
        }

        let mut resp = json!({
            "task": task,
            "symbols": symbols_out,
        });
        if !changed_summary.is_empty() {
            resp["worktree_changed_symbols"] = json!(changed_summary);
        }
        Ok(resp)
    }

    fn tool_smart_context(&self, args: &Value) -> Result<Value> {
        let task = req_str(args, "task")?;
        let max_symbols = arg_usize(args, "max_symbols", 5);
        let token_budget = arg_usize(args, "token_budget", 8000);
        let repo = arg_str(args, "repo");
        let path_filter = arg_str(args, "path");
        let entry_point = arg_str(args, "entry_point");

        let mut candidates = Vec::new();
        if let Some(ep) = entry_point
            && let Some((snap, sid)) = self.locate_symbol(ep, args)
        {
            candidates.push((snap, sid, 1000u32));
        }
        for hit in self.rank_symbols(task, repo, path_filter, None, max_symbols * 2) {
            if !candidates
                .iter()
                .any(|(s, id, _)| s.repo_name == hit.0.repo_name && *id == hit.1)
            {
                candidates.push(hit);
            }
            if candidates.len() >= max_symbols {
                break;
            }
        }

        let mut char_budget = token_budget * 4;
        let mut focus = Vec::new();
        let mut neighbors = Vec::new();

        for (snap, sym_id, score) in candidates {
            let n = &snap.nodes()[sym_id as usize];
            let rel_path = snap.file_path(n.file_id);
            let mut item = format_node_brief(&snap, sym_id);
            item["score"] = json!(score);
            if char_budget > 120
                && let Ok(src) = read_lines_from_disk(
                    &snap.repo_root.join(rel_path),
                    n.start_line,
                    n.end_line,
                    2,
                )
            {
                let take = src.floor_char_boundary(src.len().min(char_budget));
                item["source"] = json!(&src[..take]);
                char_budget = char_budget.saturating_sub(take);
            }
            // Add direct callers & callees summary
            for e in snap.node_outgoing(sym_id).iter().take(5) {
                neighbors.push(json!({
                    "relation": e.kind().as_str(),
                    "from": snap.node_id_string(sym_id),
                    "to": snap.node_id_string(e.target),
                }));
            }
            for e in snap.node_incoming(sym_id).iter().take(5) {
                neighbors.push(json!({
                    "relation": e.kind().as_str(),
                    "from": snap.node_id_string(e.target),
                    "to": snap.node_id_string(sym_id),
                }));
            }
            focus.push(item);
        }

        Ok(json!({
            "task": task,
            "focus_symbols": focus,
            "neighbors": neighbors,
        }))
    }

    fn tool_get_symbol(&self, args: &Value) -> Result<Value> {
        let id = req_str(args, "id")?;
        let detail = arg_str(args, "detail").unwrap_or("brief");
        let Some((snap, sym_id)) = self.locate_symbol(id, args) else {
            bail!("symbol not found: {id}");
        };
        let mut out = format_node_brief(&snap, sym_id);
        out["caller_count"] = json!(snap.node_incoming(sym_id).len());
        out["callee_count"] = json!(snap.node_outgoing(sym_id).len());
        if detail == "full" {
            out["callers"] = json!(
                snap.node_incoming(sym_id)
                    .iter()
                    .take(50)
                    .map(|e| json!({"id": snap.node_id_string(e.target), "kind": e.kind().as_str(), "line": e.line()}))
                    .collect::<Vec<_>>()
            );
            out["callees"] = json!(
                snap.node_outgoing(sym_id)
                    .iter()
                    .take(50)
                    .map(|e| json!({"id": snap.node_id_string(e.target), "kind": e.kind().as_str(), "line": e.line()}))
                    .collect::<Vec<_>>()
            );
        }
        Ok(out)
    }

    fn tool_get_symbol_source(&self, args: &Value) -> Result<Value> {
        let id = req_str(args, "id")?;
        let ctx_lines = arg_usize(args, "context_lines", 3) as u32;
        let Some((snap, sym_id)) = self.locate_symbol(id, args) else {
            bail!("symbol not found: {id}");
        };
        let n = &snap.nodes()[sym_id as usize];
        let rel_path = snap.file_path(n.file_id);
        let root = self
            .resolve_overlay(args, &snap)
            .map(|o| o.worktree_root.clone())
            .unwrap_or_else(|| snap.repo_root.clone());
        let source =
            read_lines_from_disk(&root.join(rel_path), n.start_line, n.end_line, ctx_lines)?;
        Ok(json!({
            "id": snap.node_id_string(sym_id),
            "file": rel_path,
            "start_line": n.start_line,
            "end_line": n.end_line,
            "source": source,
        }))
    }

    fn tool_get_callers(&self, args: &Value) -> Result<Value> {
        let id = req_str(args, "id")?;
        let depth = arg_usize(args, "depth", 2).clamp(1, 8);
        let limit = arg_usize(args, "limit", 50);
        let exclude_tests = arg_bool(args, "exclude_tests", false);
        let compact = arg_bool(args, "compact", false);

        let Some((snap, start_id)) = self.locate_symbol(id, args) else {
            bail!("symbol not found: {id}");
        };
        let overlay = self.resolve_overlay(args, &snap);
        let results = bfs_traverse(
            &snap,
            overlay.as_deref(),
            start_id,
            depth,
            limit,
            true,
            exclude_tests,
            Some(&[EdgeKind::Calls, EdgeKind::References]),
        );
        Ok(format_traversal_result(&snap, id, results, compact))
    }

    fn tool_get_call_chain(&self, args: &Value) -> Result<Value> {
        let id = req_str(args, "id")?;
        let depth = arg_usize(args, "depth", 4).clamp(1, 8);
        let limit = arg_usize(args, "limit", 50);
        let compact = arg_bool(args, "compact", false);

        let Some((snap, start_id)) = self.locate_symbol(id, args) else {
            bail!("symbol not found: {id}");
        };
        let overlay = self.resolve_overlay(args, &snap);
        let results = bfs_traverse(
            &snap,
            overlay.as_deref(),
            start_id,
            depth,
            limit,
            false,
            false,
            Some(&[EdgeKind::Calls]),
        );
        Ok(format_traversal_result(&snap, id, results, compact))
    }

    fn tool_find_usages(&self, args: &Value) -> Result<Value> {
        let id = req_str(args, "id")?;
        let limit = arg_usize(args, "limit", 50);
        let exclude_tests = arg_bool(args, "exclude_tests", false);
        let group_by = arg_str(args, "group_by");
        let compact = arg_bool(args, "compact", false);

        let Some((snap, sym_id)) = self.locate_symbol(id, args) else {
            bail!("symbol not found: {id}");
        };
        let overlay = self.resolve_overlay(args, &snap);
        let mut usages = Vec::new();
        for e in snap.node_incoming(sym_id) {
            let caller = &snap.nodes()[e.target as usize];
            if exclude_tests && (caller.flags & FLAG_IS_TEST) != 0 {
                continue;
            }
            if let Some(ov) = overlay.as_deref()
                && ov.tombstoned_files.contains(caller.file_id)
            {
                continue;
            }
            usages.push(json!({
                "id": snap.node_id_string(e.target),
                "file": snap.file_path(caller.file_id),
                "line": e.line(),
                "kind": e.kind().as_str(),
                "signature": snap.get_str(caller.sig_str),
            }));
            if limit > 0 && usages.len() >= limit {
                break;
            }
        }
        if let Some(ov) = overlay.as_deref() {
            let target_id = snap.node_id_string(sym_id);
            for oe in &ov.overlay_edges {
                if oe.to_id == target_id && (limit == 0 || usages.len() < limit) {
                    usages.push(json!({
                        "id": oe.from_id,
                        "line": oe.line,
                        "kind": oe.kind.as_str(),
                        "overlay": true,
                    }));
                }
            }
        }
        if compact {
            let lines: Vec<String> = usages
                .iter()
                .map(|u| {
                    format!(
                        "{}:{} [{}]",
                        u["id"].as_str().unwrap_or(""),
                        u["line"],
                        u["kind"].as_str().unwrap_or("")
                    )
                })
                .collect();
            return Ok(json!({ "id": id, "count": lines.len(), "lines": lines }));
        }
        if group_by == Some("file") {
            let mut by_file: BTreeMap<String, Vec<Value>> = BTreeMap::new();
            for u in usages {
                let f = u["file"].as_str().unwrap_or("").to_string();
                by_file.entry(f).or_default().push(u);
            }
            return Ok(json!({ "id": id, "by_file": by_file }));
        }
        Ok(json!({ "id": id, "count": usages.len(), "usages": usages }))
    }

    fn tool_find_implementations(&self, args: &Value) -> Result<Value> {
        let id = req_str(args, "id")?;
        let Some((snap, sym_id)) = self.locate_symbol(id, args) else {
            bail!("symbol not found: {id}");
        };
        let impls: Vec<Value> = snap
            .node_incoming(sym_id)
            .iter()
            .filter(|e| e.kind() == EdgeKind::Implements)
            .map(|e| format_node_brief(&snap, e.target))
            .collect();
        Ok(json!({ "id": id, "implementations": impls }))
    }

    fn tool_find_overrides(&self, args: &Value) -> Result<Value> {
        let id = req_str(args, "id")?;
        let direction = arg_str(args, "direction").unwrap_or("children");
        let Some((snap, sym_id)) = self.locate_symbol(id, args) else {
            bail!("symbol not found: {id}");
        };
        let edges = if direction == "parents" {
            snap.node_outgoing(sym_id)
        } else {
            snap.node_incoming(sym_id)
        };
        let items: Vec<Value> = edges
            .iter()
            .filter(|e| matches!(e.kind(), EdgeKind::Overrides | EdgeKind::Implements))
            .map(|e| format_node_brief(&snap, e.target))
            .collect();
        Ok(json!({ "id": id, "direction": direction, "overrides": items }))
    }

    fn tool_get_editing_context(&self, args: &Value) -> Result<Value> {
        let path = req_str(args, "path")?;
        let Some((snap, file_id)) = self.locate_file(path, args) else {
            bail!("file not found: {path}");
        };
        let f = &snap.files()[file_id as usize];
        let mut symbols = Vec::new();
        let mut external_callers = HashSet::new();
        for sid in f.sym_start..f.sym_end {
            symbols.push(format_node_brief(&snap, sid));
            for e in snap.node_incoming(sid) {
                let caller = &snap.nodes()[e.target as usize];
                if caller.file_id != file_id {
                    external_callers.insert(snap.node_id_string(e.target));
                }
            }
        }
        let mut resp = json!({
            "repo": snap.repo_name,
            "path": snap.file_path(file_id),
            "line_count": f.line_count,
            "symbols": symbols,
            "external_callers": external_callers.into_iter().take(30).collect::<Vec<_>>(),
        });
        if let Some(ov) = self.resolve_overlay(args, &snap)
            && !ov.changed_symbol_summary.is_empty()
        {
            resp["worktree_changed_symbols"] = json!(ov.changed_symbol_summary);
        }
        Ok(resp)
    }

    // -------------------------------------------------------------------------
    // Search & file tools (8)
    // -------------------------------------------------------------------------

    fn tool_search_symbols(&self, args: &Value) -> Result<Value> {
        let query = req_str(args, "query")?;
        let repo = arg_str(args, "repo");
        let path_filter = arg_str(args, "path");
        let kind_filter = arg_str(args, "kind");
        let limit = arg_usize(args, "limit", 20);
        let compact = arg_bool(args, "compact", false);

        let ranked = self.rank_symbols(query, repo, path_filter, kind_filter, limit);
        if compact {
            let lines: Vec<String> = ranked
                .iter()
                .map(|(snap, sid, _)| {
                    let n = &snap.nodes()[*sid as usize];
                    format!(
                        "{} [{}] {}:{}",
                        snap.node_id_string(*sid),
                        SymKind::from_u8(n.kind).as_str(),
                        n.start_line,
                        snap.get_str(n.sig_str)
                    )
                })
                .collect();
            return Ok(json!({ "count": lines.len(), "lines": lines }));
        }
        let results: Vec<Value> = ranked
            .into_iter()
            .map(|(snap, sid, score)| {
                let mut v = format_node_brief(&snap, sid);
                v["score"] = json!(score);
                v
            })
            .collect();
        Ok(json!({ "count": results.len(), "results": results }))
    }

    fn tool_search_text(&self, args: &Value) -> Result<Value> {
        let query = arg_str(args, "query").unwrap_or("");
        let is_regex = arg_bool(args, "regexp", false);
        let repo = arg_str(args, "repo");
        let path_filter = arg_str(args, "path");
        let limit = arg_usize(args, "limit", 100).clamp(1, 1000);

        let snaps = self.active_snapshots(repo);
        let mut active_blobs = RoaringBitmap::new();
        let mut blob_to_paths: HashMap<BlobHash, Vec<(String, String)>> = HashMap::new();

        for snap in &snaps {
            let overlay = self.resolve_overlay(args, snap);
            for (fid, f) in snap.files().iter().enumerate() {
                let p = snap.get_str(f.path_str);
                if !matches_path_prefix(p, path_filter) {
                    continue;
                }
                if let Some(ov) = overlay.as_deref()
                    && ov.tombstoned_files.contains(fid as u32)
                {
                    continue;
                }
                active_blobs.insert(blob_u32_id(&f.blob_hash));
                blob_to_paths
                    .entry(f.blob_hash)
                    .or_default()
                    .push((snap.repo_name.clone(), p.to_string()));
            }
            if let Some(ov) = overlay.as_deref() {
                for (p, h) in &ov.manifest.changed_files {
                    if matches_path_prefix(p, path_filter) {
                        active_blobs.insert(blob_u32_id(h));
                        blob_to_paths
                            .entry(*h)
                            .or_default()
                            .push((snap.repo_name.clone(), p.clone()));
                    }
                }
            }
        }

        let hits = self
            .text
            .search(query, is_regex, Some(&active_blobs), &blob_to_paths, limit)?;
        let out: Vec<Value> = hits
            .into_iter()
            .map(|h| json!({"repo": h.repo, "path": h.path, "line": h.line, "text": h.text}))
            .collect();
        Ok(json!({ "count": out.len(), "matches": out }))
    }

    fn tool_find_files(&self, args: &Value) -> Result<Value> {
        let query = arg_str(args, "query").map(str::to_ascii_lowercase);
        let glob_pat = arg_str(args, "glob");
        let repo = arg_str(args, "repo");
        let path_filter = arg_str(args, "path");
        let fuzzy = arg_bool(args, "fuzzy", false);
        let limit = arg_usize(args, "limit", 50).clamp(1, 500);

        let matcher = glob_pat
            .and_then(|g| Glob::new(g).ok())
            .map(|g| g.compile_matcher());

        let mut results = Vec::new();
        for snap in self.active_snapshots(repo) {
            for f in snap.files() {
                let p = snap.get_str(f.path_str);
                if !matches_path_prefix(p, path_filter) {
                    continue;
                }
                if let Some(ref m) = matcher
                    && !m.is_match(p)
                {
                    continue;
                }
                if let Some(ref q) = query {
                    let lp = p.to_ascii_lowercase();
                    let ok = if fuzzy {
                        is_subsequence(q, &lp)
                    } else {
                        lp.contains(q)
                    };
                    if !ok {
                        continue;
                    }
                }
                results.push(json!({
                    "repo": snap.repo_name,
                    "path": p,
                    "lines": f.line_count,
                    "symbols": f.sym_end - f.sym_start,
                }));
                if results.len() >= limit {
                    break;
                }
            }
            if results.len() >= limit {
                break;
            }
        }
        Ok(json!({ "count": results.len(), "files": results }))
    }

    fn tool_get_file_summary(&self, args: &Value) -> Result<Value> {
        let path = req_str(args, "path")?;
        let compact = arg_bool(args, "compact", false);
        let Some((snap, file_id)) = self.locate_file(path, args) else {
            bail!("file not found: {path}");
        };
        let f = &snap.files()[file_id as usize];
        if compact {
            let lines: Vec<String> = (f.sym_start..f.sym_end)
                .map(|sid| {
                    let n = &snap.nodes()[sid as usize];
                    format!(
                        "L{}-{} [{}] {}",
                        n.start_line,
                        n.end_line,
                        SymKind::from_u8(n.kind).as_str(),
                        snap.get_str(n.sig_str)
                    )
                })
                .collect();
            return Ok(json!({ "path": snap.file_path(file_id), "lines": lines }));
        }
        let symbols: Vec<Value> = (f.sym_start..f.sym_end)
            .map(|sid| format_node_brief(&snap, sid))
            .collect();
        Ok(json!({
            "repo": snap.repo_name,
            "path": snap.file_path(file_id),
            "line_count": f.line_count,
            "symbols": symbols,
        }))
    }

    fn tool_get_repo_outline(&self, args: &Value) -> Result<Value> {
        let repo = arg_str(args, "repo");
        let mut repos_out = Vec::new();
        for snap in self.active_snapshots(repo) {
            let mut dirs: BTreeMap<String, (u32, u32)> = BTreeMap::new();
            for f in snap.files() {
                let p = snap.get_str(f.path_str);
                let top = p.split('/').next().unwrap_or(p).to_string();
                let entry = dirs.entry(top).or_insert((0, 0));
                entry.0 += 1;
                entry.1 += f.sym_end - f.sym_start;
            }
            repos_out.push(json!({
                "repo": snap.repo_name,
                "root": snap.repo_root,
                "commit": hex_encode(&snap.commit_oid()),
                "files": snap.files().len(),
                "nodes": snap.nodes().len(),
                "edges": snap.fwd_edges().len(),
                "top_dirs": dirs.into_iter().map(|(d, (fc, sc))| json!({"dir": d, "files": fc, "symbols": sc})).collect::<Vec<_>>(),
            }));
        }
        Ok(json!({ "repos": repos_out }))
    }

    fn tool_get_dependencies(&self, args: &Value) -> Result<Value> {
        let id = req_str(args, "id")?;
        let depth = arg_usize(args, "depth", 2).clamp(1, 8);
        let limit = arg_usize(args, "limit", 50);
        let compact = arg_bool(args, "compact", false);
        let Some((snap, start_id)) = self.locate_symbol(id, args) else {
            bail!("symbol not found: {id}");
        };
        let overlay = self.resolve_overlay(args, &snap);
        let results = bfs_traverse(
            &snap,
            overlay.as_deref(),
            start_id,
            depth,
            limit,
            false,
            false,
            None,
        );
        Ok(format_traversal_result(&snap, id, results, compact))
    }

    fn tool_get_dependents(&self, args: &Value) -> Result<Value> {
        let id = req_str(args, "id")?;
        let depth = arg_usize(args, "depth", 3).clamp(1, 8);
        let limit = arg_usize(args, "limit", 50);
        let compact = arg_bool(args, "compact", false);
        let Some((snap, start_id)) = self.locate_symbol(id, args) else {
            bail!("symbol not found: {id}");
        };
        let overlay = self.resolve_overlay(args, &snap);
        let results = bfs_traverse(
            &snap,
            overlay.as_deref(),
            start_id,
            depth,
            limit,
            true,
            false,
            None,
        );
        Ok(format_traversal_result(&snap, id, results, compact))
    }

    fn tool_read_file(&self, args: &Value) -> Result<Value> {
        let path_arg = req_str(args, "path")?;
        let offset = arg_usize(args, "offset", 1).max(1) as u32;
        let limit = args.get("limit").and_then(Value::as_u64).map(|v| v as u32);
        let max_chars = args
            .get("max_chars")
            .and_then(Value::as_u64)
            .map(|v| v as usize);
        let physical = arg_bool(args, "physical_evidence", false);

        let full_path = self.resolve_disk_path(path_arg, args)?;
        let bytes = fs::read(&full_path)
            .with_context(|| format!("failed to read {}", full_path.display()))?;
        let text = String::from_utf8_lossy(&bytes);
        let all_lines: Vec<&str> = text.lines().collect();
        let start_idx = (offset - 1) as usize;
        let end_idx = match limit {
            Some(l) if l > 0 => (start_idx + l as usize).min(all_lines.len()),
            _ => all_lines.len(),
        };
        let mut content = if start_idx < all_lines.len() {
            all_lines[start_idx..end_idx].join("\n")
        } else {
            String::new()
        };
        if let Some(mc) = max_chars
            && content.len() > mc
        {
            content.truncate(content.floor_char_boundary(mc));
        }
        let mut resp = json!({
            "path": full_path,
            "offset": offset,
            "total_lines": all_lines.len(),
            "content": content,
        });
        if physical {
            let mut h = Sha1::new();
            h.update(&bytes);
            resp["physical_evidence"] = json!({
                "bytes": bytes.len(),
                "sha1": hex_encode(&h.finalize()),
            });
        }
        Ok(resp)
    }

    // -------------------------------------------------------------------------
    // Meta & stats tools (3)
    // -------------------------------------------------------------------------

    fn tool_graph_stats(&self) -> Result<Value> {
        let (stored_blobs, redb_bytes) = self.store.stats();
        let tantivy_bytes = self.text.disk_bytes();
        let mut total_files = 0usize;
        let mut total_nodes = 0usize;
        let mut total_edges = 0usize;
        let mut csr_bytes = 0u64;
        let mut repos = Vec::new();

        for snap in self.active_snapshots(None) {
            total_files += snap.files().len();
            total_nodes += snap.nodes().len();
            total_edges += snap.fwd_edges().len();
            csr_bytes += snap.disk_bytes();
            repos.push(json!({
                "repo": snap.repo_name,
                "root": snap.repo_root,
                "files": snap.files().len(),
                "nodes": snap.nodes().len(),
                "edges": snap.fwd_edges().len(),
                "csr_bytes": snap.disk_bytes(),
            }));
        }

        let dedup_ratio = if stored_blobs > 0 {
            total_files as f64 / stored_blobs as f64
        } else {
            1.0
        };

        Ok(json!({
            "engine": "rgraphd",
            "repos": repos,
            "totals": {
                "files": total_files,
                "nodes": total_nodes,
                "edges": total_edges,
            },
            "telemetry": {
                "rss_bytes": current_rss_bytes(),
                "disk_bytes": redb_bytes + csr_bytes + tantivy_bytes,
                "redb_bytes": redb_bytes,
                "csr_bytes": csr_bytes,
                "tantivy_bytes": tantivy_bytes,
                "stored_blobs": stored_blobs,
                "blob_dedup_ratio": dedup_ratio,
                "active_worktree_overlays": self.overlays.active_count(),
                "overlay_cache_hit_rate": self.overlays.hit_rate(),
            }
        }))
    }

    fn tool_profile(&self, args: &Value) -> Result<Value> {
        let filter = arg_str(args, "tool");
        let tools: Vec<Value> = TOOL_CATALOG
            .iter()
            .filter(|(name, _)| filter.is_none_or(|f| *name == f))
            .map(|(name, desc)| json!({"name": name, "enabled": true, "scope": "nav", "description": desc}))
            .collect();
        Ok(json!({ "profile": "nav", "tools": tools }))
    }

    fn tool_tools_search(&self, args: &Value) -> Result<Value> {
        let q = arg_str(args, "query").unwrap_or("").to_ascii_lowercase();
        let max_results = arg_usize(args, "max_results", 10).clamp(1, 21);
        let matched: Vec<Value> = TOOL_CATALOG
            .iter()
            .filter(|(name, desc)| {
                q.is_empty()
                    || name.to_ascii_lowercase().contains(&q)
                    || desc.to_ascii_lowercase().contains(&q)
            })
            .take(max_results)
            .map(|(name, desc)| json!({"name": name, "description": desc}))
            .collect();
        Ok(json!({ "count": matched.len(), "tools": matched }))
    }

    // -------------------------------------------------------------------------
    // Helpers
    // -------------------------------------------------------------------------

    /// Snapshots to look an id or path up in. Several repos can have the same one, so the repo that
    /// the `view` worktree belongs to comes first.
    fn lookup_snapshots(&self, args: &Value) -> Vec<Arc<GraphSnapshot>> {
        let mut snaps = self.active_snapshots(arg_str(args, "repo"));
        if snaps.len() > 1
            && let Some(dir) = view_path(args).and_then(git::shared_git_dir)
        {
            snaps.sort_by_cached_key(|s| git::shared_git_dir(&s.repo_root).as_ref() != Some(&dir));
        }
        snaps
    }

    fn locate_symbol(&self, id: &str, args: &Value) -> Option<(Arc<GraphSnapshot>, u32)> {
        for snap in self.lookup_snapshots(args) {
            if let Some(sid) = snap.resolve_node_id(id) {
                return Some((snap, sid));
            }
        }
        None
    }

    fn locate_file(&self, path: &str, args: &Value) -> Option<(Arc<GraphSnapshot>, u32)> {
        for snap in self.lookup_snapshots(args) {
            let cleaned = path
                .strip_prefix(&format!("{}/", snap.repo_name))
                .unwrap_or(path);
            if let Some(fid) = snap.find_file_by_path(cleaned) {
                return Some((snap, fid));
            }
        }
        None
    }

    fn resolve_disk_path(&self, path_arg: &str, args: &Value) -> Result<PathBuf> {
        let p = Path::new(path_arg);
        if p.is_absolute() && p.exists() {
            return Ok(p.to_path_buf());
        }
        // With a worktree in view, files come from there and never from another repo.
        let view = view_path(args).filter(|p| gix::open(*p).is_ok());
        for snap in self.active_snapshots(arg_str(args, "repo")) {
            let cleaned = path_arg
                .strip_prefix(&format!("{}/", snap.repo_name))
                .unwrap_or(path_arg);
            let candidate = view.unwrap_or(&snap.repo_root).join(cleaned);
            if candidate.exists() {
                return Ok(candidate);
            }
        }
        bail!("file not found on disk: {path_arg}");
    }

    fn rank_symbols(
        &self,
        query: &str,
        repo: Option<&str>,
        path_filter: Option<&str>,
        kind_filter: Option<&str>,
        limit: usize,
    ) -> Vec<(Arc<GraphSnapshot>, u32, u32)> {
        let tokens: Vec<String> = query
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .filter(|t| t.len() >= 2)
            .map(|t| t.to_ascii_lowercase())
            .collect();
        let q_lower = query.to_ascii_lowercase();
        let allowed_kinds: Option<HashSet<&str>> =
            kind_filter.map(|k| k.split(',').map(str::trim).collect());

        let mut scored: Vec<(Arc<GraphSnapshot>, u32, u32)> = Vec::new();
        for snap in self.active_snapshots(repo) {
            // Fast path: exact name lookup via O(log N) hash index first.
            if tokens.len() <= 1 && !q_lower.is_empty() {
                for sid in snap.find_symbols_by_name(&q_lower) {
                    let n = &snap.nodes()[sid as usize];
                    if allowed_kinds
                        .as_ref()
                        .is_some_and(|ks| !ks.contains(SymKind::from_u8(n.kind).as_str()))
                    {
                        continue;
                    }
                    if !matches_path_prefix(snap.file_path(n.file_id), path_filter) {
                        continue;
                    }
                    scored.push((Arc::clone(&snap), sid, 100));
                }
            }

            if scored.len() < limit {
                for (idx, n) in snap.nodes().iter().enumerate() {
                    if allowed_kinds
                        .as_ref()
                        .is_some_and(|ks| !ks.contains(SymKind::from_u8(n.kind).as_str()))
                    {
                        continue;
                    }
                    let path = snap.file_path(n.file_id);
                    if !matches_path_prefix(path, path_filter) {
                        continue;
                    }
                    let name = snap.get_str(n.name_str);
                    let name_l = name.to_ascii_lowercase();
                    let mut score = 0u32;
                    if name_l == q_lower {
                        score += 100;
                    } else if name_l.starts_with(&q_lower) && !q_lower.is_empty() {
                        score += 60;
                    } else if name_l.contains(&q_lower) && !q_lower.is_empty() {
                        score += 40;
                    } else if !tokens.is_empty() {
                        let sig_l = snap.get_str(n.sig_str).to_ascii_lowercase();
                        let doc_l = snap.get_str(n.doc_str).to_ascii_lowercase();
                        for tok in &tokens {
                            if name_l.contains(tok) {
                                score += 25;
                            } else if sig_l.contains(tok) {
                                score += 10;
                            } else if doc_l.contains(tok) || path.to_ascii_lowercase().contains(tok)
                            {
                                score += 5;
                            }
                        }
                    }
                    if score > 0 {
                        if (n.flags & FLAG_EXPORTED) != 0 {
                            score += 5;
                        }
                        scored.push((Arc::clone(&snap), idx as u32, score));
                    }
                }
            }
        }
        scored.sort_unstable_by_key(|item| std::cmp::Reverse(item.2));
        let mut seen = HashSet::new();
        scored.retain(|(s, id, _)| seen.insert((s.repo_name.clone(), *id)));
        scored.truncate(limit);
        scored
    }
}

// -----------------------------------------------------------------------------
// Traversal & formatting helpers
// -----------------------------------------------------------------------------

/// The worktree a request asks about, if any.
fn view_path(args: &Value) -> Option<&Path> {
    let view = args.get("view")?;
    view.get("worktree")
        .or_else(|| view.get("root"))
        .or_else(|| view.get("path"))
        .and_then(Value::as_str)
        .map(Path::new)
}

#[allow(clippy::too_many_arguments)]
fn bfs_traverse(
    snap: &GraphSnapshot,
    overlay: Option<&WorktreeOverlay>,
    start_id: u32,
    max_depth: usize,
    limit: usize,
    reverse: bool,
    exclude_tests: bool,
    kind_filter: Option<&[EdgeKind]>,
) -> Vec<(u32, usize, EdgeKind, u32)> {
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    let mut out = Vec::new();
    visited.insert(start_id);
    queue.push_back((start_id, 0usize));

    while let Some((cur, d)) = queue.pop_front() {
        if d >= max_depth || out.len() >= limit {
            continue;
        }
        let edges = if reverse {
            snap.node_incoming(cur)
        } else {
            snap.node_outgoing(cur)
        };
        for e in edges {
            if let Some(allowed) = kind_filter
                && !allowed.contains(&e.kind())
            {
                continue;
            }
            let next = e.target;
            let n = &snap.nodes()[next as usize];
            if exclude_tests && (n.flags & FLAG_IS_TEST) != 0 {
                continue;
            }
            if let Some(ov) = overlay
                && ov.tombstoned_files.contains(n.file_id)
            {
                continue;
            }
            if visited.insert(next) {
                out.push((next, d + 1, e.kind(), e.line()));
                if out.len() >= limit {
                    break;
                }
                queue.push_back((next, d + 1));
            }
        }
    }
    out
}

fn format_node_brief(snap: &GraphSnapshot, sym_id: u32) -> Value {
    let n = &snap.nodes()[sym_id as usize];
    json!({
        "id": snap.node_id_string(sym_id),
        "repo": snap.repo_name,
        "name": snap.get_str(n.name_str),
        "qualified_name": snap.get_str(n.qual_str),
        "kind": SymKind::from_u8(n.kind).as_str(),
        "file": snap.file_path(n.file_id),
        "start_line": n.start_line,
        "end_line": n.end_line,
        "signature": snap.get_str(n.sig_str),
        "exported": (n.flags & FLAG_EXPORTED) != 0,
    })
}

fn format_traversal_result(
    snap: &GraphSnapshot,
    root_id: &str,
    items: Vec<(u32, usize, EdgeKind, u32)>,
    compact: bool,
) -> Value {
    if compact {
        let lines: Vec<String> = items
            .iter()
            .map(|(sid, depth, kind, line)| {
                format!(
                    "d{} {} [{}] L{}",
                    depth,
                    snap.node_id_string(*sid),
                    kind.as_str(),
                    line
                )
            })
            .collect();
        return json!({ "root": root_id, "count": lines.len(), "lines": lines });
    }
    let nodes: Vec<Value> = items
        .into_iter()
        .map(|(sid, depth, kind, line)| {
            let mut v = format_node_brief(snap, sid);
            v["depth"] = json!(depth);
            v["edge_kind"] = json!(kind.as_str());
            v["edge_line"] = json!(line);
            v
        })
        .collect();
    json!({ "root": root_id, "count": nodes.len(), "nodes": nodes })
}

fn read_lines_from_disk(path: &Path, start: u32, end: u32, ctx: u32) -> Result<String> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("failed to read source file {}", path.display()))?;
    let lines: Vec<&str> = text.lines().collect();
    let s = start.saturating_sub(1 + ctx) as usize;
    let e = ((end + ctx) as usize).min(lines.len());
    if s >= lines.len() {
        return Ok(String::new());
    }
    Ok(lines[s..e]
        .iter()
        .enumerate()
        .map(|(i, l)| format!("{}: {l}", s + i + 1))
        .collect::<Vec<_>>()
        .join("\n"))
}

fn matches_path_prefix(path: &str, filter: Option<&str>) -> bool {
    let Some(f) = filter else {
        return true;
    };
    f.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .any(|prefix| path.starts_with(prefix))
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut it = haystack.chars();
    needle.chars().all(|c| it.any(|h| h == c))
}

fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("missing required string argument: {key}"))
}

fn arg_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn arg_usize(args: &Value, key: &str, default: usize) -> usize {
    args.get(key)
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(default)
}

fn arg_bool(args: &Value, key: &str, default: bool) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(default)
}

/// Measure current process resident set size (RSS) in bytes.
/// Uses `mach_task_basic_info` on macOS for true current RSS (not lifetime peak).
pub fn current_rss_bytes() -> u64 {
    #[cfg(target_os = "macos")]
    {
        #[repr(C)]
        struct MachTaskBasicInfo {
            virtual_size: u64,
            resident_size: u64,
            resident_size_max: u64,
            user_time: [u32; 2],
            system_time: [u32; 2],
            policy: i32,
            suspend_count: i32,
        }
        const MACH_TASK_BASIC_INFO: u32 = 20;
        const MACH_TASK_BASIC_INFO_COUNT: u32 =
            (size_of::<MachTaskBasicInfo>() / size_of::<u32>()) as u32;
        unsafe extern "C" {
            fn mach_task_self() -> u32;
            fn task_info(
                target_task: u32,
                flavor: u32,
                task_info_out: *mut MachTaskBasicInfo,
                task_info_out_cnt: *mut u32,
            ) -> i32;
        }
        // SAFETY: Standard Mach kernel API writing to a valid stack struct.
        unsafe {
            let mut info: MachTaskBasicInfo = std::mem::zeroed();
            let mut count = MACH_TASK_BASIC_INFO_COUNT;
            if task_info(
                mach_task_self(),
                MACH_TASK_BASIC_INFO,
                &mut info,
                &mut count,
            ) == 0
            {
                return info.resident_size;
            }
        }
    }
    // Fallback: getrusage peak RSS.
    // SAFETY: `getrusage` with `RUSAGE_SELF` writes to a valid stack struct.
    unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_SELF, &mut usage) == 0 {
            #[cfg(target_os = "macos")]
            {
                return usage.ru_maxrss as u64;
            }
            #[cfg(not(target_os = "macos"))]
            {
                return (usage.ru_maxrss as u64) * 1024;
            }
        }
    }
    0
}

// -----------------------------------------------------------------------------
// MCP tool definitions (all 21 gortex --tools nav tools)
// -----------------------------------------------------------------------------

pub const TOOL_CATALOG: &[(&str, &str)] = &[
    (
        "explore",
        "Explore a task or question across the code graph and return ranked symbols with source",
    ),
    (
        "smart_context",
        "Assemble focused symbol source and neighbor context for a task",
    ),
    (
        "get_symbol",
        "Inspect a symbol node by ID (signature, location, callers/callees)",
    ),
    (
        "get_symbol_source",
        "Read source lines of a symbol node from disk",
    ),
    (
        "get_callers",
        "Traverse incoming callers of a function/method up to depth",
    ),
    (
        "get_call_chain",
        "Traverse outgoing callees of a function/method up to depth",
    ),
    (
        "find_usages",
        "Find all references and call sites of a symbol",
    ),
    (
        "find_implementations",
        "Find types implementing a trait or interface",
    ),
    ("find_overrides", "Find overridden or overriding methods"),
    (
        "get_editing_context",
        "Return file symbols, external callers, and worktree diff summary",
    ),
    (
        "search_symbols",
        "Search symbols by name, kind, path, or keywords",
    ),
    (
        "search_text",
        "Full-text or regex search across active worktree blobs",
    ),
    (
        "find_files",
        "Find files by substring, glob, or fuzzy match",
    ),
    (
        "get_file_summary",
        "List symbols and signatures in a source file",
    ),
    (
        "get_repo_outline",
        "Return top-level directory and symbol counts per repository",
    ),
    (
        "get_dependencies",
        "Traverse outgoing dependencies of a symbol",
    ),
    ("get_dependents", "Traverse incoming dependents of a symbol"),
    (
        "read_file",
        "Read lines of a file from disk with optional line range and digest",
    ),
    (
        "graph_stats",
        "Return graph counts and daemon resource telemetry (RSS, disk, dedup, cache)",
    ),
    (
        "tool_profile",
        "Report enabled status and scope for navigation tools",
    ),
    (
        "tools_search",
        "Search available MCP tool schemas by keyword",
    ),
];

pub fn mcp_tools_list() -> Value {
    let tools: Vec<Value> = TOOL_CATALOG
        .iter()
        .map(|(name, desc)| {
            let (props, req) = tool_schema(name);
            json!({
                "name": name,
                "description": desc,
                "inputSchema": {
                    "type": "object",
                    "properties": props,
                    "required": req,
                }
            })
        })
        .collect();
    json!({ "tools": tools })
}

fn tool_schema(name: &str) -> (Value, Vec<&'static str>) {
    match name {
        "explore" => (
            json!({
                "task": {"type": "string"},
                "max_symbols": {"type": "number"},
                "token_budget": {"type": "number"},
                "repo": {"type": "string"},
                "path": {"type": "string"},
                "view": {"type": "object"}
            }),
            vec!["task"],
        ),
        "smart_context" => (
            json!({
                "task": {"type": "string"},
                "entry_point": {"type": "string"},
                "max_symbols": {"type": "number"},
                "token_budget": {"type": "number"},
                "repo": {"type": "string"},
                "path": {"type": "string"},
                "view": {"type": "object"}
            }),
            vec!["task"],
        ),
        "get_symbol"
        | "get_symbol_source"
        | "get_callers"
        | "get_call_chain"
        | "find_usages"
        | "find_implementations"
        | "find_overrides"
        | "get_dependencies"
        | "get_dependents" => (
            json!({
                "id": {"type": "string"},
                "depth": {"type": "number"},
                "limit": {"type": "number"},
                "detail": {"type": "string"},
                "direction": {"type": "string"},
                "context_lines": {"type": "number"},
                "exclude_tests": {"type": "boolean"},
                "compact": {"type": "boolean"},
                "group_by": {"type": "string"},
                "repo": {"type": "string"},
                "view": {"type": "object"}
            }),
            vec!["id"],
        ),
        "get_editing_context" | "get_file_summary" | "read_file" => (
            json!({
                "path": {"type": "string"},
                "offset": {"type": "number"},
                "limit": {"type": "number"},
                "max_chars": {"type": "number"},
                "compact": {"type": "boolean"},
                "physical_evidence": {"type": "boolean"},
                "repo": {"type": "string"},
                "view": {"type": "object"}
            }),
            vec!["path"],
        ),
        "search_symbols" => (
            json!({
                "query": {"type": "string"},
                "kind": {"type": "string"},
                "path": {"type": "string"},
                "repo": {"type": "string"},
                "limit": {"type": "number"},
                "compact": {"type": "boolean"},
                "view": {"type": "object"}
            }),
            vec!["query"],
        ),
        "search_text" => (
            json!({
                "query": {"type": "string"},
                "regexp": {"type": "boolean"},
                "path": {"type": "string"},
                "repo": {"type": "string"},
                "limit": {"type": "number"},
                "view": {"type": "object"}
            }),
            vec![],
        ),
        "find_files" => (
            json!({
                "query": {"type": "string"},
                "glob": {"type": "string"},
                "fuzzy": {"type": "boolean"},
                "path": {"type": "string"},
                "repo": {"type": "string"},
                "limit": {"type": "number"},
                "view": {"type": "object"}
            }),
            vec![],
        ),
        "tool_profile" => (json!({"tool": {"type": "string"}}), vec![]),
        "tools_search" => (
            json!({"query": {"type": "string"}, "max_results": {"type": "number"}}),
            vec![],
        ),
        _ => (
            json!({"repo": {"type": "string"}, "view": {"type": "object"}}),
            vec![],
        ),
    }
}
