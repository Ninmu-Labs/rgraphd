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
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

#[derive(Debug, Default)]
struct ScipDoc<'a> {
    relative_path: &'a str,
    occurrences: Vec<ScipOccurrence<'a>>,
    symbols: Vec<ScipSymbolInfo<'a>>,
}

#[derive(Debug, Default)]
struct ScipOccurrence<'a> {
    start_line: u32,
    end_line: u32,
    symbol: &'a str,
    is_definition: bool,
}

#[derive(Debug, Default)]
struct ScipSymbolInfo<'a> {
    symbol: &'a str,
    display_name: &'a str,
    doc: &'a str,
    implementations: Vec<&'a str>,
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
    let mut docs = Vec::new();
    visit_index(&bytes, |document| {
        docs.push(decode_document(document)?);
        Ok(())
    })?;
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
    docs: &[ScipDoc<'_>],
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
    let mut info_map: HashMap<&str, &ScipSymbolInfo<'_>> = HashMap::new();
    for doc in docs {
        for sym in &doc.symbols {
            if !sym.symbol.is_empty() {
                info_map.insert(sym.symbol, sym);
            }
        }
    }

    let mut files = Vec::with_capacity(docs.len());
    let mut nodes = Vec::new();
    let mut name_index = Vec::new();
    let mut path_index = Vec::with_capacity(docs.len());
    let mut scip_sym_to_node: HashMap<&str, u32> = HashMap::new();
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
            if scip_sym_to_node.contains_key(occ.symbol) {
                continue;
            }
            let (name, qual, kind) =
                parse_scip_symbol_descriptor(occ.symbol, info_map.get(occ.symbol).copied());
            if name.is_empty() {
                continue;
            }
            let sym_id = nodes.len() as u32;
            let doc_str = info_map.get(occ.symbol).map(|i| intern(i.doc)).unwrap_or(0);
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
            scip_sym_to_node.insert(occ.symbol, sym_id);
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
            let Some(&target_id) = scip_sym_to_node.get(occ.symbol) else {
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
            if let Some(&from_id) = scip_sym_to_node.get(sym.symbol) {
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
    info: Option<&ScipSymbolInfo<'_>>,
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
        .map(|i| i.display_name.to_owned())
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

fn visit_index<'a>(
    bytes: &'a [u8],
    mut document: impl FnMut(&'a [u8]) -> Result<()>,
) -> Result<()> {
    fields(bytes, |field, value| {
        match field {
            1 => fields(value.bytes()?, |field, value| {
                match field {
                    1 | 4 => {
                        value.varint()?;
                    }
                    2 => validate_strings(value.bytes()?, 1..=3)?,
                    3 => {
                        value.text()?;
                    }
                    _ => {}
                }
                Ok(())
            })
            .context("invalid SCIP Metadata")?,
            2 => document(value.bytes()?).context("invalid SCIP Document")?,
            3 => {
                decode_symbol_info(value.bytes()?, false)
                    .context("invalid SCIP external symbol")?;
            }
            _ => {}
        }
        Ok(())
    })
}

enum DocumentField<'a> {
    Path(&'a str),
    Occurrence(ScipOccurrence<'a>),
    Symbol(ScipSymbolInfo<'a>),
}

fn decode_document(bytes: &[u8]) -> Result<ScipDoc<'_>> {
    let mut doc = ScipDoc::default();
    visit_document(bytes, true, |item| match item {
        DocumentField::Path(path) => doc.relative_path = path,
        DocumentField::Occurrence(occurrence) => doc.occurrences.push(occurrence),
        DocumentField::Symbol(symbol) => doc.symbols.push(symbol),
    })?;
    Ok(doc)
}

fn visit_document<'a>(
    bytes: &'a [u8],
    collect_implementations: bool,
    mut visit: impl FnMut(DocumentField<'a>),
) -> Result<()> {
    fields(bytes, |field, value| {
        match field {
            1 => visit(DocumentField::Path(value.text()?)),
            2 => visit(DocumentField::Occurrence(
                decode_occurrence(value.bytes()?).context("invalid SCIP Occurrence")?,
            )),
            3 => visit(DocumentField::Symbol(
                decode_symbol_info(value.bytes()?, collect_implementations)
                    .context("invalid SCIP SymbolInformation")?,
            )),
            4 | 5 => {
                value.text()?;
            }
            6 => {
                value.varint()?;
            }
            _ => {}
        }
        Ok(())
    })
}

fn decode_occurrence(bytes: &[u8]) -> Result<ScipOccurrence<'_>> {
    let mut occ = ScipOccurrence::default();
    let mut legacy = [0; 4];
    let mut count = 0;
    let mut typed = None;
    fields(bytes, |field, value| {
        match field {
            1 => value.repeated_int(|coordinate| {
                let slot = legacy
                    .get_mut(count)
                    .context("too many SCIP range coordinates")?;
                *slot = line_number(coordinate)?;
                count += 1;
                Ok(())
            })?,
            2 => occ.symbol = value.text()?,
            3 => occ.is_definition = (value.varint()? & 1) != 0,
            4 => {
                value.text()?;
            }
            5 => {
                value.varint()?;
            }
            6 => fields(value.bytes()?, |field, value| {
                match field {
                    1 => {
                        value.varint()?;
                    }
                    2..=4 => {
                        value.text()?;
                    }
                    5 => value.repeated_int(|_| Ok(()))?,
                    _ => {}
                }
                Ok(())
            })
            .context("invalid SCIP Diagnostic")?,
            7 => value.repeated_int(|_| Ok(()))?,
            8 | 9 => typed = Some(decode_range(value.bytes()?, field == 9)?),
            10 | 11 => {
                decode_range(value.bytes()?, field == 11)?;
            }
            _ => {}
        }
        Ok(())
    })?;
    let end = if count == 4 { legacy[2] } else { legacy[0] };
    (occ.start_line, occ.end_line) = typed.unwrap_or((legacy[0], end));
    Ok(occ)
}

fn line_number(value: u64) -> Result<u32> {
    Ok(i32::try_from(value).context("invalid SCIP range coordinate")? as u32)
}

fn decode_range(bytes: &[u8], multiline: bool) -> Result<(u32, u32)> {
    let mut start = 0;
    let mut end = 0;
    let last = if multiline { 4 } else { 3 };
    fields(bytes, |field, value| {
        if field <= last {
            let coordinate = line_number(value.varint()?)?;
            match field {
                1 => start = coordinate,
                3 if multiline => end = coordinate,
                _ => {}
            }
        }
        Ok(())
    })?;
    Ok((start, if multiline { end } else { start }))
}

fn decode_symbol_info(bytes: &[u8], collect_implementations: bool) -> Result<ScipSymbolInfo<'_>> {
    let mut info = ScipSymbolInfo::default();
    fields(bytes, |field, value| {
        match field {
            1 => info.symbol = value.text()?,
            3 => {
                let text = value.text()?;
                if info.doc.is_empty() {
                    info.doc = text;
                }
            }
            4 => {
                let mut target = "";
                let mut implementation = false;
                fields(value.bytes()?, |field, value| {
                    match field {
                        1 => target = value.text()?,
                        3 => implementation = value.varint()? != 0,
                        2 | 4 | 5 => {
                            value.varint()?;
                        }
                        _ => {}
                    }
                    Ok(())
                })
                .context("invalid SCIP Relationship")?;
                if collect_implementations && implementation && !target.is_empty() {
                    info.implementations.push(target);
                }
            }
            5 => {
                value.varint()?;
            }
            6 => info.display_name = value.text()?,
            7 => fields(value.bytes()?, |field, value| {
                match field {
                    2 => {
                        decode_occurrence(value.bytes()?)?;
                    }
                    4 | 5 => {
                        value.text()?;
                    }
                    _ => {}
                }
                Ok(())
            })
            .context("invalid SCIP Signature")?,
            8 => {
                value.text()?;
            }
            _ => {}
        }
        Ok(())
    })?;
    Ok(info)
}

fn validate_strings(bytes: &[u8], known: std::ops::RangeInclusive<u32>) -> Result<()> {
    fields(bytes, |field, value| {
        if known.contains(&field) {
            value.text()?;
        }
        Ok(())
    })
}

enum Field<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Fixed,
}

impl<'a> Field<'a> {
    fn varint(self) -> Result<u64> {
        match self {
            Self::Varint(value) => Ok(value),
            _ => anyhow::bail!("expected SCIP varint"),
        }
    }

    fn bytes(self) -> Result<&'a [u8]> {
        match self {
            Self::Bytes(bytes) => Ok(bytes),
            _ => anyhow::bail!("expected length-delimited SCIP field"),
        }
    }

    fn text(self) -> Result<&'a str> {
        std::str::from_utf8(self.bytes()?).context("invalid UTF-8 in SCIP field")
    }

    fn repeated_int(self, mut item: impl FnMut(u64) -> Result<()>) -> Result<()> {
        match self {
            Self::Bytes(mut packed) => {
                while !packed.is_empty() {
                    item(read_varint(&mut packed)?)?;
                }
                Ok(())
            }
            field => item(field.varint()?),
        }
    }
}

fn read_varint(bytes: &mut &[u8]) -> Result<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = bytes.split_first().context("truncated SCIP varint")?;
        *bytes = rest;
        anyhow::ensure!(shift != 63 || byte <= 1, "overflowing SCIP varint");
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Ok(value);
        }
    }
    anyhow::bail!("overflowing SCIP varint")
}

fn take<'a>(bytes: &mut &'a [u8], len: usize) -> Result<&'a [u8]> {
    let (field, remaining) = bytes
        .split_at_checked(len)
        .context("truncated SCIP field")?;
    *bytes = remaining;
    Ok(field)
}

fn fields<'a>(
    mut bytes: &'a [u8],
    mut visit: impl FnMut(u32, Field<'a>) -> Result<()>,
) -> Result<()> {
    while !bytes.is_empty() {
        let tag = read_varint(&mut bytes)?;
        let number = tag >> 3;
        anyhow::ensure!((1..1 << 29).contains(&number), "invalid SCIP field number");
        let value = match tag & 7 {
            0 => Field::Varint(read_varint(&mut bytes)?),
            1 => {
                take(&mut bytes, 8)?;
                Field::Fixed
            }
            2 => {
                let len = usize::try_from(read_varint(&mut bytes)?)?;
                Field::Bytes(take(&mut bytes, len)?)
            }
            5 => {
                take(&mut bytes, 4)?;
                Field::Fixed
            }
            _ => anyhow::bail!("invalid SCIP wire type"),
        };
        visit(number as u32, value)?;
    }
    Ok(())
}

pub(crate) fn bare_counts(bytes: &[u8]) -> Result<(usize, usize)> {
    let mut documents = 0;
    let mut symbols = HashSet::new();
    visit_index(bytes, |document| {
        documents += 1;
        visit_document(document, false, |item| match item {
            DocumentField::Path(_) => {}
            DocumentField::Occurrence(occurrence) => {
                symbols.insert(occurrence.symbol);
            }
            DocumentField::Symbol(symbol) => {
                symbols.insert(symbol.symbol);
            }
        })
    })?;
    symbols.remove("");
    Ok((documents, symbols.len()))
}
