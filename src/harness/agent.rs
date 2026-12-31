//! Assemble a Strands agent for a conversation or a single delegated task.

use std::sync::Arc;

use anyhow::Result;
use strands::conversation_manager::{
    ProactiveCompression, SummarizingConversationManager, SummarizingConversationManagerConfig,
};
use strands::interventions::InterventionHandler;
use strands::multiagent::ChildAgentBuilder;
use strands::types::Message;
use strands::vended_plugins::skills::{AgentSkills, AgentSkillsConfig};
use strands::vended_plugins::todos::Todos;
use strands::vended_tools::subagent::{MakeSubagentOptions, make_subagent};
use strands::vended_tools::{bash::bash, edit::edit, read::read, web_fetch::web_fetch, write::write};
use strands::{Agent, ModelSource, ToolSource};

use super::{AgentSpec, Harness};
use crate::models::{self, strands_error};
use crate::permissions::PermissionGate;
use crate::tools::Search;
use crate::workspace::{Channel, system_prompt};

impl Harness {
    fn has_extra(&self, name: &str) -> bool {
        self.config.tools.extra.iter().any(|extra| extra == name)
    }

    pub fn build_agent(self: &Arc<Self>, spec: &AgentSpec) -> Result<Agent> {
        self.build_with_history(spec, spec.messages.clone())
    }

    pub(super) fn build_with_history(self: &Arc<Self>, spec: &AgentSpec, messages: Vec<Message>) -> Result<Agent> {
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
            .messages(messages)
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
}
