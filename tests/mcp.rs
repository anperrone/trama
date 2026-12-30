//! MCP end to end: a real stdio server (a small Python script), configured through a
//! `.mcp.json` in Claude Code's format, with its tool called by the scripted model.
//! Skipped when `python3` is not installed.

use std::sync::Arc;

use serde_json::json;
use strands::models::Model;
use strands::testing::{MockModel, MockTurn};
use strands::types::{ContentBlock, ToolUseBlock};
use trama::config::Home;
use trama::harness::{AgentSpec, Conversation, Harness, LoadOptions, quiet};
use trama::permissions::DenyApprover;
use trama::workspace::Channel;

fn python_available() -> bool {
    std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

#[tokio::test]
async fn a_server_from_mcp_json_serves_tools_under_the_permission_rules() {
    if !python_available() {
        eprintln!("python3 not found: test skipped");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (home, project) = (root.join("home"), root.join("project"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(project.join(".git")).unwrap();
    // `fake_shout` is allowed by name; nothing else is.
    std::fs::write(
        home.join("config.toml"),
        "[skills]\nclaude_compat = false\n[permissions]\nallow = [\"fake_shout\"]\ndefault = \"deny\"\n",
    )
    .unwrap();
    let server = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/support/fake_mcp.py");
    std::fs::write(
        project.join(".mcp.json"),
        json!({"mcpServers": {
            "fake": {"command": "python3", "args": [server]},
            "broken": {"command": "/nonexistent/mcp-server"},
        }})
        .to_string(),
    )
    .unwrap();
    // A project's .mcp.json starts programs, so it only counts once the project is trusted.
    Home(home.clone()).trust(&project).unwrap();

    let mock = Arc::new(MockModel::new());
    mock.add_turn(MockTurn::content([ContentBlock::ToolUse(ToolUseBlock::new(
        "fake_shout",
        "call-1",
        json!({"text": "hello mcp"}),
    ))]));
    mock.add_turn(MockTurn::text("done"));

    let mut harness = Harness::load(LoadOptions {
        cwd: Some(project),
        home: Some(home),
        config: None,
        skip_mcp: false,
    })
    .await
    .unwrap();
    harness.test_model = Some(mock.clone() as Arc<dyn Model>);
    let harness = Arc::new(harness);
    assert_eq!(harness.mcp.len(), 2);

    let spec = AgentSpec::new(Channel::Headless, Arc::new(DenyApprover));
    let mut conversation = Conversation::open(harness.clone(), "s1", spec).unwrap();
    let outcome = conversation.turn("shout hello", &mut quiet).await.unwrap();
    assert_eq!(outcome.text.trim(), "done");

    let requests = mock.requests();
    let tools: Vec<&str> = requests[0].tool_specs.iter().map(|tool| tool.name.as_str()).collect();
    assert!(
        tools.contains(&"fake_shout"),
        "prefixed with the server name: {tools:?}"
    );
    assert!(
        tools.contains(&"read"),
        "a server that fails to start does not take the others down"
    );
    assert!(
        format!("{:?}", requests[1].messages).contains("HELLO MCP"),
        "the server's answer reached the model"
    );

    conversation.close().await;
    harness.shutdown().await;
}
