use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Seek, SeekFrom};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const READ_INTERVAL: Duration = Duration::from_millis(100);
const LOCATE_INTERVAL: Duration = Duration::from_millis(500);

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

fn read_complete_jsonl_lines(path: &Path, offset: u64) -> anyhow::Result<(u64, Vec<String>)> {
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

/// Follows the transcript of one conversation. Claude names the file after the `--session-id`
/// it was started with, so no other conversation in the same directory can be picked up.
pub struct TranscriptTail {
    projects_dir: PathBuf,
    file_name: String,
    path: Option<PathBuf>,
    offset: u64,
}

impl TranscriptTail {
    pub fn new(
        claude_command: &str,
        claude_config_dir: Option<&Path>,
        conversation_id: &str,
    ) -> anyhow::Result<Self> {
        let config_dir = match claude_config_dir {
            Some(dir) => dir.to_path_buf(),
            None => resolve_claude_config_dir(claude_command)?,
        };
        Ok(Self {
            projects_dir: config_dir.join("projects"),
            file_name: format!("{conversation_id}.jsonl"),
            path: None,
            offset: 0,
        })
    }

    /// Searches every project directory because Claude derives their names from the working
    /// directory by rules of its own.
    fn locate(&self) -> Option<PathBuf> {
        fs::read_dir(&self.projects_dir)
            .ok()?
            .filter_map(|entry| Some(entry.ok()?.path().join(&self.file_name)))
            .find(|path| path.is_file())
    }

    fn read_new_lines(&mut self) -> anyhow::Result<Vec<String>> {
        if self.path.is_none() {
            self.path = self.locate();
        }
        let Some(path) = &self.path else {
            return Ok(Vec::new());
        };
        let (offset, lines) = read_complete_jsonl_lines(path, self.offset)?;
        self.offset = offset;
        Ok(lines)
    }

    /// Sends transcript lines until `stop` is set or the receiver is dropped. Lines written
    /// before `stop` was set are still delivered.
    pub fn run(mut self, stop: &AtomicBool, tx: &tokio::sync::mpsc::UnboundedSender<String>) {
        loop {
            let stopping = stop.load(Ordering::Acquire);
            match self.read_new_lines() {
                Ok(lines) => {
                    for line in lines {
                        if tx.send(line).is_err() {
                            return;
                        }
                    }
                }
                Err(error) => tracing::warn!("failed to read Claude transcript: {error}"),
            }
            if stopping {
                return;
            }
            std::thread::sleep(if self.path.is_some() {
                READ_INTERVAL
            } else {
                LOCATE_INTERVAL
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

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
}
