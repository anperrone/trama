//! What every chat channel shares: a way to answer, splitting of long replies, `/new`, and
//! permission questions asked and answered in the conversation itself.
//!
//! A channel authenticates an incoming message, then hands it to [`Chat::incoming`] with a
//! [`Reply`] that knows how to write back. Telegram and Slack differ only in that.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use tokio::sync::oneshot;

use super::{Lanes, log};
use crate::permissions::{ApprovalRequest, Approver, Decision};
use crate::workspace::Channel;

/// Writes into one conversation of one service.
#[async_trait]
pub trait Reply: Send + Sync + 'static {
    async fn send(&self, text: &str) -> Result<()>;
    /// Shows that the agent is working, where the service has such a thing.
    async fn typing(&self) {}
}

/// Splits a long reply into messages, preferring to break at a line end.
pub fn split_message(text: &str, limit: usize) -> Vec<String> {
    let text = text.trim();
    if text.is_empty() {
        return vec!["(no reply)".to_owned()];
    }
    let mut parts = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    let mut rest = chars.as_slice();
    while rest.len() > limit {
        let window = &rest[..limit];
        let cut = window
            .iter()
            .rposition(|c| *c == '\n')
            .filter(|at| *at > limit / 2)
            .map_or(limit, |at| at + 1);
        parts.push(rest[..cut].iter().collect::<String>().trim_end().to_owned());
        rest = &rest[cut..];
    }
    parts.push(rest.iter().collect());
    parts.retain(|part| !part.trim().is_empty());
    parts
}

/// Permission questions waiting for an answer, by conversation.
#[derive(Default)]
pub struct Pending(Mutex<HashMap<String, oneshot::Sender<Decision>>>);

impl Pending {
    fn ask(&self, key: &str) -> oneshot::Receiver<Decision> {
        let (sender, receiver) = oneshot::channel();
        // A newer question replaces an older one, which then reads as "no".
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.to_owned(), sender);
        receiver
    }

    fn forget(&self, key: &str) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).remove(key);
    }

    pub fn is_waiting(&self, key: &str) -> bool {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).contains_key(key)
    }

    /// Takes `text` as the answer to the conversation's open question. `None` when it is not an
    /// answer (the question stays open); otherwise whether it was a yes.
    pub fn answer(&self, key: &str, text: &str) -> Option<bool> {
        let decision = match text.trim().to_lowercase().as_str() {
            "y" | "yes" | "ok" => Decision::Allow,
            "n" | "no" => Decision::Deny,
            _ => return None,
        };
        let sender = self.0.lock().unwrap_or_else(PoisonError::into_inner).remove(key)?;
        let approved = decision == Decision::Allow;
        let _ = sender.send(decision);
        Some(approved)
    }
}

/// Asks in the conversation and waits for "yes" or "no". No answer in time is a no.
pub struct ChatApprover {
    reply: Arc<dyn Reply>,
    key: String,
    pending: Arc<Pending>,
    timeout: Duration,
    /// One question at a time, so an answer is never matched to the wrong call.
    turn: tokio::sync::Mutex<()>,
}

#[async_trait]
impl Approver for ChatApprover {
    async fn approve(&self, request: &ApprovalRequest) -> Decision {
        let _one_at_a_time = self.turn.lock().await;
        let answer = self.pending.ask(&self.key);
        let question = format!("🔐 Permission needed\n{}\n\nReply yes or no.", request.summary());
        if self.reply.send(&question).await.is_err() {
            self.pending.forget(&self.key);
            return Decision::Deny;
        }
        match tokio::time::timeout(self.timeout, answer).await {
            Ok(Ok(decision)) => decision,
            _ => {
                self.pending.forget(&self.key);
                Decision::Deny
            }
        }
    }

    fn denial_hint(&self) -> &str {
        "the user denied permission in the chat (or did not answer in time)"
    }
}

/// The conversation logic of a chat channel.
pub struct Chat {
    lanes: Arc<Lanes>,
    pending: Arc<Pending>,
    approval_timeout: Duration,
}

impl Chat {
    pub fn new(lanes: Arc<Lanes>, approval_timeout: Duration) -> Arc<Self> {
        Arc::new(Self {
            lanes,
            pending: Arc::new(Pending::default()),
            approval_timeout,
        })
    }

    /// Handles one message from an already authorised sender. Returns as soon as the message is
    /// queued: the agent's answer goes out through `reply` when it is ready, so the channel's
    /// receive loop is free to deliver the next message, which may be the answer to a permission
    /// question asked by this very turn.
    pub async fn incoming(&self, key: &str, channel: Channel, text: String, reply: Arc<dyn Reply>) {
        // While a question is open, the next message is its answer, not a new request.
        if self.pending.is_waiting(key) {
            if self.pending.answer(key, &text).is_none() {
                let _ = reply.send("A permission request is waiting: reply yes or no.").await;
            }
            return;
        }
        match text.trim() {
            "/start" => {
                let greeting = "Hi, I'm trama. Tell me what you need. Send !new to start a fresh session.";
                let _ = reply.send(greeting).await;
                return;
            }
            // Slack keeps a leading slash for its own commands, hence `!new`.
            "/new" | "!new" => {
                let queued = self.lanes.enqueue_reset(key).await;
                tokio::spawn(async move {
                    let result = match queued {
                        Ok(answer) => answer.await,
                        Err(error) => Err(error),
                    };
                    let outcome = result.map_or_else(|e| format!("Error: {e:#}"), |_| "New session.".to_owned());
                    let _ = reply.send(&outcome).await;
                });
                return;
            }
            _ => {}
        }
        let approver = Arc::new(ChatApprover {
            reply: reply.clone(),
            key: key.to_owned(),
            pending: self.pending.clone(),
            timeout: self.approval_timeout,
            turn: tokio::sync::Mutex::new(()),
        });
        // Queue here, in arrival order; only the wait for the answer moves to its own task.
        let answer = match self.lanes.enqueue(key, channel, approver, text).await {
            Ok(answer) => answer,
            Err(error) => {
                let _ = reply.send(&format!("Error: {error:#}")).await;
                return;
            }
        };
        tokio::spawn(async move {
            reply.typing().await;
            let text = match answer.await {
                Ok(text) => text,
                Err(error) => format!("Error: {error:#}"),
            };
            if let Err(error) = reply.send(&text).await {
                log(&format!("reply failed: {error:#}"));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_messages_pass_through_and_empty_ones_are_labelled() {
        assert_eq!(split_message("hello", 10), ["hello"]);
        assert_eq!(split_message("   ", 10), ["(no reply)"]);
    }

    #[test]
    fn long_messages_break_at_line_ends_within_the_limit() {
        let text = format!("{}\n{}\n{}", "a".repeat(30), "b".repeat(30), "c".repeat(30));
        let parts = split_message(&text, 70);
        assert_eq!(
            parts,
            [format!("{}\n{}", "a".repeat(30), "b".repeat(30)), "c".repeat(30)]
        );
        assert!(parts.iter().all(|part| part.chars().count() <= 70));
    }

    #[test]
    fn text_without_line_breaks_is_cut_hard_and_nothing_is_lost() {
        // Multi-byte characters: the cut must fall between characters, never inside one.
        let text = "é".repeat(250);
        let parts = split_message(&text, 100);
        assert_eq!(
            parts.iter().map(|p| p.chars().count()).collect::<Vec<_>>(),
            [100, 100, 50]
        );
        assert_eq!(parts.concat(), text);
    }

    #[tokio::test]
    async fn an_answer_resolves_the_open_question_and_chatter_does_not() {
        let pending = Pending::default();
        assert_eq!(pending.answer("a", "yes"), None, "no question open");
        let waiting = pending.ask("a");
        assert!(pending.is_waiting("a") && !pending.is_waiting("b"));
        assert_eq!(pending.answer("a", "wait, what does it do?"), None);
        assert!(pending.is_waiting("a"), "an unclear reply keeps the question open");
        assert_eq!(pending.answer("a", " Yes "), Some(true));
        assert_eq!(waiting.await.unwrap(), Decision::Allow);
        assert!(!pending.is_waiting("a"));

        let waiting = pending.ask("a");
        assert_eq!(pending.answer("a", "no"), Some(false));
        assert_eq!(waiting.await.unwrap(), Decision::Deny);
    }

    #[tokio::test]
    async fn a_newer_question_cancels_the_older_one() {
        let pending = Pending::default();
        let first = pending.ask("a");
        let _second = pending.ask("a");
        assert!(first.await.is_err(), "the approver reads a dropped question as a no");
    }
}
