#!/usr/bin/env python3
"""End-to-end M1 exit-gate test suite for Blood `rgraphd` Stage-0 review engine & Stage-2 grounding.

Usage: python3 tools/review_test.py build/rgraphd
"""
import hashlib, json, os, shutil, socket, subprocess as sp, sys, tempfile, threading, time, uuid, zlib

B = os.path.abspath(sys.argv[1])
KIZUNA_REPO = "/home/jaikoo/Code/kizuna"
TOP = tempfile.mkdtemp(prefix="rgraphd-review-")
ENV = {k: v for k, v in os.environ.items() if not k.startswith("RGRAPHD_")}
EMPTY_SHA1 = "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
bad = 0


def check(name, ok, seen=""):
    global bad
    bad += not ok
    print(("ok   " if ok else "FAIL ") + name + ("" if ok else f"   {str(seen)[:500]}"), flush=True)


def git(d, *a, input_bytes=None):
    r = sp.run(
        ["git", "-C", d, "-c", "user.name=t", "-c", "user.email=t@example.com", *a],
        check=True,
        input=input_bytes,
        capture_output=True,
    )
    return r.stdout.decode(errors="replace").strip()


def write(d, files):
    for f, text in files.items():
        path = os.path.join(d, f)
        os.makedirs(os.path.dirname(path) or ".", exist_ok=True)
        with open(path, "wb") as out:
            out.write(text if isinstance(text, bytes) else text.encode("utf-8"))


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


class Server:
    def __init__(self, d, repos, *options, token=True, env=None):
        self.cache = os.path.join(d, "cache")
        os.makedirs(d, exist_ok=True)
        write(d, {"token": "review-secret-token\n"})
        self.log = open(os.path.join(d, "log"), "ab")
        cmd = [
            B, "serve-bare",
            "--repos-root", repos,
            "--listen", "127.0.0.1:0",
            "--cache-dir", self.cache,
            *(["--token-file", os.path.join(d, "token")] if token else []),
            *options,
        ]
        self.p = sp.Popen(cmd, stdout=sp.PIPE, stderr=self.log, text=True, env={**ENV, **(env or {})})
        line = self.p.stdout.readline()
        assert line.startswith("Listening on "), f"server failed to start: {line}"
        self.host, port = line[len("Listening on "):].strip().rsplit(":", 1)
        self.host, self.port = self.host.strip("[]"), int(port)

    def connect(self, timeout=15):
        return socket.create_connection((self.host, self.port), timeout=timeout)

    def call(self, method, path, body, token="review-secret-token"):
        raw_body = body if isinstance(body, bytes) else json.dumps(body).encode("utf-8")
        auth = f"Authorization: Bearer {token}\r\n" if token is not None else ""
        req = (
            f"{method} {path} HTTP/1.1\r\nHost: x\r\nContent-Length: {len(raw_body)}\r\n{auth}\r\n"
        ).encode("ascii") + raw_body
        s = self.connect()
        try:
            s.sendall(req)
        except OSError:
            pass
        resp = everything(s)
        head, _, text = resp.partition(b"\r\n\r\n")
        if not head:
            return (0, None, resp)
        code = int(head.split()[1])
        return (code, json.loads(text) if text else None, text)

    def post(self, path, body, token="review-secret-token"):
        code, data, _ = self.call("POST", path, body, token=token)
        return (code, data)

    def alive(self):
        code, data, _ = self.call("GET", "/healthz", b"", token=None)
        return self.p.poll() is None and code == 200 and data == {"status": "ok"}

    def rss_kb(self):
        with open(f"/proc/{self.p.pid}/status") as f:
            for line in f:
                if line.startswith("VmRSS:"):
                    return int(line.split()[1])
        return 0

    def stop(self):
        self.p.terminate()
        try:
            self.p.wait(timeout=5)
        except sp.TimeoutExpired:
            self.p.kill()
            self.p.wait()
        self.p.stdout.close()
        self.log.close()


def wait_pack(srv, body, timeout=20.0):
    deadline = time.monotonic() + timeout
    saw_pending = False
    while time.monotonic() < deadline:
        code, data = srv.post("/v1/review-pack", body)
        if code == 202 and data and data.get("status") == "index_pending":
            saw_pending = True
            time.sleep(0.05)
            continue
        return (code, data, saw_pending)
    return (0, None, saw_pending)


def make_fixture(name):
    d = os.path.join(TOP, name)
    work = os.path.join(d, "work")
    repos = os.path.join(d, "repos")
    os.makedirs(work)
    os.makedirs(repos)
    git(work, "init", "-q")
    write(work, {
        "Cargo.toml": "[package]\nname = 'demo'\nversion = '0.1.0'\n",
        "src/lib.rs": "pub mod caller;\npub fn target(x: i32) -> i32 { x + 1 }\n",
        "src/caller.rs": "pub fn call_it() -> i32 {\n    let tok = \"ghp_1234567890abcdef1234567890abcdef1234\";\n    crate::target(tok.len() as i32)\n}\n",
        "src/keep.rs": "pub fn keep() -> i32 { 42 }\n",
    })
    git(work, "add", "-A")
    git(work, "commit", "-qm", "base")
    base = git(work, "rev-parse", "HEAD")
    bare = os.path.join(repos, "demo.git")
    git(work, "clone", "-q", "--bare", ".", bare)
    return d, work, repos, bare, base


def test_cold_index_and_pack_and_ground():
    d, work, repos, bare, base = make_fixture("core")
    # Modify target, add Bidi filename, add secret & Bidi in hunk, add rename pair, add .env.production, add CST violations.
    bidi = "\u202E"
    bidi_file = f"src/bidi_{bidi}_name.rs"
    write(work, {
        "src/lib.rs": (
            "pub mod caller;\n"
            "pub fn target(x: i32) -> i32 {\n"
            f"    let _k = \"AKIAIOSFODNN7EXAMPLE\"; // {bidi}admin\n"
            "    let _p = std::ptr::null::<u8>();\n"
            "    unsafe { *_p as i32 } + x + 2\n"
            "}\n"
        ),
        bidi_file: "pub fn sneaky() -> i32 { 1 }\n",
        "src/moved/keep.rs": "pub fn keep() -> i32 { 42 }\n",
        ".env.production": "DATABASE_URL=postgres://user:pass@host/db\n",
    })
    os.remove(os.path.join(work, "src/keep.rs"))
    git(work, "add", "-A")
    git(work, "commit", "-qm", "head")
    head = git(work, "rev-parse", "HEAD")
    git(work, "push", "-q", bare, "HEAD:refs/heads/main", "-f")

    changed = ["src/lib.rs", bidi_file, "src/keep.rs", "src/moved/keep.rs", ".env.production"]
    srv = Server(d, repos)
    try:
        # 1. review-plan works deterministically (cold or warm) and checks over_review_cap.
        plan_req = {
            "repo_id": "demo",
            "storage_path": "demo.git",
            "base_oid": base,
            "merge_base_oid": base,
            "head_oid": head,
            "changed_files": changed,
            "changed_digest": "d" * 64,
        }
        code, p1 = srv.post("/v1/review-plan", plan_req)
        code2, p2 = srv.post("/v1/review-plan", plan_req)
        check("review-plan ok & deterministic plan_digest",
              code == 200 and code2 == 200 and p1["status"] == "ok" and p1["plan_digest"] == p2["plan_digest"] and len(p1["clusters"]) >= 1,
              (code, p1))

        # over_review_cap (> 2000 changed files)
        big_req = {**plan_req, "changed_files": [f"f/{i}.rs" for i in range(2001)]}
        code_cap, cap_data = srv.post("/v1/review-plan", big_req)
        check("review-plan over_review_cap > 2000 files",
              code_cap == 200 and cap_data["status"] == "over_review_cap" and cap_data["reason"] == "too_many_changed_files",
              (code_cap, cap_data))

        # 2. Cold cache miss on /v1/review-pack returns 202 index_pending, schedules deduplicated bg build, succeeds on retry!
        pack_req = {
            "repo_id": "demo",
            "storage_path": "demo.git",
            "base_oid": base,
            "merge_base_oid": base,
            "head_oid": head,
            "cluster_id": "c01",
            "file_subset": changed,
            "byo_cloud": True,
        }
        code, pack, saw_pending = wait_pack(srv, pack_req)
        check("cold miss returns 202 index_pending then succeeds on retry",
              saw_pending and code == 200 and pack and pack.get("status") == "ok",
              (saw_pending, code, pack.get("status") if pack else None))

        raw_pack_str = json.dumps(pack)
        check("secret redaction in diff hunk AND 1-hop caller context (zero raw secret leak)",
              "AKIAIOSFODNN7EXAMPLE" not in raw_pack_str
              and "ghp_1234567890abcdef1234567890abcdef1234" not in raw_pack_str
              and "[REDACTED_SECRET:aws_access_key]" in raw_pack_str
              and "[REDACTED_SECRET:github_token]" in raw_pack_str,
              raw_pack_str[:500])
        check("Trojan Source Bidi visibly escaped across diff hunk AND filename (zero raw U+202E)",
              "\u202E" not in raw_pack_str and "\\u{202E}" in raw_pack_str,
              raw_pack_str[:500])
        check("BYO cloud denylist whole-file redacts .env.production",
              "DATABASE_URL=postgres" not in raw_pack_str and "[REDACTED_BYO_CLOUD_SECRET_FILE]" in raw_pack_str,
              raw_pack_str[:500])
        check("ambiguous rename marked with old_path/new_path",
              any(f.get("rename_ambiguous") and f.get("old_path") == "src/keep.rs" and f.get("new_path") == "src/moved/keep.rs"
                  for f in pack.get("files", [])),
              pack.get("files"))
        tf_rules = {tf["rule"]: tf for tf in pack.get("tool_findings", [])}
        check("tool_findings emit secret blockers, Bidi blocker, and Rust unsafe CST rule with producer=tool",
              all(tf["producer"] == "tool" for tf in pack["tool_findings"])
              and "security/secret-aws-key" in tf_rules and tf_rules["security/secret-aws-key"]["severity"] == "blocker"
              and "security/secret-github-token" in tf_rules and tf_rules["security/secret-github-token"]["severity"] == "blocker"
              and "security/trojan-source-bidi" in tf_rules and tf_rules["security/trojan-source-bidi"]["severity"] == "blocker"
              and "rust/unsafe-missing-safety-comment" in tf_rules,
              list(tf_rules.keys()))
        check("1-hop caller context included from warm snapshot",
              any(ev["kind"] == "caller_context" and ev["path"] == "src/caller.rs" and ev["origin"] == "source"
                  for ev in pack.get("evidence", [])),
              [(e["id"], e["kind"], e["path"], e["origin"]) for e in pack.get("evidence", [])])

        # 3. Stage-2 pure grounding tests.
        diff_ev = next(e["id"] for e in pack["evidence"] if e["kind"] == "diff_hunk" and e["path"] == "src/lib.rs")
        # Auth enforced on /v1/review-ground.
        unauth_code, _ = srv.post("/v1/review-ground", {"pack": pack, "candidates": []}, token="wrong")
        check("review-ground enforces bearer auth", unauth_code == 401, unauth_code)

        # Valid + duplicate + hallucinated + secret-leaking candidates.
        g_code, g_ok = srv.post("/v1/review-ground", {
            "pack": pack,
            "candidates": [
                {
                    "specialist": "correctness",
                    "severity": "blocker",
                    "rule": "rust/null-deref",
                    "evidence_ids": [diff_ev],
                    "title": "Null pointer dereference in target()",
                    "impact": "Immediate UB / SIGSEGV when target() executes",
                    "trigger": "Call target(1)",
                    "head_oid": head,
                    "merge_base_oid": base,
                },
                {
                    "specialist": "security",
                    "severity": "blocker",
                    "rule": "rust/null-deref",
                    "evidence_ids": [diff_ev],
                    "title": "Duplicate from Pass B",
                    "impact": "Same bug",
                    "trigger": "Call target(1)",
                },
                {
                    "severity": "major",
                    "rule": "fake/hallucinated",
                    "evidence_ids": ["ev_9999"],
                    "title": "Non-existent citation",
                    "impact": "None",
                    "trigger": "None",
                },
                {
                    "severity": "major",
                    "rule": "leak/test",
                    "evidence_ids": [diff_ev],
                    "title": "Leaks ghp_1234567890abcdef1234567890abcdef1234",
                    "impact": "Leaks token",
                    "trigger": "Always",
                },
            ],
        })
        check("review-ground accepts valid (producer=model), collapses duplicate, drops hallucinated & secret-leaking",
              g_code == 200 and g_ok["status"] == "ok"
              and len(g_ok["grounded_findings"]) == 1
              and g_ok["grounded_findings"][0]["producer"] == "model"
              and g_ok["dropped_count"] == 3
              and "ungrounded_evidence_id" in g_ok["drop_reasons"]
              and "unredacted_secret_in_candidate" in g_ok["drop_reasons"]
              and "duplicate_candidate" in g_ok["drop_reasons"],
              (g_code, g_ok))

        # 100% ungrounded -> review_incomplete.
        g_code2, g_inc = srv.post("/v1/review-ground", {
            "pack": pack,
            "candidates": [{
                "severity": "major",
                "rule": "fake/only",
                "evidence_ids": ["ev_8888"],
                "title": "Ghost",
                "impact": "Ghost",
                "trigger": "Ghost",
            }],
        })
        check("review-ground returns review_incomplete when 100% of non-empty candidates fail",
              g_code2 == 200 and g_inc["status"] == "review_incomplete" and g_inc["grounded_findings"] == [],
              (g_code2, g_inc))

        # Forged pack_digest -> review_incomplete.
        forged_pack = dict(pack)
        forged_pack["pack_digest"] = "0" * 64
        g_code3, g_forged = srv.post("/v1/review-ground", {
            "pack": forged_pack,
            "candidates": [{
                "severity": "major",
                "rule": "r",
                "evidence_ids": [diff_ev],
                "title": "T",
                "impact": "I",
                "trigger": "G",
            }],
        })
        check("review-ground rejects forged pack_digest as review_incomplete",
              g_code3 == 200 and g_forged["status"] == "review_incomplete" and "pack_digest_mismatch" in g_forged["drop_reasons"],
              (g_code3, g_forged))

        # Adversarial regression: specialist secret smuggling, note->blocker severity promotion, raw Bidi in candidate.
        g_code4, g_adv = srv.post("/v1/review-ground", {
            "pack": pack,
            "candidates": [
                {
                    "specialist": "ghp_1234567890abcdef1234567890abcdef1234",
                    "severity": "major",
                    "rule": "smuggle/spec",
                    "evidence_ids": [diff_ev],
                    "title": "T",
                    "impact": "I",
                    "trigger": "G",
                },
                {
                    "specialist": "correctness",
                    "severity": "note",
                    "rule": "sev/test",
                    "evidence_ids": [diff_ev],
                    "title": "Low priority",
                    "impact": "Low",
                    "trigger": "Low",
                },
                {
                    "specialist": "security",
                    "severity": "blocker",
                    "rule": "sev/test",
                    "evidence_ids": [diff_ev],
                    "title": "High \u202E priority blocker",
                    "impact": "Critical",
                    "trigger": "Always",
                },
            ],
        })
        raw_g4 = json.dumps(g_adv)
        check("review-ground blocks specialist secrets, keeps blocker over note, escapes Bidi in prose",
              g_code4 == 200 and g_adv["status"] == "ok"
              and len(g_adv["grounded_findings"]) == 1
              and g_adv["grounded_findings"][0]["severity"] == "blocker"
              and "ghp_" not in raw_g4 and "\u202E" not in raw_g4 and "\\u{202E}" in raw_g4
              and "invalid_specialist" in g_adv["drop_reasons"],
              (g_code4, g_adv))
    finally:
        srv.stop()


def test_adversarial_regressions():
    """Regression suite for all 15 adversarial review findings."""
    d, work, repos, bare, base = make_fixture("adversarial")

    # 1. Packed & delta 12 MiB bomb (repacked so ZERO loose objects exist!).
    raw_big1 = (b"PACKBOMB01234567" * (768 * 1024))  # 12 MiB
    raw_big2 = raw_big1[:-16] + b"DELTA_CHANGED_02"   # 12 MiB delta of big1
    write(work, {"packed_bomb.bin": raw_big1})
    git(work, "add", "-A")
    git(work, "commit", "-qm", "packed base")
    p_base = git(work, "rev-parse", "HEAD")
    write(work, {"packed_bomb.bin": raw_big2})
    git(work, "add", "-A")
    git(work, "commit", "-qm", "packed delta")
    p_head = git(work, "rev-parse", "HEAD")
    git(work, "push", "-q", bare, "HEAD:refs/heads/packed", "-f")
    # Force full repack + prune loose objects in bare repo so objects exist ONLY in .pack!
    git(bare, "repack", "-a", "-d", "-f", "-q")
    git(bare, "prune-packed", "-q")

    # 2. Mid-key PEM hunk (25-line PEM key modified at line 15) + 1-hop 25-line PEM caller
    #    + BYO cloud 1-hop credentials.rs + NUL binary secret/Bidi + raw path in limitations
    #    + deleted secret (0 blockers!) + line-1 added secret (exact line 1!).
    git(work, "checkout", "-q", base)
    pem_lines_base = ["// -----BEGIN RSA PRIVATE KEY-----"] + [f"// MIIEpAIBAAKCAQEAKEYLINE{i:02d}SECRETBYTESXYZ" for i in range(1, 24)] + ["// -----END RSA PRIVATE KEY-----"]
    pem_lines_head = list(pem_lines_base)
    pem_lines_head[14] = "// MIIEpAIBAAKCAQEAKEYLINE14MODIFIEDMIDKEY"
    write(work, {
        "src/pem_mid.rs": "pub fn p() {}\n" + "\n".join(pem_lines_base) + "\n",
        "src/pem_caller.rs": (
            "pub fn pem_caller() -> i32 {\n"
            + "\n".join(pem_lines_base)
            + "\n    crate::target(1)\n}\n"
        ),
        "src/credentials.rs": "pub fn use_creds() -> i32 {\n    let _s = \"TOP_SECRET_CRED_MARKER\";\n    crate::target(2)\n}\n",
        "src/remove_tok.rs": "pub fn f() -> &'static str { \"ghp_1234567890abcdef1234567890abcdef1234\" }\n",
        "src/add_tok_l1.rs": "pub fn clean() -> i32 { 1 }\n",
    })
    git(work, "add", "-A")
    git(work, "commit", "-qm", "adv base")
    adv_base = git(work, "rev-parse", "HEAD")

    bad_bin_name = "assets/ghs_1234567890abcdef1234567890abcdef_\u202E.bin"
    write(work, {
        "src/lib.rs": "pub mod caller;\npub mod pem_caller;\npub mod credentials;\npub fn target(x: i32) -> i32 { x + 99 }\n",
        "src/pem_mid.rs": "pub fn p() {}\n" + "\n".join(pem_lines_head) + "\n",
        "src/remove_tok.rs": "pub fn f() -> &'static str { \"cleaned\" }\n",
        "src/add_tok_l1.rs": "const T: &str = \"ghu_1234567890abcdef1234567890abcdef\";\npub fn clean() -> i32 { 1 }\n",
        bad_bin_name: b"\x00\x00\x00 ghr_1234567890abcdef1234567890abcdef \xe2\x80\xae\n",
    })
    git(work, "add", "-A")
    git(work, "commit", "-qm", "adv head")
    adv_head = git(work, "rev-parse", "HEAD")
    git(work, "push", "-q", bare, "HEAD:refs/heads/adv", "-f")
    git(work, "push", "-q", bare, f"{adv_base}:refs/heads/adv_base", "-f")

    # 3. Thousands of diff hunks for O(N) non-quadratic pack trimming (< 1s!).
    git(work, "checkout", "-q", base)
    many_hunks_base = []
    many_hunks_head = []
    for i in range(1200):
        many_hunks_base.append(f"val_{i} = 0")
        many_hunks_head.append(f"val_{i} = 1")
        for j in range(7):
            line = f"ctx_{i}_{j} = keep"
            many_hunks_base.append(line)
            many_hunks_head.append(line)
    write(work, {"many.txt": "\n".join(many_hunks_base) + "\n"})
    git(work, "add", "-A")
    git(work, "commit", "-qm", "many base")
    m_base = git(work, "rev-parse", "HEAD")
    write(work, {"many.txt": "\n".join(many_hunks_head) + "\n"})
    git(work, "add", "-A")
    git(work, "commit", "-qm", "many head")
    m_head = git(work, "rev-parse", "HEAD")
    git(work, "push", "-q", bare, "HEAD:refs/heads/many_hunks", "-f")
    git(work, "push", "-q", bare, f"{m_base}:refs/heads/many_hunks_base", "-f")

    srv = Server(d, repos)
    try:
        for oid in [p_head, adv_head, m_head]:
            ci, _ = srv.post("/v1/index-ref", {"repo_id": "demo", "storage_path": "demo.git", "commit_oid": oid})
            assert ci == 200

        # Finding #1: Packed + delta 12 MiB bomb rejected pre-inflation without OOM!
        rss_before = srv.rss_kb()
        cp, dp = srv.post("/v1/review-pack", {
            "repo_id": "demo", "storage_path": "demo.git", "base_oid": p_base, "merge_base_oid": p_base,
            "head_oid": p_head, "cluster_id": "c01", "file_subset": ["packed_bomb.bin"],
        })
        rss_after = srv.rss_kb()
        cplan, dplan = srv.post("/v1/review-plan", {
            "repo_id": "demo", "storage_path": "demo.git", "base_oid": p_base, "merge_base_oid": p_base,
            "head_oid": p_head, "changed_files": ["packed_bomb.bin"], "changed_digest": "f" * 64,
        })
        check("packed + delta 12 MiB bomb rejected pre-inflation as oversized_blob without OOM",
              cp == 200 and dp["status"] == "oversized_blob" and (rss_after - rss_before) < 8192
              and cplan == 200 and dplan["status"] == "ok",
              (cp, dp, rss_after - rss_before, cplan, dplan))

        # Findings #3, #4, #7, #8, #9, #13:
        ca, pa = srv.post("/v1/review-pack", {
            "repo_id": "demo", "storage_path": "demo.git", "base_oid": adv_base, "merge_base_oid": adv_base,
            "head_oid": adv_head, "cluster_id": "c01",
            "file_subset": ["src/lib.rs", "src/pem_mid.rs", "src/remove_tok.rs", "src/add_tok_l1.rs", bad_bin_name],
            "byo_cloud": True,
        })
        raw_pa = json.dumps(pa)
        check("mid-key PEM hunk AND 1-hop 25-line PEM snippet leak ZERO raw key lines",
              ca == 200 and pa["status"] == "ok"
              and "KEYLINE14MODIFIEDMIDKEY" not in raw_pa
              and "KEYLINE05SECRETBYTESXYZ" not in raw_pa
              and "[REDACTED_SECRET:private_key]" in raw_pa,
              raw_pa[:500])
        check("BYO cloud denylist redacts untouched 1-hop src/credentials.rs",
              "TOP_SECRET_CRED_MARKER" not in raw_pa
              and any("byo_cloud_redacted_1hop_context:src/credentials.rs" in l for l in pa.get("limitations", [])),
              pa.get("limitations"))
        check("NUL-byte binary file scanned for secrets & Bidi + records binary_file_unscanned_cst + sanitizes limitations",
              "ghs_" not in raw_pa and "ghr_" not in raw_pa and "ghu_" not in raw_pa and "\u202E" not in raw_pa
              and any(l.startswith("binary_file_unscanned_cst:") and "ghs_" not in l and "\u202E" not in l for l in pa.get("limitations", []))
              and any(tf["rule"] == "security/secret-github-token" and tf["path"].startswith("assets/") for tf in pa["tool_findings"])
              and any(tf["rule"] == "security/trojan-source-bidi" and tf["path"].startswith("assets/") for tf in pa["tool_findings"]),
              (pa.get("limitations"), pa.get("tool_findings")))
        remove_findings = [tf for tf in pa["tool_findings"] if tf["path"] == "src/remove_tok.rs"]
        add_l1_findings = [tf for tf in pa["tool_findings"] if tf["path"] == "src/add_tok_l1.rs" and tf["rule"] == "security/secret-github-token"]
        check("removing a secret redacts hunk with 0 blockers; adding secret on line 1 reports exact line 1",
              len(remove_findings) == 0
              and "ghp_1234567890" not in raw_pa
              and any(e["path"] == "src/remove_tok.rs" and "[REDACTED_SECRET:github_token]" in e["snippet"] for e in pa["evidence"])
              and len(add_l1_findings) == 1 and add_l1_findings[0]["start_line"] == 1,
              (remove_findings, add_l1_findings))

        # Finding #2: 1,200 hunks trimmed in O(N) well under 1 second to <= 256 KiB!
        t0 = time.monotonic()
        cm, pm, raw_m = srv.call("POST", "/v1/review-pack", {
            "repo_id": "demo", "storage_path": "demo.git", "base_oid": m_base, "merge_base_oid": m_base,
            "head_oid": m_head, "cluster_id": "c01", "file_subset": ["many.txt"],
        })
        dt_trim = time.monotonic() - t0
        check(f"1200-hunk pack trimmed in O(N) ({dt_trim*1000:.1f}ms, {len(raw_m)}B <= 256 KiB)",
              cm == 200 and pm["status"] == "ok" and len(raw_m) <= 262144 and dt_trim < 1.0
              and "truncated_evidence_items_for_pack_size_cap" in pm.get("limitations", []),
              (cm, len(raw_m), dt_trim, pm.get("limitations")))
    finally:
        srv.stop()


def test_zlib_bomb_and_cumulative_cap():
    d, work, repos, bare, base = make_fixture("bomb")
    # Build a true <=50 KiB zlib-bomb loose object expanding to 12 MiB directly in the bare repo!
    raw_bomb = b"A" * (12 * 1024 * 1024)
    hdr = f"blob {len(raw_bomb)}\0".encode("ascii")
    bomb_oid = hashlib.sha1(hdr + raw_bomb).hexdigest()
    compressed = zlib.compress(hdr + raw_bomb, level=9)
    compressed_sz = len(compressed)
    for obj_root in [os.path.join(work, ".git", "objects"), os.path.join(bare, "objects")]:
        p = os.path.join(obj_root, bomb_oid[:2], bomb_oid[2:])
        os.makedirs(os.path.dirname(p), exist_ok=True)
        with open(p, "wb") as f:
            f.write(compressed)
    git(work, "update-index", "--add", "--cacheinfo", f"100644,{bomb_oid},bomb.txt")
    git(work, "commit", "-qm", "add bomb")
    bomb_head = git(work, "rev-parse", "HEAD")
    # Push commit + tree directly without recompressing the loose bomb blob.
    git(work, "push", "-q", bare, "HEAD:refs/heads/bomb", "-f")
    # Ensure the loose bomb object is present in bare/objects (in case push repacked it).
    bare_loose = os.path.join(bare, "objects", bomb_oid[:2], bomb_oid[2:])
    if not os.path.exists(bare_loose):
        os.makedirs(os.path.dirname(bare_loose), exist_ok=True)
        with open(bare_loose, "wb") as f:
            f.write(compressed)

    # Also build a second commit with 5 files of 240 KiB each (1.2 MiB cumulative > 1 MiB budget, each <= 256 KiB).
    git(work, "checkout", "-q", base)
    for i in range(5):
        write(work, {f"big/part_{i}.txt": (f"line_{i}_" + "x" * 90 + "\n") * 2400})
    git(work, "add", "-A")
    git(work, "commit", "-qm", "add 5x240k")
    cum_head = git(work, "rev-parse", "HEAD")
    git(work, "push", "-q", bare, "HEAD:refs/heads/cum", "-f")

    # Also build a commit with 17 distinct 130 KiB files (>16 clusters in review-plan -> over_review_cap).
    git(work, "checkout", "-q", base)
    many_files = []
    for i in range(17):
        fp = f"mod_{i:02d}/big.txt"
        many_files.append(fp)
        write(work, {fp: (f"m{i:02d}_" + "y" * 96 + "\n") * 1300})
    git(work, "add", "-A")
    git(work, "commit", "-qm", "add 17 large clusters")
    many_head = git(work, "rev-parse", "HEAD")
    git(work, "push", "-q", bare, "HEAD:refs/heads/many", "-f")

    srv = Server(d, repos)
    try:
        # Warm graph cache for both commits.
        c1, _ = srv.post("/v1/index-ref", {"repo_id": "demo", "storage_path": "demo.git", "commit_oid": bomb_head})
        c2, _ = srv.post("/v1/index-ref", {"repo_id": "demo", "storage_path": "demo.git", "commit_oid": cum_head})
        assert c1 == 200 and c2 == 200
        rss_before = srv.rss_kb()
        code, resp = srv.post("/v1/review-pack", {
            "repo_id": "demo",
            "storage_path": "demo.git",
            "base_oid": base,
            "merge_base_oid": base,
            "head_oid": bomb_head,
            "cluster_id": "c01",
            "file_subset": ["bomb.txt"],
        })
        rss_after = srv.rss_kb()
        check(f"zlib bomb ({compressed_sz} B -> 12 MiB) rejected pre-allocation as oversized_blob without OOM",
              compressed_sz <= 51200 and code == 200 and resp["status"] == "oversized_blob"
              and resp["blob_bytes"] == 12 * 1024 * 1024 and srv.alive() and (rss_after - rss_before) < 8192,
              (compressed_sz, code, resp, rss_after - rss_before))

        code_c, resp_c = srv.post("/v1/review-pack", {
            "repo_id": "demo",
            "storage_path": "demo.git",
            "base_oid": base,
            "merge_base_oid": base,
            "head_oid": cum_head,
            "cluster_id": "c01",
            "file_subset": [f"big/part_{i}.txt" for i in range(5)],
        })
        check("1 MiB cumulative cluster blob budget enforced fail-closed",
              code_c == 200 and resp_c["status"] == "oversized_blob" and resp_c.get("reason") == "cluster_blob_budget_exceeded",
              (code_c, resp_c))

        code_m, resp_m = srv.post("/v1/review-plan", {
            "repo_id": "demo",
            "storage_path": "demo.git",
            "base_oid": base,
            "merge_base_oid": base,
            "head_oid": many_head,
            "changed_files": many_files,
            "changed_digest": "e" * 64,
        })
        check("review-plan over_review_cap > 16 clusters",
              code_m == 200 and resp_m["status"] == "over_review_cap" and resp_m.get("reason") == "too_many_clusters",
              (code_m, resp_m))
    finally:
        srv.stop()


def test_symlinks_and_gitlinks():
    d, work, repos, bare, base = make_fixture("special")
    # Add symlink traversal, symlink with Bidi+secret, and submodule gitlink changing OID.
    os.makedirs(os.path.join(work, "links"), exist_ok=True)
    os.symlink("../etc/passwd", os.path.join(work, "links/escape"))
    os.symlink("local_\u202E_ghp_abcdef1234567890abcdef1234567890abcd", os.path.join(work, "links/tricky"))
    old_sub = "11" * 20
    new_sub = "22" * 20
    git(work, "update-index", "--add", "--cacheinfo", f"160000,{old_sub},sub/mod")
    git(work, "add", "links")
    git(work, "commit", "-qm", "with old gitlink")
    mid = git(work, "rev-parse", "HEAD")

    git(work, "update-index", "--cacheinfo", f"160000,{new_sub},sub/mod")
    git(work, "commit", "-qm", "update gitlink")
    head = git(work, "rev-parse", "HEAD")
    git(work, "push", "-q", bare, "HEAD:refs/heads/special", "-f")
    git(work, "push", "-q", bare, f"{mid}:refs/heads/mid", "-f")

    srv = Server(d, repos)
    try:
        c, _ = srv.post("/v1/index-ref", {"repo_id": "demo", "storage_path": "demo.git", "commit_oid": head})
        assert c == 200
        code, pack = srv.post("/v1/review-pack", {
            "repo_id": "demo",
            "storage_path": "demo.git",
            "base_oid": base,
            "merge_base_oid": base,
            "head_oid": head,
            "cluster_id": "c01",
            "file_subset": ["links/escape", "links/tricky", "sub/mod"],
        })
        raw = json.dumps(pack)
        files_by_path = {f["path"]: f for f in pack.get("files", [])}
        ev_by_path = {e["path"]: e for e in pack.get("evidence", [])}
        rules = {tf["rule"] for tf in pack.get("tool_findings", [])}
        check("symlink traversal, symlink Bidi/secret, and gitlink explicitly emitted",
              code == 200 and pack["status"] == "ok"
              and files_by_path.get("links/escape", {}).get("kind") == "symlink"
              and ev_by_path.get("links/escape", {}).get("kind") == "symlink"
              and "security/symlink-traversal" in rules
              and "security/trojan-source-bidi" in rules
              and "security/secret-github-token" in rules
              and "ghp_abcdef" not in raw and "\u202E" not in raw and "\\u{202E}" in raw
              and files_by_path.get("sub/mod", {}).get("kind") == "gitlink"
              and files_by_path.get("sub/mod", {}).get("new_oid") == new_sub,
              (files_by_path, rules))

        # Verify gitlink old_oid -> new_oid transition from mid -> head.
        code2, pack2 = srv.post("/v1/review-pack", {
            "repo_id": "demo",
            "storage_path": "demo.git",
            "base_oid": mid,
            "merge_base_oid": mid,
            "head_oid": head,
            "cluster_id": "c01",
            "file_subset": ["sub/mod"],
        })
        gl = pack2["files"][0]
        check("gitlink emits exact old_oid and new_oid",
              code2 == 200 and gl["kind"] == "gitlink" and gl["old_oid"] == old_sub and gl["new_oid"] == new_sub,
              gl)
    finally:
        srv.stop()


def test_residency_strict_pins():
    d, work, repos, bare, base = make_fixture("residency")
    # Case 1: --require-residency-pins flag without .repo-residency rejects unpinned review endpoints.
    srv_flag = Server(d + "/flag", repos, "--require-residency-pins")
    try:
        c_plan, _ = srv_flag.post("/v1/review-plan", {
            "repo_id": "demo", "storage_path": "demo.git", "base_oid": base, "merge_base_oid": base,
            "head_oid": base, "changed_files": ["src/lib.rs"], "changed_digest": "a" * 64,
        })
        c_pack, _ = srv_flag.post("/v1/review-pack", {
            "repo_id": "demo", "storage_path": "demo.git", "base_oid": base, "merge_base_oid": base,
            "head_oid": base, "cluster_id": "c01", "file_subset": ["src/lib.rs"],
        })
        # Pure /v1/review-ground still works without pins!
        c_ground, g_data = srv_flag.post("/v1/review-ground", {
            "pack": {"version": 1, "repo_id": "r", "base_oid": "a", "merge_base_oid": "a", "head_oid": "b",
                     "cluster_id": "c01", "pack_digest": "0" * 64, "reviewed": [], "evidence": []},
            "candidates": [],
        })
        check("--require-residency-pins rejects unpinned review-plan/review-pack (400) while review-ground stays pure",
              c_plan == 400 and c_pack == 400 and c_ground == 200 and g_data["status"] == "review_incomplete",
              (c_plan, c_pack, c_ground, g_data))
    finally:
        srv_flag.stop()

    # Case 2: `.repo-residency` beside `repos/` rejects unpinned review-plan/review-pack, accepts 4-field pinned!
    data_dir = os.path.join(TOP, "residency-managed")
    r_repos = os.path.join(data_dir, "repos")
    marks = os.path.join(data_dir, ".repo-residency")
    repo_uuid = str(uuid.uuid4())
    root_uuid = str(uuid.uuid4())
    nonce_uuid = str(uuid.uuid4())
    storage_rel = f"{repo_uuid[:2]}/{repo_uuid}.git"
    os.makedirs(os.path.join(r_repos, repo_uuid[:2]), exist_ok=True)
    shutil.copytree(bare, os.path.join(r_repos, storage_rel))
    os.makedirs(marks, mode=0o700)
    os.chmod(marks, 0o700)
    for sub in [repo_uuid, ".probe"]:
        p = os.path.join(marks, sub)
        os.makedirs(p, mode=0o700)
        os.chmod(p, 0o700)
        lock_p = os.path.join(p, "pin.lock")
        open(lock_p, "wb").close()
        os.chmod(lock_p, 0o600)
    gen_path = os.path.join(marks, repo_uuid, "generation")
    with open(gen_path, "wb") as f:
        f.write((
            f'{{"v":1,"root_id":"{root_uuid}","repository_id":"{repo_uuid}",'
            f'"storage_path":"{storage_rel}","residency_epoch":3,"state":"hot"}}'
        ).encode())
    os.chmod(gen_path, 0o600)
    probe_gen = os.path.join(marks, ".probe", "generation")
    with open(probe_gen, "wb") as f:
        f.write(json.dumps({"root_id": root_uuid, "nonce": nonce_uuid}).encode())
    os.chmod(probe_gen, 0o600)

    srv_res = Server(data_dir + "/srv", r_repos)
    try:
        # Discover instance UUID via /v1/capabilities.
        c_cap, cap_obj, _ = srv_res.call("GET", "/v1/capabilities", b"")
        assert c_cap == 200 and cap_obj["probe"]["result"] == "held", (c_cap, cap_obj)
        instance_id = cap_obj["instance"]

        unpinned = {
            "repo_id": repo_uuid, "storage_path": storage_rel, "base_oid": base, "merge_base_oid": base,
            "head_oid": base, "changed_files": ["src/lib.rs"], "changed_digest": "a" * 64,
        }
        c_up_plan, _ = srv_res.post("/v1/review-plan", unpinned)
        c_up_pack, _ = srv_res.post("/v1/review-pack", {
            "repo_id": repo_uuid, "storage_path": storage_rel, "base_oid": base, "merge_base_oid": base,
            "head_oid": base, "cluster_id": "c01", "file_subset": ["src/lib.rs"],
        })
        check(".repo-residency present rejects unpinned review-plan & review-pack",
              c_up_plan in (400, 409) and c_up_pack in (400, 409),
              (c_up_plan, c_up_pack))

        pins = {"root_id": root_uuid, "instance": instance_id, "residency_epoch": 3, "residency_version": 1}
        c_pin_plan, pin_plan = srv_res.post("/v1/review-plan", {**unpinned, **pins})
        c_pin_pack, pin_pack, _ = wait_pack(srv_res, {
            "repo_id": repo_uuid, "storage_path": storage_rel, "base_oid": base, "merge_base_oid": base,
            "head_oid": base, "cluster_id": "c01", "file_subset": ["src/lib.rs"], **pins,
        })
        check("4-field pinned review-plan & review-pack (including bg index re-acquiring pins) succeed",
              c_pin_plan == 200 and pin_plan["status"] == "ok" and c_pin_pack == 200 and pin_pack["status"] == "ok",
              (c_pin_plan, c_pin_pack, pin_pack.get("status") if pin_pack else None))
    finally:
        srv_res.stop()


def test_review_semaphore_priority():
    d, work, repos, bare, base = make_fixture("prio")
    srv = Server(d, repos, "--threads", "2")
    try:
        c, _ = srv.post("/v1/index-ref", {"repo_id": "demo", "storage_path": "demo.git", "commit_oid": base})
        assert c == 200

        # Hold `review_turn` by sending headers of a /v1/review-pack request and delaying the body.
        body1 = json.dumps({
            "repo_id": "demo", "storage_path": "demo.git", "base_oid": base, "merge_base_oid": base,
            "head_oid": base, "cluster_id": "c01", "file_subset": ["src/lib.rs"],
        }).encode("utf-8")
        hdr1 = (
            f"POST /v1/review-pack HTTP/1.1\r\nHost: x\r\nContent-Length: {len(body1)}\r\n"
            f"Authorization: Bearer review-secret-token\r\n\r\n"
        ).encode("ascii")
        s1 = srv.connect()
        s1.sendall(hdr1 + body1[:10])
        time.sleep(0.1)

        # Second concurrent review request MUST fast-fail 503 without blocking!
        t0 = time.monotonic()
        c_busy_pack, d_busy_pack = srv.post("/v1/review-pack", {
            "repo_id": "demo", "storage_path": "demo.git", "base_oid": base, "merge_base_oid": base,
            "head_oid": base, "cluster_id": "c01", "file_subset": ["src/lib.rs"],
        })
        c_busy_plan, _ = srv.post("/v1/review-plan", {
            "repo_id": "demo", "storage_path": "demo.git", "base_oid": base, "merge_base_oid": base,
            "head_oid": base, "changed_files": ["src/lib.rs"], "changed_digest": "a" * 64,
        })
        elapsed_busy = (time.monotonic() - t0) * 1000.0

        # Meanwhile /v1/impact MUST succeed immediately (not starved!).
        c_imp, imp_data = srv.post("/v1/impact", {
            "repo_id": "demo", "storage_path": "demo.git", "base_oid": base, "head_oid": base,
            "changed_files": ["src/lib.rs"],
        })

        # Finish first review request and confirm review_turn is released.
        s1.sendall(body1[10:])
        r1 = everything(s1)
        code1 = int(r1.split()[1]) if r1 else 0
        c_after, d_after = srv.post("/v1/review-pack", {
            "repo_id": "demo", "storage_path": "demo.git", "base_oid": base, "merge_base_oid": base,
            "head_oid": base, "cluster_id": "c01", "file_subset": ["src/lib.rs"],
        })

        check("1-permit review semaphore fast-fails concurrent review with 503 without starving /v1/impact",
              c_busy_pack == 503 and c_busy_plan == 503 and elapsed_busy < 200.0
              and c_imp == 200 and code1 == 200 and c_after == 200 and d_after["status"] == "ok",
              (c_busy_pack, c_busy_plan, elapsed_busy, c_imp, code1, c_after))
    finally:
        srv.stop()


def test_kizuna_clean_commits_and_latency():
    if not os.path.isdir(os.path.join(KIZUNA_REPO, ".git")):
        check("kizuna repo available", False, KIZUNA_REPO)
        return
    d = os.path.join(TOP, "kizuna-bench")
    repos = os.path.join(d, "repos")
    os.makedirs(repos)
    bare = os.path.join(repos, "kizuna.git")
    # Local read-only bare clone of /home/jaikoo/Code/kizuna (never modifies kizuna!).
    sp.run(["git", "clone", "-q", "--bare", "--no-hardlinks", KIZUNA_REPO, bare], check=True)

    # Pick >=25 recent single-parent non-merge commits with 1..32 changed files.
    log_out = git(bare, "log", "--no-merges", "-n", "120", "--format=%H %P")
    candidates = []
    for line in log_out.splitlines():
        parts = line.strip().split()
        if len(parts) != 2:
            continue
        head_sha, base_sha = parts[0], parts[1]
        files_out = git(bare, "diff-tree", "--no-commit-id", "--name-only", "-r", base_sha, head_sha)
        files = [f for f in files_out.splitlines() if f]
        if 1 <= len(files) <= 32:
            candidates.append((base_sha, head_sha, files))
        if len(candidates) >= 40:
            break

    srv = Server(d, repos, "--max-disk-cache-mb", "512")
    cst_rules = {
        "rust/unsafe-missing-safety-comment",
        "security/shell-exec",
        "security/sql-format-interpolation",
        "blood/allow-ffi-added",
    }
    latencies_ms = []
    cst_fps = []
    tested = 0
    try:
        for base_sha, head_sha, files in candidates:
            if tested >= 28:
                break
            # Warm cache for this commit first via /v1/index-ref.
            ci, _ = srv.post("/v1/index-ref", {"repo_id": "kizuna", "storage_path": "kizuna.git", "commit_oid": head_sha})
            if ci != 200:
                continue
            t0 = time.monotonic()
            code, pack = srv.post("/v1/review-pack", {
                "repo_id": "kizuna",
                "storage_path": "kizuna.git",
                "base_oid": base_sha,
                "merge_base_oid": base_sha,
                "head_oid": head_sha,
                "cluster_id": "c01",
                "file_subset": files,
            })
            dt_ms = (time.monotonic() - t0) * 1000.0
            if code != 200 or not pack:
                continue
            if pack.get("status") == "oversized_blob":
                # Skip commits touching huge lockfiles/fixtures (>256 KiB blob cap).
                continue
            if pack.get("status") != "ok":
                check(f"kizuna commit {head_sha[:8]} pack ok", False, pack)
                continue
            tested += 1
            latencies_ms.append(dt_ms)
            for tf in pack.get("tool_findings", []):
                if tf["rule"] in cst_rules:
                    cst_fps.append((head_sha[:8], tf["rule"], tf["path"], tf["start_line"], tf["title"]))
        latencies_ms.sort()
        p50 = latencies_ms[len(latencies_ms) // 2] if latencies_ms else 9999.0
        p95_idx = min(len(latencies_ms) - 1, int(len(latencies_ms) * 0.95)) if latencies_ms else 0
        p95 = latencies_ms[p95_idx] if latencies_ms else 9999.0
        pmax = latencies_ms[-1] if latencies_ms else 9999.0
        print(f"info kizuna clean commits={tested} warm latency p50={p50:.1f}ms p95={p95:.1f}ms max={pmax:.1f}ms cst_fps={len(cst_fps)}", flush=True)
        check(f"tested >=25 real clean kizuna commits ({tested}) with 0 CST FPs",
              tested >= 25 and len(cst_fps) == 0, cst_fps[:5])
        check(f"warm /v1/review-pack p95 latency < 250 ms (measured {p95:.1f} ms)",
              tested >= 25 and p95 < 250.0, f"p50={p50:.1f}ms p95={p95:.1f}ms max={p95:.1f}ms")
    finally:
        srv.stop()

    # Verify terminal `cache_capacity_exceeded` when disk cache budget (1 MiB) is smaller than kizuna's graph.
    if candidates:
        base_sha, head_sha, files = candidates[0]
        srv_tiny = Server(d + "/tiny", repos, "--max-disk-cache-mb", "1")
        try:
            code_cap, data_cap, saw_pend = wait_pack(srv_tiny, {
                "repo_id": "kizuna",
                "storage_path": "kizuna.git",
                "base_oid": base_sha,
                "merge_base_oid": base_sha,
                "head_oid": head_sha,
                "cluster_id": "c01",
                "file_subset": files[:1],
            }, timeout=30.0)
            check("disk cache budget exceeded surfaces terminal cache_capacity_exceeded fail-closed",
                  saw_pend and code_cap == 200 and data_cap and data_cap.get("status") == "cache_capacity_exceeded",
                  (saw_pend, code_cap, data_cap))
        finally:
            srv_tiny.stop()


def test_bg_fg_lock_order_no_deadlock():
    """Regression test: racing cold /v1/review-pack against /v1/index-ref with --max-concurrent-indexes 1 must never deadlock."""
    d = TOP + "/bg-fg-race"
    work, repos = d + "/work", d + "/repos"
    os.makedirs(work)
    os.makedirs(repos)
    git(work, "init", "-q")
    write(work, {"src/lib.rs": "pub fn v0() -> i32 { 0 }\n"})
    git(work, "add", "-A")
    git(work, "commit", "-qm", "init")
    commits = [git(work, "rev-parse", "HEAD")]
    for i in range(1, 90):
        write(work, {"src/lib.rs": f"pub fn v{i}() -> i32 {{ {i} }}\n"})
        git(work, "add", "-A")
        git(work, "commit", "-qm", f"c{i}")
        commits.append(git(work, "rev-parse", "HEAD"))
    git(work, "clone", "-q", "--bare", ".", repos + "/race.git")

    srv = Server(d, repos, "--max-concurrent-indexes", "1", "--threads", "4")
    try:
        hung = False
        for i in range(1, len(commits)):
            base_oid = commits[i - 1]
            head_oid = commits[i]
            res = {}

            def bg_call():
                res["pack"] = srv.post("/v1/review-pack", {
                    "repo_id": "race",
                    "storage_path": "race.git",
                    "base_oid": base_oid,
                    "merge_base_oid": base_oid,
                    "head_oid": head_oid,
                    "cluster_id": "c01",
                    "file_subset": ["src/lib.rs"],
                })

            def fg_call():
                res["idx"] = srv.post("/v1/index-ref", {
                    "repo_id": "race",
                    "storage_path": "race.git",
                    "commit_oid": head_oid,
                })

            t1 = threading.Thread(target=bg_call)
            t2 = threading.Thread(target=fg_call)
            t1.start()
            t2.start()
            t1.join(timeout=10)
            t2.join(timeout=10)
            if t1.is_alive() or t2.is_alive() or res.get("idx", (0, None))[0] != 200:
                hung = True
                check(f"bg/fg builds=1 race round {i} completed without deadlock", False, res)
                break
        if not hung:
            check("bg/fg builds=1 race (89 cold rounds) completed with zero deadlocks", True)
    finally:
        srv.stop()


def main():
    try:
        test_cold_index_and_pack_and_ground()
        test_adversarial_regressions()
        test_zlib_bomb_and_cumulative_cap()
        test_symlinks_and_gitlinks()
        test_residency_strict_pins()
        test_review_semaphore_priority()
        test_bg_fg_lock_order_no_deadlock()
        test_kizuna_clean_commits_and_latency()
    finally:
        shutil.rmtree(TOP, ignore_errors=True)
    if bad:
        print(f"\n{bad} FAILED", file=sys.stderr)
        sys.exit(1)
    print("\nALL REVIEW M1 EXIT GATES PASSED")


if __name__ == "__main__":
    main()
