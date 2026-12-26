use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

const FAKE_CODEX: &str = r#"#!/bin/sh
id=2
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*) echo '{"jsonrpc":"2.0","id":1,"result":{"userAgent":"fake"}}' ;;
    *'"method":"thread/start"'*) echo '{"jsonrpc":"2.0","id":2,"result":{"thread":{"id":"t"}}}' ;;
    *'"method":"turn/start"'*)
      id=$((id + 1))
      echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"turn\":{\"id\":\"u\",\"status\":\"inProgress\"}}}"
      echo "{\"jsonrpc\":\"2.0\",\"method\":\"item/agentMessage/delta\",\"params\":{\"delta\":\"reply-$id\"}}"
      echo '{"jsonrpc":"2.0","method":"turn/completed","params":{}}'
      ;;
  esac
done
"#;

fn cagent(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cagent"));
    command
        .env("HOME", root)
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_RUNTIME_DIR", root.join("runtime"))
        .env_remove("CAGENT_SESSION_DIR")
        .env_remove("RUST_LOG");
    command
}

fn json_output(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("JSON output")
}

/// Stops the server and every session worker even when an assertion fails.
struct Server<'a> {
    root: &'a Path,
    child: Child,
}

impl<'a> Server<'a> {
    fn start(root: &'a Path) -> Self {
        let child = cagent(root)
            .args(["server", "start-server"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start server");
        let server = Self { root, child };
        let pid_file = root.join("state/cagent/server-pid");
        wait_for("server start", || {
            fs::read_to_string(&pid_file).is_ok_and(|pid| pid.ends_with('\n'))
        });
        server
    }
}

impl Drop for Server<'_> {
    fn drop(&mut self) {
        let _ = cagent(self.root)
            .args(["session", "prune-sessions"])
            .output();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

struct Attached {
    child: Child,
    lines: std::sync::mpsc::Receiver<String>,
}

impl Attached {
    fn new(root: &Path, extra: &[&str]) -> Self {
        let mut child = cagent(root)
            .args(["session", "attach-session", "--session-id", "e2e"])
            .args(extra)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .expect("attach");
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        Self { child, lines }
    }

    fn next_text(&self) -> String {
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(10))
            .expect("session output");
        let message: Value = serde_json::from_str(&line).unwrap();
        message["message"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string()
    }
}

#[test]
fn server_without_telegram_runs_sessions_over_a_private_socket() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    let codex = root.join("codex.sh");
    // A child process writes the script; see `test_support::write_executable`.
    let written = Command::new("/bin/sh")
        .args(["-c", r#"printf '%s' "$2" > "$1" && chmod 755 "$1""#, "sh"])
        .arg(&codex)
        .arg(FAKE_CODEX)
        .status()
        .unwrap();
    assert!(written.success());

    let mut server = Server::start(root);
    let socket = root.join("state/cagent/server.sock");
    assert_eq!(
        fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let mut stream = UnixStream::connect(&socket).unwrap();
    stream
        .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200") && response.ends_with("ok"));

    let create = [
        "session",
        "create-session",
        "--agent",
        "codex",
        "--session-id",
        "e2e",
        "--agent-command",
        codex.to_str().unwrap(),
        "--initial-prompt",
        "hello",
    ];
    let mismatch = cagent(root)
        .env("CAGENT_SESSION_DIR", root.join("elsewhere"))
        .args(create)
        .output()
        .unwrap();
    assert_eq!(mismatch.status.code(), Some(255));
    let stderr = String::from_utf8_lossy(&mismatch.stderr);
    assert!(stderr.contains("session root mismatch"), "{stderr}");

    assert_eq!(
        json_output(cagent(root).args(create).output().unwrap()),
        json!({ "SessionId": "e2e", "Agent": "codex" })
    );
    assert!(root.join("runtime/cagent/session/e2e").is_dir());

    // Both subscribers replay the whole output, and a late one can skip it.
    let mut attached = [Attached::new(root, &[]), Attached::new(root, &[])];
    for subscriber in &attached {
        assert_eq!(subscriber.next_text(), "hello");
        assert_eq!(subscriber.next_text(), "reply-3");
    }
    let mut late = Attached::new(root, &["--from-end"]);
    std::thread::sleep(Duration::from_millis(500));
    json_output(
        cagent(root)
            .args(["session", "send-prompt", "--session-id", "e2e"])
            .args(["--prompt", "again"])
            .output()
            .unwrap(),
    );
    for subscriber in attached.iter().chain([&late]) {
        assert_eq!(subscriber.next_text(), "again");
        assert_eq!(subscriber.next_text(), "reply-4");
    }

    json_output(
        cagent(root)
            .args(["session", "kill-session", "--session-id", "e2e"])
            .output()
            .unwrap(),
    );
    for subscriber in attached.iter_mut().chain([&mut late]) {
        wait_for("subscriber exit", || {
            subscriber.child.try_wait().unwrap().is_some()
        });
    }

    let stopped = Command::new("kill")
        .args(["-TERM", &server.child.id().to_string()])
        .status()
        .unwrap();
    assert!(stopped.success());
    let mut status = None;
    wait_for("server exit", || {
        status = server.child.try_wait().unwrap();
        status.is_some()
    });
    assert!(status.unwrap().success());
    assert!(!socket.exists());
}

#[test]
fn server_refuses_an_invalid_telegram_configuration() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    let config = root.join("config/cagent/config.toml");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    for text in [
        "[telegram\n",
        "[telegram]\ntoken = \"\"\nallowed_user_ids = [1]\n",
        "[telegram]\ntoken = \"secret-token\"\n",
    ] {
        fs::write(&config, text).unwrap();
        let output = cagent(root)
            .args(["server", "start-server"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(255), "must reject {text:?}");
        assert!(!String::from_utf8_lossy(&output.stderr).contains("secret-token"));
        assert!(!root.join("state/cagent/server.sock").exists());
    }
}

#[test]
fn acp_streams_reuses_session_and_cancels_on_shutdown() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    let _server = Server::start(root);
    let agent = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-acp");
    let created = json_output(
        cagent(root)
            .args([
                "session",
                "create-session",
                "--agent",
                "acp",
                "--session-id",
                "e2e",
                "--initial-prompt",
                "hello\nworld",
                "--cwd",
            ])
            .arg(root)
            .arg("--agent-command")
            .arg(agent)
            .output()
            .unwrap(),
    );
    assert_eq!(created["Agent"], "acp");
    let mut attached = Attached::new(root, &[]);
    let next_delta = || {
        let line = attached
            .lines
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        serde_json::from_str::<Value>(&line).unwrap()
    };
    assert_eq!(attached.next_text(), "hello\nworld");
    assert_eq!(next_delta(), json!({"type":"progress","delta":"first "}));
    assert_eq!(next_delta(), json!({"type":"progress","delta":"reply"}));
    assert_eq!(attached.next_text(), "first reply");
    json_output(
        cagent(root)
            .args([
                "session",
                "send-prompt",
                "--session-id",
                "e2e",
                "--prompt",
                "again",
            ])
            .output()
            .unwrap(),
    );
    assert_eq!(attached.next_text(), "again");
    assert_eq!(next_delta()["delta"], "waiting");
    json_output(
        cagent(root)
            .args(["session", "kill-session", "--session-id", "e2e"])
            .output()
            .unwrap(),
    );
    assert!(root.join("shutdown").exists());
    wait_for("ACP subscriber exit", || {
        attached.child.try_wait().unwrap().is_some()
    });
}
