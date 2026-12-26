use std::fs;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};
use tempfile::TempDir;

fn invoke(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cagent"))
        .env("HOME", root)
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_RUNTIME_DIR", root.join("runtime"))
        .env("CAGENT_SESSION_DIR", root.join("sessions"))
        .env_remove("RUST_LOG")
        .args(args)
        .output()
        .expect("run cagent")
}

fn invoke_with_stdin(root: &Path, args: &[&str], stdin_bytes: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_cagent"))
        .env("HOME", root)
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_RUNTIME_DIR", root.join("runtime"))
        .env("CAGENT_SESSION_DIR", root.join("sessions"))
        .env_remove("RUST_LOG")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn cagent");

    child
        .stdin
        .take()
        .expect("stdin pipe")
        .write_all(stdin_bytes)
        .expect("write stdin");
    child.wait_with_output().expect("wait cagent")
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
    assert!(String::from_utf8_lossy(&output.stderr).contains("DEBUG"));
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

#[test]
fn cron_job_crud_output_formats_and_corrupt_file_protection() {
    let temp = TempDir::new().unwrap();
    let path = temp.path();

    assert_eq!(
        output_json(invoke(path, &["cron-job", "list-cron-jobs"])),
        json!({ "CronJobs": [] })
    );
    let empty_text = invoke(path, &["--output", "text", "cron-job", "list-cron-jobs"]);
    assert!(empty_text.status.success());
    assert_eq!(String::from_utf8_lossy(&empty_text.stdout), "");

    let empty_table = invoke(path, &["--output", "table", "cron-job", "list-cron-jobs"]);
    assert!(empty_table.status.success());
    let empty_table_str = String::from_utf8_lossy(&empty_table.stdout);
    assert!(empty_table_str.contains("ListCronJobs"));
    assert!(!empty_table_str.contains("| CronJobs"));
    assert_eq!(empty_table_str.lines().count(), 3);

    let created = output_json(invoke_with_stdin(
        path,
        &[
            "cron-job",
            "create-cron-job",
            "--cron-expression",
            "*/10 * * * *",
            "--prompt",
            "file:///dev/stdin",
        ],
        "check status\u{001b}[31m\rnow".as_bytes(),
    ));
    let job_id = created["CronJob"]["JobId"]
        .as_str()
        .expect("job id")
        .to_string();
    assert_eq!(job_id.len(), 8);
    assert_eq!(created["CronJob"]["SessionId"], format!("cron-{job_id}"));
    assert_eq!(created["CronJob"]["Agent"], Value::Null);
    assert_eq!(
        created["CronJob"]["Cwd"],
        std::env::current_dir().unwrap().to_str().unwrap()
    );

    for invalid in [
        ["--cron-expression", "61 * * * *"],
        ["--session-id", "a/b"],
        ["--cwd", "/no/such/directory"],
    ] {
        let mut args = vec!["cron-job", "create-cron-job", "--prompt", "x"];
        if invalid[0] != "--cron-expression" {
            args.extend(["--cron-expression", "* * * * *"]);
        }
        args.extend(invalid);
        assert_eq!(
            invoke(path, &args).status.code(),
            Some(252),
            "must reject {invalid:?}"
        );
    }

    let populated_table = invoke(path, &["--output", "table", "cron-job", "list-cron-jobs"]);
    assert!(populated_table.status.success());
    let table_out = String::from_utf8_lossy(&populated_table.stdout);
    assert!(!table_out.contains('\u{001b}'));
    assert!(!table_out.contains('\r'));
    let line_lens: Vec<usize> = table_out.lines().map(|l| l.chars().count()).collect();
    assert!(
        line_lens.windows(2).all(|w| w[0] == w[1]),
        "table widths drifted:\n{table_out}"
    );

    let populated_text = invoke(path, &["--output", "text", "cron-job", "list-cron-jobs"]);
    assert!(populated_text.status.success());
    assert!(String::from_utf8_lossy(&populated_text.stdout).contains(&job_id));

    let start = std::sync::Barrier::new(2);
    let delete = || {
        start.wait();
        invoke(path, &["cron-job", "delete-cron-job", "--job-id", &job_id])
    };
    let mut results = std::thread::scope(|scope| {
        let other = scope.spawn(delete);
        [delete(), other.join().unwrap()]
    });
    results.sort_by_key(|out| out.status.code());
    let [success, missing] = results;
    assert_eq!(missing.status.code(), Some(254));
    let deleted = output_json(success);
    assert_eq!(deleted, json!({ "JobId": job_id }));
    assert_eq!(
        invoke(
            path,
            &["cron-job", "delete-cron-job", "--job-id", "missing"]
        )
        .status
        .code(),
        Some(254)
    );

    let cron_path = path.join("config/cagent/cron.json");
    fs::write(&cron_path, b"{truncated").unwrap();
    let corrupt_delete = invoke(path, &["cron-job", "delete-cron-job", "--job-id", &job_id]);
    assert_eq!(corrupt_delete.status.code(), Some(255));
    let corrupt_out = invoke(path, &["cron-job", "list-cron-jobs"]);
    assert_eq!(corrupt_out.status.code(), Some(255));
    assert_eq!(fs::read(&cron_path).unwrap(), b"{truncated");
}

#[test]
fn session_list_kill_prune_and_exit_codes() {
    let temp = TempDir::new().unwrap();
    let path = temp.path();

    let no_server = invoke(path, &["session", "create-session", "--agent", "codex"]);
    assert_eq!(no_server.status.code(), Some(254));

    let rel_env = Command::new(env!("CARGO_BIN_EXE_cagent"))
        .env("HOME", path)
        .env("XDG_STATE_HOME", path.join("state"))
        .env("XDG_CONFIG_HOME", path.join("config"))
        .env("XDG_RUNTIME_DIR", path.join("runtime"))
        .env("CAGENT_SESSION_DIR", "relative/sessions")
        .args(["session", "list-sessions"])
        .output()
        .expect("run cagent");
    assert_eq!(rel_env.status.code(), Some(255));

    assert_eq!(
        invoke(path, &["session", "kill-session", "--session-id", "none"])
            .status
            .code(),
        Some(254)
    );

    let mut live_child = Command::new("/bin/sh")
        .args(["-c", "sleep 30"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .expect("spawn sleep");
    let live_pid = live_child.id();

    let live_dir = path.join("sessions/live-1");
    let dead_dir = path.join("sessions/dead-1");
    fs::create_dir_all(&live_dir).unwrap();
    fs::create_dir_all(&dead_dir).unwrap();
    fs::write(
        live_dir.join("meta.json"),
        json!({"pid": live_pid, "cwd": "/work/live"}).to_string(),
    )
    .unwrap();
    fs::write(
        dead_dir.join("meta.json"),
        json!({"pid": 999_999, "cwd": "/work/dead"}).to_string(),
    )
    .unwrap();

    let listed = output_json(invoke(path, &["session", "list-sessions"]));
    assert_eq!(
        listed,
        json!({
            "Sessions": [{
                "SessionId": "live-1",
                "Pid": live_pid,
                "Cwd": "/work/live",
            }]
        })
    );
    assert!(dead_dir.exists(), "listing must not remove directories");
    assert_eq!(
        output_json(invoke(path, &["session", "prune-sessions", "--stale-only"])),
        json!({
            "Sessions": [{
                "SessionId": "dead-1",
                "Pid": 999_999,
                "Action": "RemovedStale",
            }]
        })
    );
    assert!(!dead_dir.exists() && live_dir.exists());

    let reaper = std::thread::spawn(move || live_child.wait());
    let killed = output_json(invoke(
        path,
        &["session", "kill-session", "--session-id", "live-1"],
    ));
    assert_eq!(
        killed,
        json!({
            "SessionId": "live-1",
            "Pid": live_pid,
        })
    );
    let _ = reaper.join().unwrap();
    assert!(!live_dir.exists());

    let no_meta = path.join("sessions/no-meta");
    let bad_meta = path.join("sessions/bad-meta");
    let stale_meta = path.join("sessions/stale-meta");
    fs::create_dir_all(&no_meta).unwrap();
    fs::create_dir_all(&bad_meta).unwrap();
    fs::create_dir_all(&stale_meta).unwrap();
    fs::write(bad_meta.join("meta.json"), b"broken").unwrap();
    fs::write(
        stale_meta.join("meta.json"),
        json!({"pid": 999_998, "cwd": "/tmp"}).to_string(),
    )
    .unwrap();

    let pruned = output_json(invoke(path, &["session", "prune-sessions"]));
    assert_eq!(pruned["Sessions"].as_array().unwrap().len(), 3);
    assert!(!no_meta.exists() && !bad_meta.exists() && !stale_meta.exists());
}

#[test]
fn hyphen_prompts_double_stdin_and_debug_flag_boundaries() {
    let temp = TempDir::new().unwrap();
    let path = temp.path();

    let hyphen_out = output_json(invoke(
        path,
        &[
            "session",
            "create-session",
            "--agent",
            "claude",
            "--initial-prompt",
            "- fix issue #1",
            "--dry-run",
        ],
    ));
    assert_eq!(hyphen_out["InitialPromptProvided"], true);

    let prompt_debug = invoke(
        path,
        &[
            "session",
            "create-session",
            "--agent",
            "codex",
            "--initial-prompt",
            "--debug",
            "--dry-run",
        ],
    );
    assert!(prompt_debug.status.success());
    assert!(
        !String::from_utf8_lossy(&prompt_debug.stderr).contains("DEBUG"),
        "stderr={}",
        String::from_utf8_lossy(&prompt_debug.stderr)
    );

    let double_stdin = invoke_with_stdin(
        path,
        &[
            "session",
            "send-prompt",
            "--session-id",
            "file:///dev/stdin",
            "--prompt",
            "file:///dev/stdin",
        ],
        b"input",
    );
    assert_eq!(double_stdin.status.code(), Some(252));
}

#[test]
fn help_works_at_every_command_hierarchy_level() {
    let temp = TempDir::new().unwrap();
    let path = temp.path();

    let levels: &[&[&str]] = &[
        &["help"],
        &["server", "help"],
        &["server", "start-server", "help"],
        &["session", "help"],
        &["session", "create-session", "help"],
        &["session", "send-prompt", "help"],
        &["cron-job", "help"],
        &["cron-job", "list-cron-jobs", "help"],
    ];

    for args in levels {
        let out = invoke(path, args);
        assert!(
            out.status.success(),
            "help failed for {args:?}: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("Usage:"),
            "expected Usage in stdout for {args:?}"
        );
    }
}

#[test]
fn send_prompt_reads_piped_dev_stdin_and_does_not_trigger_debug_on_prompt_value() {
    let temp = TempDir::new().unwrap();
    let path = temp.path();
    let session = path.join("sessions/live-pipe");
    fs::create_dir_all(&session).unwrap();

    let fifo_path = session.join("message_send.fifo");
    let mkfifo_status = Command::new("mkfifo")
        .args(["-m", "0600"])
        .arg(&fifo_path)
        .status()
        .expect("run mkfifo");
    assert!(mkfifo_status.success());

    let reader_fifo = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&fifo_path)
        .expect("open fifo rw");
    let mut reader = std::io::BufReader::new(reader_fifo);

    let stdin_out = invoke_with_stdin(
        path,
        &[
            "session",
            "send-prompt",
            "--session-id",
            "live-pipe",
            "--prompt",
            "file:///dev/stdin",
        ],
        b"line one\nline two",
    );
    assert_eq!(output_json(stdin_out), json!({ "SessionId": "live-pipe" }));

    let mut frame_line = String::new();
    std::io::BufRead::read_line(&mut reader, &mut frame_line).expect("read first frame");
    let parsed: Value = serde_json::from_str(frame_line.trim()).expect("frame json");
    assert_eq!(parsed["prompt"], "line one\nline two");

    let debug_val_out = invoke(
        path,
        &[
            "session",
            "send-prompt",
            "--session-id",
            "live-pipe",
            "--prompt",
            "--debug",
        ],
    );
    assert!(debug_val_out.status.success());
    assert!(
        !String::from_utf8_lossy(&debug_val_out.stderr).contains("DEBUG"),
        "stderr={}",
        String::from_utf8_lossy(&debug_val_out.stderr)
    );

    frame_line.clear();
    std::io::BufRead::read_line(&mut reader, &mut frame_line).expect("read second frame");
    let parsed2: Value = serde_json::from_str(frame_line.trim()).expect("frame2 json");
    assert_eq!(parsed2["prompt"], "--debug");
}

#[test]
fn forecast_compares_proposed_acp_schedule_without_writing_or_exposing_prompts() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    let created = output_json(invoke(
        root,
        &[
            "cron-job",
            "create-cron-job",
            "--agent",
            "acp",
            "--cron-expression",
            "0 * * * *",
            "--prompt",
            "private prompt",
        ],
    ));
    let path = root.join("config/cagent/cron.json");
    let before = fs::read(&path).unwrap();
    let report = output_json(invoke(
        root,
        &["cron", "forecast", "--cron-expression", "0 * * * *"],
    ));
    assert_eq!(report["HorizonHours"], 24);
    assert_eq!(report["PeakConcurrency"], 2);
    assert_eq!(
        report["Windows"][0]["JobIds"],
        json!([created["CronJob"]["JobId"], "proposed"])
    );
    assert_eq!(report["Windows"][0]["Contention"], true);
    assert!(!report.to_string().contains("private prompt"));
    for format in ["text", "table"] {
        let output = invoke(
            root,
            &[
                "cron-job",
                "forecast",
                "--horizon",
                "7d",
                "--output",
                format,
            ],
        );
        assert!(output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stdout)
                .contains(created["CronJob"]["JobId"].as_str().unwrap())
        );
    }
    for flag in ["--horizon", "--cron-expression"] {
        assert_eq!(
            invoke(root, &["cron", "forecast", flag, "invalid"])
                .status
                .code(),
            Some(252)
        );
    }
    assert_eq!(fs::read(path).unwrap(), before);
}
