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

    /// `proofs/Cagent/SessionId.lean` proves that these IDs are valid and never collide.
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

    #[test]
    fn pbt_conversation_key_session_id_is_always_valid_and_injective() {
        let mut seed: u64 = 0xc0de_2026_1223_0002;
        let mut next_u64 = || {
            seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = seed;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        };

        let mut samples = vec![
            (i64::MIN, None),
            (i64::MIN, Some(i32::MIN)),
            (i64::MIN, Some(i32::MAX)),
            (-1, None),
            (0, None),
            (0, Some(0)),
            (i64::MAX, None),
            (i64::MAX, Some(i32::MIN)),
            (i64::MAX, Some(i32::MAX)),
        ];
        for _ in 0..1000 {
            let chat_id = next_u64() as i64;
            let topic = if (next_u64() & 3) == 0 {
                None
            } else {
                Some(next_u64() as i32)
            };
            samples.push((chat_id, topic));
        }

        let mut seen = std::collections::HashMap::<String, (i64, i32)>::new();
        for (chat_id, topic) in samples {
            let key = ConversationKey {
                chat_id,
                thread_id: topic.map(|t| ThreadId(MessageId(t))),
            };
            let sid = key.session_id();
            crate::session::store::validate_session_id(&sid)
                .unwrap_or_else(|e| panic!("generated invalid session_id {sid:?}: {e}"));

            let canonical = (chat_id, topic.unwrap_or(0));
            if let Some(prev) = seen.insert(sid.clone(), canonical) {
                assert_eq!(prev, canonical, "collision on session_id {sid}");
            }
        }
    }
}
