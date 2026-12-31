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
    #[serde(rename = "type", default)]
    kind: String,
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
            if message.chat.kind != "private" {
                continue;
            }
            if !config.allowed_users.contains(&user.id) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::Lanes;
    use crate::harness::{Harness, LoadOptions};
    use axum::{Json, Router, routing::post};
    use strands::testing::{MockModel, MockTurn};
    use strands::types::{ContentBlock, ToolUseBlock};

    #[tokio::test]
    async fn only_private_allowed_messages_and_approvals_reach_the_agent() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        std::fs::write(dir.join("config.toml"), "[skills]\nenabled = false").unwrap();
        let mut harness = Harness::load(LoadOptions {
            cwd: Some(dir.clone()),
            home: Some(dir.clone()),
            skip_mcp: true,
            config: None,
        })
        .await
        .unwrap();
        let mock = Arc::new(MockModel::new());
        let path = dir.join("approved.txt");
        mock.add_turn(MockTurn::content([ContentBlock::ToolUse(ToolUseBlock::new(
            "write",
            "call",
            json!({"path":path, "content":"approved"}),
        ))]));
        mock.add_turn(MockTurn::text("finished"));
        harness.test_model = Some(mock.clone());
        let chat = Chat::new(Lanes::new(Arc::new(harness)), Duration::from_secs(3));
        let (posts, mut replies) = tokio::sync::mpsc::unbounded_channel();
        let (updates, batches) = tokio::sync::mpsc::channel::<Value>(2);
        let batches = Arc::new(tokio::sync::Mutex::new(batches));
        let app = Router::new()
            .route(
                "/getUpdates",
                post(move || async move {
                    let batch = batches.lock().await.recv().await;
                    Json(json!({"ok":true,"result":batch}))
                }),
            )
            .route(
                "/sendMessage",
                post(move |Json(body): Json<Value>| async move {
                    posts.send(body).unwrap();
                    Json(json!({"ok":true}))
                }),
            )
            .route("/sendChatAction", post(|| async { Json(json!({"ok":true})) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bot = Arc::new(Bot {
            base: format!("http://{}", listener.local_addr().unwrap()),
            http: reqwest::Client::new(),
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let worker = tokio::spawn(run(
            bot,
            chat,
            TelegramConfig {
                allowed_users: vec![1],
                ..Default::default()
            },
        ));
        let message = |id: i64, kind: &str, user: i64, text: &str| {
            json!({
                "update_id":id, "message":{"chat":{"id":1,"type":kind},"from":{"id":user},"text":text}
            })
        };
        updates
            .send(json!([
                message(1, "group", 1, "ignored"),
                message(2, "private", 2, "ignored"),
                message(3, "private", 1, "write")
            ]))
            .await
            .unwrap();
        let question = tokio::time::timeout(Duration::from_secs(5), replies.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(question["text"].as_str().unwrap().contains("Permission needed"));
        updates
            .send(json!([message(4, "group", 1, "no"), message(5, "private", 1, "yes")]))
            .await
            .unwrap();
        let answer = tokio::time::timeout(Duration::from_secs(5), replies.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(answer["text"], "finished");
        assert_eq!(std::fs::read_to_string(path).unwrap(), "approved");
        assert_eq!(mock.requests().len(), 2);
        worker.abort();
        server.abort();
    }
}
