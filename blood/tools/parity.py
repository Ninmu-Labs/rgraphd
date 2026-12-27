#!/usr/bin/env python3
"""Compares the answers of two running daemons, call by call.

usage: parity.py RUST_DIR BLOOD_DIR [CALLS_PER_REPO] [SEED]

Both must track the same repositories at the same commits. Arguments come from the first daemon's
own answers, so the calls are about symbols and files that exist.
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


def diff(a, b, at=""):
    if type(a) != type(b) and not (isinstance(a, (int, float)) and isinstance(b, (int, float))):
        return f"{at}: {str(a)[:80]!r} / {str(b)[:80]!r}"
    if isinstance(a, dict):
        if a.keys() != b.keys():
            return f"{at}: keys {sorted(a.keys() ^ b.keys())}"
        for k in a:
            if d := diff(a[k], b[k], f"{at}.{k}"):
                return d
    elif isinstance(a, list):
        for i, (x, y) in enumerate(zip(a, b)):
            if d := diff(x, y, f"{at}[{i}]"):
                return d
        if len(a) != len(b):
            return f"{at}: length {len(a)} / {len(b)}"
    elif a != b:
        return f"{at}: {str(a)[:80]!r} / {str(b)[:80]!r}"


def ranked(v):
    """What must be equal when only the order among equal scores differs."""
    if isinstance(v, list) and v and all(isinstance(x, dict) and "score" in x for x in v):
        low = min(x["score"] for x in v)
        # Of the results with the lowest score, the limit may have cut any.
        return [[x["score"] for x in v], sorted(json.dumps(x, sort_keys=True) for x in v if x["score"] > low)]
    if isinstance(v, dict):
        return {k: ranked(x) for k, x in v.items()}
    return [ranked(x) for x in v] if isinstance(v, list) else v


def loose(tool, a, b):
    """True when the answers have the same content, apart from orders that the Rust build leaves open."""
    if tool in ("search_symbols", "explore", "smart_context"):
        a, b = dict(a), dict(b)
        if len(a.get("lines", [])) != len(b.get("lines", [])):
            return False
        a.pop("lines", None), b.pop("lines", None)  # Without scores; `check` compares the long form.
        # Neighbours follow the order of the symbols, and so does which of them get their source.
        for v in (a, b):
            for x in v.get("symbols", []) + v.get("focus_symbols", []):
                x.pop("source", None)
        a.pop("neighbors", None), b.pop("neighbors", None)
        return ranked(a) == ranked(b)
    if tool == "get_editing_context":
        x, y = a.pop("external_callers"), b.pop("external_callers")
        return a == b and len(x) == len(y) and (len(x) == 30 or sorted(x) == sorted(y))
    if tool == "get_repo_outline":
        key = lambda r: r["repo"]
        return sorted(a["repos"], key=key) == sorted(b["repos"], key=key)
    if tool == "search_text":
        x, y = ([json.dumps(m, sort_keys=True) for m in v["matches"]] for v in (a, b))
        # Both stop at 1,000 matches, which may be in the middle of equally good files.
        return a["count"] == b["count"] and (a["count"] == 1000 or sorted(x) == sorted(y))
    return False


def main():
    a, b = Daemon(sys.argv[1]), Daemon(sys.argv[2])
    n = int(sys.argv[3]) if len(sys.argv) > 3 else 60
    rng = random.Random(int(sys.argv[4]) if len(sys.argv) > 4 else 1)
    same, order, total, refused, shown = (collections.Counter() for _ in range(5))

    def check(tool, args):
        if tool == "search_symbols" and args.get("compact"):
            check(tool, {**args, "compact": False})
        x, y = a.call(tool, args), b.call(tool, args)
        d = None if x == y else f"{x[0]}/{y[0]} {diff(x[1], y[1])}"
        total[tool] += 1
        same[tool] += d is None
        refused[tool] += x[0] == "error"
        if d and x[0] == y[0] == "ok" and loose(tool, x[1], y[1]):
            order[tool] += 1
        elif d and shown[tool] < 3:
            shown[tool] += 1
            print(f"DIFF {tool} {json.dumps(args)}\n     {d}")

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
    print(f"{'':24} identical  other order  different  (of them, refused calls)")
    for t in [*sorted(total), None]:
        i, o, n, e = (c[t] if t else sum(c.values()) for c in (same, order, total, refused))
        print(f"{t or 'all':24} {i:9} {o:12} {n - i - o:10} {e:10}")
    sys.exit(sum(total.values()) != sum(same.values()) + sum(order.values()))


main()
