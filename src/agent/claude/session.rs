use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Seek, SeekFrom};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc as std_mpsc;

use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111) != 0)
}

pub fn resolve_executable_in_path(command: &str, path_var: Option<&OsStr>) -> Option<PathBuf> {
    if command.trim().is_empty() {
        return None;
    }
    if command.contains('/') {
        let candidate = PathBuf::from(command);
        return is_executable_file(&candidate)
            .then(|| fs::canonicalize(&candidate).unwrap_or(candidate));
    }
    let path_var = path_var?;
    for dir in std::env::split_paths(path_var) {
        let candidate = dir.join(command);
        if is_executable_file(&candidate) {
            return Some(fs::canonicalize(&candidate).unwrap_or(candidate));
        }
    }
    None
}

fn expand_home_vars(raw: &str, home_dir: Option<&Path>) -> String {
    let trimmed = raw.trim().trim_matches('"').trim_matches('\'');
    match home_dir {
        Some(home) => {
            let home_str = home.to_string_lossy();
            trimmed
                .replace("${HOME}", &home_str)
                .replace("$HOME", &home_str)
        }
        None => trimmed.to_string(),
    }
}

pub fn extract_config_dir_from_wrapper_with_env(
    claude_command: &str,
    path_var: Option<&OsStr>,
    home_dir: Option<&Path>,
) -> Option<PathBuf> {
    let mut script_path = resolve_executable_in_path(claude_command, path_var)?;

    for _ in 0..10 {
        let content = fs::read_to_string(&script_path).ok()?;
        for line in content.lines() {
            let line = line.trim();
            if let Some(rest) = line.strip_prefix("export CLAUDE_CONFIG_DIR=") {
                let val = expand_home_vars(rest, home_dir);
                if !val.is_empty() {
                    return Some(PathBuf::from(val));
                }
            }
        }
        let next_cmd = content.lines().find_map(|l| {
            let l = l.trim();
            l.strip_prefix("exec ").map(|rest| {
                rest.split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_matches('"')
                    .trim_matches('\'')
                    .to_string()
            })
        })?;
        if next_cmd.is_empty() {
            return None;
        }
        script_path = resolve_executable_in_path(&next_cmd, path_var)?;
    }
    None
}

fn resolve_claude_config_dir(claude_command: &str) -> anyhow::Result<PathBuf> {
    if let Ok(dir) = std::env::var("CLAUDE_CONFIG_DIR")
        && !dir.is_empty()
    {
        return Ok(PathBuf::from(dir));
    }

    let path_var = std::env::var_os("PATH");
    let home = dirs::home_dir();
    if let Some(dir) = extract_config_dir_from_wrapper_with_env(
        claude_command,
        path_var.as_deref(),
        home.as_deref(),
    ) {
        return Ok(dir);
    }

    Ok(home
        .ok_or_else(|| anyhow::anyhow!("HOME not found"))?
        .join(".claude"))
}

fn claude_project_dir(
    cwd: &Path,
    claude_command: &str,
    config_dir: Option<&Path>,
) -> anyhow::Result<PathBuf> {
    let base = match config_dir {
        Some(dir) => dir.to_path_buf(),
        None => resolve_claude_config_dir(claude_command)?,
    };
    let cwd_str = cwd.to_string_lossy();
    let hash = cwd_str.replace(['/', '.'], "-");
    Ok(base.join("projects").join(hash))
}

pub fn read_complete_jsonl_lines(path: &Path, offset: u64) -> anyhow::Result<(u64, Vec<String>)> {
    let mut file = fs::File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut reader = BufReader::new(&mut file);
    let mut new_offset = offset;
    let mut buf = Vec::new();
    let mut lines = Vec::new();

    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {
                if buf.last() != Some(&b'\n') {
                    // Partial flush without trailing newline: keep offset before this line.
                    break;
                }
                new_offset += buf.len() as u64;
                if buf.ends_with(b"\n") {
                    buf.pop();
                }
                if buf.ends_with(b"\r") {
                    buf.pop();
                }
                let line = String::from_utf8_lossy(&buf);
                if !line.trim().is_empty() {
                    lines.push(line.into_owned());
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }

    Ok((new_offset, lines))
}

pub struct PreparedSessionWatch {
    existing: HashSet<PathBuf>,
    notify_rx: std_mpsc::Receiver<notify::Result<notify::Event>>,
    _watcher: RecommendedWatcher,
}

impl PreparedSessionWatch {
    pub fn new(
        cwd: &Path,
        claude_command: &str,
        claude_config_dir: Option<&Path>,
    ) -> anyhow::Result<Self> {
        let dir = claude_project_dir(cwd, claude_command, claude_config_dir)?;
        tracing::info!("watching session dir: {}", dir.display());

        if !dir.exists() {
            fs::create_dir_all(&dir)?;
        }

        let (notify_tx, notify_rx) = std_mpsc::channel();
        let mut watcher = notify::recommended_watcher(notify_tx)?;
        // Register the filesystem watch before snapshotting existing files so a fast child
        // process spawned afterward cannot create a `.jsonl` file unnoticed in between.
        watcher.watch(&dir, RecursiveMode::NonRecursive)?;

        let existing: HashSet<PathBuf> = fs::read_dir(&dir)?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "jsonl"))
            .collect();

        Ok(Self {
            existing,
            notify_rx,
            _watcher: watcher,
        })
    }

    pub fn run(self, tx: tokio::sync::mpsc::UnboundedSender<String>) -> anyhow::Result<()> {
        let Self {
            existing,
            notify_rx,
            _watcher,
        } = self;

        let mut offsets: HashMap<PathBuf, u64> = HashMap::new();
        let mut target_file: Option<PathBuf> = None;

        for event in notify_rx {
            let event = match event {
                Ok(e) => e,
                Err(e) => {
                    tracing::warn!("notify error: {e}");
                    continue;
                }
            };

            match event.kind {
                EventKind::Create(_) | EventKind::Modify(_) => {}
                _ => continue,
            }

            for path in event.paths {
                if path.extension().is_none_or(|ext| ext != "jsonl") {
                    continue;
                }

                if existing.contains(&path) && target_file.is_none() {
                    continue;
                }

                if target_file.is_none() {
                    tracing::info!("tracking new session file: {}", path.display());
                    target_file = Some(path.clone());
                } else if target_file.as_ref() != Some(&path) {
                    continue;
                }

                let offset = offsets.get(&path).copied().unwrap_or(0);
                match read_complete_jsonl_lines(&path, offset) {
                    Ok((new_offset, lines)) => {
                        for line in lines {
                            if tx.send(line).is_err() {
                                return Ok(());
                            }
                        }
                        offsets.insert(path, new_offset);
                    }
                    Err(e) => {
                        tracing::warn!("failed to read {}: {e}", path.display());
                    }
                }
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::Duration;

    #[test]
    fn resolves_custom_wrapper_chain_via_path_without_which() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let bin_dir = tmp.path().join("bin");
        let home_dir = tmp.path().join("home");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&home_dir).unwrap();

        let outer = bin_dir.join("claude.yui");
        let inner = bin_dir.join("claude-inner");
        fs::write(&outer, "#!/bin/sh\nexec claude-inner \"$@\"\n").unwrap();
        fs::write(
            &inner,
            "#!/bin/sh\nexport CLAUDE_CONFIG_DIR=\"$HOME/.claude-yui\"\nexec /bin/true\n",
        )
        .unwrap();
        fs::set_permissions(&outer, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&inner, fs::Permissions::from_mode(0o755)).unwrap();

        let resolved = extract_config_dir_from_wrapper_with_env(
            "claude.yui",
            Some(bin_dir.as_os_str()),
            Some(&home_dir),
        )
        .expect("extract config dir");
        assert_eq!(resolved, home_dir.join(".claude-yui"));
    }

    #[test]
    fn partial_jsonl_writes_do_not_corrupt_offset_or_emit_truncated_lines() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let jsonl = tmp.path().join("session.jsonl");
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&jsonl)
            .unwrap();

        // 1. Partial line without trailing newline.
        f.write_all(b"{\"type\":\"assistant\",\"part\":").unwrap();
        f.flush().unwrap();

        let (offset, lines) = read_complete_jsonl_lines(&jsonl, 0).unwrap();
        assert_eq!(offset, 0);
        assert!(lines.is_empty());

        // 2. Finish first line and start a second partial line.
        f.write_all(b"1}\n{\"type\":\"user\"").unwrap();
        f.flush().unwrap();

        let (offset, lines) = read_complete_jsonl_lines(&jsonl, offset).unwrap();
        assert_eq!(lines, vec!["{\"type\":\"assistant\",\"part\":1}"]);
        assert_eq!(
            offset,
            b"{\"type\":\"assistant\",\"part\":1}\n".len() as u64
        );

        // 3. Complete second line.
        f.write_all(b",\"done\":true}\n").unwrap();
        f.flush().unwrap();

        let (offset, lines) = read_complete_jsonl_lines(&jsonl, offset).unwrap();
        assert_eq!(lines, vec!["{\"type\":\"user\",\"done\":true}"]);
        assert_eq!(offset, fs::metadata(&jsonl).unwrap().len());
    }

    #[tokio::test]
    async fn prepared_watch_ignores_preexisting_and_streams_post_prepare_jsonl() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cwd = tmp.path().join("workspace");
        let cfg = tmp.path().join("claude-cfg");
        fs::create_dir_all(&cwd).unwrap();

        let proj_dir = claude_project_dir(&cwd, "claude", Some(&cfg)).unwrap();
        fs::create_dir_all(&proj_dir).unwrap();
        fs::write(proj_dir.join("old.jsonl"), "{\"old\":1}\n").unwrap();

        let prepared = PreparedSessionWatch::new(&cwd, "claude", Some(&cfg)).expect("prepare");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        // Use a plain thread: dropping the runtime waits for `spawn_blocking` tasks, so a failed
        // assertion below would hang the test forever instead of being reported.
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || done_tx.send(prepared.run(tx)));

        let new_file = proj_dir.join("new.jsonl");
        fs::write(&new_file, "{\"new\":2}\n").unwrap();

        let received = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("watcher event timeout")
            .expect("channel item");
        assert_eq!(received, "{\"new\":2}");

        drop(rx);
        // Trigger one more write so `tx.send(...)` sees closed receiver and exits cleanly.
        let mut f = fs::OpenOptions::new().append(true).open(&new_file).unwrap();
        writeln!(f, "{{\"new\":3}}").unwrap();
        // macOS reports a modification only once the writer closes the file.
        drop(f);
        tokio::time::timeout(Duration::from_secs(5), done_rx)
            .await
            .expect("watcher must exit once the receiver is dropped")
            .expect("watcher thread")
            .expect("watcher result");
    }
}
