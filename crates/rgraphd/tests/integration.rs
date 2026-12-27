//! End-to-end integration tests for parsing, CSR resolution, worktree overlays, and MCP daemon.

use rgraphd::daemon::{self, build_parse_pool, index_repo_text, rpc_call, snapshot_path_for};
use rgraphd::query::QueryEngine;
use rgraphd::resolve;
use rgraphd::store::BlobStore;
use rgraphd::text::TextIndex;
use serde_json::json;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .status()
        .expect("git command failed");
    assert!(status.success(), "git {:?} failed", args);
}

fn create_sample_repo(dir: &Path) {
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("src/traits.rs"),
        r#"
/// Core runner trait.
pub trait Runner {
    fn execute(&self);
}

pub fn helper_util() -> i32 {
    42
}
"#,
    )
    .unwrap();
    fs::write(
        dir.join("src/worker.rs"),
        r#"
use crate::traits::{Runner, helper_util};

pub struct Worker;

impl Runner for Worker {
    fn execute(&self) {
        let _ = helper_util();
    }
}

pub fn run_all(w: &Worker) {
    w.execute();
    let _ = helper_util();
}
"#,
    )
    .unwrap();
    fs::write(
        dir.join("src/app.ts"),
        r#"
export function greetUser(name: string): string {
    return formatGreeting(name);
}

function formatGreeting(name: string): string {
    return `Hello, ${name}`;
}
"#,
    )
    .unwrap();

    git(dir, &["init", "-b", "main"]);
    git(dir, &["add", "."]);
    git(dir, &["commit", "-m", "initial"]);
}

#[test]
fn index_query_and_worktree_overlay() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("sample-repo");
    let data_dir = tmp.path().join("data");
    let wt_dir = tmp.path().join("sample-wt");
    fs::create_dir_all(&repo_dir).unwrap();
    create_sample_repo(&repo_dir);

    let store = Arc::new(BlobStore::open(&data_dir).unwrap());
    let text = Arc::new(TextIndex::open(&data_dir).unwrap());
    let pool = build_parse_pool(2).unwrap();
    let snap_path = snapshot_path_for(&data_dir, "sample-repo", 1);

    let (snap, stats) =
        resolve::index_repository("sample-repo", &repo_dir, &store, &snap_path, &pool).unwrap();
    assert_eq!(stats.files, 3);
    assert!(stats.nodes >= 6);
    assert!(stats.edges >= 2);
    index_repo_text(&snap, &text).unwrap();

    let engine = QueryEngine::new(data_dir.clone(), Arc::clone(&store), Arc::clone(&text));
    engine.insert_snapshot(Arc::clone(&snap));

    // Verify core navigation, search, and meta tools.
    let sym = engine
        .call_tool(
            "get_symbol",
            &json!({"id": "src/traits.rs::helper_util", "detail": "full"}),
        )
        .unwrap();
    assert_eq!(sym["name"], "helper_util");
    assert!(sym["caller_count"].as_u64().unwrap() >= 1);

    let callers = engine
        .call_tool(
            "get_callers",
            &json!({"id": "src/traits.rs::helper_util", "depth": 2}),
        )
        .unwrap();
    assert!(callers["count"].as_u64().unwrap() >= 1);

    let impls = engine
        .call_tool(
            "find_implementations",
            &json!({"id": "src/traits.rs::Runner"}),
        )
        .unwrap();
    assert_eq!(impls["implementations"].as_array().unwrap().len(), 1);

    let search = engine
        .call_tool("search_symbols", &json!({"query": "greetUser"}))
        .unwrap();
    assert_eq!(search["count"], 1);

    let txt = engine
        .call_tool("search_text", &json!({"query": "formatGreeting"}))
        .unwrap();
    assert!(txt["count"].as_u64().unwrap() >= 2);

    let files = engine
        .call_tool("find_files", &json!({"glob": "**/*.ts"}))
        .unwrap();
    assert_eq!(files["count"], 1);

    let stats_json = engine.call_tool("graph_stats", &json!({})).unwrap();
    assert_eq!(stats_json["totals"]["files"], 3);

    // Linked git worktree: modify 1 file, verify overlay sees only that delta.
    git(
        &repo_dir,
        &["worktree", "add", "-b", "feat-wt", wt_dir.to_str().unwrap()],
    );
    fs::write(
        wt_dir.join("src/worker.rs"),
        r#"
use crate::traits::{Runner, helper_util};

pub struct Worker;

impl Runner for Worker {
    fn execute(&self) {
        let _ = helper_util();
    }
}

pub fn brand_new_wt_caller() {
    let _ = helper_util();
}
"#,
    )
    .unwrap();

    let usages = engine
        .call_tool(
            "find_usages",
            &json!({
                "id": "src/traits.rs::helper_util",
                "view": { "worktree": wt_dir.to_str().unwrap() }
            }),
        )
        .unwrap();
    let usage_str = usages.to_string();
    assert!(
        usage_str.contains("brand_new_wt_caller"),
        "expected worktree overlay caller in usages: {usage_str}"
    );

    let explore = engine
        .call_tool(
            "explore",
            &json!({
                "task": "helper_util",
                "view": { "worktree": wt_dir.to_str().unwrap() }
            }),
        )
        .unwrap();
    assert!(
        explore["worktree_changed_symbols"]
            .as_array()
            .is_some_and(|a| !a.is_empty()),
        "expected worktree_changed_symbols in explore response"
    );
}

#[test]
fn worktree_overlay_follows_later_edits() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    let data_dir = tmp.path().join("data");
    let wt_dir = tmp.path().join("wt");
    fs::create_dir_all(&repo_dir).unwrap();
    create_sample_repo(&repo_dir);
    git(
        &repo_dir,
        &["worktree", "add", "-b", "feat", wt_dir.to_str().unwrap()],
    );

    let store = Arc::new(BlobStore::open(&data_dir).unwrap());
    let text = Arc::new(TextIndex::open(&data_dir).unwrap());
    let pool = build_parse_pool(2).unwrap();
    let snap_path = snapshot_path_for(&data_dir, "repo", 1);
    let (snap, _) =
        resolve::index_repository("repo", &repo_dir, &store, &snap_path, &pool).unwrap();
    index_repo_text(&snap, &text).unwrap();
    let engine = QueryEngine::new(data_dir.clone(), Arc::clone(&store), text);
    engine.insert_snapshot(Arc::clone(&snap));

    let changed = || {
        engine
            .call_tool(
                "explore",
                &json!({
                    "task": "helper_util",
                    "view": { "worktree": wt_dir.to_str().unwrap() }
                }),
            )
            .unwrap()["worktree_changed_symbols"]
            .to_string()
    };
    let overlay = || {
        engine
            .overlays
            .get_or_build(&wt_dir, &snap, &store)
            .unwrap()
    };
    let file = wt_dir.join("src/worker.rs");
    let recheck = Duration::from_millis(2100);

    fs::write(&file, "pub fn first() {}\n").unwrap();
    // Let the mtime settle, so the first build has a known fingerprint.
    thread::sleep(Duration::from_millis(50));
    assert!(changed().contains("::first "));
    let built = overlay();

    // Unchanged: checked again, but not rebuilt.
    thread::sleep(recheck);
    assert!(Arc::ptr_eq(&built, &overlay()));

    fs::write(&file, "pub fn second() {}\n").unwrap();
    thread::sleep(recheck);
    let now = changed();
    assert!(
        now.contains("::second ") && !now.contains("::first "),
        "{now}"
    );

    // Same size as before: only the mtime tells.
    fs::write(&file, "pub fn third_() {}\n").unwrap();
    thread::sleep(recheck);
    let now = changed();
    assert!(now.contains("::third_ "), "{now}");

    // Deleting a file counts as a change too.
    fs::remove_file(&file).unwrap();
    thread::sleep(recheck);
    let deleted = overlay();
    assert!(
        deleted
            .manifest
            .deleted_files
            .iter()
            .any(|p| p == "src/worker.rs")
    );
}

#[test]
fn worktree_view_applies_only_to_its_own_repo() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    let wt_dir = tmp.path().join("wt");
    let store = Arc::new(BlobStore::open(&data_dir).unwrap());
    let text = Arc::new(TextIndex::open(&data_dir).unwrap());
    let pool = build_parse_pool(2).unwrap();
    let engine = QueryEngine::new(data_dir.clone(), Arc::clone(&store), Arc::clone(&text));

    // Repos with the same paths and symbols. Their order varies, so use enough to notice.
    let mut mine = None;
    for i in 0..6 {
        let name = format!("repo{i}");
        let dir = tmp.path().join(&name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("only.py"), format!("def only_{i}():\n    pass\n")).unwrap();
        fs::write(dir.join("shared.py"), format!("ORIGIN = {i}\n")).unwrap();
        create_sample_repo(&dir);
        if i == 0 {
            let wt = wt_dir.to_str().unwrap();
            git(&dir, &["worktree", "add", "-b", "feat", wt]);
        }
        let path = snapshot_path_for(&data_dir, &name, 1);
        let (snap, _) = resolve::index_repository(&name, &dir, &store, &path, &pool).unwrap();
        index_repo_text(&snap, &text).unwrap();
        engine.insert_snapshot(Arc::clone(&snap));
        mine.get_or_insert(snap);
    }
    let mine = mine.unwrap();
    fs::write(
        wt_dir.join("src/worker.rs"),
        "pub fn wt_caller() { helper_util(); }\n",
    )
    .unwrap();
    fs::remove_file(wt_dir.join("shared.py")).unwrap();
    thread::sleep(Duration::from_millis(50));

    let view = json!({ "worktree": wt_dir.to_str().unwrap() });
    let built = engine
        .overlays
        .get_or_build(&wt_dir, &mine, &store)
        .unwrap();

    // All repos match; the others must not replace the overlay with one of their own.
    let out = engine
        .call_tool(
            "explore",
            &json!({"task": "helper_util", "max_symbols": 50, "view": view}),
        )
        .unwrap();
    let changed = out["worktree_changed_symbols"].to_string();
    assert!(changed.contains("::wt_caller "), "{changed}");
    assert!(!changed.contains("only_"), "{changed}");
    let after = engine
        .overlays
        .get_or_build(&wt_dir, &mine, &store)
        .unwrap();
    assert!(Arc::ptr_eq(&built, &after));

    // An id that every repo has means the one in the worktree's repo.
    let usages = engine
        .call_tool(
            "find_usages",
            &json!({"id": "src/traits.rs::helper_util", "view": view}),
        )
        .unwrap()
        .to_string();
    assert!(usages.contains("wt_caller"), "{usages}");

    // Files are read from the worktree, and one deleted there isn't taken from another repo.
    let read = |path: &str| engine.call_tool("read_file", &json!({"path": path, "view": view}));
    assert!(
        read("src/worker.rs")
            .unwrap()
            .to_string()
            .contains("wt_caller")
    );
    assert!(read("shared.py").is_err());

    // Naming another repo gives that repo's own state.
    let usages = engine
        .call_tool(
            "find_usages",
            &json!({"id": "src/traits.rs::helper_util", "repo": "repo1", "view": view}),
        )
        .unwrap()
        .to_string();
    assert!(
        usages.contains("run_all") && !usages.contains("wt_caller"),
        "{usages}"
    );
}

#[test]
fn linked_worktree_resolves_to_primary_checkout() {
    use rgraphd::git::primary_repo_root;
    let tmp = TempDir::new().unwrap();
    let base = fs::canonicalize(tmp.path()).unwrap();
    let repo = base.join("repo");
    let wt = base.join("wt");
    fs::create_dir_all(&repo).unwrap();
    create_sample_repo(&repo);
    git(
        &repo,
        &["worktree", "add", "-b", "feat", wt.to_str().unwrap()],
    );
    for path in [&repo, &repo.join("src"), &wt, &wt.join("src")] {
        assert_eq!(primary_repo_root(path).unwrap(), repo, "{path:?}");
    }

    // Worktrees of a bare repo have no primary checkout, also when it is called `.git`.
    for bare in ["bare.git", "hub/.git"] {
        let bare = base.join(bare);
        let bare_wt = bare.with_extension("wt");
        git(
            &base,
            &["clone", "-q", "--bare", "repo", bare.to_str().unwrap()],
        );
        git(
            &bare,
            &["worktree", "add", "-b", "other", bare_wt.to_str().unwrap()],
        );
        assert_eq!(primary_repo_root(&bare_wt).unwrap(), bare_wt);
    }
}

#[test]
fn worktree_delta_sees_same_size_edit_in_the_second_of_the_checkout() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    create_sample_repo(dir);
    let (_, files) = rgraphd::git::list_base_files(dir).unwrap();
    let base = files
        .into_iter()
        .map(|f| (f.rel_path, f.blob_hash))
        .collect();
    let changed = || rgraphd::git::worktree_delta(dir, &base).unwrap().changed;
    assert!(changed().is_empty());

    let path = dir.join("src/traits.rs");
    let checkout = fs::metadata(&path).unwrap().modified().unwrap();
    let nanos = checkout
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let source = fs::read_to_string(&path).unwrap();
    fs::write(&path, source.replace("helper_util", "helper_five")).unwrap();
    // Earlier in the same second, so only the nanoseconds differ from Git's index.
    let edited = checkout - Duration::from_nanos(u64::from(nanos / 2));
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(edited)
        .unwrap();
    assert!(changed().contains_key("src/traits.rs"));
}

#[test]
fn daemon_unix_socket_mcp_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("daemon-repo");
    let data_dir = tmp.path().join("daemon-data");
    fs::create_dir_all(&repo_dir).unwrap();
    create_sample_repo(&repo_dir);

    let dir_bg = data_dir.clone();
    let handle = thread::spawn(move || {
        daemon::run_daemon(&dir_bg, 2).unwrap();
    });

    // Wait for socket to appear
    let sock = rgraphd::types::default_socket_path(&data_dir);
    for _ in 0..50 {
        if sock.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(sock.exists(), "daemon socket did not appear");

    let init = rpc_call(&data_dir, "initialize", json!({})).unwrap();
    assert_eq!(init["serverInfo"]["name"], "rgraphd");

    let list = rpc_call(&data_dir, "tools/list", json!({})).unwrap();
    assert_eq!(list["tools"].as_array().unwrap().len(), 21);

    let tracked = rpc_call(
        &data_dir,
        "rgraphd/track",
        json!({ "path": repo_dir.to_str().unwrap(), "name": "daemon-repo" }),
    )
    .unwrap();
    assert_eq!(tracked["files"], 3);

    let call = rpc_call(
        &data_dir,
        "tools/call",
        json!({ "name": "graph_stats", "arguments": {} }),
    )
    .unwrap();
    assert_eq!(call["isError"], false);

    let _ = rpc_call(&data_dir, "rgraphd/shutdown", json!({})).unwrap();
    handle.join().unwrap();
}

#[test]
fn semantic_lite_resolves_macros_overloads_aliases_generics_and_derives() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("sem-repo");
    let data_dir = tmp.path().join("sem-data");
    fs::create_dir_all(repo_dir.join("src")).unwrap();
    fs::write(
        repo_dir.join("src/lib.rs"),
        r#"
pub mod inner {
    pub struct Secret;
    impl Secret {
        pub fn run(&self) -> i32 { 7 }
    }
}
pub mod mid {
    pub use crate::inner::Secret as PublicAlias;
}
pub trait Runner { fn execute(&self) -> i32; }
pub trait MyClone { fn dup(&self); }
pub struct Alpha;
pub struct Beta;
pub type EngineAlias = Alpha;

impl Alpha {
    pub fn process(&self) -> i32 { 1 }
    pub fn helper(&self) -> i32 { Self::process(self) }
}
impl Beta {
    pub fn process(&self) -> i32 { 2 }
}
pub fn make_beta() -> Beta { Beta }
pub fn target_fn() -> i32 { 99 }

macro_rules! define_handler {
    ($name:ident) => {
        pub fn $name() -> i32 { target_fn() }
    };
}
macro_rules! invoke_target {
    ($fn_name:ident) => { $fn_name() };
}
macro_rules! impl_runner {
    ($ty:ident) => {
        pub struct $ty;
        impl Runner for $ty {
            fn execute(&self) -> i32 { 42 }
        }
    };
}

define_handler!(alpha_handler);
impl_runner!(MacroWorker);

#[derive(MyClone)]
pub struct DerivedItem;

pub fn c1() -> i32 { alpha_handler() }
pub fn c2() -> i32 { invoke_target!(target_fn) }
pub fn c4(a: &Alpha) -> i32 { a.process() }
pub fn c5() -> i32 { let b = make_beta(); b.process() }
pub fn c6<T: Runner>(x: &T) -> i32 { x.execute() }
pub fn c7(e: &EngineAlias) -> i32 { e.process() }
pub fn c8(p: &mid::PublicAlias) -> i32 { p.run() }
"#,
    )
    .unwrap();
    git(&repo_dir, &["init", "-b", "main"]);
    git(&repo_dir, &["add", "."]);
    git(&repo_dir, &["commit", "-m", "init"]);

    let store = Arc::new(BlobStore::open(&data_dir).unwrap());
    let text = Arc::new(TextIndex::open(&data_dir).unwrap());
    let pool = build_parse_pool(2).unwrap();
    let snap_path = snapshot_path_for(&data_dir, "sem-repo", 1);
    let (snap, _) =
        resolve::index_repository("sem-repo", &repo_dir, &store, &snap_path, &pool).unwrap();
    let engine = QueryEngine::new(data_dir, store, text);
    engine.insert_snapshot(snap);

    let callers_of = |id: &str| -> String {
        engine
            .call_tool(
                "get_callers",
                &json!({"id": id, "depth": 1, "compact": true}),
            )
            .unwrap()
            .to_string()
    };
    let impls_of = |id: &str| -> String {
        engine
            .call_tool("find_implementations", &json!({"id": id}))
            .unwrap()
            .to_string()
    };

    // C1: macro_rules! generated fn def
    assert!(callers_of("src/lib.rs::alpha_handler").contains("src/lib.rs::c1"));
    // C2: macro_rules! generated call site
    assert!(callers_of("src/lib.rs::target_fn").contains("src/lib.rs::c2"));
    // C3: macro_rules! generated impl Trait for Type
    assert!(impls_of("src/lib.rs::Runner").contains("MacroWorker"));
    // C4, C7, C9: Alpha::process called by c4, c7 (type alias), Alpha::helper (Self::), NOT c5
    let alpha_callers = callers_of("src/lib.rs::Alpha::process");
    assert!(alpha_callers.contains("src/lib.rs::c4"));
    assert!(alpha_callers.contains("src/lib.rs::c7"));
    assert!(alpha_callers.contains("src/lib.rs::Alpha::helper"));
    assert!(
        !alpha_callers.contains("src/lib.rs::c5"),
        "false positive on Beta::process: {alpha_callers}"
    );
    // C5: Beta::process called by c5 (let b = make_beta()), NOT c4 or c7
    let beta_callers = callers_of("src/lib.rs::Beta::process");
    assert!(beta_callers.contains("src/lib.rs::c5"));
    assert!(!beta_callers.contains("src/lib.rs::c4"));
    assert!(!beta_callers.contains("src/lib.rs::c7"));
    // C6: generic trait bound <T: Runner>
    assert!(callers_of("src/lib.rs::Runner::execute").contains("src/lib.rs::c6"));
    // C8: pub use re-export rename
    assert!(callers_of("src/lib.rs::Secret::run").contains("src/lib.rs::c8"));
    // C10: #[derive(MyClone)] attribute
    assert!(impls_of("src/lib.rs::MyClone").contains("DerivedItem"));
}

#[test]
fn scip_ingest_builds_queryable_csr_snapshot() {
    fn pb_varint(mut v: u64, out: &mut Vec<u8>) {
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }
    fn pb_bytes(field: u32, data: &[u8], out: &mut Vec<u8>) {
        pb_varint(((field as u64) << 3) | 2, out);
        pb_varint(data.len() as u64, out);
        out.extend_from_slice(data);
    }
    fn pb_u64(field: u32, v: u64, out: &mut Vec<u8>) {
        pb_varint((field as u64) << 3, out);
        pb_varint(v, out);
    }
    fn encode_occ(line: u64, sym: &str, def: bool) -> Vec<u8> {
        let mut o = Vec::new();
        pb_u64(1, line, &mut o);
        pb_u64(1, 0, &mut o);
        pb_u64(1, 10, &mut o);
        pb_bytes(2, sym.as_bytes(), &mut o);
        if def {
            pb_u64(3, 1, &mut o);
        }
        o
    }

    // Build minimal valid SCIP Index: `callee()`, `caller()` calling `callee()`, `Worker` impl `Runner`.
    let sym_callee = "rust-analyzer cargo demo 0.1.0 callee().";
    let sym_caller = "rust-analyzer cargo demo 0.1.0 caller().";
    let sym_trait = "rust-analyzer cargo demo 0.1.0 Runner#";
    let sym_worker = "rust-analyzer cargo demo 0.1.0 Worker#";

    let mut rel = Vec::new();
    pb_bytes(1, sym_trait.as_bytes(), &mut rel);
    pb_u64(3, 1, &mut rel); // is_implementation = true

    let mut sym_info = Vec::new();
    pb_bytes(1, sym_worker.as_bytes(), &mut sym_info);
    pb_bytes(4, &rel, &mut sym_info);

    let mut doc = Vec::new();
    pb_bytes(1, b"src/lib.rs", &mut doc);
    pb_bytes(2, &encode_occ(0, sym_trait, true), &mut doc);
    pb_bytes(2, &encode_occ(2, sym_worker, true), &mut doc);
    pb_bytes(2, &encode_occ(4, sym_callee, true), &mut doc);
    pb_bytes(2, &encode_occ(8, sym_caller, true), &mut doc);
    pb_bytes(2, &encode_occ(9, sym_callee, false), &mut doc); // call inside caller()
    pb_bytes(3, &sym_info, &mut doc);

    let mut index = Vec::new();
    pb_bytes(2, &doc, &mut index);

    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("scip-repo");
    let data_dir = tmp.path().join("scip-data");
    fs::create_dir_all(repo_dir.join("src")).unwrap();
    fs::write(repo_dir.join("src/lib.rs"), "\n".repeat(15)).unwrap();
    let scip_file = tmp.path().join("index.scip");
    fs::write(&scip_file, &index).unwrap();

    let snap_path = snapshot_path_for(&data_dir, "scip-repo", 1);
    let (snap, stats) =
        rgraphd::scip::ingest_scip(&scip_file, "scip-repo", &repo_dir, &snap_path).unwrap();
    assert_eq!(stats.files, 1);
    assert_eq!(stats.nodes, 4);
    assert!(stats.edges >= 2);

    let store = Arc::new(BlobStore::open(&data_dir).unwrap());
    let text = Arc::new(TextIndex::open(&data_dir).unwrap());
    let engine = QueryEngine::new(data_dir, store, text);
    engine.insert_snapshot(snap);

    let callers = engine
        .call_tool(
            "get_callers",
            &json!({"id": "src/lib.rs::callee", "compact": true}),
        )
        .unwrap()
        .to_string();
    assert!(
        callers.contains("src/lib.rs::caller"),
        "expected SCIP caller: {callers}"
    );

    let impls = engine
        .call_tool("find_implementations", &json!({"id": "src/lib.rs::Runner"}))
        .unwrap()
        .to_string();
    assert!(impls.contains("Worker"), "expected SCIP impl: {impls}");
}
