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

fn exercise_repository(format: &str) {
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

    let token = temp.path().join("token");
    fs::write(&token, "test-token\n").unwrap();
    let cache = temp.path().join("cache");
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_rgraphd"))
            .arg("serve-bare")
            .arg("--repos-root")
            .arg(&repos)
            .args(["--listen", "127.0.0.1:0", "--cache-dir"])
            .arg(&cache)
            .arg("--token-file")
            .arg(token)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    BufReader::new(server.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let addr = line.trim().strip_prefix("Listening on ").unwrap();
    let post = |route, body| call(addr, "POST", route, Some("test-token"), body);
    let index_route = "/v1/index-ref";
    let index = json!({"repo_id": "fixture", "storage_path": "fixture.git", "commit_oid": head});
    assert_eq!(
        call(addr, "GET", "/healthz", None, json!(null)),
        (200, json!({"status": "ok"}))
    );
    for token in [None, Some("wrong")] {
        assert_eq!(call(addr, "POST", index_route, token, index.clone()).0, 401);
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
