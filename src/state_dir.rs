use std::env;
use std::ffi::OsStr;
use std::path::PathBuf;

fn resolve_base_state_dir(
    xdg_state_home: Option<&OsStr>,
    dirs_state: Option<PathBuf>,
    home: Option<&OsStr>,
) -> anyhow::Result<PathBuf> {
    if let Some(dir) = xdg_state_home.filter(|d| !d.is_empty()) {
        let path = PathBuf::from(dir);
        anyhow::ensure!(
            path.is_absolute(),
            "XDG_STATE_HOME must be an absolute path: {}",
            path.display()
        );
        return Ok(path);
    }
    if let Some(dir) = dirs_state.filter(|d| d.is_absolute()) {
        return Ok(dir);
    }
    if let Some(home) = home.filter(|h| !h.is_empty()) {
        let home_path = PathBuf::from(home);
        anyhow::ensure!(
            home_path.is_absolute(),
            "HOME must be an absolute path: {}",
            home_path.display()
        );
        return Ok(home_path.join(".local/state"));
    }
    anyhow::bail!("could not determine state directory: set XDG_STATE_HOME or HOME")
}

/// Directory of the server lock, the server socket, and the other persistent state files.
pub fn cagent_state_dir() -> anyhow::Result<PathBuf> {
    let base = resolve_base_state_dir(
        env::var_os("XDG_STATE_HOME").as_deref(),
        dirs::state_dir(),
        env::var_os("HOME").as_deref(),
    )?;
    Ok(base.join("cagent"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_dir_resolution_does_not_fall_back_to_tmp() {
        let err = resolve_base_state_dir(None, None, None).expect_err("must reject missing dirs");
        assert!(err.to_string().contains("XDG_STATE_HOME"));

        let err_rel = resolve_base_state_dir(Some(OsStr::new("rel/state")), None, None)
            .expect_err("must reject relative XDG_STATE_HOME");
        assert!(err_rel.to_string().contains("absolute path"));
    }
}
