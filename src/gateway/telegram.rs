//! Telegram channel: long polling, an allow-list of users, one session per chat.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use super::chat::{Chat, Reply, split_message};
use super::log;
use crate::config::{TelegramConfig, secret};
use crate::workspace::Channel;

/// Telegram refuses messages over 4096 characters.
const MAX_MESSAGE_CHARS: usize = 4000;
const POLL_SECONDS: u64 = 50;

pub struct Bot {
    http: reqwest::Client,
    /// `https://api.telegram.org/bot<token>`. Holds the token: never log it.
    base: String,
}

#[derive(Debug, Deserialize)]
struct Update {
    update_id: i64,
    message: Option<Incoming>,
}

#[derive(Debug, Deserialize)]
struct Incoming {
    chat: ChatRef,
    from: Option<User>,
    text: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChatRef {
    id: i64,
}

#[derive(Debug, Deserialize)]
struct User {
    id: i64,
}

impl Bot {
    pub fn from_env(config: &TelegramConfig) -> Result<Self> {
        let token = secret(&config.token_env, "Telegram bot token")?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(POLL_SECONDS + 15))
            .build()?;
        Ok(Self {
            http,
            base: format!("https://api.telegram.org/bot{token}"),
        })
    }

    async fn call(&self, method: &str, body: Value) -> Result<Value> {
        let response = self
            .http
            .post(format!("{}/{method}", self.base))
            .json(&body)
            .send()
            .await
            // The URL contains the token, so it must not end up in an error message.
            .map_err(|error| anyhow!("telegram {method}: {}", error.without_url()))?;
        let payload: Value = response
            .json()
            .await
            .map_err(|error| anyhow!("telegram {method}: {}", error.without_url()))?;
        if payload["ok"].as_bool() != Some(true) {
            bail!(
                "telegram {method}: {}",
                payload["description"].as_str().unwrap_or("unknown error")
            );
        }
        Ok(payload["result"].clone())
    }

    async fn updates(&self, offset: i64) -> Result<Vec<Update>> {
        let result = self
            .call(
                "getUpdates",
                json!({"offset": offset, "timeout": POLL_SECONDS, "allowed_updates": ["message"]}),
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    pub async fn send(&self, chat: i64, text: &str) -> Result<()> {
        for part in split_message(text, MAX_MESSAGE_CHARS) {
            self.call("sendMessage", json!({"chat_id": chat, "text": part})).await?;
        }
        Ok(())
    }
}

struct TelegramReply {
    bot: Arc<Bot>,
    chat: i64,
}

#[async_trait]
impl Reply for TelegramReply {
    async fn send(&self, text: &str) -> Result<()> {
        self.bot.send(self.chat, text).await
    }

    async fn typing(&self) {
        let body = json!({"chat_id": self.chat, "action": "typing"});
        let _ = self.bot.call("sendChatAction", body).await;
    }
}

pub async fn run(bot: Arc<Bot>, chat: Arc<Chat>, config: TelegramConfig) {
    let mut offset = 0;
    loop {
        let updates = match bot.updates(offset).await {
            Ok(updates) => updates,
            Err(error) => {
                log(&format!("{error}"));
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
        };
        for update in updates {
            offset = offset.max(update.update_id + 1);
            let Some(message) = update.message else { continue };
            let (Some(text), Some(user)) = (message.text, message.from) else {
                continue;
            };
            if !config.allowed_users.contains(&user.id) {
                // Say nothing to strangers; the owner finds their id in the log.
                log(&format!(
                    "telegram: ignored a message from user {} (not in allowed_users)",
                    user.id
                ));
                continue;
            }
            let reply = Arc::new(TelegramReply {
                bot: bot.clone(),
                chat: message.chat.id,
            });
            let key = format!("telegram-{}", message.chat.id);
            chat.incoming(&key, Channel::Telegram, text, reply).await;
        }
    }
}
