//! Content-addressed `tantivy` full-text index keyed by Git `BlobHash`,
//! filtered per worktree via a `RoaringBitmap` of active blobs.

use crate::types::{BlobHash, blob_u32_id, hex_encode};
use anyhow::{Context, Result};
use parking_lot::Mutex;
use regex::Regex;
use roaring::RoaringBitmap;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use tantivy::collector::TopDocs;
use tantivy::query::QueryParser;
use tantivy::schema::{FAST, Field, STORED, STRING, Schema, TEXT, Value};
use tantivy::{Index, IndexReader, IndexWriter, TantivyDocument, Term, doc};

#[derive(Debug, Clone)]
pub struct TextHit {
    pub repo: String,
    pub path: String,
    pub line: u32,
    pub text: String,
}

pub struct TextIndex {
    dir: PathBuf,
    index: Index,
    reader: IndexReader,
    writer: Mutex<IndexWriter>,
    indexed_blobs: Mutex<HashSet<BlobHash>>,
    f_blob_hex: Field,
    f_blob_u32: Field,
    f_body: Field,
}

impl TextIndex {
    pub fn open(data_dir: &Path) -> Result<Self> {
        let dir = data_dir.join("tantivy");
        fs::create_dir_all(&dir)?;

        let mut sb = Schema::builder();
        let f_blob_hex = sb.add_text_field("blob_hex", STRING | STORED);
        let f_blob_u32 = sb.add_u64_field("blob_u32", FAST | STORED);
        let f_body = sb.add_text_field("body", TEXT | STORED);
        let schema = sb.build();

        let index = match Index::open_in_dir(&dir) {
            Ok(idx) => idx,
            Err(_) => {
                let _ = fs::remove_dir_all(&dir);
                fs::create_dir_all(&dir)?;
                Index::create_in_dir(&dir, schema).with_context(|| {
                    format!("failed to create tantivy index in {}", dir.display())
                })?
            }
        };

        let writer = index.writer(32_000_000)?; // 32 MB bounded writer heap
        let reader = index.reader()?;

        // Load already-indexed blob hashes so we never re-index identical blobs.
        let mut indexed = HashSet::new();
        let searcher = reader.searcher();
        for seg in searcher.segment_readers() {
            if let Ok(store) = seg.get_store_reader(16) {
                for doc_id in 0..seg.num_docs() {
                    if seg.is_deleted(doc_id) {
                        continue;
                    }
                    if let Ok(d) = store.get::<TantivyDocument>(doc_id)
                        && let Some(hex) = d.get_first(f_blob_hex).and_then(|v| v.as_str())
                        && let Some(hash) = hex_decode_20(hex)
                    {
                        indexed.insert(hash);
                    }
                }
            }
        }

        Ok(Self {
            dir,
            index,
            reader,
            writer: Mutex::new(writer),
            indexed_blobs: Mutex::new(indexed),
            f_blob_hex,
            f_blob_u32,
            f_body,
        })
    }

    /// Check whether a blob hash is already indexed (avoids reading file bytes redundantly).
    pub fn is_indexed(&self, hash: &BlobHash) -> bool {
        self.indexed_blobs.lock().contains(hash)
    }

    /// Mark-and-sweep dead blobs from Tantivy and `indexed_blobs` when dead ratio > 30%.
    pub fn gc_blobs(&self, live: &HashSet<BlobHash>) -> Result<usize> {
        let dead: Vec<BlobHash> = {
            let known = self.indexed_blobs.lock();
            if known.is_empty() {
                return Ok(0);
            }
            let d: Vec<BlobHash> = known
                .iter()
                .filter(|h| !live.contains(*h))
                .copied()
                .collect();
            if d.len() * 100 < known.len() * 30 {
                return Ok(0);
            }
            d
        };
        if dead.is_empty() {
            return Ok(0);
        }
        let mut writer = self.writer.lock();
        for h in &dead {
            writer.delete_term(Term::from_field_text(self.f_blob_hex, &hex_encode(h)));
        }
        writer.commit()?;
        drop(writer);
        self.reader.reload()?;

        let mut known = self.indexed_blobs.lock();
        for h in &dead {
            known.remove(h);
        }
        known.shrink_to_fit();
        Ok(dead.len())
    }

    /// Add any not-yet-indexed blobs in one batched commit.
    pub fn index_blobs(&self, blobs: &[(BlobHash, Vec<u8>)]) -> Result<usize> {
        let mut known = self.indexed_blobs.lock();
        let mut to_add = Vec::new();
        for (hash, bytes) in blobs {
            if known.insert(*hash) {
                to_add.push((*hash, bytes));
            }
        }
        drop(known);

        if to_add.is_empty() {
            return Ok(0);
        }

        let mut writer = self.writer.lock();
        for (hash, bytes) in &to_add {
            if bytes.len() > 2 * 1024 * 1024 {
                continue; // skip huge generated/minified files
            }
            let body = String::from_utf8_lossy(bytes);
            let _ = writer.add_document(doc!(
                self.f_blob_hex => hex_encode(hash),
                self.f_blob_u32 => blob_u32_id(hash) as u64,
                self.f_body => body.as_ref(),
            ));
        }
        writer.commit()?;
        drop(writer);
        self.reader.reload()?;
        Ok(to_add.len())
    }

    /// Search active blobs using Tantivy candidate retrieval + exact line-level matching.
    pub fn search(
        &self,
        query: &str,
        is_regex: bool,
        active_blobs: Option<&RoaringBitmap>,
        blob_to_paths: &HashMap<BlobHash, Vec<(String, String)>>,
        limit: usize,
    ) -> Result<Vec<TextHit>> {
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let compiled_re = if is_regex {
            Some(Regex::new(query).context("invalid regex")?)
        } else {
            None
        };

        let searcher = self.reader.searcher();
        let parser = QueryParser::for_index(&self.index, vec![self.f_body]);

        // Extract alphanumeric tokens from query for Tantivy pre-filtering.
        let tokens: Vec<&str> = query
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .filter(|t| t.len() >= 2)
            .collect();

        let mut hits = Vec::new();
        if !tokens.is_empty()
            && let Ok(tq) = parser.parse_query(&tokens.join(" "))
        {
            let top = searcher.search(&tq, &TopDocs::with_limit((limit * 4).clamp(100, 2000)))?;
            for (_score, addr) in top {
                if hits.len() >= limit {
                    break;
                }
                let doc: TantivyDocument = searcher.doc(addr)?;
                let Some(blob_u32) = doc.get_first(self.f_blob_u32).and_then(|v| v.as_u64()) else {
                    continue;
                };
                if let Some(bm) = active_blobs
                    && !bm.contains(blob_u32 as u32)
                {
                    continue;
                }
                let Some(hex) = doc.get_first(self.f_blob_hex).and_then(|v| v.as_str()) else {
                    continue;
                };
                let Some(hash) = hex_decode_20(hex) else {
                    continue;
                };
                let Some(paths) = blob_to_paths.get(&hash) else {
                    continue;
                };
                let Some(body) = doc.get_first(self.f_body).and_then(|v| v.as_str()) else {
                    continue;
                };
                collect_line_matches(body, query, compiled_re.as_ref(), paths, limit, &mut hits);
            }
        }
        Ok(hits)
    }

    pub fn disk_bytes(&self) -> u64 {
        walkdir::WalkDir::new(&self.dir)
            .into_iter()
            .flatten()
            .filter_map(|e| e.metadata().ok())
            .filter(|m| m.is_file())
            .map(|m| m.len())
            .sum()
    }
}

fn collect_line_matches(
    body: &str,
    query: &str,
    re: Option<&Regex>,
    paths: &[(String, String)],
    limit: usize,
    out: &mut Vec<TextHit>,
) {
    for (idx, line) in body.lines().enumerate() {
        let matched = match re {
            Some(r) => r.is_match(line),
            None => line.contains(query),
        };
        if matched {
            let trimmed = if line.len() > 240 {
                &line[..line.floor_char_boundary(240)]
            } else {
                line
            };
            for (repo, path) in paths {
                if out.len() >= limit {
                    return;
                }
                out.push(TextHit {
                    repo: repo.clone(),
                    path: path.clone(),
                    line: idx as u32 + 1,
                    text: trimmed.to_string(),
                });
            }
        }
    }
}

fn hex_decode_20(hex: &str) -> Option<BlobHash> {
    if hex.len() != 40 {
        return None;
    }
    let bytes = hex.as_bytes();
    let mut out = [0u8; 20];
    for i in 0..20 {
        let hi = hex_nibble(bytes[i * 2])?;
        let lo = hex_nibble(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

#[inline]
fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
