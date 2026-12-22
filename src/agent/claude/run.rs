use std::path::Path;

use crate::session::{fifo, store};

use super::{pty, session};

pub async fn run_server(
    session_id: &str,
    claude_command: &str,
    claude_config_dir: Option<&str>,
    initial_prompt: Option<&str>,
    cwd: &Path,
) -> anyhow::Result<()> {
    let send_fifo_path = store::message_send_fifo_path(session_id)?;
    let receive_fifo_path = store::message_receive_fifo_path(session_id)?;

    store::write_meta(session_id, cwd)?;

    // Initialize directory watching and snapshot pre-existing `.jsonl` files BEFORE spawning
    // Claude so fast startup output cannot race ahead of watcher registration.
    let prepared_watch =
        session::PreparedSessionWatch::new(cwd, claude_command, claude_config_dir.map(Path::new))?;

    let handle = pty::spawn_claude(cwd, claude_command, claude_config_dir, initial_prompt)?;

    fifo::start_pty_fifo_reader(&send_fifo_path, handle.input_tx.clone());

    drop(handle.output_rx);

    let (session_tx, session_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::task::spawn_blocking(move || {
        if let Err(e) = prepared_watch.run(session_tx) {
            tracing::error!("session watcher error: {e}");
        }
    });

    let _broadcast_tx = fifo::start_fifo_broadcast(receive_fifo_path, session_rx);

    let mut child_exited = handle.child_exited;
    match (&mut child_exited).await {
        Ok(Ok(code)) => tracing::info!("claude exited with code {code}"),
        Ok(Err(e)) => tracing::error!("claude wait error: {e}"),
        Err(_) => tracing::error!("child_exited channel dropped"),
    }

    store::cleanup_session_dir(session_id);

    Ok(())
}
