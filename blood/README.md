# rgraphd in Blood

A version of rgraphd written in [Blood](https://blood-lang.org/). It indexes the same languages and
answers the same 21 MCP tools as the Rust build in [`../crates`](../crates), but finds more callers,
finds the code for a task more often, and says more in each answer. tree-sitter and its grammars are
the same C sources in both.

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

## Accuracy

**Who calls a function**, checked with `tools/callers.py` against what rust-analyzer, scip-go and
scip-typescript say, on random functions of three private repositories. "Found" is the share of call
sites that lie in a caller the tool names; "right" is the share of named callers that do call it; F1
combines the two. The functions are the same for each tool.

| | Functions | This build: found / right / F1 | Rust build | Gortex 0.64.14 |
|---|---:|---:|---:|---:|
| Rust | 150 | 88.9 / 97.3 / **92.9** | 46.4 / 63.5 / 53.6 | 69.0 / 75.4 / 72.0 |
| Go | 150 | 98.4 / 100.0 / **99.2** | 45.3 / 99.8 / 62.3 | 90.3 / 92.0 / 91.1 |
| TypeScript | 198 | 99.0 / 100.0 / **99.5** | 38.1 / 93.1 / 54.1 | 95.4 / 98.2 / 96.8 |

A few functions with many callers weigh a lot in these numbers. Averaged per function instead, Rust
is closer: 94.9 here and 91.5 for Gortex, with no mistake at all in 86% and 83% of functions.

**Which files a task is about**, from 120 commits of the same repositories: the subject is the task,
the code files that it changed are the right answers.

| `explore` | This build | Rust build | Gortex 0.64.14 |
|---|---:|---:|---:|
| Right files among the first ten | **64.9%** | 25.5% | 36.3% |
| First file is right | **45.8%** | 26.7% | 20.0% |
| Time per task | 5 ms | 18 ms | 460 ms |

With room for 40 symbols and 12,000 tokens Gortex finds 38.5%.

What to keep in mind:

- The resolver was developed on these repositories. The Rust and Go functions above were drawn
  afterwards, so few had been seen; the TypeScript project has only 198, all of which had. The
  ranking was tuned on 120 other commits, but one setting (how many files to read) was chosen with
  both halves in view.
- Gortex may have run without its embedding model, whose download was blocked on the test machine.
- Python, JavaScript, Elixir and Blood are not measured, only tested.
- Rust calls on values whose type only the compiler can tell are left out rather than guessed. They
  show up as `possible_callers` where the name fits.

## What answers say

Beyond the Rust build's fields, which are all still there:

- each caller, callee and usage with its line of code, and whether the link is `exact` or `inferred`;
- whole signatures, comments, members, callers and callees of symbols, and whether they are tests;
- for a file: its imports, caller counts, and the tests that use it;
- for a task: documents that fit, callers by file, files to edit, and tests;
- for a repository: languages, entry points, and the symbols and files used most.

All text files are searchable, not only code. Gortex knows many more languages than the eight here.

## Compared with the Rust build

Measured with `tools/bench.py` on 4 virtual CPUs (Xeon, 2.3 GHz) and 16 GB, two indexing threads,
taking turns, on three private repositories. Medians of 5 indexing runs and 140 calls per tool. No
profile-guided optimization on either side. This build reads 5,830 files (all text) into 87,203
symbols and about 240,000 edges, the Rust build 2,443 files (code) into 55,050 symbols and 155,753
edges.

| | Rust | Blood | Less |
|---|---:|---:|---:|
| Index all three, no daemon | 6.42 s | 4.16 s | 35% |
| Index all three, in the daemon | 6.97 s | 3.99 s | 43% |
| Memory after indexing | 248 MB | 147 MB | 41% |
| Peak memory while indexing | 248 MB | 196 MB | 21% |
| Disk | 136 MB | 131 MB | 4% |
| `explore` | 13.68 ms | 6.15 ms | 55% |
| `smart_context` | 13.07 ms | 5.84 ms | 55% |
| `search_symbols`, one word | 7.37 ms | 0.25 ms | 97% |
| `search_symbols`, three words | 7.41 ms | 7.24 ms | 2% |
| `search_text` | 0.95 ms | 0.27 ms | 72% |
| `get_callers` | 0.071 ms | 0.054 ms | 25% |
| `find_usages` | 0.062 ms | 0.051 ms | 18% |

The other tools take 15% to 52% less. The machine is shared and its speed varies: three runs, with
only small fixes between them, gave 35% to 44% less for indexing without a daemon and 28% to 43% in
one. Differences of a few percent mean little, so take the three-word symbol search as a tie. The
smallest calls mostly measure the socket.

Many agents at once, each making about one call a second for 12 seconds, on this repository. No
errors on either side:

| | Rust p50 / p95, peak memory | Blood p50 / p95, peak memory |
|---|---:|---:|
| 1,000 agents in one checkout | 0.35 / 0.95 ms, 105 MB | 0.22 / 0.36 ms, 60 MB |
| 200 agents, each in its own worktree | 3.57 / 22.59 ms, 161 MB | 0.38 / 10.59 ms, 72 MB |

### Where the time went

Most of indexing is tree-sitter's C code, which `c/tree_sitter.c` compiles differently here:

- a small allocator per thread instead of `malloc` for each tree node;
- plain instead of atomic reference counts, as no tree leaves its thread;
- adding positions field by field, which avoids a store-forwarding stall in the parser's hot loop.

That is only part of the gain: the same changes in the Rust build saved 6% without a daemon and 16%
in one, and took 14% more memory. The rest is in how the work is arranged. Files are read from Git
once for both the graph and the text index, their texts go to disk while they are read, the graph
and the text index are finished at the same time, and symbol search scans one lower-cased block of
names.

### Different on purpose

- Edits in a worktree show up within 2 seconds. The Rust build keeps its first view of a worktree
  until the indexed commit changes, nobody has asked for it for 10 minutes, or 16 others push it out.
- `search_text` also finds text in a worktree's changed files.
- Equal scores come in a fixed order, which the Rust build leaves open.
- `graph_stats` reports `facts_bytes` and `text_bytes` instead of `redb_bytes` and `tantivy_bytes`,
  and current instead of peak memory.
- `find_files` uses Blood's glob rules.

### Not ported

`serve-bare` (the HTTP server for bare repositories), SCIP import and the `bench` command.

## Checking it

`blood test` compares the tree reader with tree-sitter's API on every grammar, and checks who calls
what in small projects, task search, the cache, the text index and worktree changes.

`tools/callers.py` measures callers against a compiler's index, as above. `tools/parity.py RUST_DIR
BLOOD_DIR` asks two running daemons the same questions and reports any field that the Rust build's
answers have and these lack; its last run made 2,649 calls and found none.

The parser was also run on about 145,000 damaged pieces of source code, after an earlier round had
found a crash.

## Layout

| | |
|---|---|
| `src/ts`, `grammar`, `parse` | reading tree-sitter's trees, and what to take from each language |
| `src/facts`, `cache` | what one file contributes, kept on disk by content |
| `src/infer`, `link` | notes on types, and which symbol a name means |
| `src/graph`, `snap` | building and reading the snapshot |
| `src/words` | the full-text index |
| `src/index`, `overlay` | indexing `HEAD`, and what a worktree changes |
| `src/task` | finding the code for a task |
| `src/query`, `catalog` | the tools |
| `src/daemon`, `client`, `mcp`, `main` | the service and the command line |
| `c/` | memory loads for `src/ts`, and tree-sitter's build |
| `vendor-blood/` | the Blood grammar |
