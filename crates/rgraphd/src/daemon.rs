//! `rgraphd` daemon: `flock` PID lock, `QOS_CLASS_UTILITY` bounded parse pool,
//! lock-free query pool, single writer actor, and Unix domain socket JSON-RPC 2.0 server.

use crate::git;
use crate::query::{QueryEngine, mcp_tools_list};
use crate::resolve;
use crate::store::{BlobStore, GraphSnapshot};
use crate::text::TextIndex;
use crate::types::{BlobHash, TrackedRepo, default_socket_path};
use crate::watch::RepoWatcher;
use anyhow::{Context, Result};
use fs2::FileExt;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// Build a bounded `rayon` thread pool capped at `num_threads` running at macOS `QOS_CLASS_UTILITY`.
pub fn build_parse_pool(num_threads: usize) -> Result<rayon::ThreadPool> {
    rayon::ThreadPoolBuilder::new()
        .num_threads(num_threads.clamp(1, 8))
        .thread_name(|i| format!("rgraphd-parse-{i}"))
        .start_handler(|_| set_utility_qos())
        .build()
        .context("failed to build rayon parse pool")
}

#[cfg(target_os = "macos")]
fn set_utility_qos() {
    // QOS_CLASS_UTILITY = 0x11 on Darwin; yields CPU to compilers and foreground agent tools.
    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
    }
    // SAFETY: Standard Darwin pthread API with valid constant QOS_CLASS_UTILITY (0x11).
    unsafe {
        let _ = pthread_set_qos_class_self_np(0x11, 0);
    }
}

#[cfg(not(target_os = "macos"))]
fn set_utility_qos() {}

pub fn snapshot_path_for(data_dir: &Path, repo_name: &str, generation: u64) -> PathBuf {
    data_dir
        .join("snapshots")
        .join(format!("{repo_name}-{generation}.csr"))
}

/// Index a repository's uncached text blobs into Tantivy (skips already-indexed blobs before reading).
pub fn index_repo_text(snap: &GraphSnapshot, text: &TextIndex) -> Result<usize> {
    let mut missing: Vec<(BlobHash, &str)> = Vec::new();
    let mut seen: HashSet<BlobHash> = HashSet::new();
    for f in snap.files() {
        if !text.is_indexed(&f.blob_hash) && seen.insert(f.blob_hash) {
            missing.push((f.blob_hash, snap.get_str(f.path_str)));
        }
    }
    if missing.is_empty() {
        return Ok(0);
    }
    let open_repo = gix::open(&snap.repo_root).ok();
    let mut batch: Vec<(BlobHash, Vec<u8>)> = Vec::with_capacity(missing.len());
    for (hash, rel) in missing {
        if let Some(bytes) = open_repo
            .as_ref()
            .and_then(|r| git::read_blob_from_open_repo(r, hash))
            .or_else(|| fs::read(snap.repo_root.join(rel)).ok())
        {
            batch.push((hash, bytes));
        }
    }
    text.index_blobs(&batch)
}

/// Run the `rgraphd` daemon until shutdown RPC or signal.
pub fn run_daemon(data_dir: &Path, parse_threads: usize) -> Result<()> {
    fs::create_dir_all(data_dir)?;
    let pid_path = data_dir.join("rgraphd.pid");
    let pid_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&pid_path)?;
    pid_file
        .try_lock_exclusive()
        .context("another rgraphd instance is already running")?;
    writeln!(&pid_file, "{}", std::process::id())?;

    let sock_path = default_socket_path(data_dir);
    if sock_path.exists() {
        let _ = fs::remove_file(&sock_path);
    }
    // Remove orphaned CSR snapshots from prior crashes/restarts.
    if let Ok(entries) = fs::read_dir(data_dir.join("snapshots")) {
        for e in entries.flatten() {
            let _ = fs::remove_file(e.path());
        }
    }

    let store = Arc::new(BlobStore::open(data_dir)?);
    let text = Arc::new(TextIndex::open(data_dir)?);
    let engine = Arc::new(QueryEngine::new(
        data_dir.to_path_buf(),
        Arc::clone(&store),
        Arc::clone(&text),
    ));
    let parse_pool = Arc::new(build_parse_pool(parse_threads)?);
    let shutdown = Arc::new(AtomicBool::new(false));
    let watchers: Arc<Mutex<HashMap<String, RepoWatcher>>> = Arc::new(Mutex::new(HashMap::new()));
    let gen_counter = Arc::new(std::sync::atomic::AtomicU64::new(1));

    // Single writer actor channel for coalesced FSEvents updates.
    let (watch_tx, watch_rx) = mpsc::channel::<(String, HashSet<PathBuf>)>();

    // Load and index all tracked repos on startup (reusing existing CSR snapshots if commit matches).
    let tracked = store.load_tracked_repos()?;
    for repo in &tracked {
        if !repo.root.exists() {
            continue;
        }
        let generation = gen_counter.fetch_add(1, Ordering::Relaxed);
        let snap_path = snapshot_path_for(data_dir, &repo.name, generation);
        if let Ok((snap, _stats)) =
            resolve::index_repository(&repo.name, &repo.root, &store, &snap_path, &parse_pool)
        {
            let _ = index_repo_text(&snap, &text);
            engine.insert_snapshot(snap);
            if let Ok(w) =
                RepoWatcher::start(repo.name.clone(), repo.root.clone(), watch_tx.clone())
            {
                watchers.lock().insert(repo.name.clone(), w);
            }
        }
    }

    // Spawn single writer actor (handles coalesced FSEvents + idle GC after 60s).
    {
        let engine_w = Arc::clone(&engine);
        let store_w = Arc::clone(&store);
        let text_w = Arc::clone(&text);
        let pool_w = Arc::clone(&parse_pool);
        let gen_w = Arc::clone(&gen_counter);
        let dir_w = data_dir.to_path_buf();
        let shut_w = Arc::clone(&shutdown);
        thread::Builder::new()
            .name("rgraphd-writer".to_string())
            .spawn(move || {
                while !shut_w.load(Ordering::Relaxed) {
                    match watch_rx.recv_timeout(Duration::from_secs(60)) {
                        Ok((repo_name, _dirty)) => {
                            let old_snap = engine_w.snapshots.read().get(&repo_name).cloned();
                            if let Some(old) = old_snap {
                                let generation = gen_w.fetch_add(1, Ordering::Relaxed);
                                let new_path = snapshot_path_for(&dir_w, &repo_name, generation);
                                if let Ok((new_snap, _)) = resolve::index_repository(
                                    &repo_name,
                                    &old.repo_root,
                                    &store_w,
                                    &new_path,
                                    &pool_w,
                                ) {
                                    let _ = index_repo_text(&new_snap, &text_w);
                                    engine_w.insert_snapshot(new_snap);
                                    // Unlink old CSR immediately; OS frees pages once active readers drop Arc.
                                    let _ = fs::remove_file(&old.path);
                                }
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            // Idle for 60s: evict idle worktree overlays and run mark-and-sweep GC if needed.
                            engine_w.overlays.evict_idle();
                            let mut live = HashSet::new();
                            for snap in engine_w.active_snapshots(None) {
                                for f in snap.files() {
                                    live.insert(f.blob_hash);
                                }
                            }
                            for h in engine_w.overlays.live_blobs() {
                                live.insert(h);
                            }
                            let _ = store_w.gc_blobs(&live);
                            let _ = text_w.gc_blobs(&live);
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            })?;
    }

    let listener = UnixListener::bind(&sock_path)
        .with_context(|| format!("failed to bind Unix socket {}", sock_path.display()))?;
    // Blocking accept: 0 wakeups/sec and 0.00% CPU when idle; shutdown RPC wakes it via self-connect.
    while !shutdown.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                if shutdown.load(Ordering::Relaxed) {
                    break;
                }
                let eng = Arc::clone(&engine);
                let pool = Arc::clone(&parse_pool);
                let shut = Arc::clone(&shutdown);
                let w_map = Arc::clone(&watchers);
                let w_tx = watch_tx.clone();
                let gen_c = Arc::clone(&gen_counter);
                let dir = data_dir.to_path_buf();
                thread::spawn(move || {
                    handle_client(stream, eng, pool, shut, w_map, w_tx, gen_c, dir);
                });
            }
            Err(_) => break,
        }
    }

    let _ = fs::remove_file(&sock_path);
    let _ = fs::remove_file(&pid_path);
    drop(pid_file);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn handle_client(
    stream: UnixStream,
    engine: Arc<QueryEngine>,
    parse_pool: Arc<rayon::ThreadPool>,
    shutdown: Arc<AtomicBool>,
    watchers: Arc<Mutex<HashMap<String, RepoWatcher>>>,
    watch_tx: mpsc::Sender<(String, HashSet<PathBuf>)>,
    gen_counter: Arc<std::sync::atomic::AtomicU64>,
    data_dir: PathBuf,
) {
    let Ok(write_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    let mut writer = write_stream;
    let mut line = String::new();

    while let Ok(n) = reader.read_line(&mut line) {
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if !trimmed.is_empty()
            && let Ok(req) = serde_json::from_str::<Value>(trimmed)
            && let Some(resp) = dispatch_jsonrpc(
                &req,
                &engine,
                &parse_pool,
                &shutdown,
                &watchers,
                &watch_tx,
                &gen_counter,
                &data_dir,
            )
        {
            let mut encoded = serde_json::to_string(&resp).unwrap_or_default();
            encoded.push('\n');
            if writer.write_all(encoded.as_bytes()).is_err() || writer.flush().is_err() {
                break;
            }
        }
        line.clear();
        if line.capacity() > 64 * 1024 {
            line.shrink_to(4096);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn dispatch_jsonrpc(
    req: &Value,
    engine: &QueryEngine,
    parse_pool: &rayon::ThreadPool,
    shutdown: &AtomicBool,
    watchers: &Mutex<HashMap<String, RepoWatcher>>,
    watch_tx: &mpsc::Sender<(String, HashSet<PathBuf>)>,
    gen_counter: &std::sync::atomic::AtomicU64,
    data_dir: &Path,
) -> Option<Value> {
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or(Value::Null);

    // Notifications (no id) get no response in JSON-RPC 2.0.
    if id.is_none() && method.starts_with("notifications/") {
        return None;
    }

    let result: Result<Value> = (|| -> Result<Value> {
        match method {
            "initialize" => Ok(json!({
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "rgraphd", "version": env!("CARGO_PKG_VERSION") }
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(mcp_tools_list()),
            "tools/call" => {
                let tool_name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                match engine.call_tool(tool_name, &args) {
                    Ok(val) => Ok(json!({
                        "content": [{ "type": "text", "text": serde_json::to_string(&val).unwrap_or_default() }],
                        "isError": false
                    })),
                    Err(e) => Ok(json!({
                        "content": [{ "type": "text", "text": format!("error: {e}") }],
                        "isError": true
                    })),
                }
            }
            "rgraphd/track" => {
                let path = PathBuf::from(params.get("path").and_then(Value::as_str).unwrap_or(""));
                let root = git::primary_repo_root(&path).unwrap_or(path);
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .map(String::from)
                    .unwrap_or_else(|| {
                        root.file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "repo".to_string())
                    });
                let mut tracked = engine.store.load_tracked_repos()?;
                if !tracked.iter().any(|r| r.name == name) {
                    tracked.push(TrackedRepo {
                        name: name.clone(),
                        root: root.clone(),
                    });
                    engine.store.save_tracked_repos(&tracked)?;
                }
                let generation = gen_counter.fetch_add(1, Ordering::Relaxed);
                let snap_path = snapshot_path_for(data_dir, &name, generation);
                let (snap, stats) =
                    resolve::index_repository(&name, &root, &engine.store, &snap_path, parse_pool)?;
                let _ = index_repo_text(&snap, &engine.text);
                let prev = engine.snapshots.read().get(&name).cloned();
                engine.insert_snapshot(snap);
                if let Some(old) = prev {
                    let _ = fs::remove_file(&old.path);
                }
                if let Ok(w) = RepoWatcher::start(name.clone(), root, watch_tx.clone()) {
                    watchers.lock().insert(name.clone(), w);
                }
                Ok(json!({
                    "repo": name,
                    "files": stats.files,
                    "nodes": stats.nodes,
                    "edges": stats.edges,
                    "elapsed_ms": stats.elapsed_ms,
                }))
            }
            "rgraphd/untrack" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let mut tracked = engine.store.load_tracked_repos()?;
                tracked.retain(|r| r.name != name);
                engine.store.save_tracked_repos(&tracked)?;
                if let Some(old) = engine.snapshots.write().remove(name) {
                    let _ = fs::remove_file(&old.path);
                }
                watchers.lock().remove(name);
                Ok(json!({ "untracked": name }))
            }
            "rgraphd/ingest_scip" => {
                let scip_path =
                    PathBuf::from(params.get("scip").and_then(Value::as_str).unwrap_or(""));
                let repo_path =
                    PathBuf::from(params.get("repo").and_then(Value::as_str).unwrap_or(""));
                let root = git::primary_repo_root(&repo_path).unwrap_or(repo_path);
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .map(String::from)
                    .unwrap_or_else(|| {
                        root.file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "repo".to_string())
                    });
                let generation = gen_counter.fetch_add(1, Ordering::Relaxed);
                let snap_path = snapshot_path_for(data_dir, &name, generation);
                let (snap, stats) = crate::scip::ingest_scip(&scip_path, &name, &root, &snap_path)?;
                let prev = engine.snapshots.read().get(&name).cloned();
                engine.insert_snapshot(snap);
                if let Some(old) = prev {
                    let _ = fs::remove_file(&old.path);
                }
                Ok(json!({
                    "repo": name,
                    "source": "scip",
                    "files": stats.files,
                    "nodes": stats.nodes,
                    "edges": stats.edges,
                    "elapsed_ms": stats.elapsed_ms,
                }))
            }
            "rgraphd/status" => engine.call_tool("graph_stats", &json!({})),
            "rgraphd/shutdown" => {
                shutdown.store(true, Ordering::Relaxed);
                // Wake the blocking `accept()` loop cleanly.
                let _ = UnixStream::connect(default_socket_path(data_dir));
                Ok(json!({ "stopping": true }))
            }
            _ => Err(anyhow::anyhow!("method not found: {method}")),
        }
    })();

    let req_id = id.unwrap_or(Value::Null);
    match result {
        Ok(res) => Some(json!({ "jsonrpc": "2.0", "id": req_id, "result": res })),
        Err(e) => Some(json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": { "code": -32000, "message": e.to_string() }
        })),
    }
}

/// Send a single JSON-RPC request to a running daemon over its Unix socket.
pub fn rpc_call(data_dir: &Path, method: &str, params: Value) -> Result<Value> {
    let sock = default_socket_path(data_dir);
    let mut stream = UnixStream::connect(&sock)
        .with_context(|| format!("rgraphd daemon is not running at {}", sock.display()))?;
    let req = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    let mut line = serde_json::to_string(&req)?;
    line.push('\n');
    stream.write_all(line.as_bytes())?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    reader.read_line(&mut resp_line)?;
    let resp: Value = serde_json::from_str(&resp_line)?;
    if let Some(err) = resp.get("error") {
        anyhow::bail!("daemon error: {err}");
    }
    Ok(resp.get("result").cloned().unwrap_or(Value::Null))
}

/// Check if a daemon PID file is currently locked.
pub fn is_daemon_running(data_dir: &Path) -> bool {
    let pid_path = data_dir.join("rgraphd.pid");
    let Ok(f) = File::open(&pid_path) else {
        return false;
    };
    f.try_lock_exclusive().is_err()
}
