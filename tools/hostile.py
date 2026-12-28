#!/usr/bin/env python3
"""Tries to break a daemon: odd source files, arguments, repositories, stores and worktrees.

usage: hostile.py RGRAPHD   (the binary; works in a temporary directory)
"""
import glob, json, os, shutil, socket, subprocess as sp, sys, tempfile, time

B = os.path.abspath(sys.argv[1])
TOP = tempfile.mkdtemp(prefix="rgd-")  # short, as a socket's path has at most 107 bytes
bad = 0


def check(name, ok, seen=""):
    global bad
    bad += not ok
    print(("ok   " if ok else "FAIL ") + name + ("" if ok else f"   {str(seen)[:300]}"), flush=True)


def git(d, *a):
    sp.run(["git", "-C", d, "-c", "user.name=t", "-c", "user.email=t@example.com", *a], check=True, capture_output=True)


def repo(name, files, *init):
    d = f"{TOP}/{name}"
    os.makedirs(d)
    git(d, "init", "-q", *init)
    for f, text in files.items():
        os.makedirs(os.path.dirname(f"{d}/{f}"), exist_ok=True)
        open(f"{d}/{f}", "w").write(text)
    git(d, "add", "-A")
    git(d, "commit", "-qm", "1")
    return d


class Daemon:
    def __init__(self, name):
        self.dir = f"{TOP}/{name}"
        self.start()

    def start(self):
        self.p = sp.Popen([B, "daemon", "--dir", self.dir], stdout=sp.DEVNULL, stderr=sp.DEVNULL)
        end = time.time() + 20
        while time.time() < end:
            try:
                self.s = socket.socket(socket.AF_UNIX)
                self.s.settimeout(20)
                self.s.connect(self.dir + "/rgraphd.sock")
                self.f = self.s.makefile("rb")
                return
            except OSError:
                time.sleep(0.02)
        raise SystemExit("the daemon didn't start")

    def track(self, d, *a):
        return sp.run([B, "track", d, "--dir", self.dir, *a], capture_output=True, text=True)

    def ask(self, tool, **args):
        q = {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": args}}
        self.s.sendall(json.dumps(q).encode() + b"\n")
        r = json.loads(self.f.readline())["result"]
        t = r["content"][0]["text"]
        return t if r["isError"] else json.loads(t)

    def alive(self):
        return self.p.poll() is None

    def stop(self):
        sp.run([B, "stop", "--dir", self.dir], capture_output=True)
        self.p.wait(10)


BASE = {
    "src/lib.rs": "// one\n// two\n// three\npub fn add_numbers(a: u64) -> u64 { a }\npub fn other() {}\n",
    "src/user.rs": "use crate::add_numbers;\npub fn user() { add_numbers(1); }\n",
    "src/more.rs": "use crate::add_numbers;\npub fn more() { add_numbers(2); }\n",
}

try:
    # Deep nesting, committed and in a worktree.
    n = 60000
    deep = {
        "py": 'x = ' + '"a"+' * n + '"a"\n', "py2": "x = " + "[" * n + "]" * n, "rs": "mod a{" * n + "}" * n,
        "rs2": "fn f() { let x = " + "1+" * n + "1; }", "rs3": "fn f() { x" + ".f()" * n + "; }",
        "rs4": "fn f() { " + "if a {} else " * n + "{} }", "rs5": "fn f() { m!(" + "(" * n + ")" * n + ") }",
        "js": "function a(){" * n + "}" * n, "js2": "x" + ".f()" * n, "js3": "import " + "{" * n, "go": "package a\nvar x = " + '"a"+' * n + '"a"\n',
        "ex": "x " + "|> f() " * n, "ts": "type A = " + "B<" * n + "C" + ">" * n, "blood": "fn f() { " + "(" * n + ")" * n + " }", "tsx": "let a = " + "<a>" * n,
    }
    d = Daemon("d")
    r = repo("deep", {f"{k}.{k.rstrip('12345')}": v for k, v in deep.items()} | {"good.rs": "pub fn good() {}\n"})
    t = d.track(r)
    check("deeply nested files", t.returncode == 0 and d.alive(), t.stdout + t.stderr)
    base = repo("base", BASE)
    check("tracks a repository", d.track(base).returncode == 0)
    view = {"worktree": base}
    for k, v in deep.items():
        if k in ("rs", "js", "py", "rs3"):
            open(f"{base}/src/more.rs", "w").write(v)
            d.ask("find_usages", id="add_numbers", view=view)
    check("deeply nested edits in a worktree", d.alive())
    git(base, "checkout", "-q", ".")

    # Numbers and strings.
    tools = [x["name"] for x in json.loads(json.dumps(d.ask("tools_search", query="", max_results=99)))["tools"]] if isinstance(d.ask("tools_search", query="", max_results=99), dict) else []
    tools = tools or ["explore", "smart_context", "search_symbols", "search_text", "find_usages", "get_callers", "get_symbol_source", "read_file", "find_files"]
    for tool in tools:
        for v in (0, -1, 1 << 40, 1 << 61, 1 << 62, (1 << 64) - 1, 1 << 70, 1e300, "x", None, [], {}):
            for k in ("max_symbols", "token_budget", "limit", "depth", "context_lines", "offset", "max_chars", "max_results"):
                d.ask(tool, task="add numbers", query="add numbers", id="add_numbers", path="src/lib.rs", **{k: v})
        for v in ("", "\0", "é" * 5000, "a " * 20000, "::", "/", "..", "[", "(" * 500, "**/" * 200):
            for k in ("task", "query", "id", "path", "repo", "glob", "kind", "group_by"):
                d.ask(tool, **({"task": "add", "query": "add", "id": "add_numbers", "path": "src/lib.rs", "regexp": True} | {k: v}))
        if not d.alive():
            break
    check("odd arguments", d.alive(), tool)

    # Files that never end.
    os.mkfifo(f"{TOP}/pipe")
    start = time.time()
    for p in (f"{TOP}/pipe", "/dev/zero", "/dev/tty", TOP):
        a = d.ask("read_file", path=p)
        check(f"read_file refuses {os.path.basename(p)}", isinstance(a, str), a)
    check("and answers at once", time.time() - start < 2 and d.alive())

    # Names.
    twin = f"{TOP}/x/base"
    os.makedirs(f"{TOP}/x")
    shutil.copytree(repo("only", {"o.rs": "pub fn only_other() {}\n"}), twin)
    t = d.track(twin)
    check("another repository with the same name", t.returncode != 0 and "already tracked" in t.stderr, t.stdout + t.stderr)
    check("under its own name", d.track(twin, "--name", "twin").returncode == 0 and d.ask("search_symbols", query="only_other")["count"] == 1)
    for name in ("../../esc", "a/b", "n" * 300, ""):
        check(f"the name {name[:12]!r}", d.track(twin, "--name", name).returncode != 0)
    empty = f"{TOP}/empty"
    os.makedirs(empty)
    git(empty, "init", "-q")
    t = d.track(empty)
    check("a repository without a commit", t.returncode != 0 and "no commit" in t.stderr, t.stderr)
    t = d.track(repo("s256", {"a.rs": "fn a() {}\n"}, "--object-format=sha256"))
    check("a SHA-256 repository", t.returncode != 0 and "SHA-256" in t.stderr, t.stdout + t.stderr)
    names = sorted(x["name"] for x in json.load(open(f"{d.dir}/repos.json")))
    check("keeps only what it indexed", names == ["base", "deep", "twin"], names)

    # Worktree views.
    count = lambda tool="find_usages", id="add_numbers", **v: d.ask(tool, id=id, repo="base", view={"worktree": v.get("at", base)})["count"]
    time.sleep(2.1)
    full = count()
    check("usages with a view", full == count(at=base + "/src") == count(at=base + "/.git") and full > 0, (full, count(at=base + "/src"), count(at=base + "/.git")))
    open(f"{base}/src/user.rs", "a").write("// a comment\n")
    open(f"{base}/src/lib.rs", "w").write("// new\n" * 8 + BASE["src/lib.rs"])
    open(f"{base}/src/more.rs", "a").write("pub fn extra() { add_numbers(3); }\n")
    time.sleep(2.1)
    a = d.ask("get_callers", id="add_numbers", repo="base", view=view, depth=1)
    ids = sorted(x["id"].split("::")[-1] for x in a["nodes"])
    check("callers in edited files", ids == ["extra", "more", "user"], ids)
    check("with the calling line", all("add_numbers" in x.get("code", "") for x in a["nodes"]), a["nodes"])
    for v in ({}, {"view": view}):
        a = d.ask("get_symbol_source", id="add_numbers", repo="base", context_lines=0, **v)
        check("source after lines moved", a["start_line"] == 12 and "fn add_numbers" in a["source"], a)
    a = d.ask("explore", task="add numbers", repo="base")
    check("and in explore", any("fn add_numbers" in x.get("source", "") for x in a["symbols"]), a["symbols"][:1])
    git(base, "checkout", "-q", ".")
    git(base, "update-index", "--split-index")
    time.sleep(2.1)
    check("a split index", count() == full, count())
    git(base, "update-index", "--no-split-index")
    git(base, "sparse-checkout", "init", "--cone", "--sparse-index")
    time.sleep(2.1)
    check("a sparse index", count() == full, count())
    git(base, "sparse-checkout", "disable")
    os.symlink("/etc/passwd", f"{base}/link.txt")
    git(base, "add", "-A")
    git(base, "commit", "-qm", "link")
    time.sleep(2.5)
    a = d.ask("search_text", query="root", repo="base", view=view)
    check("links out of the repository stay closed", a["count"] == 0, a)
    sp.run(["git", "clone", "-q", "--bare", base, f"{TOP}/hub.git"], check=True)
    sp.run(["git", "-C", f"{TOP}/hub.git", "worktree", "add", "-q", f"{TOP}/hubtree"], check=True, capture_output=True)
    t = d.track(f"{TOP}/hub.git", "--name", "hub")
    check("tracks a bare repository", t.returncode == 0, t.stderr)
    open(f"{TOP}/hubtree/src/more.rs", "a").write("pub fn extra() { add_numbers(3); }\n")
    a = d.ask("get_callers", id="add_numbers", repo="hub", view={"worktree": f"{TOP}/hubtree"}, depth=1)
    check("a worktree of a bare repository", isinstance(a, dict) and a["count"] == 3, a)

    # More clients than descriptors.
    d.stop()
    d.p = sp.Popen(["bash", "-c", f"ulimit -n 64; exec {B} daemon --dir {d.dir}"], stdout=sp.DEVNULL, stderr=sp.DEVNULL)
    time.sleep(1.5)
    many = []
    for _ in range(200):
        c = socket.socket(socket.AF_UNIX)
        c.setblocking(False)
        try:
            c.connect(d.dir + "/rgraphd.sock")
        except OSError:
            pass
        many.append(c)
    cpu = lambda: sum(int(x) for x in open(f"/proc/{d.p.pid}/stat").read().rsplit(")", 1)[1].split()[11:13]) / os.sysconf("SC_CLK_TCK")
    before = cpu()
    time.sleep(2)
    check("rests when descriptors run out", cpu() - before < 0.5, cpu() - before)
    for c in many:
        c.close()
    time.sleep(0.3)
    s = socket.socket(socket.AF_UNIX)
    s.connect(d.dir + "/rgraphd.sock")
    d.s, d.f = s, s.makefile("rb")
    check("and goes on afterwards", d.ask("search_symbols", query="good")["count"] == 1)
    d.stop()

    # The store: who may read it, damage, and several writers.
    check("the store is private", os.stat(d.dir).st_mode & 0o777 == 0o700, oct(os.stat(d.dir).st_mode))
    seg = max(glob.glob(f"{d.dir}/text/*.seg"), key=os.path.getsize)
    b = bytearray(open(seg, "rb").read())
    b[-40] ^= 8
    open(seg, "wb").write(b)
    d.start()
    check("a damaged text index is replaced", d.ask("search_text", query="only_other")["count"] == 1 and d.ask("search_text", query="add_numbers")["count"] > 0)
    d.stop()
    many = [repo(f"par{k}", {f"f{i}.rs": f"pub fn par{k}_{i}() {{}}\n" for i in range(150)}) for k in range(4)]
    ps = [sp.Popen([B, "track", r, "--dir", f"{TOP}/dp"], stdout=sp.DEVNULL) for r in many]
    check("four commands at once", [p.wait(60) for p in ps] == [0] * 4)
    e = Daemon("dp")
    got = [e.ask("search_text", query=f"par{k}_{i}")["count"] for k in range(4) for i in (0, 77, 149)]
    check("keep all four", got == [1] * 12, got)
    e.stop()
finally:
    sp.run(["pkill", "-f", f"daemon --dir {TOP}/"])
    shutil.rmtree(TOP, ignore_errors=True)
print("failed:", bad)
sys.exit(bad > 0)
