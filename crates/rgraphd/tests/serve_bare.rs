use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn serve_bare_is_a_cli_command() {
    let result = Command::new(env!("CARGO_BIN_EXE_rgraphd"))
        .args(["serve-bare", "--help"])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn cold_index_has_a_configurable_concurrency_limit() {
    let help = Command::new(env!("CARGO_BIN_EXE_rgraphd"))
        .args(["serve-bare", "--help"])
        .output()
        .unwrap();
    assert!(
        String::from_utf8(help.stdout)
            .unwrap()
            .contains("--max-concurrent-indexes")
    );
}

#[test]
fn container_exec_form_has_an_overridable_default_command() {
    let dockerfile = include_str!("../../../Dockerfile");
    assert!(
        dockerfile
            .lines()
            .any(|line| line == r#"ENTRYPOINT ["/usr/local/bin/rgraphd"]"#)
    );
    assert!(
        dockerfile
            .lines()
            .any(|line| line == r#"CMD ["serve-bare"]"#)
    );
}

#[test]
fn public_listener_requires_a_token_before_binding() {
    let temp = tempfile::tempdir().unwrap();
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_rgraphd"))
            .args(["serve-bare", "--listen", "0.0.0.0:0", "--repos-root"])
            .arg(temp.path())
            .arg("--cache-dir")
            .arg(temp.path().join("cache"))
            .env_remove("RGRAPHD_TOKEN_FILE")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = server.0.try_wait().unwrap() {
            assert!(!status.success());
            let mut error = String::new();
            server
                .0
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut error)
                .unwrap();
            assert!(error.contains("--token-file"), "{error}");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "unauthenticated server did not exit"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn call(addr: &str, method: &str, route: &str, token: Option<&str>, body: Value) -> (u16, Value) {
    let mut socket = TcpStream::connect(addr).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    let body = body.to_string();
    let authorization = token
        .map(|token| format!("Authorization: Bearer {token}\r\n"))
        .unwrap_or_default();
    let request = format!(
        "{method} {route} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\n{authorization}\r\n{body}",
        body.len()
    );
    socket.write_all(request.as_bytes()).unwrap();
    let mut response = String::new();
    socket.read_to_string(&mut response).unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    (
        head.split_whitespace().nth(1).unwrap().parse().unwrap(),
        serde_json::from_str(body).unwrap(),
    )
}

#[test]
fn bare_http_endpoints() {
    exercise_repository("sha1");
}

#[test]
fn bare_http_sha256_repository() {
    exercise_repository("sha256");
}

struct Fixture {
    temp: tempfile::TempDir,
    repos: std::path::PathBuf,
    work: std::path::PathBuf,
    base: String,
    head: String,
}

fn repository(format: &str) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let work = temp.path().join("work");
    let repos = temp.path().join("repos");
    fs::create_dir(&work).unwrap();
    fs::create_dir(&repos).unwrap();
    git(
        &work,
        &["init", "--quiet", &format!("--object-format={format}")],
    );
    git(&work, &["config", "user.name", "Integration"]);
    git(&work, &["config", "user.email", "integration@example.com"]);
    fs::create_dir(work.join("src")).unwrap();
    fs::create_dir(work.join("tests")).unwrap();
    fs::write(
        work.join("Cargo.toml"),
        "[package]\nname = 'bare-fixture'\nversion = '0.1.0'\n",
    )
    .unwrap();
    fs::write(
        work.join("src/lib.rs"),
        "pub fn changed() -> i32 { 1 }\npub fn stable() -> i32 { 5 }\n",
    )
    .unwrap();
    fs::write(
        work.join("src/caller.rs"),
        "pub fn caller() -> i32 { crate::changed() }\n",
    )
    .unwrap();
    fs::write(
        work.join("tests/caller_test.rs"),
        "#[test]\nfn caller_test() { caller(); }\n",
    )
    .unwrap();
    fs::write(
        work.join("src/math.ts"),
        "export function add() { return 1; }\nexport function stable() { return 5; }\n",
    )
    .unwrap();
    fs::write(
        work.join("src/math.test.ts"),
        "import { add } from './math';\nexport function adds() { return add(); }\n",
    )
    .unwrap();
    fs::write(
        work.join("src/imports.ts"),
        "import { add as alias } from './math';\nexport function untouched() {}\n",
    )
    .unwrap();
    fs::write(work.join("src/module-only.ts"), "import './math';\n").unwrap();
    fs::write(
        work.join("src/barrel.ts"),
        "export { add } from './math';\n",
    )
    .unwrap();
    fs::write(
        work.join("src/barrel-user.ts"),
        "import { add } from './barrel';\n",
    )
    .unwrap();
    fs::write(work.join("src/other.ts"), "export function add() {}\n").unwrap();
    fs::write(
        work.join("src/unrelated.ts"),
        "import { add } from './other';\n",
    )
    .unwrap();
    fs::write(
        work.join("src/rust_imports.rs"),
        "use crate::changed;\npub fn untouched() {}\n",
    )
    .unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "-qm", "base"]);
    let base = git(&work, &["rev-parse", "HEAD"]);
    fs::write(
        work.join("src/lib.rs"),
        "pub fn changed() -> i32 { 2 }\npub fn stable() -> i32 { 5 }\n",
    )
    .unwrap();
    fs::write(
        work.join("src/math.ts"),
        "export function add() { return 2; }\nexport function stable() { return 5; }\n",
    )
    .unwrap();
    git(&work, &["commit", "-qam", "head"]);
    let head = git(&work, &["rev-parse", "HEAD"]);
    let fixture = repos.join("fixture.git");
    git(&work, &["clone", "--bare", ".", fixture.to_str().unwrap()]);
    let outside = temp.path().join("outside.git");
    git(&work, &["clone", "--bare", ".", outside.to_str().unwrap()]);
    std::os::unix::fs::symlink(outside, repos.join("escape.git")).unwrap();

    Fixture {
        temp,
        repos,
        work,
        base,
        head,
    }
}

fn start_server(temp: &Path, repos: &Path, options: &[&str]) -> (Server, String) {
    let token = temp.join("token");
    fs::write(&token, "test-token\n").unwrap();
    let cache = temp.join("cache");
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_rgraphd"))
            .arg("serve-bare")
            .arg("--repos-root")
            .arg(repos)
            .args(["--listen", "127.0.0.1:0", "--cache-dir"])
            .arg(&cache)
            .arg("--token-file")
            .arg(token)
            .args(options)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    BufReader::new(server.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let addr = line
        .trim()
        .strip_prefix("Listening on ")
        .unwrap()
        .to_owned();
    (server, addr)
}

fn exercise_repository(format: &str) {
    let Fixture {
        temp,
        repos,
        base,
        head,
        ..
    } = repository(format);
    let (_server, addr) = start_server(temp.path(), &repos, &[]);
    let addr = addr.as_str();
    let cache = temp.path().join("cache");
    let post = |route, body| call(addr, "POST", route, Some("test-token"), body);
    let index_route = "/v1/index-ref";
    let index = json!({"repo_id": "fixture", "storage_path": "fixture.git", "commit_oid": head});
    assert_eq!(
        call(addr, "GET", "/healthz", None, json!(null)),
        (200, json!({"status": "ok"}))
    );
    for route in [
        index_route,
        "/v1/impact",
        "/v1/hunk-symbols",
        "/v1/ingest-scip",
    ] {
        for token in [None, Some("wrong")] {
            assert_eq!(call(addr, "POST", route, token, json!(null)).0, 401);
        }
    }
    for invalid in ["../outside.git", "escape.git"] {
        let mut request = index.clone();
        request["storage_path"] = json!(invalid);
        assert!(matches!(post(index_route, request).0, 400 | 404));
        assert!(!cache.join("fixture").exists());
    }
    let (status, response) = post(index_route, index);
    assert_eq!(status, 200, "{response}");
    assert!(response["nodes"].as_u64().unwrap() > 0);
    assert!(response["files_indexed"].as_u64().unwrap() >= 5);

    let impact = json!({"repo_id": "fixture", "storage_path": "fixture.git",
        "base_oid": base, "head_oid": head, "changed_files": ["src/lib.rs", "src/math.ts"]});
    let start = Instant::now();
    let (status, response) = post("/v1/impact", impact.clone());
    let elapsed = start.elapsed();
    eprintln!(
        "{format} warm impact HTTP round trip: {elapsed:?}, server: {} ms",
        response["elapsed_ms"]
    );
    assert_eq!(status, 200, "{response}");
    assert!(elapsed < Duration::from_millis(100), "{elapsed:?}");
    assert_eq!(
        response["changed_symbols"],
        json!(["crate::changed", "src::math::add"])
    );
    for name in [
        "crate::caller::caller",
        "crate::tests::caller_test::caller_test",
        "src::math.test::adds",
        "crate::rust_imports::untouched",
    ] {
        assert!(
            response["impacted_symbols"]
                .as_array()
                .unwrap()
                .contains(&json!(name)),
            "{response}"
        );
    }
    for file in [
        "src/lib.rs",
        "src/caller.rs",
        "tests/caller_test.rs",
        "src/math.ts",
        "src/math.test.ts",
        "src/rust_imports.rs",
    ] {
        assert!(
            response["affected_files"]
                .as_array()
                .unwrap()
                .contains(&json!(file)),
            "{response}"
        );
    }
    for target in [
        "bare-fixture",
        "tests/caller_test.rs",
        "src/math.test.ts",
        "crate::tests::caller_test::caller_test",
    ] {
        assert!(
            response["affected_targets"]
                .as_array()
                .unwrap()
                .contains(&json!(target)),
            "{response}"
        );
    }

    let mut cold_impact = impact;
    cold_impact["repo_id"] = json!("auto-index");
    assert_eq!(post("/v1/impact", cold_impact).0, 200);
    assert!(
        cache
            .join("auto-index")
            .join(format!("{head}.csr"))
            .is_file()
    );

    for (path, changed, stable) in [
        ("src/lib.rs", "crate::changed", "crate::stable"),
        ("src/math.ts", "src::math::add", "src::math::stable"),
    ] {
        let hunks = |oid: &str| {
            let (status, response) = post(
                "/v1/hunk-symbols",
                json!({"repo_id": "fixture",
                "storage_path": "fixture.git", "commit_oid": oid, "file_path": path,
                "hunks": [{"start_line": 1, "end_line": 1}, {"start_line": 2, "end_line": 2}]}),
            );
            assert_eq!(status, 200, "{response}");
            response["mappings"].clone()
        };
        let before = hunks(&base);
        let after = hunks(&head);
        assert_eq!(after, hunks(&head));
        assert_eq!(after[0]["symbols"], json!([changed]));
        assert_eq!(after[1]["symbols"], json!([stable]));
        let hash = "ast_hunk_sha256";
        assert_eq!(after[0][hash].as_str().unwrap().len(), 64);
        assert_ne!(before[0][hash], after[0][hash]);
        assert_eq!(before[1][hash], after[1][hash]);
    }
    let scip = |payload| {
        post(
            "/v1/ingest-scip",
            json!({"repo_id": "fixture", "commit_oid": head,
        "scip_base64": payload}),
        )
    };
    assert_eq!(scip("").0, 200);
    assert_eq!(scip("EgA=").1["documents"], 1);
    assert_eq!(scip("!").0, 400);
    assert_eq!(scip("/w==").0, 400);
    assert_eq!(
        fs::read(cache.join("fixture").join(format!("{head}.scip"))).unwrap(),
        b"\x12\0"
    );

    let mut socket = TcpStream::connect(addr).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    socket.write_all(b"POST /v1/index-ref HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer test-token\r\nContent-Length: 1048577\r\n\r\n").unwrap();
    let mut response = String::new();
    socket.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 413"), "{response}");
}

fn post(addr: &str, endpoint: &str, body: Value) -> (u16, Value) {
    call(addr, "POST", endpoint, Some("test-token"), body)
}

fn impact_request(base: &str, head: &str, paths: &[&str]) -> Value {
    json!({"repo_id": "fixture", "storage_path": "fixture.git",
        "base_oid": base, "head_oid": head, "changed_files": paths})
}

#[test]
fn invalid_base_oid_leaves_cold_head_unindexed() {
    let Fixture {
        temp, repos, head, ..
    } = repository("sha1");
    let (_server, addr) = start_server(temp.path(), &repos, &[]);
    for base in ["", "bad", "0000000000000000000000000000000000000000"] {
        assert_eq!(
            post(&addr, "/v1/impact", impact_request(base, &head, &[])).0,
            400
        );
        assert!(!temp.path().join("cache/fixture").exists());
    }
}

#[test]
fn impact_includes_import_only_dependents() {
    let Fixture {
        temp,
        repos,
        base,
        head,
        ..
    } = repository("sha1");
    let (_server, addr) = start_server(temp.path(), &repos, &[]);
    let (status, response) = post(
        &addr,
        "/v1/impact",
        impact_request(&base, &head, &["src/math.ts"]),
    );
    assert_eq!(status, 200, "{response}");
    for file in [
        "src/imports.ts",
        "src/module-only.ts",
        "src/barrel.ts",
        "src/barrel-user.ts",
    ] {
        assert!(
            response["affected_files"]
                .as_array()
                .unwrap()
                .contains(&json!(file)),
            "{response}"
        );
    }
    assert!(
        !response["affected_files"]
            .as_array()
            .unwrap()
            .contains(&json!("src/unrelated.ts")),
        "{response}"
    );
    assert!(
        response["impacted_symbols"]
            .as_array()
            .unwrap()
            .contains(&json!("src::imports::untouched")),
        "{response}"
    );
}

#[test]
fn impact_detects_export_only_changes() {
    let Fixture {
        temp,
        repos,
        work,
        head,
        ..
    } = repository("sha1");
    fs::write(
        work.join("src/math.ts"),
        "function add() { return 2; }\nexport function stable() { return 5; }\n",
    )
    .unwrap();
    git(&work, &["commit", "-qam", "remove export"]);
    let next = git(&work, &["rev-parse", "HEAD"]);
    git(
        &work,
        &["push", repos.join("fixture.git").to_str().unwrap(), "HEAD"],
    );
    let (_server, addr) = start_server(temp.path(), &repos, &[]);
    let (status, response) = post(
        &addr,
        "/v1/impact",
        impact_request(&head, &next, &["src/math.ts"]),
    );
    assert_eq!(status, 200, "{response}");
    assert_eq!(response["changed_symbols"], json!(["src::math::add"]));
}

fn upload_scip(addr: &str, oid: &str, bytes: &[u8]) -> (u16, Value) {
    post(
        addr,
        "/v1/ingest-scip",
        json!({"repo_id": "fixture", "commit_oid": oid, "scip_base64": STANDARD.encode(bytes)}),
    )
}

#[test]
fn corrupt_nested_scip_preserves_the_previous_upload() {
    let temp = tempfile::tempdir().unwrap();
    let (_server, addr) = start_server(temp.path(), temp.path(), &[]);
    let oid = "a".repeat(40);
    let path = temp
        .path()
        .join("cache/fixture")
        .join(format!("{oid}.scip"));
    let valid = b"\x12\x05\x0a\x03a.t";
    assert_eq!(upload_scip(&addr, &oid, valid).0, 200);
    for malformed in [
        &b"\x12\x01\x80"[..],            // Truncated Document tag
        b"\x12\x03\x12\x01\x80",         // Truncated Occurrence tag
        b"\x12\x05\x12\x03\x0a\x01\x80", // Truncated packed Occurrence range
        b"\x12\x03\x1a\x01\x0a",         // Truncated SymbolInformation string
        b"\x12\x05\x1a\x03\x22\x01\x80", // Truncated Relationship tag
        b"\x1a\x01\x0a",                 // Truncated external SymbolInformation string
        b"\x0a\x03\x12\x01\x80",         // Truncated ToolInfo tag
        b"\x12\x03\x0a\x01\xff",         // Invalid UTF-8
    ] {
        assert_eq!(upload_scip(&addr, &oid, malformed).0, 400, "{malformed:?}");
        assert_eq!(fs::read(&path).unwrap(), valid);
    }
}

#[test]
fn disk_budget_evicts_older_snapshots_and_scip() {
    let Fixture {
        temp,
        repos,
        base,
        head,
        ..
    } = repository("sha1");
    let (_server, addr) = start_server(temp.path(), &repos, &["--max-disk-cache-mb", "8"]);
    let dir = temp.path().join("cache/fixture");
    let request = json!({"repo_id": "fixture", "storage_path": "fixture.git", "commit_oid": base});
    assert_eq!(post(&addr, "/v1/index-ref", request).0, 200);
    assert!(dir.join(format!("{base}.csr")).is_file());
    assert!(dir.join("store.redb").is_file());
    // Unknown length-delimited field, which protobuf readers can skip.
    let mut payload = vec![0x22, 0x80, 0x80, 0x98, 0x02]; // 4,587,520 bytes
    payload.resize(5 + 4_587_520, 0);
    assert_eq!(upload_scip(&addr, &base, &payload).0, 200);
    assert_eq!(upload_scip(&addr, &head, &payload).0, 200);
    assert!(!dir.join(format!("{base}.csr")).exists());
    assert!(!dir.join(format!("{base}.scip")).exists());
    assert!(dir.join(format!("{head}.scip")).is_file());
    assert!(!dir.join("store.redb").exists());
    assert!(
        fs::read_dir(&dir)
            .unwrap()
            .map(|file| file.unwrap().metadata().unwrap().len())
            .sum::<u64>()
            <= 8 * 1024 * 1024
    );
}

#[test]
fn disk_cache_retains_the_latest_four_uploads_after_restart() {
    let temp = tempfile::tempdir().unwrap();
    let (server, addr) = start_server(temp.path(), temp.path(), &[]);
    for n in 1..=5 {
        assert_eq!(upload_scip(&addr, &format!("{n:040x}"), b"").0, 200);
    }
    drop(server);
    let (_server, _) = start_server(temp.path(), temp.path(), &[]);
    let dir = temp.path().join("cache/fixture");
    assert!(!dir.join(format!("{:040x}.scip", 1)).exists());
    for n in 2..=5 {
        assert!(dir.join(format!("{n:040x}.scip")).is_file());
    }
}

#[test]
fn hunk_symbols_rejects_out_of_file_line_bounds() {
    let Fixture {
        temp, repos, head, ..
    } = repository("sha1");
    let (_server, addr) = start_server(temp.path(), &repos, &[]);
    let (status, response) = post(
        &addr,
        "/v1/hunk-symbols",
        json!({
            "repo_id": "fixture",
            "storage_path": "fixture.git",
            "commit_oid": head,
            "file_path": "src/math.ts",
            "hunks": [{"start_line": 1, "end_line": 999}]
        }),
    );
    assert_eq!(status, 400, "{response}");
    let (ok_status, ok_response) = post(
        &addr,
        "/v1/hunk-symbols",
        json!({
            "repo_id": "fixture",
            "storage_path": "fixture.git",
            "commit_oid": head,
            "file_path": "src/math.ts",
            "hunks": [{"start_line": 1, "end_line": 2}]
        }),
    );
    assert_eq!(ok_status, 200, "{ok_response}");
}

#[test]
fn impact_accepts_git_empty_tree_for_initial_branch_push() {
    let sha1_empty = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    let sha256_empty = "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321";
    let sha1_null = "0".repeat(40);
    let sha256_null = "0".repeat(64);

    let Fixture {
        temp, repos, head, ..
    } = repository("sha1");
    let (_server, addr) = start_server(temp.path(), &repos, &[]);
    let (status, response) = post(
        &addr,
        "/v1/impact",
        impact_request(sha1_empty, &head, &["src/math.ts"]),
    );
    assert_eq!(status, 200, "{response}");
    let changed = response["changed_symbols"].as_array().unwrap();
    assert!(!changed.is_empty(), "{response}");

    // Mismatched hash-format empty tree and null OIDs must be rejected with HTTP 400 (no panic).
    for bad in [sha256_empty, sha1_null.as_str(), sha256_null.as_str()] {
        assert_eq!(
            post(
                &addr,
                "/v1/impact",
                impact_request(bad, &head, &["src/math.ts"])
            )
            .0,
            400
        );
    }

    let Fixture {
        temp: temp256,
        repos: repos256,
        head: head256,
        ..
    } = repository("sha256");
    let (_server256, addr256) = start_server(temp256.path(), &repos256, &[]);
    let (status256, response256) = post(
        &addr256,
        "/v1/impact",
        impact_request(sha256_empty, &head256, &["src/math.ts"]),
    );
    assert_eq!(status256, 200, "{response256}");
    assert!(
        !response256["changed_symbols"]
            .as_array()
            .unwrap()
            .is_empty(),
        "{response256}"
    );
    for bad in [sha1_empty, sha1_null.as_str(), sha256_null.as_str()] {
        assert_eq!(
            post(
                &addr256,
                "/v1/impact",
                impact_request(bad, &head256, &["src/math.ts"]),
            )
            .0,
            400
        );
    }
}
