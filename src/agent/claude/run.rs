use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::session::{fifo, output, store};

use super::{pty, transcript::TranscriptTail};

pub async fn run_server_at(
    root: &Path,
    session_id: &str,
    claude_command: &str,
    claude_config_dir: Option<&str>,
    initial_prompt: Option<&str>,
    cwd: &Path,
) -> anyhow::Result<()> {
    store::write_meta_at(root, session_id, cwd)?;

    // Claude rejects an ID that already has a transcript, so every worker uses a new one.
    let conversation_id = uuid::Uuid::new_v4().to_string();
    let transcript = TranscriptTail::new(
        claude_command,
        claude_config_dir.map(Path::new),
        &conversation_id,
    )?;

    let handle = pty::spawn_claude(
        cwd,
        claude_command,
        claude_config_dir,
        &conversation_id,
        initial_prompt,
    )?;
    fifo::start_pty_fifo_reader(
        &store::message_send_fifo_path_at(root, session_id),
        handle.input_tx,
    );
    drop(handle.output_rx);

    let (session_tx, session_rx) = tokio::sync::mpsc::unbounded_channel();
    let output_writer =
        output::start_output_writer(&store::output_log_path_at(root, session_id), session_rx);
    let stop = Arc::new(AtomicBool::new(false));
    let transcript_task = tokio::task::spawn_blocking({
        let stop = stop.clone();
        move || transcript.run(&stop, &session_tx)
    });

    match handle.child_exited.await {
        Ok(Ok(code)) => tracing::info!("claude exited with code {code}"),
        Ok(Err(e)) => tracing::error!("claude wait error: {e}"),
        Err(_) => tracing::error!("child_exited channel dropped"),
    }

    stop.store(true, Ordering::Release);
    let _ = transcript_task.await;
    let _ = output_writer.await;
    store::cleanup_session_dir_at(root, session_id);

    Ok(())
}

pub async fn run_server(
    session_id: &str,
    claude_command: &str,
    claude_config_dir: Option<&str>,
    initial_prompt: Option<&str>,
    cwd: &Path,
) -> anyhow::Result<()> {
    run_server_at(
        &store::session_root()?,
        session_id,
        claude_command,
        claude_config_dir,
        initial_prompt,
        cwd,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::output::{OutputTail, TailStart};
    use crate::test_support::write_executable;
    use std::fs;
    use std::time::Duration;

    #[tokio::test]
    async fn worker_streams_only_its_own_transcript_up_to_the_last_line() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("sessions");
        let config_dir = tmp.path().join("claude-cfg");
        let project = config_dir.join("projects/any-name");
        fs::create_dir_all(&project).unwrap();

        // Another conversation starts in the same project directory while this one runs, and the
        // last line is written right before exit.
        let script = tmp.path().join("claude.sh");
        write_executable(
            &script,
            r#"#!/bin/sh
[ "$2" = "--session-id" ] || exit 1
dir="$CLAUDE_CONFIG_DIR/projects/any-name"
echo '{"from":"other"}' > "$dir/00000000-0000-4000-8000-000000000000.jsonl"
echo '{"from":"first"}' > "$dir/$3.jsonl"
sleep 1
echo '{"from":"last"}' >> "$dir/$3.jsonl"
"#,
        );

        let session_dir = store::create_session_dir_at(&root, "claude-e2e").unwrap();
        let mut tail = OutputTail::open_at(&root, "claude-e2e", TailStart::Beginning).unwrap();
        run_server_at(
            &root,
            "claude-e2e",
            script.to_str().unwrap(),
            Some(config_dir.to_str().unwrap()),
            None,
            tmp.path(),
        )
        .await
        .expect("worker");
        assert!(!session_dir.exists());

        for expected in [
            Some(r#"{"from":"first"}"#),
            Some(r#"{"from":"last"}"#),
            None,
        ] {
            let line = tokio::time::timeout(Duration::from_secs(5), tail.next_line())
                .await
                .expect("tail must not hang")
                .expect("tail");
            assert_eq!(line.as_deref(), expected);
        }
    }
}
