//! Ultra-lightweight stdio-to-Unix-socket MCP shim (~2 MB RSS, zero external dependencies).
//!
//! Connects to `rgraphd.sock` (auto-starting `rgraphd daemon` if not yet running) and
//! bidirectionally proxies newline-delimited JSON-RPC 2.0 frames between stdio and the daemon.

use std::env;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

fn socket_path() -> PathBuf {
    if let Ok(sock) = env::var("RGRAPHD_SOCK") {
        return PathBuf::from(sock);
    }
    let dir = env::var("RGRAPHD_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let home = env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
            PathBuf::from(home).join(".cache").join("rgraphd")
        });
    dir.join("rgraphd.sock")
}

fn find_daemon_bin() -> PathBuf {
    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("rgraphd");
        if sibling.exists() {
            return sibling;
        }
    }
    PathBuf::from("rgraphd")
}

fn connect_or_spawn(sock: &Path) -> io::Result<UnixStream> {
    if let Ok(stream) = UnixStream::connect(sock) {
        return Ok(stream);
    }
    // Auto-start daemon detached in background so agents work out-of-the-box.
    let daemon = find_daemon_bin();
    let _ = Command::new(daemon)
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(stream) = UnixStream::connect(sock) {
            return Ok(stream);
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                format!("could not connect to rgraphd socket at {}", sock.display()),
            ));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn main() {
    let sock = socket_path();
    let stream = match connect_or_spawn(&sock) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("rgraph-mcp: {e}");
            std::process::exit(1);
        }
    };

    let reader_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("rgraph-mcp: clone socket: {e}");
            std::process::exit(1);
        }
    };

    // Daemon -> stdout
    let out_handle = thread::spawn(move || {
        let mut reader = BufReader::new(reader_stream);
        let stdout = io::stdout();
        let mut out = stdout.lock();
        let mut line = String::new();
        while let Ok(n) = reader.read_line(&mut line) {
            if n == 0 {
                break;
            }
            if out.write_all(line.as_bytes()).is_err() || out.flush().is_err() {
                break;
            }
            line.clear();
        }
    });

    // Stdin -> daemon
    let stdin = io::stdin();
    let mut writer = stream;
    let mut line = String::new();
    let mut in_lock = stdin.lock();
    while let Ok(n) = in_lock.read_line(&mut line) {
        if n == 0 {
            break;
        }
        if !line.trim().is_empty()
            && (writer.write_all(line.as_bytes()).is_err() || writer.flush().is_err())
        {
            break;
        }
        line.clear();
    }

    let _ = writer.shutdown(std::net::Shutdown::Write);
    let _ = out_handle.join();
}
