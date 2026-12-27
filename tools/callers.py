#!/usr/bin/env python3
"""Checks `get_callers` against what a compiler says.

usage: callers.py DAEMON_DIR REPO SCIP_FILE [PREFIX] [FUNCTIONS] [SEED]

SCIP_FILE comes from `rust-analyzer scip`, `scip-go` or `scip-typescript`, run in REPO/PREFIX. For
random functions that have callers, compares the call sites it lists with the symbols that the
daemon names as direct callers. A call site is found when it lies in a named symbol; a named symbol
is wrong when no call site lies in it. Functions that share one name in the SCIP file are left out,
since nobody can tell whose callers those are.
"""
import collections, json, os, random, re, socket, sys


def varint(b, i):
    r = s = 0
    while True:
        c = b[i]
        i += 1
        r |= (c & 127) << s
        s += 7
        if c < 128:
            return r, i


def fields(b):
    """The fields of a protobuf message."""
    i = 0
    while i < len(b):
        k, i = varint(b, i)
        if k & 7 == 2:
            n, i = varint(b, i)
            yield k >> 3, b[i : i + n]
            i += n
        elif k & 7 == 0:
            v, i = varint(b, i)
            yield k >> 3, v
        else:
            n = 4 if k & 7 == 5 else 8
            yield k >> 3, b[i : i + n]
            i += n


def read(path):
    """Where each symbol is defined and used: file and range."""
    defs, twice, uses = {}, set(), collections.defaultdict(list)
    for f, doc in fields(memoryview(open(path, "rb").read())):
        if f != 2:
            continue
        doc = list(fields(doc))
        file = next(bytes(v).decode() for g, v in doc if g == 1)
        for g, occurrence in doc:
            if g != 2:
                continue
            at, name, role = None, None, 0
            for h, v in fields(occurrence):
                if h == 1:
                    at, i = [], 0
                    while i < len(v):
                        x, i = varint(v, i)
                        at.append(x)
                elif h == 2:
                    name = bytes(v).decode()
                elif h == 3:
                    role = v
                elif h == 8 and not at:
                    q = dict(fields(v))
                    at = [q.get(k, 0) for k in (1, 2, 3)]
            if not name or name.startswith("local ") or not at:
                continue
            if role & 1:
                if defs.setdefault(name, (file, at)) != (file, at):
                    twice.add(name)
            else:
                uses[name].append((file, at))
    return {k: v for k, v in defs.items() if k not in twice}, uses


def cases(repo, prefix, scip):
    defs, uses = read(scip)
    texts = {}

    def line(file, n):
        if file not in texts:
            path = os.path.join(repo, file)
            texts[file] = open(path, errors="replace").read().split("\n") if os.path.exists(path) else []
        return texts[file][n] if n < len(texts[file]) else ""

    for name, (file, at) in sorted(defs.items()):
        file = os.path.join(prefix, file)
        text = line(file, at[0])
        word, before = text[at[1] : at[2] if len(at) == 3 else None], text[: at[1]]
        value = re.search(r"(\bconst|\blet)\s+$", before) and re.search(r"=>|function", text)
        if not re.fullmatch(r"\w+", word) or not (value or re.search(r"(\bfn|\bfunc|\bfunction\*?)\s*(\([^)]*\)\s*)?$", before)):
            continue
        sites = set()
        for g, q in uses.get(name, []):
            g = os.path.join(prefix, g)
            t = line(g, q[0])
            called = re.match(r"\s*(::<.*?>+)?\s*(<[^()]*>)?\(", t[q[2] if len(q) == 3 else len(t) :])
            if called or t[: q[1]].rstrip().endswith("<"):
                sites.add((g, q[0] + 1))
        if sites:
            yield file, at[0] + 1, word, sorted(sites)


def main():
    folder, repo, scip = sys.argv[1:4]
    prefix = sys.argv[4] if len(sys.argv) > 4 else ""
    n, seed = (int(sys.argv[i]) if len(sys.argv) > i else d for i, d in ((5, 150), (6, 1)))
    s = socket.socket(socket.AF_UNIX)
    s.connect(folder + "/rgraphd.sock")
    f = s.makefile("rb")

    def ask(tool, **args):
        q = {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": args}}
        s.sendall(json.dumps(q).encode() + b"\n")
        r = json.loads(f.readline())["result"]
        return {} if r["isError"] else json.loads(r["content"][0]["text"])

    name = os.path.basename(os.path.abspath(repo))
    some = list(cases(repo, prefix, scip))
    random.Random(seed).shuffle(some)
    found = total = right = named = exact = 0
    for file, line, word, sites in some[:n]:
        here = [x for x in ask("get_file_summary", path=file, repo=name).get("symbols", [])
                if x["name"] == word and x["start_line"] - 1 <= line <= x["end_line"]]
        id = max(here, key=lambda x: x["start_line"])["id"] if here else f"{file}::{word}"
        callers = [c for c in ask("get_callers", id=id, repo=name, depth=1, limit=500).get("nodes", []) if c["id"] != id]
        inside = lambda c, at: c["file"] == at[0] and c["start_line"] <= at[1] <= c["end_line"]
        hit = sum(any(inside(c, at) for c in callers) for at in sites)
        ok = sum(any(inside(c, at) for at in sites) for c in callers)
        found, total, right, named = found + hit, total + len(sites), right + ok, named + len(callers)
        exact += hit == len(sites) and ok == len(callers)
    r, p = found / total, right / max(named, 1)
    print(f"{min(n, len(some))} of {len(some)} functions: found {r:.1%} of {total} call sites, "
          f"{p:.1%} of {named} callers right, F1 {2 * r * p / (r + p):.1%}, no mistake in {exact / min(n, len(some)):.0%}")


main()
