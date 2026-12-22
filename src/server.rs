use std::env;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;

use crate::session::process::is_pid_alive;

#[derive(Serialize, Deserialize)]
struct SpawnRequest {
    argv: Vec<String>,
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
}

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

pub(crate) fn server_state_dir() -> anyhow::Result<PathBuf> {
    let base = resolve_base_state_dir(
        env::var_os("XDG_STATE_HOME").as_deref(),
        dirs::state_dir(),
        env::var_os("HOME").as_deref(),
    )?;
    Ok(base.join("cagent"))
}

pub fn server_pid_path_at(state_dir: &Path) -> PathBuf {
    state_dir.join("server-pid")
}

fn server_addr() -> &'static str {
    "127.0.0.1:45931"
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
    let dir = server_state_dir().ok()?;
    running_server_pid_at(&dir)
}

pub fn spawn_via_server(argv: Vec<String>) -> anyhow::Result<u32> {
    if running_server_pid().is_none() {
        anyhow::bail!("server is not running. start it with `cagent server start-server`");
    }
    tracing::debug!("requesting worker spawn");
    std::thread::spawn(move || {
        let req = SpawnRequest { argv };
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(3))
            .build()?;
        let resp: SpawnResponse = client
            .post(format!("http://{}/spawn", server_addr()))
            .json(&req)
            .send()?
            .json()?;
        if resp.ok {
            tracing::info!("spawned pid={:?}", resp.pid);
            resp.pid
                .ok_or_else(|| anyhow::anyhow!("server returned no pid"))
        } else {
            tracing::error!("spawn failed: {:?}", resp.error);
            anyhow::bail!(
                resp.error
                    .unwrap_or_else(|| "server request failed".to_string())
            )
        }
    })
    .join()
    .map_err(|_| anyhow::anyhow!("spawn_via_server thread panicked"))?
}

async fn health() -> &'static str {
    "ok"
}

async fn spawn_handler(
    State(state): State<AppState>,
    Json(req): Json<SpawnRequest>,
) -> (StatusCode, Json<SpawnResponse>) {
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
                        error: Some("spawned process has no PID".to_string()),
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

pub async fn run_server() -> anyhow::Result<()> {
    let state_dir = server_state_dir()?;
    let mut pid_guard = ServerPidGuard::acquire_at(&state_dir)?;

    let pid_path = server_pid_path_at(&state_dir);
    let exe_path = env::current_exe()?;
    let app = Router::new()
        .route("/health", get(health))
        .route("/spawn", post(spawn_handler))
        .with_state(AppState {
            exe_path: Arc::new(exe_path),
        });

    let listener = TcpListener::bind(server_addr()).await?;
    pid_guard.write_current_pid()?;

    tracing::info!("server started pid={}", std::process::id());
    tracing::info!("pid file: {}", pid_path.display());
    tracing::info!("listen: http://{}", server_addr());

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut telegram_task = tokio::spawn(async { crate::telegram::bot::start().await });
    let mut api_task = tokio::spawn(async move { axum::serve(listener, app).await });

    tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            tracing::info!("received SIGINT; shutting down server");
            telegram_task.abort();
            api_task.abort();
        }
        _ = sigterm.recv() => {
            tracing::info!("received SIGTERM; shutting down server");
            telegram_task.abort();
            api_task.abort();
        }
        res = &mut api_task => {
            telegram_task.abort();
            match res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => anyhow::bail!("api server failed: {e}"),
                Err(e) => anyhow::bail!("api task join error: {e}"),
            }
        }
        res = &mut telegram_task => {
            api_task.abort();
            match res {
                Ok(Ok(())) => anyhow::bail!("telegram bot stopped unexpectedly"),
                Ok(Err(e)) => anyhow::bail!("telegram bot failed: {e}"),
                Err(e) => anyhow::bail!("telegram task join error: {e}"),
            }
        }
    }

    drop(pid_guard);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn health_returns_ok() {
        assert_eq!(health().await, "ok");
    }

    #[tokio::test]
    async fn spawn_handler_rejects_empty_and_non_run_session_argv() {
        let state = AppState {
            exe_path: Arc::new(PathBuf::from("/bin/true")),
        };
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
            let (status, Json(resp)) =
                spawn_handler(State(state.clone()), Json(SpawnRequest { argv })).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(!resp.ok);
            assert!(resp.pid.is_none());
        }
    }

    #[tokio::test]
    async fn spawn_handler_spawns_and_reaps_short_lived_worker() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = AppState {
            exe_path: Arc::new(PathBuf::from("/bin/sh")),
        };
        // `/bin/sh session ...` fails immediately when `session` does not exist and exits,
        // exercising both valid `session run-session` argv acceptance and async child reaping.
        let (status, Json(resp)) = spawn_handler(
            State(state),
            Json(SpawnRequest {
                argv: vec![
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
                ],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(resp.ok);
        let pid = resp.pid.expect("spawned pid");

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && is_pid_alive(pid) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !is_pid_alive(pid),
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
        fs::write(&script, "#!/bin/sh\npwd > ./spawned-cwd.txt\n").unwrap();
        fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();

        let state = AppState {
            exe_path: Arc::new(script),
        };
        for (sid, dir) in [("sess-a", &dir_a), ("sess-b", &dir_b)] {
            let (status, Json(resp)) = spawn_handler(
                State(state.clone()),
                Json(SpawnRequest {
                    argv: vec![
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
                    ],
                }),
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

    #[test]
    fn state_dir_resolution_does_not_fall_back_to_tmp() {
        let err = resolve_base_state_dir(None, None, None).expect_err("must reject missing dirs");
        assert!(err.to_string().contains("XDG_STATE_HOME"));

        let err_rel = resolve_base_state_dir(Some(OsStr::new("rel/state")), None, None)
            .expect_err("must reject relative XDG_STATE_HOME");
        assert!(err_rel.to_string().contains("absolute path"));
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
