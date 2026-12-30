//! Slack channel over Socket Mode: the gateway opens a WebSocket to Slack, so nothing has to be
//! reachable from the internet. Direct messages only, from an allow-list of members.
//!
//! Slack app setup: enable Socket Mode, create an app-level token with `connections:write`,
//! subscribe the bot to the `message.im` event, and give it the `im:history` and `chat:write`
//! scopes.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use super::chat::{Chat, Reply, split_message};
use super::log;
use crate::config::{SlackConfig, secret};
use crate::workspace::Channel;

/// Slack truncates long messages; stay well inside the limit for one `text` field.
const MAX_MESSAGE_CHARS: usize = 3500;
/// How many recent event ids to remember, to drop events Slack delivers twice.
const REMEMBERED_EVENTS: usize = 500;

pub struct Slack {
    http: reqwest::Client,
    api_url: String,
    app_token: String,
    bot_token: String,
}

impl Slack {
    pub fn from_env(config: &SlackConfig) -> Result<Self> {
        Self::new(
            config,
            secret(&config.app_token_env, "Slack app-level token, xapp-...")?,
            secret(&config.bot_token_env, "Slack bot token, xoxb-...")?,
        )
    }

    pub fn new(config: &SlackConfig, app_token: String, bot_token: String) -> Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder().timeout(Duration::from_secs(30)).build()?,
            api_url: config.api_url.trim_end_matches('/').to_owned(),
            app_token,
            bot_token,
        })
    }

    async fn call(&self, method: &str, token: &str, body: Option<Value>) -> Result<Value> {
        let mut request = self.http.post(format!("{}/{method}", self.api_url)).bearer_auth(token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let payload: Value = request
            .send()
            .await
            .map_err(|error| anyhow!("slack {method}: {error}"))?
            .json()
            .await
            .map_err(|error| anyhow!("slack {method}: {error}"))?;
        if payload["ok"].as_bool() != Some(true) {
            bail!(
                "slack {method}: {}",
                payload["error"].as_str().unwrap_or("unknown error")
            );
        }
        Ok(payload)
    }

    /// Asks Slack for a fresh WebSocket URL. Each URL is good for one connection.
    async fn socket_url(&self) -> Result<String> {
        let payload = self.call("apps.connections.open", &self.app_token, None).await?;
        payload["url"]
            .as_str()
            .map(str::to_owned)
            .context("slack apps.connections.open: no url in the response")
    }

    pub async fn post(&self, channel: &str, text: &str) -> Result<()> {
        for part in split_message(text, MAX_MESSAGE_CHARS) {
            let body = json!({"channel": channel, "text": part});
            self.call("chat.postMessage", &self.bot_token, Some(body)).await?;
        }
        Ok(())
    }
}

struct SlackReply {
    slack: Arc<Slack>,
    channel: String,
}

#[async_trait]
impl Reply for SlackReply {
    async fn send(&self, text: &str) -> Result<()> {
        self.slack.post(&self.channel, text).await
    }
}

/// A direct message a person typed, as `(user, channel, text)`. Everything else is `None`:
/// channel messages, edits and joins (they carry a `subtype`), and anything a bot posted, which
/// includes our own replies.
pub fn direct_message(event: &Value) -> Option<(&str, &str, &str)> {
    let field = |name: &str| event.get(name).and_then(Value::as_str);
    if field("type") != Some("message") || field("channel_type") != Some("im") {
        return None;
    }
    if event.get("subtype").is_some() || event.get("bot_id").is_some() {
        return None;
    }
    let text = field("text").filter(|text| !text.trim().is_empty())?;
    Some((field("user")?, field("channel")?, text))
}

/// Whether event `id` was seen before; remembers it either way.
fn seen_before(seen: &mut VecDeque<String>, id: &str) -> bool {
    if seen.iter().any(|known| known == id) {
        return true;
    }
    if seen.len() == REMEMBERED_EVENTS {
        seen.pop_front();
    }
    seen.push_back(id.to_owned());
    false
}

/// One WebSocket connection, until Slack asks for a refresh or the socket drops.
async fn connection(
    slack: &Arc<Slack>,
    chat: &Arc<Chat>,
    config: &SlackConfig,
    seen: &mut VecDeque<String>,
) -> Result<()> {
    let url = slack.socket_url().await?;
    let (socket, _) = tokio_tungstenite::connect_async(url.as_str())
        .await
        .map_err(|error| anyhow!("slack websocket: {error}"))?;
    let (mut write, mut read) = socket.split();
    while let Some(frame) = read.next().await {
        let text = match frame.map_err(|error| anyhow!("slack websocket: {error}"))? {
            Message::Text(text) => text,
            Message::Close(_) => return Ok(()),
            _ => continue,
        };
        let Ok(envelope) = serde_json::from_str::<Value>(text.as_str()) else {
            continue;
        };
        // Acknowledge first: Slack redelivers whatever is not acknowledged quickly, and the
        // agent's answer can take minutes.
        if let Some(id) = envelope["envelope_id"].as_str() {
            let ack = json!({"envelope_id": id}).to_string();
            write
                .send(Message::Text(ack.into()))
                .await
                .map_err(|error| anyhow!("slack websocket: {error}"))?;
        }
        match envelope["type"].as_str() {
            Some("hello") => log("slack: connected"),
            // Slack rotates connections every few hours; reconnecting is the normal path.
            Some("disconnect") => return Ok(()),
            Some("events_api") => {
                let payload = &envelope["payload"];
                if payload["event_id"].as_str().is_some_and(|id| seen_before(seen, id)) {
                    continue;
                }
                let Some((user, channel, text)) = direct_message(&payload["event"]) else {
                    continue;
                };
                if !config.allowed_users.iter().any(|allowed| allowed == user) {
                    log(&format!(
                        "slack: ignored a message from member {user} (not in allowed_users)"
                    ));
                    continue;
                }
                let reply = Arc::new(SlackReply {
                    slack: slack.clone(),
                    channel: channel.to_owned(),
                });
                chat.incoming(&format!("slack-{channel}"), Channel::Slack, text.to_owned(), reply)
                    .await;
            }
            _ => {}
        }
    }
    Ok(())
}

pub async fn run(slack: Arc<Slack>, chat: Arc<Chat>, config: SlackConfig) {
    // More than one TLS backend is linked in; say which one the WebSocket uses. An error only
    // means a default was already chosen.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let mut seen = VecDeque::new();
    let mut failures: u32 = 0;
    loop {
        match connection(&slack, &chat, &config, &mut seen).await {
            Ok(()) => failures = 0,
            Err(error) => {
                failures += 1;
                log(&format!("{error:#}"));
                // Back off on repeated failures (a revoked token, say), up to a minute.
                tokio::time::sleep(Duration::from_secs(u64::from(failures.min(12)) * 5)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dm() -> Value {
        json!({"type": "message", "channel_type": "im", "user": "U1", "channel": "D1", "text": "hello", "ts": "1.2"})
    }

    #[test]
    fn a_typed_direct_message_is_accepted() {
        assert_eq!(direct_message(&dm()), Some(("U1", "D1", "hello")));
    }

    #[test]
    fn everything_else_is_dropped() {
        let with = |key: &str, value: Value| {
            let mut event = dm();
            event[key] = value;
            event
        };
        assert_eq!(
            direct_message(&with("channel_type", json!("channel"))),
            None,
            "public channel"
        );
        assert_eq!(
            direct_message(&with("subtype", json!("message_changed"))),
            None,
            "an edit"
        );
        assert_eq!(
            direct_message(&with("bot_id", json!("B1"))),
            None,
            "a bot, possibly ourselves"
        );
        assert_eq!(direct_message(&with("text", json!("   "))), None, "empty");
        assert_eq!(direct_message(&with("type", json!("reaction_added"))), None);
        assert_eq!(
            direct_message(&json!({"type": "message", "channel_type": "im", "text": "x"})),
            None,
            "no sender"
        );
    }

    #[test]
    fn duplicate_events_are_recognised_within_the_window() {
        let mut seen = VecDeque::new();
        assert!(!seen_before(&mut seen, "Ev1"));
        assert!(seen_before(&mut seen, "Ev1"));
        for n in 0..REMEMBERED_EVENTS {
            seen_before(&mut seen, &format!("other-{n}"));
        }
        assert!(
            !seen_before(&mut seen, "Ev1"),
            "old ids are forgotten, so memory stays bounded"
        );
        assert_eq!(seen.len(), REMEMBERED_EVENTS);
    }
}
