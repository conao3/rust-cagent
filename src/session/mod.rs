pub mod fifo;
pub mod message;
pub mod output;
pub mod process;
pub mod store;

use std::path::Path;

use rand::RngExt;
use serde::{Deserialize, Serialize};

use store::{SessionInspection, SessionStatus};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionAgent {
    Claude,
    Codex,
    Acp,
}

impl SessionAgent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Acp => "acp",
        }
    }
}

#[derive(Debug, Clone)]
pub struct SpawnSessionOptions<'a> {
    pub agent: SessionAgent,
    pub agent_command: &'a str,
    pub claude_config_dir: Option<&'a str>,
    pub initial_prompt: Option<&'a str>,
    pub cwd: &'a Path,
}

pub fn generate_session_id() -> String {
    let mut rng = rand::rng();
    format!("{:08x}", rng.random::<u32>())
}

pub fn build_run_session_argv(session_id: &str, opts: &SpawnSessionOptions<'_>) -> Vec<String> {
    let mut args = vec![
        "session".to_string(),
        "run-session".to_string(),
        "--agent".to_string(),
        opts.agent.as_str().to_string(),
        "--session-id".to_string(),
        session_id.to_string(),
        "--agent-command".to_string(),
        opts.agent_command.to_string(),
        "--cwd".to_string(),
        opts.cwd.to_string_lossy().into_owned(),
    ];
    if let Some(dir) = opts.claude_config_dir {
        args.extend(["--claude-config-dir".to_string(), dir.to_string()]);
    }
    if let Some(prompt) = opts.initial_prompt {
        args.extend(["--initial-prompt".to_string(), prompt.to_string()]);
    }
    args
}

pub fn launch_session(opts: &SpawnSessionOptions<'_>) -> anyhow::Result<String> {
    let id = generate_session_id();
    launch_session_with_id(&id, opts)
}

pub fn launch_session_with_id(
    session_id: &str,
    opts: &SpawnSessionOptions<'_>,
) -> anyhow::Result<String> {
    launch_at(
        &store::session_root()?,
        session_id,
        opts,
        false,
        crate::server::spawn_via_server,
    )
}

pub fn respawn_session(session_id: &str, opts: &SpawnSessionOptions<'_>) -> anyhow::Result<String> {
    launch_at(
        &store::session_root()?,
        session_id,
        opts,
        true,
        crate::server::spawn_via_server,
    )
}

fn launch_at(
    root: &Path,
    session_id: &str,
    opts: &SpawnSessionOptions<'_>,
    respawn: bool,
    spawn: impl FnOnce(&Path, Vec<String>) -> Result<u32, crate::server::SpawnError>,
) -> anyhow::Result<String> {
    use crate::server::SpawnError;
    use std::os::unix::fs::MetadataExt;

    if respawn {
        store::force_kill_session_at(root, session_id);
    }
    let dir = store::create_session_dir_at(root, session_id)?;
    // Hold the inode while waiting so a replacement cannot reuse its identity.
    let handle = std::fs::File::open(&dir)?;
    let original = handle.metadata()?;
    match spawn(root, build_run_session_argv(session_id, opts)) {
        Ok(_) => Ok(session_id.to_owned()),
        Err(SpawnError::Failed(err)) => {
            if dir
                .symlink_metadata()
                .is_ok_and(|m| m.dev() == original.dev() && m.ino() == original.ino())
            {
                store::cleanup_session_dir_at(root, session_id);
            }
            Err(err)
        }
        Err(SpawnError::Uncertain(err)) => Err(err.context(format!(
            "spawn outcome uncertain for session {session_id}; worker may be running"
        ))),
    }
}

/// How to deliver a prompt to a session that may not exist or may have died.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionDispatchPlan {
    ReuseRunning,
    RespawnStale,
    LaunchNew,
}

pub fn plan_dispatch(inspection: Option<&SessionInspection>) -> SessionDispatchPlan {
    match inspection {
        Some(info) if info.status == SessionStatus::Running => SessionDispatchPlan::ReuseRunning,
        Some(_) => SessionDispatchPlan::RespawnStale,
        None => SessionDispatchPlan::LaunchNew,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::{SpawnError, request_spawn};
    use std::fs;
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    use std::os::unix::net::UnixListener;
    use std::time::Duration;

    fn options(cwd: &Path) -> SpawnSessionOptions<'_> {
        SpawnSessionOptions {
            agent: SessionAgent::Codex,
            agent_command: "codex",
            claude_config_dir: None,
            initial_prompt: None,
            cwd,
        }
    }

    fn reject(_: &Path, _: Vec<String>) -> Result<u32, SpawnError> {
        Err(SpawnError::Failed(anyhow::anyhow!("spawn rejected")))
    }

    #[test]
    fn duplicate_id_preserves_log_and_fifo_before_spawn() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("sessions");
        let dir = store::create_session_dir_at(&root, "existing").unwrap();
        let log = dir.join("output.jsonl");
        fs::write(&log, "history").unwrap();
        let fifo = dir.join("message_send.fifo");
        let inode = fifo.metadata().unwrap().ino();

        let err = launch_at(&root, "existing", &options(&root), false, reject).unwrap_err();
        assert!(err.to_string().contains("already exists"));
        assert_eq!(fs::read_to_string(log).unwrap(), "history");
        assert_eq!(fifo.metadata().unwrap().ino(), inode);
    }

    #[test]
    fn rejected_spawn_removes_only_its_own_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("sessions");
        let err = launch_at(&root, "fresh", &options(&root), false, reject).unwrap_err();
        assert_eq!(err.to_string(), "spawn rejected");
        assert!(!root.join("fresh").exists());

        launch_at(&root, "fresh", &options(&root), false, |root, argv| {
            store::cleanup_session_dir_at(root, "fresh");
            store::create_session_dir_at(root, "fresh").unwrap();
            reject(root, argv)
        })
        .unwrap_err();
        assert!(root.join("fresh").exists());
    }

    #[test]
    fn timeout_preserves_session_after_sending_request() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("sessions");
        let socket = tmp.path().join("server.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let err = launch_at(&root, "pending", &options(&root), false, |root, argv| {
            request_spawn(root, argv, socket, Duration::from_millis(250))
        })
        .unwrap_err();
        assert!(err.to_string().contains("uncertain"));
        assert!(err.downcast_ref::<reqwest::Error>().unwrap().is_timeout());
        listener.set_nonblocking(true).unwrap();
        let (stream, _) = listener.accept().unwrap();
        let mut buf = [0; 11];
        std::io::Read::read_exact(&mut &stream, &mut buf).unwrap();
        assert_eq!(&buf, b"POST /spawn");
        assert!(store::output_log_path_at(&root, "pending").is_file());
        assert!(
            store::message_send_fifo_path_at(&root, "pending")
                .metadata()
                .unwrap()
                .file_type()
                .is_fifo()
        );
    }

    #[test]
    fn respawn_replaces_stale_session_with_same_id() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("sessions");
        let dir = store::create_session_dir_at(&root, "stale").unwrap();
        fs::write(dir.join("output.jsonl"), "history").unwrap();
        let id = launch_at(&root, "stale", &options(&root), true, |_, argv| {
            assert_eq!(argv, build_run_session_argv("stale", &options(&root)));
            Ok(42)
        })
        .unwrap();
        assert_eq!(id, "stale");
        assert_eq!(fs::read(dir.join("output.jsonl")).unwrap(), b"");
    }

    #[test]
    fn stale_and_corrupt_sessions_trigger_respawn_while_running_is_reused() {
        assert_eq!(plan_dispatch(None), SessionDispatchPlan::LaunchNew);
        for (status, expected) in [
            (SessionStatus::Running, SessionDispatchPlan::ReuseRunning),
            (SessionStatus::Stale, SessionDispatchPlan::RespawnStale),
            (
                SessionStatus::MissingMetadata,
                SessionDispatchPlan::RespawnStale,
            ),
            (
                SessionStatus::InvalidMetadata,
                SessionDispatchPlan::RespawnStale,
            ),
        ] {
            let inspection = SessionInspection {
                session_id: "-42:0".to_string(),
                status,
                pid: Some(1234),
                cwd: Some("/tmp".to_string()),
            };
            assert_eq!(plan_dispatch(Some(&inspection)), expected);
        }
    }

    #[test]
    fn build_run_session_argv_includes_explicit_cwd_and_optional_flags() {
        let cwd = Path::new("/tmp/workspace");
        let argv = build_run_session_argv(
            "abcd1234",
            &SpawnSessionOptions {
                agent: SessionAgent::Claude,
                agent_command: "claude.custom",
                claude_config_dir: Some("/tmp/.claude"),
                initial_prompt: Some("hello"),
                cwd,
            },
        );
        assert_eq!(
            argv,
            vec![
                "session",
                "run-session",
                "--agent",
                "claude",
                "--session-id",
                "abcd1234",
                "--agent-command",
                "claude.custom",
                "--cwd",
                "/tmp/workspace",
                "--claude-config-dir",
                "/tmp/.claude",
                "--initial-prompt",
                "hello",
            ]
        );
    }
}
