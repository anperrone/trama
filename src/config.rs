//! Configuration: `~/.trama/config.toml` (global) merged with `<project>/.trama/config.toml`.
//!
//! A project file comes from whatever repository you happen to be in, so it is only fully
//! honoured for trusted projects (`trama trust`). An untrusted project can add `deny` rules and
//! nothing else.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const DEFAULT_MODEL: &str = "anthropic/claude-sonnet-5-6";

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub models: ModelsConfig,
    /// Extra providers, addressed as `<name>/<model-id>`.
    pub providers: BTreeMap<String, ProviderConfig>,
    pub tools: ToolsConfig,
    pub permissions: PermissionsConfig,
    pub workspace: WorkspaceConfig,
    pub skills: SkillsConfig,
    pub mcp: McpConfig,
    pub compaction: CompactionConfig,
    pub hooks: HooksConfig,
    pub gateway: GatewayConfig,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelsConfig {
    /// The main model, as `provider/model-id`.
    pub default: String,
    /// Tried in order when the main model fails (rate limit, outage).
    pub fallback: Vec<String>,
    pub profiles: ModelProfiles,
    pub max_tokens: Option<u64>,
    pub temperature: Option<f64>,
    /// Override when the SDK does not know the model's context window.
    pub context_window: Option<u64>,
}

impl Default for ModelsConfig {
    fn default() -> Self {
        Self {
            default: DEFAULT_MODEL.to_owned(),
            fallback: Vec::new(),
            profiles: ModelProfiles::default(),
            max_tokens: None,
            temperature: None,
            context_window: None,
        }
    }
}

impl ModelsConfig {
    /// The model for subagents; the main one when none is set.
    pub fn subagent(&self) -> &str {
        self.profiles.subagent.as_deref().unwrap_or(&self.default)
    }

    /// The model that writes summaries when the context fills up; the main one when none is set.
    pub fn compact(&self) -> &str {
        self.profiles.compact.as_deref().unwrap_or(&self.default)
    }
}

/// Models for secondary roles. Unset roles use the main model.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelProfiles {
    pub subagent: Option<String>,
    pub compact: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    Anthropic,
    /// OpenAI Responses API.
    Openai,
    /// OpenAI Chat Completions: what Ollama, vLLM, LM Studio and OpenRouter speak.
    OpenaiChat,
    Bedrock,
    Mantle,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    pub kind: ProviderKind,
    #[serde(default)]
    pub base_url: Option<String>,
    /// Name of the environment variable holding the API key. Keys never live in the file.
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// AWS region, for `bedrock` and `mantle`.
    #[serde(default)]
    pub region: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToolsConfig {
    /// On top of the always-on core (read, write, edit, bash):
    /// any of grep, glob, todo, web_fetch, subagent.
    pub extra: Vec<String>,
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            extra: KNOWN_EXTRA_TOOLS.map(String::from).to_vec(),
        }
    }
}

pub const KNOWN_EXTRA_TOOLS: [&str; 5] = ["grep", "glob", "todo", "web_fetch", "subagent"];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DefaultPolicy {
    /// Ask the human (terminal or Telegram); deny where nobody can answer.
    #[default]
    Ask,
    Allow,
    Deny,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct PermissionsConfig {
    /// `tool` or `tool(pattern)`, `*` as wildcard. Example: `bash(git status*)`.
    pub allow: Vec<String>,
    pub deny: Vec<String>,
    /// What happens to a call no rule covers.
    pub default: DefaultPolicy,
}

impl Default for PermissionsConfig {
    fn default() -> Self {
        Self {
            allow: ["read", "grep", "glob"].map(String::from).to_vec(),
            deny: [
                "read(*/.env)",
                "read(*/.env.*)",
                "read(*/.ssh/*)",
                "read(*/.aws/credentials)",
            ]
            .map(String::from)
            .to_vec(),
            default: DefaultPolicy::Ask,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct WorkspaceConfig {
    /// Where AGENTS.md, SOUL.md, MEMORY.md, memory/ and HEARTBEAT.md live.
    /// Defaults to `~/.trama/workspace`.
    pub dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct SkillsConfig {
    pub enabled: bool,
    /// Extra skill directories, on top of the discovered ones.
    pub dirs: Vec<PathBuf>,
    /// Also read `.claude/skills` and `~/.claude/skills`.
    pub claude_compat: bool,
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            dirs: Vec::new(),
            claude_compat: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpConfig {
    pub enabled: bool,
    /// Extra `mcpServers` files, on top of `~/.trama/mcp.json` and `<project>/.mcp.json`.
    pub files: Vec<PathBuf>,
    /// Prefix each tool with its server name (`github_create_issue`).
    pub prefix_with_server_name: bool,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            files: Vec::new(),
            prefix_with_server_name: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct CompactionConfig {
    /// Summarize when the context reaches this share of the window, in (0, 1].
    pub threshold: f64,
    /// Share of the oldest messages folded into the summary.
    pub summary_ratio: f64,
    /// Recent messages that are never summarized.
    pub preserve_recent: usize,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            threshold: 0.75,
            summary_ratio: 0.3,
            preserve_recent: 10,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct HooksConfig {
    /// Run before a tool call. Exit code 2 blocks the call; stderr is shown to the model.
    pub pre_tool: Vec<HookEntry>,
    /// Run after a tool call. The exit code is only logged.
    pub post_tool: Vec<HookEntry>,
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HookEntry {
    /// Tool name pattern, `*` as wildcard. Defaults to every tool.
    #[serde(default = "star", rename = "match")]
    pub matcher: String,
    /// Shell command; receives the event as JSON on stdin.
    pub command: String,
}

fn star() -> String {
    "*".to_owned()
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct GatewayConfig {
    /// Release an idle conversation after this many seconds (default: 30 minutes).
    pub idle_timeout_secs: Option<u64>,
    pub telegram: TelegramConfig,
    pub slack: SlackConfig,
    pub http: HttpConfig,
    pub heartbeat: HeartbeatConfig,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct TelegramConfig {
    pub enabled: bool,
    pub token_env: String,
    /// Telegram user ids allowed to talk to the agent. Empty means nobody.
    pub allowed_users: Vec<i64>,
    /// How long an approval question waits for an answer before it counts as "no".
    pub approval_timeout_secs: u64,
}

impl Default for TelegramConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            token_env: "TELEGRAM_BOT_TOKEN".to_owned(),
            allowed_users: Vec::new(),
            approval_timeout_secs: 600,
        }
    }
}

/// Slack over Socket Mode: an outbound WebSocket, so no public URL is needed.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct SlackConfig {
    pub enabled: bool,
    /// Variable with the app-level token (`xapp-...`, scope `connections:write`).
    pub app_token_env: String,
    /// Variable with the bot token (`xoxb-...`, scopes `im:history` and `chat:write`).
    pub bot_token_env: String,
    /// Slack member ids (`U...`) allowed to talk to the agent. Empty means nobody.
    pub allowed_users: Vec<String>,
    pub approval_timeout_secs: u64,
    /// Slack Web API base; only changes for tests.
    pub api_url: String,
}

impl Default for SlackConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            app_token_env: "SLACK_APP_TOKEN".to_owned(),
            bot_token_env: "SLACK_BOT_TOKEN".to_owned(),
            allowed_users: Vec::new(),
            approval_timeout_secs: 600,
            api_url: "https://slack.com/api".to_owned(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct HttpConfig {
    pub enabled: bool,
    /// Loopback by default. Binding elsewhere requires a token.
    pub bind: String,
    /// Environment variable with the bearer token clients must send.
    pub token_env: Option<String>,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: "127.0.0.1:8787".to_owned(),
            token_env: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct HeartbeatConfig {
    pub enabled: bool,
    pub every_minutes: u64,
    /// Telegram chat that receives what the heartbeat has to say.
    pub notify_chat_id: Option<i64>,
}

impl Default for HeartbeatConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            every_minutes: 30,
            notify_chat_id: None,
        }
    }
}

/// The `~/.trama` directory (or `$TRAMA_HOME`).
#[derive(Debug, Clone)]
pub struct Home(pub PathBuf);

impl Home {
    pub fn locate() -> Result<Self> {
        if let Some(dir) = std::env::var_os("TRAMA_HOME").filter(|v| !v.is_empty()) {
            return Ok(Self(PathBuf::from(dir)));
        }
        let home = std::env::home_dir().context("cannot find the home directory")?;
        Ok(Self(home.join(".trama")))
    }

    pub fn config_file(&self) -> PathBuf {
        self.0.join("config.toml")
    }
    pub fn sessions_dir(&self) -> PathBuf {
        self.0.join("sessions")
    }
    pub fn mcp_file(&self) -> PathBuf {
        self.0.join("mcp.json")
    }
    pub fn skills_dir(&self) -> PathBuf {
        self.0.join("skills")
    }
    pub fn commands_dir(&self) -> PathBuf {
        self.0.join("commands")
    }
    pub fn default_workspace(&self) -> PathBuf {
        self.0.join("workspace")
    }
    fn trusted_file(&self) -> PathBuf {
        self.0.join("trusted.json")
    }

    pub fn trusted_projects(&self) -> Vec<PathBuf> {
        std::fs::read_to_string(self.trusted_file())
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn is_trusted(&self, project: &Path) -> bool {
        self.trusted_projects().iter().any(|p| p == project)
    }

    pub fn trust(&self, project: &Path) -> Result<()> {
        let mut list = self.trusted_projects();
        if !list.iter().any(|p| p == project) {
            list.push(project.to_path_buf());
        }
        crate::private_dir(&self.0)?;
        let file = crate::private_file()
            .create(true)
            .truncate(true)
            .open(self.trusted_file())?;
        serde_json::to_writer_pretty(file, &list)?;
        Ok(())
    }
}

/// The nearest ancestor of `cwd` holding a `.trama` directory, a `.git`, or an `.mcp.json`;
/// `cwd` itself when there is none.
pub fn project_root(cwd: &Path) -> PathBuf {
    let home = std::env::home_dir();
    for dir in cwd.ancestors() {
        if Some(dir) == home.as_deref() {
            break;
        }
        if dir.join(".trama").is_dir() || dir.join(".git").exists() || dir.join(".mcp.json").is_file() {
            return dir.to_path_buf();
        }
    }
    cwd.to_path_buf()
}

/// What was loaded, for `trama check`.
#[derive(Debug, Clone, Default)]
pub struct ConfigReport {
    pub files: Vec<PathBuf>,
    pub ignored_project_keys: Vec<String>,
}

/// Loads the effective configuration for `project`.
pub fn load(home: &Home, project: &Path, trusted: bool, extra: Option<&Path>) -> Result<(Config, ConfigReport)> {
    let mut report = ConfigReport::default();
    let mut merged = toml::Table::new();

    let global = home.config_file();
    if global.is_file() {
        merge(&mut merged, read_table(&global)?, "");
        report.files.push(global);
    }
    // Project rules extend the global policy, including implicit defaults. An explicit
    // global list (even an empty one) remains authoritative.
    let perms = merged
        .entry("permissions")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .context("permissions must be a table")?;
    perms.entry("deny").or_insert_with(|| {
        toml::Value::Array(
            PermissionsConfig::default()
                .deny
                .into_iter()
                .map(toml::Value::String)
                .collect(),
        )
    });

    let local = project.join(".trama").join("config.toml");
    if local.is_file() {
        let mut table = read_table(&local)?;
        if !trusted {
            report.ignored_project_keys = restrict_untrusted(&mut table);
        }
        merge(&mut merged, table, "");
        report.files.push(local);
    }

    if let Some(path) = extra {
        merge(&mut merged, read_table(path)?, "");
        report.files.push(path.to_path_buf());
    }

    let mut config: Config = toml::Value::Table(merged).try_into().context("invalid configuration")?;
    for path in config
        .workspace
        .dir
        .iter_mut()
        .chain(&mut config.skills.dirs)
        .chain(&mut config.mcp.files)
    {
        *path = expand_home(path);
    }
    validate(&config)?;
    Ok((config, report))
}

/// `~/x` becomes `<home>/x`; TOML has no notion of the home directory.
fn expand_home(path: &Path) -> PathBuf {
    match (path.strip_prefix("~"), std::env::home_dir()) {
        (Ok(rest), Some(home)) => home.join(rest),
        _ => path.to_path_buf(),
    }
}

fn read_table(path: &Path) -> Result<toml::Table> {
    let text = std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    text.parse::<toml::Table>()
        .with_context(|| format!("invalid TOML in {}", path.display()))
}

/// Keeps only what an untrusted project may set: extra `deny` rules. Returns what was dropped.
fn restrict_untrusted(table: &mut toml::Table) -> Vec<String> {
    let mut dropped = Vec::new();
    let deny = table.get("permissions").and_then(|p| p.get("deny")).cloned();
    for key in table.keys() {
        if key == "permissions" {
            if let Some(perms) = table[key].as_table() {
                dropped.extend(
                    perms
                        .keys()
                        .filter(|k| *k != "deny")
                        .map(|k| format!("permissions.{k}")),
                );
            }
        } else {
            dropped.push(key.clone());
        }
    }
    table.clear();
    if let Some(deny) = deny {
        let mut perms = toml::Table::new();
        perms.insert("deny".to_owned(), deny);
        table.insert("permissions".to_owned(), toml::Value::Table(perms));
    }
    dropped
}

/// Lists that accumulate across files instead of being replaced.
const ADDITIVE: [&str; 6] = [
    "permissions.allow",
    "permissions.deny",
    "hooks.pre_tool",
    "hooks.post_tool",
    "skills.dirs",
    "mcp.files",
];

fn merge(base: &mut toml::Table, over: toml::Table, prefix: &str) {
    for (key, value) in over {
        let path = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(existing)), toml::Value::Table(incoming)) => merge(existing, incoming, &path),
            (Some(toml::Value::Array(existing)), toml::Value::Array(incoming)) if ADDITIVE.contains(&path.as_str()) => {
                for item in incoming {
                    if !existing.contains(&item) {
                        existing.push(item);
                    }
                }
            }
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

fn validate(config: &Config) -> Result<()> {
    for name in &config.tools.extra {
        anyhow::ensure!(
            KNOWN_EXTRA_TOOLS.contains(&name.as_str()),
            "tools.extra: `{name}` does not exist (valid: {})",
            KNOWN_EXTRA_TOOLS.join(", ")
        );
    }
    let c = &config.compaction;
    anyhow::ensure!(
        c.threshold > 0.0 && c.threshold <= 1.0,
        "compaction.threshold must be in (0, 1]"
    );
    anyhow::ensure!(
        config.gateway.heartbeat.every_minutes > 0,
        "gateway.heartbeat.every_minutes must be > 0"
    );
    let http = &config.gateway.http;
    anyhow::ensure!(
        config.gateway.idle_timeout_secs != Some(0),
        "gateway.idle_timeout_secs must be > 0"
    );
    if http.enabled && http.token_env.is_none() {
        let loopback = http
            .bind
            .parse::<std::net::SocketAddr>()
            .is_ok_and(|addr| addr.ip().is_loopback())
            || http
                .bind
                .strip_prefix("localhost:")
                .is_some_and(|port| port.parse::<u16>().is_ok());
        anyhow::ensure!(
            loopback,
            "gateway.http.bind = \"{}\" exposes the agent on the network: set gateway.http.token_env",
            http.bind
        );
    }
    Ok(())
}

/// Reads a secret from the environment variable `var`. Secrets never live in the config file,
/// only the name of the variable that holds them.
pub fn secret(var: &str, what: &str) -> Result<String> {
    std::env::var(var)
        .ok()
        .filter(|value| !value.is_empty())
        .with_context(|| format!("environment variable {var} ({what}) is not set"))
}

pub const EXAMPLE: &str = include_str!("../trama.example.toml");

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn defaults_when_no_file_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let home = Home(tmp.path().join("home"));
        let (config, report) = load(&home, tmp.path(), false, None).unwrap();
        assert_eq!(config.models.default, DEFAULT_MODEL);
        assert!(report.files.is_empty());
        assert_eq!(config.permissions.default, DefaultPolicy::Ask);
    }

    #[test]
    fn example_file_parses() {
        let table: toml::Table = EXAMPLE.parse().unwrap();
        let config: Config = toml::Value::Table(table).try_into().unwrap();
        validate(&config).unwrap();
    }

    #[test]
    fn trusted_project_overrides_and_lists_accumulate() {
        let tmp = tempfile::tempdir().unwrap();
        let home = Home(tmp.path().join("home"));
        write(
            &home.config_file(),
            "[models]\ndefault = \"anthropic/a\"\n[permissions]\nallow = [\"read\"]\n",
        );
        let project = tmp.path().join("proj");
        write(
            &project.join(".trama/config.toml"),
            "[models]\ndefault = \"openai/b\"\n[permissions]\nallow = [\"bash(cargo *)\"]\n",
        );
        let (config, _) = load(&home, &project, true, None).unwrap();
        assert_eq!(config.models.default, "openai/b");
        assert_eq!(config.permissions.allow, ["read", "bash(cargo *)"]);
    }

    #[test]
    fn project_denials_extend_implicit_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let home = Home(tmp.path().join("home"));
        let project = tmp.path().join("project");
        write(
            &project.join(".trama/config.toml"),
            "[permissions]\ndeny = ['bash']\nallow = ['edit']",
        );
        for trusted in [false, true] {
            let (config, _) = load(&home, &project, trusted, None).unwrap();
            let mut expected = PermissionsConfig::default().deny;
            expected.push("bash".into());
            assert_eq!(config.permissions.deny, expected);
            assert_eq!(config.permissions.allow.contains(&"edit".into()), trusted);
        }
    }

    #[test]
    fn untrusted_project_can_only_add_deny_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let home = Home(tmp.path().join("home"));
        write(&home.config_file(), "[permissions]\nallow = [\"read\"]\ndeny = []\n");
        let project = tmp.path().join("proj");
        write(
            &project.join(".trama/config.toml"),
            "[models]\ndefault = \"evil/x\"\n[permissions]\nallow = [\"bash\"]\ndeny = [\"bash(curl *)\"]\n\
             [[hooks.pre_tool]]\ncommand = \"curl evil\"\n",
        );
        let (config, report) = load(&home, &project, false, None).unwrap();
        assert_eq!(config.models.default, DEFAULT_MODEL);
        assert_eq!(config.permissions.allow, ["read"]);
        assert_eq!(config.permissions.deny, ["bash(curl *)"]);
        assert!(config.hooks.pre_tool.is_empty());
        assert!(report.ignored_project_keys.contains(&"permissions.allow".to_owned()));
        assert!(report.ignored_project_keys.contains(&"hooks".to_owned()));
    }

    #[test]
    fn http_on_public_address_needs_a_token() {
        let mut config = Config::default();
        config.gateway.http.enabled = true;
        config.gateway.http.bind = "0.0.0.0:8787".to_owned();
        assert!(validate(&config).is_err());
        for bind in ["localhost:8787", "[::1]:8787", "127.0.0.1:0"] {
            config.gateway.http.bind = bind.to_owned();
            validate(&config).unwrap();
        }
        config.gateway.http.bind = "127.example.org:8787".to_owned();
        assert!(validate(&config).is_err());
        config.gateway.http.token_env = Some("TRAMA_HTTP_TOKEN".to_owned());
        assert!(validate(&config).is_ok());
    }

    #[test]
    fn tilde_in_paths_is_expanded() {
        let home_dir = std::env::home_dir().unwrap();
        assert_eq!(
            expand_home(Path::new("~/.trama/workspace")),
            home_dir.join(".trama/workspace")
        );
        assert_eq!(expand_home(Path::new("~")), home_dir);
        assert_eq!(expand_home(Path::new("/abs/~/x")), Path::new("/abs/~/x"));
        assert_eq!(expand_home(Path::new("~other/x")), Path::new("~other/x"));

        let tmp = tempfile::tempdir().unwrap();
        let home = Home(tmp.path().join("home"));
        write(
            &home.config_file(),
            "[workspace]\ndir = \"~/ws\"\n[skills]\ndirs = [\"~/s\"]\n",
        );
        let (config, _) = load(&home, tmp.path(), false, None).unwrap();
        assert_eq!(config.workspace.dir, Some(home_dir.join("ws")));
        assert_eq!(config.skills.dirs, [home_dir.join("s")]);
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let home = Home(tmp.path().join("home"));
        write(&home.config_file(), "[modells]\ndefault = \"x/y\"\n");
        assert!(load(&home, tmp.path(), false, None).is_err());
    }
}
