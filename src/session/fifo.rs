use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc as std_mpsc;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::sync::broadcast;

use super::store;

pub fn send_prompt_at(root: &Path, session_id: &str, prompt: &str) -> anyhow::Result<()> {
    let dir = store::session_dir_at(root, session_id);
    if !dir.exists() {
        anyhow::bail!("session directory not found: {}", dir.display());
    }

    let fifo_path = store::message_send_fifo_path_at(root, session_id);
    let mut fifo = fs::OpenOptions::new().write(true).open(&fifo_path)?;
    fifo.write_all(prompt.as_bytes())?;
    fifo.write_all(b"\n")?;
    fifo.flush()?;
    Ok(())
}

pub fn send_prompt(session_id: &str, prompt: &str) -> anyhow::Result<()> {
    send_prompt_at(&store::session_root()?, session_id, prompt)
}

pub async fn attach_session_at(root: &Path, session_id: &str) -> anyhow::Result<()> {
    let dir = store::session_dir_at(root, session_id);
    if !dir.exists() {
        anyhow::bail!("session directory not found: {}", dir.display());
    }

    let fifo_path = store::message_send_fifo_path_at(root, session_id);
    let recv_fifo_path = store::message_receive_fifo_path_at(root, session_id);

    std::thread::spawn(move || {
        let mut stdin = std::io::stdin();
        let mut fifo = match fs::OpenOptions::new().write(true).open(&fifo_path) {
            Ok(f) => f,
            Err(e) => {
                tracing::error!("failed to open FIFO for writing: {e}");
                return;
            }
        };
        let mut buf = [0u8; 4096];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if fifo.write_all(&buf[..n]).is_err() {
                        break;
                    }
                    let _ = fifo.flush();
                }
            }
        }
    });

    let stream = tokio::fs::OpenOptions::new()
        .read(true)
        .write(true)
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

pub fn start_pty_fifo_reader(fifo_path: &Path, input_tx: std_mpsc::Sender<Vec<u8>>) {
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
            && let Err(e) = store::nix_mkfifo(&fifo_path)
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
