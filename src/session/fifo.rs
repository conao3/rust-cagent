use std::fmt;
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::mpsc as std_mpsc;

use serde::{Deserialize, Serialize};
use tokio::io::AsyncBufReadExt;
use tokio::task::AbortHandle;

use super::store;

const WRITE_POLL_TIMEOUT_MS: libc::c_int = 5_000;

#[derive(Debug, Serialize, Deserialize)]
struct PromptFrame {
    prompt: String,
}

#[derive(Debug)]
pub enum SendPromptError {
    TargetNotRunning(String),
    Other(anyhow::Error),
}

impl fmt::Display for SendPromptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TargetNotRunning(msg) => f.write_str(msg),
            Self::Other(err) => write!(f, "{err:#}"),
        }
    }
}

impl std::error::Error for SendPromptError {}

pub struct FifoBroadcastHandle {
    abort: AbortHandle,
}

impl Drop for FifoBroadcastHandle {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

pub fn encode_prompt_frame(prompt: &str) -> anyhow::Result<Vec<u8>> {
    let mut encoded = serde_json::to_vec(&PromptFrame {
        prompt: prompt.to_string(),
    })?;
    encoded.push(b'\n');
    Ok(encoded)
}

pub fn decode_prompt_frame(raw_line: &str) -> Option<String> {
    let trimmed = raw_line.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return None;
    }
    match serde_json::from_str::<PromptFrame>(trimmed) {
        Ok(frame) => (!frame.prompt.is_empty()).then_some(frame.prompt),
        Err(_) => Some(trimmed.to_string()),
    }
}

pub fn encode_bracketed_paste(prompt: &str) -> Vec<u8> {
    let sanitized = prompt.replace("\x1b[201~", "");
    let mut out = Vec::with_capacity(sanitized.len() + 12);
    out.extend_from_slice(b"\x1b[200~");
    out.extend_from_slice(sanitized.as_bytes());
    out.extend_from_slice(b"\x1b[201~");
    out
}

fn poll_fd_writable(fd: libc::c_int, timeout_ms: libc::c_int) -> Result<(), SendPromptError> {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLOUT,
        revents: 0,
    };
    loop {
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc > 0 {
            if (pfd.revents & (libc::POLLERR | libc::POLLHUP)) != 0
                && (pfd.revents & libc::POLLOUT) == 0
            {
                return Err(SendPromptError::TargetNotRunning(
                    "session worker closed input FIFO".to_string(),
                ));
            }
            return Ok(());
        }
        if rc == 0 {
            return Err(SendPromptError::Other(anyhow::anyhow!(
                "timed out writing prompt to session input FIFO"
            )));
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == ErrorKind::Interrupted {
            continue;
        }
        return Err(SendPromptError::Other(err.into()));
    }
}

pub fn write_prompt_to_fifo(fifo_path: &Path, prompt: &str) -> Result<(), SendPromptError> {
    let payload = encode_prompt_frame(prompt).map_err(SendPromptError::Other)?;
    let mut fifo = match fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(fifo_path)
    {
        Ok(file) => file,
        Err(err)
            if err.raw_os_error() == Some(libc::ENXIO) || err.kind() == ErrorKind::NotFound =>
        {
            return Err(SendPromptError::TargetNotRunning(format!(
                "session is not running (no active reader on {})",
                fifo_path.display()
            )));
        }
        Err(err) => return Err(SendPromptError::Other(err.into())),
    };

    let fd = fifo.as_raw_fd();
    let mut remaining = payload.as_slice();
    while !remaining.is_empty() {
        match fifo.write(remaining) {
            Ok(0) => {
                return Err(SendPromptError::TargetNotRunning(
                    "session input FIFO closed during write".to_string(),
                ));
            }
            Ok(written) => remaining = &remaining[written..],
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == ErrorKind::BrokenPipe => {
                return Err(SendPromptError::TargetNotRunning(
                    "session worker closed input FIFO".to_string(),
                ));
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                poll_fd_writable(fd, WRITE_POLL_TIMEOUT_MS)?;
            }
            Err(err) => return Err(SendPromptError::Other(err.into())),
        }
    }
    Ok(())
}

pub fn send_prompt_at(root: &Path, session_id: &str, prompt: &str) -> Result<(), SendPromptError> {
    let dir = store::session_dir_at(root, session_id);
    if !dir.exists() {
        return Err(SendPromptError::TargetNotRunning(format!(
            "session directory not found: {}",
            dir.display()
        )));
    }
    let fifo_path = store::message_send_fifo_path_at(root, session_id);
    write_prompt_to_fifo(&fifo_path, prompt)
}

pub fn send_prompt(session_id: &str, prompt: &str) -> Result<(), SendPromptError> {
    let root = store::session_root().map_err(SendPromptError::Other)?;
    send_prompt_at(&root, session_id, prompt)
}

pub async fn attach_session_at(root: &Path, session_id: &str) -> anyhow::Result<()> {
    let dir = store::session_dir_at(root, session_id);
    if !dir.exists() {
        anyhow::bail!("session directory not found: {}", dir.display());
    }

    let fifo_path = store::message_send_fifo_path_at(root, session_id);
    let recv_fifo_path = store::message_receive_fifo_path_at(root, session_id);

    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut reader = BufReader::new(stdin);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Err(err) = write_prompt_to_fifo(&fifo_path, trimmed) {
                        tracing::error!("failed to forward prompt to session FIFO: {err}");
                        break;
                    }
                }
            }
        }
    });

    // Open `message_receive.fifo` read-only so worker exit delivers EOF instead of hanging.
    let stream = tokio::fs::OpenOptions::new()
        .read(true)
        .open(&recv_fifo_path)
        .await?;
    let reader = tokio::io::BufReader::new(stream);
    let mut lines = reader.lines();

    while let Some(line) = lines.next_line().await? {
        println!("{line}");
    }

    Ok(())
}

pub async fn attach_session(session_id: &str) -> anyhow::Result<()> {
    attach_session_at(&store::session_root()?, session_id).await
}

fn open_blocking_prompt_fifo_reader(fifo_path: &Path) -> std::io::Result<BufReader<fs::File>> {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(fifo_path)?;

    let fd = file.as_raw_fd();
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK);
        }
    }
    Ok(BufReader::new(file))
}

pub fn start_prompt_fifo_reader(
    fifo_path: &Path,
    prompt_tx: tokio::sync::mpsc::UnboundedSender<String>,
) {
    let fifo_path = fifo_path.to_path_buf();
    std::thread::spawn(move || {
        let mut reader = match open_blocking_prompt_fifo_reader(&fifo_path) {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("failed to open prompt FIFO {}: {e}", fifo_path.display());
                return;
            }
        };

        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) => break,
                Ok(_) => {
                    let raw = String::from_utf8_lossy(&buf);
                    if let Some(prompt) = decode_prompt_frame(&raw)
                        && prompt_tx.send(prompt).is_err()
                    {
                        break;
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });
}

pub fn start_pty_fifo_reader(fifo_path: &Path, input_tx: std_mpsc::Sender<Vec<u8>>) {
    let fifo_path = fifo_path.to_path_buf();
    std::thread::spawn(move || {
        let mut reader = match open_blocking_prompt_fifo_reader(&fifo_path) {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("failed to open prompt FIFO {}: {e}", fifo_path.display());
                return;
            }
        };

        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) => break,
                Ok(_) => {
                    let raw = String::from_utf8_lossy(&buf);
                    let Some(prompt) = decode_prompt_frame(&raw) else {
                        continue;
                    };
                    if input_tx.send(encode_bracketed_paste(&prompt)).is_err() {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    if input_tx.send(vec![b'\r']).is_err() {
                        break;
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });
}

pub fn start_fifo_broadcast(
    fifo_path: PathBuf,
    mut session_rx: tokio::sync::mpsc::UnboundedReceiver<String>,
) -> FifoBroadcastHandle {
    let task = tokio::spawn(async move {
        if !fifo_path.exists()
            && let Err(e) = store::nix_mkfifo(&fifo_path)
        {
            tracing::error!("failed to create message receive fifo: {e}");
            return;
        }

        // Open `O_RDWR | O_NONBLOCK` so:
        // 1. Opening succeeds immediately even before a subscriber connects.
        // 2. Writes never block the session worker if no subscriber drains the pipe buffer.
        // 3. When this task finishes or is aborted on worker shutdown, the sole writer fd
        //    closes and read-only subscribers immediately observe EOF.
        let mut fifo = match fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo_path)
        {
            Ok(f) => f,
            Err(e) => {
                tracing::error!("failed to open message receive fifo: {e}");
                return;
            }
        };

        while let Some(msg) = session_rx.recv().await {
            let mut line = msg;
            line.push('\n');
            match fifo.write(line.as_bytes()) {
                Ok(n) if n == line.len() => {}
                Ok(n) => {
                    tracing::warn!(
                        written = n,
                        total = line.len(),
                        "partial write to message_receive.fifo (pipe buffer nearly full)"
                    );
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    tracing::warn!(
                        "message_receive.fifo buffer is full (no active reader); dropping output event"
                    );
                }
                Err(e) => {
                    tracing::warn!("failed to write message receive fifo: {e}");
                }
            }
        }
    });

    FifoBroadcastHandle {
        abort: task.abort_handle(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn send_prompt_without_reader_fails_immediately_with_target_not_running() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("sessions");
        store::create_session_dir_at(&root, "no-reader").expect("create session dir");

        let err = send_prompt_at(&root, "no-reader", "hello").expect_err("must fail immediately");
        assert!(
            matches!(err, SendPromptError::TargetNotRunning(_)),
            "expected TargetNotRunning, got {err:?}"
        );
    }

    #[tokio::test]
    async fn large_multiline_and_consecutive_prompts_preserve_boundaries() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("sessions");
        store::create_session_dir_at(&root, "framed").expect("create session dir");
        let send_fifo = store::message_send_fifo_path_at(&root, "framed");

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        start_prompt_fifo_reader(&send_fifo, tx);

        // Give the reader thread a moment to open the FIFO.
        for _ in 0..50 {
            if write_prompt_to_fifo(&send_fifo, "warmup").is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap(),
            "warmup"
        );

        let large_multiline = format!(
            "line-1\n{}\nline-3-with-\"quotes\"\nend",
            "x".repeat(12_000)
        );
        send_prompt_at(&root, "framed", &large_multiline).expect("send large multiline");
        send_prompt_at(&root, "framed", "second-prompt").expect("send second");

        let first = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let second = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first, large_multiline);
        assert_eq!(second, "second-prompt");
    }

    #[test]
    fn pty_reader_wraps_multiline_prompt_in_bracketed_paste_and_submits_cr() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("sessions");
        store::create_session_dir_at(&root, "pty-paste").expect("create session dir");
        let send_fifo = store::message_send_fifo_path_at(&root, "pty-paste");

        let (tx, rx) = std_mpsc::channel();
        start_pty_fifo_reader(&send_fifo, tx);

        for _ in 0..50 {
            if send_prompt_at(&root, "pty-paste", "first\nsecond\x1b[201~spoof").is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        let pasted = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("pasted payload");
        let enter = rx.recv_timeout(Duration::from_secs(2)).expect("enter key");
        assert_eq!(pasted, b"\x1b[200~first\nsecondspoof\x1b[201~");
        assert_eq!(enter, b"\r");
    }

    #[tokio::test]
    async fn broadcast_never_blocks_without_reader_and_delivers_eof_on_drop() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("sessions");
        store::create_session_dir_at(&root, "bcast").expect("create session dir");
        let recv_fifo = store::message_receive_fifo_path_at(&root, "bcast");

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let handle = start_fifo_broadcast(recv_fifo.clone(), rx);

        // Wait briefly for broadcast task to open the FIFO.
        tokio::time::sleep(Duration::from_millis(30)).await;

        // Send > 256 KiB with zero readers; broadcast task must not stall.
        let chunk = "a".repeat(4096);
        for _ in 0..80 {
            tx.send(chunk.clone()).unwrap();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Now connect a read-only subscriber, drain buffered lines, and drop the handle to verify EOF.
        let file = tokio::fs::OpenOptions::new()
            .read(true)
            .open(&recv_fifo)
            .await
            .expect("open read-only");
        let mut lines = tokio::io::BufReader::new(file).lines();

        drop(tx);
        drop(handle);

        tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(_line) = lines.next_line().await.expect("read line") {}
        })
        .await
        .expect("subscriber must observe EOF when broadcast handle drops");
    }
}
