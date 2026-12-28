# Setting up rgraphd for an agent

## 1. Build and install

Needs Blood 0.0.25, clang 16 or newer, `curl` and Git.

```bash
cd /path/to/rgraphd
./fetch-blood.sh
blood pkg fetch
./fetch-grammars.sh
blood build . -o build/rgraphd --opt 3 --lto thin
mkdir -p ~/.local/bin && install build/rgraphd ~/.local/bin/rgraphd
```

If a daemon of an older version runs, stop it first with that version's `rgraphd stop`.

## 2. Track repositories

Once for each repository. A linked worktree leads to its main checkout.

```bash
~/.local/bin/rgraphd track <REPO_PATH>
```

It has to have at least one commit. Two repositories with the same directory name need `--name`.

## 3. Configure the MCP server

The command is `rgraphd mcp`. It starts the daemon when there is none.

```json
{
  "mcpServers": {
    "rgraphd": {
      "command": "/home/you/.local/bin/rgraphd",
      "args": ["mcp"]
    }
  }
}
```

For Codex, in `~/.codex/config.toml`:

```toml
[mcp_servers.rgraphd]
command = "/home/you/.local/bin/rgraphd"
args = ["mcp"]
```

Coming from the Rust version: `rgraphd mcp` replaces `rgraph-mcp`, and repositories have to be
tracked again.

## 4. Check it

```bash
~/.local/bin/rgraphd status
printf '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}\n{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}\n' \
  | ~/.local/bin/rgraphd mcp | tail -n 1 \
  | python3 -c 'import sys,json; print("MCP tools:", len(json.load(sys.stdin)["result"]["tools"]))'
```

`status` lists the repositories, and the second command prints `MCP tools: 21`.
