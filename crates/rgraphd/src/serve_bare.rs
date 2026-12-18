use crate::bare_cache::DiskCache;
use crate::bare_index::{self, Hunk, Index, RepoRef};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;

const MIB: usize = 1024 * 1024;
const HEAD_LIMIT: usize = 16 * 1024;
const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(clap::Args)]
pub struct Options {
    #[arg(long, env = "RGRAPHD_REPOS_ROOT")]
    repos_root: PathBuf,
    #[arg(long, env = "RGRAPHD_LISTEN")]
    listen: SocketAddr,
    #[arg(long, env = "RGRAPHD_CACHE_DIR")]
    cache_dir: PathBuf,
    #[arg(long, env = "RGRAPHD_THREADS", default_value = "2")]
    threads: NonZeroUsize,
    #[arg(long, env = "RGRAPHD_REDB_CACHE_MB", default_value = "32")]
    redb_cache_mb: NonZeroUsize,
    /// Bearer token file, required for non-loopback binds.
    #[arg(long, env = "RGRAPHD_TOKEN_FILE")]
    token_file: Option<PathBuf>,
    /// Combined cache budget in MiB for CSR snapshots, SCIP uploads, and blob facts.
    #[arg(long, env = "RGRAPHD_MAX_DISK_CACHE_MB", default_value = "256")]
    max_disk_cache_mb: NonZeroUsize,
    /// Maximum number of cold snapshot builds at once.
    #[arg(long, env = "RGRAPHD_MAX_CONCURRENT_INDEXES", default_value = "1")]
    max_concurrent_indexes: NonZeroUsize,
    #[arg(long, default_value = "64")]
    max_repos: NonZeroUsize,
}

#[derive(Deserialize)]
struct Commit {
    #[serde(flatten)]
    repo: RepoRef,
    commit_oid: String,
}

#[derive(Deserialize)]
struct Impact {
    #[serde(flatten)]
    repo: RepoRef,
    base_oid: String,
    head_oid: String,
    changed_files: Vec<String>,
}

#[derive(Deserialize)]
struct Hunks {
    #[serde(flatten)]
    commit: Commit,
    file_path: String,
    hunks: Vec<Hunk>,
}

#[derive(Deserialize)]
struct Scip {
    repo_id: String,
    commit_oid: String,
    scip_base64: String,
}

pub fn run(options: Options) -> Result<()> {
    ensure!(
        options.token_file.is_some() || options.listen.ip().is_loopback(),
        "--token-file is required for non-loopback listeners"
    );
    let token = options
        .token_file
        .map(|path| -> Result<[u8; 32]> {
            let token = fs::read_to_string(path)?;
            let token = token.trim_end_matches(['\r', '\n']);
            ensure!(
                !token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic()),
                "invalid bearer token file"
            );
            Ok(Sha256::digest(token).into())
        })
        .transpose()?;
    let root = options.repos_root.canonicalize()?;
    ensure!(root.is_dir(), "repository root must be a directory");
    fs::create_dir_all(&options.cache_dir)?;
    let count = options.threads.get();
    ensure!(count <= 256, "threads must be between 1 and 256");
    let cache_bytes = options
        .redb_cache_mb
        .get()
        .checked_mul(MIB)
        .context("redb cache size overflow")?;
    let disk_bytes = options
        .max_disk_cache_mb
        .get()
        .checked_mul(MIB)
        .context("disk cache size overflow")?;
    let index = Arc::new(Index::new(
        root,
        DiskCache::open(options.cache_dir.canonicalize()?, disk_bytes as u64)?,
        cache_bytes,
        options.max_repos,
        options.max_concurrent_indexes,
    ));
    let listener = TcpListener::bind(options.listen)?;
    let (send, receive) = mpsc::sync_channel(count);
    let receive = Arc::new(parking_lot::Mutex::new(receive));
    for n in 0..count {
        let (receive, index) = (Arc::clone(&receive), Arc::clone(&index));
        std::thread::Builder::new()
            .name(format!("bare-http-{n}"))
            .spawn(move || {
                loop {
                    let next = receive.lock().recv();
                    let Ok(mut socket) = next else { break };
                    if handle(&mut socket, &index, token.as_ref()).is_ok() {
                        let _ = socket.shutdown(Shutdown::Write);
                    }
                }
            })?;
    }
    println!("Listening on {}", listener.local_addr()?);
    for socket in listener.incoming() {
        let mut socket = socket?;
        match send.try_send(socket) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(returned)) => {
                socket = returned;
                let _ = socket.set_nonblocking(true);
                let _ = respond(
                    &mut socket,
                    "503 Service Unavailable",
                    json!({"error": "server busy"}),
                );
            }
            Err(mpsc::TrySendError::Disconnected(_)) => anyhow::bail!("HTTP workers unavailable"),
        }
    }
    Ok(())
}

fn read(socket: &mut TcpStream, bytes: &mut [u8], start: Instant) -> std::io::Result<usize> {
    let remaining = TIMEOUT.saturating_sub(start.elapsed());
    if remaining.is_zero() {
        return Err(std::io::ErrorKind::TimedOut.into());
    }
    socket.set_read_timeout(Some(remaining))?;
    socket.read(bytes)
}

fn handle(socket: &mut TcpStream, index: &Index, token: Option<&[u8; 32]>) -> Result<()> {
    socket.set_write_timeout(Some(TIMEOUT))?;
    let start = Instant::now();
    let mut bytes = Vec::with_capacity(4096);
    let mut chunk = [0; 4096];
    let (end, method, path, length) = loop {
        let mut headers = [httparse::EMPTY_HEADER; 64];
        let mut request = httparse::Request::new(&mut headers);
        match request.parse(&bytes) {
            Ok(httparse::Status::Complete(end)) if end <= HEAD_LIMIT => {
                let path = request.path.unwrap_or("");
                let method = request.method.unwrap_or("");
                if path.starts_with("/v1/")
                    && let Some(expected) = token
                {
                    let candidate = single_header(request.headers, "authorization")
                        .flatten()
                        .and_then(|value| value.strip_prefix(b"Bearer "));
                    if !candidate.is_some_and(|candidate| {
                        bool::from(Sha256::digest(candidate).as_slice().ct_eq(expected))
                    }) {
                        return error(socket, "401 Unauthorized", "invalid bearer token");
                    }
                }
                let length =
                    single_header(request.headers, "content-length").and_then(
                        |value| match value {
                            Some(value)
                                if !value.is_empty() && value.iter().all(u8::is_ascii_digit) =>
                            {
                                std::str::from_utf8(value).ok()?.parse::<usize>().ok()
                            }
                            None => Some(0),
                            _ => None,
                        },
                    );
                let Some(length) = length.filter(|_| {
                    matches!(
                        single_header(request.headers, "transfer-encoding"),
                        Some(None)
                    )
                }) else {
                    return error(socket, "400 Bad Request", "invalid request framing");
                };
                break (end, method.to_owned(), path.to_owned(), length);
            }
            Ok(httparse::Status::Partial) if bytes.len() < HEAD_LIMIT => {}
            _ => return error(socket, "400 Bad Request", "invalid request headers"),
        }
        let size = read(socket, &mut chunk, start)?;
        if size == 0 {
            return Ok(());
        }
        bytes.extend_from_slice(&chunk[..size]);
    };
    if method == "GET" && path == "/healthz" {
        return respond(socket, "200 OK", json!({"status": "ok"}));
    }
    if method != "POST"
        || !matches!(
            path.as_str(),
            "/v1/index-ref" | "/v1/impact" | "/v1/hunk-symbols" | "/v1/ingest-scip"
        )
    {
        return error(socket, "404 Not Found", "unknown endpoint");
    }
    let limit = if path == "/v1/ingest-scip" {
        32 * MIB
    } else {
        MIB
    };
    if length > limit {
        return error(
            socket,
            "413 Payload Too Large",
            "request body exceeds limit",
        );
    }
    bytes.truncate(end + length);
    while bytes.len() < end + length {
        let size = chunk.len().min(end + length - bytes.len());
        let size = read(socket, &mut chunk[..size], start)?;
        if size == 0 {
            return error(socket, "400 Bad Request", "incomplete request body");
        }
        bytes.extend_from_slice(&chunk[..size]);
    }
    match dispatch(index, &path, &bytes[end..]) {
        Ok(value) => respond(socket, "200 OK", value),
        Err(error_detail) => {
            eprintln!("serve-bare {path}: {error_detail:#}");
            error(socket, "400 Bad Request", "request could not be processed")
        }
    }
}

fn single_header<'a>(headers: &[httparse::Header<'a>], name: &str) -> Option<Option<&'a [u8]>> {
    let mut matching = headers
        .iter()
        .filter(|header| header.name.eq_ignore_ascii_case(name));
    let first = matching.next().map(|header| header.value);
    matching.next().is_none().then_some(first)
}

fn error(socket: &mut TcpStream, status: &str, message: &str) -> Result<()> {
    respond(socket, status, json!({"error": message}))
}

fn respond(socket: &mut TcpStream, status: &str, value: Value) -> Result<()> {
    let body = serde_json::to_vec(&value)?;
    write!(
        socket,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    socket.write_all(&body)?;
    Ok(())
}

fn dispatch(index: &Index, path: &str, body: &[u8]) -> Result<Value> {
    let start = Instant::now();
    match path {
        "/v1/index-ref" => {
            let request: Commit = serde_json::from_slice(body)?;
            let repo = index.open(&request.repo)?;
            let snapshot = index.snapshot(&request.repo.repo_id, &repo, &request.commit_oid)?;
            Ok(
                json!({"repo_id": request.repo.repo_id, "commit_oid": request.commit_oid,
                "nodes": snapshot.nodes().len(), "edges": snapshot.fwd_edges().len(),
                "files_indexed": snapshot.files().len(), "parse_ms": millis(start)}),
            )
        }
        "/v1/impact" => {
            let request: Impact = serde_json::from_slice(body)?;
            bare_index::validate_oid(&request.base_oid)?;
            bare_index::validate_oid(&request.head_oid)?;
            ensure!(
                request.changed_files.len() <= 4096,
                "too many changed files"
            );
            let repo = index.open(&request.repo)?;
            let mut response = bare_index::impact(
                index,
                &request.repo.repo_id,
                &repo,
                &request.base_oid,
                &request.head_oid,
                &request.changed_files,
            )?;
            response["repo_id"] = json!(request.repo.repo_id);
            response["head_oid"] = json!(request.head_oid);
            response["elapsed_ms"] = json!(millis(start));
            Ok(response)
        }
        "/v1/hunk-symbols" => {
            let request: Hunks = serde_json::from_slice(body)?;
            ensure!(request.hunks.len() <= 512, "too many hunks");
            let repo = index.open(&request.commit.repo)?;
            let mappings = bare_index::hunk_symbols(
                &repo,
                &request.commit.commit_oid,
                &request.file_path,
                &request.hunks,
            )?;
            Ok(
                json!({"repo_id": request.commit.repo.repo_id, "commit_oid": request.commit.commit_oid,
                "file_path": request.file_path, "mappings": mappings}),
            )
        }
        "/v1/ingest-scip" => {
            let request: Scip = serde_json::from_slice(body)?;
            bare_index::validate_id(&request.repo_id)?;
            bare_index::validate_oid(&request.commit_oid)?;
            let bytes = STANDARD.decode(request.scip_base64)?;
            let (documents, symbols) = crate::scip::bare_counts(&bytes)?;
            index.persist_scip(&request.repo_id, &request.commit_oid, &bytes)?;
            Ok(
                json!({"repo_id": request.repo_id, "commit_oid": request.commit_oid, "documents": documents, "symbols": symbols}),
            )
        }
        _ => unreachable!(),
    }
}

fn millis(start: Instant) -> u64 {
    start.elapsed().as_millis() as u64
}
