//! RelayKit command backend. The gateway owns platform credentials and delivery.
use std::fs::File;
use std::io::{BufRead, Read};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::session::{
    fifo,
    message::{ContentBlock, SessionMessage},
    output::{OutputTail, TailStart},
    store,
};

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Platform {
    Discord,
    Slack,
    Telegram,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    platform: Platform,
    chat_id: String,
    thread_id: Option<String>,
    allowed_sender_ids: Vec<String>,
    session_id: String,
}

pub fn validate(routes: &[Route]) -> anyhow::Result<()> {
    for (i, route) in routes.iter().enumerate() {
        store::validate_session_id(&route.session_id)?;
        anyhow::ensure!(
            !route.chat_id.trim().is_empty()
                && route
                    .thread_id
                    .as_ref()
                    .is_none_or(|id| !id.trim().is_empty())
                && !route.allowed_sender_ids.is_empty()
                && route
                    .allowed_sender_ids
                    .iter()
                    .all(|id| !id.trim().is_empty()),
            "relaykit requires nonempty chat and sender IDs"
        );
        anyhow::ensure!(
            !routes[..i]
                .iter()
                .any(|other| other.session_id == route.session_id
                    || (other.platform == route.platform
                        && other.chat_id == route.chat_id
                        && other.thread_id == route.thread_id)),
            "duplicate relaykit conversation or session"
        );
    }
    Ok(())
}

#[derive(Deserialize)]
struct Event {
    version: u8,
    platform: Platform,
    update_type: String,
    chat: Chat,
    sender: Option<Sender>,
    message: Message,
}

#[derive(Deserialize)]
struct Chat {
    id: String,
    thread_id: Option<String>,
}

#[derive(Deserialize)]
struct Sender {
    id: String,
    is_bot: bool,
}

#[derive(Deserialize)]
struct Message {
    id: String,
    text: Option<String>,
}

impl Event {
    fn route<'a>(&'a self, routes: &'a [Route]) -> Option<(&'a str, &'a str)> {
        let sender = self.sender.as_ref()?;
        let prompt = self.message.text.as_deref()?;
        if self.version != 1
            || self.update_type != "message"
            || sender.is_bot
            || prompt.trim().is_empty()
            || self.message.id.trim().is_empty()
        {
            return None;
        }
        let route = routes.iter().find(|route| {
            route.platform == self.platform
                && route.chat_id == self.chat.id
                && route.thread_id == self.chat.thread_id
                && route.allowed_sender_ids.contains(&sender.id)
        })?;
        Some((&route.session_id, prompt))
    }
}

#[derive(Serialize)]
struct Reply {
    text: String,
    reply_to_message_id: String,
}

fn assistant_text(line: &str) -> Option<String> {
    let SessionMessage::Assistant { message } = serde_json::from_str(line).ok()? else {
        return None;
    };
    let text = message
        .content
        .into_iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    (!text.trim().is_empty()).then_some(text)
}

// Claude transcripts can store user content as a string. Codex and ACP use blocks.
fn matches_prompt(line: &str, prompt: &str) -> bool {
    let Ok(event) = serde_json::from_str::<serde_json::Value>(line) else {
        return false;
    };
    let content = &event["message"]["content"];
    event["type"] == "user"
        && (content == prompt
            || content.as_array().is_some_and(|blocks| {
                blocks
                    .iter()
                    .any(|block| block["type"] == "text" && block["text"] == prompt)
            }))
}

async fn exchange(session_id: &str, prompt: &str) -> anyhow::Result<Option<String>> {
    // One backend process per event. Concurrent readers would receive the same reply.
    let dir = store::session_dir(session_id)?;
    store::verify_secure_dir(&dir)?;
    let lock = File::open(dir)?;
    lock.try_lock()
        .map_err(|_| anyhow::anyhow!("relaykit session busy"))?;
    let mut tail = OutputTail::open(session_id, TailStart::End)?;
    fifo::send_prompt(session_id, prompt)?;
    // A previous turn may still be finishing after a backend timeout.
    let mut started = false;
    while let Some(line) = tail.next_line().await? {
        if !started {
            started = matches_prompt(&line, prompt);
        } else if let Some(text) = assistant_text(&line) {
            return Ok(Some(text));
        }
    }
    Ok(None)
}

pub async fn run(routes: &[Route]) -> anyhow::Result<()> {
    const LIMIT: u64 = 1024 * 1024;
    let mut line = Vec::new();
    std::io::stdin()
        .lock()
        .take(LIMIT + 1)
        .read_until(b'\n', &mut line)?;
    anyhow::ensure!(line.len() as u64 <= LIMIT, "relaykit event too large");
    let event: Event =
        serde_json::from_slice(&line).map_err(|_| anyhow::anyhow!("invalid relaykit event"))?;
    let mut messages = Vec::new();
    if let Some((session, prompt)) = event.route(routes)
        && let Some(text) =
            tokio::time::timeout(Duration::from_secs(60), exchange(session, prompt)).await??
    {
        messages.push(Reply {
            text,
            reply_to_message_id: event.message.id,
        });
    }
    println!("{}", serde_json::json!({"messages":messages}));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn isolates_platforms_threads_and_senders() {
        let platforms = ["discord", "slack", "telegram"];
        let routes: Vec<Route> = platforms.iter().map(|platform| serde_json::from_value(json!({
            "platform":platform,"chat_id":"42","thread_id":"7","allowed_sender_ids":["5"],"session_id":platform
        })).unwrap()).collect();
        validate(&routes).unwrap();
        for platform in platforms {
            let mut event: Event = serde_json::from_value(json!({
                "version":1,"platform":platform,"chat":{"id":"42","thread_id":"7"},
                "update_type":"message","sender":{"id":"5","is_bot":false},
                "message":{"id":"3","text":"prompt"},"raw":{"ignored":true}
            }))
            .unwrap();
            assert_eq!(event.route(&routes), Some((platform, "prompt")));
            event.version = 2;
            assert!(event.route(&routes).is_none());
            event.version = 1;
            event.chat.thread_id = None;
            assert!(event.route(&routes).is_none());
            event.chat.thread_id = Some("7".into());
            event.sender.as_mut().unwrap().is_bot = true;
            assert!(event.route(&routes).is_none());
            event.sender = Some(Sender {
                id: "6".into(),
                is_bot: false,
            });
            assert!(event.route(&routes).is_none());
            event.sender = None;
            assert!(event.route(&routes).is_none());
        }
    }

    #[test]
    fn waits_for_the_matching_user_turn() {
        let line = r#"{"type":"user","message":{"content":"hello"}}"#;
        assert!(matches_prompt(line, "hello"));
        assert!(!matches_prompt(line, "other"));
        assert!(!matches_prompt(
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hello"}]}}"#,
            "hello"
        ));
    }

    #[test]
    fn returns_only_public_assistant_text() {
        let line = json!({"type":"assistant","message":{"content":[
            {"type":"thinking","thinking":"private"},
            {"type":"text","text":"one"},
            {"type":"tool_use","name":"tool","input":{}},
            {"type":"text","text":"two"}
        ]}});
        assert_eq!(
            assistant_text(&line.to_string()).as_deref(),
            Some("one\ntwo")
        );
        assert!(
            assistant_text(
                r#"{"type":"user","message":{"content":[{"type":"text","text":"private"}]}}"#
            )
            .is_none()
        );
        assert!(assistant_text("bad").is_none());
    }
}
