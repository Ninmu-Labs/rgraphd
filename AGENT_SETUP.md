# Agent Setup Guide: `rgraphd`

Follow these steps to install `rgraphd` and `rgraph-mcp`, start the daemon, index a target repository, and configure MCP access.

## 1. Install Binaries

If `target/release/rgraphd` and `target/release/rgraph-mcp` do not exist yet, build them first:

```bash
cd /path/to/rgraphd
RUSTC_WRAPPER="" CARGO_TARGET_DIR="$PWD/target" cargo build --release --workspace
```

> `RUSTC_WRAPPER=""` avoids hangs if a local `sccache` daemon is stuck.

Install both binaries to `~/.local/bin`:

```bash
mkdir -p ~/.local/bin
cp target/release/rgraphd ~/.local/bin/rgraphd
cp target/release/rgraph-mcp ~/.local/bin/rgraph-mcp
chmod +x ~/.local/bin/rgraphd ~/.local/bin/rgraph-mcp
```

Verify installation:

```bash
~/.local/bin/rgraphd --version
```

## 2. Track and Index the Target Repository

Replace `<REPO_PATH>` with the absolute path to the repository (if given a linked git worktree, `rgraphd` automatically resolves and tracks the primary checkout):

```bash
~/.local/bin/rgraphd track <REPO_PATH> --threads 2
```

To track multiple repositories, repeat `rgraphd track <PATH>` for each one.

## 3. Start the Daemon (Background)

Check if the daemon is already running; if not, start it detached with a 2-thread `QOS_CLASS_UTILITY` parse cap:

```bash
if ! ~/.local/bin/rgraphd status 2>/dev/null | grep -q '"engine": "rgraphd"'; then
  nohup ~/.local/bin/rgraphd daemon --threads 2 >/dev/null 2>&1 &
  sleep 1
fi
```

*(Note: `rgraph-mcp` also auto-starts `rgraphd daemon` on demand if the Unix socket `~/.cache/rgraphd/rgraphd.sock` is not up yet.)*

## 4. Verify End-to-End

Run both checks and confirm `"engine": "rgraphd"`, non-zero `files`/`nodes`/`edges`, and 21 tools:

```bash
# 1. Daemon status & telemetry (RSS, disk, dedup ratio)
~/.local/bin/rgraphd status

# 2. MCP stdio shim handshake + tool count
printf '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}\n{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}\n' \
  | ~/.local/bin/rgraph-mcp \
  | tail -n 1 \
  | python3 -c 'import sys,json; d=json.load(sys.stdin); print("MCP tools:", len(d["result"]["tools"]))'
```

Expected output: `MCP tools: 21`.

## 5. Configure MCP Client

Register `~/.local/bin/rgraph-mcp` as a stdio MCP server (drop-in replacement for `gortex mcp --tools nav`):

### Claude Code (`~/.claude.json` or project `.mcp.json`)
```json
{
  "mcpServers": {
    "rgraphd": {
      "command": "$HOME/.local/bin/rgraph-mcp"
    }
  }
}
```
Or via CLI:
```bash
claude mcp add rgraphd -- "$HOME/.local/bin/rgraph-mcp"
```

### Codex (`~/.codex/config.toml`)
```toml
[mcp_servers.rgraphd]
command = "/path/to/.local/bin/rgraph-mcp"
```

### Antigravity / Cursor (`mcp_config.json` / `.cursor/mcp.json`)
```json
{
  "mcpServers": {
    "rgraphd": {
      "command": "/path/to/.local/bin/rgraph-mcp"
    }
  }
}
```

## 6. Working with Git Worktrees

Do **not** run `rgraphd track` on individual linked worktrees — track only the primary checkout. When querying from a linked worktree, pass `view` in any tool call:

```json
{
  "id": "src/worker.rs::run_all",
  "view": { "worktree": "/path/to/worktree" }
}
```

`rgraphd` computes the worktree delta in-process via `gix`, parses only changed blobs once into `redb`, and caches the lightweight overlay in an LRU (max 64, evicted after 10 min idle). Edits to tracked files show up within about 2 seconds: an older overlay is checked against HEAD, the index and file sizes/mtimes, and rebuilt only if something changed. New files show up once they are `git add`ed.

## 7. Operations & Troubleshooting

| Task | Command |
|---|---|
| Check status / RSS / disk | `rgraphd status` |
| Run any MCP tool from CLI | `rgraphd query search_symbols '{"query":"Foo"}'` |
| Upgrade base snapshot with SCIP | `rust-analyzer scip <REPO_PATH> --output /tmp/index.scip && rgraphd ingest-scip /tmp/index.scip <REPO_PATH>` |
| Untrack a repository | `rgraphd untrack <repo_name>` |
| Stop daemon cleanly | `rgraphd stop` |
| Clean rebuild of store | `rgraphd stop && rm -rf ~/.cache/rgraphd && rgraphd track <REPO_PATH>` |
| Override data directory | `RGRAPHD_DIR=/custom/path rgraphd ...` (also respected by `rgraph-mcp`) |
