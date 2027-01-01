#!/usr/bin/env python3
"""Tests `rgraphd serve-bare` over HTTP: its answers, its limits, and clients that misbehave.

usage: serve.py RGRAPHD   (the binary; works in a temporary directory; needs git)
"""
import base64, fcntl, hashlib, json, os, random, shutil, socket, subprocess as sp, sys, tempfile, threading, time, uuid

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
    def __init__(self, dir, repos, *options, listen="127.0.0.1:0", cache=None, token=True, env={}, under=()):
        self.cache = cache or dir + "/cache"
        write(dir, {"token": "test-token\n"})
        self.log = open(dir + "/log", "ab")
        self.p = sp.Popen([*under, B, "serve-bare", "--repos-root", repos, "--listen", listen, "--cache-dir", self.cache,
                           *(["--token-file", dir + "/token"] if token else []), *options], stdout=sp.PIPE, stderr=self.log, text=True, env={**ENV, **env})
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

    def files(self):
        return len(os.listdir(f"/proc/{self.p.pid}/fd"))

    def cpu(self):
        """Seconds that it has worked."""
        return sum(map(int, open(f"/proc/{self.p.pid}/stat").read().rsplit(")", 1)[1].split()[11:13])) / os.sysconf("SC_CLK_TCK")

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
        # Of a Rust or Python file that imports a changed name, only what uses it is affected.
        want = {
            "impacted_symbols": ["crate::caller::caller", "crate::tests::caller_test::caller_test", "src::math.test::adds", "src::imports::untouched"],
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
        last = narrow(f, s)
        last = distance(f, s, last)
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


def narrow(f, s):
    """Of a file that imports a changed name only what uses it, also where no link could be made."""
    files = {
        "Cargo.toml": '[package]\nname = "root"\n',
        "src/lib.rs": "pub mod kinds;\npub mod user;\npub mod apart;\n",
        "src/kinds.rs": "pub struct Kind { pub n: u32 }\nimpl Kind {\n    pub fn reset(&self) -> u32 { 1 }\n}\npub trait Loud {\n    fn shout(&self) -> u32;\n}\nimpl Loud for Kind {\n    fn shout(&self) -> u32 { 1 }\n}\n",
        "src/user.rs": "use crate::kinds::{Kind, Loud as Noisy};\npub fn takes(k: Kind) { }\npub fn quiet() { }\npub fn opaque() { each(|k| k.reset()); }\npub fn heard(v: &dyn Noisy) { v.shout(); }\npub struct Holder { kind: Kind }\nimpl From<Kind> for Holder {\n    fn from(k: u32) -> Self { todo!() }\n}\n",
        "src/apart.rs": "pub fn stranger() { each(|k| k.reset()); }\n",
    }
    one = f.push(files)
    last = lambda r: sorted(x.split("::", 2)[2] for x in r["impacted_symbols"])
    for what, old, new, want, without in [
        ("a type", "pub n: u32", "pub n: u64", ["Holder", "Holder::from", "takes"], ["quiet", "stranger"]),
        ("a method that is called on something unknown", "reset(&self) -> u32 { 1 }", "reset(&self) -> u32 { 2 }", ["opaque"], ["quiet", "stranger", "takes"]),
        ("a trait's method", "shout(&self) -> u32 { 1 }", "shout(&self) -> u32 { 2 }", ["heard"], ["quiet", "stranger", "takes"]),
    ]:
        two = f.push({"src/kinds.rs": files["src/kinds.rs"].replace(old, new)})
        code, r = s.post("/v1/impact", ask(f, one, two, "src/kinds.rs"))
        got = last(r) if code == 200 else []
        check(f"{what}: what uses it, and nothing else", set(want) <= set(got) and not set(without) & set(got), r)
    return two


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
    check("a graph and the facts behind it are stored", sorted(os.listdir(d)) == sorted([f.base + ".csr", "facts.log"]), os.listdir(d))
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

    # Two threads: two clients that don't send their body and two that wait fill it up.
    t = time.time()
    idle = []
    for data in [post + n + auth + b"\r\n" + body[:5]] * 2 + [post + n + auth + b"\r\n" + body] * 2:
        idle.append(s.connect())
        idle[-1].sendall(data)
        time.sleep(0.2)
    r = [s.raw(post + n + auth + b"\r\n" + body) for _ in range(5)]
    check("a full server says so at once", [status(x) for x in r] == [503] * 5 and time.time() - t < 3, r)
    check("and still answers what is no work", all(s.alive() for _ in range(20)) and time.time() - t < 3, time.time() - t)
    check("those who waited get their answer when the silent ones time out", [status(everything(c)) for c in idle[2:]] == [200, 200] and 4 < time.time() - t < 8, time.time() - t)
    check("the silent ones get none", [everything(c) for c in idle[:2]] == [b"", b""])
    check("and there is room again", status(s.raw(post + n + auth + b"\r\n" + body)) == 200)
    burst = [s.connect() for _ in range(8)]
    for c in burst:
        c.sendall(b"GET /healthz HTTP/1.1\r\n\r\n")
    check("as many clients at once as there are threads", [status(everything(c)) for c in burst] == [200] * 8)
    # Clients that send nothing at all: four that could work or wait, four on the free threads, eight that nobody took yet.
    t = time.time()
    idle = []
    for _ in range(16):
        idle.append(s.connect())
        time.sleep(0.02)
    time.sleep(0.3)
    r = s.raw(b"GET /healthz HTTP/1.1\r\n\r\n")
    check("a server without any thread left says so at once too", status(r) == 503 and time.time() - t < 2, r)
    idle[15].sendall(b"GET /healthz HTTP/1.1\r\n\r\n")
    check("and is back when they time out", status(everything(idle[15])) == 200 and 4 < time.time() - t < 8, time.time() - t)
    for c in idle:
        c.close()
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


PINS = ["root_id", "instance", "residency_epoch", "residency_version"]


class Data:
    """Kizuna's side: a data directory with repositories, and beside them `.repo-residency` with locks and markers."""

    def __init__(self, name):
        self.fixture = Fixture(name)
        self.dir = self.fixture.dir + "/data"
        self.repos, self.marks = self.dir + "/repos", self.dir + "/.repo-residency"
        os.makedirs(self.repos)
        for d in (self.marks, self.marks + "/.probe"):
            os.mkdir(d, 0o700)
        self.root = str(uuid.uuid4())
        self.put(self.marks + "/.probe/pin.lock", "")

    def put(self, path, text):
        with open(path + ".tmp", "wb") as out:
            os.fchmod(out.fileno(), 0o600)
            out.write(text if isinstance(text, bytes) else text.encode())
        os.rename(path + ".tmp", path)

    def add(self, source=None, marked=True):
        """A repository where Kizuna puts it. Gives its id."""
        id = str(uuid.uuid4())
        git(TOP, "clone", "-q", "--bare", source or self.fixture.work, self.repos + "/" + self.path(id))
        if marked:
            self.bootstrap(id)
        return id

    def bootstrap(self, id):
        os.mkdir(f"{self.marks}/{id}", 0o700)
        for f in ("pin.lock", "writers.lock"):
            self.put(f"{self.marks}/{id}/{f}", "")
        self.mark(id)

    def path(self, id):
        return f"{id[:2]}/{id}.git"

    def marker(self, id, epoch=1, state="hot", path=None, root=None):
        return f'{{"v":1,"root_id":"{root or self.root}","repository_id":"{id}","storage_path":"{path or self.path(id)}","residency_epoch":{epoch},"state":"{state}"}}'

    def mark(self, id, *a, **k):
        self.put(f"{self.marks}/{id}/generation", self.marker(id, *a, **k))

    def lock(self, id):
        """The exclusive lock, or `None` while somebody has a shared one."""
        f = open(f"{self.marks}/{id}/pin.lock")
        try:
            fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
            return f
        except BlockingIOError:
            f.close()

    def is_shared(self, id):
        """Whether somebody has the shared lock. Trying the exclusive one would get in the way of who is about to."""
        node = os.stat(f"{self.marks}/{id}/pin.lock").st_ino
        return any(x[1:4] == ["FLOCK", "ADVISORY", "READ"] and x[5].endswith(f":{node}") for x in map(str.split, open("/proc/locks")))

    def nonce(self, order=("nonce", "root_id")):
        """Kizuna's JSON has its keys in alphabetical order."""
        n = str(uuid.uuid4())
        self.put(self.marks + "/.probe/generation", json.dumps({k: {"nonce": n, "root_id": self.root}[k] for k in order}, separators=(",", ":")))
        return n

    def pins(self, s, epoch=1, **more):
        return {"root_id": self.root, "instance": self.instance(s), "residency_epoch": epoch, "residency_version": 1, **more}

    def instance(self, s):
        """As Kizuna learns it. A probe while its lock is taken leaves no lease behind."""
        with self.lock(".probe"):
            self.nonce()
            return capabilities(s)[1]["instance"]


def capabilities(s, token="test-token"):
    return s.call("GET", "/v1/capabilities", b"", token)


def requests(d, id, head, base, **more):
    """One for each route."""
    q = {"repo_id": id, "storage_path": d.path(id), **more}
    return {
        "/v1/index-ref": {**q, "commit_oid": head},
        "/v1/impact": {**q, "base_oid": base, "head_oid": head, "changed_files": ["src/lib.rs"]},
        "/v1/hunk-symbols": {**q, "commit_oid": head, "file_path": "src/lib.rs", "hunks": [{"start_line": 1, "end_line": 1}]},
        "/v1/ingest-scip": {**{k: v for k, v in q.items() if k != "storage_path"}, "commit_oid": head, "scip_base64": ""},
    }


def slow(f, name="slow", size=2500):
    """A commit that takes a while to index."""
    write(f.work, {f"src/{name}{i}.ts": "".join(f"export function {name}{i}_{k}(a: number) {{ const b = {name}{i}_{k + 1}(a); return b + {k} }}\n" for k in range(120)) for i in range(size)})
    return f.commit(name)


def later(s, path, body):
    """Sends a request and doesn't wait for the answer."""
    b = json.dumps(body).encode()
    c = s.connect(60)
    c.sendall(f"POST {path} HTTP/1.1\r\nContent-Length: {len(b)}\r\nAuthorization: Bearer test-token\r\n\r\n".encode() + b)
    return c


def at_work(s, path, body):
    """Sends a request as `later` does, and waits until the server is busy with it."""
    before = s.cpu()
    c = later(s, path, body)
    assert until(lambda: s.cpu() > before + 0.05)
    return c


def until(f, most=10):
    end = time.time() + most
    while time.time() < end:
        r = f()
        if r:
            return r
        time.sleep(0.01)


def proofs():
    """`GET /v1/capabilities`, asked as Kizuna's rgraph_probe.rs does."""
    d = Data("proofs")
    f = d.fixture
    s = Server(f.dir, d.repos, token=False)
    d.nonce()
    r = s.raw(b"GET /v1/capabilities HTTP/1.1\r\nAuthorization: Bearer test-token\r\n\r\n")
    check("no proofs without a token to ask for", status(r) == 503 and b"\r\nCache-Control: no-store\r\n" in r and d.lock(".probe"), r)
    s.stop()

    s = Server(f.dir, d.repos)
    try:
        check("a proof needs the token", all(capabilities(s, t)[0] == 401 for t in (None, "wrong", "test-toke")))
        held = d.lock(".probe")
        d.nonce()
        code, busy = capabilities(s)
        want = {"version": 1, "instance": busy.get("instance"), "root_id": d.root, "probe": {"result": "busy"},
                "residency": {"lock": "linux-flock-sh-v1", "marker": "kizuna-generation-v1", "all_bare_access": True, "through_reap": True}}
        check("busy while Kizuna has the lock, and nothing else", code == 200 and busy == want, busy)
        check("the instance is a UUID, written as usual", str(uuid.UUID(busy["instance"])) == busy["instance"] and uuid.UUID(busy["instance"]).version == 4, busy)
        for order in [("nonce", "root_id"), ("root_id", "nonce")]:
            n = d.nonce(order)
            held.close()
            before = s.files()
            t = time.time()
            r = s.raw(b"GET /v1/capabilities HTTP/1.1\r\nAuthorization: Bearer test-token\r\nCache-Control: no-store\r\n\r\n")
            head, _, text = r.partition(b"\r\n\r\n")
            check(f"held, with {order[0]} first", status(r) == 200 and json.loads(text) == {**want, "probe": {"result": "held", "nonce": n}} and b"\r\nCache-Control: no-store" in head, r)
            check("the lock is held when the answer is there", d.lock(".probe") is None)
            r = capabilities(s)
            check("there is one lease at a time", r[0] == 503 and d.lock(".probe") is None, r)
            held = until(lambda: d.lock(".probe"))
            check("and it ends after five seconds", held and 4.9 < time.time() - t < 5.6, time.time() - t)
            check("its file is closed", until(lambda: s.files() <= before, 2), (before, s.files()))
            check("the same instance again", capabilities(s)[1] == want)
        held.close()

        g = d.marks + "/.probe/generation"
        good = {"nonce": str(uuid.uuid4()), "root_id": d.root}
        n = good["nonce"]
        before = s.files()
        for name, text in {
            "no JSON": "x", "empty": "", "one key": json.dumps({"nonce": n}), "a third key": json.dumps({**good, "x": 1}), "a key twice": json.dumps(good)[:-1] + f', "nonce": "{n}"}}',
            "a line end": json.dumps(good) + "\n", "a space first": " " + json.dumps(good), "two of them": json.dumps(good) * 2, "a null": json.dumps({**good, "nonce": None}),
            "a nil nonce": json.dumps({**good, "nonce": str(uuid.UUID(int=0))}), "a nil root": json.dumps({**good, "root_id": str(uuid.UUID(int=0))}),
            "capitals": json.dumps({**good, "nonce": "ABCDEF00-0000-4000-8000-000000000000"}), "no hyphens": json.dumps({**good, "nonce": n.replace("-", "")}),
            "too long": json.dumps(good)[:-1] + " " * 9000 + "}",
        }.items():
            d.put(g, text)
            r = capabilities(s)
            check(f"no proof from a marker with {name}", r[0] == 503 and d.lock(".probe"), r)
        d.nonce()

        def broken(name, change, back):
            change()
            r = capabilities(s)
            free = until(lambda: s.files() <= before, 2)
            back()
            check(f"no proof with {name}", r[0] == 503 and free, (r, before, s.files()))

        lock = d.marks + "/.probe/pin.lock"
        for path, mode in [(d.marks, 0o700), (d.marks + "/.probe", 0o700), (lock, 0o600), (g, 0o600)]:
            what = path[len(d.dir) + 1:]
            for odd in (mode | 0o040, mode | 0o1000):
                broken(f"{what} in mode {odd:o}", lambda: os.chmod(path, odd), lambda: os.chmod(path, mode))
            broken(f"no {what}", lambda: os.rename(path, path + ".away"), lambda: os.rename(path + ".away", path))
            broken(f"a link for {what}", lambda: (os.rename(path, path + ".away"), os.symlink(path + ".away", path)), lambda: (os.remove(path), os.rename(path + ".away", path)))
        for path in (lock, g):
            broken(f"a second name for {path[len(d.dir) + 1:]}", lambda: os.link(path, path + ".more"), lambda: os.remove(path + ".more"))
            broken(f"a pipe for {path[len(d.dir) + 1:]}", lambda: (os.rename(path, path + ".away"), os.mkfifo(path, 0o600)), lambda: (os.remove(path), os.rename(path + ".away", path)))
        for _ in range(60):
            d.put(g, "x")
            capabilities(s)
        check("60 failed proofs leave no files open", until(lambda: s.files() <= before, 2), (before, s.files()))
        d.nonce()
        check("and the next proof works", capabilities(s)[1]["probe"]["result"] == "held")
        check("POST is not a proof", s.post("/v1/capabilities", {})[0] == 404)
    finally:
        s.stop()
    s = Server(f.dir, d.repos)
    check("another run is another instance", d.instance(s) != busy["instance"])
    s.stop()


def pinned():
    d = Data("pinned")
    f = d.fixture
    s = Server(f.dir, d.repos)
    try:
        id = d.add()
        pins = d.pins(s)
        for path, q in requests(d, id, f.head, f.base, **pins).items():
            r = s.post(path, q)
            check(f"{path}: a pinned request", r[0] == 200 and r[1]["repo_id"] == id, r)
            check(f"{path}: the lock is free afterwards", d.lock(id))
            plain = {k: v for k, v in q.items() if k not in PINS}
            for name, change, want in [
                ("no root", {"root_id": ...}, 400), ("no instance", {"instance": ...}, 400), ("no epoch", {"residency_epoch": ...}, 400), ("no version", {"residency_version": ...}, 400),
                ("a null root", {"root_id": None}, 400), ("a null instance", {"instance": None}, 400), ("a null epoch", {"residency_epoch": None}, 400), ("a null version", {"residency_version": None}, 400),
                ("a misspelled version", {"residency_version": ..., "residency_versoin": 1}, 400), ("an epoch as text", {"residency_epoch": "1"}, 400), ("epoch 1.0", {"residency_epoch": 1.0}, 400),
                ("epoch 0", {"residency_epoch": 0}, 400), ("epoch -1", {"residency_epoch": -1}, 400), ("epoch 2^63", {"residency_epoch": 1 << 63}, 400), ("epoch 2^64", {"residency_epoch": 1 << 64}, 400),
                ("the largest epoch", {"residency_epoch": (1 << 63) - 1}, 409), ("a later epoch", {"residency_epoch": 2}, 409), ("another instance", {"instance": str(uuid.uuid4())}, 409),
                ("another root", {"root_id": str(uuid.uuid4())}, 409), ("another version", {"residency_version": 2}, 409), ("an id that is no UUID", {"repo_id": "fixture"}, 400),
                ("an id in capitals", {"repo_id": id.upper() if id.upper() != id else "A" + id[1:]}, 400), ("an id without generation", {"repo_id": str(uuid.uuid4())}, 409),
            ]:
                r = s.post(path, {k: v for k, v in {**q, **change}.items() if v is not ...})
                check(f"{path}: {name}: {want}", r[0] == want and d.lock(id), r)
            twice = json.dumps(q)[:-1] + ', "\\u0072oot_id": "x"}'
            check(f"{path}: a pin twice, once with an escape: 400", s.call("POST", path, twice.encode())[0] == 400)
            check(f"{path}: one pin with an escape: 400", s.call("POST", path, (json.dumps(plain)[:-1] + ', "\\u0072oot_id": "x"}').encode())[0] == 400)
            check(f"{path}: pins further down don't count", s.post(path, {**plain, "new": pins})[0] == 200)
            for state in ("cold", "blocked", "purged"):
                d.mark(id, state=state)
                r = s.post(path, q)
                check(f"{path}: a {state} repository: 409", r[0] == 409, r)
            d.mark(id)
            with d.lock(id):
                r = s.post(path, q)
                check(f"{path}: while Kizuna has the lock: 503", r[0] == 503, r)
            check(f"{path}: works again", s.post(path, q)[0] == 200)

        path, q = "/v1/index-ref", requests(d, id, f.head, f.base, **pins)["/v1/index-ref"]
        here, own = f"{d.repos}/{d.path(id)}", f"{d.marks}/{id}"
        before = s.files()

        def broken(name, wants, change, back, q=q):
            change()
            r = s.post(path, q)
            free = until(lambda: s.files() <= before, 2)
            back()
            check(f"{name}: {r[0]}", r[0] in wants and free, (r, before, s.files()))

        away = lambda p: os.rename(p, p + ".away")
        back = lambda p: (shutil.rmtree(p) if os.path.isdir(p) and not os.path.islink(p) else os.path.lexists(p) and os.remove(p), os.rename(p + ".away", p))
        good = d.marker(id)
        for name, text in {
            "a space in the marker": good.replace(",", ", ", 1), "a line end": good + "\n", "another order": '{"root_id"' + good[7:-1] + ',"v":1}', "an unknown state": good.replace("hot", "warm"),
            "another version": good.replace('"v":1', '"v":2'), "a longer epoch": good.replace(":1,\"state", ":01,\"state"), "epoch 0": good.replace(":1,\"state", ":0,\"state"), "nothing in it": "", "no text": b"\xff" * 50,
            "an unknown field": good[:-1] + ',"x":1}', "too much of it": good + " " * 9000, "another repository": good.replace(f'"repository_id":"{id}"', f'"repository_id":"{uuid.uuid4()}"'),
            "another place": d.marker(id, path="ab/other.git"), "an escaped place": d.marker(id, path="a\\/b"),
            **{f"{c!r} {where} the epoch": good.replace(":1,\"state", f"{number}\"state") for c in "é€😀" for where, number in [("before", c + "1,"), ("after", ":1" + c), ("around", c + "1" + c), ("instead of", c)]},
        }.items():
            broken(f"a marker with {name}", [409], lambda: d.put(own + "/generation", text), lambda: d.mark(id))
        for p, mode, wants in [(own, 0o700, [503]), (own + "/pin.lock", 0o600, [503]), (own + "/generation", 0o600, [409])]:
            what = os.path.basename(p) if p != own else "directory"
            for odd in (mode | 0o004, mode | 0o4000):
                broken(f"the {what} in mode {odd:o}", wants, lambda: os.chmod(p, odd), lambda: os.chmod(p, mode))
            broken(f"no {what}", [409, 503], lambda: away(p), lambda: back(p))
            broken(f"a link for the {what}", [409, 503], lambda: (away(p), os.symlink(p + ".away", p)), lambda: back(p))
        for p in ("pin.lock", "generation"):
            broken(f"a second name for the {p}", [409, 503], lambda: os.link(f"{own}/{p}", f"{own}/more"), lambda: os.remove(f"{own}/more"))
            broken(f"a pipe for the {p}", [409, 503], lambda: (away(f"{own}/{p}"), os.mkfifo(f"{own}/{p}", 0o600)), lambda: back(f"{own}/{p}"))
        shard = os.path.dirname(here)
        os.makedirs(here + "/objects/info", exist_ok=True)
        for name, p in [("repository", here), ("directory above it", shard), *inner(here)]:
            broken(f"a link for the {name}", [409], lambda: (away(p), os.symlink(p + ".away", p)), lambda: back(p))
        broken("no repository", [409], lambda: away(here), lambda: back(here))
        alternates = here + "/objects/info/alternates"
        broken("alternates", [409], lambda: write(d.dir, {"repos/" + d.path(id) + "/objects/info/alternates": f.repos + "/fixture.git/objects\n"}), lambda: os.remove(alternates))
        broken("empty alternates", [409], lambda: open(alternates, "w").close(), lambda: os.remove(alternates))
        broken("a link for the alternates", [409], lambda: os.symlink("/nowhere", alternates), lambda: os.remove(alternates))
        broken("alternates over HTTP", [409], lambda: write(here, {"objects/info/http-alternates": "http://localhost/x\n"}), lambda: os.remove(here + "/objects/info/http-alternates"))
        broken("a link of the name of another repository", [409], lambda: os.symlink(here, d.repos + "/alias.git"), lambda: os.remove(d.repos + "/alias.git"), {**q, "storage_path": "alias.git"})
        os.symlink(d.dir, f.dir + "/link")
        for p in ("../x", "/etc", "", "a//b"):
            check(f"pinned to {p!r}: 400", s.post(path, {**q, "storage_path": p})[0] == 400)
        for _ in range(60):
            s.post(path, {**q, "residency_epoch": 7})
            s.post(path, {**q, "commit_oid": "1" * 40})
        check("120 failed requests leave no files open", until(lambda: s.files() <= before, 2), (before, s.files()))
        r = s.post(path, q)
        check("and pinned requests work", r[0] == 200, r)
        check("no name may look like a pinned one", all(s.post(p, {**{k: v for k, v in x.items() if k not in PINS}, "repo_id": "p_" + "0" * 32})[0] == 400
                                                       for p, x in requests(d, id, f.head, f.base).items()))

        # What the cache keeps belongs to one generation.
        shutil.rmtree(s.cache + "/" + id, ignore_errors=True)
        cached = lambda epoch: "p_" + hashlib.sha256(f"{d.root}\0{id}\0{epoch}\0001".encode()).hexdigest()[:32]
        files = sorted([f.head + ".csr", f.head + ".scip", "facts.log"])
        check("the cache has a directory for the generation", sorted(os.listdir(f"{s.cache}/{cached(1)}")) == files, os.listdir(s.cache))
        check("and none for the id", not os.path.exists(f"{s.cache}/{id}"), os.listdir(s.cache))
        old = {x: os.stat(f"{s.cache}/{cached(1)}/{x}").st_mtime_ns for x in files}
        d.mark(id, 2)
        for p, x in requests(d, id, f.head, f.base, **{**pins, "residency_epoch": 2}).items():
            check(f"{p}: the next generation", s.post(p, x)[0] == 200 and s.post(p, {**x, "residency_epoch": 1})[0] == 409)
        check("it has a directory of its own", sorted(os.listdir(f"{s.cache}/{cached(2)}")) == files, os.listdir(s.cache))
        check("and leaves the other one alone", old == {x: os.stat(f"{s.cache}/{cached(1)}/{x}").st_mtime_ns for x in files})
    finally:
        s.stop()
    s = Server(f.dir, d.repos)
    r = s.post("/v1/index-ref", {**q, "residency_epoch": 2})
    check("another run refuses the pins of the last one", r[0] == 409, r)
    graph = f"{s.cache}/{cached(2)}/{f.head}.csr"
    was = os.stat(graph).st_mtime_ns
    r = s.post("/v1/index-ref", {**q, **d.pins(s, 2)})
    check("but uses its cache", r[0] == 200 and os.stat(graph).st_mtime_ns == was, r)
    s.stop()

    # Before there were pins, any request could name a directory `p_…` and put an upload there.
    new = open(s.cache + "/.extractor-version").read()
    check("the version says that names with p_ are taken", new.endswith("-r2"), new)
    mine = f"{cached(2)}/{f.head}.scip"
    for version, left in [(new, True), (new[:-3], False)]:
        write(s.cache, {".extractor-version": version, mine: "planted", f"p_x/{f.head}.scip": "planted", f"px/{f.head}.scip": "upload", f"fixture/{f.head}.scip": "upload"})
        s = Server(f.dir, d.repos)
        s.stop()
        there = [os.path.exists(f"{s.cache}/{x}") for x in (mine, f"p_x/{f.head}.scip", f"px/{f.head}.scip", f"fixture/{f.head}.scip")]
        check(f"uploads of pinned generations after {'a restart stay' if left else 'an upgrade go, others stay'}", there == [left, left, True, True], (there, os.listdir(s.cache)))
        check("and the version is written", open(s.cache + "/.extractor-version").read() == new)
    write(s.cache, {f"{cached(1)}/{f.head}.scip": "x"})
    s = Server(f.dir, d.repos, "--max-disk-cache-mb", "1")
    big = {**requests(d, id, f.base, f.base, **d.pins(s, 2))["/v1/ingest-scip"], "scip_base64": base64.b64encode(b"\x22\xfc\xff\x3f" + bytes(1048572)).decode()}
    r = s.post("/v1/ingest-scip", big)
    check("the cache's budget counts directories of generations too", r[0] == 200 and not os.path.exists(f"{s.cache}/{cached(1)}") and not os.path.exists(graph), (r, os.listdir(s.cache)))
    s.stop()


def inner(repo):
    """What a repository's objects are read from: a directory of loose ones, and a pack."""
    if not [x for x in os.listdir(repo + "/objects/pack") if x.endswith(".pack")]:
        git(repo, "repack", "-dq")
        blob = sp.run(["git", "-C", repo, "hash-object", "-w", "--stdin"], input="loose", text=True, check=True, capture_output=True).stdout
        assert os.path.exists(f"{repo}/objects/{blob[:2]}")
    objects = repo + "/objects"
    loose = next(x for x in sorted(os.listdir(objects)) if len(x) == 2)
    pack = next(x for x in os.listdir(objects + "/pack") if x.endswith(".pack"))
    return [("object directory", objects), ("directory of packs", objects + "/pack"), ("directory with facts about objects", objects + "/info"),
            ("directory of loose objects", f"{objects}/{loose}"), ("pack", f"{objects}/pack/{pack}")]


def unpinned():
    """Requests without pins, as Kizuna sends them before it has a proof."""
    d = Data("unpinned")
    f = d.fixture
    big = slow(f)
    known, new = d.add(), d.add(marked=False)
    git(TOP, "clone", "-q", "--bare", f.work, d.repos + "/plain.git")
    os.symlink(d.repos + "/" + d.path(known), d.repos + "/alias.git")
    s = Server(f.dir, d.repos, "--threads", "3", "--max-concurrent-indexes", "3")
    try:
        for name, q in [("by its place", commit(f.head, known, d.path(known))), ("by a link to it", commit(f.head, known, "alias.git")), ("under another name", commit(f.head, "x", d.path(known)))]:
            check(f"{name}: read", s.post("/v1/index-ref", q)[0] == 200)
            with d.lock(known):
                r = s.post("/v1/index-ref", q)
                check(f"{name}: not while Kizuna has the lock", r[0] == 503, r)
            d.mark(known, state="cold")
            r = s.post("/v1/index-ref", q)
            check(f"{name}: not when it is cold", r[0] == 409, r)
            d.mark(known, path="ab/other.git")
            r = s.post("/v1/index-ref", q)
            check(f"{name}: not when it is elsewhere", r[0] == 409, r)
            d.mark(known)
        # Reading another repository's objects would need its lock.
        native = f"{d.repos}/{d.path(known)}"
        for name, borrower, id in [("a repository of its own", "borrower.git", "borrower"), ("one that Kizuna moves", d.path(new), new)]:
            repo = f"{d.repos}/{borrower}"
            if not os.path.exists(repo):
                git(TOP, "init", "-q", "--bare", repo)
            write(repo, {"objects/info/alternates": native + "/objects\n"})
            check(f"{name} with alternates: Git itself reads it", git(repo, "cat-file", "-t", f.head) == "commit")
            for path, q in requests(d, id, f.head, f.base, storage_path=borrower).items():
                if path != "/v1/ingest-scip":
                    r = s.post(path, q)
                    check(f"{name} with alternates: {path}: 409", r[0] == 409 and d.lock(known), r)
            d.nonce()
            held = d.lock(known)
            r = s.post("/v1/index-ref", commit(f.head, id, borrower))
            check(f"{name} with alternates: also while Kizuna moves the other one", r[0] == 409, r)
            held.close()
            os.rename(repo + "/objects/info/alternates", repo + "/objects/info/http-alternates")
            r = s.post("/v1/index-ref", commit(f.head, id, borrower))
            check(f"{name} with alternates over HTTP: 409", r[0] == 409, r)
            os.remove(repo + "/objects/info/http-alternates")
        check("without alternates it is read", s.post("/v1/index-ref", commit(f.head, new, d.path(new)))[0] == 200)
        r = capabilities(s)
        check("and refused ones are no obstacle to a proof", r[0] == 200 and r[1]["probe"]["result"] == "held", r)
        until(lambda: d.lock(".probe"))

        for name, place in [("with a lock", d.path(known)), ("without one", d.path(new)), ("that Kizuna doesn't move", "plain.git")]:
            repo = f"{d.repos}/{place}"
            os.makedirs(repo + "/objects/info", exist_ok=True)
            for what, p in inner(repo):
                os.rename(p, p + ".away")
                os.symlink(p + ".away", p)
                r = s.post("/v1/index-ref", commit(f.head, "links", place))
                os.remove(p)
                os.rename(p + ".away", p)
                check(f"a repository {name}, a link for the {what}: 409", r[0] == 409, r)
            check(f"a repository {name}: read", s.post("/v1/index-ref", commit(f.head, "links", place))[0] == 200)

        os.chmod(d.marks, 0o755)
        check("nor when nobody can tell", s.post("/v1/index-ref", commit(f.head, known, d.path(known)))[0] == 503 and s.post("/v1/index-ref", commit(f.head, "p", "plain.git"))[0] == 200)
        os.chmod(d.marks, 0o700)

        d.nonce()
        c = later(s, "/v1/index-ref", commit(big, "a", d.path(known)))
        check("a lock that is there is taken", until(lambda: d.is_shared(known), 5) and d.lock(known) is None)
        r = capabilities(s)
        check("and a proof is possible meanwhile", r[0] == 200 and r[1]["probe"]["result"] == "held" and d.lock(known) is None, r)
        check("until the answer", status(everything(c)) == 200 and d.lock(known))
        until(lambda: d.lock(".probe"))

        c = at_work(s, "/v1/index-ref", commit(big, "b", d.path(new)))
        r = capabilities(s)
        check("no proof while a repository is read without a lock", r[0] == 503 and d.lock(".probe"), r)
        d.bootstrap(new)
        check("not even when it gets one meanwhile", capabilities(s)[0] == 503 and d.lock(new) and d.lock(".probe"))
        with d.lock(".probe"):
            check("Kizuna's own lock is still seen", capabilities(s)[1].get("probe") == {"result": "busy"})
        check("the request itself works", status(everything(c)) == 200)
        r = capabilities(s)
        check("and then there is a proof again", r[0] == 200 and r[1]["probe"]["result"] == "held", r)
        until(lambda: d.lock(".probe"))
        c = at_work(s, "/v1/index-ref", commit(big, "c", "plain.git"))
        r = capabilities(s)
        c.setblocking(False)
        try:
            running = c.recv(1) is None
        except BlockingIOError:
            running = True
        c.setblocking(True)
        check("a repository that Kizuna doesn't move is no obstacle", running and r[0] == 200 and r[1]["probe"]["result"] == "held", (running, r))
        check("and is read", status(everything(c)) == 200)
        until(lambda: d.lock(".probe"))
        # Under another name than `repos`, Kizuna's locks are about other files.
        shutil.copytree(d.repos, d.dir + "/copy", symlinks=True)
        o = Server(f.dir, d.dir + "/copy", cache=f.dir + "/other")
        d.nonce()
        r = capabilities(o)
        check("no proof about a directory that isn't called repos", r[0] == 503 and d.lock(".probe"), r)
        r = o.post("/v1/index-ref", commit(f.head, known, d.path(known)))
        check("nor is a repository in it read that has a lock", r[0] == 503, r)
        r = o.post("/v1/index-ref", {**commit(f.head, known, d.path(known)), "root_id": d.root, "instance": str(uuid.uuid4()), "residency_epoch": 1, "residency_version": 1})
        check("nor pinned", r[0] in (409, 503), r)
        o.stop()
        check("failed requests count no longer", s.post("/v1/index-ref", commit("1" * 40, "b", d.path(new)))[0] == 400 and capabilities(s)[0] == 200)
    finally:
        s.stop()


def mounts():
    """The same files through another mount: the same device, but not a directory that anybody could move as one."""
    d = Data("mounts")
    f = d.fixture
    id, loose = d.add(), d.add()
    os.makedirs(f"{d.repos}/{d.path(id)}/objects/info", exist_ok=True)
    d.nonce()
    alone = lambda what: ["unshare", "-rm", "sh", "-c", what + ' && exec "$@"', "sh"]
    try:
        sp.run([*alone(f"mount --bind {d.repos} {d.repos}"), "true"], check=True, capture_output=True)
    except (OSError, sp.CalledProcessError):
        print("skip mounts: not allowed on this machine")
        return
    for name, at, proof, pinned in [("nothing", None, 200, 200), ("the repositories", d.repos, 503, 409), ("the locks", d.marks, 503, 409), ("one repository", f"{d.repos}/{id[:2]}", 200, 409),
                                    ("the probe", d.marks + "/.probe", 503, 409), ("the probe's lock", d.marks + "/.probe/pin.lock", 503, 409), ("the probe's marker", d.marks + "/.probe/generation", 503, 409),
                                    ("the lock's directory", f"{d.marks}/{id}", 200, 503), ("the lock", f"{d.marks}/{id}/pin.lock", 200, 503), ("the marker", f"{d.marks}/{id}/generation", 200, 409),
                                    *((f"the {what}", p, 200, 409) for what, p in inner(f"{d.repos}/{d.path(id)}") if "loose" not in what),
                                    ("loose objects", f"{d.repos}/{d.path(loose)}/objects/{f.head[:2]}", 200, 400)]:
        id = loose if name == "loose objects" else id
        s = Server(f.dir, d.repos, under=alone(f"mount --bind {at} {at}" if at else "true"))
        try:
            pins = d.pins(s) if proof == 200 else {"root_id": d.root, "instance": str(uuid.uuid4()), "residency_epoch": 1, "residency_version": 1}
            if proof == 200:
                d.nonce()
            check(f"mounted apart: {name}: proof {proof}", capabilities(s)[0] == proof)
            r = s.post("/v1/index-ref", {**commit(f.head, id, d.path(id)), **pins})
            # Nobody can learn the instance without a proof.
            # Files are looked at only when Git opens them.
            wants = {400 if name == "the pack" else pinned}
            check(f"mounted apart: {name}: pinned", r[0] in wants, r)
            r = s.post("/v1/index-ref", commit(f.head, id, d.path(id)))
            wants = {200} if "probe" in name else {503} if proof != 200 else wants
            check(f"mounted apart: {name}: not pinned", r[0] in wants, r)
        finally:
            s.stop()


def moves():
    """Kizuna's lock and proofs while the server is at work."""
    d = Data("moves")
    f = d.fixture
    big = slow(f)
    id = d.add()
    s = Server(f.dir, d.repos, "--threads", "1")
    q = lambda epoch: {**commit(big, id, d.path(id)), **pins, "residency_epoch": epoch}
    try:
        pins = d.pins(s)
        c = later(s, "/v1/index-ref", q(1))
        check("indexing holds the lock", until(lambda: d.is_shared(id), 5))
        c.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, b"\1\0\0\0\0\0\0\0")
        c.close()
        t = time.time()
        time.sleep(0.2)
        check("also when the client has left", d.lock(id) is None)
        held = until(lambda: d.lock(id), 30)
        graph = [x for a, _, b in os.walk(s.cache) for x in b if x == big + ".csr"]
        check("until the graph is there", held and time.time() - t > 0.2 and graph == [big + ".csr"], (time.time() - t, graph))
        held.close()
        check("and the server goes on", s.alive() and s.post("/v1/index-ref", q(1))[0] == 200)
    finally:
        s.stop()

    # One processor for everything, as in a small container.
    for name, env in [("", {}), (" on one processor", {"BLOOD_THREADS": "1"})]:
        for k in (2, 3):
            d.mark(id, k)
        shutil.rmtree(s.cache)
        s = Server(f.dir, d.repos, "--threads", "1", env=env)
        try:
            pins = d.pins(s)
            full = [later(s, "/v1/index-ref", q(3))]
            until(lambda: d.is_shared(id), 5)
            full.append(later(s, "/v1/index-ref", q(3)))
            time.sleep(0.05)
            check(f"no room for more work{name}", s.post("/v1/index-ref", q(3))[0] == 503)
            n = d.nonce()
            t = time.time()
            r = capabilities(s)
            took = time.time() - t
            check(f"but for a proof{name}", r[0] == 200 and r[1]["probe"] == {"result": "held", "nonce": n} and took < 1 and d.lock(id) is None, (took, r))
            check(f"and a health check{name}", s.alive() and time.time() - t < 2)
            check(f"the work gets done{name}", [status(everything(c)) for c in full] == [200, 200])
            got = until(lambda: d.lock(".probe"))
            check(f"and the proof ends in time{name}", got and 4.9 < time.time() - t < 5.9, time.time() - t)
            got.close()
        finally:
            s.stop()

    s = Server(f.dir, d.repos, "--threads", "70", cache=f.dir + "/seventy")
    try:
        pins = d.pins(s)
        r = s.post("/v1/index-ref", {**q(3), "commit_oid": f.head})
        check("70 threads: a pinned request", r[0] == 200, r)
        n = d.nonce()
        t = time.time()
        check("70 threads: a proof", capabilities(s)[1]["probe"] == {"result": "held", "nonce": n})
        # All 70 at once: each is one whose body is missing.
        idle = [s.connect(30) for _ in range(140)]
        for c in idle:
            c.sendall(b"POST /v1/index-ref HTTP/1.1\r\nContent-Length: 9\r\nAuthorization: Bearer test-token\r\n\r\n")
        time.sleep(0.5)
        check("70 threads: as many may wait", s.post("/v1/index-ref", q(3))[0] == 503 and s.alive())
        got = until(lambda: d.lock(".probe"))
        check("70 threads: the proof ends in time", got and 4.9 < time.time() - t < 5.9, time.time() - t)
        got.close()
        for c in idle:
            c.close()
        check("70 threads: alive", until(lambda: s.post("/v1/index-ref", {**q(3), "commit_oid": f.head})[0] == 200, 15))
    finally:
        s.stop()


try:
    parts = {"command_line": command_line, "sha1": lambda: answers("sha1"), "sha256": lambda: answers("sha256"), "changes": changes,
             "uploads": uploads, "budget": budget, "clients": clients, "together": together, "proofs": proofs, "pinned": pinned, "unpinned": unpinned, "mounts": mounts, "moves": moves}
    for name in sys.argv[2:] or parts:
        parts[name]()
finally:
    shutil.rmtree(TOP, ignore_errors=True)
print(f"{bad} failures")
sys.exit(bad > 0)
