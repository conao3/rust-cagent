use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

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

fn line_col_from_offset(content: &str, byte_offset: usize) -> (usize, usize) {
    let clamped = byte_offset.min(content.len());
    let prefix = &content[..clamped];
    let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
    let line_start = prefix.rfind('\n').map_or(0, |idx| idx + 1);
    let col = content[line_start..clamped].chars().count() + 1;
    (line, col)
}

pub fn load_from(path: &Path) -> anyhow::Result<Config> {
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
    let content = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("failed to read {}: {e}", path.display()))?;
    let cfg: Config = toml::from_str(&content).map_err(|err| match err.span() {
        Some(span) => {
            let (line, col) = line_col_from_offset(&content, span.start);
            anyhow::anyhow!(
                "invalid Telegram configuration at {} (line {line}, column {col})",
                path.display()
            )
        }
        None => anyhow::anyhow!("invalid Telegram configuration at {}", path.display()),
    })?;
    anyhow::ensure!(
        !cfg.telegram.token.trim().is_empty(),
        "Telegram token is empty"
    );
    tracing::info!("config loaded: agent={:?}", cfg.agent);
    Ok(cfg)
}

pub fn load() -> anyhow::Result<Config> {
    let path = dirs::config_dir()
        .ok_or_else(|| anyhow::anyhow!("config dir not found"))?
        .join("cagent")
        .join("config.toml");
    load_from(&path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn toml_parse_error_reports_line_and_column_without_leaking_token() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("config.toml");
        let secret = "123456:SUPER-SECRET-BOT-TOKEN";
        fs::write(
            &path,
            format!("[telegram]\ntoken = \"{secret}\"\nbroken = [\n"),
        )
        .unwrap();

        let Err(err) = load_from(&path) else {
            panic!("must fail");
        };
        let err = err.to_string();
        assert!(err.contains("line "), "expected line info in: {err}");
        assert!(err.contains("column "), "expected column info in: {err}");
        assert!(
            !err.contains(secret),
            "error must never include token value: {err}"
        );
    }
}
