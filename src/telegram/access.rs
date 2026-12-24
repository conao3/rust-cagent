use crate::config::TelegramConfig;

/// Decides which Telegram messages may reach an agent session.
#[derive(Debug, Clone)]
pub struct AccessPolicy {
    user_ids: Vec<u64>,
    chat_ids: Option<Vec<i64>>,
}

impl AccessPolicy {
    pub fn new(config: &TelegramConfig) -> Self {
        Self {
            user_ids: config.allowed_user_ids.clone(),
            chat_ids: config.allowed_chat_ids.clone(),
        }
    }

    /// Requires a known sender, so messages without a user are always rejected.
    pub fn allows(&self, user_id: Option<u64>, chat_id: i64) -> bool {
        user_id.is_some_and(|id| self.user_ids.contains(&id))
            && self
                .chat_ids
                .as_ref()
                .is_none_or(|ids| ids.contains(&chat_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_a_listed_user_and_a_listed_chat() {
        let any_chat = AccessPolicy {
            user_ids: vec![7],
            chat_ids: None,
        };
        assert!(any_chat.allows(Some(7), -100));
        assert!(!any_chat.allows(Some(8), -100));
        assert!(!any_chat.allows(None, 7));

        let one_chat = AccessPolicy {
            user_ids: vec![7],
            chat_ids: Some(vec![-100]),
        };
        assert!(one_chat.allows(Some(7), -100));
        assert!(!one_chat.allows(Some(7), 7));
        assert!(!one_chat.allows(Some(8), -100));
    }
}
