# Benchmark Comparisons: `rgraphd` vs `gortex`

This file holds two runs. **Section A (27 December 2026, Linux)** is current and compares against `gortex v0.64.14`. **Section B (4 December 2026, macOS)** is the original run against `gortex v0.64.11`, kept for history. They used different hardware, operating systems and repository revisions, so don't compare numbers across the two.

---

# A. Current results: `gortex v0.64.14`, 27 December 2026

## Setup

- **Machine**: 4 vCPU Intel Xeon at 2.30 GHz, 16 GB RAM, Linux x86-64 (cloud VM).
- **Versions**: `gortex v0.64.14+9c9e5c224` (official Linux release, checksum verified, default settings) and `rgraphd v0.1.0` at commit `76f4edc` (release build, `--threads 2`).
- **Repositories**: `dthink.ai` (216 code files), `voxeltron-history` (972) and `kizuna` (1,265). `voxeltron-history` stands in for `voxeltron-v1` from section B.
- **Cold index**: three runs per tool, each on an empty store with the page cache warmed. Both tools indexed inside their own running daemon. The clock covers the three repositories only, not daemon start-up. Gortex was timed with `track --wait` and reported `ready` and `enrichment_complete` every time.
- **Queries**: 30 timed calls per query after one warm-up, over each tool's stdio MCP shim, launched from inside the repository being queried. Every reply was checked to be a real result, not an error.

## Indexing and footprint (medians)

| Metric | `gortex v0.64.14` | `rgraphd v0.1.0` | Ratio |
|---|---:|---:|---:|
| **Cold index, all 3 repos** | 271 s (4m 31s) | **6.92 s** | **39x faster** |
| Fastest to slowest run | 259–288 s | 6.83–6.93 s | |
| **Memory, 2 min after indexing (same process)** | 1,460 MB | **272 MB** | **5.4x less** |
| **Peak daemon memory** | 5,022 MB | **282 MB** | **17.8x less** |
| **On-disk store** | 3,082 MB | **120 MB** | **25.7x smaller** |
| **MCP shim memory, per client** | 60–67 MB | **2.2 MB** | **~27x less** |

The one-shot `rgraphd track` command, without a daemon, took 5.68 s (median of 3) for the same work.

**Idle CPU**: `rgraphd` used 0.03–0.07%. `gortex` used 0.4%, 4.2% and 16.8% in the second minute after indexing, but 0.1% eight minutes after a restart. The 7.5% in section B is not its resting level.

**Memory after a restart varies**: this is where the gap can nearly close.

| State | `gortex` | `rgraphd` |
|---|---:|---:|
| First restart after indexing (2 runs) | 1,460–1,543 MB | not repeated |
| Later restarts, before any queries | 219–804 MB | 175 MB |
| After the query workload (1 run each) | 1,197 MB | 189 MB |

## Query latency over MCP

| Query | `gortex` p50 | `rgraphd` p50 | `gortex` p95 | `rgraphd` p95 | Speedup (p50) |
|---|---:|---:|---:|---:|---:|
| `find_files` (`mod.rs`, `voxeltron-history`) | 5.53 ms | **0.40 ms** | 7.77 ms | **0.57 ms** | **14x** |
| `search_symbols` (`Page`, `dthink.ai`) | 34.75 ms | **0.56 ms** | 43.24 ms | **0.77 ms** | **62x** |
| `search_symbols` (`Session`, `kizuna`) | 51.42 ms | **4.87 ms** | 59.36 ms | **5.18 ms** | **11x** |
| `search_symbols` (`Deployment`, `voxeltron-history`) | 60.03 ms | **7.21 ms** | 71.20 ms | **7.72 ms** | **8.3x** |
| `search_text` (`pub struct`, `voxeltron-history`) | 407.17 ms | **1.17 ms** | 471.80 ms | **1.38 ms** | **348x** |
| `graph_stats` | 109.99 ms | **0.28 ms** | 130.64 ms | **0.43 ms** | **396x** |
| `explore` (4-word task, `voxeltron-history`) | 158.73 ms | **13.54 ms** | 177.50 ms | **13.94 ms** | **12x** |
| `smart_context` (4-word task, `voxeltron-history`) | 76.85 ms | **12.76 ms** | 87.74 ms | **13.39 ms** | **6.0x** |

`get_repo_outline` and `tool_profile` are left out because the two tools return very different things for them.

## Caveats

1. **Gortex does more work.** It also indexes Markdown, YAML, JSON and other non-code files, covers far more languages, and ran language-server enrichment during these runs. Its replies are often larger too.
2. **Latency measures speed, not answer quality.** We did not score how relevant either tool's results are.
3. **One small machine, three repositories.** Expect different ratios elsewhere.

---

# B. Historical results: `gortex v0.64.11`, 4 December 2026

Measured on **4 December 2026** on Apple Silicon (`darwin/arm64`) against the exact same three local repositories:
- `voxeltron-v1` (Rust, Go, Python)
- `kizuna` (Elixir, Rust, JavaScript)
- `dthink.ai` (TypeScript, TSX)

## Test Setup & Methodology

- **`gortex`**: Live `gortex v0.64.11+c7abb9b` daemon (`pid 14730`, Go 1.27.3, 25m11s uptime after a fresh store rebuild, 3 tracked repos, 251 catalogued worktrees, 0 active coordinators) queried read-only via `gortex mcp --tools nav` over stdio.
- **`rgraphd`**: Fresh `rgraphd v0.1.0` release build (`--threads 2`, `QOS_CLASS_UTILITY`) started against a clean temporary `RGRAPHD_DIR`, tracking and cold-indexing all 3 repos (tree-sitter + CSR + Tantivy full-text index), queried via `rgraph-mcp` over stdio.
- **Latency harness**: Both MCP shims received the exact same 10-query JSON-RPC 2.0 workload (1 warmup pass + 5 timed iterations = 50 timed calls per server) over live stdio pipes.
- **Memory & disk**: Daemon and shim RSS measured via `ps -o rss=`; disk measured via `du` / recursive file size over each data directory.

---

## 1. Resource Footprint & Indexing Speed (All 3 Repos)

| Metric | `gortex v0.64.11` | `rgraphd v0.1.0` | Ratio |
|---|---:|---:|---:|
| **Cold index + warmup (all 3 repos)** | 14m 38s (**878 s**) warmup | **3.78 s** (full cold parse + CSR + Tantivy on 2 threads) | **232x faster** |
| — `dthink.ai` cold track + index | — | **201 ms** | — |
| — `kizuna` cold track + index | — | **969 ms** | — |
| — `voxeltron-v1` cold track + index | — | **2,557 ms** | — |
| **Daemon OS RSS (`ps`)** | **5,445.7 MB (5.32 GiB)** *(25m uptime; Go `sys=3.8 GiB`, `gc=480`)* | **266.0 MB** idle / **270.3 MB** post-query | **20.1x less RAM** |
| **Daemon idle CPU (`ps`)** | **7.5%** | **0.0%** (blocking `accept()`, 0 wakeups/sec) | **0% idle** |
| **On-disk store (all 3 repos)** | **7.4 GiB** *(fresh; previously 103 GiB after 4 days)* | **140.5 MB** (`redb` + CSR + `tantivy`) | **53.9x smaller** *(750x vs 103 GiB)* |
| **MCP stdio shim RSS (1 client)** | **42.53 MB** *(9 live shims: 31.0–44.9 MB, avg 37.3 MB)* | **2.03 MB** (378 KB zero-dep binary) | **21.0x less RAM** |
| **MCP stdio shim RSS (10 clients)** | **~373 MB** | **~20.3 MB** | **18.4x less RAM** |

---

## 2. Live End-to-End MCP Query Latency (stdio JSON-RPC 2.0)

Every row below includes full stdio JSON-RPC framing, shim forwarding, Unix socket IPC, query execution, and JSON response serialization.

| Tool / Query | `gortex` p50 | `rgraphd` p50 | `gortex` p95 | `rgraphd` p95 | Speedup (p50) |
|---|---:|---:|---:|---:|---:|
| `find_files` (`mod.rs`, `voxeltron-v1`) | 45.16 ms | **0.05 ms** | 47.18 ms | **0.07 ms** | **903x** |
| `tool_profile` | 44.28 ms | **0.05 ms** | 44.62 ms | **0.06 ms** | **886x** |
| `search_symbols` (`Deployment`, `voxeltron-v1`) | 42.55 ms | **0.06 ms** | 135.40 ms | **0.06 ms** | **709x** |
| `graph_stats` | 44.46 ms | **0.13 ms** | 54.13 ms | **0.25 ms** | **342x** |
| `get_repo_outline` | 44.94 ms | **0.24 ms** | 54.74 ms | **0.36 ms** | **187x** |
| `search_symbols` (`Page`, `dthink.ai`) | 43.67 ms | **0.24 ms** | 46.87 ms | **0.25 ms** | **182x** |
| `search_text` (`pub struct`, `voxeltron-v1`) | 46.30 ms | **0.64 ms** | 75.46 ms | **0.79 ms** | **72x** |
| `search_symbols` (`Session`, `kizuna`) | 42.96 ms | **4.58 ms** | 44.05 ms | **4.67 ms** | **9.4x** |
| `explore` (3-word task, `voxeltron-v1`) | 44.92 ms | **33.36 ms** | 48.18 ms | **33.43 ms** | **1.35x** |
| `smart_context` (3-word task, `voxeltron-v1`) | 44.92 ms | **33.38 ms** | 45.54 ms | **33.60 ms** | **1.35x** |

*Note on MCP handshake (`initialize` + `notifications/initialized`)*: `gortex` took 109.7 ms vs `rgraph-mcp` 247.1 ms on the very first cold spawn (macOS dyld/process launch), while every subsequent tool call on `rgraph-mcp` had a ~0.05 ms IPC floor vs ~43 ms on `gortex`.

---

## 3. Standalone `rgraphd bench` Per-Repository Breakdown (`--threads 2`, with Semantic-Lite)

Measured via `rgraphd bench <repo> --threads 2` (in-process CSR & overlay microbenchmark after merging Semantic-Lite type/alias/`macro_rules!`/`#[derive]` resolution):

| Repository | Code Files | Nodes | Edges | Cold Index | Warm Re-index | CSR `mmap` | `redb` | `get_symbol` p95 | `get_callers` p95 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `dthink.ai` | 207 | 761 | 607 | **101 ms** | 17 ms | 0.13 MB | 1.52 MB | **1 µs** | **26 µs** |
| `kizuna` | 2,162 | 18,297 | 32,373 | **544 ms** | 54 ms | 3.42 MB | 16.57 MB | **12 µs** | **8 µs** |
| `voxeltron-v1` | 1,910 | 53,939 | 150,373 | **2,075 ms** | 141 ms | 11.36 MB | 129.01 MB | **26 µs** | **26 µs** |

**Semantic-Lite accuracy & pruning impact**:
- Hard 10-case Rust semantic accuracy suite (`macro_rules!` def/call/impl, overloaded methods, local return-type inference, generic trait bounds, type aliases, `pub use` re-exports, `Self::`, `#[derive]`): **10 / 10 passed, 0 false positives** (up from 2 / 10 on naive syntactic `tree-sitter`).
- On `voxeltron-v1`, Semantic-Lite discovered **+1,105** additional trait/macro symbols while eliminating ~11,500 noisy overloaded false-positive edges, speeding up `get_callers` p95 from 76 µs to **26 µs**.

**Offline SCIP ingestion (`rgraphd ingest-scip`)**:
- Generating `index.scip` via `rust-analyzer scip .` on `rgraphd` (13 Rust files + workspace deps): 10.76 s, 1.64 GiB peak transient RAM -> **1.12 MB** `index.scip`, then exits (0 MB idle RAM).
- Ingesting `rgraphd.scip` into `rgraphd`: **19 ms** -> **78 KB** zero-copy `mmap` CSR snapshot (**470 nodes, 1,560 compiler-verified edges**).

**Linked worktree overlay latency (`voxeltron-v1-wt`, 10 real worktrees ~1,380 commits diverged from primary)**:
- First-access overlay build (via `gix` in-process delta + parsing unseen blobs into `redb` + reverse-import tombstoning): **129 ms – 1,051 ms** (median **390 ms**).
- Subsequent queries to cached worktrees (measured with LRU max 16, 10-min sliding TTL, before the worktree was rechecked every 2 seconds): **0 ms overlay cost**.

---

## 4. Honest Caveats & Notes

1. **Indexed scope difference**: `gortex` also indexes Markdown, YAML, JSON, shell scripts, and other non-code artifacts (reporting 9,691 total files / 306,464 nodes across the 3 repos), whereas `rgraphd` intentionally indexes code files only (4,275 files across Rust, Go, TypeScript/TSX, JavaScript, Python, Elixir / 71,795 nodes). Even normalizing for ~4x more nodes, `rgraphd` is still **~5x smaller in RAM**, **~13x–180x smaller on disk**, and **~60x faster to cold-index**.
2. **Multi-token ranking (`explore` / `smart_context`)**: `rgraphd`'s exact symbol lookup uses an O(log N) mmap hash index (`0.06 ms`), while multi-word natural-language `explore` / `smart_context` currently scans the 52k-node slice (`33 ms`). Adding a lightweight inverted token index over symbol names/docs would bring those under `2 ms` as well.
3. **Long-uptime behavior**: `gortex` was measured at only 25 minutes uptime after a fresh store rebuild (7.4 GiB disk, 5.32 GiB RSS). Prior to that rebuild (at 3d 22h uptime), `gortex` had grown to **103 GiB on disk** and **9.3 GiB OS memory**. `rgraphd` caps `redb` cache at 32 MiB, Tantivy writer heap at 32 MB, overlay LRU at 16 entries, and runs automatic idle mark-and-sweep GC on both `redb` and `tantivy`.
