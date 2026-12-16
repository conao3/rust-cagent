use std::fs;
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc as std_mpsc;

use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::sync::broadcast;

#[derive(Serialize, Deserialize)]
struct SessionMeta {
    pid: u32,
    cwd: String,
}

fn session_root() -> PathBuf {
    std::env::var_os("CAGENT_SESSION_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp/cagent/session"))
}

pub fn validate_session_id(id: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !id.trim().is_empty()
            && id.len() <= 255
            && !matches!(id, "." | "..")
            && !id.contains(['/', '\\'])
            && !id.chars().any(char::is_control),
        "session ID must be a single non-empty name of at most 255 bytes, without path separators or control characters"
    );
    Ok(())
}

fn checked_pid(pid: u32) -> Option<libc::pid_t> {
    libc::pid_t::try_from(pid).ok().filter(|pid| *pid > 1)
}

fn is_pid_alive(pid: libc::pid_t) -> bool {
    (unsafe { libc::kill(pid, 0) }) == 0
        || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

pub fn session_dir(session_id: &str) -> PathBuf {
    session_root().join(session_id)
}

pub fn message_send_fifo_path(session_id: &str) -> PathBuf {
    session_dir(session_id).join("message_send.fifo")
}

pub fn message_receive_fifo_path(session_id: &str) -> PathBuf {
    session_dir(session_id).join("message_receive.fifo")
}

pub fn create_session_dir(session_id: &str) -> anyhow::Result<PathBuf> {
    validate_session_id(session_id)?;
    let dir = session_dir(session_id);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    anyhow::ensure!(
        fs::symlink_metadata(&dir)?.is_dir(),
        "session path is not a directory"
    );

    for name in ["message_send.fifo", "message_receive.fifo"] {
        let path = dir.join(name);
        match fs::symlink_metadata(&path) {
            Ok(meta) => anyhow::ensure!(meta.file_type().is_fifo(), "{name} is not a FIFO"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => nix_mkfifo(&path)?,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(dir)
}

fn nix_mkfifo(path: &Path) -> anyhow::Result<()> {
    let c_path = std::ffi::CString::new(
        path.to_str()
            .ok_or_else(|| anyhow::anyhow!("invalid path"))?,
    )?;
    let ret = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
    if ret != 0 {
        anyhow::bail!("mkfifo failed: {}", std::io::Error::last_os_error());
    }
    Ok(())
}

pub fn start_fifo_reader(fifo_path: &Path, input_tx: std_mpsc::Sender<Vec<u8>>) {
    let fifo_path = fifo_path.to_path_buf();
    std::thread::spawn(move || {
        let mut file = match fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo_path)
        {
            Ok(f) => f,
            Err(e) => {
                tracing::error!("failed to open FIFO: {e}");
                return;
            }
        };

        use std::os::unix::io::AsRawFd;
        let fd = file.as_raw_fd();
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK);
        }

        let mut buf = [0u8; 4096];
        loop {
            match file.read(&mut buf) {
                Ok(0) => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Ok(n) => {
                    let mut data = buf[..n].to_vec();
                    let send_enter = data.last() == Some(&b'\n');
                    if send_enter {
                        data.pop();
                    }
                    if !data.is_empty() && input_tx.send(data).is_err() {
                        break;
                    }
                    if send_enter {
                        std::thread::sleep(std::time::Duration::from_millis(50));
                        if input_tx.send(vec![b'\r']).is_err() {
                            break;
                        }
                    }
                }
                Err(_) => break,
            }
        }
    });
}

pub fn start_fifo_broadcast(
    fifo_path: PathBuf,
    mut session_rx: tokio::sync::mpsc::UnboundedReceiver<String>,
) -> broadcast::Sender<String> {
    let (broadcast_tx, _) = broadcast::channel::<String>(256);
    let tx = broadcast_tx.clone();

    tokio::spawn(async move {
        if !fifo_path.exists()
            && let Err(e) = nix_mkfifo(&fifo_path)
        {
            tracing::error!("failed to create message receive fifo: {e}");
            return;
        }

        let mut fifo = match tokio::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&fifo_path)
            .await
        {
            Ok(f) => f,
            Err(e) => {
                tracing::error!("failed to open message receive fifo: {e}");
                return;
            }
        };

        while let Some(msg) = session_rx.recv().await {
            let _ = tx.send(msg.clone());
            let mut line = msg;
            line.push('\n');
            if let Err(e) = fifo.write_all(line.as_bytes()).await {
                tracing::warn!("failed to write message receive fifo: {e}");
            }
        }
    });

    broadcast_tx
}

pub fn cleanup_session_dir(session_id: &str) {
    if validate_session_id(session_id).is_err() {
        return;
    }
    let dir = session_dir(session_id);
    if dir.exists() {
        let _ = fs::remove_dir_all(&dir);
    }
}

pub fn write_meta(session_id: &str, cwd: &Path) -> anyhow::Result<()> {
    validate_session_id(session_id)?;
    let dir = session_dir(session_id);
    anyhow::ensure!(
        fs::symlink_metadata(&dir)?.is_dir(),
        "session path is not a directory"
    );
    let meta = SessionMeta {
        pid: std::process::id(),
        cwd: cwd.to_string_lossy().into_owned(),
    };
    crate::state_file::write_json(&dir.join("meta.json"), &meta)
}

#[derive(Serialize)]
enum SessionStatus {
    Running,
    Stale,
    MissingMetadata,
    InvalidMetadata,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct SessionInspection {
    session_id: String,
    status: SessionStatus,
    pid: Option<u32>,
    cwd: Option<String>,
}

pub fn inspect_session(id: &str) -> anyhow::Result<Option<SessionInspection>> {
    validate_session_id(id)?;
    let dir = session_dir(id);
    match fs::symlink_metadata(&dir) {
        Ok(meta) => anyhow::ensure!(meta.is_dir(), "session path is not a directory"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }

    let path = dir.join("meta.json");
    let (status, meta) = match fs::symlink_metadata(&path) {
        Ok(stat) if stat.is_file() => match fs::read(&path) {
            Ok(data) => match serde_json::from_slice::<SessionMeta>(&data) {
                Ok(meta) => match checked_pid(meta.pid) {
                    Some(pid) if is_pid_alive(pid) => (SessionStatus::Running, Some(meta)),
                    Some(_) => (SessionStatus::Stale, Some(meta)),
                    None => (SessionStatus::InvalidMetadata, None),
                },
                Err(_) => (SessionStatus::InvalidMetadata, None),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                (SessionStatus::MissingMetadata, None)
            }
            Err(error) => return Err(error.into()),
        },
        Ok(_) => (SessionStatus::InvalidMetadata, None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            (SessionStatus::MissingMetadata, None)
        }
        Err(error) => return Err(error.into()),
    };
    Ok(Some(SessionInspection {
        session_id: id.to_owned(),
        status,
        pid: meta.as_ref().map(|meta| meta.pid),
        cwd: meta.map(|meta| meta.cwd),
    }))
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct SessionInfo {
    pub session_id: String,
    pub pid: u32,
    pub cwd: String,
}

#[derive(Serialize)]
pub enum PruneAction {
    Killed,
    RemovedWithoutMeta,
    RemovedWithInvalidMeta,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct PrunedSession {
    pub session_id: String,
    pub pid: Option<u32>,
    pub action: PruneAction,
}

pub fn list_sessions() -> anyhow::Result<Vec<SessionInfo>> {
    let base = session_root();
    let mut sessions = Vec::new();
    if !base.exists() {
        return Ok(sessions);
    }

    for entry in fs::read_dir(&base)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let meta_path = entry.path().join("meta.json");
        let content = match fs::read_to_string(&meta_path) {
            Ok(c) => c,
            Err(_) => continue,
        };
        let meta: SessionMeta = match serde_json::from_str(&content) {
            Ok(m) => m,
            Err(_) => continue,
        };

        let alive = checked_pid(meta.pid).is_some_and(is_pid_alive);
        if !alive {
            cleanup_session_dir(&entry.file_name().to_string_lossy());
            continue;
        }

        sessions.push(SessionInfo {
            session_id: entry.file_name().to_string_lossy().into_owned(),
            pid: meta.pid,
            cwd: meta.cwd,
        });
    }

    Ok(sessions)
}

pub fn prune_sessions() -> anyhow::Result<Vec<PrunedSession>> {
    let base = session_root();
    let mut pruned = Vec::new();
    if !base.exists() {
        return Ok(pruned);
    }

    for entry in fs::read_dir(&base)? {
        let entry = entry?;
        let sid = entry.file_name().to_string_lossy().to_string();
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let meta_path = entry.path().join("meta.json");
        let content = match fs::read_to_string(&meta_path) {
            Ok(c) => c,
            Err(_) => {
                cleanup_session_dir(&sid);
                pruned.push(PrunedSession {
                    session_id: sid,
                    pid: None,
                    action: PruneAction::RemovedWithoutMeta,
                });
                continue;
            }
        };
        let meta: SessionMeta = match serde_json::from_str(&content) {
            Ok(m) => m,
            Err(_) => {
                cleanup_session_dir(&sid);
                pruned.push(PrunedSession {
                    session_id: sid,
                    pid: None,
                    action: PruneAction::RemovedWithInvalidMeta,
                });
                continue;
            }
        };

        let Some(pid) = checked_pid(meta.pid) else {
            cleanup_session_dir(&sid);
            pruned.push(PrunedSession {
                session_id: sid,
                pid: None,
                action: PruneAction::RemovedWithInvalidMeta,
            });
            continue;
        };
        unsafe { libc::kill(-pid, libc::SIGKILL) };
        cleanup_session_dir(&sid);
        pruned.push(PrunedSession {
            session_id: sid,
            pid: Some(meta.pid),
            action: PruneAction::Killed,
        });
    }

    Ok(pruned)
}

pub fn session_exists(session_id: &str) -> bool {
    validate_session_id(session_id).is_ok()
        && fs::symlink_metadata(session_dir(session_id)).is_ok_and(|meta| meta.is_dir())
}

pub fn kill_session(session_id: &str) -> anyhow::Result<u32> {
    validate_session_id(session_id)?;
    anyhow::ensure!(session_exists(session_id), "session directory not found");
    let meta_path = session_dir(session_id).join("meta.json");
    let meta: SessionMeta = serde_json::from_str(&fs::read_to_string(&meta_path)?)?;

    let pid = checked_pid(meta.pid).ok_or_else(|| anyhow::anyhow!("invalid session PID"))?;
    if unsafe { libc::kill(-pid, libc::SIGKILL) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }

    Ok(meta.pid)
}

pub fn force_kill_session(session_id: &str) {
    if !session_exists(session_id) {
        return;
    }
    let meta_path = session_dir(session_id).join("meta.json");
    if let Ok(content) = fs::read_to_string(&meta_path)
        && let Ok(meta) = serde_json::from_str::<SessionMeta>(&content)
        && let Some(pid) = checked_pid(meta.pid)
    {
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
    cleanup_session_dir(session_id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::FileTypeExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_session_id(prefix: &str) -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        format!("{prefix}-{now}-{}", std::process::id())
    }

    #[test]
    fn create_and_cleanup_session_dir_with_fifo() {
        let sid = unique_session_id("test-session");
        let dir = create_session_dir(&sid).expect("create session dir");
        let send_fifo = dir.join("message_send.fifo");
        let receive_fifo = dir.join("message_receive.fifo");

        assert!(dir.exists());
        assert!(send_fifo.exists());
        assert!(receive_fifo.exists());
        let meta = std::fs::metadata(&send_fifo).expect("fifo metadata");
        let receive_meta = std::fs::metadata(&receive_fifo).expect("fifo metadata");
        assert!(meta.file_type().is_fifo());
        assert!(receive_meta.file_type().is_fifo());

        cleanup_session_dir(&sid);
        assert!(!dir.exists());
    }

    #[test]
    fn write_meta_creates_meta_json() {
        let sid = unique_session_id("test-meta");
        let dir = create_session_dir(&sid).expect("create session dir");
        let cwd = std::env::current_dir().expect("cwd");

        write_meta(&sid, &cwd).expect("write meta");
        let meta_path = dir.join("meta.json");
        let content = std::fs::read_to_string(meta_path).expect("read meta");
        let parsed: SessionMeta = serde_json::from_str(&content).expect("parse meta");
        assert_eq!(parsed.pid, std::process::id());
        assert_eq!(parsed.cwd, cwd.to_string_lossy());

        cleanup_session_dir(&sid);
    }
}
