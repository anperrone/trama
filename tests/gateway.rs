//! The gateway's lanes and HTTP API, on the scripted model. The HTTP test binds a real socket on
//! loopback and talks to it with a real client.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use strands::models::Model;
use strands::testing::{MockModel, MockTurn};
use trama::gateway::{Lanes, http};
use trama::harness::{Harness, LoadOptions};
use trama::permissions::DenyApprover;
use trama::workspace::Channel;

struct Fixture {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    mock: Arc<MockModel>,
    harness: Arc<Harness>,
}

async fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (home, project) = (root.join("home"), root.join("project"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(project.join(".git")).unwrap();
    std::fs::write(home.join("config.toml"), "[skills]\nclaude_compat = false\n").unwrap();
    let mock = Arc::new(MockModel::new());
    let mut harness = Harness::load(LoadOptions {
        cwd: Some(project),
        home: Some(home.clone()),
        config: None,
        skip_mcp: true,
    })
    .await
    .unwrap();
    harness.test_model = Some(mock.clone() as Arc<dyn Model>);
    Fixture {
        _tmp: tmp,
        home,
        mock,
        harness: Arc::new(harness),
    }
}

async fn send(lanes: &Lanes, key: &str, text: &str) -> String {
    lanes
        .send(key, Channel::Http, Arc::new(DenyApprover), text.to_owned())
        .await
        .unwrap()
}

#[tokio::test]
async fn each_lane_keeps_its_own_history() {
    let fx = fixture().await;
    let lanes = Lanes::new(fx.harness.clone());
    for reply in ["a1", "b1", "a2"] {
        fx.mock.add_turn(MockTurn::text(reply));
    }
    assert_eq!(send(&lanes, "alice", "I am alice").await.trim(), "a1");
    assert_eq!(send(&lanes, "bob", "I am bob").await.trim(), "b1");
    assert_eq!(send(&lanes, "alice", "who am I?").await.trim(), "a2");

    let third = format!("{:?}", fx.mock.requests()[2].messages);
    assert!(third.contains("I am alice") && !third.contains("I am bob"), "{third}");
    assert_eq!(fx.harness.sessions.load("alice").unwrap().len(), 4);
    assert_eq!(fx.harness.sessions.load("bob").unwrap().len(), 2);
}

#[tokio::test]
async fn messages_on_one_lane_run_one_at_a_time_in_order() {
    let fx = fixture().await;
    let lanes = Lanes::new(fx.harness.clone());
    for n in 0..5 {
        fx.mock
            .add_turn(MockTurn::text(format!("answer {n}")).with_delay(Duration::from_millis(20)));
    }
    // Fire all five without waiting; the lane must still answer them in the order they arrived.
    let mut pending = Vec::new();
    for n in 0..5 {
        let lanes = lanes.clone();
        pending.push(tokio::spawn(async move {
            send(&lanes, "chat", &format!("question {n}")).await
        }));
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    for (n, task) in pending.into_iter().enumerate() {
        assert_eq!(task.await.unwrap().trim(), format!("answer {n}"));
    }
    // Each request saw exactly the turns before it: no interleaving.
    for (n, request) in fx.mock.requests().iter().enumerate() {
        assert_eq!(request.messages.len(), 2 * n + 1);
    }
}

#[tokio::test]
async fn reset_archives_the_session_and_starts_clean() {
    let fx = fixture().await;
    let lanes = Lanes::new(fx.harness.clone());
    fx.mock.add_turn(MockTurn::text("one"));
    fx.mock.add_turn(MockTurn::text("two"));
    send(&lanes, "telegram-7", "remember 1234").await;
    lanes.reset("telegram-7").await.unwrap();
    send(&lanes, "telegram-7", "what do you remember?").await;

    let second = format!("{:?}", fx.mock.requests()[1].messages);
    assert!(
        !second.contains("1234"),
        "the new session does not see the old one: {second}"
    );
    let archived: Vec<String> = std::fs::read_dir(fx.home.join("sessions"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("telegram-7-"))
        .collect();
    assert_eq!(archived.len(), 1, "the old transcript is kept under another name");
}

#[tokio::test]
async fn a_lane_that_fails_to_start_reports_and_recovers() {
    let fx = fixture().await;
    // Make the sessions directory unusable, then fix it.
    let sessions = fx.home.join("sessions");
    std::fs::write(&sessions, "not a directory").unwrap();
    let lanes = Lanes::new(fx.harness.clone());
    let failed = lanes
        .send("x", Channel::Http, Arc::new(DenyApprover), "hello".to_owned())
        .await;
    assert!(failed.is_err());

    std::fs::remove_file(&sessions).unwrap();
    fx.mock.add_turn(MockTurn::text("here I am"));
    assert_eq!(send(&lanes, "x", "hello").await.trim(), "here I am");
}

async fn serve(fx: &Fixture, token: Option<&str>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(http::serve(
        listener,
        Lanes::new(fx.harness.clone()),
        token.map(str::to_owned),
    ));
    format!("http://{address}")
}

#[tokio::test]
async fn http_api_answers_and_keeps_sessions_apart() {
    let fx = fixture().await;
    let base = serve(&fx, None).await;
    let client = reqwest::Client::new();
    fx.mock.add_turn(MockTurn::text("hello to you"));
    fx.mock.add_turn(MockTurn::text("another session"));

    assert_eq!(
        client
            .get(format!("{base}/healthz"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "ok"
    );

    let first: Value = client
        .post(format!("{base}/v1/messages"))
        .json(&json!({"text": "hello"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(first, json!({"session": "http-default", "reply": "hello to you"}));

    let second: Value = client
        .post(format!("{base}/v1/messages"))
        .json(&json!({"text": "hey", "session": "../../etc"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        second["session"], "http-------etc",
        "session names cannot reach outside the sessions folder"
    );
    assert_eq!(
        fx.mock.requests()[1].messages.len(),
        1,
        "a different session starts empty"
    );

    let empty = client
        .post(format!("{base}/v1/messages"))
        .json(&json!({"text": "  "}))
        .send()
        .await
        .unwrap();
    assert_eq!(empty.status(), 400);
}

#[tokio::test]
async fn http_api_with_a_token_rejects_everyone_else_before_touching_the_model() {
    let fx = fixture().await;
    let base = serve(&fx, Some("secret")).await;
    let client = reqwest::Client::new();
    let url = format!("{base}/v1/messages");

    let anonymous = client.post(&url).json(&json!({"text": "hello"})).send().await.unwrap();
    assert_eq!(anonymous.status(), 401);
    let wrong = client
        .post(&url)
        .bearer_auth("wrong")
        .json(&json!({"text": "hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), 401);
    assert!(fx.mock.requests().is_empty());

    fx.mock.add_turn(MockTurn::text("welcome"));
    let right = client
        .post(&url)
        .bearer_auth("secret")
        .json(&json!({"text": "hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(right.status(), 200);
    assert_eq!(right.json::<Value>().await.unwrap()["reply"], "welcome");
}
