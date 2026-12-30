#!/usr/bin/env python3
"""Tests `rgraphd serve-bare` over HTTP: its answers, its limits, and clients that misbehave.

usage: serve.py RGRAPHD   (the binary; works in a temporary directory; needs git)
"""
import base64, hashlib, json, os, random, shutil, socket, subprocess as sp, sys, tempfile, threading, time

B = os.path.abspath(sys.argv[1])
TOP = tempfile.mkdtemp(prefix="rgraphd-serve-")
ENV = {k: v for k, v in os.environ.items() if not k.startswith("RGRAPHD_")}
EMPTY = {"sha1": "4b825dc642cb6eb9a060e54bf8d69288fbee4904", "sha256": "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321"}
ROUTES = ["/v1/index-ref", "/v1/impact", "/v1/hunk-symbols", "/v1/ingest-scip"]
bad = 0


def check(name, ok, seen=""):
    global bad
    bad += not ok
    print(("ok   " if ok else "FAIL ") + name + ("" if ok else f"   {str(seen)[:400]}"), flush=True)


def git(d, *a):
    r = sp.run(["git", "-C", d, "-c", "user.name=t", "-c", "user.email=t@example.com", *a], check=True, capture_output=True, text=True)
    return r.stdout.strip()


def write(d, files):
    for f, text in files.items():
        os.makedirs(os.path.dirname(f"{d}/{f}") or ".", exist_ok=True)
        with open(f"{d}/{f}", "wb") as out:
            out.write(text if isinstance(text, bytes) else text.encode())


FILES = {
    "Cargo.toml": "[package]\nname = 'bare-fixture'\nversion = '0.1.0'\n",
    "src/lib.rs": "pub fn changed() -> i32 { 1 }\npub fn stable() -> i32 { 5 }\npub mod caller;\n",
    "src/caller.rs": "pub fn caller() -> i32 { crate::changed() }\n",
    "tests/caller_test.rs": "use bare_fixture::caller::caller;\n#[test]\nfn caller_test() { caller(); }\n",
    "src/math.ts": "export function add() { return 1; }\nexport function stable() { return 5; }\n",
    "src/math.test.ts": "import { add } from './math';\nexport function adds() { return add(); }\n",
    "src/imports.ts": "import { add as alias } from './math';\nexport function untouched() {}\n",
    "src/module-only.ts": "import './math';\n",
    "src/barrel.ts": "export { add } from './math';\n",
    "src/barrel-user.ts": "import { add } from './barrel';\n",
    "src/other.ts": "export function add() {}\n",
    "src/unrelated.ts": "import { add } from './other';\n",
    "src/rust_imports.rs": "use crate::changed;\npub fn untouched() {}\n",
}


class Fixture:
    """A bare repository with two commits, one more outside of the server's directory, and a link to it."""

    def __init__(self, name, fmt="sha1"):
        self.dir = f"{TOP}/{name}"
        self.work, self.repos = self.dir + "/work", self.dir + "/repos"
        os.makedirs(self.work)
        os.makedirs(self.repos)
        git(self.work, "init", "-q", f"--object-format={fmt}")
        write(self.work, FILES)
        self.base = self.commit("base")
        write(self.work, {"src/lib.rs": FILES["src/lib.rs"].replace("1", "2"), "src/math.ts": FILES["src/math.ts"].replace("1", "2")})
        self.head = self.commit("head")
        git(self.work, "clone", "-q", "--bare", ".", self.repos + "/fixture.git")
        git(self.work, "clone", "-q", "--bare", ".", self.dir + "/outside.git")
        os.symlink(self.dir + "/outside.git", self.repos + "/escape.git")

    def commit(self, message):
        git(self.work, "add", "-A")
        git(self.work, "commit", "-qm", message)
        return git(self.work, "rev-parse", "HEAD")

    def push(self, files, gone=()):
        write(self.work, files)
        for f in gone:
            os.remove(f"{self.work}/{f}")
        oid = self.commit("more")
        git(self.work, "push", "-q", self.repos + "/fixture.git", "HEAD:refs/heads/more", "-f")
        return oid


class Server:
    def __init__(self, dir, repos, *options, listen="127.0.0.1:0", cache=None):
        self.cache = cache or dir + "/cache"
        write(dir, {"token": "test-token\n"})
        self.log = open(dir + "/log", "ab")
        self.p = sp.Popen([B, "serve-bare", "--repos-root", repos, "--listen", listen, "--cache-dir", self.cache, "--token-file", dir + "/token", *options],
                          stdout=sp.PIPE, stderr=self.log, text=True, env=ENV)
        line = self.p.stdout.readline()
        assert line.startswith("Listening on "), line
        self.host, port = line[len("Listening on "):].strip().rsplit(":", 1)
        self.host, self.port = self.host.strip("[]"), int(port)

    def connect(self, timeout=15):
        return socket.create_connection((self.host, self.port), timeout=timeout)

    def raw(self, data, timeout=15):
        """The whole answer to these bytes, whatever they are."""
        s = self.connect(timeout)
        try:
            s.sendall(data)
        except OSError:
            pass
        return everything(s)

    def call(self, method, path, body, token="test-token", headers=""):
        body = body if isinstance(body, bytes) else json.dumps(body).encode()
        auth = f"Authorization: Bearer {token}\r\n" if token else ""
        r = self.raw(f"{method} {path} HTTP/1.1\r\nHost: x\r\nContent-Length: {len(body)}\r\n{auth}{headers}\r\n".encode() + body)
        head, _, text = r.partition(b"\r\n\r\n")
        return (int(head.split()[1]), json.loads(text)) if head else (0, None)

    def post(self, path, body):
        return self.call("POST", path, body)

    def alive(self):
        return self.p.poll() is None and self.call("GET", "/healthz", b"", None) == (200, {"status": "ok"})

    def rss(self):
        return next(int(x.split()[1]) // 1024 for x in open(f"/proc/{self.p.pid}/status") if x.startswith("VmRSS"))

    def stop(self):
        self.p.kill()
        self.p.wait()
        self.p.stdout.close()
        self.log.close()


def everything(s):
    out = b""
    try:
        while True:
            b = s.recv(65536)
            if not b:
                break
            out += b
    except OSError:
        pass
    s.close()
    return out


def status(r):
    return int(r.split()[1]) if r else 0


def ask(f, base, head, *paths, id="fixture"):
    return {"repo_id": id, "storage_path": "fixture.git", "base_oid": base, "head_oid": head, "changed_files": list(paths)}


def commit(oid, id="fixture", path="fixture.git"):
    return {"repo_id": id, "storage_path": path, "commit_oid": oid}


def scip(s, oid, data, id="fixture"):
    return s.post("/v1/ingest-scip", {"repo_id": id, "commit_oid": oid, "scip_base64": base64.b64encode(data).decode()})


def command_line():
    h = sp.run([B, "serve-bare", "--help"], capture_output=True, text=True)
    check("serve-bare --help", h.returncode == 0 and "--max-concurrent-indexes" in h.stdout, h)
    d = TOP + "/cli"
    os.makedirs(d + "/repos")
    write(d, {"empty": "\n", "odd": "a b\n"})
    base = ["serve-bare", "--repos-root", d + "/repos", "--cache-dir", d + "/cache"]
    for name, args, word in [
        ("a public address needs a token", ["--listen", "0.0.0.0:0"], "--token-file"),
        ("so does a public IPv6 one", ["--listen", "[::]:0"], "--token-file"),
        ("an empty token", ["--listen", "127.0.0.1:0", "--token-file", d + "/empty"], "token"),
        ("a token with a space", ["--listen", "127.0.0.1:0", "--token-file", d + "/odd"], "token"),
        ("a missing token file", ["--listen", "127.0.0.1:0", "--token-file", d + "/none"], "token"),
        ("no address", [], "--listen"),
        ("a bad address", ["--listen", "nowhere"], "--listen"),
        ("no threads", ["--listen", "127.0.0.1:0", "--threads", "0"], "--threads"),
        ("too many threads", ["--listen", "127.0.0.1:0", "--threads", "257"], "--threads"),
        ("a huge budget", ["--listen", "127.0.0.1:0", "--max-disk-cache-mb", "18446744073709551615"], "--max-disk"),
        ("an unknown option", ["--listen", "127.0.0.1:0", "--what", "1"], "--what"),
    ]:
        r = sp.run([B, *base, *args], capture_output=True, text=True, timeout=10, env=ENV)
        check(f"refused: {name}", r.returncode == 1 and word in r.stderr and not r.stdout, r)
    env = {**ENV, "RGRAPHD_REPOS_ROOT": d + "/repos", "RGRAPHD_LISTEN": "127.0.0.1:0", "RGRAPHD_CACHE_DIR": d + "/env",
           "RGRAPHD_THREADS": "4", "RGRAPHD_REDB_CACHE_MB": "16"}
    p = sp.Popen([B, "serve-bare"], stdout=sp.PIPE, stderr=sp.DEVNULL, text=True, env=env)
    check("all settings from the environment", p.stdout.readline().startswith("Listening on 127.0.0.1:"))
    r = sp.run([B, "serve-bare"], capture_output=True, text=True, timeout=10, env=env)
    check("one server per cache directory", r.returncode == 1 and "in use" in r.stderr, r)
    p.kill()
    p.wait()


def answers(fmt):
    f = Fixture(fmt, fmt)
    s = Server(f.dir, f.repos)
    try:
        check(f"{fmt}: health check needs no token", s.call("GET", "/healthz", b"", None) == (200, {"status": "ok"}))
        check(f"{fmt}: everything else does", all(s.call("POST", r, b"null", t)[0] == 401 for r in ROUTES for t in (None, "wrong", "test-tokenx", "test-toke")))
        for path in ["../outside.git", "escape.git", "/etc", "", ".", "fixture.git/", "nothing.git", "fixture.git/objects", "a\\b", "a\0b"]:
            r = s.post("/v1/index-ref", commit(f.head, path=path))
            check(f"{fmt}: refuses the path {path!r}", r[0] == 400 and not os.path.exists(s.cache + "/fixture"), r)
        for id in ["", "a/b", "..", "a.b", "x" * 65, "é"]:
            check(f"{fmt}: refuses the name {id[:9]!r}", s.post("/v1/index-ref", commit(f.head, id=id))[0] == 400)
        for b in ["", "bad", "0" * 40, "0" * 64, EMPTY["sha256" if fmt == "sha1" else "sha1"], "1" * 40, "1" * 64, f.base[:-1], f.base + "0"]:
            r = s.post("/v1/impact", ask(f, b, f.head))
            check(f"{fmt}: refuses the base {b[:9]!r}, {len(b)} long, and indexes nothing", r[0] == 400 and not os.path.exists(s.cache + "/fixture"), r)

        code, r = s.post("/v1/index-ref", commit(f.head))
        check(f"{fmt}: indexes a commit", code == 200 and r["nodes"] > 5 and r["edges"] > 0 and r["files_indexed"] == 12 and r["commit_oid"] == f.head, r)
        t = time.time()
        code, r = s.post("/v1/impact", ask(f, f.base, f.head, "src/lib.rs", "src/math.ts"))
        took = time.time() - t
        check(f"{fmt}: impact in under a second", took < 1, took)
        check(f"{fmt}: changed symbols", code == 200 and r["changed_symbols"] == ["crate::changed", "src::math::add"], r)
        want = {
            "impacted_symbols": ["crate::caller::caller", "crate::tests::caller_test::caller_test", "src::math.test::adds", "crate::rust_imports::untouched", "src::imports::untouched"],
            "affected_files": ["src/lib.rs", "src/caller.rs", "tests/caller_test.rs", "src/math.ts", "src/math.test.ts", "src/rust_imports.rs",
                               "src/imports.ts", "src/module-only.ts", "src/barrel.ts", "src/barrel-user.ts"],
            "affected_targets": ["bare-fixture", "src/math.test.ts"],
        }
        for k, v in want.items():
            check(f"{fmt}: {k}", sorted(v) == sorted(r[k]), r)
            check(f"{fmt}: {k} are counted", r["totals"][k] == len(v) and r["truncated"][k] is False, r)
        upper = s.post("/v1/index-ref", commit(f.head.upper()))
        check(f"{fmt}: an id in capitals is the same commit", upper[0] == 200 and os.listdir(s.cache + "/fixture").count(f.head + ".csr") == 1, upper)
        code, r = s.post("/v1/impact", ask(f, f.base, f.head, "src/lib.rs", id="cold"))
        check(f"{fmt}: impact indexes by itself", code == 200 and os.path.isfile(f"{s.cache}/cold/{f.head}.csr"), r)
        code, r = s.post("/v1/impact", ask(f, EMPTY[fmt], f.head, "src/math.ts"))
        check(f"{fmt}: the empty tree is the base of a first push", code == 200 and r["changed_symbols"] == ["src::math::add", "src::math::stable"], r)

        for path, one, two in [("src/lib.rs", "crate::changed", "crate::stable"), ("src/math.ts", "src::math::add", "src::math::stable")]:
            q = {**commit(f.base), "file_path": path, "hunks": [{"start_line": 1, "end_line": 1}, {"start_line": 2, "end_line": 2}]}
            a = s.post("/v1/hunk-symbols", q)[1]["mappings"]
            b = s.post("/v1/hunk-symbols", {**q, "commit_oid": f.head})[1]["mappings"]
            h = "ast_hunk_sha256"
            check(f"{fmt}: hunks of {path}", b[0]["symbols"] == [one] and b[1]["symbols"] == [two] and a[0][h] != b[0][h] and a[1][h] == b[1][h], (a, b))
        line = b"pub fn stable() -> i32 { 5 }"
        name = b"crate::stable"
        d = hashlib.sha256(len(name).to_bytes(8, "big") + name + len(line).to_bytes(8, "big") + line + line + b"\n").hexdigest()
        q = {**commit(f.head), "file_path": "src/lib.rs", "hunks": [{"start_line": 2, "end_line": 2}]}
        check(f"{fmt}: the hash is the documented one", s.post("/v1/hunk-symbols", q)[1]["mappings"][0]["ast_hunk_sha256"] == d)
        for lo, hi in [(1, 999), (0, 1), (2, 1), (-1, 1), (1, 4), (1, 4294967296), (1.5, 2)]:
            check(f"{fmt}: refuses lines {lo} to {hi}", s.post("/v1/hunk-symbols", {**q, "hunks": [{"start_line": lo, "end_line": hi}]})[0] == 400)
        check(f"{fmt}: refuses 513 hunks, takes 512", [s.post("/v1/hunk-symbols", {**q, "hunks": [{"start_line": 1, "end_line": 3}] * n})[0] for n in (512, 513)] == [200, 400])
        check(f"{fmt}: refuses files it can't read", all(s.post("/v1/hunk-symbols", {**q, "file_path": p})[0] == 400 for p in ("Cargo.toml", "src/none.rs", "src", "../x.rs", "src//lib.rs")))
        check(f"{fmt}: alive", s.alive())
    finally:
        s.stop()


def changes():
    """What counts as a change, and what a change of files does."""
    f = Fixture("changes")
    s = Server(f.dir, f.repos)
    try:
        last = f.head
        steps = [
            ("an export taken away", {"src/math.ts": "function add() { return 2; }\nexport function stable() { return 5; }\n"}, [], ["src::math::add"], []),
            ("line ends don't count", {"src/math.ts": "function add() { return 2; }\r\nexport function stable() { return 5; }\r\n"}, [], [], []),
            ("moved code doesn't count", {"src/math.ts": "\n// hello\nfunction add() { return 2; }\nexport function stable() { return 5; }\n"}, [], [], []),
            ("a deleted file still reaches what used it", {}, ["src/math.ts"], ["src::math::add", "src::math::stable"], ["src/math.test.ts", "src/barrel.ts"]),
            ("a removed function reaches its callers", {"src/lib.rs": "pub fn stable() -> i32 { 5 }\npub mod caller;\n"}, [], ["crate::changed"], ["src/caller.rs", "tests/caller_test.rs"]),
            ("a field counts as its struct", {"src/lib.rs": "pub struct S { a: u8 }\npub mod caller;\n"}, [], ["crate::S", "crate::stable"], []),
            ("the same, one field more", {"src/lib.rs": "pub struct S { a: u8, b: u8 }\npub mod caller;\n"}, [], ["crate::S"], []),
        ]
        for name, files, gone, changed, reached in steps:
            oid = f.push(files, gone)
            paths = [*files, *gone]
            code, r = s.post("/v1/impact", ask(f, last, oid, *paths))
            check(name, code == 200 and r["changed_symbols"] == changed and set(reached) <= set(r["affected_files"]), r)
            last = oid
        many = "".join(f"export function f{i:04}() {{ return {i} }}\n" for i in range(700))
        long = "export function " + "é" * 400 + "() {}\n"
        oid = f.push({"src/many.ts": many, "src/long.ts": long})
        code, r = s.post("/v1/impact", ask(f, last, oid, "src/many.ts"))
        check("lists end at 512", code == 200 and len(r["changed_symbols"]) == 512 and r["changed_symbols"][0] == "src::many::f0000", r)
        check("and say so", r["truncated"] == {"changed_symbols": True, "impacted_symbols": False, "affected_files": False, "affected_targets": False}
              and r["totals"] == {"changed_symbols": 700, "impacted_symbols": 0, "affected_files": 1, "affected_targets": 0}, r)
        last = distance(f, s, oid)
        code, r = s.post("/v1/impact", ask(f, last, oid, "src/long.ts"))
        check("names end at 512 bytes, between characters", code == 200 and all(500 < len(x.encode()) <= 512 for x in r["changed_symbols"]), r)
        check("refuses 4,097 files, takes 4,096", [s.post("/v1/impact", ask(f, last, oid, *["none.ts"] * n))[0] for n in (4096, 4097)] == [200, 400])
        odd = {
            "src/nest.ts": "(" * 200000, "src/deep.rs": "fn a() { " + "{" * 100000, "src/zero.ts": b"\0" * 5000, "src/bytes.rs": b"fn \xff\xfe() {}\nfn ok() {}\n",
            "src/empty.rs": "", "src/cr.rs": "fn a() {}\r", "a b/ü.rs": "fn odd() {}\n", ".rs": "fn x() {}", "src/x.blood": "namespace x\npub fn a() {}\n",
            "Cargo.toml": "[package\nname = 1", "sub/Cargo.toml": "[package]\nname = 5", "sub/a.rs": "fn s() {}",
        }
        new = f.push(odd)
        code, r = s.post("/v1/impact", ask(f, oid, new, *odd))
        check("odd files", code == 200 and "crate::a b::ü::odd" in r["changed_symbols"], r)
        for p in odd:
            code, r = s.post("/v1/hunk-symbols", {**commit(new), "file_path": p, "hunks": [{"start_line": 1, "end_line": 1}]})
            check(f"hunk of {p}", code == (400 if p in ("src/empty.rs", ".rs") or p.endswith("toml") else 200), r)
        check("alive after odd files", s.alive())
    finally:
        s.stop()


def distance(f, s, last):
    """Nearest first, limits, and imports of something else with the same name."""
    chain = "\n".join(f"pub fn {a}() {{ {b}(); }}" for a, b in [("z1", "z0"), ("y2", "z1"), ("x3", "y2"), ("w4", "x3")])
    files = {
        "Cargo.toml": '[package]\nname = "root"\n', "src/lib.rs": "pub mod chain;\npub mod user;\npub mod renamed;\npub mod other;\n",
        "src/chain.rs": "pub fn z0() { }\n" + chain + "\n", "src/user.rs": "use crate::chain::z0;\npub fn uses() { z0(); }\n",
        "src/renamed.rs": "use crate::chain::z0 as zero;\npub fn renames() { zero(); }\n", "src/other.rs": "use std::other::z0;\npub fn unrelated() { }\n",
        "sub/Cargo.toml": '[package]\nname = "sub"\n', "sub/src/lib.rs": "use elsewhere::z0;\npub fn apart() { }\n",
        "tool.go": 'package tool\n\nimport "z0"\n\nfunc Tool() { z0.Run() }\n', "tool.py": "from elsewhere import z0\n\ndef tool():\n    pass\n",
        "good.py": "def z0():\n    return 1\n", "test_good.py": "from good import z0\n\ndef test_z0():\n    pass\n",
    }
    one = f.push(files)
    two = f.push({"src/chain.rs": files["src/chain.rs"].replace("z0() { }", "z0() { let _ = 1; }")})
    q = ask(f, one, two, "src/chain.rs")
    near = lambda r: [x.rsplit("::", 1)[1] for x in r["impacted_symbols"]]
    code, r = s.post("/v1/impact", q)
    check("the nearest come first", code == 200 and near(r) == ["z1", "renames", "uses", "y2", "x3", "w4"], r)
    check("the same name from elsewhere is something else", sorted(r["affected_files"]) == ["src/chain.rs", "src/renamed.rs", "src/user.rs"] and r["affected_targets"] == ["root"], r)
    for depth, want in [(0, 0), (1, 3), (2, 4), (3, 5), (4, 6), (4294967295, 6)]:
        code, r = s.post("/v1/impact", {**q, "max_depth": depth})
        cut = want < 6
        check(f"at most {depth} steps", code == 200 and len(near(r)) == want and r["totals"]["impacted_symbols"] == want
              and r["truncated"] == {"changed_symbols": False, "impacted_symbols": cut, "affected_files": cut, "affected_targets": cut}, r)
    code, r = s.post("/v1/impact", {**q, "limit": 2})
    check("at most 2 entries", near(r) == ["z1", "renames"] and r["totals"]["impacted_symbols"] == 6 and r["truncated"]["impacted_symbols"]
          and r["affected_files"][0] == "src/chain.rs" and not r["truncated"]["affected_targets"], r)
    check("a limit of exactly as many cuts nothing", s.post("/v1/impact", {**q, "limit": 6})[1]["truncated"]["impacted_symbols"] is False)
    check("refuses odd limits", all(s.post("/v1/impact", {**q, **x})[0] == 400 for x in ({"limit": 0}, {"limit": 513}, {"limit": -1}, {"limit": "2"}, {"max_depth": -1}, {"max_depth": 4294967296})))
    check("null is no limit", s.post("/v1/impact", {**q, "limit": None, "max_depth": None})[0] == 200)
    three = f.push({"good.py": "def z0():\n    return 2\n"})
    code, r = s.post("/v1/impact", ask(f, two, three, "good.py"))
    check("Python's imports, and a test file outside of packages", r["affected_files"] == ["good.py", "test_good.py"] and r["affected_targets"] == ["test_good.py"], r)
    return three


def uploads():
    d = TOP + "/uploads"
    os.makedirs(d + "/repos")
    s = Server(d, d + "/repos")
    oid = "a" * 40
    path = f"{s.cache}/fixture/{oid}.scip"
    good = b"\x12\x05\x0a\x03a.t"
    symbols = b"\x12\x10\x0a\x03a.t\x12\x03\x12\x01x\x1a\x04\x0a\x02yz"
    check("an empty index", scip(s, oid, b"")[1] == {"repo_id": "fixture", "commit_oid": oid, "documents": 0, "symbols": 0})
    r = scip(s, oid, symbols)
    check("counts documents and symbols", r[0] == 200 and (r[1]["documents"], r[1]["symbols"]) == (1, 2), r)
    check("stores an upload", scip(s, oid, good)[0] == 200 and open(path, "rb").read() == good)
    for name, b in {
        "document": b"\x12\x01\x80", "occurrence": b"\x12\x03\x12\x01\x80", "packed range": b"\x12\x05\x12\x03\x0a\x01\x80", "symbol text": b"\x12\x03\x1a\x01\x0a",
        "relationship": b"\x12\x05\x1a\x03\x22\x01\x80", "external symbol": b"\x1a\x01\x0a", "tool": b"\x0a\x03\x12\x01\x80", "UTF-8": b"\x12\x03\x0a\x01\xff",
        "huge length": b"\x12\xff\xff\xff\xff\xff\xff\xff\xff\xff\x01", "field 0": b"\x02\x00", "group": b"\x13", "long number": b"\x20" + b"\xff" * 10,
        "five positions": b"\x12\x09\x12\x07\x0a\x05\x01\x02\x03\x04\x05",
    }.items():
        check(f"refuses a broken {name} and keeps the last upload", scip(s, oid, b)[0] == 400 and open(path, "rb").read() == good)
    for text in ["!", "/w==", "Eg=", "EgA", "E gA="]:
        r = s.post("/v1/ingest-scip", {"repo_id": "fixture", "commit_oid": oid, "scip_base64": text})
        check(f"refuses base64 {text!r}", r[0] == 400, r)
    r = s.call("POST", "/v1/ingest-scip", json.dumps({"repo_id": "big", "commit_oid": oid, "scip_base64": base64.b64encode(b"\x22\x80\x80\xc0\x0a" + bytes(22020096)).decode()}).encode())
    check("takes 21 MiB", r[0] == 200, r)
    for n in range(1, 6):
        scip(s, f"{n:040x}", b"", "many")
    s.stop()
    s = Server(d, d + "/repos")
    check("keeps the latest four, also after a restart", sorted(os.listdir(s.cache + "/many")) == [f"{n:040x}.scip" for n in range(2, 6)], os.listdir(s.cache + "/many"))
    s.stop()


def budget():
    f = Fixture("budget")
    s = Server(f.dir, f.repos, "--max-disk-cache-mb", "8")
    d = s.cache + "/fixture"
    size = lambda: sum(os.path.getsize(os.path.join(a, x)) for a, _, b in os.walk(s.cache) for x in b)
    s.post("/v1/index-ref", commit(f.base))
    check("a graph and the facts behind it are stored", sorted(os.listdir(d)) == [f.base + ".csr", "facts.log"], os.listdir(d))
    big = b"\x22\x80\x80\x98\x02" + bytes(4587520)
    check("two large uploads", scip(s, f.base, big)[0] == 200 and scip(s, f.head, big)[0] == 200)
    check("push everything older out", os.listdir(d) == [f.head + ".scip"] and size() <= 8 << 20, os.listdir(d))
    check("an upload over the budget changes nothing", scip(s, f.base, b"\x22\x80\x80\x80\x05" + bytes(10485760))[0] == 400 and os.listdir(d) == [f.head + ".scip"])
    check("graphs come back when asked for", s.post("/v1/index-ref", commit(f.head))[0] == 200 and f.head + ".csr" in os.listdir(d))
    s.stop()

    # What an earlier run left, in any state.
    csr = f"{d}/{f.head}.csr"
    whole = open(csr, "rb").read()
    rnd = random.Random(1)
    for name, b in [("cut", whole[:len(whole) // 2]), ("empty", b""), ("zeros", bytes(len(whole))),
                    *[(f"flipped {i}", bytes(c ^ (255 if k == at else 0) for k, c in enumerate(whole))) for i in range(6) for at in [rnd.randrange(len(whole))]]]:
        open(csr, "wb").write(b)
        write(d, {f.base + ".csr.tmp": "x", "facts.log": rnd.randbytes(3000)})
        s = Server(f.dir, f.repos, "--max-disk-cache-mb", "8")
        r = s.post("/v1/impact", ask(f, f.base, f.head, "src/lib.rs"))
        check(f"a graph file that is {name} is built again", r[0] == 200 and "crate::caller::caller" in r[1]["impacted_symbols"] and open(csr, "rb").read() == whole
              and not os.path.exists(f"{d}/{f.base}.csr.tmp"), r)
        s.stop()
    write(s.cache, {".extractor-version": "1", "fixture/store.redb": "old", "fixture/sha256/store.redb": "old"})
    s = Server(f.dir, f.repos, "--max-disk-cache-mb", "8")
    check("files of another version go, uploads stay", os.listdir(d) == [f.head + ".scip"], os.listdir(d))
    s.stop()


def clients():
    f = Fixture("clients")
    s = Server(f.dir, f.repos)
    auth = b"Authorization: Bearer test-token\r\n"
    body = json.dumps(commit(f.head)).encode()
    n = f"Content-Length: {len(body)}\r\n".encode()
    post = b"POST /v1/index-ref HTTP/1.1\r\n"
    for name, data, want in [
        ("as usual", post + n + auth + b"\r\n" + body, 200),
        ("header names in capitals", post + (n + auth).upper().replace(b"BEARER TEST-TOKEN", b"Bearer test-token") + b"\r\n" + body, 200),
        ("only line feeds", (post + n + auth + b"\r\n").replace(b"\r", b"") + body, 200),
        ("an empty line first", b"\r\n" + post + n + auth + b"\r\n" + body, 200),
        ("more than the length says", post + n + auth + b"\r\n" + body + b"GET / HTTP/1.1\r\n\r\n", 200),
        ("two tokens", post + n + auth + auth + b"\r\n" + body, 401),
        ("no scheme", post + n + b"Authorization: test-token\r\n\r\n" + body, 401),
        ("two lengths", post + n + n + auth + b"\r\n" + body, 400),
        ("a signed length", post + b"Content-Length: +5\r\n" + auth + b"\r\n12345", 400),
        ("a negative length", post + b"Content-Length: -5\r\n" + auth + b"\r\n12345", 400),
        ("a length too long to count", post + b"Content-Length: " + b"9" * 40 + b"\r\n" + auth + b"\r\n", 400),
        ("chunks", post + b"Transfer-Encoding: chunked\r\n" + auth + b"\r\n0\r\n\r\n", 400),
        ("chunks and a length", post + n + b"Transfer-Encoding: chunked\r\n" + auth + b"\r\n" + body, 400),
        ("a space before the colon", post + n[:-2].replace(b":", b" :") + b"\r\n" + auth + b"\r\n" + body, 400),
        ("a folded header", post + n + auth + b" more\r\n\r\n" + body, 400),
        ("HTTP/2", b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n", 400),
        ("TLS", bytes([22, 3, 1, 2, 0, 1, 0, 1, 252, 3, 3]) + b"\n" * 40, 400),
        ("a control character", post + n + b"X: a\x01b\r\n" + auth + b"\r\n" + body, 400),
        ("65 headers", post + n + auth + b"X: y\r\n" * 63 + b"\r\n" + body, 400),
        ("64 headers", post + n + auth + b"X: y\r\n" * 62 + b"\r\n" + body, 200),
        ("a head of 16 KiB", post + n + auth + b"X: " + b"y" * 16384 + b"\r\n\r\n" + body, 400),
        ("a head that never ends", b"GET /" + b"a" * 100000, 400),
        ("an unknown path", b"GET / HTTP/1.1\r\n\r\n", 404),
        ("the wrong method", b"GET /v1/index-ref HTTP/1.1\r\n" + auth + b"\r\n", 404),
        ("a path with a query", b"GET /healthz?x HTTP/1.1\r\n\r\n", 404),
        ("a body over 1 MiB", post + b"Content-Length: 1048577\r\n" + auth + b"\r\n", 413),
        ("a body over 1 MiB that is sent", post + b"Content-Length: 1500000\r\n" + auth + b"\r\n" + b" " * 1500000, 413),
        ("an upload over 32 MiB", b"POST /v1/ingest-scip HTTP/1.1\r\nContent-Length: 33554433\r\n" + auth + b"\r\n", 413),
        ("no body", post + auth + b"\r\n", 400),
    ]:
        r = s.raw(data)
        ok = status(r) == want
        if ok:
            head, _, text = r.partition(b"\r\n\r\n")
            ok = f"Content-Length: {len(text)}".encode() in head and b"Connection: close" in head and isinstance(json.loads(text), dict)
        check(f"request with {name}: {want}", ok, r)
    for b in [b"", b"{", b"[]", b"5", b"\"x\"", b"\xff\xfe", b"[" * 100000, b'{"repo_id":' * 20000, json.dumps(commit(5)).encode(), json.dumps({"repo_id": "x"}).encode(),
              body[:-1] + b',"repo_id":"y"}', body + b"x", json.dumps(commit("1" * 40)).encode(), json.dumps(commit(f.head)).replace('"fixture"', '"\\ud800"').encode()]:
        check(f"body {b[:24]!r}: 400", s.call("POST", "/v1/index-ref", b)[0] == 400)
    check("unknown fields don't matter", s.post("/v1/index-ref", {**commit(f.head), "new": [1, {"a": None}]})[0] == 200)

    c = s.connect()
    c.sendall(post + n + auth + b"\r\n" + body[:10])
    c.shutdown(socket.SHUT_WR)
    check("half a body: 400", status(everything(c)) == 400)
    for data in [b"", b"PO", post + n]:
        c = s.connect()
        c.sendall(data)
        c.close()
    c = s.connect()
    c.sendall(post + n + auth + b"\r\n" + body)
    c.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, b"\1\0\0\0\0\0\0\0")
    c.close()
    check("alive after clients that left", s.alive())

    # Two threads: two silent clients and two that wait fill it up.
    t = time.time()
    idle = [s.connect() for _ in range(2)]
    time.sleep(0.2)
    idle += [s.connect() for _ in range(2)]
    time.sleep(0.2)
    r = s.raw(b"GET /healthz HTTP/1.1\r\n\r\n")
    check("a full server says so at once", status(r) == 503 and time.time() - t < 2, r)
    for c in idle[2:]:
        c.sendall(b"GET /healthz HTTP/1.1\r\n\r\n")
    check("those who waited get their answer when the silent ones time out", [status(everything(c)) for c in idle[2:]] == [200, 200] and 4 < time.time() - t < 8, time.time() - t)
    c = s.connect()
    t = time.time()
    try:
        for b in (post + n + auth).decode() * 50:
            c.sendall(b.encode())
            time.sleep(0.1)
    except OSError:
        pass
    c.close()
    check("a trickle ends after 5 seconds", 4 < time.time() - t < 8, time.time() - t)
    check("alive", s.alive())

    rnd = random.Random(3)
    whole = post + n + auth + b"\r\n" + body
    codes = set()
    for _ in range(400):
        b = bytearray(whole)
        for _ in range(rnd.randint(1, 4)):
            i = rnd.randrange(len(b))
            k = rnd.randrange(3)
            if k == 0:
                b[i] = rnd.randrange(256)
            elif k == 1:
                del b[i]
            else:
                b.insert(i, rnd.choice(b"\r\n :\0{}\"\\"))
        c = s.connect()
        c.sendall(b)
        c.shutdown(socket.SHUT_WR)
        codes.add(status(everything(c)))
    check("400 damaged requests", codes <= {0, 200, 400, 401, 404, 413} and s.alive(), codes)
    s.stop()

    try:
        s = Server(f.dir, f.repos, listen="[::1]:0", cache=f.dir + "/six")
    except (OSError, AssertionError):
        print("skip IPv6: not on this machine")
        return
    check("IPv6", s.alive())
    s.stop()


def together():
    f = Fixture("together")
    write(f.work, {f"src/m{i}.ts": "".join(f"export function f{i}_{k}() {{ return f{i}_{k + 1}() }}\n" for k in range(60)) for i in range(150)})
    a = f.commit("large")
    write(f.work, {"src/m7.ts": "export function f7_0() { return 1 }\n"})
    b = f.commit("large, changed")
    git(f.work, "push", "-q", f.repos + "/fixture.git", "HEAD:refs/heads/large")
    s = Server(f.dir, f.repos, "--threads", "8", "--max-concurrent-indexes", "2", "--max-disk-cache-mb", "12")
    got, start = [], time.time()

    def work(k):
        rnd = random.Random(k)
        while time.time() - start < 8:
            id = f"r{rnd.randrange(3)}"
            try:
                kind = rnd.randrange(4)
                if kind == 0:
                    r = s.post("/v1/index-ref", commit(rnd.choice([a, b, f.head, f.base]), id=id))
                    got.append((r[0], r[0] != 200 or r[1]["nodes"] > 0))
                elif kind == 1:
                    r = s.post("/v1/impact", ask(f, a, b, "src/m7.ts", id=id))
                    got.append((r[0], r[0] != 200 or "src::m7::f7_0" in r[1]["changed_symbols"] and len(r[1]["changed_symbols"]) == 60))
                elif kind == 2:
                    r = scip(s, rnd.choice([a, b]), b"\x22\x80\x80\x40" + bytes(1048576), id)
                    got.append((r[0], True))
                else:
                    r = s.post("/v1/hunk-symbols", {**commit(b, id=id), "file_path": "src/m9.ts", "hunks": [{"start_line": 3, "end_line": 3}]})
                    got.append((r[0], r[0] != 200 or r[1]["mappings"][0]["symbols"] == ["src::m9::f9_2"]))
            except OSError as e:
                got.append((str(e), False))

    ts = [threading.Thread(target=work, args=(k,)) for k in range(12)]
    [t.start() for t in ts]
    [t.join() for t in ts]
    codes = {c: sum(1 for x in got if x[0] == c) for c in {x[0] for x in got}}
    size = sum(os.path.getsize(os.path.join(d, x)) for d, _, n in os.walk(s.cache) for x in n)
    check(f"12 clients at once for 8 seconds, {len(got)} requests", all(ok for _, ok in got) and set(codes) <= {200, 503} and codes[200] > 200 and s.alive(), codes)
    check("the cache stays within its budget", size <= 12 << 20, size)
    check(f"memory stays small ({s.rss()} MB)", s.rss() < 200)
    s.stop()
    logs = open(f.dir + "/log", "rb").read()
    check("no errors in the log", not logs, logs)


try:
    parts = {"command_line": command_line, "sha1": lambda: answers("sha1"), "sha256": lambda: answers("sha256"), "changes": changes,
             "uploads": uploads, "budget": budget, "clients": clients, "together": together}
    for name in sys.argv[2:] or parts:
        parts[name]()
finally:
    shutil.rmtree(TOP, ignore_errors=True)
print(f"{bad} failures")
sys.exit(bad > 0)
