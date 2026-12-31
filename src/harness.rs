//! Puts the pieces together: configuration, models, tools, skills, MCP, memory and permissions
//! become a Strands [`Agent`], and a [`Conversation`] runs turns on it and keeps the transcript.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use anyhow::{Context, Result, anyhow};
use futures::StreamExt;
use serde_json::Value;
use strands::conversation_manager::{
    ProactiveCompression, SummarizingConversationManager, SummarizingConversationManagerConfig,
};
use strands::hooks::MessageAddedEvent;
use strands::interventions::InterventionHandler;
use strands::mcp::{McpClient, McpClientOptions, McpLoadServersOptions};
use strands::models::Model;
use strands::multiagent::ChildAgentBuilder;
use strands::types::{Message, ToolResultStatus};
use strands::vended_plugins::skills::{AgentSkills, AgentSkillsConfig, Skill, SkillLoadOptions};
use strands::vended_plugins::todos::Todos;
use strands::vended_tools::subagent::{MakeSubagentOptions, make_subagent};
use strands::vended_tools::{bash::bash, edit::edit, read::read, web_fetch::web_fetch, write::write};
use strands::{Agent, AgentStreamEvent, CancelHandle, ModelSource, ToolSource};

use crate::commands::Command;
use crate::config::{self, Config, ConfigReport, Home};
use crate::hooks::ShellHooks;
use crate::models::{self, strands_error};
use crate::permissions::{Approver, PermissionGate, Rules};
use crate::session::{SessionLog, SessionStore};
use crate::tools::Search;
use crate::workspace::{Channel, Workspace, system_prompt};

const PLAN_NOTE: &str = "[Plan mode is on. Investigate with read-only tools, then present a step-by-step plan and stop. \
Change nothing until the user turns plan mode off.]";

/// Everything that is shared by the agents of one process.
pub struct Harness {
    pub home: Home,
    pub cwd: PathBuf,
    pub project: PathBuf,
    pub trusted: bool,
    pub config: Config,
    pub report: ConfigReport,
    /// Stands in for every model. Tests set it, to run without network or keys.
    pub test_model: Option<Arc<dyn Model>>,
    pub workspace: Workspace,
    pub sessions: SessionStore,
    pub rules: Arc<Rules>,
    pub hooks: Arc<ShellHooks>,
    pub mcp: Vec<McpClient>,
    pub mcp_files: Vec<PathBuf>,
    /// Project MCP files skipped because the project is not trusted.
    pub mcp_skipped: Vec<PathBuf>,
    pub skill_dirs: Vec<PathBuf>,
    pub commands: BTreeMap<String, Command>,
}

#[derive(Debug, Clone, Default)]
pub struct LoadOptions {
    pub cwd: Option<PathBuf>,
    pub home: Option<PathBuf>,
    pub config: Option<PathBuf>,
    /// Do not start MCP servers (for `check` and tests).
    pub skip_mcp: bool,
}

impl Harness {
    pub async fn load(options: LoadOptions) -> Result<Self> {
        let home = match options.home {
            Some(dir) => Home(dir),
            None => Home::locate()?,
        };
        let cwd = match options.cwd {
            Some(dir) => dir,
            None => std::env::current_dir().context("cannot read the current directory")?,
        };
        let project = config::project_root(&cwd);
        let trusted = home.is_trusted(&project);
        let (config, report) = config::load(&home, &project, trusted, options.config.as_deref())?;

        let workspace = Workspace::new(config.workspace.dir.clone().unwrap_or_else(|| home.default_workspace()));
        let rules = Rules::new(&config.permissions, &cwd)?.with_writable(workspace.dir().to_path_buf());
        let m = &config.models;
        for spec in [m.default.as_str(), m.subagent(), m.compact()]
            .into_iter()
            .chain(m.fallback.iter().map(String::as_str))
        {
            models::check(&config, spec)?;
        }

        let mut mcp_files = Vec::new();
        let mut mcp_skipped = Vec::new();
        if config.mcp.enabled {
            mcp_files.extend([home.mcp_file()].into_iter().filter(|path| path.is_file()));
            let local = project.join(".mcp.json");
            if local.is_file() {
                if trusted {
                    mcp_files.push(local)
                } else {
                    mcp_skipped.push(local)
                }
            }
            mcp_files.extend(config.mcp.files.iter().filter(|path| path.is_file()).cloned());
        }
        let mut mcp = Vec::new();
        if !options.skip_mcp {
            for file in &mcp_files {
                // One broken server should cost its own tools, not the whole session.
                let defaults = McpClientOptions {
                    continue_on_error: true,
                    ..McpClientOptions::default()
                };
                let load = McpLoadServersOptions::builder()
                    .prefix_with_server_name(config.mcp.prefix_with_server_name)
                    .build();
                let clients = McpClient::load_servers(file.as_path(), defaults, load)
                    .await
                    .map_err(|error| anyhow!("{}: {error}", file.display()))?;
                mcp.extend(clients);
            }
        }

        let mut skill_dirs = Vec::new();
        let mut command_dirs = vec![home.commands_dir()];
        if config.skills.enabled {
            skill_dirs.push(home.skills_dir());
            if config.skills.claude_compat {
                skill_dirs.extend(std::env::home_dir().map(|dir| dir.join(".claude").join("skills")));
                skill_dirs.push(project.join(".claude").join("skills"));
            }
            skill_dirs.push(project.join(".trama").join("skills"));
            skill_dirs.extend(config.skills.dirs.iter().cloned());
            skill_dirs.retain(|dir| dir.is_dir());
            skill_dirs.dedup();
        }
        if config.skills.claude_compat {
            command_dirs.push(project.join(".claude").join("commands"));
        }
        command_dirs.push(project.join(".trama").join("commands"));

        Ok(Self {
            sessions: SessionStore::new(home.sessions_dir()),
            hooks: Arc::new(ShellHooks::new(config.hooks.clone(), &cwd)),
            commands: crate::commands::load(&command_dirs),
            rules: Arc::new(rules),
            home,
            cwd,
            project,
            trusted,
            config,
            report,
            test_model: None,
            workspace,
            mcp,
            mcp_files,
            mcp_skipped,
            skill_dirs,
        })
    }

    /// The skills found in the skill directories, as `(name, description)`. A later directory
    /// wins on a name clash, as it does inside the agent.
    pub fn skills(&self) -> Vec<(String, String)> {
        let mut found = BTreeMap::new();
        for dir in &self.skill_dirs {
            let Ok(skills) = Skill::from_directory(dir, SkillLoadOptions::default()) else {
                continue;
            };
            for skill in skills {
                found.insert(skill.name().to_owned(), skill.description().to_owned());
            }
        }
        found.into_iter().collect()
    }

    fn has_extra(&self, name: &str) -> bool {
        self.config.tools.extra.iter().any(|extra| extra == name)
    }

    /// Builds an agent for `spec`.
    pub fn build_agent(self: &Arc<Self>, spec: &AgentSpec) -> Result<Agent> {
        let is_child = spec.channel == Channel::Subagent;
        let gate = PermissionGate::new(self.rules.clone(), spec.approver.clone(), spec.plan_mode.clone());

        let mut tools: Vec<ToolSource> = vec![read().into(), write().into(), edit().into(), bash().into()];
        let search = Search::with_rules(self.rules.clone());
        if self.has_extra("grep") {
            tools.push(search.grep_tool().into());
        }
        if self.has_extra("glob") {
            tools.push(search.glob_tool().into());
        }
        if self.has_extra("web_fetch") {
            tools.push(web_fetch().into());
        }
        // One level of delegation: a subagent does not get to spawn its own.
        if self.has_extra("subagent") && !is_child {
            tools.push(self.subagent_tool(spec)?.into());
        }
        tools.extend(self.mcp.iter().cloned().map(ToolSource::from));

        let configured = &self.config.models;
        let model = match &spec.model {
            Some(model) => model,
            None if is_child => configured.subagent(),
            None => &configured.default,
        };
        models::check(&self.config, model)?;
        let (model, compact) = match &self.test_model {
            Some(test) => (ModelSource::Model(test.clone()), test.clone()),
            None => (
                models::source(&self.config, model)?,
                models::build(&self.config, configured.compact())?,
            ),
        };

        let compaction = &self.config.compaction;
        let summarizer = SummarizingConversationManager::new(SummarizingConversationManagerConfig {
            model: Some(compact),
            summary_ratio: Some(compaction.summary_ratio),
            preserve_recent_messages: Some(compaction.preserve_recent),
            proactive_compression: Some(ProactiveCompression::Threshold(compaction.threshold)),
            ..SummarizingConversationManagerConfig::default()
        })
        .map_err(strands_error)?;

        let mut interventions: Vec<Arc<dyn InterventionHandler>> = Vec::new();
        if !self.hooks.is_empty() {
            interventions.push(self.hooks.clone());
        }
        interventions.push(Arc::new(gate));

        let prompt = system_prompt(&self.workspace, &self.cwd, &spec.channel, spec.instructions.as_deref());
        let mut builder = Agent::builder()
            .name(if is_child { "trama-subagent" } else { "trama" })
            .model(model)
            .system_prompt(prompt)
            .messages(spec.messages.clone())
            .conversation_manager(summarizer)
            .printer(false)
            .tools(tools)
            .interventions(interventions);
        if !self.skill_dirs.is_empty() {
            let skills = AgentSkillsConfig::builder().skills(self.skill_dirs.clone()).build();
            builder = builder.plugins([AgentSkills::new(skills)]);
        }
        if self.has_extra("todo") {
            builder = builder.plugins([Todos::default()]);
        }
        builder.build().map_err(strands_error)
    }

    fn subagent_tool(self: &Arc<Self>, parent: &AgentSpec) -> Result<impl Into<ToolSource> + use<>> {
        let harness = self.clone();
        let (approver, plan_mode) = (parent.approver.clone(), parent.plan_mode.clone());
        let builder = ChildAgentBuilder::sync(move |child: &strands::multiagent::AgentSpec| {
            let spec = AgentSpec {
                plan_mode: plan_mode.clone(),
                instructions: child.instructions.clone(),
                ..AgentSpec::new(Channel::Subagent, approver.clone())
            };
            harness
                .build_agent(&spec)
                .map_err(|error| strands::Error::other(format!("{error:#}")))
        });
        make_subagent(MakeSubagentOptions::builder().builder(builder).max_depth(1).build()).map_err(strands_error)
    }

    /// Disconnects the MCP servers. Call once, when the process is done with its agents.
    pub async fn shutdown(&self) {
        for client in &self.mcp {
            let _ = client.disconnect().await;
        }
    }
}

/// What distinguishes one agent from another within a process.
#[derive(Clone)]
pub struct AgentSpec {
    /// `provider/model-id`; the role's configured model when `None`.
    pub model: Option<String>,
    pub approver: Arc<dyn Approver>,
    pub plan_mode: Arc<AtomicBool>,
    pub channel: Channel,
    pub messages: Vec<Message>,
    /// Appended to the system prompt.
    pub instructions: Option<String>,
}

impl AgentSpec {
    /// The role's configured model, plan mode off, no history.
    pub fn new(channel: Channel, approver: Arc<dyn Approver>) -> Self {
        Self {
            model: None,
            approver,
            plan_mode: Arc::new(AtomicBool::new(false)),
            channel,
            messages: Vec::new(),
            instructions: None,
        }
    }

    /// With the choices a command line makes: a model and whether to start in plan mode.
    #[must_use]
    pub fn with(mut self, model: Option<String>, plan: bool) -> Self {
        self.model = model;
        self.plan_mode = Arc::new(AtomicBool::new(plan));
        self
    }
}

/// What happens during a turn, as it happens.
#[derive(Debug, Clone, Copy)]
pub enum TurnEvent<'a> {
    Text(&'a str),
    ToolStart { name: &'a str, input: &'a Value },
    ToolEnd { name: &'a str, ok: bool },
}

/// For callers that only want the final text.
pub fn quiet(_: TurnEvent<'_>) {}

/// What the command line chooses for a terminal or one-shot run.
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    pub model: Option<String>,
    /// The session to continue; a new one when `None`.
    pub session: Option<String>,
    pub plan: bool,
    pub yolo: bool,
}

#[derive(Debug, Clone)]
pub struct TurnOutcome {
    pub text: String,
    pub stop_reason: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// One conversation: an agent, its transcript, and the switches that can change mid-way.
pub struct Conversation {
    harness: Arc<Harness>,
    agent: Agent,
    spec: AgentSpec,
    model: String,
    log: SessionLog,
    /// Messages in the agent's history that the transcript already accounts for.
    logged: Arc<AtomicUsize>,
    /// The id of the first message in the history, as of the last turn.
    first_id: Option<String>,
}

impl Conversation {
    /// Starts session `id`, or continues it when it already has a transcript.
    pub fn open(harness: Arc<Harness>, id: &str, mut spec: AgentSpec) -> Result<Self> {
        let model = spec
            .model
            .clone()
            .unwrap_or_else(|| harness.config.models.default.clone());
        if harness.sessions.exists(id) {
            spec.messages = harness.sessions.load(id)?;
        }
        // Build first: a model that cannot be created should not leave an empty session behind.
        let agent = harness.build_agent(&spec)?;
        let log = harness.sessions.open(id, &harness.cwd, &model)?;
        let mut conversation = Self {
            harness,
            agent,
            spec,
            model,
            log,
            logged: Arc::new(AtomicUsize::new(0)),
            first_id: None,
        };
        conversation.log_new_messages();
        Ok(conversation)
    }

    /// Writes every message to the transcript as the agent adds it. Call once per agent.
    fn log_new_messages(&mut self) {
        let messages = self.agent.messages();
        self.logged.store(messages.len(), Ordering::SeqCst);
        self.first_id = messages.first().map(|message| message.tracking_id().to_owned());
        let (log, logged) = (self.log.clone(), self.logged.clone());
        self.agent.add_hook(move |event: &mut MessageAddedEvent<'_>| {
            if let Err(error) = log.message(event.message()) {
                eprintln!("[session] write failed: {error}");
            }
            logged.fetch_add(1, Ordering::SeqCst);
        });
    }

    /// Summarization rewrites history in place. When the live history no longer matches what was
    /// appended, record it whole so a resume starts from the compacted state.
    fn log_compaction(&mut self) {
        let live = self.agent.messages();
        let first = live.first().map(|message| message.tracking_id().to_owned());
        let in_step =
            live.len() == self.logged.load(Ordering::SeqCst) && (self.first_id.is_none() || self.first_id == first);
        if !in_step {
            if let Err(error) = self.log.compaction(live) {
                eprintln!("[session] write failed: {error}");
            }
            self.logged.store(live.len(), Ordering::SeqCst);
        }
        self.first_id = first;
    }

    pub fn session_id(&self) -> &str {
        self.log.id()
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn agent(&self) -> &Agent {
        &self.agent
    }

    pub fn message_count(&self) -> usize {
        self.agent.messages().len()
    }

    /// Stops the running turn from another task (Ctrl-C).
    pub fn cancel_handle(&self) -> CancelHandle {
        self.agent.cancel_handle()
    }

    pub fn plan_mode(&self) -> bool {
        self.spec.plan_mode.load(Ordering::Relaxed)
    }

    pub fn set_plan_mode(&self, on: bool) {
        self.spec.plan_mode.store(on, Ordering::Relaxed);
    }

    /// Switches model, keeping the conversation. The agent is rebuilt because a fallback router
    /// can only be attached when an agent is built.
    pub async fn set_model(&mut self, model: &str) -> Result<()> {
        models::check(&self.harness.config, model)?;
        let mut spec = self.spec.clone();
        spec.model = Some(model.to_owned());
        spec.messages = self.agent.messages().to_vec();
        let agent = self.harness.build_agent(&spec)?;
        let mut old = std::mem::replace(&mut self.agent, agent);
        let _ = old.shutdown().await;
        self.log_new_messages();
        spec.messages = Vec::new();
        self.spec = spec;
        self.model = model.to_owned();
        Ok(())
    }

    /// Runs one user turn to completion, passing each event to `on_event` as it happens.
    pub async fn turn(
        &mut self,
        prompt: &str,
        on_event: &mut (dyn FnMut(TurnEvent<'_>) + Send),
    ) -> Result<TurnOutcome> {
        let prompt = if self.plan_mode() {
            format!("{PLAN_NOTE}\n\n{prompt}")
        } else {
            prompt.to_owned()
        };
        let mut failure = None;
        let mut result = None;
        {
            let mut stream = self.agent.stream(prompt);
            while let Some(event) = stream.next().await {
                match event {
                    Ok(AgentStreamEvent::ModelStreamUpdate(update)) => {
                        if let Some(text) = update.text_delta() {
                            on_event(TurnEvent::Text(text));
                        }
                    }
                    Ok(AgentStreamEvent::BeforeToolCall(call)) => on_event(TurnEvent::ToolStart {
                        name: &call.tool_use.name,
                        input: &call.tool_use.input,
                    }),
                    Ok(AgentStreamEvent::AfterToolCall(call)) => on_event(TurnEvent::ToolEnd {
                        name: &call.tool_use.name,
                        ok: call.result.status == ToolResultStatus::Success,
                    }),
                    Ok(AgentStreamEvent::AgentResult(done)) => result = Some(done),
                    Ok(_) => {}
                    Err(error) => {
                        failure = Some(error);
                        break;
                    }
                }
            }
        }
        // Whatever happened, the transcript must match the history before anything else runs.
        self.log_compaction();
        if let Some(error) = failure {
            return Err(anyhow!("{error}"));
        }
        let result = result.context("the agent closed the stream without a result")?;
        let usage = self.agent.metrics().accumulated_usage;
        Ok(TurnOutcome {
            text: result.to_string(),
            stop_reason: result.stop_reason().to_string(),
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
        })
    }

    pub async fn close(mut self) {
        let _ = self.agent.shutdown().await;
    }
}

/// Creates `~/.trama` with an example configuration and the workspace templates.
pub fn init_home(home: &Home, workspace: &Workspace) -> Result<Vec<PathBuf>> {
    use std::io::Write;
    crate::private_dir(&home.0)?;
    let mut created = Vec::new();
    let config = home.config_file();
    if !config.exists() {
        crate::private_file()
            .create_new(true)
            .open(&config)?
            .write_all(config::EXAMPLE.as_bytes())?;
        created.push(config);
    }
    for dir in [home.skills_dir(), home.commands_dir(), home.sessions_dir()] {
        crate::private_dir(&dir)?;
    }
    created.extend(workspace.init()?);
    Ok(created)
}

pub fn display_path(path: &Path) -> String {
    match std::env::home_dir().and_then(|home| path.strip_prefix(home).ok().map(Path::to_path_buf)) {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}
