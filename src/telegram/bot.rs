use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use teloxide::RequestError;
use teloxide::prelude::*;
use teloxide::types::ChatAction;
use teloxide::update_listeners::Polling;
use tokio::sync::RwLock;
use tokio::task::AbortHandle;

use crate::config::{AgentDefaults, TelegramConfig};
use crate::session::{
    self, SessionDispatchPlan, fifo as session_fifo, message as session_message,
    output::{OutputTail, TailStart},
    store as session_store,
};

use super::access::AccessPolicy;
use super::format;
use super::mapping::{ConversationKey, SessionMap};

static NEXT_SUBSCRIBER_GEN: AtomicU64 = AtomicU64::new(1);

type ActiveSubscribers = Arc<RwLock<HashMap<String, (u64, AbortHandle)>>>;

struct BotContext {
    agents: AgentDefaults,
    access: AccessPolicy,
    working_dir: PathBuf,
    session_map: SessionMap,
    active_subscribers: ActiveSubscribers,
}

struct AbortOnDrop(AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn next_subscriber_generation() -> u64 {
    NEXT_SUBSCRIBER_GEN.fetch_add(1, Ordering::Relaxed)
}

fn request_error_kind(error: &RequestError) -> &'static str {
    match error {
        RequestError::Api(_) => "API error",
        RequestError::MigrateToChatId(_) => "chat migrated",
        RequestError::RetryAfter(_) => "rate limited",
        RequestError::Network(_) => "network error",
        RequestError::InvalidJson { .. } => "invalid response",
        RequestError::Io(_) => "I/O error",
    }
}

fn setup_retry_delay(error: &RequestError, attempt: u32) -> Option<Duration> {
    if attempt >= 2 {
        return None;
    }
    match error {
        RequestError::Network(_) => Some(Duration::from_secs(1 << attempt)),
        RequestError::RetryAfter(seconds) if seconds.duration() <= Duration::from_secs(30) => {
            Some(seconds.duration())
        }
        _ => None,
    }
}

fn send_retry_delay(error: &RequestError, attempt: u32) -> Option<Duration> {
    if attempt >= 2 {
        return None;
    }
    match error {
        RequestError::RetryAfter(seconds) if seconds.duration() <= Duration::from_secs(30) => {
            Some(seconds.duration())
        }
        _ => None,
    }
}

async fn send_chunk_with_retry<F, Fut>(mut send: F) -> Result<(), RequestError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<(), RequestError>>,
{
    for attempt in 0..=2 {
        match send().await {
            Ok(()) => return Ok(()),
            Err(error) => {
                if let Some(delay) = send_retry_delay(&error, attempt) {
                    tracing::warn!(
                        attempt,
                        delay_ms = delay.as_millis() as u64,
                        "Telegram rate limit encountered; retrying chunk"
                    );
                    tokio::time::sleep(delay).await;
                } else {
                    return Err(error);
                }
            }
        }
    }
    unreachable!()
}

async fn has_webhook<F>(mut request: impl FnMut() -> F) -> anyhow::Result<bool>
where
    F: Future<Output = Result<bool, RequestError>>,
{
    for attempt in 0..=2 {
        match request().await {
            Ok(configured) => return Ok(configured),
            Err(error) => {
                let kind = request_error_kind(&error);
                if let Some(delay) = setup_retry_delay(&error, attempt) {
                    tracing::warn!(kind, "Telegram webhook check failed; retrying");
                    tokio::time::sleep(delay).await;
                } else {
                    anyhow::bail!("could not check Telegram webhook: {kind}");
                }
            }
        }
    }
    unreachable!()
}

fn resolve_working_dir(configured: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    match configured {
        Some(wd) => {
            anyhow::ensure!(
                wd.is_dir(),
                "Telegram working_dir is not an existing directory: {}",
                wd.display()
            );
            Ok(wd)
        }
        None => Ok(std::env::current_dir()?),
    }
}

pub async fn start(config: TelegramConfig, agents: AgentDefaults) -> anyhow::Result<()> {
    tracing::info!("telegram bot starting");
    let access = AccessPolicy::new(&config);
    let working_dir = resolve_working_dir(config.working_dir)?;
    tracing::info!("Telegram session working_dir: {}", working_dir.display());

    let bot = Bot::new(&config.token);
    let state_dir = crate::state_dir::cagent_state_dir()?;
    let context = Arc::new(BotContext {
        agents,
        access,
        working_dir,
        session_map: SessionMap::load(state_dir.join("telegram-mapping.json"))?,
        active_subscribers: Arc::new(RwLock::new(HashMap::new())),
    });
    anyhow::ensure!(
        !has_webhook(|| async { bot.get_webhook_info().await.map(|info| info.url.is_some()) })
            .await?,
        "Telegram already has a webhook configured; remove it before starting polling"
    );
    let listener = Polling::builder(bot.clone())
        .timeout(Duration::from_secs(10))
        .build();

    let handler = Update::filter_message().endpoint(handle_message);

    tracing::info!("telegram bot dispatcher starting");
    Dispatcher::builder(bot.clone(), handler)
        .dependencies(dptree::deps![context])
        .default_handler(|_| async {})
        .error_handler(Arc::new(|_: anyhow::Error| async {
            tracing::warn!("could not handle Telegram message");
        }))
        .build()
        .try_dispatch_with_listener(
            listener,
            Arc::new(|error: RequestError| async move {
                tracing::warn!(kind = request_error_kind(&error), "Telegram polling failed");
            }),
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "Telegram polling startup failed: {}",
                request_error_kind(&error)
            )
        })?;

    tracing::info!("telegram bot dispatcher stopped");
    Ok(())
}

async fn remove_and_abort_subscriber(active_subscribers: &ActiveSubscribers, session_id: &str) {
    if let Some((_, handle)) = active_subscribers.write().await.remove(session_id) {
        handle.abort();
    }
}

async fn register_subscriber(
    bot: Bot,
    session_id: &str,
    key: &ConversationKey,
    active_subscribers: &ActiveSubscribers,
    start: TailStart,
) {
    // Opening the tail here fixes its start position before the caller sends a prompt.
    let tail = match OutputTail::open(session_id, start) {
        Ok(tail) => tail,
        Err(error) => {
            tracing::warn!(%error, "could not open Telegram session output");
            return;
        }
    };
    let generation = next_subscriber_generation();
    // Hold the lock so a subscriber that ends at once cannot clean up before it is registered.
    let mut subscribers = active_subscribers.write().await;
    let abort_handle = spawn_output_subscriber(
        bot,
        session_id.to_string(),
        tail,
        key.clone(),
        generation,
        active_subscribers.clone(),
    );
    if let Some((_, previous)) =
        subscribers.insert(session_id.to_string(), (generation, abort_handle))
    {
        previous.abort();
    }
}

/// Replaces whatever is left of the conversation's session with a new worker, subscribes to it,
/// and waits until it accepts prompts so that the next message is not sent too early.
async fn start_session(
    bot: &Bot,
    context: &Arc<BotContext>,
    key: &ConversationKey,
    prompt: String,
) -> anyhow::Result<()> {
    let session_id = key.session_id();
    remove_and_abort_subscriber(&context.active_subscribers, &session_id).await;
    tokio::task::spawn_blocking({
        let (context, session_id) = (context.clone(), session_id.clone());
        move || {
            let opts = context.agents.spawn_options(
                context.agents.agent,
                Some(&prompt),
                &context.working_dir,
            );
            session::respawn_session(&session_id, &opts)
        }
    })
    .await??;
    record_mapping(&context.session_map, key).await;
    register_subscriber(
        bot.clone(),
        &session_id,
        key,
        &context.active_subscribers,
        TailStart::Beginning,
    )
    .await;
    let ready =
        tokio::task::spawn_blocking(move || session_fifo::wait_until_ready(&session_id)).await?;
    if !ready {
        tracing::warn!("Telegram session worker did not become ready in time");
    }
    Ok(())
}

async fn handle_message(bot: Bot, msg: Message, context: Arc<BotContext>) -> anyhow::Result<()> {
    let user_id = msg.from.as_ref().map(|user| user.id.0);
    if !context.access.allows(user_id, msg.chat.id.0) {
        tracing::debug!(
            ?user_id,
            chat_id = msg.chat.id.0,
            "ignored Telegram message from outside the allowlist"
        );
        return Ok(());
    }
    let text = match msg.text() {
        Some(t) => t.to_string(),
        None => return Ok(()),
    };

    let key = ConversationKey::from_message(&msg);
    let session_id = key.session_id();
    let chat_id = ChatId(key.chat_id);
    tracing::debug!("received Telegram text message");

    if text == "/new" {
        start_session(&bot, &context, &key, "session renewed".to_string()).await?;

        let _ = send_chunk_with_retry(|| {
            let mut req = bot.send_message(chat_id, "Session renewed.");
            if let Some(thread_id) = key.thread_id {
                req = req.message_thread_id(thread_id);
            }
            async move { req.await.map(|_| ()) }
        })
        .await;
        return Ok(());
    }

    let mut typing_req = bot.send_chat_action(chat_id, ChatAction::Typing);
    if let Some(thread_id) = key.thread_id {
        typing_req = typing_req.message_thread_id(thread_id);
    }
    let _ = typing_req.await;

    let inspection = session_store::inspect_session(&session_id)?;
    let dispatch = session::plan_dispatch(inspection.as_ref());
    tracing::debug!(?dispatch, "evaluated Telegram session state");
    if dispatch != SessionDispatchPlan::ReuseRunning {
        return start_session(&bot, &context, &key, text).await;
    }

    record_mapping(&context.session_map, &key).await;
    let already_subscribed = context
        .active_subscribers
        .read()
        .await
        .contains_key(&session_id);
    if !already_subscribed {
        register_subscriber(
            bot.clone(),
            &session_id,
            &key,
            &context.active_subscribers,
            TailStart::End,
        )
        .await;
    }

    let sent = tokio::task::spawn_blocking({
        let text = text.clone();
        move || session_fifo::send_prompt(&session_id, &text)
    })
    .await?;
    match sent {
        Ok(()) => Ok(()),
        Err(session_fifo::SendPromptError::TargetNotRunning(_)) => {
            tracing::info!("Telegram session exited before prompt write; respawning");
            start_session(&bot, &context, &key, text).await
        }
        Err(session_fifo::SendPromptError::Other(err)) => Err(err),
    }
}

async fn record_mapping(map: &SessionMap, key: &ConversationKey) {
    if map.record(key.clone()).await.is_err() {
        tracing::warn!("could not persist Telegram session mapping");
    }
}

async fn cleanup_subscriber_entry(
    active_subscribers: &ActiveSubscribers,
    session_id: &str,
    generation: u64,
) {
    let mut map = active_subscribers.write().await;
    if map
        .get(session_id)
        .is_some_and(|(gen_id, _)| *gen_id == generation)
    {
        map.remove(session_id);
    }
}

fn spawn_output_subscriber_with_hooks<TF, TFut, MF, MFut>(
    session_id: String,
    mut tail: OutputTail,
    generation: u64,
    active_subscribers: ActiveSubscribers,
    typing_interval: Duration,
    on_typing: TF,
    mut on_chunk: MF,
) -> AbortHandle
where
    TF: Fn() -> TFut + Send + Sync + 'static,
    TFut: Future<Output = ()> + Send + 'static,
    MF: FnMut(String) -> MFut + Send + 'static,
    MFut: Future<Output = ()> + Send + 'static,
{
    let handle = tokio::spawn(async move {
        let typing_active = Arc::new(AtomicBool::new(false));
        let typing_flag = typing_active.clone();
        let typing_handle = tokio::spawn(async move {
            loop {
                tokio::time::sleep(typing_interval).await;
                if typing_flag.load(Ordering::Relaxed) {
                    on_typing().await;
                }
            }
        });
        // RAII drop guard guarantees `typing_handle` is aborted even when this outer
        // subscriber task is cancelled via `AbortHandle::abort()`.
        let _typing_guard = AbortOnDrop(typing_handle.abort_handle());

        loop {
            let line = match tail.next_line().await {
                Ok(Some(line)) => line,
                Ok(None) => break,
                Err(error) => {
                    tracing::warn!(%error, "could not read Telegram session output");
                    break;
                }
            };
            if line.trim().is_empty() {
                continue;
            }

            let parsed: Result<session_message::SessionMessage, _> = serde_json::from_str(&line);
            let text = match parsed {
                Ok(session_message::SessionMessage::User { .. }) => {
                    typing_active.store(true, Ordering::Relaxed);
                    continue;
                }
                Ok(session_message::SessionMessage::Assistant { message }) => {
                    typing_active.store(false, Ordering::Relaxed);
                    let texts: Vec<&str> = message
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            session_message::ContentBlock::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect();
                    if texts.is_empty() {
                        continue;
                    }
                    texts.join("\n")
                }
                _ => continue,
            };

            for chunk in format::non_blank_chunks(&text) {
                on_chunk(chunk.to_string()).await;
            }
        }

        cleanup_subscriber_entry(&active_subscribers, &session_id, generation).await;
    });
    handle.abort_handle()
}

fn spawn_output_subscriber(
    bot: Bot,
    session_id: String,
    tail: OutputTail,
    key: ConversationKey,
    generation: u64,
    active_subscribers: ActiveSubscribers,
) -> AbortHandle {
    let chat_id = ChatId(key.chat_id);
    let thread_id = key.thread_id;
    let typing_bot = bot.clone();
    let msg_bot = bot;

    spawn_output_subscriber_with_hooks(
        session_id,
        tail,
        generation,
        active_subscribers,
        Duration::from_secs(4),
        move || {
            let bot = typing_bot.clone();
            async move {
                let mut req = bot.send_chat_action(chat_id, ChatAction::Typing);
                if let Some(tid) = thread_id {
                    req = req.message_thread_id(tid);
                }
                let _ = req.await;
            }
        },
        move |chunk: String| {
            let bot = msg_bot.clone();
            async move {
                if let Err(e) = send_chunk_with_retry(|| {
                    let mut req = bot.send_message(chat_id, chunk.clone());
                    if let Some(tid) = thread_id {
                        req = req.message_thread_id(tid);
                    }
                    async move { req.await.map(|_| ()) }
                })
                .await
                {
                    tracing::warn!(
                        kind = request_error_kind(&e),
                        "could not send Telegram message"
                    );
                }
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::AtomicUsize;
    use teloxide::types::Seconds;

    #[test]
    fn startup_retry_is_bounded_and_honors_telegram_delay() {
        let throttled = RequestError::RetryAfter(Seconds::from_seconds(12));
        assert_eq!(
            setup_retry_delay(&throttled, 0),
            Some(Duration::from_secs(12))
        );
        assert_eq!(setup_retry_delay(&throttled, 2), None);
        let too_long = RequestError::RetryAfter(Seconds::from_seconds(91));
        assert_eq!(setup_retry_delay(&too_long, 0), None);
    }

    #[tokio::test]
    async fn webhook_preflight_only_retries_retryable_errors() {
        let mut attempts = 0;
        let configured = has_webhook(|| {
            attempts += 1;
            std::future::ready(if attempts == 1 {
                Err(RequestError::RetryAfter(Seconds::from_seconds(0)))
            } else {
                Ok(true)
            })
        })
        .await
        .unwrap();
        assert!(configured);
        assert_eq!(attempts, 2);
    }

    #[tokio::test]
    async fn webhook_preflight_does_not_disclose_raw_responses() {
        let raw = "synthetic private response";
        let mut attempts = 0;
        let error = has_webhook(|| {
            attempts += 1;
            std::future::ready(Err(RequestError::InvalidJson {
                source: Arc::new(serde_json::from_str::<bool>(raw).unwrap_err()),
                raw: raw.into(),
            }))
        })
        .await
        .unwrap_err();
        assert_eq!(attempts, 1);
        assert_eq!(
            error.to_string(),
            "could not check Telegram webhook: invalid response"
        );
    }

    #[test]
    fn resolve_working_dir_does_not_mutate_process_cwd() {
        let before = std::env::current_dir().expect("cwd");
        let tmp = tempfile::tempdir().expect("tempdir");
        let resolved = resolve_working_dir(Some(tmp.path().to_path_buf())).expect("resolve");
        assert_eq!(resolved, tmp.path());
        assert_eq!(std::env::current_dir().expect("cwd"), before);

        let missing = tmp.path().join("does-not-exist");
        assert!(resolve_working_dir(Some(missing)).is_err());
    }

    #[tokio::test]
    async fn send_chunk_with_retry_retries_bounded_retry_after() {
        let mut attempts = 0usize;
        send_chunk_with_retry(|| {
            attempts += 1;
            std::future::ready(if attempts <= 2 {
                Err(RequestError::RetryAfter(Seconds::from_seconds(0)))
            } else {
                Ok(())
            })
        })
        .await
        .expect("third attempt must succeed");
        assert_eq!(attempts, 3);

        let mut over_budget_attempts = 0usize;
        let err = send_chunk_with_retry(|| {
            over_budget_attempts += 1;
            std::future::ready(Err(RequestError::RetryAfter(Seconds::from_seconds(45))))
        })
        .await
        .expect_err("must not wait > 30s");
        assert!(matches!(err, RequestError::RetryAfter(_)));
        assert_eq!(over_budget_attempts, 1);
    }

    #[tokio::test]
    async fn aborting_subscriber_stops_typing_handle_immediately() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("sessions");
        session_store::create_session_dir_at(&root, "abort-test").unwrap();
        let tail = OutputTail::open_at(&root, "abort-test", TailStart::Beginning).unwrap();
        let mut writer = session::output::open_log_for_append(&session_store::output_log_path_at(
            &root,
            "abort-test",
        ))
        .unwrap();

        let active: ActiveSubscribers = Arc::new(RwLock::new(HashMap::new()));
        let typing_ticks = Arc::new(AtomicUsize::new(0));
        let ticks_clone = typing_ticks.clone();

        let abort_handle = spawn_output_subscriber_with_hooks(
            "abort-test".to_string(),
            tail,
            1,
            active.clone(),
            Duration::from_millis(15),
            move || {
                let c = ticks_clone.clone();
                async move {
                    c.fetch_add(1, Ordering::Relaxed);
                }
            },
            |_chunk| async {},
        );

        // Activate typing by sending a User message.
        writeln!(
            writer,
            "{{\"type\":\"user\",\"message\":{{\"content\":[]}}}}"
        )
        .unwrap();

        // Wait until at least 2 typing ticks fire.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while typing_ticks.load(Ordering::Relaxed) < 2 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(typing_ticks.load(Ordering::Relaxed) >= 2);

        // Abort outer subscriber; RAII guard must immediately abort the inner typing loop.
        abort_handle.abort();
        tokio::time::sleep(Duration::from_millis(30)).await;
        let snapshot = typing_ticks.load(Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            typing_ticks.load(Ordering::Relaxed),
            snapshot,
            "typing task must stop ticking immediately after outer abort"
        );
    }

    #[tokio::test]
    async fn subscriber_removes_itself_from_active_map_and_skips_blank_chunks_on_eof() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("sessions");
        session_store::create_session_dir_at(&root, "eof-test").unwrap();
        let tail = OutputTail::open_at(&root, "eof-test", TailStart::Beginning).unwrap();
        let mut writer = session::output::open_log_for_append(&session_store::output_log_path_at(
            &root, "eof-test",
        ))
        .unwrap();

        let active: ActiveSubscribers = Arc::new(RwLock::new(HashMap::new()));
        let delivered = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
        let delivered_clone = delivered.clone();

        let abort_handle = spawn_output_subscriber_with_hooks(
            "eof-test".to_string(),
            tail,
            7,
            active.clone(),
            Duration::from_secs(60),
            || async {},
            move |chunk| {
                let d = delivered_clone.clone();
                async move {
                    d.lock().await.push(chunk);
                }
            },
        );
        active
            .write()
            .await
            .insert("eof-test".to_string(), (7, abort_handle));

        // Emit one whitespace-only assistant message (must be skipped) and one real message.
        writeln!(
            writer,
            "{{\"type\":\"assistant\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"   \\n\\n  \"}}]}}}}"
        )
        .unwrap();
        writeln!(
            writer,
            "{{\"type\":\"assistant\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"hello telegram\"}}]}}}}"
        )
        .unwrap();

        // Removing the session directory ends the stream.
        session_store::cleanup_session_dir_at(&root, "eof-test");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while active.read().await.contains_key("eof-test") && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !active.read().await.contains_key("eof-test"),
            "subscriber must remove its active_subscribers entry when the session ends"
        );
        assert_eq!(*delivered.lock().await, vec!["hello telegram".to_string()]);
    }
}
