use std::env;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tokio::net::{UnixListener, UnixStream};

use crate::config::AgentDefaults;
use crate::session::process::is_pid_alive;
use crate::session::store::session_root;
use crate::state_dir::cagent_state_dir;

#[derive(Serialize, Deserialize)]
struct SpawnRequest {
    argv: Vec<String>,
    /// Session root the client created the session in. The worker uses the server's root, so a
    /// mismatch is rejected instead of starting a worker the client cannot see.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_root: Option<PathBuf>,
}

#[derive(Serialize, Deserialize)]
struct SpawnResponse {
    ok: bool,
    pid: Option<u32>,
    error: Option<String>,
}

#[derive(Clone)]
struct AppState {
    exe_path: Arc<PathBuf>,
    session_root: Arc<PathBuf>,
}

pub fn server_pid_path_at(state_dir: &Path) -> PathBuf {
    state_dir.join("server-pid")
}

pub fn server_socket_path_at(state_dir: &Path) -> PathBuf {
    state_dir.join("server.sock")
}

/// Listener that serves only processes of the current user, whatever the permissions of the
/// directories above the socket are.
struct OwnerListener {
    listener: UnixListener,
    path: PathBuf,
}

impl OwnerListener {
    /// Binds the socket. The caller must hold the server lock, which makes an existing socket a
    /// leftover of a server that did not shut down cleanly.
    fn bind(path: &Path) -> anyhow::Result<Self> {
        match fs::symlink_metadata(path) {
            Ok(meta) => {
                anyhow::ensure!(
                    meta.file_type().is_socket(),
                    "refusing to replace {}: not a socket",
                    path.display()
                );
                fs::remove_file(path)?;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let listener = UnixListener::bind(path)
            .map_err(|error| anyhow::anyhow!("failed to bind {}: {error}", path.display()))?;
        let this = Self {
            listener,
            path: path.to_path_buf(),
        };
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        Ok(this)
    }
}

impl Drop for OwnerListener {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

impl axum::serve::Listener for OwnerListener {
    type Io = UnixStream;
    type Addr = ();

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let euid = unsafe { libc::geteuid() };
        loop {
            match self.listener.accept().await {
                Ok((stream, _)) => match stream.peer_cred() {
                    Ok(peer) if peer.uid() == euid => return (stream, ()),
                    Ok(peer) => {
                        tracing::warn!(uid = peer.uid(), "rejected connection from another user");
                    }
                    Err(error) => tracing::warn!("could not identify connection: {error}"),
                },
                Err(error) => {
                    tracing::warn!("failed to accept connection: {error}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        Ok(())
    }
}

fn ensure_state_dir(state_dir: &Path) -> anyhow::Result<()> {
    if fs::symlink_metadata(state_dir).is_err() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(state_dir)?;
    }
    let meta = fs::symlink_metadata(state_dir)?;
    anyhow::ensure!(
        !meta.file_type().is_symlink() && meta.file_type().is_dir(),
        "state path is not a directory: {}",
        state_dir.display()
    );
    let euid = unsafe { libc::geteuid() };
    anyhow::ensure!(
        meta.uid() == euid,
        "state directory {} is not owned by current user",
        state_dir.display()
    );
    Ok(())
}

struct ServerPidGuard {
    file: File,
    pid_path: PathBuf,
    written: bool,
}

impl ServerPidGuard {
    fn acquire_at(state_dir: &Path) -> anyhow::Result<Self> {
        ensure_state_dir(state_dir)?;
        let pid_path = server_pid_path_at(state_dir);

        for _ in 0..2 {
            let mut file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(&pid_path)?;

            let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if ret != 0 {
                let err = std::io::Error::last_os_error();
                if matches!(
                    err.raw_os_error(),
                    Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN
                ) {
                    let mut existing = String::new();
                    let _ = file.read_to_string(&mut existing);
                    if let Ok(pid) = existing.trim().parse::<u32>() {
                        anyhow::bail!("server already running: pid={pid}");
                    }
                    anyhow::bail!("server already running");
                }
                return Err(err.into());
            }

            if let Ok(path_meta) = fs::symlink_metadata(&pid_path)
                && let Ok(fd_meta) = file.metadata()
                && path_meta.ino() == fd_meta.ino()
            {
                return Ok(Self {
                    file,
                    pid_path,
                    written: false,
                });
            }
        }

        anyhow::bail!("could not acquire stable lock on {}", pid_path.display())
    }

    fn write_current_pid(&mut self) -> anyhow::Result<()> {
        self.file.set_len(0)?;
        self.file.seek(SeekFrom::Start(0))?;
        writeln!(self.file, "{}", std::process::id())?;
        self.file.sync_all()?;
        self.written = true;
        Ok(())
    }
}

impl Drop for ServerPidGuard {
    fn drop(&mut self) {
        if self.written {
            let _ = fs::remove_file(&self.pid_path);
        }
    }
}

pub fn running_server_pid_at(state_dir: &Path) -> Option<u32> {
    let pid_path = server_pid_path_at(state_dir);
    let mut file = fs::OpenOptions::new().read(true).open(&pid_path).ok()?;
    let fd = file.as_raw_fd();
    let ret = unsafe { libc::flock(fd, libc::LOCK_SH | libc::LOCK_NB) };
    if ret == 0 {
        unsafe {
            libc::flock(fd, libc::LOCK_UN);
        }
        return None;
    }
    let err = std::io::Error::last_os_error();
    if !matches!(
        err.raw_os_error(),
        Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN
    ) {
        return None;
    }

    let mut content = String::new();
    file.read_to_string(&mut content).ok()?;
    let pid = content.trim().parse::<u32>().ok()?;
    if is_pid_alive(pid) { Some(pid) } else { None }
}

pub fn running_server_pid() -> Option<u32> {
    let dir = cagent_state_dir().ok()?;
    running_server_pid_at(&dir)
}

const SPAWNED_WITHOUT_PID: &str = "spawned process has no PID";

pub enum SpawnError {
    Failed(anyhow::Error),
    Uncertain(anyhow::Error),
}

pub fn spawn_via_server(root: &Path, argv: Vec<String>) -> Result<u32, SpawnError> {
    let state = cagent_state_dir().map_err(SpawnError::Failed)?;
    if running_server_pid_at(&state).is_none() {
        return Err(SpawnError::Failed(anyhow::anyhow!(
            "server is not running. start it with `cagent server start-server`"
        )));
    }
    request_spawn(
        root,
        argv,
        server_socket_path_at(&state),
        Duration::from_secs(3),
    )
}

pub(crate) fn request_spawn(
    root: &Path,
    argv: Vec<String>,
    socket_path: PathBuf,
    timeout: Duration,
) -> Result<u32, SpawnError> {
    use SpawnError::{Failed, Uncertain};

    tracing::debug!("requesting worker spawn");
    let req = SpawnRequest {
        argv,
        session_root: Some(root.to_owned()),
    };
    std::thread::spawn(move || {
        let client = reqwest::blocking::Client::builder()
            .unix_socket(socket_path)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .build()
            .map_err(|e| Failed(e.into()))?;
        let request = client
            .post("http://localhost/spawn")
            .json(&req)
            .build()
            .map_err(|e| Failed(e.into()))?;
        // Once sent, a lost response cannot rule out a running worker.
        let resp: SpawnResponse = client
            .execute(request)
            .map_err(|e| {
                if e.is_connect() && !e.is_timeout() {
                    Failed(e.into())
                } else {
                    Uncertain(e.into())
                }
            })?
            .json()
            .map_err(|e| Uncertain(e.into()))?;
        match (resp.ok, resp.pid, resp.error) {
            (true, Some(pid), None) => {
                tracing::info!("spawned pid={pid}");
                Ok(pid)
            }
            (false, None, Some(reason)) if reason == SPAWNED_WITHOUT_PID => {
                Err(Uncertain(anyhow::Error::msg(reason)))
            }
            (false, None, Some(reason)) => Err(Failed(anyhow::Error::msg(reason))),
            _ => Err(Uncertain(anyhow::anyhow!("invalid spawn response"))),
        }
    })
    .join()
    .map_err(|_| Uncertain(anyhow::anyhow!("spawn_via_server thread panicked")))?
}

async fn health() -> &'static str {
    "ok"
}

async fn spawn_handler(
    State(state): State<AppState>,
    Json(req): Json<SpawnRequest>,
) -> (StatusCode, Json<SpawnResponse>) {
    if let Some(requested) = &req.session_root
        && *requested != *state.session_root
    {
        return (
            StatusCode::CONFLICT,
            Json(SpawnResponse {
                ok: false,
                pid: None,
                error: Some(format!(
                    "session root mismatch: the server uses {} but the client uses {}; \
                     set the same CAGENT_SESSION_DIR for both",
                    state.session_root.display(),
                    requested.display()
                )),
            }),
        );
    }
    let spawn_cwd = match crate::cli::validate_spawn_argv(&req.argv) {
        Ok(cwd) => cwd,
        Err(reason) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(SpawnResponse {
                    ok: false,
                    pid: None,
                    error: Some(reason),
                }),
            );
        }
    };

    tracing::debug!("handling worker spawn request");
    let mut cmd = tokio::process::Command::new(&*state.exe_path);
    cmd.args(&req.argv)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    if let Some(ref cwd) = spawn_cwd {
        cmd.current_dir(cwd);
    }

    match cmd.spawn() {
        Ok(mut child) => {
            let Some(pid) = child.id() else {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(SpawnResponse {
                        ok: false,
                        pid: None,
                        error: Some(SPAWNED_WITHOUT_PID.to_string()),
                    }),
                );
            };
            tracing::info!("spawn_handler: spawned pid={pid}");
            tokio::spawn(async move {
                match child.wait().await {
                    Ok(status) => tracing::info!(pid, ?status, "session worker exited"),
                    Err(error) => tracing::warn!(pid, %error, "failed waiting on session worker"),
                }
            });
            (
                StatusCode::OK,
                Json(SpawnResponse {
                    ok: true,
                    pid: Some(pid),
                    error: None,
                }),
            )
        }
        Err(e) => {
            tracing::error!("spawn_handler: failed: {e}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(SpawnResponse {
                    ok: false,
                    pid: None,
                    error: Some(e.to_string()),
                }),
            )
        }
    }
}

fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/spawn", post(spawn_handler))
        .with_state(state)
}

async fn run_telegram(
    config: Option<crate::config::TelegramConfig>,
    agents: AgentDefaults,
) -> anyhow::Result<()> {
    match config {
        Some(config) => {
            crate::telegram::bot::start(config, agents).await?;
            anyhow::bail!("stopped unexpectedly")
        }
        None => {
            tracing::info!("telegram bot disabled: no [telegram] table in config.toml");
            std::future::pending().await
        }
    }
}

pub async fn run_server() -> anyhow::Result<()> {
    let config = crate::config::load()?;
    let session_root = session_root()?;
    let state_dir = cagent_state_dir()?;
    let mut pid_guard = ServerPidGuard::acquire_at(&state_dir)?;

    let app = router(AppState {
        exe_path: Arc::new(env::current_exe()?),
        session_root: Arc::new(session_root.clone()),
    });
    let socket_path = server_socket_path_at(&state_dir);
    let listener = OwnerListener::bind(&socket_path)?;
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    pid_guard.write_current_pid()?;

    tracing::info!("server started pid={}", std::process::id());
    tracing::info!("pid file: {}", server_pid_path_at(&state_dir).display());
    tracing::info!("listen: unix:{}", socket_path.display());
    tracing::info!("session root: {}", session_root.display());

    let result = tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            tracing::info!("received SIGINT; shutting down server");
            Ok(())
        }
        _ = sigterm.recv() => {
            tracing::info!("received SIGTERM; shutting down server");
            Ok(())
        }
        result = async { axum::serve(listener, app).await } => {
            result.map_err(|e| anyhow::anyhow!("api server failed: {e}"))
        }
        result = run_telegram(config.telegram, config.agents.clone()) => {
            result.map_err(|e| anyhow::anyhow!("telegram bot failed: {e}"))
        }
        result = crate::cron::scheduler::run(config.agents, config.quota_gate) => {
            result.map_err(|e| anyhow::anyhow!("cron scheduler failed: {e}"))
        }
    };

    drop(pid_guard);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::write_executable;
    use std::time::Instant;

    fn state(exe_path: impl Into<PathBuf>) -> AppState {
        AppState {
            exe_path: Arc::new(exe_path.into()),
            session_root: Arc::new(PathBuf::from("/sessions")),
        }
    }

    fn request(argv: Vec<String>) -> Json<SpawnRequest> {
        Json(SpawnRequest {
            argv,
            session_root: None,
        })
    }

    #[tokio::test]
    async fn health_returns_ok() {
        assert_eq!(health().await, "ok");
    }

    #[tokio::test]
    async fn spawn_handler_rejects_empty_and_non_run_session_argv() {
        let state = state("/bin/true");
        let invalid_cases = vec![
            vec![],
            vec!["-c".to_string(), "true".to_string()],
            vec!["session".to_string(), "prune-sessions".to_string()],
            vec!["server".to_string(), "start-server".to_string()],
            vec![
                "session".to_string(),
                "run-session".to_string(),
                "--help".to_string(),
            ],
            vec![
                "session".to_string(),
                "run-session".to_string(),
                "--agent".to_string(),
                "codex".to_string(),
                "--session-id".to_string(),
                "../escape".to_string(),
            ],
        ];

        for argv in invalid_cases {
            let (status, Json(resp)) = spawn_handler(State(state.clone()), request(argv)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(!resp.ok);
            assert!(resp.pid.is_none());
        }
    }

    #[tokio::test]
    async fn spawn_handler_spawns_and_reaps_short_lived_worker() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = state("/bin/sh");
        // `/bin/sh session ...` fails immediately when `session` does not exist and exits,
        // exercising both valid `session run-session` argv acceptance and async child reaping.
        let (status, Json(resp)) = spawn_handler(
            State(state),
            request(vec![
                "session".to_string(),
                "run-session".to_string(),
                "--agent".to_string(),
                "codex".to_string(),
                "--session-id".to_string(),
                "abcd1234".to_string(),
                "--agent-command".to_string(),
                "codex".to_string(),
                "--cwd".to_string(),
                tmp.path().to_string_lossy().into_owned(),
            ]),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(resp.ok);
        let pid = resp.pid.expect("spawned pid");

        let deadline = Instant::now() + Duration::from_secs(2);
        // Linux still exposes a zombie in /proc until its parent reaps it.
        #[cfg(target_os = "linux")]
        let present = || {
            std::path::Path::new(&format!("/proc/{pid}"))
                .try_exists()
                .unwrap()
        };
        #[cfg(not(target_os = "linux"))]
        let present = || is_pid_alive(pid);
        while Instant::now() < deadline && present() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !present(),
            "spawned child must be reaped without leaving a zombie"
        );
    }

    #[tokio::test]
    async fn spawn_handler_launches_workers_in_distinct_cwds() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir_a = tmp.path().join("workspace-a");
        let dir_b = tmp.path().join("workspace-b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();

        let script = tmp.path().join("fake-cagent.sh");
        write_executable(&script, "#!/bin/sh\npwd > ./spawned-cwd.txt\n");

        let state = state(script);
        for (sid, dir) in [("sess-a", &dir_a), ("sess-b", &dir_b)] {
            let (status, Json(resp)) = spawn_handler(
                State(state.clone()),
                request(vec![
                    "session".to_string(),
                    "run-session".to_string(),
                    "--agent".to_string(),
                    "codex".to_string(),
                    "--session-id".to_string(),
                    sid.to_string(),
                    "--agent-command".to_string(),
                    "codex".to_string(),
                    "--cwd".to_string(),
                    dir.to_string_lossy().into_owned(),
                ]),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let pid = resp.pid.expect("pid");
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline && is_pid_alive(pid) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let recorded = fs::read_to_string(dir.join("spawned-cwd.txt"))
                .expect("recorded cwd")
                .trim()
                .to_string();
            assert_eq!(
                fs::canonicalize(&recorded).unwrap(),
                fs::canonicalize(dir).unwrap()
            );
        }
    }

    #[tokio::test]
    async fn spawn_handler_rejects_a_different_session_root() {
        let (status, Json(resp)) = spawn_handler(
            State(state("/bin/true")),
            Json(SpawnRequest {
                argv: vec!["session".to_string(), "run-session".to_string()],
                session_root: Some(PathBuf::from("/elsewhere")),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(resp.error.unwrap().contains("CAGENT_SESSION_DIR"));
    }

    #[tokio::test]
    async fn listener_replaces_only_stale_sockets_and_is_private() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = server_socket_path_at(tmp.path());

        fs::write(&path, "data").unwrap();
        assert!(OwnerListener::bind(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"data");
        fs::remove_file(&path).unwrap();

        // A std listener leaves its socket file behind, like a killed server does.
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        assert!(path.exists());
        let listener = OwnerListener::bind(&path).expect("replace stale socket");
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        drop(listener);
        assert!(!path.exists());
    }

    #[test]
    fn pid_guard_ignores_stale_unlocked_pid_file_and_cleans_up_on_drop() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state_dir = tmp.path().join("cagent");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&state_dir)
            .unwrap();
        let pid_path = server_pid_path_at(&state_dir);

        // Write a live PID without holding flock (simulating PID reuse after unclean crash).
        fs::write(&pid_path, format!("{}\n", std::process::id())).unwrap();
        assert_eq!(running_server_pid_at(&state_dir), None);

        let mut guard = ServerPidGuard::acquire_at(&state_dir).expect("acquire over stale pid");
        guard.write_current_pid().expect("write pid");
        assert_eq!(running_server_pid_at(&state_dir), Some(std::process::id()));

        let second = ServerPidGuard::acquire_at(&state_dir);
        assert!(second.is_err(), "second lock acquisition must fail");

        drop(guard);
        assert!(!pid_path.exists(), "pid file must be removed on drop");
        assert_eq!(running_server_pid_at(&state_dir), None);
    }
}
