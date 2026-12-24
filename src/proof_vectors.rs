//! Checks the implementation against the vectors that the Lean models in `proofs/` compute.

use serde::Deserialize;
use teloxide::types::{MessageId, ThreadId};

use crate::cron::expression::{CronExpression, CronTime};
use crate::session::store::validate_session_id;
use crate::telegram::{format::split_with_limit, mapping::ConversationKey};

#[derive(Deserialize)]
struct Vectors {
    split: Vec<Split>,
    session_ids: Vec<SessionId>,
    conversations: Vec<Conversation>,
    cron: Vec<Cron>,
}

#[derive(Deserialize)]
struct Split {
    limit: usize,
    text: String,
    chunks: Vec<String>,
}

#[derive(Deserialize)]
struct SessionId {
    id: String,
    valid: bool,
}

#[derive(Deserialize)]
struct Conversation {
    chat: i64,
    topic: i32,
    id: String,
}

#[derive(Deserialize)]
struct Cron {
    expression: String,
    parsed: Option<[Field; 5]>,
    #[serde(default)]
    matches: Vec<Match>,
}

#[derive(Deserialize)]
struct Field {
    values: Vec<u32>,
    wildcard: bool,
}

#[derive(Deserialize)]
struct Match {
    time: [u32; 5],
    matches: bool,
}

fn vectors() -> Vectors {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/proofs/vectors.json");
    let text = std::fs::read_to_string(path).expect("read vectors");
    serde_json::from_str(&text).expect("parse vectors")
}

#[test]
fn telegram_split_agrees_with_the_model() {
    for case in vectors().split {
        assert_eq!(
            split_with_limit(&case.text, case.limit),
            case.chunks,
            "text {:?}, limit {}",
            case.text,
            case.limit
        );
    }
}

#[test]
fn session_ids_agree_with_the_model() {
    let vectors = vectors();
    for case in vectors.session_ids {
        assert_eq!(
            validate_session_id(&case.id).is_ok(),
            case.valid,
            "{:?}",
            case.id
        );
    }
    for case in vectors.conversations {
        let key = ConversationKey {
            chat_id: case.chat,
            thread_id: Some(ThreadId(MessageId(case.topic))),
        };
        assert_eq!(key.session_id(), case.id);
    }
}

#[test]
fn cron_expressions_agree_with_the_model() {
    for case in vectors().cron {
        let parsed = CronExpression::parse(&case.expression).ok();
        assert_eq!(
            parsed.as_ref().map(CronExpression::describe),
            case.parsed
                .map(|fields| fields.map(|field| (field.values, field.wildcard))),
            "{:?}",
            case.expression
        );
        let Some(parsed) = parsed else { continue };
        for Match { time, matches } in case.matches {
            let [minute, hour, day, month, weekday] = time;
            assert_eq!(
                parsed.matches(&CronTime {
                    minute,
                    hour,
                    day,
                    month,
                    weekday,
                }),
                matches,
                "{:?} at {time:?}",
                case.expression
            );
        }
    }
}
