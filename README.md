# rgraphd

**`rgraphd`** is a fast, lightweight, content-addressed code graph daemon and drop-in MCP server written in pure Rust. It gives AI coding agents instant structural navigation (`get_callers`, `find_usages`, `find_implementations`, `smart_context`, `explore`, `search_text`, and 15 more tools) across large multi-language repositories and **hundreds of concurrent Git worktrees** — without burning CPU, bloating disk, or stalling under load.

For autonomous agent installation and MCP wiring, see [AGENT_SETUP.md](AGENT_SETUP.md). For full head-to-head benchmark numbers against `gortex`, see [BENCHMARKS.md](BENCHMARKS.md).

---

## What It Does

`rgraphd` indexes source repositories into a compact, zero-copy **Compressed Sparse Row (CSR)** code graph and a **content-addressed full-text index**, then serves all **21 `gortex --tools nav` MCP tools** over a local Unix domain socket paired with a **378 KB zero-dependency stdio shim (`rgraph-mcp`)**.

- **Supported languages** (pure-Rust static `tree-sitter`, zero CGO): Rust, Go, TypeScript, TSX, JavaScript, Python, Elixir.
- **Multi-worktree native**: Parses every unique Git blob **once** across 200+ worktrees. Linked worktrees are served as tiny in-memory overlays (<4 KB manifests) over a shared base graph — never full row copies.
- **Zero idle overhead**: Blocking Unix socket `accept()`, macOS FSEvents with storm coalescing, and **zero periodic `git status` polling** (0.00% idle CPU).
- **Drop-in MCP surface**: Full 21-tool compatibility for Claude Code, Codex, Antigravity, and Cursor, plus auto-start on first MCP call.

---

## Architecture

### System Overview

```mermaid
flowchart LR
    subgraph Clients["AI Agents (10+ concurrent)"]
        A1["Claude Code / Codex / Cursor"] --> S1["rgraph-mcp (~2 MB RSS)"]
        A2["Antigravity / Subagents"] --> S2["rgraph-mcp (~2 MB RSS)"]
    end

    S1 -- "Unix Domain Socket (JSON-RPC 2.0)" --> Q
    S2 -- "Unix Domain Socket (JSON-RPC 2.0)" --> Q

    subgraph Daemon["rgraphd Daemon"]
        Q["Query Threads (lock-free)"]
        W["Single Writer Actor + 60s Idle GC"]
        P["Rayon Parse Pool (2 threads, QOS_CLASS_UTILITY)"]
        F["macOS FSEvents (1 stream/repo)"] --> C["Coalescer (500ms / 5s storm backoff)"] --> W
        W --> P
    end

    subgraph Storage["On-Disk & Zero-Copy Storage (~/.cache/rgraphd)"]
        CSR["Immutable mmap CSR Snapshots (8-byte packed edges)"]
        REDB["redb Blob Store (32 MiB cache cap, BlobHash -> FileFacts)"]
        TANT["Content-Addressed Tantivy Index (RoaringBitmap filtered)"]
    end

    Q --> CSR
    Q --> REDB
    Q --> TANT
    W -- "atomic .tmp -> fsync -> rename + unlink old" --> CSR
    W --> REDB
    W --> TANT
```

### Multi-Worktree Two-Tier Resolution (No Row Explosion)

Traditional code graph daemons copy graph rows per worktree generation, causing unbounded disk growth when dozens or hundreds of agent worktrees are active. `rgraphd` separates **content-addressed facts** from **per-worktree overlays**:

```mermaid
flowchart TD
    Base["Shared Base CSR Snapshot (mmap, anchored at primary HEAD)"]
    Blobs["redb Content-Addressed Store (20-byte Git Blob SHA-1 -> FileFacts)"]

    WT1["Worktree W1 (20 changed files)"]
    WT2["Worktree W2 (5 changed files)"]
    WTN["Worktree W208 (idle — 0 bytes RAM)"]

    WT1 -- "gix in-process delta (<50ms)" --> RevIdx["Base Reverse Symbol-Import Index"]
    RevIdx -- "Tombstone affected FileIds (RoaringBitmap)" --> Ov1["In-Memory OverlayGraph (LRU max 16, 10m TTL)"]
    Base --> Ov1
    Blobs -- "Parse only unseen blobs once" --> Ov1

    WT2 -. "Lazy on first query" .-> Ov2["In-Memory OverlayGraph"]
    WTN -. "Never loaded until queried" .-> Base
```

1. **Base graph**: Stored as an immutable `mmap` CSR file with `u32` interned strings, `8`-byte packed edges `(target: u32, kind_and_line: u32)`, and embedded sorted hash indexes for O(log N) symbol/path lookup and reverse symbol-import invalidation.
2. **Worktree query**: On the first query targeting worktree `W`, `gix` computes `W`'s delta in-process (zero `git` subprocesses). Only unseen blobs are parsed and cached in `redb`. If an edited file changes its exported symbols, the reverse-import index tombstones importing base files and resolves only the affected slice into a small LRU-cached `OverlayGraph`.
3. **Text search**: A single `tantivy` index stores each unique blob once; queries filter hits against the worktree's `RoaringBitmap` of active blobs.

---

## Real-World Benchmarks

Measured on Apple Silicon (`--threads 2`, release build) against real production repositories:

| Repository | Files | Nodes | Edges | Cold Index (2 threads) | Warm Re-index | CSR `mmap` | `redb` | `get_symbol` p95 | `get_callers` p95 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `dthink.ai` (TS/TSX) | 207 | 761 | 607 | **148 ms** | 16 ms | 0.13 MB | 1.52 MB | **3 µs** | **25 µs** |
| `kizuna` (Elixir/Rust/JS) | 2,162 | 18,200 | 35,307 | **1.24 s** | 50 ms | 3.44 MB | 16.57 MB | **14 µs** | **43 µs** |
| `voxeltron-v1` (Rust/Go/Py) | 1,906 | 52,834 | 161,901 | **1.72 s** | 123 ms | 11.38 MB | 129.01 MB | **24 µs** | **76 µs** |

### `rgraphd` vs `gortex` (Measured on the Same Workload)

| Metric | `gortex` (Go + CGO + SQLite) | `rgraphd` (Pure Rust + `mmap` CSR + `redb`) |
|---|---|---|
| Cold index (`voxeltron-v1`) | Up to 1,660 s resolve passes | **1.72 s** on 2 threads |
| Disk store (3 repos + 200+ worktrees) | 103 GiB (per-generation row copies) | **~158 MB** (content-addressed blobs) |
| Idle CPU | 15–82% warmup; runaway spikes + 15s `git status` polling | **0.00%** (blocking `accept()`, zero polling) |
| Indexing CPU cap | Uncapped (`GOMAXPROCS=18`) | Hard cap: **2 threads** (`QOS_CLASS_UTILITY`) |
| MCP shim RSS (per client) | 33–40 MB (~370 MB for 10 agents) | **~2 MB** (378 KB binary, ~20 MB for 10 agents) |
| Symbol / caller query p95 | Multi-second / 59 s timeouts under load | **<0.1 ms** (lock-free `mmap` reads) |
| Shutdown | Up to 2 min WAL drain + force kill | **Instant** (no SQLite WAL) |

---

## How `rgraphd` Stacks Up Against Competitors

| Capability | `rgraphd` | `gortex` | `rust-analyzer` / LSP / SCIP | `ripgrep` + `fd` + `ast-grep` | Sourcegraph / Zoekt |
|---|---|---|---|---|---|
| **Architecture** | Local Rust daemon + `mmap` CSR + `redb` + `tantivy` | Local Go daemon + CGO tree-sitter + SQLite | Full language compiler frontend | Stateless CLI tools | Client-server / hosted search & SCIP |
| **Multi-worktree (100+)** | Native (blob-deduped overlays, <4 KB manifests) | Struggles (layer row copies, coordinator polling) | Poor (1 heavy server/workspace, GBs each) | Stateless (no cross-worktree sharing) | Branch-indexed (server-side) |
| **Cold index speed** | **Seconds** (1.7 s for ~2k files on 2 cores) | Minutes | Tens of seconds to minutes per workspace | None (scans on demand) | Minutes (background) |
| **Idle CPU & RAM** | **0% CPU**, low RAM, 2 MB MCP shims | High RAM/disk drift over uptime | Hundreds of MB to multi-GB per workspace | **0%** (no daemon) | Dedicated server resources |
| **Callers / graph fidelity** | Fast syntactic (`tree-sitter` + import scope) | Syntactic (`tree-sitter`) + contract analysis | **Exact** (type-checked, macro-expanded) | Text / AST pattern only (no call graph) | Exact (with SCIP) or search-based |
| **Semantic / vector search** | No (intentional non-goal) | Optional embeddings | No | No | Optional |
| **Setup friction** | Single binary + auto-starting MCP shim | Daemon + YAML config + env tuning | Per-language toolchain + LSP bridge | Zero setup | Infrastructure / Docker |

---

## Why `rgraphd` Is Better

1. **Built for multi-agent worktree workflows**: When 10–200 agents work in parallel Git worktrees, `rgraphd` parses every shared file once by Git blob SHA-1 and serves worktrees via tiny tombstoned overlays instead of duplicating graph tables.
2. **Predictable, bounded resource ceiling**: `QOS_CLASS_UTILITY` 2-thread parse cap, 32 MiB `redb` page cache cap, 32 MB `tantivy` writer heap, 16-entry LRU overlay cap, and automatic idle mark-and-sweep GC for both `redb` and `tantivy`.
3. **Zero lock contention on reads**: Queries read immutable `mmap` CSR slices directly in memory. Background re-indexing writes to a `.tmp` file, `fsync`s, atomically swaps the `Arc<GraphSnapshot>`, and `unlink`s the old snapshot immediately.
4. **Pure Rust, zero CGO, zero `git` subprocesses**: `tree-sitter` compiles statically into `rgraphd`, and `gix` reads `.git/objects`, trees, and index stats directly in-process.
5. **Tiny MCP footprint**: `rgraph-mcp` has **zero external dependencies** (378 KB binary, ~2 MB RSS), so running 20 agent sessions costs ~40 MB total instead of ~800 MB.
6. **Crash-safe and migration-free**: Copy-on-write `redb` + atomic CSR renames survive `kill -9`. Schema mismatches trigger a clean ~2-second rebuild instead of fragile in-place migrations.

---

## When You Should Use Other Projects Instead

`rgraphd` makes deliberate engineering trade-offs. You should choose another tool when:

- **You need 100% type-checked accuracy or macro expansion -> use `rust-analyzer` / LSP / SCIP**: Like `gortex`, `rgraphd` uses syntactic `tree-sitter` resolution. It cannot expand Rust `macro_rules!`, proc macros, or resolve complex generic/trait dynamic dispatch with compiler-level certainty. If exact refactoring or type inference on a single workspace is your top priority, an LSP or SCIP index is strictly more accurate.
- **You want natural-language semantic / vector search -> use `gortex` (with embeddings) or a vector code search tool**: `rgraphd` explicitly omits embedding models and vector databases to keep RAM, CPU, and complexity tiny.
- **You rarely need call graphs and work on a single small repo -> use `ripgrep` + `fd` + `ast-grep`**: If simple text/AST search is enough and you don't want any background daemon or index on disk, stateless CLI tools have zero operational overhead.
- **You need a broader set of languages out of the box -> use `gortex` or `universal-ctags`**: `rgraphd` currently ships with Rust, Go, TypeScript/TSX, JavaScript, Python, and Elixir extractors. Adding another `tree-sitter` grammar is straightforward, but not pre-bundled for every niche language.
- **You need hosted, cross-organization search across thousands of repositories -> use Sourcegraph / Zoekt**: `rgraphd` is designed as a fast local per-developer / per-agent daemon, not a multi-tenant web service.

---

## Quick Start

```bash
# Build release binaries
RUSTC_WRAPPER="" cargo build --release --workspace

# Optional: install to ~/.local/bin
cp target/release/rgraphd target/release/rgraph-mcp ~/.local/bin/

# Track and index a repository (resolves worktrees to primary checkout automatically)
rgraphd track ~/Projects/voxeltron-v1 --threads 2

# Start the daemon (or let rgraph-mcp auto-start it on first MCP call)
rgraphd daemon --threads 2

# Check status and resource telemetry (RSS, disk, dedup ratio, cache hit rate)
rgraphd status

# Run any of the 21 MCP tools from the CLI
rgraphd query search_symbols '{"query": "QueryEngine"}'

# Benchmark indexing, query latency, and linked worktree overlays
rgraphd bench ~/Projects/voxeltron-v1 --worktrees ~/Projects/voxeltron-v1-wt --threads 2
```

### MCP Client Configuration

Point any MCP client to `rgraph-mcp` over stdio:

```json
{
  "mcpServers": {
    "rgraphd": {
      "command": "/path/to/.local/bin/rgraph-mcp"
    }
  }
}
```

### Supported 21 MCP Tools

- **Navigation & Graph (10)**: `explore`, `smart_context`, `get_symbol`, `get_symbol_source`, `get_callers`, `get_call_chain`, `find_usages`, `find_implementations`, `find_overrides`, `get_editing_context`
- **Search & Files (8)**: `search_symbols`, `search_text`, `find_files`, `get_file_summary`, `get_repo_outline`, `get_dependencies`, `get_dependents`, `read_file`
- **Meta & Telemetry (3)**: `graph_stats`, `tool_profile`, `tools_search`
