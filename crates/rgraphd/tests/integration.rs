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
        .call_tool("get_symbol", &json!({"id": "src/traits.rs::helper_util", "detail": "full"}))
        .unwrap();
    assert_eq!(sym["name"], "helper_util");
    assert!(sym["caller_count"].as_u64().unwrap() >= 1);

    let callers = engine
        .call_tool("get_callers", &json!({"id": "src/traits.rs::helper_util", "depth": 2}))
        .unwrap();
    assert!(callers["count"].as_u64().unwrap() >= 1);

    let impls = engine
        .call_tool("find_implementations", &json!({"id": "src/traits.rs::Runner"}))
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
