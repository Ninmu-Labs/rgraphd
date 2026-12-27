//! Core data types, dense integer IDs, and serializable file facts.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Bump when extractor output format changes; forces clean rebuild of cached facts.
pub const EXTRACTOR_VERSION: u16 = 3;
/// Bump when on-disk schema or CSR layout changes; daemon wipes and rebuilds cleanly.
pub const SCHEMA_VERSION: u32 = 1;

/// 20-byte Git blob SHA-1 hash.
pub type BlobHash = [u8; 20];

/// Dense string intern ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct StrId(pub u32);

/// Dense file ID within a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FileId(pub u32);

/// Dense symbol ID within a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SymId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum Lang {
    Rust = 1,
    Go = 2,
    TypeScript = 3,
    Tsx = 4,
    JavaScript = 5,
    Python = 6,
    Elixir = 7,
    Blood = 8,
}

impl Lang {
    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?;
        match ext {
            "rs" => Some(Self::Rust),
            "go" => Some(Self::Go),
            "ts" | "mts" | "cts" => Some(Self::TypeScript),
            "tsx" => Some(Self::Tsx),
            "js" | "mjs" | "cjs" | "jsx" => Some(Self::JavaScript),
            "py" => Some(Self::Python),
            "ex" | "exs" => Some(Self::Elixir),
            "blood" => Some(Self::Blood),
            _ => None,
        }
    }

    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Rust),
            2 => Some(Self::Go),
            3 => Some(Self::TypeScript),
            4 => Some(Self::Tsx),
            5 => Some(Self::JavaScript),
            6 => Some(Self::Python),
            7 => Some(Self::Elixir),
            8 => Some(Self::Blood),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Go => "go",
            Self::TypeScript => "typescript",
            Self::Tsx => "tsx",
            Self::JavaScript => "javascript",
            Self::Python => "python",
            Self::Elixir => "elixir",
            Self::Blood => "blood",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum SymKind {
    Function = 1,
    Method = 2,
    Struct = 3,
    Enum = 4,
    Trait = 5,
    Interface = 6,
    Class = 7,
    Module = 8,
    Const = 9,
    TypeAlias = 10,
    Field = 11,
    Macro = 12,
}

impl SymKind {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Function,
            2 => Self::Method,
            3 => Self::Struct,
            4 => Self::Enum,
            5 => Self::Trait,
            6 => Self::Interface,
            7 => Self::Class,
            8 => Self::Module,
            9 => Self::Const,
            10 => Self::TypeAlias,
            11 => Self::Field,
            12 => Self::Macro,
            _ => Self::Function,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Function => "function",
            Self::Method => "method",
            Self::Struct => "struct",
            Self::Enum => "enum",
            Self::Trait => "trait",
            Self::Interface => "interface",
            Self::Class => "class",
            Self::Module => "module",
            Self::Const => "const",
            Self::TypeAlias => "type",
            Self::Field => "field",
            Self::Macro => "macro",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum EdgeKind {
    Calls = 1,
    References = 2,
    Implements = 3,
    Overrides = 4,
    Imports = 5,
    Contains = 6,
}

impl EdgeKind {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Calls,
            2 => Self::References,
            3 => Self::Implements,
            4 => Self::Overrides,
            5 => Self::Imports,
            6 => Self::Contains,
            _ => Self::References,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Calls => "calls",
            Self::References => "references",
            Self::Implements => "implements",
            Self::Overrides => "overrides",
            Self::Imports => "imports",
            Self::Contains => "contains",
        }
    }
}

/// Bitflags for `NodeRecord::flags`.
pub const FLAG_EXPORTED: u8 = 1 << 0;
pub const FLAG_IS_TEST: u8 = 1 << 1;

/// Content-addressed extracted facts for a single source blob (path-independent).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FileFacts {
    pub symbols: Vec<RawSymbol>,
    pub imports: Vec<RawImport>,
    pub refs: Vec<RawRef>,
    /// Type aliases and `use ... as Alias` renames: `(alias_name, target_type)`.
    pub type_aliases: Vec<(String, String)>,
    /// Function/method return types for local `let x = foo()` inference: `(fn_name, return_type)`.
    pub fn_return_types: Vec<(String, String)>,
    pub line_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawSymbol {
    pub name: String,
    pub parent: Option<String>,
    pub kind: SymKind,
    pub signature: String,
    pub doc: String,
    pub start_line: u32,
    pub end_line: u32,
    pub exported: bool,
    pub is_test: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawImport {
    pub path: String,
    pub names: Vec<String>,
    pub is_reexport: bool,
    pub line: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawRef {
    /// Index into `FileFacts::symbols` for the enclosing symbol, if any.
    pub from_sym: Option<u32>,
    pub target_name: String,
    pub qualifier: Option<String>,
    pub kind: EdgeKind,
    pub line: u32,
}

/// Persisted config for a tracked repository.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackedRepo {
    pub name: String,
    pub root: PathBuf,
}

/// Tiny per-worktree overlay manifest (typically <4 KB).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeManifest {
    pub repo_name: String,
    pub worktree_root: PathBuf,
    pub base_commit: BlobHash,
    pub changed_files: HashMap<String, BlobHash>,
    pub deleted_files: Vec<String>,
}

/// Default directory names excluded before `stat`.
pub const IGNORED_DIRS: &[&str] = &[
    ".git",
    "target",
    "_build",
    "deps",
    "node_modules",
    ".next",
    ".nuxt",
    ".astro",
    "dist",
    "build",
    "vendor",
    ".codex-notes",
    ".elixir_ls",
    ".venv",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
];

pub fn is_ignored_path(rel_path: &str) -> bool {
    rel_path.split('/').any(|seg| IGNORED_DIRS.contains(&seg))
}

/// Default data directory: `~/.cache/rgraphd` (overridable via `RGRAPHD_DIR`).
pub fn default_data_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("RGRAPHD_DIR") {
        return PathBuf::from(dir);
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(home).join(".cache").join("rgraphd")
}

/// Default Unix socket path: `<data_dir>/rgraphd.sock`.
pub fn default_socket_path(data_dir: &Path) -> PathBuf {
    data_dir.join("rgraphd.sock")
}

/// Hex-encode a 20-byte hash without extra crate dependency.
pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Compute a 64-bit FNV-1a hash for fast name indexing and blob IDs.
#[inline]
pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Fold a 20-byte blob hash into a `u32` for RoaringBitmap membership tests.
#[inline]
pub fn blob_u32_id(hash: &BlobHash) -> u32 {
    u32::from_le_bytes([hash[0], hash[1], hash[2], hash[3]])
}
