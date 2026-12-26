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
pwd -P > "$HOME/agent.cwd"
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
            .stdin(if extra.contains(&"--from-end") {
                Stdio::piped()
            } else {
                Stdio::null()
            })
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

fn fake_codex(root: &Path) -> std::path::PathBuf {
    let codex = root.join("codex.sh");
    // A child process writes the script; see `test_support::write_executable`.
    let written = Command::new("/bin/sh")
        .args(["-c", r#"printf '%s' "$2" > "$1" && chmod 755 "$1""#, "sh"])
        .arg(&codex)
        .arg(FAKE_CODEX)
        .status()
        .unwrap();
    assert!(written.success());

    codex
}

#[test]
fn create_session_resolves_cwd_in_the_client() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    let codex = fake_codex(root);
    let _server = Server::start(root);
    let work = root.join("work");
    fs::create_dir(&work).unwrap();
    let recorded = root.join("agent.cwd");
    for (id, cwd) in [
        ("relative", Path::new("work")),
        ("absolute", work.as_path()),
    ] {
        let mut create = cagent(root);
        create
            .current_dir(root)
            .args([
                "session",
                "create-session",
                "--agent",
                "codex",
                "--session-id",
                id,
                "--agent-command",
            ])
            .arg(&codex)
            .arg("--cwd")
            .arg(cwd);
        json_output(create.output().unwrap());
        wait_for("agent cwd", || {
            fs::read_to_string(&recorded)
                .is_ok_and(|dir| Path::new(dir.trim_end()) == work.canonicalize().unwrap())
        });
        fs::remove_file(&recorded).unwrap();
        let dry = json_output(create.arg("--dry-run").output().unwrap());
        assert_eq!(dry["DryRun"], true);
    }
}

#[test]
fn server_without_telegram_runs_sessions_over_a_private_socket() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    let codex = fake_codex(root);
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
    // The late subscriber seeks to the end before forwarding stdin.
    writeln!(late.child.stdin.take().unwrap(), "again").unwrap();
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

#[test]
fn relaykit_backend_replies_to_the_matching_message_without_replaying_history() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    let codex = fake_codex(root);
    let config = root.join("config/cagent");
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join("config.toml"),
        r#"
        [[relaykit]]
        platform = "telegram"
        chat_id = "-123"
        allowed_sender_ids = ["8"]
        session_id = "e2e"
    "#,
    )
    .unwrap();
    let _server = Server::start(root);
    json_output(
        cagent(root)
            .args([
                "session",
                "create-session",
                "--agent",
                "codex",
                "--session-id",
                "e2e",
                "--agent-command",
                codex.to_str().unwrap(),
                "--initial-prompt",
                "warm up",
            ])
            .output()
            .unwrap(),
    );
    let mut attached = Attached::new(root, &[]);
    assert_eq!(attached.next_text(), "warm up");
    assert_eq!(attached.next_text(), "reply-3");

    for (chat, expected) in [
        ("123", json!([])),
        (
            "-123",
            json!([{"text":"reply-4","reply_to_message_id":"9"}]),
        ),
    ] {
        let mut child = cagent(root)
            .args(["server", "relay-event"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let event = json!({
            "version":1,"platform":"telegram","id":"telegram:-123:9","update_id":"10","update_type":"message",
            "chat":{"id":chat,"kind":"group","thread_id":null,"title":null,"username":null},
            "sender":{"id":"8","is_bot":false,"display_name":"User","username":null},
            "message":{"id":"9","text":"private prompt","timestamp":null},"raw":{}
        });
        writeln!(child.stdin.take().unwrap(), "{event}").unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(!String::from_utf8_lossy(&output.stderr).contains("private prompt"));
        assert_eq!(json_output(output), json!({"messages":expected}));
    }
    assert_eq!(attached.next_text(), "private prompt");
    assert_eq!(attached.next_text(), "reply-4");
    json_output(
        cagent(root)
            .args(["session", "kill-session", "--session-id", "e2e"])
            .output()
            .unwrap(),
    );
    wait_for("relay subscriber exit", || {
        attached.child.try_wait().unwrap().is_some()
    });
}
