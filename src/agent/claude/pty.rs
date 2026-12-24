use std::io::{ErrorKind, Read};
use std::mem::MaybeUninit;
use std::path::Path;
use std::sync::mpsc;

use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use tokio::sync::oneshot;

fn terminal_size() -> PtySize {
    let mut ws = unsafe { MaybeUninit::<libc::winsize>::zeroed().assume_init() };
    if unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) } != 0
        || ws.ws_row == 0
        || ws.ws_col == 0
    {
        return PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        };
    }
    PtySize {
        rows: ws.ws_row,
        cols: ws.ws_col,
        pixel_width: ws.ws_xpixel,
        pixel_height: ws.ws_ypixel,
    }
}

pub struct PtyHandle {
    pub child_exited: oneshot::Receiver<anyhow::Result<u32>>,
    pub input_tx: mpsc::Sender<Vec<u8>>,
    pub output_rx: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
}

pub fn spawn_claude(
    cwd: &Path,
    command: &str,
    claude_config_dir: Option<&str>,
    conversation_id: &str,
    initial_prompt: Option<&str>,
) -> anyhow::Result<PtyHandle> {
    let size = terminal_size();
    let pty_system = native_pty_system();
    let pair = pty_system.openpty(size)?;

    let mut cmd = CommandBuilder::new(command);
    cmd.arg("--dangerously-skip-permissions");
    cmd.args(["--session-id", conversation_id]);
    if let Some(prompt) = initial_prompt {
        cmd.arg(prompt);
    }
    if let Some(dir) = claude_config_dir {
        cmd.env("CLAUDE_CONFIG_DIR", dir);
    }
    cmd.cwd(cwd);

    let mut child = pair.slave.spawn_command(cmd)?;
    drop(pair.slave);

    let (output_tx, output_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let mut reader = pair.master.try_clone_reader()?;
    std::thread::spawn(move || {
        let mut maybe_tx = Some(output_tx);
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if let Some(ref tx) = maybe_tx
                        && tx.send(buf[..n].to_vec()).is_err()
                    {
                        // Keep draining the PTY master until EOF even when the caller drops
                        // `output_rx`, preventing the child TUI from deadlocking on full PTY buffers.
                        maybe_tx = None;
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });

    let (input_tx, input_rx) = mpsc::channel::<Vec<u8>>();
    let mut writer = pair.master.take_writer()?;
    std::thread::spawn(move || {
        while let Ok(data) = input_rx.recv() {
            if writer.write_all(&data).is_err() {
                break;
            }
            let _ = writer.flush();
        }
    });

    let (tx, rx) = oneshot::channel();
    std::thread::spawn(move || {
        let result = child
            .wait()
            .map(|status| status.exit_code())
            .map_err(anyhow::Error::from);
        let _ = tx.send(result);
    });

    Ok(PtyHandle {
        child_exited: rx,
        input_tx,
        output_rx,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::write_executable;
    use std::fs;
    use std::time::Duration;

    #[tokio::test]
    async fn pty_drains_large_output_after_receiver_is_dropped() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let script = tmp.path().join("loud-claude.sh");
        // Write > 1 MiB (32768 * 36 bytes) to stdout so an undrained PTY would deadlock.
        write_executable(
            &script,
            "#!/bin/sh\ni=0\nwhile [ \"$i\" -lt 32768 ]; do\n  printf '0123456789abcdef0123456789abcdef012\\n'\n  i=$((i + 1))\ndone\n",
        );

        let handle = spawn_claude(tmp.path(), script.to_str().unwrap(), None, "id", None)
            .expect("spawn pty");
        drop(handle.output_rx);

        let code = tokio::time::timeout(Duration::from_secs(10), handle.child_exited)
            .await
            .expect("child must not deadlock when output_rx is dropped")
            .expect("oneshot")
            .expect("wait");
        assert_eq!(code, 0);
    }

    #[tokio::test]
    async fn spawn_claude_passes_config_dir_conversation_id_and_prompt() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let script = tmp.path().join("env-claude.sh");
        let out_file = tmp.path().join("recorded-env.txt");
        write_executable(
            &script,
            &format!(
                "#!/bin/sh\nprintf '%s|%s' \"$CLAUDE_CONFIG_DIR\" \"$*\" > '{}'\n",
                out_file.display()
            ),
        );

        let expected_dir = tmp.path().join("custom-claude-cfg");
        let handle = spawn_claude(
            tmp.path(),
            script.to_str().unwrap(),
            Some(expected_dir.to_str().unwrap()),
            "conversation-id",
            Some("initial"),
        )
        .expect("spawn pty");
        drop(handle.output_rx);

        let code = tokio::time::timeout(Duration::from_secs(5), handle.child_exited)
            .await
            .expect("timeout")
            .expect("oneshot")
            .expect("wait");
        assert_eq!(code, 0);
        assert_eq!(
            fs::read_to_string(&out_file).unwrap(),
            format!(
                "{}|--dangerously-skip-permissions --session-id conversation-id initial",
                expected_dir.display()
            )
        );
    }
}
