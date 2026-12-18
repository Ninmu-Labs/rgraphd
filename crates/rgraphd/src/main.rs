//! `rgraphd` CLI: daemon, index, track/untrack, status, query, and M0 benchmark harness.

use anyhow::Result;
use clap::{Parser, Subcommand};
use rgraphd::daemon::{
    self, build_parse_pool, index_repo_text, is_daemon_running, rpc_call, snapshot_path_for,
};
use rgraphd::git;
use rgraphd::query::{QueryEngine, current_rss_bytes};
use rgraphd::resolve;
use rgraphd::store::BlobStore;
use rgraphd::text::TextIndex;
use rgraphd::types::{TrackedRepo, default_data_dir};
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

#[derive(Parser)]
#[command(
    name = "rgraphd",
    version,
    about = "Fast, lightweight Rust code graph daemon & MCP server"
)]
struct Cli {
    /// Override data directory (default: ~/.cache/rgraphd or $RGRAPHD_DIR).
    #[arg(long, global = true)]
    dir: Option<PathBuf>,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Serve HTTP graph queries for bare Git repositories.
    ServeBare(rgraphd::serve_bare::Options),
    /// Start the rgraphd background daemon on its Unix domain socket.
    Daemon {
        /// Max parse threads (QOS_CLASS_UTILITY, default 2).
        #[arg(long, default_value_t = 2)]
        threads: usize,
    },
    /// Stop a running rgraphd daemon cleanly.
    Stop,
    /// Track and index a repository.
    Track {
        path: PathBuf,
        #[arg(long)]
        name: Option<String>,
        #[arg(long, default_value_t = 2)]
        threads: usize,
    },
    /// Untrack a repository and remove its snapshot.
    Untrack { name: String },
    /// Show daemon status, tracked repos, RSS, and disk usage.
    Status,
    /// One-shot index of a repository (prints timing, nodes, edges, disk, RSS).
    Index {
        path: PathBuf,
        #[arg(long, default_value_t = 2)]
        threads: usize,
        #[arg(long)]
        text: bool,
    },
    /// Run any of the 21 MCP tools directly from the CLI.
    Query {
        tool: String,
        #[arg(default_value = "{}")]
        args: String,
    },
    /// Ingest an offline `index.scip` (e.g. from `rust-analyzer scip .`) into a repo's CSR snapshot.
    IngestScip {
        scip: PathBuf,
        repo: PathBuf,
        #[arg(long)]
        name: Option<String>,
    },
    /// Run the M0 benchmark (cold index, warm re-index, worktree deltas, query latency).
    Bench {
        path: PathBuf,
        /// Optional directory containing linked git worktrees to benchmark delta latency.
        #[arg(long)]
        worktrees: Option<PathBuf>,
        #[arg(long, default_value_t = 2)]
        threads: usize,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let data_dir = cli.dir.unwrap_or_else(default_data_dir);

    match cli.cmd {
        Cmd::ServeBare(options) => rgraphd::serve_bare::run(options),
        Cmd::Daemon { threads } => daemon::run_daemon(&data_dir, threads),
        Cmd::Stop => {
            let res = rpc_call(&data_dir, "rgraphd/shutdown", json!({}))?;
            println!("{}", serde_json::to_string_pretty(&res)?);
            Ok(())
        }
        Cmd::Track {
            path,
            name,
            threads,
        } => {
            let root = git::primary_repo_root(&path)
                .unwrap_or_else(|_| fs::canonicalize(&path).unwrap_or(path));
            let repo_name = name.unwrap_or_else(|| {
                root.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "repo".to_string())
            });
            if is_daemon_running(&data_dir) {
                let res = rpc_call(
                    &data_dir,
                    "rgraphd/track",
                    json!({ "path": root, "name": repo_name }),
                )?;
                println!("{}", serde_json::to_string_pretty(&res)?);
                return Ok(());
            }
            let store = BlobStore::open(&data_dir)?;
            let mut tracked = store.load_tracked_repos()?;
            if !tracked.iter().any(|r| r.name == repo_name) {
                tracked.push(TrackedRepo {
                    name: repo_name.clone(),
                    root: root.clone(),
                });
                store.save_tracked_repos(&tracked)?;
            }
            let pool = build_parse_pool(threads)?;
            let snap_path = snapshot_path_for(&data_dir, &repo_name, 1);
            let (snap, stats) =
                resolve::index_repository(&repo_name, &root, &store, &snap_path, &pool)?;
            let text = TextIndex::open(&data_dir)?;
            let indexed_docs = index_repo_text(&snap, &text)?;
            println!(
                "Tracked {repo_name} ({}): {} files, {} nodes, {} edges, {} text blobs in {} ms",
                root.display(),
                stats.files,
                stats.nodes,
                stats.edges,
                indexed_docs,
                stats.elapsed_ms
            );
            Ok(())
        }
        Cmd::Untrack { name } => {
            if is_daemon_running(&data_dir) {
                let res = rpc_call(&data_dir, "rgraphd/untrack", json!({ "name": name }))?;
                println!("{}", serde_json::to_string_pretty(&res)?);
                return Ok(());
            }
            let store = BlobStore::open(&data_dir)?;
            let mut tracked = store.load_tracked_repos()?;
            tracked.retain(|r| r.name != name);
            store.save_tracked_repos(&tracked)?;
            println!("Untracked {name}");
            Ok(())
        }
        Cmd::Status => {
            if is_daemon_running(&data_dir) {
                let res = rpc_call(&data_dir, "rgraphd/status", json!({}))?;
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                let store = BlobStore::open(&data_dir)?;
                let tracked = store.load_tracked_repos()?;
                let (blobs, bytes) = store.stats();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "daemon_running": false,
                        "data_dir": data_dir,
                        "tracked_repos": tracked,
                        "stored_blobs": blobs,
                        "redb_bytes": bytes,
                    }))?
                );
            }
            Ok(())
        }
        Cmd::Index {
            path,
            threads,
            text,
        } => {
            let root = git::primary_repo_root(&path)
                .unwrap_or_else(|_| fs::canonicalize(&path).unwrap_or(path));
            let repo_name = root
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "repo".to_string());
            let store = BlobStore::open(&data_dir)?;
            let pool = build_parse_pool(threads)?;
            let snap_path = snapshot_path_for(&data_dir, &repo_name, 1);
            let (snap, stats) =
                resolve::index_repository(&repo_name, &root, &store, &snap_path, &pool)?;
            let text_ms = if text {
                let t0 = Instant::now();
                let ti = TextIndex::open(&data_dir)?;
                let _ = index_repo_text(&snap, &ti)?;
                Some(t0.elapsed().as_millis())
            } else {
                None
            };
            let (_, redb_bytes) = store.stats();
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "repo": repo_name,
                    "files": stats.files,
                    "nodes": stats.nodes,
                    "edges": stats.edges,
                    "parsed_blobs": stats.parsed_blobs,
                    "cached_blobs": stats.cached_blobs,
                    "elapsed_ms": stats.elapsed_ms,
                    "text_index_ms": text_ms,
                    "csr_bytes": snap.disk_bytes(),
                    "redb_bytes": redb_bytes,
                    "rss_bytes": current_rss_bytes(),
                }))?
            );
            Ok(())
        }
        Cmd::Query { tool, args } => {
            let parsed_args: Value = serde_json::from_str(&args)?;
            let res = rpc_call(
                &data_dir,
                "tools/call",
                json!({ "name": tool, "arguments": parsed_args }),
            )?;
            println!("{}", serde_json::to_string_pretty(&res)?);
            Ok(())
        }
        Cmd::IngestScip { scip, repo, name } => {
            let root = git::primary_repo_root(&repo)
                .unwrap_or_else(|_| fs::canonicalize(&repo).unwrap_or(repo));
            let repo_name = name.unwrap_or_else(|| {
                root.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "repo".to_string())
            });
            if is_daemon_running(&data_dir) {
                let res = rpc_call(
                    &data_dir,
                    "rgraphd/ingest_scip",
                    json!({ "scip": scip, "repo": root, "name": repo_name }),
                )?;
                println!("{}", serde_json::to_string_pretty(&res)?);
                return Ok(());
            }
            let snap_path = snapshot_path_for(&data_dir, &repo_name, 1);
            let (snap, stats) = rgraphd::scip::ingest_scip(&scip, &repo_name, &root, &snap_path)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "repo": repo_name,
                    "source": "scip",
                    "files": stats.files,
                    "nodes": stats.nodes,
                    "edges": stats.edges,
                    "csr_bytes": snap.disk_bytes(),
                    "elapsed_ms": stats.elapsed_ms,
                }))?
            );
            Ok(())
        }
        Cmd::Bench {
            path,
            worktrees,
            threads,
        } => run_bench(&data_dir, &path, worktrees.as_deref(), threads),
    }
}

fn run_bench(
    data_dir: &std::path::Path,
    path: &std::path::Path,
    worktrees_dir: Option<&std::path::Path>,
    threads: usize,
) -> Result<()> {
    let root = git::primary_repo_root(path)
        .unwrap_or_else(|_| fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()));
    let repo_name = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repo".to_string());

    let bench_dir = data_dir.join(format!("bench-{repo_name}"));
    let _ = fs::remove_dir_all(&bench_dir);
    let store = Arc::new(BlobStore::open(&bench_dir)?);
    let text = Arc::new(TextIndex::open(&bench_dir)?);
    let pool = build_parse_pool(threads)?;

    // 1. Cold index
    let snap_path = snapshot_path_for(&bench_dir, &repo_name, 1);
    let (snap, cold) = resolve::index_repository(&repo_name, &root, &store, &snap_path, &pool)?;

    // 2. Warm re-index (all blobs cached in redb)
    let snap_path2 = snapshot_path_for(&bench_dir, &repo_name, 2);
    let (_, warm) = resolve::index_repository(&repo_name, &root, &store, &snap_path2, &pool)?;
    let _ = fs::remove_file(&snap_path2);

    // 3. Query latency sample
    let engine = QueryEngine::new(bench_dir.clone(), Arc::clone(&store), Arc::clone(&text));
    engine.insert_snapshot(Arc::clone(&snap));
    let mut sym_us = Vec::new();
    let mut caller_us = Vec::new();
    for sid in (0..snap.nodes().len())
        .step_by((snap.nodes().len() / 30).max(1))
        .take(30)
    {
        let id = snap.node_id_string(sid as u32);
        let t1 = Instant::now();
        let _ = engine.call_tool("get_symbol", &json!({ "id": id }));
        sym_us.push(t1.elapsed().as_micros());
        let t2 = Instant::now();
        let _ = engine.call_tool("get_callers", &json!({ "id": id, "depth": 2 }));
        caller_us.push(t2.elapsed().as_micros());
    }
    sym_us.sort_unstable();
    caller_us.sort_unstable();

    // 4. Optional worktree delta benchmark
    let mut wt_deltas_ms = Vec::new();
    if let Some(wt_parent) = worktrees_dir
        && let Ok(entries) = fs::read_dir(wt_parent)
    {
        for entry in entries.flatten().take(10) {
            let p = entry.path();
            if p.is_dir() && p.join(".git").exists() {
                let t = Instant::now();
                if engine.overlays.get_or_build(&p, &snap, &store).is_ok() {
                    wt_deltas_ms.push(t.elapsed().as_millis());
                }
            }
        }
    }

    let (_, redb_bytes) = store.stats();
    let p95 = |v: &[u128]| v.get((v.len() * 95) / 100).copied().unwrap_or(0);
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "repo": repo_name,
            "threads": threads,
            "files": cold.files,
            "nodes": cold.nodes,
            "edges": cold.edges,
            "cold_index_ms": cold.elapsed_ms,
            "warm_reindex_ms": warm.elapsed_ms,
            "csr_mb": format!("{:.2}", snap.disk_bytes() as f64 / 1_048_576.0),
            "redb_mb": format!("{:.2}", redb_bytes as f64 / 1_048_576.0),
            "rss_mb": format!("{:.2}", current_rss_bytes() as f64 / 1_048_576.0),
            "get_symbol_p95_us": p95(&sym_us),
            "get_callers_p95_us": p95(&caller_us),
            "worktree_overlay_ms": wt_deltas_ms,
        }))?
    );
    let _ = fs::remove_dir_all(&bench_dir);
    Ok(())
}
