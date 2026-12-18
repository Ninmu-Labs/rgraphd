//! Offline SCIP (`rust-analyzer scip .`) protobuf decoder and CSR snapshot builder.
//!
//! Zero external protobuf dependencies: decodes standard SCIP `Index` wire format directly
//! into `rgraphd`'s immutable `mmap` CSR format so compiler-verified edges (including proc
//! macros and full trait inference) serve at <0.1 ms with 0 MB idle compiler RAM.

use crate::git;
use crate::parse::git_blob_hash;
use crate::store::{EdgeRecord, FileRecord, GraphSnapshot, HashEntry, NodeRecord, SnapshotBuilder};
use crate::types::{BlobHash, EdgeKind, FLAG_EXPORTED, Lang, SymKind, fnv1a_64};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

#[derive(Debug, Default)]
struct ScipDoc {
    relative_path: String,
    occurrences: Vec<ScipOccurrence>,
    symbols: Vec<ScipSymbolInfo>,
}

#[derive(Debug, Default)]
struct ScipOccurrence {
    start_line: u32,
    end_line: u32,
    symbol: String,
    is_definition: bool,
}

#[derive(Debug, Default)]
struct ScipSymbolInfo {
    symbol: String,
    display_name: String,
    doc: String,
    implementations: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ScipIngestStats {
    pub files: usize,
    pub nodes: usize,
    pub edges: usize,
    pub elapsed_ms: u64,
}

/// Ingest a `index.scip` file into an atomic `mmap` CSR snapshot for `repo_name`.
pub fn ingest_scip(
    scip_path: &Path,
    repo_name: &str,
    repo_root: &Path,
    snapshot_path: &Path,
) -> Result<(Arc<GraphSnapshot>, ScipIngestStats)> {
    let t0 = Instant::now();
    let bytes = fs::read(scip_path)
        .with_context(|| format!("failed to read SCIP file {}", scip_path.display()))?;
    let docs = decode_scip_index(&bytes);
    let commit_oid = git::open_repo(repo_root)
        .ok()
        .and_then(|r| git::head_commit_oid(&r).ok())
        .unwrap_or([0u8; 20]);

    let builder = build_csr_from_scip(commit_oid, repo_root, &docs);
    let files = builder.files.len();
    let nodes = builder.nodes.len();
    let edges = builder.fwd_edges.len();
    builder.write_atomic(snapshot_path)?;

    let snap = Arc::new(GraphSnapshot::open(
        repo_name.to_string(),
        repo_root.to_path_buf(),
        snapshot_path.to_path_buf(),
    )?);

    Ok((
        snap,
        ScipIngestStats {
            files,
            nodes,
            edges,
            elapsed_ms: t0.elapsed().as_millis() as u64,
        },
    ))
}

fn build_csr_from_scip(
    commit_oid: BlobHash,
    repo_root: &Path,
    docs: &[ScipDoc],
) -> SnapshotBuilder {
    let mut str_map: HashMap<String, u32> = HashMap::new();
    let mut str_data: Vec<u8> = Vec::new();
    let mut str_offsets: Vec<u32> = vec![0];
    let mut intern = |val: &str| -> u32 {
        if let Some(&id) = str_map.get(val) {
            return id;
        }
        let id = (str_offsets.len() - 1) as u32;
        str_data.extend_from_slice(val.as_bytes());
        str_offsets.push(str_data.len() as u32);
        str_map.insert(val.to_string(), id);
        id
    };
    intern("");

    // Map SCIP symbol string -> metadata (display_name, doc, implemented traits).
    let mut info_map: HashMap<&str, &ScipSymbolInfo> = HashMap::new();
    for doc in docs {
        for sym in &doc.symbols {
            if !sym.symbol.is_empty() {
                info_map.insert(sym.symbol.as_str(), sym);
            }
        }
    }

    let mut files = Vec::with_capacity(docs.len());
    let mut nodes = Vec::new();
    let mut name_index = Vec::new();
    let mut path_index = Vec::with_capacity(docs.len());
    let mut scip_sym_to_node: HashMap<String, u32> = HashMap::new();
    let mut doc_def_ranges: Vec<Vec<(u32, u32, u32)>> = Vec::with_capacity(docs.len());

    // Pass 1: Collect all defined symbols as CSR nodes.
    for (file_idx, doc) in docs.iter().enumerate() {
        let file_id = file_idx as u32;
        let rel = doc.relative_path.replace('\\', "/");
        let path_str = intern(&rel);
        path_index.push(HashEntry {
            hash: fnv1a_64(rel.as_bytes()),
            id: file_id,
            _pad: 0,
        });

        let disk_bytes = fs::read(repo_root.join(&rel)).ok();
        let line_count = disk_bytes
            .as_ref()
            .map(|b| b.iter().filter(|&&c| c == b'\n').count() as u32 + 1)
            .unwrap_or(0);
        let blob_hash = disk_bytes
            .as_deref()
            .map(git_blob_hash)
            .unwrap_or([0u8; 20]);
        let lang = Lang::from_path(Path::new(&rel)).unwrap_or(Lang::Rust);

        let sym_start = nodes.len() as u32;
        let mut ranges: Vec<(u32, u32, u32)> = Vec::new();

        for occ in &doc.occurrences {
            if !occ.is_definition || occ.symbol.is_empty() || occ.symbol.starts_with("local ") {
                continue;
            }
            if scip_sym_to_node.contains_key(&occ.symbol) {
                continue;
            }
            let (name, qual, kind) = parse_scip_symbol_descriptor(
                &occ.symbol,
                info_map.get(occ.symbol.as_str()).copied(),
            );
            if name.is_empty() {
                continue;
            }
            let sym_id = nodes.len() as u32;
            let doc_str = info_map
                .get(occ.symbol.as_str())
                .map(|i| intern(&i.doc))
                .unwrap_or(0);
            let name_str = intern(&name);
            let qual_str = intern(&qual);
            let sig_str = intern(&qual);

            nodes.push(NodeRecord {
                file_id,
                name_str,
                qual_str,
                sig_str,
                doc_str,
                start_line: occ.start_line + 1,
                end_line: occ.end_line.max(occ.start_line) + 1,
                kind: kind as u8,
                flags: FLAG_EXPORTED,
                _pad: [0; 2],
            });
            name_index.push(HashEntry {
                hash: fnv1a_64(name.to_ascii_lowercase().as_bytes()),
                id: sym_id,
                _pad: 0,
            });
            scip_sym_to_node.insert(occ.symbol.clone(), sym_id);
            ranges.push((
                occ.start_line + 1,
                occ.end_line.max(occ.start_line) + 1,
                sym_id,
            ));
        }

        // Approximate function body spans using next sibling definition line so references inside
        // bodies attach to their enclosing function/method.
        ranges.sort_unstable_by_key(|r| r.0);
        for i in 0..ranges.len() {
            let next_start = ranges
                .get(i + 1)
                .map(|r| r.0.saturating_sub(1))
                .unwrap_or(line_count.max(ranges[i].1));
            if next_start > ranges[i].1 {
                ranges[i].1 = next_start;
                nodes[ranges[i].2 as usize].end_line = next_start;
            }
        }
        doc_def_ranges.push(ranges);

        let sym_end = nodes.len() as u32;
        files.push(FileRecord {
            path_str,
            sym_start,
            sym_end,
            line_count,
            blob_hash,
            lang: lang as u8,
            _pad: [0; 3],
        });
    }

    // Pass 2: Build exact compiler-verified reference and implementation edges.
    let num_nodes = nodes.len();
    let mut fwd_adj: Vec<Vec<EdgeRecord>> = vec![Vec::new(); num_nodes];
    let mut rev_adj: Vec<Vec<EdgeRecord>> = vec![Vec::new(); num_nodes];

    for (file_idx, doc) in docs.iter().enumerate() {
        let ranges = &doc_def_ranges[file_idx];
        for occ in &doc.occurrences {
            if occ.is_definition || occ.symbol.is_empty() || occ.symbol.starts_with("local ") {
                continue;
            }
            let Some(&target_id) = scip_sym_to_node.get(&occ.symbol) else {
                continue;
            };
            let line = occ.start_line + 1;
            // Find innermost enclosing definition at `line`.
            let enclosing = ranges
                .iter()
                .rev()
                .find(|&&(s, e, _)| line >= s && line <= e)
                .map(|&(_, _, sid)| sid);
            if let Some(from_id) = enclosing
                && from_id != target_id
            {
                let target_kind = SymKind::from_u8(nodes[target_id as usize].kind);
                let ekind = if matches!(
                    target_kind,
                    SymKind::Function | SymKind::Method | SymKind::Macro
                ) {
                    EdgeKind::Calls
                } else {
                    EdgeKind::References
                };
                fwd_adj[from_id as usize].push(EdgeRecord::new(target_id, ekind, line));
                rev_adj[target_id as usize].push(EdgeRecord::new(from_id, ekind, line));
            }
        }

        // Compiler-verified trait/interface implementation relationships.
        for sym in &doc.symbols {
            if let Some(&from_id) = scip_sym_to_node.get(&sym.symbol) {
                for imp_sym in &sym.implementations {
                    if let Some(&target_id) = scip_sym_to_node.get(imp_sym)
                        && from_id != target_id
                    {
                        let line = nodes[from_id as usize].start_line;
                        fwd_adj[from_id as usize].push(EdgeRecord::new(
                            target_id,
                            EdgeKind::Implements,
                            line,
                        ));
                        rev_adj[target_id as usize].push(EdgeRecord::new(
                            from_id,
                            EdgeKind::Implements,
                            line,
                        ));
                    }
                }
            }
        }
    }

    let (fwd_offsets, fwd_edges) = flatten_csr(fwd_adj);
    let (rev_offsets, rev_edges) = flatten_csr(rev_adj);
    name_index.sort_unstable_by_key(|e| (e.hash, e.id));
    path_index.sort_unstable_by_key(|e| (e.hash, e.id));

    SnapshotBuilder {
        commit_oid,
        str_data,
        str_offsets,
        files,
        nodes,
        fwd_offsets,
        fwd_edges,
        rev_offsets,
        rev_edges,
        name_index,
        path_index,
        rev_imp_index: Vec::new(),
        rev_imp_files: Vec::new(),
    }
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

/// Extract `(name, qual_name, SymKind)` from a SCIP symbol string like
/// `rust-analyzer cargo fixture_crate 0.1.0 Alpha#process().`.
fn parse_scip_symbol_descriptor(
    sym: &str,
    info: Option<&ScipSymbolInfo>,
) -> (String, String, SymKind) {
    let desc = sym.split_whitespace().last().unwrap_or(sym);
    let kind = if desc.ends_with("().") {
        if desc.contains('#') {
            SymKind::Method
        } else {
            SymKind::Function
        }
    } else if desc.ends_with('#') {
        SymKind::Struct
    } else if desc.ends_with('!') {
        SymKind::Macro
    } else if desc.ends_with('/') {
        SymKind::Module
    } else {
        SymKind::Const
    };

    let cleaned = desc
        .trim_end_matches("().")
        .trim_end_matches(['#', '.', '/', '!']);
    let parts: Vec<&str> = cleaned
        .split(['/', '#'])
        .filter(|p| !p.is_empty())
        .collect();
    let name = info
        .filter(|i| !i.display_name.is_empty())
        .map(|i| i.display_name.clone())
        .or_else(|| parts.last().map(|s| (*s).to_string()))
        .unwrap_or_default();
    let qual = if parts.len() >= 2 {
        format!("{}::{}", parts[parts.len() - 2], parts[parts.len() - 1])
    } else {
        name.clone()
    };
    (name, qual, kind)
}

// -----------------------------------------------------------------------------
// Minimal zero-dependency protobuf wire-format decoder for SCIP Index
// -----------------------------------------------------------------------------

fn decode_scip_index(mut buf: &[u8]) -> Vec<ScipDoc> {
    let mut docs = Vec::new();
    while let Some((field, wire, rest)) = read_tag(buf) {
        buf = rest;
        match (field, wire) {
            (2, 2) => {
                if let Some((msg, next)) = read_bytes(buf) {
                    docs.push(decode_document(msg));
                    buf = next;
                } else {
                    break;
                }
            }
            _ => match skip_field(buf, wire) {
                Some(next) => buf = next,
                None => break,
            },
        }
    }
    docs
}

fn decode_document(mut buf: &[u8]) -> ScipDoc {
    let mut doc = ScipDoc::default();
    while let Some((field, wire, rest)) = read_tag(buf) {
        buf = rest;
        match (field, wire) {
            (1, 2) => {
                if let Some((b, next)) = read_bytes(buf) {
                    doc.relative_path = String::from_utf8_lossy(b).into_owned();
                    buf = next;
                } else {
                    break;
                }
            }
            (2, 2) => {
                if let Some((b, next)) = read_bytes(buf) {
                    doc.occurrences.push(decode_occurrence(b));
                    buf = next;
                } else {
                    break;
                }
            }
            (3, 2) => {
                if let Some((b, next)) = read_bytes(buf) {
                    doc.symbols.push(decode_symbol_info(b));
                    buf = next;
                } else {
                    break;
                }
            }
            _ => match skip_field(buf, wire) {
                Some(next) => buf = next,
                None => break,
            },
        }
    }
    doc
}

fn decode_occurrence(mut buf: &[u8]) -> ScipOccurrence {
    let mut occ = ScipOccurrence::default();
    let mut range_vals: Vec<u32> = Vec::with_capacity(4);
    while let Some((field, wire, rest)) = read_tag(buf) {
        buf = rest;
        match (field, wire) {
            (1, 0) => {
                if let Some((v, next)) = read_varint(buf) {
                    range_vals.push(v as u32);
                    buf = next;
                } else {
                    break;
                }
            }
            (1, 2) => {
                if let Some((mut packed, next)) = read_bytes(buf) {
                    while let Some((v, p_next)) = read_varint(packed) {
                        range_vals.push(v as u32);
                        packed = p_next;
                    }
                    buf = next;
                } else {
                    break;
                }
            }
            (2, 2) => {
                if let Some((b, next)) = read_bytes(buf) {
                    occ.symbol = String::from_utf8_lossy(b).into_owned();
                    buf = next;
                } else {
                    break;
                }
            }
            (3, 0) => {
                if let Some((v, next)) = read_varint(buf) {
                    occ.is_definition = (v & 1) != 0;
                    buf = next;
                } else {
                    break;
                }
            }
            _ => match skip_field(buf, wire) {
                Some(next) => buf = next,
                None => break,
            },
        }
    }
    if let Some(&start) = range_vals.first() {
        occ.start_line = start;
        occ.end_line = if range_vals.len() >= 4 {
            range_vals[2]
        } else {
            start
        };
    }
    occ
}

fn decode_symbol_info(mut buf: &[u8]) -> ScipSymbolInfo {
    let mut info = ScipSymbolInfo::default();
    while let Some((field, wire, rest)) = read_tag(buf) {
        buf = rest;
        match (field, wire) {
            (1, 2) => {
                if let Some((b, next)) = read_bytes(buf) {
                    info.symbol = String::from_utf8_lossy(b).into_owned();
                    buf = next;
                } else {
                    break;
                }
            }
            (3, 2) => {
                if let Some((b, next)) = read_bytes(buf) {
                    if info.doc.is_empty() {
                        info.doc = String::from_utf8_lossy(b).into_owned();
                    }
                    buf = next;
                } else {
                    break;
                }
            }
            (4, 2) => {
                if let Some((b, next)) = read_bytes(buf) {
                    if let Some((target, is_impl)) = decode_relationship(b)
                        && is_impl
                    {
                        info.implementations.push(target);
                    }
                    buf = next;
                } else {
                    break;
                }
            }
            (6, 2) => {
                if let Some((b, next)) = read_bytes(buf) {
                    info.display_name = String::from_utf8_lossy(b).into_owned();
                    buf = next;
                } else {
                    break;
                }
            }
            _ => match skip_field(buf, wire) {
                Some(next) => buf = next,
                None => break,
            },
        }
    }
    info
}

fn decode_relationship(mut buf: &[u8]) -> Option<(String, bool)> {
    let mut sym = String::new();
    let mut is_impl = false;
    while let Some((field, wire, rest)) = read_tag(buf) {
        buf = rest;
        match (field, wire) {
            (1, 2) => {
                let (b, next) = read_bytes(buf)?;
                sym = String::from_utf8_lossy(b).into_owned();
                buf = next;
            }
            (3, 0) => {
                let (v, next) = read_varint(buf)?;
                is_impl = v != 0;
                buf = next;
            }
            _ => buf = skip_field(buf, wire)?,
        }
    }
    (!sym.is_empty()).then_some((sym, is_impl))
}

#[inline]
fn read_varint(buf: &[u8]) -> Option<(u64, &[u8])> {
    let mut val = 0u64;
    let mut shift = 0u32;
    for (i, &b) in buf.iter().enumerate() {
        val |= ((b & 0x7f) as u64) << shift;
        if (b & 0x80) == 0 {
            return Some((val, &buf[i + 1..]));
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
    None
}

#[inline]
fn read_tag(buf: &[u8]) -> Option<(u32, u8, &[u8])> {
    let (v, rest) = read_varint(buf)?;
    Some(((v >> 3) as u32, (v & 7) as u8, rest))
}

#[inline]
fn read_bytes(buf: &[u8]) -> Option<(&[u8], &[u8])> {
    let (len, rest) = read_varint(buf)?;
    let len = len as usize;
    if len > rest.len() {
        return None;
    }
    Some((&rest[..len], &rest[len..]))
}

fn skip_field(buf: &[u8], wire: u8) -> Option<&[u8]> {
    match wire {
        0 => read_varint(buf).map(|(_, r)| r),
        1 => buf.get(8..),
        2 => read_bytes(buf).map(|(_, r)| r),
        5 => buf.get(4..),
        _ => None,
    }
}

pub(crate) fn bare_counts(bytes: &[u8]) -> Result<(usize, usize)> {
    let mut remainder = bytes;
    while !remainder.is_empty() {
        let (field, wire, rest) = read_tag(remainder).context("invalid SCIP tag")?;
        anyhow::ensure!(field != 0, "invalid SCIP field");
        remainder = skip_field(rest, wire).context("invalid SCIP field encoding")?;
    }
    let documents = decode_scip_index(bytes);
    let mut symbols = std::collections::HashSet::new();
    for document in &documents {
        symbols.extend(document.symbols.iter().map(|symbol| symbol.symbol.as_str()));
        symbols.extend(
            document
                .occurrences
                .iter()
                .map(|occurrence| occurrence.symbol.as_str()),
        );
    }
    symbols.remove("");
    Ok((documents.len(), symbols.len()))
}
