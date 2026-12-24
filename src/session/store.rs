use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::process::{
    TerminateOutcome, checked_pid, matches_process_identity, process_start_ticks,
    terminate_process_group,
};

const TERMINATE_GRACE: Duration = Duration::from_millis(300);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMeta {
    pub pid: u32,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_ticks: Option<u64>,
}

/// `CAGENT_SESSION_DIR` wins, then `$XDG_RUNTIME_DIR/cagent/session`, then `session` in the
/// state directory. Relative `XDG_RUNTIME_DIR` values are ignored, as the XDG base directory
/// specification requires.
pub fn resolve_session_root_from(
    session_dir: Option<&OsStr>,
    runtime_dir: Option<&OsStr>,
    state_dir: impl FnOnce() -> anyhow::Result<PathBuf>,
) -> anyhow::Result<PathBuf> {
    if let Some(dir) = session_dir.filter(|dir| !dir.is_empty()) {
        let path = PathBuf::from(dir);
        anyhow::ensure!(
            path.is_absolute(),
            "CAGENT_SESSION_DIR must be an absolute path: {}",
            path.display()
        );
        return Ok(path);
    }
    if let Some(dir) = runtime_dir.map(PathBuf::from).filter(|d| d.is_absolute()) {
        return Ok(dir.join("cagent/session"));
    }
    Ok(state_dir()?.join("session"))
}

pub fn session_root() -> anyhow::Result<PathBuf> {
    resolve_session_root_from(
        std::env::var_os("CAGENT_SESSION_DIR").as_deref(),
        std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
        crate::state_dir::cagent_state_dir,
    )
}

/// Modeled in `proofs/Cagent/SessionId.lean`.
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

pub fn verify_secure_dir(path: &Path) -> anyhow::Result<()> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| anyhow::anyhow!("failed to inspect directory {}: {e}", path.display()))?;
    anyhow::ensure!(
        !meta.file_type().is_symlink(),
        "directory must not be a symlink: {}",
        path.display()
    );
    anyhow::ensure!(
        meta.file_type().is_dir(),
        "path is not a directory: {}",
        path.display()
    );
    let euid = unsafe { libc::geteuid() };
    anyhow::ensure!(
        meta.uid() == euid,
        "directory {} is not owned by current user (owner={}, euid={})",
        path.display(),
        meta.uid(),
        euid
    );
    let mode = meta.mode() & 0o777;
    anyhow::ensure!(
        mode == 0o700,
        "directory {} must have permissions 0700 (found {:04o})",
        path.display(),
        mode
    );
    Ok(())
}

pub fn ensure_secure_dir(path: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(
        path.is_absolute(),
        "directory must be an absolute path: {}",
        path.display()
    );
    if fs::symlink_metadata(path).is_err() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
    }
    verify_secure_dir(path)
}

pub fn session_dir_at(root: &Path, session_id: &str) -> PathBuf {
    root.join(session_id)
}

pub fn session_dir(session_id: &str) -> anyhow::Result<PathBuf> {
    Ok(session_dir_at(&session_root()?, session_id))
}

pub fn message_send_fifo_path_at(root: &Path, session_id: &str) -> PathBuf {
    session_dir_at(root, session_id).join("message_send.fifo")
}

pub fn message_send_fifo_path(session_id: &str) -> anyhow::Result<PathBuf> {
    Ok(message_send_fifo_path_at(&session_root()?, session_id))
}

pub fn output_log_path_at(root: &Path, session_id: &str) -> PathBuf {
    session_dir_at(root, session_id).join("output.jsonl")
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

fn verify_private_file(
    path: &Path,
    kind: &str,
    is_kind: impl Fn(&fs::FileType) -> bool,
) -> anyhow::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    let euid = unsafe { libc::geteuid() };
    anyhow::ensure!(
        is_kind(&meta.file_type()),
        "{} is not a {kind}",
        path.display()
    );
    anyhow::ensure!(
        meta.uid() == euid,
        "{} is not owned by current user",
        path.display()
    );
    anyhow::ensure!(
        (meta.mode() & 0o077) == 0,
        "{} must not be accessible by group or others",
        path.display()
    );
    Ok(())
}

pub fn create_session_dir_at(root: &Path, session_id: &str) -> anyhow::Result<PathBuf> {
    validate_session_id(session_id)?;
    ensure_secure_dir(root)?;

    let dir = session_dir_at(root, session_id);
    ensure_secure_dir(&dir)?;

    let fifo = message_send_fifo_path_at(root, session_id);
    if fs::symlink_metadata(&fifo).is_err() {
        nix_mkfifo(&fifo)?;
    }
    verify_private_file(&fifo, "FIFO", |kind| kind.is_fifo())?;

    // Subscribers can open the log as soon as the session exists.
    let log = output_log_path_at(root, session_id);
    super::output::open_log_for_append(&log)?;
    verify_private_file(&log, "regular file", |kind| kind.is_file())?;
    Ok(dir)
}

pub fn create_session_dir(session_id: &str) -> anyhow::Result<PathBuf> {
    create_session_dir_at(&session_root()?, session_id)
}

pub fn cleanup_session_dir_at(root: &Path, session_id: &str) {
    if validate_session_id(session_id).is_err() {
        return;
    }
    let dir = session_dir_at(root, session_id);
    if fs::symlink_metadata(&dir).is_ok_and(|meta| meta.file_type().is_dir()) {
        let _ = fs::remove_dir_all(&dir);
    }
}

pub fn cleanup_session_dir(session_id: &str) {
    if let Ok(root) = session_root() {
        cleanup_session_dir_at(&root, session_id);
    }
}

pub fn write_meta_at(root: &Path, session_id: &str, cwd: &Path) -> anyhow::Result<()> {
    validate_session_id(session_id)?;
    let dir = session_dir_at(root, session_id);
    verify_secure_dir(&dir)?;
    let pid = std::process::id();
    let meta = SessionMeta {
        pid,
        cwd: cwd.to_string_lossy().into_owned(),
        start_ticks: process_start_ticks(pid),
    };
    crate::state_file::write_json(&dir.join("meta.json"), &meta)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum SessionStatus {
    Running,
    Stale,
    MissingMetadata,
    InvalidMetadata,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct SessionInspection {
    pub session_id: String,
    pub status: SessionStatus,
    pub pid: Option<u32>,
    pub cwd: Option<String>,
}

pub fn inspect_session_at(root: &Path, id: &str) -> anyhow::Result<Option<SessionInspection>> {
    validate_session_id(id)?;
    let dir = session_dir_at(root, id);
    match fs::symlink_metadata(&dir) {
        Ok(meta) => anyhow::ensure!(meta.file_type().is_dir(), "session path is not a directory"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }

    let path = dir.join("meta.json");
    let (status, meta) = match fs::symlink_metadata(&path) {
        Ok(stat) if stat.file_type().is_file() => match fs::read(&path) {
            Ok(data) => match serde_json::from_slice::<SessionMeta>(&data) {
                Ok(meta) => match checked_pid(meta.pid) {
                    Some(_) if matches_process_identity(meta.pid, meta.start_ticks) => {
                        (SessionStatus::Running, Some(meta))
                    }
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

pub fn inspect_session(id: &str) -> anyhow::Result<Option<SessionInspection>> {
    inspect_session_at(&session_root()?, id)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct SessionInfo {
    pub session_id: String,
    pub pid: u32,
    pub cwd: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum PruneAction {
    Killed,
    RemovedStale,
    RemovedWithoutMeta,
    RemovedWithInvalidMeta,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct PrunedSession {
    pub session_id: String,
    pub pid: Option<u32>,
    pub action: PruneAction,
}

/// Lists live sessions without modifying the session root.
pub fn list_sessions_at(root: &Path) -> anyhow::Result<Vec<SessionInfo>> {
    let mut sessions = Vec::new();
    if !root.exists() {
        return Ok(sessions);
    }

    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let sid = entry.file_name().to_string_lossy().into_owned();
        let meta_path = entry.path().join("meta.json");
        let content = match fs::read_to_string(&meta_path) {
            Ok(c) => c,
            Err(_) => continue,
        };
        let meta: SessionMeta = match serde_json::from_str(&content) {
            Ok(m) => m,
            Err(_) => continue,
        };

        let alive =
            checked_pid(meta.pid).is_some() && matches_process_identity(meta.pid, meta.start_ticks);
        if !alive {
            continue;
        }

        sessions.push(SessionInfo {
            session_id: sid,
            pid: meta.pid,
            cwd: meta.cwd,
        });
    }

    sessions.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    Ok(sessions)
}

pub fn list_sessions() -> anyhow::Result<Vec<SessionInfo>> {
    list_sessions_at(&session_root()?)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PruneScope {
    /// Kill live sessions and remove every session directory.
    All,
    /// Remove only the directories whose recorded process is no longer running.
    Stale,
}

pub fn prune_sessions_at(root: &Path, scope: PruneScope) -> anyhow::Result<Vec<PrunedSession>> {
    let mut pruned = Vec::new();
    if !root.exists() {
        return Ok(pruned);
    }

    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let sid = entry.file_name().to_string_lossy().into_owned();
        if scope == PruneScope::Stale
            && !inspect_session_at(root, &sid)?
                .is_some_and(|session| session.status == SessionStatus::Stale)
        {
            continue;
        }
        let meta_path = entry.path().join("meta.json");
        let content = match fs::read_to_string(&meta_path) {
            Ok(c) => c,
            Err(_) => {
                cleanup_session_dir_at(root, &sid);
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
                cleanup_session_dir_at(root, &sid);
                pruned.push(PrunedSession {
                    session_id: sid,
                    pid: None,
                    action: PruneAction::RemovedWithInvalidMeta,
                });
                continue;
            }
        };

        if checked_pid(meta.pid).is_none() {
            cleanup_session_dir_at(root, &sid);
            pruned.push(PrunedSession {
                session_id: sid,
                pid: None,
                action: PruneAction::RemovedWithInvalidMeta,
            });
            continue;
        }

        let action = match terminate_process_group(meta.pid, meta.start_ticks, TERMINATE_GRACE) {
            Ok(TerminateOutcome::Terminated) => PruneAction::Killed,
            Ok(TerminateOutcome::AlreadyDead | TerminateOutcome::IdentityMismatch) => {
                PruneAction::RemovedStale
            }
            Ok(TerminateOutcome::NotGroupLeader) => PruneAction::RemovedWithInvalidMeta,
            Err(error) => {
                tracing::warn!(session_id = %sid, pid = meta.pid, %error, "failed to terminate session during prune");
                PruneAction::RemovedStale
            }
        };
        cleanup_session_dir_at(root, &sid);
        pruned.push(PrunedSession {
            session_id: sid,
            pid: Some(meta.pid),
            action,
        });
    }

    pruned.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    Ok(pruned)
}

pub fn prune_sessions(scope: PruneScope) -> anyhow::Result<Vec<PrunedSession>> {
    prune_sessions_at(&session_root()?, scope)
}

pub fn session_exists_at(root: &Path, session_id: &str) -> bool {
    validate_session_id(session_id).is_ok()
        && fs::symlink_metadata(session_dir_at(root, session_id))
            .is_ok_and(|meta| meta.file_type().is_dir())
}

pub fn session_exists(session_id: &str) -> anyhow::Result<bool> {
    Ok(session_exists_at(&session_root()?, session_id))
}

pub fn kill_session_at(root: &Path, session_id: &str) -> anyhow::Result<u32> {
    validate_session_id(session_id)?;
    anyhow::ensure!(
        session_exists_at(root, session_id),
        "session directory not found"
    );
    let meta_path = session_dir_at(root, session_id).join("meta.json");
    let meta: SessionMeta = serde_json::from_str(&fs::read_to_string(&meta_path)?)?;

    match terminate_process_group(meta.pid, meta.start_ticks, TERMINATE_GRACE)? {
        TerminateOutcome::Terminated => {
            cleanup_session_dir_at(root, session_id);
            Ok(meta.pid)
        }
        TerminateOutcome::AlreadyDead => {
            cleanup_session_dir_at(root, session_id);
            anyhow::bail!("session process {} is no longer running", meta.pid)
        }
        TerminateOutcome::IdentityMismatch => {
            cleanup_session_dir_at(root, session_id);
            anyhow::bail!(
                "session process {} does not match recorded start time",
                meta.pid
            )
        }
        TerminateOutcome::NotGroupLeader => {
            anyhow::bail!(
                "refusing to signal PID {}: not a session process group leader",
                meta.pid
            )
        }
    }
}

pub fn kill_session(session_id: &str) -> anyhow::Result<u32> {
    kill_session_at(&session_root()?, session_id)
}

pub fn force_kill_session_at(root: &Path, session_id: &str) {
    if !session_exists_at(root, session_id) {
        return;
    }
    let meta_path = session_dir_at(root, session_id).join("meta.json");
    if let Ok(content) = fs::read_to_string(&meta_path)
        && let Ok(meta) = serde_json::from_str::<SessionMeta>(&content)
        && checked_pid(meta.pid).is_some()
    {
        let _ = terminate_process_group(meta.pid, meta.start_ticks, TERMINATE_GRACE);
    }
    cleanup_session_dir_at(root, session_id);
}

pub fn force_kill_session(session_id: &str) {
    if let Ok(root) = session_root() {
        force_kill_session_at(&root, session_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    #[test]
    fn session_root_prefers_override_then_runtime_dir_then_state_dir() {
        let resolve = |session: Option<&str>, runtime: Option<&str>| {
            resolve_session_root_from(session.map(OsStr::new), runtime.map(OsStr::new), || {
                Ok(PathBuf::from("/state/cagent"))
            })
        };
        let root = |session, runtime| resolve(session, runtime).expect("session root");

        assert_eq!(root(Some("/own"), Some("/run/u")), Path::new("/own"));
        assert_eq!(
            root(None, Some("/run/u")),
            Path::new("/run/u/cagent/session")
        );
        for runtime in [None, Some(""), Some("relative")] {
            assert_eq!(root(Some(""), runtime), Path::new("/state/cagent/session"));
        }

        let err = resolve(Some("relative/sessions"), None).expect_err("relative path must fail");
        assert!(err.to_string().contains("must be an absolute path"));
    }

    #[test]
    fn rejects_symlink_and_world_writable_session_root() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let target = tmp.path().join("real");
        fs::DirBuilder::new().mode(0o700).create(&target).unwrap();
        let link = tmp.path().join("symlink-root");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let err = create_session_dir_at(&link, "s1").expect_err("symlink root must fail");
        assert!(err.to_string().contains("symlink"));

        let insecure = tmp.path().join("insecure");
        fs::DirBuilder::new().mode(0o777).create(&insecure).unwrap();
        fs::set_permissions(&insecure, fs::Permissions::from_mode(0o777)).unwrap();
        let err = create_session_dir_at(&insecure, "s1").expect_err("0777 root must fail");
        assert!(err.to_string().contains("0700"));
    }

    #[test]
    fn create_and_cleanup_session_dir_isolated() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("sessions");
        let dir = create_session_dir_at(&root, "test-session").expect("create session dir");
        let send_fifo = dir.join("message_send.fifo");
        let output_log = dir.join("output.jsonl");

        assert!(dir.exists());
        assert!(send_fifo.exists());
        assert!(fs::metadata(&send_fifo).unwrap().file_type().is_fifo());
        assert!(fs::metadata(&output_log).unwrap().file_type().is_file());

        cleanup_session_dir_at(&root, "test-session");
        assert!(!dir.exists());
    }

    #[test]
    fn write_meta_records_pid_cwd_and_start_ticks() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("sessions");
        let dir = create_session_dir_at(&root, "test-meta").expect("create session dir");
        let cwd = Path::new("/synthetic/workdir");

        write_meta_at(&root, "test-meta", cwd).expect("write meta");
        let content = fs::read_to_string(dir.join("meta.json")).expect("read meta");
        let parsed: SessionMeta = serde_json::from_str(&content).expect("parse meta");
        assert_eq!(parsed.pid, std::process::id());
        assert_eq!(parsed.cwd, "/synthetic/workdir");
        #[cfg(target_os = "linux")]
        assert!(parsed.start_ticks.is_some());

        let inspection = inspect_session_at(&root, "test-meta")
            .expect("inspect")
            .expect("exists");
        assert_eq!(inspection.status, SessionStatus::Running);
    }

    #[test]
    fn prune_and_kill_do_not_signal_dead_or_mismatched_pids() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("sessions");

        // 1. Dead PID session -> RemovedStale without signaling.
        let dead_dir = create_session_dir_at(&root, "dead").unwrap();
        crate::state_file::write_json(
            &dead_dir.join("meta.json"),
            &SessionMeta {
                pid: 999_999,
                cwd: "/tmp".to_string(),
                start_ticks: Some(1),
            },
        )
        .unwrap();

        let starting_dir = create_session_dir_at(&root, "starting").unwrap();
        assert!(list_sessions_at(&root).unwrap().is_empty());
        assert!(dead_dir.exists(), "listing must not remove directories");

        let pruned = prune_sessions_at(&root, PruneScope::Stale).unwrap();
        assert_eq!(pruned.len(), 1);
        assert_eq!(pruned[0].session_id, "dead");
        assert_eq!(pruned[0].action, PruneAction::RemovedStale);
        assert!(!dead_dir.exists());
        assert!(starting_dir.exists(), "only stale sessions are removed");
        assert_eq!(prune_sessions_at(&root, PruneScope::All).unwrap().len(), 1);
        assert!(!starting_dir.exists());

        // 2. Live child process group with mismatched start_ticks -> NOT killed!
        #[cfg(target_os = "linux")]
        {
            let mut child = Command::new("/bin/sh")
                .args(["-c", "sleep 30"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn()
                .expect("spawn sleep");
            let pid = child.id();
            let actual_ticks = process_start_ticks(pid).expect("ticks");

            let recycled_dir = create_session_dir_at(&root, "recycled").unwrap();
            crate::state_file::write_json(
                &recycled_dir.join("meta.json"),
                &SessionMeta {
                    pid,
                    cwd: "/tmp".to_string(),
                    start_ticks: Some(actual_ticks.wrapping_add(99)),
                },
            )
            .unwrap();

            let inspect = inspect_session_at(&root, "recycled").unwrap().unwrap();
            assert_eq!(inspect.status, SessionStatus::Stale);

            let err = kill_session_at(&root, "recycled").expect_err("must reject mismatched pid");
            assert!(err.to_string().contains("start time"));
            assert!(
                super::super::process::is_pid_alive(pid),
                "recycled PID must remain alive"
            );
            assert!(!recycled_dir.exists());

            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
