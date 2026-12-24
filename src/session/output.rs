//! Session output log: one worker appends JSON lines, any number of subscribers tail them.

use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tokio::sync::mpsc::UnboundedReceiver;
use tokio::task::JoinHandle;

use super::store::{self, SessionStatus};

/// The log restarts from an empty file at this size, so a long session cannot fill the
/// (often memory-backed) session directory.
const MAX_LOG_BYTES: u64 = 64 * 1024 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const LIVENESS_INTERVAL: Duration = Duration::from_secs(1);
const STARTUP_GRACE: Duration = Duration::from_secs(30);

pub fn open_log_for_append(path: &Path) -> std::io::Result<File> {
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

struct OutputLog {
    path: PathBuf,
    file: File,
    len: u64,
    max_bytes: u64,
}

impl OutputLog {
    fn open(path: &Path, max_bytes: u64) -> std::io::Result<Self> {
        let file = open_log_for_append(path)?;
        let len = file.metadata()?.len();
        Ok(Self {
            path: path.to_path_buf(),
            file,
            len,
            max_bytes,
        })
    }

    fn append(&mut self, mut line: String) -> anyhow::Result<()> {
        line.push('\n');
        let bytes = line.len() as u64;
        if self.len > 0 && self.len + bytes > self.max_bytes {
            // Subscribers keep the replaced file open, finish reading it, and then follow the
            // new one.
            let parent = self
                .path
                .parent()
                .ok_or_else(|| anyhow::anyhow!("output log has no parent directory"))?;
            tempfile::NamedTempFile::new_in(parent)?.persist(&self.path)?;
            *self = Self::open(&self.path, self.max_bytes)?;
        }
        self.file.write_all(line.as_bytes())?;
        self.len += bytes;
        Ok(())
    }
}

/// Appends every received line to the log. The task ends after the last sender is dropped and
/// all lines are written, so await it before removing the session directory.
pub fn start_output_writer(path: &Path, mut lines: UnboundedReceiver<String>) -> JoinHandle<()> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut log = match OutputLog::open(&path, MAX_LOG_BYTES) {
            Ok(log) => log,
            Err(error) => {
                tracing::error!("failed to open session output log: {error}");
                return;
            }
        };
        while let Some(line) = lines.blocking_recv() {
            if let Err(error) = log.append(line) {
                tracing::warn!("failed to write session output log: {error}");
            }
        }
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TailStart {
    /// Replay the recorded output first.
    Beginning,
    /// Only follow output written after the tail is opened.
    End,
}

fn file_id(meta: &fs::Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

/// Independent reader of one session's output log.
pub struct OutputTail {
    root: PathBuf,
    session_id: String,
    // Held open so the inode cannot be reused while the session directory is being compared.
    dir: File,
    file: File,
    partial: Vec<u8>,
    ready: VecDeque<String>,
    opened_at: Instant,
    next_liveness_check: Instant,
    ended: bool,
}

impl OutputTail {
    pub fn open_at(root: &Path, session_id: &str, start: TailStart) -> anyhow::Result<Self> {
        store::validate_session_id(session_id)?;
        let dir = File::open(store::session_dir_at(root, session_id))?;
        let mut file = Self::open_log(root, session_id)?;
        if start == TailStart::End {
            file.seek(SeekFrom::End(0))?;
        }
        let now = Instant::now();
        Ok(Self {
            root: root.to_path_buf(),
            session_id: session_id.to_string(),
            dir,
            file,
            partial: Vec::new(),
            ready: VecDeque::new(),
            opened_at: now,
            next_liveness_check: now,
            ended: false,
        })
    }

    pub fn open(session_id: &str, start: TailStart) -> anyhow::Result<Self> {
        Self::open_at(&store::session_root()?, session_id, start)
    }

    fn open_log(root: &Path, session_id: &str) -> std::io::Result<File> {
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(store::output_log_path_at(root, session_id))
    }

    /// Reads one chunk and queues its complete lines. Returns whether any byte was read.
    fn fill(&mut self) -> std::io::Result<bool> {
        let mut chunk = [0u8; 64 * 1024];
        let read = loop {
            match self.file.read(&mut chunk) {
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                result => break result?,
            }
        };
        let mut rest = &chunk[..read];
        while let Some(newline) = rest.iter().position(|byte| *byte == b'\n') {
            self.partial.extend_from_slice(&rest[..newline]);
            self.ready
                .push_back(String::from_utf8_lossy(&self.partial).into_owned());
            self.partial.clear();
            rest = &rest[newline + 1..];
        }
        self.partial.extend_from_slice(rest);
        Ok(read > 0)
    }

    fn session_removed(&self) -> std::io::Result<bool> {
        let held = file_id(&self.dir.metadata()?);
        match fs::symlink_metadata(store::session_dir_at(&self.root, &self.session_id)) {
            Ok(meta) => Ok(file_id(&meta) != held),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(true),
            Err(error) => Err(error),
        }
    }

    fn worker_gone(&mut self) -> bool {
        let now = Instant::now();
        if now < self.next_liveness_check {
            return false;
        }
        self.next_liveness_check = now + LIVENESS_INTERVAL;
        match store::inspect_session_at(&self.root, &self.session_id) {
            Ok(Some(info)) => match info.status {
                SessionStatus::Running => false,
                SessionStatus::MissingMetadata => now - self.opened_at > STARTUP_GRACE,
                SessionStatus::Stale | SessionStatus::InvalidMetadata => true,
            },
            Ok(None) | Err(_) => true,
        }
    }

    /// The log that replaced the one being read, if any.
    fn replacement(&self) -> std::io::Result<Option<File>> {
        match Self::open_log(&self.root, &self.session_id) {
            Ok(file) => {
                let replaced = file_id(&file.metadata()?) != file_id(&self.file.metadata()?);
                Ok(replaced.then_some(file))
            }
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Returns the next line, or `None` once the worker is gone and its output is consumed.
    pub async fn next_line(&mut self) -> anyhow::Result<Option<String>> {
        loop {
            if let Some(line) = self.ready.pop_front() {
                return Ok(Some(line));
            }
            if self.fill()? {
                continue;
            }
            if self.ended {
                return Ok(None);
            }
            // Each state change below is followed by another read, which picks up whatever was
            // written between the last read and the change.
            if self.session_removed()? || self.worker_gone() {
                self.ended = true;
                continue;
            }
            if let Some(replacement) = self.replacement()? {
                while self.fill()? {}
                self.partial.clear();
                self.file = replacement;
                continue;
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn next(tail: &mut OutputTail) -> Option<String> {
        tokio::time::timeout(Duration::from_secs(5), tail.next_line())
            .await
            .expect("tail must not hang")
            .expect("tail")
    }

    #[tokio::test]
    async fn every_subscriber_receives_every_line_and_the_end() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("sessions");
        store::create_session_dir_at(&root, "multi").unwrap();
        store::write_meta_at(&root, "multi", tmp.path()).unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let writer = start_output_writer(&store::output_log_path_at(&root, "multi"), rx);

        let mut early = OutputTail::open_at(&root, "multi", TailStart::Beginning).unwrap();
        // Larger than a pipe buffer, with no reader draining it.
        let large = "x".repeat(300_000);
        tx.send(large.clone()).unwrap();
        assert_eq!(next(&mut early).await.as_deref(), Some(large.as_str()));

        let mut replay = OutputTail::open_at(&root, "multi", TailStart::Beginning).unwrap();
        let mut live = OutputTail::open_at(&root, "multi", TailStart::End).unwrap();
        tx.send("last".to_string()).unwrap();
        drop(tx);
        writer.await.unwrap();
        store::cleanup_session_dir_at(&root, "multi");
        // A new session under the same ID must not leak into the existing subscribers.
        store::create_session_dir_at(&root, "multi").unwrap();

        assert_eq!(next(&mut replay).await, Some(large));
        for tail in [&mut early, &mut replay, &mut live] {
            assert_eq!(next(tail).await.as_deref(), Some("last"));
            assert_eq!(next(tail).await, None);
        }
    }

    #[tokio::test]
    async fn tail_follows_a_replaced_log_without_losing_lines() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("sessions");
        store::create_session_dir_at(&root, "rotate").unwrap();
        store::write_meta_at(&root, "rotate", tmp.path()).unwrap();
        let path = store::output_log_path_at(&root, "rotate");
        let mut log = OutputLog::open(&path, 12).unwrap();
        let mut tail = OutputTail::open_at(&root, "rotate", TailStart::Beginning).unwrap();

        log.append("line-1".to_string()).unwrap();
        log.append("line-2".to_string()).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "line-2\n");
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);

        assert_eq!(next(&mut tail).await.as_deref(), Some("line-1"));
        assert_eq!(next(&mut tail).await.as_deref(), Some("line-2"));
    }

    #[tokio::test]
    async fn tail_ends_when_the_worker_died_without_cleanup() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("sessions");
        let dir = store::create_session_dir_at(&root, "killed").unwrap();
        fs::write(dir.join("meta.json"), r#"{"pid":999999,"cwd":"/tmp"}"#).unwrap();
        fs::write(store::output_log_path_at(&root, "killed"), "kept\n").unwrap();

        let mut tail = OutputTail::open_at(&root, "killed", TailStart::Beginning).unwrap();
        assert_eq!(next(&mut tail).await.as_deref(), Some("kept"));
        assert_eq!(next(&mut tail).await, None);
    }
}
