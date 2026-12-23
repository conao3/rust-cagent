use std::ffi::OsStr;
use std::path::PathBuf;

/// `dirs::config_dir()` ignores `XDG_CONFIG_HOME` on macOS, so check the variable first.
/// Relative values are ignored, as the XDG base directory specification requires.
fn resolve(xdg_config_home: Option<&OsStr>, dirs_config: Option<PathBuf>) -> Option<PathBuf> {
    xdg_config_home
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or(dirs_config)
}

pub fn cagent_config_dir() -> anyhow::Result<PathBuf> {
    let base = resolve(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        dirs::config_dir(),
    )
    .ok_or_else(|| anyhow::anyhow!("config dir not found"))?;
    Ok(base.join("cagent"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xdg_config_home_wins_only_when_absolute() {
        let default = Some(PathBuf::from("/home/user/default"));
        let resolve_with = |xdg: Option<&str>| resolve(xdg.map(OsStr::new), default.clone());

        assert_eq!(resolve_with(Some("/xdg")), Some(PathBuf::from("/xdg")));
        assert_eq!(resolve_with(Some("relative")), default);
        assert_eq!(resolve_with(Some("")), default);
        assert_eq!(resolve_with(None), default);
        assert_eq!(resolve(None, None), None);
    }
}
