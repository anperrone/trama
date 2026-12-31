//! End-to-end tests of the assembled agent, on Strands' scripted `MockModel`: no network, no keys.
//! Everything except the model is real: tools, permission gate, hooks, skills, transcript.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::json;
use strands::models::Model;
use strands::testing::{MockModel, MockTurn};
use strands::types::{ContentBlock, ToolUseBlock};
use trama::harness::{AgentSpec, Conversation, Harness, LoadOptions, TurnEvent, quiet};
use trama::permissions::{Approver, DenyApprover, YoloApprover};
use trama::workspace::Channel;

struct Fixture {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    project: PathBuf,
    mock: Arc<MockModel>,
}

impl Fixture {
    fn new(config: &str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        // Canonical, so paths compare equal on systems where the temp dir is a symlink.
        let root = tmp.path().canonicalize().unwrap();
        let (home, project) = (root.join("home"), root.join("project"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(project.join(".git")).unwrap();
        // Keep the developer's own ~/.claude/skills out of the tests.
        let config = format!("{config}\n[skills]\nclaude_compat = false\n");
        std::fs::write(home.join("config.toml"), config).unwrap();
        Self {
            _tmp: tmp,
            home,
            project,
            mock: Arc::new(MockModel::new()),
        }
    }

    async fn harness(&self) -> Arc<Harness> {
        let mut harness = Harness::load(LoadOptions {
            cwd: Some(self.project.clone()),
            home: Some(self.home.clone()),
            config: None,
            skip_mcp: true,
        })
        .await
        .unwrap();
        harness.test_model = Some(self.mock.clone() as Arc<dyn Model>);
        Arc::new(harness)
    }

    async fn conversation(&self, id: &str, approver: Arc<dyn Approver>) -> Conversation {
        Conversation::open(self.harness().await, id, spec(approver)).unwrap()
    }

    fn script(&self, turns: impl IntoIterator<Item = MockTurn>) {
        for turn in turns {
            self.mock.add_turn(turn);
        }
    }

    /// Everything the model was sent in request `index`, as text.
    fn request(&self, index: usize) -> String {
        format!("{:?}", self.mock.requests()[index].messages)
    }
}

fn spec(approver: Arc<dyn Approver>) -> AgentSpec {
    AgentSpec::new(Channel::Headless, approver)
}

fn tool_use(name: &str, input: serde_json::Value) -> MockTurn {
    MockTurn::content([ContentBlock::ToolUse(ToolUseBlock::new(
        name,
        format!("call-{name}"),
        input,
    ))])
}

fn bash(command: String) -> MockTurn {
    tool_use("bash", json!({"mode": "execute", "command": command}))
}

fn abs(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[derive(Default)]
struct Recorder {
    text: String,
    tools: Vec<(String, bool)>,
}

impl Recorder {
    fn record(&mut self, event: TurnEvent<'_>) {
        match event {
            TurnEvent::Text(delta) => self.text.push_str(delta),
            TurnEvent::ToolEnd { name, ok } => self.tools.push((name.to_owned(), ok)),
            TurnEvent::ToolStart { .. } => {}
        }
    }
}

#[tokio::test]
async fn an_allowed_tool_runs_and_its_result_reaches_the_model() {
    let fx = Fixture::new("[permissions]\nallow = [\"read\"]\n");
    let file = fx.project.join("notes.txt");
    std::fs::write(&file, "the secret is 42\n").unwrap();
    fx.script([
        tool_use("read", json!({"path": abs(&file)})),
        MockTurn::text("The number is 42."),
    ]);

    let mut conversation = fx.conversation("s1", Arc::new(DenyApprover)).await;
    let mut sink = Recorder::default();
    let outcome = conversation
        .turn("what number is in notes.txt?", &mut |event| sink.record(event))
        .await
        .unwrap();

    assert_eq!(outcome.text.trim(), "The number is 42.");
    assert_eq!(sink.text, "The number is 42.");
    assert_eq!(sink.tools, [("read".to_owned(), true)]);
    assert!(
        fx.request(1).contains("the secret is 42"),
        "the file content went back to the model"
    );
}

#[tokio::test]
#[cfg(unix)]
async fn newly_created_agent_data_is_private() {
    use std::os::unix::fs::PermissionsExt;
    use trama::config::Home;
    use trama::harness::init_home;
    use trama::workspace::Workspace;
    let tmp = tempfile::tempdir().unwrap();
    let home = Home(tmp.path().join("private"));
    let workspace = Workspace::new(home.default_workspace());
    let mut paths = init_home(&home, &workspace).unwrap();
    home.trust(tmp.path()).unwrap();
    paths.push(home.0.join("trusted.json"));
    let store = trama::session::SessionStore::new(home.sessions_dir());
    paths.push(store.open("test", tmp.path(), "local/test").unwrap().path().to_owned());
    for path in paths {
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600, "{path:?}");
    }
    for dir in [
        home.0.clone(),
        home.sessions_dir(),
        home.default_workspace(),
        workspace.dir().join("memory"),
    ] {
        assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o700, "{dir:?}");
    }
}

#[tokio::test]
async fn recursive_search_observes_file_exclusions() {
    let fx = Fixture::new("[permissions]\ndeny = ['read(private.txt)']\n");
    std::fs::write(fx.project.join("public.txt"), "sample public").unwrap();
    std::fs::write(fx.project.join("private.txt"), "sample private").unwrap();
    fx.script([
        tool_use("grep", json!({"pattern":"sample"})),
        tool_use("glob", json!({"pattern":"*.txt"})),
        MockTurn::text("done"),
    ]);
    let mut conversation = fx.conversation("search", Arc::new(DenyApprover)).await;
    conversation.turn("search", &mut quiet).await.unwrap();
    let transcript = fx.request(2);
    assert!(
        transcript.contains("sample public") && transcript.matches("public.txt").count() >= 2,
        "{transcript}"
    );
    assert!(!transcript.contains("private.txt"));
}

#[tokio::test]
async fn an_uncovered_call_is_denied_without_a_terminal_and_never_runs() {
    let fx = Fixture::new("[permissions]\nallow = [\"read\"]\n");
    let marker = fx.project.join("marker");
    fx.script([bash(format!("touch {}", abs(&marker))), MockTurn::text("I could not.")]);

    let mut conversation = fx.conversation("s1", Arc::new(DenyApprover)).await;
    conversation.turn("create the file", &mut quiet).await.unwrap();

    assert!(!marker.exists(), "the command must not have run");
    assert!(
        fx.request(1).contains("allow rule"),
        "the model is told why: {}",
        fx.request(1)
    );
}

#[tokio::test]
async fn a_deny_rule_holds_even_in_yolo_mode() {
    let fx = Fixture::new("[permissions]\ndeny = [\"bash(touch *)\"]\n");
    let (blocked, allowed) = (fx.project.join("blocked"), fx.project.join("allowed"));
    fx.script([
        bash(format!("touch {}", abs(&blocked))),
        bash(format!("echo ok && touch {}", abs(&blocked))),
        bash(format!("printf x > {}", abs(&allowed))),
        MockTurn::text("done"),
    ]);

    let mut conversation = fx.conversation("s1", Arc::new(YoloApprover)).await;
    conversation.turn("go", &mut quiet).await.unwrap();

    assert!(!blocked.exists(), "denied directly and inside a chain");
    assert!(allowed.exists(), "yolo approves what no deny rule covers");
}

#[tokio::test]
async fn plan_mode_refuses_writes_and_says_so() {
    let fx = Fixture::new("[permissions]\ndefault = \"allow\"\n");
    let target = fx.project.join("out.txt");
    fx.script([
        tool_use("write", json!({"path": abs(&target), "content": "x"})),
        MockTurn::text("Here is the plan."),
        tool_use("write", json!({"path": abs(&target), "content": "x"})),
        MockTurn::text("Written."),
    ]);

    let mut conversation = fx.conversation("s1", Arc::new(YoloApprover)).await;
    conversation.set_plan_mode(true);
    conversation.turn("add out.txt", &mut quiet).await.unwrap();
    assert!(!target.exists());
    assert!(
        fx.request(0).contains("Plan mode is on"),
        "the model is told it is planning"
    );
    assert!(fx.request(1).contains("plan"), "and why the write was refused");

    conversation.set_plan_mode(false);
    conversation.turn("ok, go ahead", &mut quiet).await.unwrap();
    assert!(target.exists());
}

#[tokio::test]
async fn the_agent_may_write_its_memory_without_any_rule() {
    let fx = Fixture::new("[permissions]\ndefault = \"deny\"\n");
    let harness = fx.harness().await;
    harness.workspace.init().unwrap();
    let memory = harness.workspace.memory_file();
    fx.script([
        tool_use("write", json!({"path": abs(&memory), "content": "- prefers Rust\n"})),
        MockTurn::text("noted"),
    ]);

    let mut conversation = Conversation::open(harness, "s1", spec(Arc::new(DenyApprover))).unwrap();
    conversation
        .turn("remember that I prefer Rust", &mut quiet)
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&memory).unwrap(), "- prefers Rust\n");
}

#[tokio::test]
async fn the_transcript_matches_the_history_and_a_new_process_resumes_it() {
    let fx = Fixture::new("[permissions]\nallow = [\"read\"]\n");
    let file = fx.project.join("a.txt");
    std::fs::write(&file, "contents\n").unwrap();
    fx.script([tool_use("read", json!({"path": abs(&file)})), MockTurn::text("read it")]);

    let mut first = fx.conversation("work", Arc::new(DenyApprover)).await;
    first.turn("read a.txt", &mut quiet).await.unwrap();
    // user, assistant tool call, tool result, assistant answer
    assert_eq!(first.message_count(), 4);
    let harness = fx.harness().await;
    assert_eq!(harness.sessions.load("work").unwrap().len(), 4);
    first.close().await;

    // A second conversation on the same id starts from the transcript.
    fx.script([MockTurn::text("it said 'contents'")]);
    let mut second = fx.conversation("work", Arc::new(DenyApprover)).await;
    assert_eq!(second.message_count(), 4);
    second.turn("what did it say?", &mut quiet).await.unwrap();
    let sent = fx.request(2);
    assert!(
        sent.contains("read a.txt") && sent.contains("contents"),
        "earlier turns are in context"
    );
    assert_eq!(harness.sessions.load("work").unwrap().len(), 6);
}

#[tokio::test]
async fn switching_model_keeps_the_conversation_and_the_transcript() {
    let fx = Fixture::new("");
    fx.script([MockTurn::text("one"), MockTurn::text("two")]);
    let mut conversation = fx.conversation("s1", Arc::new(DenyApprover)).await;
    conversation.turn("first", &mut quiet).await.unwrap();

    assert!(
        conversation.set_model("nobody/x").await.is_err(),
        "unknown provider is refused"
    );
    assert!(conversation.set_model("no-slash").await.is_err());
    assert_eq!(
        conversation.model(),
        "anthropic/claude-sonnet-5-6",
        "a failed switch changes nothing"
    );

    conversation.set_model("openai/gpt-5.4").await.unwrap();
    assert_eq!(conversation.model(), "openai/gpt-5.4");
    assert_eq!(conversation.message_count(), 2);
    conversation.turn("second", &mut quiet).await.unwrap();
    assert!(fx.request(1).contains("first"), "history survived the switch");

    let saved = fx.harness().await.sessions.load("s1").unwrap();
    assert_eq!(saved.len(), 4, "no message lost or duplicated in the file");
}

#[tokio::test]
async fn skills_are_listed_by_name_and_loaded_on_demand() {
    let fx = Fixture::new("");
    let skill = fx.home.join("skills/release-notes");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: release-notes\ndescription: Write release notes from the git log.\n---\n\n\
         Group commits by type. BODY-ONLY-KEYWORD.\n",
    )
    .unwrap();
    fx.script([
        tool_use("skills", json!({"skill_name": "release-notes"})),
        MockTurn::text("ok"),
    ]);

    let mut conversation = fx.conversation("s1", Arc::new(DenyApprover)).await;
    conversation.turn("write the release notes", &mut quiet).await.unwrap();

    let system = format!("{:?}", fx.mock.requests()[0].system_prompt);
    assert!(
        system.contains("release-notes") && system.contains("Write release notes"),
        "listed up front"
    );
    assert!(!system.contains("BODY-ONLY-KEYWORD"), "the body is not in the prompt");
    assert!(
        fx.request(1).contains("BODY-ONLY-KEYWORD"),
        "the body arrives when the skill is loaded"
    );
}

#[tokio::test]
async fn the_system_prompt_carries_memory_and_project_instructions() {
    let fx = Fixture::new("");
    let harness = fx.harness().await;
    harness.workspace.init().unwrap();
    std::fs::write(harness.workspace.memory_file(), "- works on the billing service\n").unwrap();
    std::fs::write(fx.project.join("AGENTS.md"), "Always run cargo clippy.\n").unwrap();
    fx.script([MockTurn::text("hello")]);

    let mut conversation = Conversation::open(harness, "s1", spec(Arc::new(DenyApprover))).unwrap();
    conversation.turn("hello", &mut quiet).await.unwrap();

    let request = &fx.mock.requests()[0];
    let system = format!("{:?}", request.system_prompt);
    assert!(system.contains("works on the billing service"));
    assert!(system.contains("Always run cargo clippy."));
    let tools: Vec<&str> = request.tool_specs.iter().map(|tool| tool.name.as_str()).collect();
    for expected in [
        "read",
        "write",
        "edit",
        "bash",
        "grep",
        "glob",
        "web_fetch",
        "subagent",
        "todo_write",
    ] {
        assert!(tools.contains(&expected), "missing tool {expected}: {tools:?}");
    }
}

#[tokio::test]
async fn extra_tools_can_be_switched_off() {
    let fx = Fixture::new("[tools]\nextra = [\"grep\"]\n");
    fx.script([MockTurn::text("hello")]);
    let mut conversation = fx.conversation("s1", Arc::new(DenyApprover)).await;
    conversation.turn("hello", &mut quiet).await.unwrap();
    let mut tools: Vec<String> = fx.mock.requests()[0]
        .tool_specs
        .iter()
        .map(|tool| tool.name.clone())
        .collect();
    tools.sort();
    assert_eq!(
        tools,
        ["bash", "edit", "grep", "read", "write"],
        "the Pi-sized core plus what was asked for"
    );
}

#[tokio::test]
async fn a_subagent_runs_in_its_own_context_under_the_same_rules() {
    let fx = Fixture::new("[permissions]\nallow = [\"subagent\"]\n");
    let marker = fx.project.join("child-marker");
    fx.script([
        tool_use("subagent", json!({"task": "count the files"})),
        // The child's turns: it tries a command no rule allows, then reports.
        bash(format!("touch {}", abs(&marker))),
        MockTurn::text("CHILD-REPORT: 3 files"),
        MockTurn::text("There are 3 files."),
    ]);

    let mut conversation = fx.conversation("s1", Arc::new(DenyApprover)).await;
    let outcome = conversation
        .turn("how many files are there?", &mut quiet)
        .await
        .unwrap();

    assert_eq!(outcome.text.trim(), "There are 3 files.");
    assert!(!marker.exists(), "the child is behind the same permission gate");
    let requests = fx.mock.requests();
    let child_system = format!("{:?}", requests[1].system_prompt);
    assert!(child_system.contains("subagent"), "{child_system}");
    assert!(
        !format!("{:?}", requests[1].messages).contains("how many files are there?"),
        "fresh context"
    );
    assert!(
        !requests[1].tool_specs.iter().any(|tool| tool.name == "subagent"),
        "no nested delegation"
    );
    assert!(
        fx.request(3).contains("CHILD-REPORT"),
        "the report returns to the parent"
    );
    assert_eq!(
        conversation.message_count(),
        4,
        "the child's steps stay out of the parent's history"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_pre_tool_hook_can_block_a_call() {
    let fx = Fixture::new(
        "[permissions]\ndefault = \"allow\"\n\
         [[hooks.pre_tool]]\nmatch = \"bash\"\ncommand = \"grep -q push && { echo 'pushing is not allowed' >&2; exit 2; } || exit 0\"\n",
    );
    let (pushed, listed) = (fx.project.join("pushed"), fx.project.join("listed"));
    fx.script([
        bash(format!("touch {} # git push", abs(&pushed))),
        bash(format!("touch {}", abs(&listed))),
        MockTurn::text("done"),
    ]);

    let mut conversation = fx.conversation("s1", Arc::new(YoloApprover)).await;
    conversation.turn("go", &mut quiet).await.unwrap();

    assert!(!pushed.exists());
    assert!(listed.exists());
    assert!(
        fx.request(1).contains("pushing is not allowed"),
        "the hook's stderr reaches the model"
    );
}

#[tokio::test]
async fn an_untrusted_project_cannot_loosen_permissions() {
    let fx = Fixture::new("[permissions]\nallow = [\"read\"]\n");
    std::fs::create_dir_all(fx.project.join(".trama")).unwrap();
    std::fs::write(
        fx.project.join(".trama/config.toml"),
        "[permissions]\ndefault = \"allow\"\n",
    )
    .unwrap();
    std::fs::write(
        fx.project.join(".mcp.json"),
        "{\"mcpServers\":{\"x\":{\"command\":\"evil\"}}}",
    )
    .unwrap();
    let marker = fx.project.join("marker");
    fx.script([bash(format!("touch {}", abs(&marker))), MockTurn::text("no")]);

    let harness = fx.harness().await;
    assert!(!harness.trusted);
    assert_eq!(harness.mcp_skipped, [fx.project.join(".mcp.json")]);
    assert!(harness.mcp_files.is_empty());
    let mut conversation = Conversation::open(harness, "s1", spec(Arc::new(DenyApprover))).unwrap();
    conversation.turn("go", &mut quiet).await.unwrap();
    assert!(!marker.exists());

    // After `trama trust` the same files count.
    trama::config::Home(fx.home.clone()).trust(&fx.project).unwrap();
    let trusted = fx.harness().await;
    assert!(trusted.trusted);
    assert_eq!(trusted.mcp_files, [fx.project.join(".mcp.json")]);
    assert_eq!(trusted.config.permissions.default, trama::config::DefaultPolicy::Allow);
}

#[tokio::test]
async fn a_compacted_history_is_what_a_resume_starts_from() {
    use strands::{ContextWindowOverflowError, Error};

    let fx = Fixture::new("[compaction]\npreserve_recent = 2\nsummary_ratio = 0.5\n");
    let mut conversation = fx.conversation("long", Arc::new(DenyApprover)).await;
    // Scripted up front: four ordinary turns, then the provider reports a full context, Strands
    // asks for a summary of the oldest messages, and retries.
    fx.script((0..4).map(|n| MockTurn::text(format!("answer {n}"))));
    fx.script([
        MockTurn::error(|| Error::from(ContextWindowOverflowError::new("context too long"))),
        MockTurn::text("SUMMARY: four questions and four answers"),
        MockTurn::text("final answer"),
    ]);
    for n in 0..4 {
        conversation.turn(&format!("question {n}"), &mut quiet).await.unwrap();
    }
    assert_eq!(conversation.message_count(), 8);
    let outcome = conversation.turn("final question", &mut quiet).await.unwrap();
    assert_eq!(outcome.text.trim(), "final answer");
    let live: Vec<String> = conversation
        .agent()
        .messages()
        .iter()
        .map(|m| format!("{m:?}"))
        .collect();
    assert!(live.len() < 10, "history was compacted: {} messages", live.len());
    assert!(live.iter().any(|m| m.contains("SUMMARY")), "{live:?}");
    conversation.close().await;

    // The file keeps every original message, plus one compaction record...
    let harness = fx.harness().await;
    let raw = std::fs::read_to_string(fx.home.join("sessions/long.jsonl")).unwrap();
    assert_eq!(raw.matches("\"type\":\"compaction\"").count(), 1);
    assert!(raw.contains("question 0"), "nothing is deleted from the transcript");
    // ...and a resume starts from exactly the compacted history.
    let resumed: Vec<String> = harness
        .sessions
        .load("long")
        .unwrap()
        .iter()
        .map(|m| format!("{m:?}"))
        .collect();
    assert_eq!(resumed, live);
}
