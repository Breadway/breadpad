//! Integration coverage for the Tauri frontend-error command: the handler
//! must reach a sandbox breadd store through the real breadbug guard.
//!
//! This lives in the library test binary so it can call the crate-private
//! modules without widening production visibility. One test function owns
//! the process-global guard and exercises every case in sequence.

use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::breadbug;
use crate::commands::report_frontend_error;

const APP_ID: &str = "pad";
const START_TIMEOUT: Duration = Duration::from_secs(20);
const WAIT_TIMEOUT: Duration = Duration::from_secs(15);

const BREADD_TOML: &str = r#"[daemon]
log_level = "warn"

[modules]
builtin = false

[adapters.hyprland]
enabled = false

[adapters.udev]
enabled = false
subsystems = []

[adapters.power]
enabled = false

[adapters.network]
enabled = false

[adapters.bluetooth]
enabled = false

[adapters.filesystem]
enabled = false
roots = []

[adapters.systemd]
enabled = false
units = []

[adapters.podman]
enabled = false

[adapters.git]
enabled = false
roots = []
"#;

const BREADBUG_TOML: &str = r#"upload_enabled = false
watchdog_enabled = false
"#;

fn scratch_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "eco68-frontend-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn prepare_sandbox(root: &Path) {
    for sub in [
        "home/.config/bread",
        "config/bread",
        "runtime/bread",
        "data",
        "state",
        "cache",
    ] {
        fs::create_dir_all(root.join(sub)).unwrap();
    }
    fs::write(root.join("config/bread/breadd.toml"), BREADD_TOML).unwrap();
    fs::write(root.join("config/bread/breadbug.toml"), BREADBUG_TOML).unwrap();
}

fn breadd_binary() -> Option<PathBuf> {
    if let Some(value) = std::env::var_os("BREADD_BIN") {
        let path = PathBuf::from(value);
        let path = if path.is_absolute() {
            path
        } else {
            std::env::current_dir().unwrap().join(path)
        };
        assert!(
            path.is_file(),
            "BREADD_BIN does not point at an executable file: {}",
            path.display()
        );
        return Some(path);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join("breadd"))
        .find(|candidate| candidate.is_file())
}

fn ipc_call(socket: &Path, method: &str, params: Value) -> io::Result<Value> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    let request = json!({ "id": "eco68-test", "method": method, "params": params });
    writeln!(stream, "{request}")?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    if line.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "empty IPC response",
        ));
    }
    let response: Value =
        serde_json::from_str(&line).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if let Some(error) = response.get("error") {
        return Err(io::Error::other(error.to_string()));
    }
    Ok(response)
}

struct Sandbox {
    root: PathBuf,
    socket: PathBuf,
    child: Option<Child>,
    log_file: PathBuf,
    fake_lines: Option<Arc<Mutex<Vec<Value>>>>,
    stop_fake: Option<Arc<AtomicBool>>,
    fake_thread: Option<thread::JoinHandle<()>>,
}

impl Sandbox {
    fn start_real(root: PathBuf, binary: &Path) -> Self {
        let socket = root.join("runtime/bread/breadd.sock");
        let log_file = root.join("breadd.log");
        let out = File::create(&log_file).unwrap();
        let err = out.try_clone().unwrap();
        let child = Command::new(binary)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root.join("home"))
            .env("XDG_RUNTIME_DIR", root.join("runtime"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .stdin(Stdio::null())
            .stdout(Stdio::from(out))
            .stderr(Stdio::from(err))
            .spawn()
            .unwrap_or_else(|e| panic!("spawn {}: {e}", binary.display()));
        let mut sandbox = Self {
            root,
            socket,
            child: Some(child),
            log_file,
            fake_lines: None,
            stop_fake: None,
            fake_thread: None,
        };
        sandbox.wait_until_ready();
        sandbox
    }

    fn start_fake(root: PathBuf) -> Self {
        let socket = root.join("runtime/bread/breadd.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let fake_lines = Arc::new(Mutex::new(Vec::new()));
        let stop_fake = Arc::new(AtomicBool::new(false));
        let lines = Arc::clone(&fake_lines);
        let stop = Arc::clone(&stop_fake);
        let fake_thread = thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        for line in BufReader::new(stream).lines().map_while(Result::ok) {
                            if let Ok(request) = serde_json::from_str::<Value>(&line) {
                                if request["method"] == "bug.logs" {
                                    if let Some(arr) = request["params"]["lines"].as_array() {
                                        lines.lock().unwrap().extend(arr.iter().cloned());
                                    }
                                }
                            }
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            log_file: root.join("breadd.log"),
            root,
            socket,
            child: None,
            fake_lines: Some(fake_lines),
            stop_fake: Some(stop_fake),
            fake_thread: Some(fake_thread),
        }
    }

    fn wait_until_ready(&mut self) {
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            if let Some(child) = self.child.as_mut() {
                if let Some(status) = child.try_wait().unwrap() {
                    panic!(
                        "sandbox breadd exited before ready ({status}):\n{}",
                        self.daemon_log()
                    );
                }
            }
            if self.socket.exists() && ipc_call(&self.socket, "ping", json!({})).is_ok() {
                return;
            }
            if Instant::now() >= deadline {
                panic!(
                    "sandbox breadd socket did not become ready: {}\n{}",
                    self.socket.display(),
                    self.daemon_log()
                );
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn daemon_log(&self) -> String {
        fs::read_to_string(&self.log_file).unwrap_or_default()
    }

    fn store_log_path(&self) -> PathBuf {
        self.root
            .join("state/bread/bugstore/apps")
            .join(APP_ID)
            .join("log.jsonl")
    }

    fn stored_lines(&self) -> Vec<Value> {
        if let Some(lines) = &self.fake_lines {
            return lines.lock().unwrap().clone();
        }
        fs::read_to_string(self.store_log_path())
            .map(|text| {
                text.lines()
                    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn wait_for_lines(&self, expected: usize) -> Vec<Value> {
        let deadline = Instant::now() + WAIT_TIMEOUT;
        loop {
            let lines = self.stored_lines();
            if lines.len() >= expected {
                return lines;
            }
            if Instant::now() >= deadline {
                panic!(
                    "timed out waiting for {expected} stored lines, got {}: {lines:?}\n{}",
                    lines.len(),
                    self.daemon_log()
                );
            }
            thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(stop) = &self.stop_fake {
            stop.store(true, Ordering::Relaxed);
        }
        if let Some(handle) = self.fake_thread.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn frontend_error_reaches_sandbox_breadd_store() {
    let root = scratch_dir(APP_ID);
    prepare_sandbox(&root);
    let socket = root.join("runtime/bread/breadd.sock");
    let sandbox = match breadd_binary() {
        Some(binary) => Sandbox::start_real(root, &binary),
        None => {
            // Fallback limitation: fake-socket capture proves only that the
            // client emits the expected bug.logs payload, not breadd store
            // persistence. Sandbox mode (BREADD_BIN set) is the
            // persistence-proving mode.
            eprintln!(
                "breadd binary not found (set BREADD_BIN); using fake-socket capture fallback"
            );
            Sandbox::start_fake(root)
        }
    };
    assert_eq!(sandbox.socket, socket);

    let mut options = breadbug::options(env!("CARGO_PKG_VERSION"));
    options.socket = Some(sandbox.socket.clone());
    options.panic_hook = false;
    options.native_crashes = false;
    options.heartbeat = false;
    breadbug::enable(
        APP_ID,
        options,
        "ECO68_FRONTEND_ERROR_STORE_TEST_PANIC_NEVER_SET",
    );

    report_frontend_error(
        "frontend failed for tester@example.com from 203.0.113.7".into(),
        Some("svelte-boundary".into()),
    )
    .unwrap();
    report_frontend_error(
        "outer: inner failure at bob@example.net".into(),
        Some("/home/alice/apps/nested/view.ts:12:4".into()),
    )
    .unwrap();
    report_frontend_error("m".repeat(2500), None).unwrap();
    report_frontend_error("short".into(), Some("s".repeat(300))).unwrap();
    report_frontend_error("m".repeat(2500), Some("s".repeat(300))).unwrap();

    let expected = vec![
        "svelte-boundary: frontend failed for <email> from <ip>".to_string(),
        "/home/<user>/apps/nested/view.ts:12:4: outer: inner failure at <email>".to_string(),
        "m".repeat(2000),
        format!("{}: short", "s".repeat(200)),
        format!("{}: {}", "s".repeat(200), "m".repeat(1846)),
    ];
    // Cap assertions: 2000-char message, 200-char source plus ": short"
    // (207 chars), and the 2048-byte combined message plus source clip from
    // bread-utils.
    assert_eq!(expected[2].len(), 2000);
    assert_eq!(expected[3].len(), 207);
    assert_eq!(expected[4].len(), 2048);

    let lines = sandbox.wait_for_lines(expected.len());
    assert_eq!(lines.len(), expected.len(), "{lines:?}");

    // Shared payload assertions for sandbox and fallback capture modes: exact
    // line shape, level, timestamp, scrubbing, and set of messages. Requests
    // are fire-and-forget and breadd handles connections concurrently, so
    // cross-request append order is not guaranteed; compare sorted messages.
    let mut stored_messages = Vec::with_capacity(lines.len());
    for line in &lines {
        let object = line.as_object().expect("stored line object");
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["level", "msg", "t"], "line shape: {line}");
        assert_eq!(line["level"], "ERROR", "{line}");
        assert!(
            line["t"].as_u64().is_some_and(|t| t > 0),
            "stored line needs epoch millis: {line}"
        );
        let msg = line["msg"].as_str().expect("stored msg string");
        for raw in [
            "tester@example.com",
            "203.0.113.7",
            "bob@example.net",
            "/home/alice",
        ] {
            assert!(!msg.contains(raw), "{raw:?} leaked: {line}");
        }
        stored_messages.push(msg.to_string());
        eprintln!("stored log line: {line}");
    }
    stored_messages.sort_unstable();
    let mut want_messages = expected;
    want_messages.sort_unstable();
    assert_eq!(stored_messages, want_messages, "{lines:?}");

    // Sandbox store persistence assertions only: fake-socket capture has no
    // breadd store or management IPC surface.
    if sandbox.child.is_some() {
        let status = ipc_call(&sandbox.socket, "bug.status", json!({})).unwrap();
        let result = &status["result"];
        assert_eq!(result["available"], true, "{status}");
        let apps = result["apps"].as_array().expect("bug.status apps");
        assert!(
            apps.iter().any(|app| app["app"] == APP_ID),
            "status missing {APP_ID}: {status}"
        );
        let disk = fs::read_to_string(sandbox.store_log_path()).unwrap();
        for raw in [
            "tester@example.com",
            "203.0.113.7",
            "bob@example.net",
            "/home/alice",
        ] {
            assert!(!disk.contains(raw), "{raw:?} leaked in log.jsonl: {disk}");
        }
    }
}
