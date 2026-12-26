use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::session::{SessionAgent, SpawnSessionOptions};

/// Agent selection and commands shared by the Telegram responder and the cron scheduler.
#[derive(Debug, Clone)]
pub struct AgentDefaults {
    pub agent: SessionAgent,
    pub claude_command: String,
    pub claude_config_dir: Option<String>,
    pub codex_command: String,
    pub acp_command: String,
}

impl Default for AgentDefaults {
    fn default() -> Self {
        Self {
            agent: SessionAgent::Claude,
            claude_command: "claude".to_string(),
            claude_config_dir: None,
            codex_command: "codex".to_string(),
            acp_command: "acp".to_string(),
        }
    }
}

impl AgentDefaults {
    pub fn spawn_options<'a>(
        &'a self,
        agent: SessionAgent,
        initial_prompt: Option<&'a str>,
        cwd: &'a Path,
    ) -> SpawnSessionOptions<'a> {
        let (agent_command, claude_config_dir) = match agent {
            SessionAgent::Claude => (
                self.claude_command.as_str(),
                self.claude_config_dir.as_deref(),
            ),
            SessionAgent::Acp => (self.acp_command.as_str(), None),
            SessionAgent::Codex => (self.codex_command.as_str(), None),
        };
        SpawnSessionOptions {
            agent,
            agent_command,
            claude_config_dir,
            initial_prompt,
            cwd,
        }
    }
}

#[derive(Default)]
pub struct Config {
    pub relaykit: Vec<crate::relaykit::Route>,
    pub quota_gate: Option<crate::cron::quota::Gate>,
    pub agents: AgentDefaults,
    /// `None` runs the server without the Telegram responder.
    pub telegram: Option<TelegramConfig>,
}

#[derive(Deserialize)]
struct RawConfig {
    #[serde(default)]
    relaykit: Vec<crate::relaykit::Route>,
    quota_gate: Option<crate::cron::quota::Gate>,
    agent: Option<SessionAgent>,
    claude_command: Option<String>,
    claude_config_dir: Option<PathBuf>,
    codex_command: Option<String>,
    acp_command: Option<String>,
    telegram: Option<TelegramConfig>,
}

// Unknown keys are rejected so that a misspelled restriction cannot be silently ignored.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelegramConfig {
    pub token: String,
    pub working_dir: Option<PathBuf>,
    #[serde(default)]
    pub allowed_user_ids: Vec<u64>,
    pub allowed_chat_ids: Option<Vec<i64>>,
}

impl TelegramConfig {
    fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(!self.token.trim().is_empty(), "Telegram token is empty");
        anyhow::ensure!(
            !self.allowed_user_ids.is_empty(),
            "[telegram] allowed_user_ids must list at least one Telegram user ID"
        );
        anyhow::ensure!(
            self.allowed_chat_ids
                .as_ref()
                .is_none_or(|ids| !ids.is_empty()),
            "[telegram] allowed_chat_ids must not be empty; remove it to allow every chat"
        );
        Ok(())
    }
}

fn line_col_from_offset(content: &str, byte_offset: usize) -> (usize, usize) {
    let clamped = byte_offset.min(content.len());
    let prefix = &content[..clamped];
    let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
    let line_start = prefix.rfind('\n').map_or(0, |idx| idx + 1);
    let col = content[line_start..clamped].chars().count() + 1;
    (line, col)
}

/// Loads the configuration. A missing file yields the defaults without Telegram; every other
/// problem is an error so that a broken configuration never starts a partially working server.
pub fn load_from(path: &Path) -> anyhow::Result<Config> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        // A dangling symlink also reports `NotFound`, but it is a broken configuration.
        Err(error)
            if error.kind() == ErrorKind::NotFound && std::fs::symlink_metadata(path).is_err() =>
        {
            tracing::info!("no config file at {}; using defaults", path.display());
            return Ok(Config::default());
        }
        Err(error) => anyhow::bail!("failed to read {}: {error}", path.display()),
    };
    tracing::info!("loading config from {}", path.display());
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && !meta.file_type().is_symlink()
        && (meta.mode() & 0o077) != 0
    {
        tracing::warn!(
            "config file {} is accessible by group or others; consider setting permissions to 0600",
            path.display()
        );
    }
    let raw: RawConfig = toml::from_str(&content).map_err(|err| match err.span() {
        Some(span) => {
            let (line, col) = line_col_from_offset(&content, span.start);
            anyhow::anyhow!(
                "invalid configuration at {} (line {line}, column {col})",
                path.display()
            )
        }
        None => anyhow::anyhow!("invalid configuration at {}", path.display()),
    })?;
    if let Some(telegram) = &raw.telegram {
        telegram.validate()?;
    }
    crate::relaykit::validate(&raw.relaykit)?;
    if let Some(gate) = &raw.quota_gate {
        gate.validate()?;
    }
    let defaults = AgentDefaults::default();
    let agents = AgentDefaults {
        agent: raw.agent.unwrap_or(defaults.agent),
        claude_command: raw.claude_command.unwrap_or(defaults.claude_command),
        claude_config_dir: raw
            .claude_config_dir
            .map(|dir| dir.to_string_lossy().into_owned()),
        acp_command: raw.acp_command.unwrap_or(defaults.acp_command),
        codex_command: raw.codex_command.unwrap_or(defaults.codex_command),
    };
    tracing::info!("config loaded: agent={}", agents.agent.as_str());
    Ok(Config {
        relaykit: raw.relaykit,
        quota_gate: raw.quota_gate,
        agents,
        telegram: raw.telegram,
    })
}

pub fn load() -> anyhow::Result<Config> {
    let path = crate::config_dir::cagent_config_dir()?.join("config.toml");
    load_from(&path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn load_text(text: &str) -> anyhow::Result<Config> {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("config.toml");
        fs::write(&path, text).unwrap();
        load_from(&path)
    }

    fn load_error(text: &str) -> String {
        match load_text(text) {
            Ok(_) => panic!("must fail: {text}"),
            Err(error) => error.to_string(),
        }
    }

    #[test]
    fn toml_parse_error_reports_line_and_column_without_leaking_token() {
        let secret = "123456:SUPER-SECRET-BOT-TOKEN";
        let err = load_error(&format!("[telegram]\ntoken = \"{secret}\"\nbroken = [\n"));
        assert!(err.contains("line "), "expected line info in: {err}");
        assert!(err.contains("column "), "expected column info in: {err}");
        assert!(
            !err.contains(secret),
            "error must never include token value: {err}"
        );
    }

    #[test]
    fn missing_file_or_telegram_table_disables_telegram() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let missing = tmp.path().join("config.toml");
        assert!(load_from(&missing).unwrap().telegram.is_none());

        let config = load_text("agent = \"codex\"\ncodex_command = \"codex.custom\"\n").unwrap();
        assert!(config.telegram.is_none());
        assert_eq!(config.agents.agent, SessionAgent::Codex);
        assert_eq!(config.agents.codex_command, "codex.custom");
        assert_eq!(config.agents.claude_command, "claude");

        std::os::unix::fs::symlink(tmp.path().join("nowhere"), &missing).unwrap();
        assert!(load_from(&missing).is_err(), "dangling symlink must fail");
    }

    #[test]
    fn acp_defaults_propagate_to_telegram_and_cron_workers() {
        let config = load_text(
            r#"agent = "acp"
acp_command = "custom-agent"
claude_config_dir = "/unused"
"#,
        )
        .unwrap();
        let opts = config
            .agents
            .spawn_options(config.agents.agent, None, Path::new("/"));
        assert_eq!(opts.agent, SessionAgent::Acp);
        assert_eq!(opts.agent_command, "custom-agent");
        assert!(opts.claude_config_dir.is_none());
    }

    #[test]
    fn telegram_requires_a_token_and_an_allowlist() {
        assert!(
            load_error("[telegram]\ntoken = \" \"\nallowed_user_ids = [1]\n").contains("token")
        );
        for text in [
            "[telegram]\ntoken = \"t\"\n",
            "[telegram]\ntoken = \"t\"\nallowed_user_ids = []\n",
        ] {
            assert!(load_error(text).contains("allowed_user_ids"));
        }
        assert!(
            load_error(
                "[telegram]\ntoken = \"t\"\nallowed_user_ids = [1]\nallowed_chat_ids = []\n"
            )
            .contains("allowed_chat_ids")
        );
        // A misspelled restriction must not be ignored.
        load_error("[telegram]\ntoken = \"t\"\nallowed_user_ids = [1]\nallowed_chat_id = [2]\n");

        let telegram = load_text(
            "[telegram]\ntoken = \"t\"\nallowed_user_ids = [1, 2]\nallowed_chat_ids = [-100]\n",
        )
        .unwrap()
        .telegram
        .expect("telegram");
        assert_eq!(telegram.allowed_user_ids, [1, 2]);
        assert_eq!(telegram.allowed_chat_ids, Some(vec![-100]));
    }
}
