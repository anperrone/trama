//! The always-on side: one long-running process that owns the channels (Telegram, Slack, local
//! HTTP), the heartbeat, and a persistent session per conversation.
//!
//! Each conversation gets a *lane*: a queue with one worker that owns the agent. Messages for the
//! same conversation run strictly one after another; different conversations run in parallel.
//! That removes the whole class of bugs where two messages race on one history.

pub mod chat;
pub mod http;
pub mod slack;
pub mod telegram;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use tokio::sync::{Mutex, mpsc, oneshot};

use crate::harness::{AgentSpec, Conversation, Harness, quiet};
use crate::permissions::{Approver, DenyApprover};
use crate::session::sanitize_id;
use crate::workspace::Channel;

pub use chat::{Chat, Pending, Reply, split_message};

/// The token an idle heartbeat answers with; such an answer is not forwarded to anyone.
pub const HEARTBEAT_OK: &str = "HEARTBEAT_OK";

enum Job {
    Turn {
        text: String,
        reply: oneshot::Sender<Result<String>>,
    },
    Reset(oneshot::Sender<Result<()>>),
}

struct Lane {
    sender: mpsc::Sender<Job>,
    worker: tokio::task::JoinHandle<()>,
}

type Workers = Mutex<HashMap<String, Lane>>;

/// Routes messages to per-conversation workers.
pub struct Lanes {
    harness: Arc<Harness>,
    lanes: Arc<Workers>,
}

impl Lanes {
    pub fn new(harness: Arc<Harness>) -> Arc<Self> {
        Arc::new(Self {
            harness,
            lanes: Arc::default(),
        })
    }

    /// Queues `text` on the lane `key` and waits for the agent's answer. The lane, and its
    /// session on disk, are created on first use; `channel` and `approver` are fixed then.
    pub async fn send(&self, key: &str, channel: Channel, approver: Arc<dyn Approver>, text: String) -> Result<String> {
        self.enqueue(key, channel, approver, text).await?.await
    }

    /// Queues `text` and returns at once with a future for the answer. Messages are answered in
    /// the order they were queued, so callers that care about order queue before they spawn.
    pub async fn enqueue(
        &self,
        key: &str,
        channel: Channel,
        approver: Arc<dyn Approver>,
        text: String,
    ) -> Result<impl Future<Output = Result<String>> + Send + 'static + use<>> {
        let key = sanitize_id(key);
        let (reply, answer) = oneshot::channel();
        let mut lanes = self.lanes.lock().await;
        if lanes.get(&key).is_some_and(|lane| lane.sender.is_closed()) {
            lanes.remove(&key);
        }
        let lane = lanes.entry(key.clone()).or_insert_with(|| {
            spawn_lane(
                self.harness.clone(),
                Arc::downgrade(&self.lanes),
                key.clone(),
                channel,
                approver,
            )
        });
        // Never wait here: the receive loop must stay free to deliver approvals.
        lane.sender
            .try_send(Job::Turn { text, reply })
            .map_err(|_| anyhow!("session `{key}` has too many messages waiting; try again in a moment"))?;
        Ok(async move {
            answer
                .await
                .map_err(|_| anyhow!("session `{key}` closed without answering"))?
        })
    }

    /// Archives the transcript in queue order, so the next message starts a fresh session.
    pub async fn reset(&self, key: &str) -> Result<()> {
        self.enqueue_reset(key).await?.await
    }

    async fn enqueue_reset(&self, key: &str) -> Result<impl Future<Output = Result<()>> + Send + 'static + use<>> {
        let key = sanitize_id(key);
        let lanes = self.lanes.lock().await;
        let (reply, answer) = oneshot::channel();
        if let Some(lane) = lanes.get(&key).filter(|lane| !lane.sender.is_closed()) {
            lane.sender
                .try_send(Job::Reset(reply))
                .map_err(|_| anyhow!("session `{key}` is busy; try again"))?;
        } else {
            self.harness.sessions.archive(&key)?;
            let _ = reply.send(Ok(()));
        }
        Ok(async move { answer.await.context("session closed during reset")? })
    }

    async fn shutdown(&self) {
        let workers = std::mem::take(&mut *self.lanes.lock().await);
        for lane in workers.values() {
            lane.worker.abort();
        }
        for lane in workers.into_values() {
            let _ = lane.worker.await;
        }
    }
}

fn spawn_lane(
    harness: Arc<Harness>,
    lanes: std::sync::Weak<Workers>,
    key: String,
    channel: Channel,
    approver: Arc<dyn Approver>,
) -> Lane {
    let (sender, mut queue) = mpsc::channel::<Job>(32);
    let idle = Duration::from_secs(harness.config.gateway.idle_timeout_secs.unwrap_or(1800));
    let worker = tokio::spawn(async move {
        let mut conversation: Option<Conversation> = None;
        loop {
            let (text, reply) = match tokio::time::timeout(idle, queue.recv()).await {
                Ok(Some(Job::Turn { text, reply })) => (text, reply),
                Ok(Some(Job::Reset(reply))) => {
                    if let Some(previous) = conversation.take() {
                        previous.close().await;
                    }
                    let _ = reply.send(harness.sessions.archive(&key).map(|_| ()));
                    continue;
                }
                Ok(None) => break,
                Err(_) => {
                    let Some(lanes) = lanes.upgrade() else { break };
                    let mut lanes = lanes.lock().await;
                    // Enqueue and eviction share the lock, so a just-arrived job cannot be lost.
                    if !queue.is_empty() {
                        continue;
                    }
                    lanes.remove(&key);
                    break;
                }
            };
            if conversation.is_none() {
                let spec = AgentSpec::new(channel.clone(), approver.clone());
                match Conversation::open(harness.clone(), &key, spec) {
                    Ok(opened) => conversation = Some(opened),
                    Err(error) => {
                        let _ = reply.send(Err(error));
                        continue;
                    }
                }
            }
            let Some(active) = conversation.as_mut() else { continue };
            let outcome = active.turn(&text, &mut quiet).await.map(|outcome| outcome.text);
            let _ = reply.send(outcome);
        }
        if let Some(conversation) = conversation {
            conversation.close().await;
        }
    });
    Lane { sender, worker }
}

pub fn heartbeat_prompt(tasks: &str) -> String {
    format!(
        "Heartbeat. Work through the checklist below (from HEARTBEAT.md). If nothing needs the user's attention, reply \
         with exactly {HEARTBEAT_OK} and nothing else. Otherwise reply with a short message for the user saying what \
         needs attention.\n\n{tasks}"
    )
}

/// Whether a heartbeat answer is worth forwarding.
pub fn heartbeat_needs_attention(reply: &str) -> bool {
    let reply = reply.trim();
    !reply.is_empty() && reply != HEARTBEAT_OK
}

async fn heartbeat(harness: Arc<Harness>, lanes: Arc<Lanes>, bot: Option<Arc<telegram::Bot>>) {
    let config = &harness.config.gateway.heartbeat;
    let mut timer = tokio::time::interval(Duration::from_secs(config.every_minutes * 60));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    timer.tick().await; // the first tick fires at once; start one interval from now
    loop {
        timer.tick().await;
        // An empty checklist costs nothing: no model call.
        let Some(tasks) = harness.workspace.heartbeat_tasks() else {
            continue;
        };
        let reply = lanes
            .send(
                "heartbeat",
                Channel::Heartbeat,
                Arc::new(DenyApprover),
                heartbeat_prompt(&tasks),
            )
            .await;
        match reply {
            Ok(reply) if heartbeat_needs_attention(&reply) => match (&bot, config.notify_chat_id) {
                (Some(bot), Some(chat)) => {
                    if let Err(error) = bot.send(chat, &reply).await {
                        log(&format!("heartbeat: sending to Telegram failed: {error}"));
                    }
                }
                _ => log(&format!("heartbeat: {}", reply.trim())),
            },
            Ok(_) => {}
            Err(error) => log(&format!("heartbeat: {error:#}")),
        }
    }
}

pub(crate) fn log(message: &str) {
    eprintln!("[{}] {message}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"));
}

/// Runs the gateway until Ctrl-C.
pub async fn run(harness: Arc<Harness>) -> Result<()> {
    let config = harness.config.gateway.clone();
    let any = [
        config.telegram.enabled,
        config.slack.enabled,
        config.http.enabled,
        config.heartbeat.enabled,
    ];
    if !any.contains(&true) {
        bail!(
            "no channel enabled: set `enabled = true` under gateway.telegram, gateway.slack, gateway.http or \
             gateway.heartbeat in {}",
            harness.home.config_file().display()
        );
    }
    let lanes = Lanes::new(harness.clone());
    let mut tasks = tokio::task::JoinSet::new();

    let bot = if config.telegram.enabled {
        Some(Arc::new(telegram::Bot::from_env(&config.telegram)?))
    } else {
        None
    };
    if let Some(bot) = &bot {
        if config.telegram.allowed_users.is_empty() {
            log("telegram: allowed_users is empty, nobody can message the agent");
        }
        log("telegram: listening");
        let chat = Chat::new(
            lanes.clone(),
            Duration::from_secs(config.telegram.approval_timeout_secs),
        );
        tasks.spawn(telegram::run(bot.clone(), chat, config.telegram.clone()));
    }
    if config.slack.enabled {
        let slack = Arc::new(slack::Slack::from_env(&config.slack)?);
        if config.slack.allowed_users.is_empty() {
            log("slack: allowed_users is empty, nobody can message the agent");
        }
        log("slack: connecting");
        let chat = Chat::new(lanes.clone(), Duration::from_secs(config.slack.approval_timeout_secs));
        tasks.spawn(slack::run(slack, chat, config.slack.clone()));
    }
    if config.http.enabled {
        let token = http::token(&config.http)?;
        let listener = http::bind(&config.http).await?;
        anyhow::ensure!(
            token.is_some() || listener.local_addr()?.ip().is_loopback(),
            "non-loopback HTTP requires a token"
        );
        log(&format!("http: listening on {}", config.http.bind));
        tasks.spawn(http::serve(listener, lanes.clone(), token));
    }
    if config.heartbeat.enabled {
        log(&format!("heartbeat: every {} minutes", config.heartbeat.every_minutes));
        tasks.spawn(heartbeat(harness.clone(), lanes.clone(), bot.clone()));
    }

    tokio::select! {
        _ = tokio::signal::ctrl_c() => log("shutting down"),
        Some(ended) = tasks.join_next() => log(&format!("a channel stopped: {ended:?}")),
    }
    tasks.shutdown().await;
    lanes.shutdown().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::LoadOptions;
    use strands::testing::{MockModel, MockTurn};

    #[tokio::test]
    async fn another_lane_can_finish_while_one_is_busy_and_shutdown_releases_both() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join("config.toml"), "[skills]\nenabled = false").unwrap();
        let mut harness = Harness::load(LoadOptions {
            home: Some(root.clone()),
            cwd: Some(root),
            skip_mcp: true,
            config: None,
        })
        .await
        .unwrap();
        let mock = Arc::new(MockModel::new());
        mock.add_turn(MockTurn::text("slow").with_delay(Duration::from_secs(60)));
        mock.add_turn(MockTurn::text("fast"));
        harness.test_model = Some(mock.clone());
        let lanes = Lanes::new(Arc::new(harness));
        let waiting = lanes
            .enqueue("slow", Channel::Http, Arc::new(DenyApprover), "one".into())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while mock.requests().is_empty() {
                tokio::task::yield_now().await;
            }
            let fast = lanes
                .send("fast", Channel::Http, Arc::new(DenyApprover), "two".into())
                .await
                .unwrap();
            assert_eq!(fast.trim(), "fast");
            lanes.shutdown().await;
            assert!(waiting.await.is_err());
        })
        .await
        .unwrap();
        assert!(lanes.lanes.lock().await.is_empty());
    }

    #[test]
    fn only_a_real_message_is_forwarded() {
        assert!(!heartbeat_needs_attention("HEARTBEAT_OK"));
        assert!(!heartbeat_needs_attention("  HEARTBEAT_OK\n"));
        assert!(heartbeat_needs_attention("CI failed, not HEARTBEAT_OK"));
        assert!(!heartbeat_needs_attention(""));
        assert!(heartbeat_needs_attention("CI is red on main."));
    }
}
