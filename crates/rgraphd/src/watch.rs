//! Native filesystem watcher with 500 ms debounce and storm backoff (>200 paths/s -> 5 s coalesce).
//! Zero periodic polling: 0.0% CPU when idle.

use crate::types::{Lang, is_ignored_path};
use anyhow::Result;
use notify::{Config, Event, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

const DEBOUNCE_MS: u64 = 500;
const STORM_THRESHOLD_PATHS_PER_SEC: usize = 200;
const STORM_BACKOFF_MS: u64 = 5_000;

pub struct RepoWatcher {
    _watcher: RecommendedWatcher,
}

impl RepoWatcher {
    /// Start watching `repo_root` with the native watcher and send coalesced dirty path sets.
    pub fn start(
        repo_name: String,
        repo_root: PathBuf,
        writer_tx: Sender<(String, HashSet<PathBuf>)>,
    ) -> Result<Self> {
        let (raw_tx, raw_rx) = mpsc::channel::<PathBuf>();
        let root_for_cb = repo_root.clone();

        let mut watcher = RecommendedWatcher::new(
            move |res: notify::Result<Event>| {
                if let Ok(ev) = res {
                    for p in ev.paths {
                        if should_watch_path(&root_for_cb, &p) {
                            let _ = raw_tx.send(p);
                        }
                    }
                }
            },
            Config::default(),
        )?;

        watcher.watch(&repo_root, RecursiveMode::Recursive)?;

        thread::Builder::new()
            .name(format!("rgraphd-coalesce-{repo_name}"))
            .spawn(move || {
                coalesce_loop(&repo_name, raw_rx, writer_tx);
            })?;

        Ok(Self { _watcher: watcher })
    }
}

fn should_watch_path(repo_root: &Path, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(repo_root) else {
        return false;
    };
    let rel_str = rel.to_string_lossy();
    if is_ignored_path(&rel_str) {
        return false;
    }
    Lang::from_path(rel).is_some()
}

fn coalesce_loop(
    repo_name: &str,
    raw_rx: mpsc::Receiver<PathBuf>,
    writer_tx: Sender<(String, HashSet<PathBuf>)>,
) {
    let mut dirty: HashSet<PathBuf> = HashSet::new();
    let mut window_start = Instant::now();
    let mut window_events = 0usize;

    loop {
        if dirty.is_empty() {
            match raw_rx.recv() {
                Ok(p) => {
                    dirty.insert(p);
                    window_start = Instant::now();
                    window_events = 1;
                }
                Err(_) => return,
            }
        }

        let elapsed_secs = window_start.elapsed().as_secs_f64().max(0.05);
        let rate = (window_events as f64 / elapsed_secs) as usize;
        let wait = if rate > STORM_THRESHOLD_PATHS_PER_SEC {
            Duration::from_millis(STORM_BACKOFF_MS)
        } else {
            Duration::from_millis(DEBOUNCE_MS)
        };

        match raw_rx.recv_timeout(wait) {
            Ok(p) => {
                dirty.insert(p);
                window_events += 1;
                // Cap storm coalescing at 5 seconds total so updates still flush.
                if window_start.elapsed() >= Duration::from_millis(STORM_BACKOFF_MS) {
                    let batch = std::mem::take(&mut dirty);
                    let _ = writer_tx.send((repo_name.to_string(), batch));
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if !dirty.is_empty() {
                    let batch = std::mem::take(&mut dirty);
                    let _ = writer_tx.send((repo_name.to_string(), batch));
                }
            }
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}
