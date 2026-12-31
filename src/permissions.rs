//! Permission rules: `allow`/`deny` lists, confirmation for everything else, and plan mode.
//!
//! A rule is `tool` or `tool(pattern)`, with `*` as the only wildcard. The pattern is matched
//! against the call's *subject*: the command for `bash`, the path for file tools, the URL for web
//! tools, and the JSON input for anything else (MCP tools included).
//!
//! Order: plan mode, then `deny`, then `allow`, then the default policy. A shell command is split
//! into its parts (`&&`, `||`, `;`, `|`, newlines) and is allowed only when every part is, so
//! `bash(git status*)` does not let `git status; rm -rf ~` through.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Result, bail};
use async_trait::async_trait;
use serde_json::Value;
use strands::hooks::BeforeToolCallEvent;
use strands::interventions::{InterventionAction, InterventionHandler, InterventionResult};

use crate::config::{DefaultPolicy, PermissionsConfig};

/// `*` matches any run of characters, including none and including `/`.
pub fn wild_match(pattern: &str, text: &str) -> bool {
    if !pattern.contains('*') {
        return pattern == text;
    }
    let parts: Vec<&str> = pattern.split('*').collect();
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !text.starts_with(first) {
        return false;
    }
    let mut rest = &text[first.len()..];
    for part in &parts[1..parts.len() - 1] {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.len() >= last.len() && rest.ends_with(last)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    tool: String,
    arg: Option<String>,
}

const PATH_TOOLS: [&str; 5] = ["read", "write", "edit", "grep", "glob"];
const SHELL_TOOLS: [&str; 2] = ["bash", "shell"];
const URL_TOOLS: [&str; 2] = ["web_fetch", "http_request"];

/// Tools that never change anything: the only ones plan mode lets through.
pub const READ_ONLY_TOOLS: [&str; 6] = ["read", "grep", "glob", "web_fetch", "skills", "todo_write"];

impl Rule {
    /// Parses `tool` or `tool(pattern)`. Relative path patterns are anchored at `cwd`, `~/` at
    /// the home directory.
    pub fn parse(text: &str, cwd: &Path) -> Result<Self> {
        let text = text.trim();
        let (tool, arg) = match text.split_once('(') {
            None => (text, None),
            Some((tool, rest)) => {
                let Some(arg) = rest.strip_suffix(')') else {
                    bail!("invalid rule `{text}`: missing closing parenthesis");
                };
                (tool.trim(), Some(arg.trim().to_owned()))
            }
        };
        if tool.is_empty() || tool.contains(char::is_whitespace) {
            bail!("invalid rule `{text}`: missing tool name");
        }
        let arg = match arg {
            Some(arg) if arg.is_empty() || arg == "*" => None,
            Some(arg) if PATH_TOOLS.contains(&tool) => Some(anchor_path(&arg, cwd)),
            other => other,
        };
        Ok(Self {
            tool: tool.to_owned(),
            arg,
        })
    }

    fn matches(&self, tool: &str, subject: &str) -> bool {
        wild_match(&self.tool, tool) && self.arg.as_deref().is_none_or(|arg| wild_match(arg, subject))
    }
}

fn anchor_path(pattern: &str, cwd: &Path) -> String {
    if let Some(rest) = pattern.strip_prefix("~/")
        && let Some(home) = std::env::home_dir()
    {
        return home.join(rest).to_string_lossy().into_owned();
    }
    if pattern.starts_with('/') || pattern.starts_with('*') {
        return pattern.to_owned();
    }
    cwd.join(pattern).to_string_lossy().into_owned()
}

/// What a call acts on, as rules see it.
pub fn subject(tool: &str, input: &Value, cwd: &Path) -> String {
    let field = |name: &str| input.get(name).and_then(Value::as_str).map(str::to_owned);
    if SHELL_TOOLS.contains(&tool) {
        return field("command").unwrap_or_default();
    }
    if PATH_TOOLS.contains(&tool) {
        return match field("path") {
            Some(path) if Path::new(&path).is_absolute() => normalize(Path::new(&path)),
            Some(path) => normalize(&cwd.join(path)),
            None => cwd.to_string_lossy().into_owned(),
        };
    }
    if URL_TOOLS.contains(&tool) {
        return field("url").unwrap_or_default();
    }
    input.to_string()
}

/// Resolves `.` and `..` textually, so `/a/b/../.env` is matched as `/a/.env`.
fn normalize(path: &Path) -> String {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out.to_string_lossy().into_owned()
}

// Writes can name a new file or directory. Resolve the existing part before
// comparing the destination with the workspace and the configured path rules.
fn destination(path: &Path) -> PathBuf {
    for parent in path.ancestors() {
        if let Ok(resolved) = parent.canonicalize() {
            let suffix = path.strip_prefix(parent).expect("ancestor");
            return if suffix.as_os_str().is_empty() {
                resolved
            } else {
                PathBuf::from(normalize(&resolved.join(suffix)))
            };
        }
    }
    PathBuf::from(normalize(path))
}

/// Splits a shell command at `&&`, `||`, `;`, `|`, `&` and newlines. Quotes are not parsed: a
/// separator inside a string yields extra parts, which can only make the verdict stricter.
pub fn split_command(command: &str) -> Vec<&str> {
    command
        .split([';', '|', '&', '\n'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect()
}

/// Command substitution and redirection can hide a second command or a write behind an allowed
/// prefix, so such commands are never auto-allowed.
fn has_shell_escape(command: &str) -> bool {
    command.contains("$(") || command.contains('`') || command.contains('>') || command.contains("<(")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    Deny(String),
    Ask,
}

#[derive(Debug, Clone)]
pub struct Rules {
    allow: Vec<Rule>,
    deny: Vec<Rule>,
    default: DefaultPolicy,
    cwd: PathBuf,
    /// Directories the agent may always write to (its memory workspace).
    writable: Vec<PathBuf>,
}

impl Rules {
    pub fn new(config: &PermissionsConfig, cwd: &Path) -> Result<Self> {
        let parse = |list: &[String]| {
            list.iter()
                .map(|rule| Rule::parse(rule, cwd))
                .collect::<Result<Vec<_>>>()
        };
        Ok(Self {
            allow: parse(&config.allow)?,
            deny: parse(&config.deny)?,
            default: config.default,
            cwd: cwd.to_path_buf(),
            writable: Vec::new(),
        })
    }

    #[must_use]
    pub fn with_writable(mut self, dir: PathBuf) -> Self {
        self.writable.push(destination(&self.cwd.join(dir)));
        self
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    // Path-specific read exclusions protect the same files through every file tool.
    // A bare tool denial, in contrast, only disables that particular tool.
    pub(crate) fn path_denied(&self, tool: &str, path: &Path) -> bool {
        let path = path.to_string_lossy();
        self.deny
            .iter()
            .any(|rule| rule.matches(tool, &path) || (rule.arg.is_some() && rule.matches("read", &path)))
    }

    pub fn evaluate(&self, tool: &str, input: &Value, session_allow: &[Rule]) -> Verdict {
        let subject = subject(tool, input, &self.cwd);
        let destination = PATH_TOOLS.contains(&tool).then(|| {
            let path = input
                .get("path")
                .and_then(Value::as_str)
                .map_or_else(|| self.cwd.clone(), |path| self.cwd.join(path));
            destination(&path)
        });
        let is_shell = SHELL_TOOLS.contains(&tool);
        let parts = if is_shell { split_command(&subject) } else { Vec::new() };

        let denied = |rule: &Rule| rule.matches(tool, &subject) || parts.iter().any(|part| rule.matches(tool, part));
        let blocked = if let Some(path) = &destination {
            self.path_denied(tool, Path::new(&subject)) || self.path_denied(tool, path)
        } else {
            self.deny.iter().any(denied)
        };
        if blocked {
            return Verdict::Deny(format!("blocked by a deny rule ({tool})"));
        }

        if matches!(tool, "skills" | "todo_write") {
            return Verdict::Allow;
        }
        // Restarting the shell session runs nothing.
        if is_shell && parts.is_empty() && input.get("mode").and_then(Value::as_str) == Some("restart") {
            return Verdict::Allow;
        }
        if matches!(tool, "write" | "edit")
            && destination
                .as_ref()
                .is_some_and(|path| self.writable.iter().any(|dir| path.starts_with(dir)))
        {
            return Verdict::Allow;
        }

        let rules = || self.allow.iter().chain(session_allow);
        let allowed = if is_shell {
            // A bare `bash` rule allows any command. A rule with a pattern must cover every part
            // of the command, and different parts may be covered by different rules.
            rules().any(|rule| rule.arg.is_none() && rule.matches(tool, &subject))
                || (!parts.is_empty()
                    && !has_shell_escape(&subject)
                    && parts.iter().all(|part| rules().any(|rule| rule.matches(tool, part))))
        } else {
            rules().any(|rule| {
                rule.matches(tool, &subject)
                    && destination
                        .as_ref()
                        .is_none_or(|path| rule.matches(tool, &path.to_string_lossy()))
            })
        };
        if allowed {
            return Verdict::Allow;
        }

        match self.default {
            DefaultPolicy::Ask => Verdict::Ask,
            DefaultPolicy::Allow => Verdict::Allow,
            DefaultPolicy::Deny => Verdict::Deny(format!("no allow rule covers this call to {tool}")),
        }
    }
}

/// A call waiting for a human answer.
#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    pub tool: String,
    pub subject: String,
}

impl ApprovalRequest {
    /// One line describing the call, cut to a readable length.
    pub fn summary(&self) -> String {
        let mut subject: String = self.subject.chars().take(400).collect();
        if subject.len() < self.subject.len() {
            subject.push('…');
        }
        format!("{}: {}", self.tool, subject)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    /// Allow, and stop asking about this tool for the rest of the session.
    AllowAlways,
    Deny,
}

/// Whoever answers when a call needs confirmation.
#[async_trait]
pub trait Approver: Send + Sync + 'static {
    async fn approve(&self, request: &ApprovalRequest) -> Decision;
    /// Shown to the model when the answer is no.
    fn denial_hint(&self) -> &str {
        "the user denied permission"
    }
}

/// For channels with nobody to ask (headless, HTTP, heartbeat): what no `allow` rule covers is
/// denied.
#[derive(Debug, Default)]
pub struct DenyApprover;

#[async_trait]
impl Approver for DenyApprover {
    async fn approve(&self, _request: &ApprovalRequest) -> Decision {
        Decision::Deny
    }
    fn denial_hint(&self) -> &str {
        "this session has no terminal to ask for confirmation: an allow rule in config.toml is needed"
    }
}

/// Approves everything (`--yolo`). `deny` rules and plan mode still apply.
#[derive(Debug, Default)]
pub struct YoloApprover;

#[async_trait]
impl Approver for YoloApprover {
    async fn approve(&self, _request: &ApprovalRequest) -> Decision {
        Decision::Allow
    }
}

/// The Strands intervention that enforces the rules on every tool call.
pub struct PermissionGate {
    rules: Arc<Rules>,
    approver: Arc<dyn Approver>,
    plan_mode: Arc<AtomicBool>,
    session_allow: Mutex<Vec<Rule>>,
}

impl PermissionGate {
    pub fn new(rules: Arc<Rules>, approver: Arc<dyn Approver>, plan_mode: Arc<AtomicBool>) -> Self {
        Self {
            rules,
            approver,
            plan_mode,
            session_allow: Mutex::new(Vec::new()),
        }
    }

    /// Decides one call, asking the approver when the rules say so: `Ok` lets it run, `Err`
    /// carries the reason shown to the model.
    pub async fn decide(&self, tool: &str, input: &Value) -> Result<(), String> {
        if self.plan_mode.load(Ordering::Relaxed) && !READ_ONLY_TOOLS.contains(&tool) {
            return Err(
                "plan mode is on: only read-only tools are allowed. Present the plan and wait for the user to turn plan \
                 mode off."
                    .to_owned(),
            );
        }
        let verdict = {
            let session = self.session_allow.lock().unwrap_or_else(PoisonError::into_inner);
            self.rules.evaluate(tool, input, &session)
        };
        match verdict {
            Verdict::Allow => return Ok(()),
            Verdict::Deny(reason) => return Err(reason),
            Verdict::Ask => {}
        }
        let request = ApprovalRequest {
            tool: tool.to_owned(),
            subject: subject(tool, input, self.rules.cwd()),
        };
        match self.approver.approve(&request).await {
            Decision::Allow => Ok(()),
            Decision::AllowAlways => {
                self.session_allow
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(session_rule(tool, &request.subject));
                Ok(())
            }
            Decision::Deny => Err(self.approver.denial_hint().to_owned()),
        }
    }
}

/// What "always" means: the whole tool, except for the shell where it is the command's first word.
fn session_rule(tool: &str, subject: &str) -> Rule {
    let arg = SHELL_TOOLS
        .contains(&tool)
        .then(|| subject.split_whitespace().next().map(|word| format!("{word}*")))
        .flatten();
    Rule {
        tool: tool.to_owned(),
        arg,
    }
}

#[async_trait]
impl InterventionHandler for PermissionGate {
    fn name(&self) -> &str {
        "trama:permissions"
    }

    async fn before_tool_call(&self, event: &mut BeforeToolCallEvent) -> InterventionResult<BeforeToolCallEvent> {
        let (tool, input) = {
            let tool_use = event.tool_use();
            (tool_use.name.clone(), tool_use.input.clone())
        };
        Ok(match self.decide(&tool, &input).await {
            Ok(()) => InterventionAction::proceed(),
            Err(reason) => InterventionAction::deny(reason),
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn rules(allow: &[&str], deny: &[&str], default: DefaultPolicy) -> Rules {
        let config = PermissionsConfig {
            allow: allow.iter().map(|s| (*s).to_owned()).collect(),
            deny: deny.iter().map(|s| (*s).to_owned()).collect(),
            default,
        };
        Rules::new(&config, Path::new("/work/proj")).unwrap()
    }

    fn bash(command: &str) -> Value {
        json!({"command": command})
    }

    #[test]
    fn wildcard_matching() {
        assert!(wild_match("git status*", "git status --short"));
        assert!(wild_match("*", ""));
        assert!(wild_match("*/.env", "/a/b/.env"));
        assert!(wild_match("a*b*c", "a123b456c"));
        assert!(!wild_match("a*b*c", "a123c"));
        assert!(!wild_match("git status", "git status --short"));
        assert!(!wild_match("ab*ab", "ab"));
    }

    #[test]
    fn parses_rules_and_anchors_relative_paths() {
        let cwd = Path::new("/work/proj");
        assert_eq!(
            Rule::parse("read", cwd).unwrap(),
            Rule {
                tool: "read".into(),
                arg: None
            }
        );
        assert_eq!(Rule::parse("bash(*)", cwd).unwrap().arg, None);
        assert_eq!(
            Rule::parse("edit(src/*)", cwd).unwrap().arg.as_deref(),
            Some("/work/proj/src/*")
        );
        assert_eq!(Rule::parse("read(*/.env)", cwd).unwrap().arg.as_deref(), Some("*/.env"));
        assert_eq!(
            Rule::parse("bash(cargo *)", cwd).unwrap().arg.as_deref(),
            Some("cargo *")
        );
        assert!(Rule::parse("bash(cargo", cwd).is_err());
        assert!(Rule::parse("(x)", cwd).is_err());
    }

    #[test]
    fn deny_wins_over_allow() {
        let r = rules(&["read"], &["read(*/.env)"], DefaultPolicy::Ask);
        assert_eq!(
            r.evaluate("read", &json!({"path": "/work/proj/src/main.rs"}), &[]),
            Verdict::Allow
        );
        assert!(matches!(
            r.evaluate("read", &json!({"path": "/work/proj/.env"}), &[]),
            Verdict::Deny(_)
        ));
        // `..` cannot be used to dodge a path rule.
        assert!(matches!(
            r.evaluate("read", &json!({"path": "/work/proj/src/../.env"}), &[]),
            Verdict::Deny(_)
        ));
    }

    #[test]
    fn file_exclusions_are_shared_without_disabling_unrelated_tools() {
        let r = rules(&["*"], &["read(private/*)", "read"], DefaultPolicy::Ask);
        for tool in PATH_TOOLS {
            assert!(matches!(
                r.evaluate(tool, &json!({"path":"private/data"}), &[]),
                Verdict::Deny(_)
            ));
        }
        assert_eq!(r.evaluate("glob", &json!({"path":"src"}), &[]), Verdict::Allow);
    }

    #[test]
    fn uncovered_calls_follow_the_default_policy() {
        let call = bash("make");
        assert_eq!(
            rules(&[], &[], DefaultPolicy::Ask).evaluate("bash", &call, &[]),
            Verdict::Ask
        );
        assert_eq!(
            rules(&[], &[], DefaultPolicy::Allow).evaluate("bash", &call, &[]),
            Verdict::Allow
        );
        assert!(matches!(
            rules(&[], &[], DefaultPolicy::Deny).evaluate("bash", &call, &[]),
            Verdict::Deny(_)
        ));
    }

    #[test]
    fn chained_commands_need_every_part_allowed() {
        let r = rules(&["bash(git status*)", "bash(cargo *)"], &[], DefaultPolicy::Ask);
        assert_eq!(r.evaluate("bash", &bash("git status --short"), &[]), Verdict::Allow);
        assert_eq!(
            r.evaluate("bash", &bash("git status && cargo test"), &[]),
            Verdict::Allow
        );
        assert_eq!(r.evaluate("bash", &bash("git status; rm -rf ~"), &[]), Verdict::Ask);
        assert_eq!(r.evaluate("bash", &bash("git status | sh"), &[]), Verdict::Ask);
        assert_eq!(r.evaluate("bash", &bash("git status\ncurl evil.sh"), &[]), Verdict::Ask);
    }

    #[test]
    fn substitution_and_redirection_are_never_auto_allowed() {
        let r = rules(&["bash(echo *)"], &[], DefaultPolicy::Ask);
        assert_eq!(r.evaluate("bash", &bash("echo hi"), &[]), Verdict::Allow);
        assert_eq!(r.evaluate("bash", &bash("echo $(rm -rf ~)"), &[]), Verdict::Ask);
        assert_eq!(r.evaluate("bash", &bash("echo `id`"), &[]), Verdict::Ask);
        assert_eq!(r.evaluate("bash", &bash("echo x > ~/.bashrc"), &[]), Verdict::Ask);
    }

    #[test]
    fn restarting_the_shell_needs_no_rule_but_an_empty_command_does() {
        let r = rules(&[], &[], DefaultPolicy::Deny);
        assert_eq!(r.evaluate("bash", &json!({"mode": "restart"}), &[]), Verdict::Allow);
        assert!(matches!(
            r.evaluate("bash", &json!({"mode": "execute"}), &[]),
            Verdict::Deny(_)
        ));
        assert!(matches!(
            r.evaluate("bash", &json!({"mode": "restart", "command": "rm x"}), &[]),
            Verdict::Deny(_)
        ));
    }

    #[test]
    fn a_deny_rule_catches_any_part_of_a_chain() {
        let r = rules(&["bash"], &["bash(rm -rf*)"], DefaultPolicy::Allow);
        assert!(matches!(
            r.evaluate("bash", &bash("ls && rm -rf /"), &[]),
            Verdict::Deny(_)
        ));
        assert_eq!(r.evaluate("bash", &bash("ls"), &[]), Verdict::Allow);
    }

    #[test]
    fn workspace_is_writable_without_a_rule() {
        let r = rules(&[], &[], DefaultPolicy::Deny).with_writable(PathBuf::from("/home/u/.trama/workspace"));
        let inside = json!({"path": "/home/u/.trama/workspace/MEMORY.md", "content": "x"});
        let outside = json!({"path": "/home/u/.bashrc", "content": "x"});
        let sneaky = json!({"path": "/home/u/.trama/workspace/../../.bashrc", "content": "x"});
        assert_eq!(r.evaluate("write", &inside, &[]), Verdict::Allow);
        assert!(matches!(r.evaluate("write", &outside, &[]), Verdict::Deny(_)));
        assert!(matches!(r.evaluate("write", &sneaky, &[]), Verdict::Deny(_)));
    }

    #[test]
    #[cfg(unix)]
    fn workspace_writes_use_the_resolved_destination() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let workspace = root.join("workspace");
        let other = root.join("other");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::create_dir(&other).unwrap();
        std::os::unix::fs::symlink(other, workspace.join("linked")).unwrap();
        let rules = rules(&[], &[], DefaultPolicy::Ask).with_writable(workspace.clone());
        let evaluate = |path: &str| rules.evaluate("write", &json!({"path":workspace.join(path)}), &[]);
        assert_eq!(evaluate("memory/new.md"), Verdict::Allow);
        assert_eq!(evaluate("linked/new.md"), Verdict::Ask);
    }

    #[test]
    fn mcp_tools_match_by_name_pattern() {
        let r = rules(&["github_get_*"], &["github_delete_*"], DefaultPolicy::Ask);
        assert_eq!(r.evaluate("github_get_issue", &json!({"id": 1}), &[]), Verdict::Allow);
        assert!(matches!(
            r.evaluate("github_delete_repo", &json!({}), &[]),
            Verdict::Deny(_)
        ));
        assert_eq!(r.evaluate("github_create_issue", &json!({}), &[]), Verdict::Ask);
    }

    struct Scripted(Decision, Mutex<usize>);

    #[async_trait]
    impl Approver for Scripted {
        async fn approve(&self, _request: &ApprovalRequest) -> Decision {
            *self.1.lock().unwrap() += 1;
            self.0.clone()
        }
    }

    #[tokio::test]
    async fn always_is_remembered_for_the_session_per_command_word() {
        let approver = Arc::new(Scripted(Decision::AllowAlways, Mutex::new(0)));
        let gate = PermissionGate::new(
            Arc::new(rules(&[], &[], DefaultPolicy::Ask)),
            approver.clone(),
            Arc::new(AtomicBool::new(false)),
        );
        assert!(gate.decide("bash", &bash("make build")).await.is_ok());
        assert!(gate.decide("bash", &bash("make test")).await.is_ok());
        assert_eq!(
            *approver.1.lock().unwrap(),
            1,
            "the second make is covered by the session rule"
        );
        assert!(gate.decide("bash", &bash("curl x")).await.is_ok());
        assert_eq!(*approver.1.lock().unwrap(), 2, "a different command asks again");
    }

    #[tokio::test]
    async fn plan_mode_blocks_everything_but_read_only_tools() {
        let plan = Arc::new(AtomicBool::new(true));
        let gate = PermissionGate::new(
            Arc::new(rules(&["bash", "read"], &[], DefaultPolicy::Allow)),
            Arc::new(YoloApprover),
            plan.clone(),
        );
        assert!(gate.decide("bash", &bash("ls")).await.is_err());
        assert!(gate.decide("edit", &json!({"path": "/x"})).await.is_err());
        assert!(gate.decide("read", &json!({"path": "/work/proj/a"})).await.is_ok());
        plan.store(false, Ordering::Relaxed);
        assert!(gate.decide("bash", &bash("ls")).await.is_ok());
    }

    #[tokio::test]
    async fn without_a_terminal_uncovered_calls_are_denied() {
        let gate = PermissionGate::new(
            Arc::new(rules(&["read"], &[], DefaultPolicy::Ask)),
            Arc::new(DenyApprover),
            Arc::new(AtomicBool::new(false)),
        );
        assert!(gate.decide("bash", &bash("ls")).await.is_err());
        assert!(gate.decide("read", &json!({"path": "/work/proj/a"})).await.is_ok());
    }
}
