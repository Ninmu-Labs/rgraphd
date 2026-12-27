#!/usr/bin/env python3
"""Checks that one daemon's answers have every field that another one's have, call by call.

usage: parity.py RUST_DIR BLOOD_DIR [CALLS_PER_REPO] [SEED]

Both must track the same repositories at the same commits. Arguments come from the first daemon's
own answers, so the calls are about symbols and files that exist. The answers themselves differ:
the Blood build finds more callers and ranks tasks in another way.
"""
import collections, json, random, socket, sys


class Daemon:
    def __init__(self, path):
        self.s = socket.socket(socket.AF_UNIX)
        self.s.connect(path + "/rgraphd.sock")
        self.s.settimeout(20)
        self.f = self.s.makefile("rb")

    def call(self, tool, args):
        q = {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": args}}
        self.s.sendall(json.dumps(q).encode() + b"\n")
        r = json.loads(self.f.readline())["result"]
        text = r["content"][0]["text"]
        return ("error", text) if r["isError"] else ("ok", json.loads(text))


def strings(v, key, out):
    if isinstance(v, dict):
        for k, x in v.items():
            if k == key and isinstance(x, str):
                out.add(x)
            strings(x, key, out)
    elif isinstance(v, list):
        for x in v:
            strings(x, key, out)


def lacks(a, b, at=""):
    """The first field of `a` that `b` lacks or has with another type."""
    if isinstance(a, bool) != isinstance(b, bool) or isinstance(a, (int, float)) != isinstance(b, (int, float)):
        return f"{at}: {str(a)[:60]!r} / {str(b)[:60]!r}"
    if isinstance(a, dict):
        if not isinstance(b, dict):
            return f"{at}: no object"
        # Under `by_file` the names are paths.
        for k in a if not at.endswith("by_file") else ():
            if k not in b:
                return f"{at}.{k}"
            if d := lacks(a[k], b[k], f"{at}.{k}"):
                return d
    elif isinstance(a, list):
        if not isinstance(b, list):
            return f"{at}: no list"
        if a and b:
            return lacks(a[0], b[0], f"{at}[]")
    elif isinstance(a, str) and not isinstance(b, str):
        return f"{at}: no text"


def main():
    a, b = Daemon(sys.argv[1]), Daemon(sys.argv[2])
    n = int(sys.argv[3]) if len(sys.argv) > 3 else 60
    rng = random.Random(int(sys.argv[4]) if len(sys.argv) > 4 else 1)
    same, total, refused, shown = (collections.Counter() for _ in range(4))

    def check(tool, args):
        x, y = a.call(tool, args), b.call(tool, args)
        d = f"{x[0]} / {y[0]}: {str(y[1])[:100]}" if x[0] == "ok" != y[0] else lacks(x[1], y[1]) if x[0] == "ok" else None
        total[tool] += 1
        same[tool] += d is None
        refused[tool] += x[0] == "error"
        if d and shown[tool] < 4:
            shown[tool] += 1
            print(f"LACKS {tool} {json.dumps(args)}\n     {d}")

    for tool in ("tool_profile", "get_repo_outline"):
        check(tool, {})
    for q in ("callers", "text", "file", "zzz"):
        check("tools_search", {"query": q})
    for r in a.call("graph_stats", {})[1]["repos"]:
        repo = r["repo"]
        check("get_repo_outline", {"repo": repo})
        names, files, ids = set(), set(), set()
        for q in "abcdefghijklmnoprstuvw":
            v = a.call("search_symbols", {"query": q, "repo": repo, "limit": 100})[1]
            strings(v, "name", names), strings(v, "path", files), strings(v, "id", ids)
            strings(a.call("find_files", {"query": q, "repo": repo, "limit": 100})[1], "path", files)
        names, files, ids = sorted(names), sorted(files), sorted(ids)
        for _ in range(n):
            s, s2, f = rng.choice(names), rng.choice(names), rng.choice(files)
            sym = rng.choice(ids) if ids and rng.random() < 0.5 else s
            at = {"repo": repo}
            check("get_symbol", {"id": sym, "detail": rng.choice(["brief", "full"]), "compact": rng.random() < 0.2, **at})
            check("get_symbol_source", {"id": sym, "context_lines": rng.randint(0, 5), **at})
            for t in ("get_callers", "find_usages", "find_implementations"):
                check(t, {"id": sym, "limit": rng.randint(1, 60), "compact": rng.random() < 0.3, "exclude_tests": rng.random() < 0.3, **at})
            check("find_usages", {"id": sym, "group_by": "file", **at})
            check("find_overrides", {"id": sym, "direction": rng.choice(["children", "parents"]), **at})
            for t in ("get_dependencies", "get_dependents"):
                check(t, {"id": f if rng.random() < 0.5 else sym, "depth": rng.randint(1, 3), **at})
            check("get_call_chain", {"id": sym, "depth": rng.randint(1, 4), "limit": rng.randint(5, 80), **at})
            for t in ("get_editing_context", "get_file_summary", "read_file"):
                check(t, {"path": f, "compact": rng.random() < 0.3, **at})
            check("read_file", {"path": f, "offset": rng.randint(1, 60), "limit": rng.randint(1, 90), "max_chars": rng.randint(50, 5000), **at})
            check("search_symbols", {"query": s[: rng.randint(1, 9)], "limit": rng.randint(1, 30), "compact": rng.random() < 0.3, **at})
            check("search_symbols", {"query": s, "kind": rng.choice(["function", "method", "struct"]), "path": f.split("/")[0], **at})
            check("search_text", {"query": s[:4] + ".*" + s[4:6], "regexp": True, "limit": 10000, **at})
            check("find_files", {"query": f.rsplit("/", 1)[-1][: rng.randint(2, 8)], **at})
            check("find_files", {"glob": "**/*." + f.rsplit(".", 1)[-1], **at})
            # High limits, because the two rank similar files a little differently.
            check("search_text", {"query": s, "limit": 10000, **at})
            for t in ("explore", "smart_context"):
                check(t, {"task": f"{s} {s2} config", **at})
    print(f"{'':24} complete  incomplete  (of them, refused calls)")
    for t in [*sorted(total), None]:
        i, n, e = (c[t] if t else sum(c.values()) for c in (same, total, refused))
        print(f"{t or 'all':24} {i:8} {n - i:11} {e:10}")
    sys.exit(total != same)


main()
