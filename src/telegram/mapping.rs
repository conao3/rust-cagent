use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use teloxide::types::ThreadId;

#[derive(Debug, Clone, Hash, Eq, PartialEq, Serialize, Deserialize)]
pub struct ConversationKey {
    pub chat_id: i64,
    pub thread_id: Option<ThreadId>,
}

impl ConversationKey {
    pub fn from_message(msg: &teloxide::types::Message) -> Self {
        Self {
            chat_id: msg.chat.id.0,
            thread_id: msg.thread_id,
        }
    }

    pub fn session_id(&self) -> String {
        let topic = self.thread_id.map_or(0, |id| id.0.0);
        format!("{}:{topic}", self.chat_id)
    }
}

#[derive(Serialize, Deserialize, Default)]
struct Snapshot {
    entries: Vec<Entry>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    key: ConversationKey,
    session_id: String,
}

#[derive(Clone)]
pub struct SessionMap {
    path: PathBuf,
    inner: Arc<Mutex<Snapshot>>,
}

impl SessionMap {
    pub fn load(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let snapshot = match fs::read(&path) {
            Ok(data) => serde_json::from_slice(&data).map_err(|_| {
                anyhow::anyhow!("Telegram session mapping is not valid JSON in the expected format")
            })?,
            Err(error) if error.kind() == ErrorKind::NotFound => Snapshot::default(),
            Err(error) => return Err(error.into()),
        };
        Ok(Self {
            path,
            inner: Arc::new(Mutex::new(snapshot)),
        })
    }

    pub async fn record(&self, key: ConversationKey) -> anyhow::Result<()> {
        let map = self.clone();
        tokio::task::spawn_blocking(move || map.record_sync(key)).await?
    }

    fn record_sync(&self, key: ConversationKey) -> anyhow::Result<()> {
        let mut snapshot = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("Telegram session mapping lock is poisoned"))?;
        let order = |key: &ConversationKey| (key.chat_id, key.thread_id.map(|id| id.0.0));
        let session_id = key.session_id();
        let index = snapshot.entries.iter().position(|entry| entry.key == key);
        if index.is_some_and(|index| snapshot.entries[index].session_id == session_id) {
            return Ok(());
        }
        let entry = Entry { key, session_id };
        // Stage a new snapshot while holding the lock so failed or overlapping writes cannot
        // advance memory beyond the last committed on-disk state.
        let mut entries = snapshot.entries.clone();
        if let Some(index) = index {
            entries[index] = entry;
        } else {
            entries.push(entry);
        }
        entries.sort_by_key(|entry| order(&entry.key));
        let updated = Snapshot { entries };
        crate::state_file::write_json(&self.path, &updated)?;
        *snapshot = updated;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use teloxide::types::MessageId;

    fn key(topic: Option<i32>) -> ConversationKey {
        ConversationKey {
            chat_id: -42,
            thread_id: topic.map(|id| ThreadId(MessageId(id))),
        }
    }

    #[tokio::test]
    async fn concurrent_topics_round_trip_without_collisions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("telegram-mapping.json");
        let map = SessionMap::load(&path).unwrap();
        let (main, topic_a, topic_b) = tokio::join!(
            map.record(key(None)),
            map.record(key(Some(8))),
            map.record(key(Some(9)))
        );
        main.unwrap();
        topic_a.unwrap();
        topic_b.unwrap();
        map.record(key(Some(8))).await.unwrap();

        let loaded = SessionMap::load(&path).unwrap();
        let guard = loaded.inner.lock().unwrap();
        let ids: Vec<_> = guard
            .entries
            .iter()
            .map(|e| e.session_id.as_str())
            .collect();
        assert_eq!(ids, ["-42:0", "-42:8", "-42:9"]);
    }

    #[tokio::test]
    async fn failed_replacement_can_be_retried_without_losing_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("telegram-mapping.json");
        let map = SessionMap::load(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(map.record(key(None)).await.is_err());
        assert!(map.inner.lock().unwrap().entries.is_empty());
        fs::remove_dir(&path).unwrap();
        map.record(key(None)).await.unwrap();
        assert_eq!(
            SessionMap::load(path)
                .unwrap()
                .inner
                .lock()
                .unwrap()
                .entries
                .len(),
            1
        );
    }

    #[test]
    fn a_corrupt_snapshot_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("telegram-mapping.json");
        fs::write(&path, b"truncated").unwrap();
        assert!(SessionMap::load(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"truncated");
    }
}
