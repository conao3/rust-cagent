use std::path::PathBuf;

use serde::Deserialize;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentType {
    #[default]
    Claude,
    Codex,
}

#[derive(Deserialize)]
pub struct Config {
    #[serde(default)]
    pub agent: AgentType,
    pub claude_command: Option<String>,
    pub claude_config_dir: Option<PathBuf>,
    pub codex_command: Option<String>,
    pub telegram: TelegramConfig,
}

#[derive(Deserialize)]
pub struct TelegramConfig {
    pub token: String,
    pub working_dir: Option<PathBuf>,
}

pub fn load() -> anyhow::Result<Config> {
    let path = dirs::config_dir()
        .ok_or_else(|| anyhow::anyhow!("config dir not found"))?
        .join("cagent")
        .join("config.toml");
    tracing::info!("loading config from {}", path.display());
    let content = std::fs::read_to_string(&path)
        .map_err(|e| anyhow::anyhow!("failed to read {}: {e}", path.display()))?;
    let cfg: Config = toml::from_str(&content)
        .map_err(|_| anyhow::anyhow!("invalid Telegram configuration at {}", path.display()))?;
    anyhow::ensure!(
        !cfg.telegram.token.trim().is_empty(),
        "Telegram token is empty"
    );
    tracing::info!("config loaded: agent={:?}", cfg.agent);
    Ok(cfg)
}
