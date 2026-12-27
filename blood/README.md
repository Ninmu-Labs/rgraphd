# rgraphd in Blood

A version of rgraphd written in [Blood](https://blood-lang.org/). It indexes the same languages,
writes byte-identical graph snapshots and answers the same 21 MCP tools as the Rust build in
[`../crates`](../crates). tree-sitter and its grammars are the same C sources in both.

## Build and run

Needs Blood 0.0.25, clang, `curl` and Git.

```bash
./fetch-grammars.sh                                       # C sources of the grammars, into vendor/
blood build . -o build/rgraphd --opt 3 --lto thin
blood test
```

```bash
build/rgraphd track ~/code/my-project    # index a repository
build/rgraphd daemon                     # serve it and keep it up to date
```

For an agent, configure the MCP server command `/path/to/build/rgraphd mcp`. It starts the daemon
when there is none. `rgraphd --help` lists the other commands.

Data goes to `$RGRAPHD_DIR` or `~/.cache/rgraphd`. The two builds use different files there, so give
each its own directory.

## Compared with the Rust build

Measured with `tools/bench.py` on 4 virtual CPUs (Xeon, 2.3 GHz) and 16 GB, two indexing threads,
taking turns, on three private repositories (2,443 files, 55,050 symbols, 155,753 edges). Medians of
5 indexing runs and 140 calls per tool. No profile-guided optimization on either side.

| | Rust | Blood | Less |
|---|---:|---:|---:|
| Index all three, no daemon | 7.01 s | 3.51 s | 50% |
| Index all three, in the daemon | 7.23 s | 3.92 s | 46% |
| Memory after indexing | 234 MB | 106 MB | 55% |
| Peak memory while indexing | 236 MB | 249 MB | -5% |
| Disk | 139 MB | 99 MB | 29% |
| `explore` | 13.65 ms | 2.79 ms | 80% |
| `smart_context` | 12.84 ms | 2.60 ms | 80% |
| `search_symbols`, one word | 7.26 ms | 1.40 ms | 81% |
| `search_text` | 1.04 ms | 0.29 ms | 72% |
| `get_callers` | 0.060 ms | 0.045 ms | 25% |

The machine is shared and its speed varies: an earlier run gave 5.42 s and 2.92 s (46% less), and
5.28 s and 3.16 s (40% less) in the daemon. The smallest calls mostly measure the socket.

Many agents at once, each making about one call a second for 12 seconds, on this repository. No
errors on either side:

| | Rust p50 / p95 | Blood p50 / p95 |
|---|---:|---:|
| 1,000 agents in one checkout | 0.33 / 0.94 ms | 0.19 / 0.34 ms |
| 200 agents, each in its own worktree | 3.37 / 27.36 ms | 0.35 / 9.79 ms |

### Where the time went

About 80% of indexing is tree-sitter's C code, so most of the gain comes from how `c/tree_sitter.c`
compiles it, and the Rust build could do the same:

- a small allocator per thread instead of `malloc` for each tree node;
- plain instead of atomic reference counts, as no tree leaves its thread;
- adding positions field by field, which avoids a store-forwarding stall in the parser's hot loop.

The rest: files are read from Git once for both the graph and the text index, the graph and the text
index are written at the same time, and symbol search scans one lower-cased block of names.

### Different on purpose

- Edits in a worktree show up within 2 seconds. The Rust build keeps its first view of a worktree
  until the indexed commit changes, nobody has asked for it for 10 minutes, or 16 others push it out.
- `search_text` also finds text in a worktree's changed files.
- Equal scores come in a fixed order. In the Rust build that order is arbitrary, and
  `external_callers` in `get_editing_context` changes from one start to the next.
- `graph_stats` reports `facts_bytes` and `text_bytes` instead of `redb_bytes` and `tantivy_bytes`,
  and current instead of peak memory.
- `find_files` uses Blood's glob rules.

### Not ported

`serve-bare` (the HTTP server for bare repositories), SCIP import and the `bench` command.

## Checking it

`tools/parity.py RUST_DIR BLOOD_DIR` asks two running daemons the same questions and compares the
answers. The last two runs made 5,375 calls: 4,642 answers were identical, 733 had the same content
with equal scores in another order (or cut at a limit among them), and none differed otherwise.

`blood test` compares the tree reader with tree-sitter's API on every grammar, and checks indexing,
resolution, the cache, the text index and worktree changes.

## Layout

| | |
|---|---|
| `src/ts`, `grammar`, `parse` | reading tree-sitter's trees, and what to take from each language |
| `src/facts`, `cache` | what one file contributes, kept on disk by content |
| `src/graph`, `snap` | building and reading the snapshot |
| `src/words` | the full-text index |
| `src/index`, `overlay` | indexing `HEAD`, and what a worktree changes |
| `src/query`, `catalog` | the tools |
| `src/daemon`, `client`, `mcp`, `main` | the service and the command line |
| `c/` | memory loads for `src/ts`, and tree-sitter's build |
| `vendor-blood/` | the Blood grammar |
