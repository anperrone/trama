//! Shared by the channel tests: a harness on Strands' scripted model, in a throwaway home.

#![allow(dead_code, reason = "each test file uses a different part")]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use strands::models::Model;
use strands::testing::{MockModel, MockTurn};
use strands::types::{ContentBlock, ToolUseBlock};
use trama::harness::{Harness, LoadOptions};

pub struct Fixture {
    _tmp: tempfile::TempDir,
    pub home: PathBuf,
    pub project: PathBuf,
    pub mock: Arc<MockModel>,
    pub harness: Arc<Harness>,
}

pub async fn fixture(config: &str) -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (home, project) = (root.join("home"), root.join("project"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(project.join(".git")).unwrap();
    std::fs::write(
        home.join("config.toml"),
        format!("{config}\n[skills]\nclaude_compat = false\n"),
    )
    .unwrap();
    let mock = Arc::new(MockModel::new());
    let mut harness = Harness::load(LoadOptions {
        cwd: Some(project.clone()),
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
        project,
        mock,
        harness: Arc::new(harness),
    }
}

/// A scripted model turn that runs a shell command.
pub fn bash(command: String) -> MockTurn {
    MockTurn::content([ContentBlock::ToolUse(ToolUseBlock::new(
        "bash",
        "call-bash",
        json!({"mode": "execute", "command": command}),
    ))])
}

/// Waits until `ready` yields a value, failing the test after a few seconds.
pub async fn eventually<T>(what: &str, mut ready: impl FnMut() -> Option<T>) -> T {
    for _ in 0..300 {
        if let Some(value) = ready() {
            return value;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {what}");
}

/// Gives things that should NOT happen a moment to happen anyway.
pub async fn settle() {
    tokio::time::sleep(Duration::from_millis(250)).await;
}

pub fn text_of(value: &Value) -> String {
    value["text"].as_str().unwrap_or_default().to_owned()
}
