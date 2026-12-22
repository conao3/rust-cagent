use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum SessionMessage {
    #[serde(rename = "queue_operation")]
    QueueOperation(serde_json::Value),
    #[serde(rename = "progress")]
    Progress(serde_json::Value),
    #[serde(rename = "user")]
    User { message: MessageBody },
    #[serde(rename = "assistant")]
    Assistant { message: MessageBody },
    #[serde(rename = "system")]
    System(serde_json::Value),
    #[serde(rename = "file_history_snapshot")]
    FileHistorySnapshot(serde_json::Value),
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct MessageBody {
    #[serde(default)]
    pub content: Vec<ContentBlock>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    Thinking {
        thinking: String,
    },
    #[serde(rename = "tool_use")]
    ToolUse {
        name: String,
        input: serde_json::Value,
    },
    #[serde(other)]
    Other,
}
