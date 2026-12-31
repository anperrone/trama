//! The Slack channel against a fake Slack: real HTTP for the Web API, a real WebSocket for
//! Socket Mode, and the scripted model behind the agent.

#![cfg(feature = "gateway")]
mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::post;
use axum::{Json, Router};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use strands::testing::MockTurn;
use support::{bash, eventually, fixture, settle, text_of};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use trama::config::SlackConfig;
use trama::gateway::slack::{self, Slack};
use trama::gateway::{Chat, Lanes};

#[derive(Default)]
struct Recorded {
    /// How many times a socket URL was requested.
    opens: usize,
    /// Bodies of `chat.postMessage`.
    posts: Vec<Value>,
    /// Envelope ids the client acknowledged.
    acks: Vec<String>,
    /// Requests that came with the wrong token.
    bad_tokens: usize,
}

#[derive(Clone)]
struct FakeSlack {
    recorded: Arc<Mutex<Recorded>>,
    socket_url: String,
}

fn bearer(headers: &HeaderMap) -> &str {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
}

async fn connections_open(State(fake): State<FakeSlack>, headers: HeaderMap) -> Json<Value> {
    let mut recorded = fake.recorded.lock().unwrap();
    if bearer(&headers) != "Bearer xapp-test" {
        recorded.bad_tokens += 1;
        return Json(json!({"ok": false, "error": "invalid_auth"}));
    }
    recorded.opens += 1;
    Json(json!({"ok": true, "url": fake.socket_url}))
}

async fn post_message(State(fake): State<FakeSlack>, headers: HeaderMap, Json(body): Json<Value>) -> Json<Value> {
    let mut recorded = fake.recorded.lock().unwrap();
    if bearer(&headers) != "Bearer xoxb-test" {
        recorded.bad_tokens += 1;
        return Json(json!({"ok": false, "error": "invalid_auth"}));
    }
    recorded.posts.push(body);
    Json(json!({"ok": true}))
}

struct Harnessed {
    fx: support::Fixture,
    recorded: Arc<Mutex<Recorded>>,
    /// Frames to push to the connected client.
    push: mpsc::UnboundedSender<Value>,
}

impl Harnessed {
    fn posts(&self) -> Vec<String> {
        self.recorded.lock().unwrap().posts.iter().map(text_of).collect()
    }

    fn dm(&self, event_id: &str, user: &str, text: &str) {
        let envelope = json!({
            "envelope_id": format!("env-{event_id}"),
            "type": "events_api",
            "accepts_response_payload": false,
            "payload": {
                "type": "event_callback",
                "event_id": event_id,
                "event": {"type": "message", "channel_type": "im", "user": user, "channel": "D1", "text": text, "ts": "1.0"},
            },
        });
        self.push.send(envelope).unwrap();
    }
}

/// Starts the fake Slack and the real channel pointed at it.
async fn start(allowed: &[&str], config: &str) -> Harnessed {
    let fx = fixture(config).await;
    let recorded = Arc::new(Mutex::new(Recorded::default()));

    // Socket Mode: accept connections one after another, greet, relay pushed frames, note acks.
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let socket_url = format!("ws://{}", socket.local_addr().unwrap());
    let (push, mut frames) = mpsc::unbounded_channel::<Value>();
    let acks = recorded.clone();
    tokio::spawn(async move {
        loop {
            let (stream, _) = socket.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            ws.send(Message::Text(json!({"type": "hello"}).to_string().into()))
                .await
                .unwrap();
            loop {
                tokio::select! {
                    Some(frame) = frames.recv() => {
                        let closing = frame["type"] == "disconnect";
                        ws.send(Message::Text(frame.to_string().into())).await.unwrap();
                        if closing { break; }
                    }
                    incoming = ws.next() => match incoming {
                        Some(Ok(Message::Text(text))) => {
                            let ack: Value = serde_json::from_str(text.as_str()).unwrap();
                            acks.lock().unwrap().acks.push(ack["envelope_id"].as_str().unwrap().to_owned());
                        }
                        Some(Ok(_)) => {}
                        _ => break,
                    },
                }
            }
        }
    });

    let api = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_url = format!("http://{}", api.local_addr().unwrap());
    let fake = FakeSlack {
        recorded: recorded.clone(),
        socket_url,
    };
    let router = Router::new()
        .route("/apps.connections.open", post(connections_open))
        .route("/chat.postMessage", post(post_message))
        .with_state(fake);
    tokio::spawn(async move { axum::serve(api, router).await.unwrap() });

    let config = SlackConfig {
        enabled: true,
        allowed_users: allowed.iter().map(|user| (*user).to_owned()).collect(),
        approval_timeout_secs: 5,
        api_url,
        ..SlackConfig::default()
    };
    let client = Arc::new(Slack::new(&config, "xapp-test".to_owned(), "xoxb-test".to_owned()).unwrap());
    let chat = Chat::new(
        Lanes::new(fx.harness.clone()),
        Duration::from_secs(config.approval_timeout_secs),
    );
    tokio::spawn(slack::run(client, chat, config));

    let harnessed = Harnessed { fx, recorded, push };
    eventually("the socket to open", || {
        (harnessed.recorded.lock().unwrap().opens > 0).then_some(())
    })
    .await;
    harnessed
}

#[tokio::test]
async fn a_direct_message_is_acknowledged_and_answered_in_the_same_channel() {
    let slack = start(&["U1"], "").await;
    slack.fx.mock.add_turn(MockTurn::text("hello from trama"));
    slack.dm("Ev1", "U1", "hi there");

    let posts = eventually("the reply", || {
        Some(slack.recorded.lock().unwrap().posts.clone()).filter(|p| !p.is_empty())
    })
    .await;
    assert_eq!(posts, [json!({"channel": "D1", "text": "hello from trama"})]);
    assert_eq!(slack.recorded.lock().unwrap().acks, ["env-Ev1"]);
    assert!(format!("{:?}", slack.fx.mock.requests()[0].messages).contains("hi there"));
    assert_eq!(
        slack.recorded.lock().unwrap().bad_tokens,
        0,
        "each API got its own token"
    );
    // One session per DM channel, on disk like any other.
    assert_eq!(slack.fx.harness.sessions.load("slack-D1").unwrap().len(), 2);
}

#[tokio::test]
async fn strangers_and_redeliveries_never_reach_the_model() {
    let slack = start(&["U1"], "").await;
    slack.fx.mock.add_turn(MockTurn::text("once"));
    slack.dm("Ev1", "U-stranger", "let me in");
    slack.dm("Ev2", "U1", "real question");
    slack.dm("Ev2", "U1", "real question"); // Slack delivering the same event again

    eventually("the reply", || (!slack.posts().is_empty()).then_some(())).await;
    settle().await;
    assert_eq!(slack.posts(), ["once"]);
    assert_eq!(slack.fx.mock.requests().len(), 1);
    assert_eq!(
        slack.recorded.lock().unwrap().acks.len(),
        3,
        "everything is acknowledged, answered or not"
    );
}

#[tokio::test]
async fn nobody_is_allowed_until_listed() {
    let slack = start(&[], "").await;
    slack.dm("Ev1", "U1", "hello?");
    settle().await;
    assert!(slack.posts().is_empty());
    assert_eq!(slack.fx.mock.requests().len(), 0);
}

#[tokio::test]
async fn a_permission_question_is_asked_and_answered_in_the_chat() {
    let slack = start(&["U1"], "[permissions]\ndefault = \"ask\"\n").await;
    let (approved, refused) = (slack.fx.project.join("approved"), slack.fx.project.join("refused"));
    slack.fx.mock.add_turn(bash(format!("touch {}", approved.display())));
    slack.fx.mock.add_turn(MockTurn::text("created it"));
    slack.fx.mock.add_turn(bash(format!("touch {}", refused.display())));
    slack.fx.mock.add_turn(MockTurn::text("left it alone"));

    slack.dm("Ev1", "U1", "create the file");
    let question = eventually("the question", || slack.posts().into_iter().next()).await;
    assert!(
        question.contains("Permission needed") && question.contains("touch"),
        "{question}"
    );
    assert!(!approved.exists(), "nothing runs before the answer");

    slack.dm("Ev2", "U1", "hmm, what is that?");
    eventually("the reminder", || (slack.posts().len() == 2).then_some(())).await;
    assert!(slack.posts()[1].contains("reply yes or no"));
    assert!(!approved.exists());

    slack.dm("Ev3", "U1", "yes");
    eventually("the answer", || {
        slack.posts().iter().any(|post| post == "created it").then_some(())
    })
    .await;
    assert!(approved.exists());

    slack.dm("Ev4", "U1", "now the other one");
    eventually("the second question", || (slack.posts().len() == 4).then_some(())).await;
    slack.dm("Ev5", "U1", "no");
    eventually("the refusal's answer", || {
        slack.posts().iter().any(|post| post == "left it alone").then_some(())
    })
    .await;
    assert!(!refused.exists());
    settle().await;
    assert_eq!(
        slack.fx.mock.requests().len(),
        4,
        "answers to questions are not sent to the model as prompts"
    );
}

#[tokio::test]
async fn the_channel_reconnects_when_slack_refreshes_the_socket() {
    let slack = start(&["U1"], "").await;
    slack
        .push
        .send(json!({"type": "disconnect", "reason": "refresh_requested"}))
        .unwrap();
    eventually("a second connection", || {
        (slack.recorded.lock().unwrap().opens >= 2).then_some(())
    })
    .await;

    slack.fx.mock.add_turn(MockTurn::text("still here"));
    slack.dm("Ev1", "U1", "are you there?");
    eventually("the reply after reconnecting", || {
        slack.posts().iter().any(|post| post == "still here").then_some(())
    })
    .await;
}

#[tokio::test]
async fn new_archives_the_session() {
    let slack = start(&["U1"], "").await;
    slack.fx.mock.add_turn(MockTurn::text("one"));
    slack.fx.mock.add_turn(MockTurn::text("two"));
    slack.dm("Ev1", "U1", "remember 1234");
    eventually("the first reply", || (slack.posts().len() == 1).then_some(())).await;
    slack.dm("Ev2", "U1", "!new");
    eventually("the confirmation", || {
        slack.posts().iter().any(|post| post == "New session.").then_some(())
    })
    .await;
    slack.dm("Ev3", "U1", "what do you remember?");
    eventually("the second reply", || {
        slack.posts().iter().any(|post| post == "two").then_some(())
    })
    .await;

    let second = format!("{:?}", slack.fx.mock.requests()[1].messages);
    assert!(!second.contains("1234"), "{second}");
}
