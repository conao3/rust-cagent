use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

fn invoke(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cagent"))
        .env("HOME", root)
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("CAGENT_SESSION_DIR", root.join("sessions"))
        .args(args)
        .output()
        .expect("run cagent")
}

fn output_json(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("JSON output")
}

#[test]
fn dry_run_validates_without_starting_or_printing_the_prompt() {
    let temp = TempDir::new().unwrap();
    let path = temp.path();
    let output = invoke(
        path,
        &[
            "--debug",
            "session",
            "create-session",
            "--agent",
            "codex",
            "--session-id",
            "-42:8",
            "--initial-prompt",
            "synthetic private prompt",
            "--dry-run",
        ],
    );
    assert!(!String::from_utf8_lossy(&output.stderr).contains("synthetic private prompt"));
    assert_eq!(
        output_json(output),
        json!({
            "DryRun": true,
            "Agent": "codex",
            "SessionId": "-42:8",
            "InitialPromptProvided": true,
        })
    );
    assert_eq!(fs::read_dir(path).unwrap().count(), 0);

    let invalid = invoke(
        path,
        &[
            "session",
            "create-session",
            "--agent",
            "codex",
            "--session-id=",
            "--dry-run",
        ],
    );
    assert_eq!(invalid.status.code(), Some(252));
    assert_eq!(fs::read_dir(path).unwrap().count(), 0);
}

#[test]
fn inspection_does_not_modify_fixture_state() {
    let temp = TempDir::new().unwrap();
    let path = temp.path();
    let args = ["session", "inspect-session", "--session-id", "example"];
    assert_eq!(invoke(path, &args).status.code(), Some(254));
    let session = path.join("sessions/example");
    fs::create_dir_all(&session).unwrap();
    assert_eq!(
        output_json(invoke(path, &args))["Status"],
        "MissingMetadata"
    );

    let meta = session.join("meta.json");
    fs::write(&meta, b"not valid metadata").unwrap();
    assert_eq!(
        output_json(invoke(path, &args))["Status"],
        "InvalidMetadata"
    );
    assert_eq!(fs::read(&meta).unwrap(), b"not valid metadata");

    let fixture = json!({"pid": std::process::id(), "cwd": "/synthetic/workspace"});
    fs::write(&meta, fixture.to_string()).unwrap();
    assert_eq!(
        output_json(invoke(path, &args)),
        json!({
            "SessionId": "example",
            "Status": "Running",
            "Pid": std::process::id(),
            "Cwd": "/synthetic/workspace",
        })
    );
    assert_eq!(fs::read_to_string(&meta).unwrap(), fixture.to_string());
}

#[test]
fn send_prompt_to_fifo_without_reader_fails_immediately_with_254() {
    let temp = TempDir::new().unwrap();
    let path = temp.path();
    let session = path.join("sessions/dead-fifo");
    fs::create_dir_all(&session).unwrap();

    let fifo_path = session.join("message_send.fifo");
    let mkfifo_status = Command::new("mkfifo")
        .args(["-m", "0600"])
        .arg(&fifo_path)
        .status()
        .expect("run mkfifo");
    assert!(mkfifo_status.success());

    let output = invoke(
        path,
        &[
            "session",
            "send-prompt",
            "--session-id",
            "dead-fifo",
            "--prompt",
            "hello",
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(254),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
}
