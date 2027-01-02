# rgraphd

One daemon that knows your code, for all your AI agents. It indexes Git repositories into a graph of
who calls what and a full-text index, keeps both up to date, and answers 21 MCP tools: from "who calls
this function?" to "where do I start with this task?". It reads Rust, Go, TypeScript, TSX,
JavaScript, Python, Elixir and [Blood](https://blood-lang.org/), and searches all other text files.

- **Agents share it.** 1,000 agents on one checkout get answers in 0.2 ms at the median, with about
  50 MB of memory in total.
- **Worktrees are cheap.** Each agent can have its own. The daemon keeps only what a worktree changed
  and shows edits within 2 seconds, also in code that doesn't compile.
- **Answers are right.** Checked against compilers, it finds 89% to 99% of call sites, and 97% to
  100% of the callers it names do call the function.
- **It helps to review code.** An [HTTP server](#http-server) says what a change affects, and prepares
  pull requests for a reviewer, human or model. It calls no model itself.

It is written in Blood. The earlier version in Rust is on the
[`rust` branch](https://github.com/Ninmu-Labs/rgraphd/tree/rust); see
[what only that one has](#the-rust-version). To set it up for an agent, see
[AGENT_SETUP.md](AGENT_SETUP.md).

## Build and run

Needs Blood 0.0.25, clang 16 or newer, `curl` and Git. Without root, `./fetch-clang.sh DIRECTORY`
gets you a clang on x86-64 Linux.

```bash
./fetch-blood.sh                                          # Blood into ~/.blood, if it isn't there
blood pkg fetch                                           # the packages in package.lock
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

Data goes to `$RGRAPHD_DIR` or `~/.cache/rgraphd`. It holds text of the indexed repositories, so a new
directory is readable for its owner only. Developed and measured on Linux; macOS is untested so far.

## HTTP server

`rgraphd serve-bare` answers questions about bare Git repositories over HTTP, for services such as a
code review tool. It only reads the repositories, needs no checkout and runs no Git.

```bash
docker build -t rgraphd .
docker run --read-only -p 4200:4200 -v /srv/git:/repos:ro -v rgraphd-cache:/cache \
  -v /path/to/token:/token:ro -e RGRAPHD_TOKEN_FILE=/token rgraphd
```

It runs as user 10001, who has to be able to read the repositories and the token. Without Docker, see
`rgraphd serve-bare --help`. Requests carry `Authorization: Bearer TOKEN` and a JSON body of at most
1 MiB (32 MiB for uploads, 4 MiB for `review-ground`):

| | Body | Answer |
|---|---|---|
| `GET /healthz` | none, and no token | `status` |
| `GET /v1/capabilities` | none | `version`, `instance`, `root_id`, `residency`, `probe`; see [below](#repositories-that-move) |
| `POST /v1/index-ref` | `repo_id`, `storage_path`, `commit_oid` | `nodes`, `edges`, `files_indexed`, `parse_ms` |
| `POST /v1/impact` | `repo_id`, `storage_path`, `base_oid`, `head_oid`, `changed_files` | `changed_symbols`, `impacted_symbols`, `affected_files`, `affected_targets`, `truncated`, `totals` |
| `POST /v1/hunk-symbols` | `repo_id`, `storage_path`, `commit_oid`, `file_path`, `hunks` | `mappings`: for each hunk its `symbols` and `ast_hunk_sha256`, which stays the same when the code only moves |
| `POST /v1/ingest-scip` | `repo_id`, `commit_oid`, `scip_base64` | `documents`, `symbols`; the index is checked and kept, and not used in answers yet |
| `POST /v1/review-plan` | `repo_id`, `storage_path`, `base_oid`, `merge_base_oid`, `head_oid`, `changed_files`, `changed_digest` | `status`, `plan_digest`, `total_changed_files`, `clusters`; see [below](#reviews) |
| `POST /v1/review-pack` | `repo_id`, `storage_path`, `base_oid`, `merge_base_oid`, `head_oid`, `cluster_id`, `file_subset`, and `byo_cloud` if wanted | `status`, `pack_digest`, `files`, `symbols`, `evidence`, `tool_findings`, `redactions`, `limitations` |
| `POST /v1/review-ground` | `pack`, `candidates` | `status`, `grounded_findings`, `dropped_count`, `drop_reasons` |

`storage_path` is relative to the directory of repositories and can't leave it. Commit ids are whole,
SHA-1 or SHA-256; the empty tree works as a base.

`impact` puts what is nearest to the change first. Each list ends at 512 entries, or at `limit` if the
request has one; `truncated` says for each list whether there is more, and `totals` how many there are.
With `max_depth` it only goes that many steps from the change, and `totals` counts what it found up to
there. `affected_targets` has the Cargo packages of affected Rust files, and test files that are in none.

A file that imports an affected name is always in `affected_files`. Of its symbols, in Rust and Python
only those that use the name count as affected, and the search goes on from those alone. Where the text
doesn't tell who uses it, and in other languages, all of them count. Checked against rust-analyzer on
changes of single symbols in two private repositories: 99.5% or more of what depends on them is found,
in lists that are about a fifteenth as long as with whole files.

Errors are `{"error": …}`; the server's log says more. Besides 200 there are:

| Status | |
|---|---|
| 202 | `review-pack` only: the graph isn't built yet and is being built now; ask again |
| 400 | the request is wrong, or asks for something that isn't there |
| 401 | no token, or the wrong one |
| 404 | no such endpoint |
| 409 | the repository isn't in the state that the request needs: ask for the state again. Also for one with links, other mounts or alternates in it |
| 413 | the body is too long |
| 503 | not now: `--threads` requests are at work and as many wait, a repository is being moved, or another `review-plan` or `review-pack` is at work |

Requests at work never keep `GET` waiting, as it has threads of its own.

A repository has to have all of its objects itself. With `objects/info/alternates` or `http-alternates` the
answer is 409, for every repository and also without the locks below: its objects may be in a repository
that is being moved, and no lock of its own says so. The answer is 409 too when `objects`, or something in it that
is read, is a link or on another mount; 400 if that only turns up while Git reads. The repository's directory is
opened once for each request, and everything is read from there, even if its path leads elsewhere meanwhile.

### Reviews

Three steps prepare a pull request for a reviewer and check what comes back. The server calls no model and
posts nothing; that is for whoever asks.

1. `review-plan` splits the changed files into groups by package, directory and links between them: at most 16
   groups of up to 32 files. With more than 2,000 files or 16 groups, `status` is `over_review_cap`.
2. `review-pack` collects what a reviewer needs for one group: the changed lines, callers and callees around
   them, and findings that need no judgement. Those are `unsafe` without a `// SAFETY:` comment, shell commands,
   SQL put together from strings, and `allow_ffi: true` in a Blood package, each only on changed lines and not in
   tests; also secrets and characters that reverse the direction of text. Secrets that it recognizes are
   replaced before anything leaves the server, and such characters are made visible. With `byo_cloud`, files
   whose names suggest secrets are named without their contents. Files over 256 KiB, and groups over 1 MiB,
   are refused before they are unpacked; `limitations` says what is missing from the context.
3. `review-ground` takes the pack and the findings of a model. It keeps those that cite evidence which is in the
   pack, and drops duplicates and any that contain a secret. If it has to reject all of them, or the pack was
   changed, `status` is `review_incomplete`. It reads no repository.

One `review-plan` or `review-pack` runs at a time, so that reviews don't hold up `impact`. With
`--require-residency-pins`, or when there is a `.repo-residency` directory, both need the four fields described next.

### Repositories that move

Kizuna moves repositories to cheaper storage and back. It has to know that nobody reads one that it moves, so
it keeps locks beside them, which `serve-bare` holds while it reads:

```
data/                             the same mount for all of this, on a local file system
  repos/7c/7c9e6679-….git         --repos-root is data/repos; the name has to be `repos`
  .repo-residency/                mode 0700, like all directories in it
    7c9e6679-…/pin.lock           locked shared by who reads, exclusively by Kizuna
    7c9e6679-…/generation         where the repository is, its epoch, and whether it is `hot`
    .probe/pin.lock, generation   for `GET /v1/capabilities`
```

Files there have mode 0600 and one name. All of it has to belong to the user that `serve-bare` runs as, so
run it as the same user as Kizuna. In a container, mount `data` as a whole: with two mounts every request
that needs a lock gets a 503. Mounting it read-only is fine.

A `POST` may name the generation that it is about with all four of `root_id`, `instance`, `residency_epoch` and
`residency_version` (1); some of them, or a null, is a 400. `repo_id` then is the repository's UUID.
The answer is 409 if the repository isn't `hot`, has another epoch, isn't at `storage_path`, is reached
through a link or on another mount, or if the server was started again since `instance` was learned.
It is 503 while Kizuna has the lock. The lock is held until the answer is ready, also when the client
has left. Each generation has its own directory in the cache; its name starts with `p_`, which a `repo_id` can't.

Without these fields, a request for `xx/UUID.git` takes the lock too, if there is one. A lock counts only if
`pin.lock` still is the name of the locked file afterwards, and it is on the mount of the repositories, like
everything else in `.repo-residency`; otherwise the answer is 503.

The first start of this version deletes the uploads in cache directories with `p_` in front, since
requests could choose such names before.

`GET /v1/capabilities` proves that both sides see the same locks. While Kizuna holds the probe's lock,
`probe` is `{"result":"busy"}`. Otherwise it is `{"result":"held","nonce":…}` with the nonce from the probe's
`generation`, and the server holds that lock for 5 seconds. It is 503 while the last one is still held, while some
request reads a repository without a lock that Kizuna could move, when `--repos-root` has another name than `repos`,
and always without `--token-file`.

On two of the private repositories below, a first `index-ref` takes 1.9 s and 2.0 s (Rust version:
4.8 s and 5.6 s), and memory peaks at 79 MB and 134 MB (97 MB and 241 MB). Medians of three runs.

## Accuracy

**Who calls a function**, checked with `tools/callers.py` against what rust-analyzer, scip-go and
scip-typescript say, on random functions of three private repositories. "Found" is the share of call
sites that lie in a caller the tool names; "right" is the share of named callers that do call it; F1
combines the two. The functions are the same for each tool.

| | Functions | This version: found / right / F1 | Rust version | Gortex 0.64.14 |
|---|---:|---:|---:|---:|
| Rust | 150 | 88.9 / 97.3 / **92.9** | 46.4 / 63.5 / 53.6 | 69.0 / 75.4 / 72.0 |
| Go | 150 | 98.4 / 100.0 / **99.2** | 45.3 / 99.8 / 62.3 | 90.3 / 92.0 / 91.1 |
| TypeScript | 198 | 99.0 / 100.0 / **99.5** | 38.1 / 93.1 / 54.1 | 95.4 / 98.2 / 96.8 |

A few functions with many callers weigh a lot in these numbers. Averaged per function instead, Rust
is closer: 94.9 here and 91.5 for Gortex, with no mistake at all in 86% and 83% of functions.

**Which files a task is about**, from 120 commits of the same repositories: the subject is the task,
the code files that it changed are the right answers.

| `explore` | This version | Rust version | Gortex 0.64.14 |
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

The speed and accuracy figures were measured in December 2026, before the latest changes to how links are found,
and have not been measured again in full since.

## What answers say

Besides names, places and links:

- each caller, callee and usage with its line of code, and whether the link is `exact` or `inferred`;
- whole signatures, comments, members, callers and callees of symbols, and whether they are tests;
- for a file: its imports, caller counts, and the tests that use it;
- for a task: documents that fit, callers by file, files to edit, and tests;
- for a repository: languages, entry points, and the symbols and files used most.

All text files are searchable, not only code. Gortex knows many more languages than the eight here.

## The Rust version

The [`rust` branch](https://github.com/Ninmu-Labs/rgraphd/tree/rust) is where these are, as they
haven't been ported:

- importing SCIP indexes into the graph (`ingest-scip`; the HTTP server does take and keep them);
- the `bench` command.

Measured against it with `tools/bench.py` on 4 virtual CPUs (Xeon, 2.3 GHz) and 16 GB, two indexing
threads, taking turns, on three private repositories. Medians of 5 indexing runs and 140 calls per
tool. No profile-guided optimization on either side. This version reads 5,830 files (all text) into
87,203 symbols and about 240,000 edges, the Rust version 2,443 files (code) into 55,050 symbols and
155,753 edges.

| | Rust | Blood | Less |
|---|---:|---:|---:|
| Index all three, no daemon | 5.25 s | 3.51 s | 33% |
| Index all three, in the daemon | 5.74 s | 3.86 s | 33% |
| Memory after indexing | 264 MB | 130 MB | 51% |
| Peak memory while indexing | 266 MB | 208 MB | 22% |
| Disk | 139 MB | 131 MB | 6% |
| `explore` | 13.56 ms | 5.40 ms | 60% |
| `smart_context` | 12.93 ms | 5.16 ms | 60% |
| `search_symbols`, one word | 7.43 ms | 0.22 ms | 97% |
| `search_symbols`, three words | 7.44 ms | 6.12 ms | 18% |
| `search_text` | 1.13 ms | 0.40 ms | 64% |
| `get_callers` | 0.059 ms | 0.054 ms | 9% |
| `find_usages` | 0.063 ms | 0.059 ms | 5% |

The other tools take 15% to 62% less. The machine is shared and its speed varies, so differences of a
few percent mean little: in another run the smallest calls, which mostly measure the socket, came out
up to 0.01 ms slower here.

Many agents at once, each making about one call a second for 12 seconds, on the source of
the Rust version. No errors on either side:

| | Rust p50 / p95, peak memory | Blood p50 / p95, peak memory |
|---|---:|---:|
| 1,000 agents in one checkout | 0.29 / 0.77 ms, 96 MB | 0.18 / 0.31 ms, 52 MB |
| 200 agents, each in its own worktree | 0.77 / 14.94 ms, 527 MB | 0.28 / 7.79 ms, 48 MB |

### Where the time went

Most of indexing is tree-sitter's C code, which `c/tree_sitter.c` compiles differently here:

- a small allocator per thread instead of `malloc` for each tree node;
- plain instead of atomic reference counts, as no tree leaves its thread;
- adding positions field by field, which avoids a store-forwarding stall in the parser's hot loop.

The Rust version has these too by now. The rest is in how the work is arranged. Files are read from
Git once for both the graph and the text index, their texts go to disk while they are read, the graph
and the text index are finished at the same time, and symbol search scans one lower-cased block of
names.

### Different on purpose

- `search_text` also finds text in a worktree's changed files. With a regular expression it only
  looks into files that have the whole words of the expression, as the Rust version does.
- Equal scores come in a fixed order.
- `graph_stats` reports `facts_bytes` and `text_bytes` instead of `redb_bytes` and `tantivy_bytes`,
  and current instead of peak memory.
- `find_files` uses Blood's glob rules.
- `serve-bare` follows an import only to files that import that name from where it is defined. The
  Rust version also names files where only something else has that name. The order of lists,
  `affected_targets`, `truncated` and `totals` are new here. What changed and the hashes of hunks are the
  same. It builds its cache again once when you switch, and keeps uploads.
- Repositories have to be tracked again when you come from the Rust version. Its `store.redb` and
  `tantivy` in the same directory are not used and can be deleted.

## Checking it

```bash
blood check . && blood test .                 # types, ownership and effects; then all tests
python3 tools/hostile.py build/rgraphd        # tries to break a daemon, in about 20 seconds
python3 tools/serve.py build/rgraphd          # the same for the HTTP server, in about two minutes
python3 tools/review_test.py build/rgraphd    # reviews, in about 20 seconds
```

`tools/ci.sh` does all of this but the last from nothing, as CI does for each change. It needs `curl`, Git, Python 3
and a C library to link with (`build-essential`), and fetches Blood and, if there is none, clang.

`blood check` already rules out a lot: every use of files, sockets, clocks and C code is in the type
of the function that does it, and files, mappings and connections have to be closed exactly once.
`blood test` then runs, besides ordinary tests:

- **Proofs** (`src/model_tests`). Models of the three protocols where the order of steps matters:
  several processes writing one store, new index files appearing under running queries, and HTTP
  requests sharing a full cache. Blood's model checker walks every possible order and shows that no
  tracked repository is lost, no query sees half an index, every reader reaches the newest one, and
  no graph is deleted while a request reads it. Each model also runs with one rule
  left out and then has to fail. This proves the protocol for the sizes in the model. It doesn't
  prove that the code follows it, which is what the other tests are for.
- **Properties** (`src/property_tests`). What must hold for any input, on thousands of random ones:
  facts come back from the cache unchanged, damage is noticed, word counts equal a plain reading of
  the text, any bytes become valid JSON, no text or request breaks a parser, and the HTTP server's files stay
  within their budget. A failure is shrunk to a small
  case.
- **Effects** (`src/effect_tests`). The disk is an effect, so the test puts one that fails under the
  real code, at each step of `track` and of a cache write in turn, and checks that nothing stored
  before is harmed.

`tools/hostile.py` works on a running daemon: deeply nested code, absurd arguments, endless files,
damaged stores, several writers, odd repositories, too many clients. `tools/serve.py` checks the HTTP
server's answers with both of Git's hash formats, and does similar things to it; it also plays Kizuna's part with the locks. `tools/review_test.py` checks
reviews; its last test needs a checkout of Kizuna at a fixed path and fails without one. `tools/callers.py` measures
callers against a compiler's index, as above. `tools/parity.py RUST_DIR BLOOD_DIR` asks both versions
the same questions and reports any field that only the Rust version's answers have; its last run made
3,969 calls and found none.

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
| `src/files` | reading files without hanging on them |
| `src/daemon`, `client`, `mcp`, `main` | the service and the command line |
| `src/serve`, `http`, `bare`, `disk`, `scip`, `residency` | the HTTP server: connections, requests, answers, its files, uploads, locks |
| `src/uses` | which symbols of a file use what it imports, for `impact` |
| `src/review_plan`, `review_pack`, `review_ground`, `rules` | reviews: groups, packs, checking findings, and the fixed rules |
| `c/` | memory loads for `src/ts`, a few system calls for `src/residency`, and tree-sitter's build |
| `vendor-blood/` | the Blood grammar |
