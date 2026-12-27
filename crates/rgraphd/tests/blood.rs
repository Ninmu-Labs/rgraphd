//! Blood extraction and cross-file resolution.

use rgraphd::daemon::{build_parse_pool, snapshot_path_for};
use rgraphd::parse::extract_facts;
use rgraphd::query::QueryEngine;
use rgraphd::resolve;
use rgraphd::store::BlobStore;
use rgraphd::text::TextIndex;
use rgraphd::types::{EdgeKind, FileFacts, Lang, SymKind};
use serde_json::json;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use tempfile::TempDir;

const CART: &str = r#"namespace shop.cart

/// One line of a cart.
@derive(Copy, Eq) pub struct Line { sku: str, qty: u64 = 1 }
@derive(Show) pub enum Status { Open, Paid { at: u64 } }
type Percent = u64 where self <= 100
const LIMIT: u64 = 25

pub trait Priced { fn price(self: Self) -> u64 }
impl Priced for Line { fn price(self: Self) -> u64 { self.total() } }

service Store { fn load(id: u64) -> Line; }
layer MemStore : Store { fn load(id: u64) -> Line { Line.new(id) } }

pub fn Line.new(qty: u64) -> Line { Line { sku: "a", qty: qty } }
pub fn Line.total(l: Line) -> u64 { l.qty * 3 }
priv fn helper(n: u64) -> Option<u64> { .Some(n) }

test "totals add up" {
    let l = Line.new(2)
    assert l.total() == 6
}
"#;

const MAIN: &str = r#"namespace shop.main

pub struct Box2 { n: u64 }
pub fn Box2.total(b: Box2) -> u64 { b.n }

pub fn make_line() -> shop.cart.Line { shop.cart.Line.new(1) }

pub fn checkout(b: Box2) -> u64 needs { shop.cart.Store } fails { Oops } {
    let l = make_line()
    let n = l.total()
    n + b.total()
}
"#;

// A namespace named like a symbol, functions that exist in both files, and a shadowed variable.
const REGEX: &str = r#"namespace regex
pub fn compile(s: str) -> u64 { 1 }
pub fn split(s: str) -> u64 { 2 }
"#;

const TEXT: &str = r#"namespace shop.text
pub fn text(s: str) -> u64 { 0 }
pub fn split(s: str) -> u64 { regex.compile(s) }
pub fn both(s: str) -> u64 { regex.split(s) }
pub fn shadow(b: shop.main.Box2) -> u64 {
    let b = b.total()
    b
}
"#;

fn facts(src: &str) -> FileFacts {
    extract_facts(Lang::Blood, src.as_bytes())
}

#[test]
fn detects_blood_files() {
    assert_eq!(Lang::from_path(Path::new("a/b.blood")), Some(Lang::Blood));
    assert_eq!(Lang::from_u8(Lang::Blood as u8), Some(Lang::Blood));
    assert_eq!(Lang::Blood.as_str(), "blood");
}

#[test]
fn extracts_symbols() {
    let f = facts(CART);
    let got: Vec<_> = f
        .symbols
        .iter()
        .map(|s| (s.name.as_str(), s.parent.as_deref(), s.kind))
        .collect();
    assert_eq!(
        got,
        [
            ("shop.cart", None, SymKind::Module),
            ("Line", None, SymKind::Struct),
            ("Status", None, SymKind::Enum),
            ("Percent", None, SymKind::TypeAlias),
            ("LIMIT", None, SymKind::Const),
            ("Priced", None, SymKind::Trait),
            ("price", Some("Priced"), SymKind::Method),
            ("price", Some("Line"), SymKind::Method),
            ("Store", None, SymKind::Interface),
            ("load", Some("Store"), SymKind::Method),
            ("MemStore", None, SymKind::Class),
            ("load", Some("MemStore"), SymKind::Method),
            ("new", Some("Line"), SymKind::Method),
            ("total", Some("Line"), SymKind::Method),
            ("helper", None, SymKind::Function),
            ("totals add up", None, SymKind::Function),
        ]
    );
    let by_name = |n: &str| f.symbols.iter().find(|s| s.name == n).unwrap();
    assert_eq!(by_name("Line").doc, "/// One line of a cart.");
    assert!(by_name("Line").exported);
    assert!(!by_name("helper").exported);
    assert!(by_name("totals add up").is_test);
}

#[test]
fn extracts_implementations_but_not_inferred_variants() {
    let f = facts(CART);
    let implements: Vec<_> = f
        .refs
        .iter()
        .filter(|r| r.kind == EdgeKind::Implements)
        .map(|r| r.target_name.as_str())
        .collect();
    assert_eq!(implements, ["Copy", "Eq", "Show", "Priced", "Store"]);
    assert!(f.refs.iter().all(|r| r.target_name != "Some"));
}

#[test]
fn survives_unfinished_code() {
    let f = facts("fn good() { helper() }\nfn broken( {\n  let x =\n");
    assert!(f.symbols.iter().any(|s| s.name == "good"));
    assert!(f.refs.iter().any(|r| r.target_name == "helper"));
}

#[test]
fn signature_and_doc_skip_attributes() {
    let f = facts("/// Outer.\n@inline\n/// Inner.\npub fn number(s: str) -> u64 { 1 }\n");
    assert_eq!(f.symbols[0].signature, "pub fn number(s: str) -> u64 { 1 }");
    assert_eq!(f.symbols[0].doc, "/// Outer.\n/// Inner.");
}

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
        .args(args)
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?} failed");
}

#[test]
fn resolves_calls_across_files() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("shop");
    let data = tmp.path().join("data");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&data).unwrap();
    fs::write(repo.join("cart.blood"), CART).unwrap();
    fs::write(repo.join("main.blood"), MAIN).unwrap();
    fs::write(repo.join("regex.blood"), REGEX).unwrap();
    fs::write(repo.join("text.blood"), TEXT).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "initial"]);

    let store = Arc::new(BlobStore::open(&data).unwrap());
    let text = Arc::new(TextIndex::open(&data).unwrap());
    let pool = build_parse_pool(1).unwrap();
    let path = snapshot_path_for(&data, "shop", 1);
    let (snap, _) = resolve::index_repository("shop", &repo, &store, &path, &pool).unwrap();
    let engine = QueryEngine::new(data.clone(), store, text);
    engine.insert_snapshot(snap);

    let callers = |id: &str| {
        engine
            .call_tool("get_callers", &json!({ "id": id, "depth": 1 }))
            .unwrap()
            .to_string()
    };
    // `make_line()` returns `Line`, so `l.total()` is `Line.total`, and `b.total()` is `Box2.total`.
    let line_total = callers("cart.blood::Line::total");
    assert!(line_total.contains("main.blood::checkout"), "{line_total}");
    assert!(line_total.contains("totals add up"), "{line_total}");
    let box_total = callers("main.blood::Box2::total");
    assert!(box_total.contains("main.blood::checkout"), "{box_total}");
    assert!(!box_total.contains("totals add up"), "{box_total}");
    assert!(box_total.contains("text.blood::shadow"), "{box_total}");
    assert!(!line_total.contains("text.blood::shadow"), "{line_total}");
    assert!(callers("regex.blood::compile").contains("text.blood::split"));
    assert!(callers("regex.blood::split").contains("text.blood::both"));
    assert!(!callers("text.blood::split").contains("text.blood::both"));
}
