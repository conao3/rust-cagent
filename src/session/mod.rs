pub mod fifo;
pub mod message;
pub mod process;
pub mod store;

use std::path::Path;

use rand::RngExt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionAgent {
    Claude,
    Codex,
}

impl SessionAgent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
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
    store::create_session_dir(session_id)?;
    let argv = build_run_session_argv(session_id, opts);
    if let Err(err) = crate::server::spawn_via_server(argv) {
        store::cleanup_session_dir(session_id);
        return Err(err);
    }
    Ok(session_id.to_string())
}

pub fn respawn_session(session_id: &str, opts: &SpawnSessionOptions<'_>) -> anyhow::Result<String> {
    store::force_kill_session(session_id);
    launch_session_with_id(session_id, opts)
}

#[cfg(test)]
mod tests {
    use super::*;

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
