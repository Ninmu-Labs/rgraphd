# rgraphd

**`rgraphd`** is a fast, lightweight, content-addressed code graph daemon and drop-in MCP server written in pure Rust. It gives AI coding agents instant structural navigation (`get_callers`, `find_usages`, `find_implementations`, `smart_context`, `explore`, `search_text`, and 15 more tools) across large multi-language repositories and **hundreds of concurrent Git worktrees** — with **Semantic-Lite type/macro resolution** by default and **optional 100% compiler-verified SCIP ingestion** — without burning CPU, bloating disk, or stalling under load.

For autonomous agent installation and MCP wiring, see [AGENT_SETUP.md](AGENT_SETUP.md). For full head-to-head benchmark numbers against `gortex`, see [BENCHMARKS.md](BENCHMARKS.md).

---

## What It Does

`rgraphd` indexes source repositories into a compact, zero-copy **Compressed Sparse Row (CSR)** code graph and a **content-addressed full-text index**, then serves all **21 `gortex --tools nav` MCP tools** over a local Unix domain socket paired with a **378 KB zero-dependency stdio shim (`rgraph-mcp`)**.

### Core Capabilities

- **Multi-language static `tree-sitter` extraction (zero CGO)**: Rust, Go, TypeScript, TSX, JavaScript, Python, Elixir, [Blood](https://blood-lang.org/).
- **Pure-Rust Semantic-Lite resolution (built-in default, zero external tools)**:
  - **Local type & return-type inference**: tracks parameter types (`a: &Alpha`), `self`, generic bounds (`<T: Runner>`), `Self::` inside `impl` blocks, and cross-file `let b = make_beta()` return types to disambiguate overloaded methods with **0 false positives**.
  - **Repo-wide alias & `pub use` re-export closure**: resolves fixed-point `type Alias = Target` and `pub use inner::Secret as PublicAlias` chains across files.
  - **In-memory `macro_rules!` expander + `#[derive(...)]` extraction**: expands declarative Rust macros on the fly before parsing (0 ns overhead on files without `macro_rules!`) and emits `Implements` edges for derived traits.
  - Works even on **dirty, half-edited, uncompilable worktrees** where compilers and LSPs fail.
- **Optional 100% compiler-verified SCIP ingestion (`rgraphd ingest-scip`)**:
  - Built-in, zero-dependency protobuf decoder for standard SCIP files (e.g., from `rust-analyzer scip .`, `scip-typescript`, `scip-go`, `scip-python`).
  - Atomically swaps a repository's shared base CSR snapshot with exact compiler-verified definitions, references, trait implementations, and arbitrary proc-macro expansions in ~19 ms — while keeping **0 MB idle compiler RAM** and **0% idle CPU**.
- **Multi-worktree native**: Parses every unique Git blob **once** across 200+ worktrees. Linked worktrees are served as tiny in-memory overlays (<4 KB manifests) over the shared base graph — never full row copies.
- **Zero idle overhead**: Blocking Unix socket `accept()`, macOS FSEvents with storm coalescing, automatic 60s idle GC for both `redb` and `tantivy`, and **zero periodic `git status` polling** (0.00% idle CPU).
- **Drop-in MCP surface**: Full 21-tool compatibility for Claude Code, Codex, Antigravity, and Cursor, with auto-start on first MCP call.

---

## Architecture

### System Overview (Fast Path + Optional Offline SCIP Upgrade)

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

    subgraph OptionalSCIP["Optional CI / Background Upgrade"]
        SCIP["rust-analyzer scip . (runs offline, exits -> 0 MB idle)"] -- "rgraphd ingest-scip (19ms)" --> CSR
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

```mermaid
flowchart TD
    Base["Shared Base CSR Snapshot (mmap: Semantic-Lite or SCIP-upgraded)"]
    Blobs["redb Content-Addressed Store (20-byte Git Blob SHA-1 -> FileFacts)"]

    WT1["Worktree W1 (20 changed files, dirty/WIP)"]
    WT2["Worktree W2 (5 changed files)"]
    WTN["Worktree W208 (idle — 0 bytes RAM)"]

    WT1 -- "gix in-process delta (<50ms)" --> RevIdx["Base Reverse Symbol-Import Index"]
    RevIdx -- "Tombstone affected FileIds (RoaringBitmap)" --> Ov1["In-Memory OverlayGraph (LRU max 16, 10m TTL)"]
    Base --> Ov1
    Blobs -- "Parse only unseen blobs once (Semantic-Lite)" --> Ov1

    WT2 -. "Lazy on first query" .-> Ov2["In-Memory OverlayGraph"]
    WTN -. "Never loaded until queried" .-> Base
```

---

## Real-World Benchmarks

Measured on Apple Silicon (`--threads 2`, release build) against three production repositories (see [BENCHMARKS.md](BENCHMARKS.md) for full methodology and per-tool latencies):

| Repository | Code Files | Nodes | Edges | Cold Index (2 threads) | Warm Re-index | CSR `mmap` | `redb` | `get_symbol` p95 | `get_callers` p95 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `dthink.ai` (TS/TSX) | 207 | 761 | 607 | **101 ms** | 17 ms | 0.13 MB | 1.52 MB | **1 µs** | **26 µs** |
| `kizuna` (Elixir/Rust/JS) | 2,162 | 18,297 | 32,373 | **544 ms** | 54 ms | 3.42 MB | 16.57 MB | **12 µs** | **8 µs** |
| `voxeltron-v1` (Rust/Go/Py) | 1,910 | 53,939 | 150,373 | **2.08 s** | 141 ms | 11.36 MB | 129.01 MB | **26 µs** | **26 µs** |

- **Hard semantic accuracy suite (10 cases: `macro_rules!` def/call/impl, overloaded methods, return-type inference, generic trait bounds, type aliases, `pub use` re-exports, `Self::`, `#[derive]`)**: **10/10 passed, 0 false positives** with pure-Rust Semantic-Lite (zero external tools).
- **Offline SCIP ingestion (`rgraphd ingest-scip`)**: Ingests a 1.12 MB `rust-analyzer scip .` file into a 78 KB `mmap` CSR snapshot (470 nodes, 1,560 compiler-verified edges) in **19 ms** with **0 MB idle compiler RAM**.

### `rgraphd` vs `gortex` (Head-to-Head on 3 Repos)

Measured on 27 December 2026 on a 4 vCPU Linux machine, so these are not comparable with the Apple Silicon table above.

| Metric | `gortex v0.64.14` | `rgraphd v0.1.0` | Improvement |
|---|---:|---:|---:|
| **Cold index, all 3 repos** (median of 3) | 271 s (4m 31s) | **6.92 s** | **39x faster** |
| **Memory, 2 min after indexing** | 1,460 MB | **272 MB** | **5.4x less** |
| **On-disk store** | 3,082 MB | **120 MB** | **25.7x smaller** |
| **MCP shim memory, per client** | 60–67 MB | **2.2 MB** | **~27x less** |
| **Query p50, `find_files` / `search_symbols` / `search_text`** | 5.5–407 ms | **0.4–7.2 ms** | **8x–348x faster** |
| **Query p50, `explore` / `smart_context`** | 77–159 ms | **13–14 ms** | **6x–12x faster** |

`gortex` also indexes docs and config files and supports far more languages. Its memory can fall to 219–804 MB after later restarts, before queries, against 175 MB for `rgraphd`. See [BENCHMARKS.md](BENCHMARKS.md) for the method and caveats.

---

## How `rgraphd` Stacks Up Against Competitors

| Capability | `rgraphd` | `gortex` | `rust-analyzer` / LSP | `ripgrep` + `fd` + `ast-grep` | Sourcegraph / Zoekt |
|---|---|---|---|---|---|
| **Architecture** | Pure-Rust daemon + `mmap` CSR + `redb` + `tantivy` + optional SCIP | Go daemon + CGO tree-sitter + SQLite | Persistent compiler frontend per workspace | Stateless CLI tools | Hosted / self-hosted search & SCIP |
| **Multi-worktree (100+)** | **Native** (blob-deduped overlays, <4 KB manifests) | Linked-worktree views (not benchmarked here) | Poor (1 heavy process per workspace, GBs each) | Stateless (no cross-worktree sharing) | Branch-indexed (server-side) |
| **Cold index speed** | **Seconds** (0.1–2.1 s on 2 cores) | Minutes (4.5 min for the 3 benchmark repos) | Tens of seconds to minutes per workspace | None (scans on demand) | Minutes (background) |
| **Idle CPU & RAM** | **~0% CPU**, 175–272 MB daemon, **2 MB** shims | ~0.1% CPU once settled, 0.2–1.5 GB daemon, 60+ MB shims | 100 MB–4 GB+ per active workspace | **0%** (no daemon) | Dedicated server resources |
| **Type & macro accuracy** | **High** (Semantic-Lite 10/10 default) + **100%** via offline `ingest-scip` | `tree-sitter` + optional language servers and SCIP import | **100%** (live compiler, full proc macros) | Text / AST pattern only (no call graph) | **100%** (with SCIP) |
| **Dirty / uncompilable WIP code** | **Works seamlessly** (Semantic-Lite never requires a clean build) | Works | Degrades / stalls on broken builds | Works | Clean commits only |
| **Semantic / vector search** | No (intentional non-goal) | Optional embeddings | No | No | Optional |
| **Setup friction** | Single binary + auto-starting 378 KB MCP shim | Daemon + YAML config + env tuning | Per-language toolchain + fragile LSP bridge | Zero setup | Infrastructure / Docker |

---

## When & Why to Use `rgraphd` Instead of Competitors

Choose **`rgraphd`** when:
- **You run multiple AI coding agents across parallel Git worktrees**: `rgraphd` parses each unique Git blob once across 200+ worktrees and serves worktree queries via tiny tombstoned overlays instead of duplicating millions of rows or spawning 100 LSP instances.
- **You need rock-solid resource bounds on a developer laptop or shared build box**: Hard 2-thread `QOS_CLASS_UTILITY` parse cap, 32 MiB `redb` cache cap, 32 MB Tantivy writer cap, 16-entry LRU overlay cap, 2 MB MCP shims, and 0.0% idle CPU keep your machine quiet while compilers and agents run.
- **You want both sub-millisecond speed AND compiler-grade accuracy**: Semantic-Lite gives you overload disambiguation, alias/re-export closure, `macro_rules!` expansion, and `#[derive]` edges in ~2 seconds with zero external tools — and whenever you want 100% compiler-verified edges (including arbitrary proc macros like `sqlx::query!` or `tonic::include_proto!`), run `rust-analyzer scip .` in CI or offline and feed it to `rgraphd ingest-scip` with zero runtime RAM penalty.
- **You edit WIP/uncompilable code frequently**: Unlike LSPs or `cargo expand`, Semantic-Lite keeps answering `get_callers`, `find_usages`, and `smart_context` even while your working tree has syntax or borrow-checker errors.

## When You Should Use Other Projects Instead

Choose another tool when:
- **You need live interactive IDE refactoring, inline type errors, or real-time proc-macro expansion on a single workspace -> use `rust-analyzer` / LSP**: `rgraphd` is a read-only navigation & context graph for agents, not a compiler diagnostics or automated rename engine.
- **You want natural-language vector / embedding search -> use `gortex` (with embeddings) or a vector code index**: `rgraphd` intentionally omits embedding models and vector DBs to keep RAM, CPU, and complexity minimal.
- **You rarely need call graphs and work on a single small repo -> use `ripgrep` + `fd` + `ast-grep`**: Stateless CLI tools have zero background daemon and zero on-disk index.
- **You need out-of-the-box support for languages outside Rust/Go/TS/JS/Python/Elixir/Blood -> use `gortex` or `universal-ctags`** (or ingest a SCIP index from any SCIP-compatible language indexer via `rgraphd ingest-scip`).
- **You need hosted, cross-organization search across thousands of repositories -> use Sourcegraph / Zoekt**: `rgraphd` is built as a fast local per-machine daemon, not a multi-tenant web service.

---

## Quick Start

```bash
# Build release binaries
RUSTC_WRAPPER="" cargo build --release --workspace

# Optional: install to ~/.local/bin
cp target/release/rgraphd target/release/rgraph-mcp ~/.local/bin/

# Track and index a repository (resolves worktrees to primary checkout automatically)
rgraphd track ~/Projects/my-repo --threads 2

# Optional: upgrade base CSR snapshot with 100% compiler-verified SCIP edges (e.g. from CI)
rust-analyzer scip ~/Projects/my-repo --output /tmp/index.scip
rgraphd ingest-scip /tmp/index.scip ~/Projects/my-repo

# Start the daemon (or let rgraph-mcp auto-start it on first MCP call)
rgraphd daemon --threads 2

# Check status and resource telemetry (RSS, disk, dedup ratio, cache hit rate)
rgraphd status

# Run any of the 21 MCP tools from the CLI
rgraphd query search_symbols '{"query": "QueryEngine"}'

# Benchmark indexing, query latency, and linked worktree overlays
rgraphd bench ~/Projects/my-repo --worktrees ~/Projects/my-repo-wt --threads 2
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
