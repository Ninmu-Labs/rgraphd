#!/usr/bin/env python3
"""Times two builds of rgraphd against each other, taking turns.

usage: bench.py RUST_BINARY BLOOD_BINARY WORK_DIR REPO...

Three parts: `track` from nothing without a daemon, the same inside a daemon, and the latency of
each tool on a daemon that tracks all repositories. WORK_DIR must not exist; it is removed after.
"""
import json, os, shutil, socket, statistics, subprocess, sys, time

ROUNDS = 5
CALLS = 150


def daemon(binary, dir):
    p = subprocess.Popen([binary, "daemon", "--dir", dir, "--threads", "2"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    while True:
        s = socket.socket(socket.AF_UNIX)
        try:
            s.connect(dir + "/rgraphd.sock")
            return p, s, s.makefile("rb")
        except OSError:
            s.close()
            time.sleep(0.01)


def request(s, f, method, params):
    s.sendall(json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).encode() + b"\n")
    return f.readline()


def memory(pid, key):
    for line in open(f"/proc/{pid}/status"):
        if line.startswith(key):
            return int(line.split()[1]) / 1024


def main():
    rust, blood, work, repos = sys.argv[1], sys.argv[2], sys.argv[3], [os.path.abspath(r) for r in sys.argv[4:]]
    builds = {"rust": rust, "blood": blood}
    os.makedirs(work)
    alone, inside, info = {k: [] for k in builds}, {k: [] for k in builds}, {}
    for _ in range(ROUNDS):
        for k, b in builds.items():
            for kind, out in (("alone", alone), ("inside", inside)):
                d = f"{work}/{k}"
                shutil.rmtree(d, ignore_errors=True)
                os.sync()
                if kind == "alone":
                    t = time.perf_counter()
                    for r in repos:
                        subprocess.run([b, "track", r, "--dir", d, "--threads", "2"], check=True, stdout=subprocess.DEVNULL)
                    out[k].append(time.perf_counter() - t)
                    continue
                os.makedirs(d)
                p, s, f = daemon(b, d)
                t = time.perf_counter()
                for r in repos:
                    assert b'"result"' in request(s, f, "rgraphd/track", {"path": r, "name": os.path.basename(r)})
                out[k].append(time.perf_counter() - t)
                disk = sum(os.path.getsize(os.path.join(a, x)) for a, _, c in os.walk(d) for x in c if not x.endswith(".sock"))
                info[k] = (memory(p.pid, "VmRSS"), memory(p.pid, "VmHWM"), disk / 1e6)
                request(s, f, "rgraphd/shutdown", {})
                p.wait()

    def row(name, a, b, unit):
        print(f"{name:34} {a:10.3f} {b:10.3f} {unit:3} {100 * (1 - b / a):+6.0f}%")

    print(f"{'':34} {'rust':>10} {'blood':>10}      less")
    for name, v in (("track, no daemon", alone), ("track, in the daemon", inside)):
        row(name, *(statistics.median(v[k]) for k in builds), "s")
        print("   ", {k: [round(x, 2) for x in sorted(v[k])] for k in builds})
    for i, name in enumerate(("memory after indexing", "peak memory", "disk")):
        row(name, info["rust"][i], info["blood"][i], "MB")

    big = os.path.basename(repos[-1])
    open_daemons = {k: daemon(b, f"{work}/{k}") for k, b in builds.items()}
    s, f = open_daemons["rust"][1:]
    ask = lambda t, a: json.loads(json.loads(request(s, f, "tools/call", {"name": t, "arguments": a}))["result"]["content"][0]["text"])
    hit = ask("search_symbols", {"query": "deploy", "repo": big, "kind": "function", "limit": 1})["results"][0]
    calls = [("graph_stats", {}), ("tool_profile", {}), ("get_repo_outline", {"repo": big}), ("find_files", {"query": "mod.rs", "repo": big})]
    calls += [("search_symbols", {"query": "Deployment", "repo": big}), ("search_symbols", {"query": "deploy container health"})]
    calls += [(t, {"id": hit["id"], "repo": big}) for t in ("get_symbol", "get_symbol_source", "get_callers", "get_call_chain", "find_usages")]
    calls += [(t, {"path": hit["file"], "repo": big}) for t in ("get_editing_context", "get_file_summary", "read_file")]
    calls += [("search_text", {"query": "pub struct", "repo": big}), ("search_text", {"query": "fn .*health", "regexp": True, "repo": big})]
    calls += [(t, {"task": "deploy container health", "repo": big}) for t in ("explore", "smart_context")]
    for tool, args in calls:
        ms = {k: [] for k in builds}
        for i in range(CALLS):
            for k, (_, s, f) in open_daemons.items():
                t = time.perf_counter()
                r = request(s, f, "tools/call", {"name": tool, "arguments": args})
                if i >= 10:
                    ms[k].append(1000 * (time.perf_counter() - t))
                elif b'"isError":false' not in r:
                    sys.exit(f"{tool} failed on {k}: {r[:300]}")
        row(tool + " " + str(args.get("query", args.get("task", "")))[:18], *(statistics.median(ms[k]) for k in builds), "ms")
    for p, s, f in open_daemons.values():
        request(s, f, "rgraphd/shutdown", {})
        p.wait()
    shutil.rmtree(work)


main()
