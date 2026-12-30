use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use trama::config::{self, Home};
use trama::harness::{Harness, LoadOptions, RunOptions, display_path, init_home};
use trama::headless;
use trama::models;
use trama::repl;
use trama::workspace::Workspace;

/// Agent harness on AWS Strands: tools, skills, MCP, configurable model.
///
/// With no arguments it opens the interactive session. With -p it runs one prompt and exits.
#[derive(Parser)]
#[command(name = "trama", version)]
struct Cli {
    /// Run one prompt and exit (`-` reads it from stdin)
    #[arg(short = 'p', long = "print", value_name = "PROMPT")]
    prompt: Option<String>,

    /// With -p: print a JSON object instead of text
    #[arg(long, requires = "prompt")]
    json: bool,

    /// Model, as provider/model-id (e.g. anthropic/claude-sonnet-5-6)
    #[arg(short, long, env = "TRAMA_MODEL", global = true)]
    model: Option<String>,

    /// Resume the latest session started in this directory
    #[arg(short = 'c', long = "continue", conflicts_with = "resume")]
    continue_last: bool,

    /// Resume the session with this id
    #[arg(short, long, value_name = "ID")]
    resume: Option<String>,

    /// Start in plan mode (read-only)
    #[arg(long)]
    plan: bool,

    /// No confirmations: run everything the deny rules do not block
    #[arg(long)]
    yolo: bool,

    /// Extra configuration file, applied last
    #[arg(long, value_name = "FILE", global = true)]
    config: Option<PathBuf>,

    /// Working directory (default: the current one)
    #[arg(short = 'C', long, value_name = "DIR", global = true)]
    cwd: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Create ~/.trama with an example configuration and the workspace (SOUL, AGENTS, MEMORY, HEARTBEAT)
    Init,
    /// Mark this project as trusted: enables its .mcp.json and its configuration
    Trust,
    /// Show what was loaded: configuration, models, tools, skills, MCP. Uses no network
    Check,
    /// List saved sessions
    Sessions,
    /// Start the gateway: Telegram, Slack, local HTTP API, heartbeat
    Gateway,
}

fn main() {
    let cli = Cli::parse();
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("error: {error}");
            std::process::exit(1);
        }
    };
    let outcome = runtime.block_on(run(cli));
    // A blocked read of stdin (the line editor, a pending confirmation) must not keep us alive.
    runtime.shutdown_background();
    if let Err(error) = outcome {
        eprintln!("error: {error:#}");
        std::process::exit(1);
    }
}

fn working_dir(cli: &Cli) -> Result<PathBuf> {
    let dir = match &cli.cwd {
        Some(dir) => dir.clone(),
        None => std::env::current_dir().context("cannot read the current directory")?,
    };
    dir.canonicalize()
        .with_context(|| format!("invalid directory {}", dir.display()))
}

async fn run(cli: Cli) -> Result<()> {
    let cwd = working_dir(&cli)?;
    if cli.cwd.is_some() {
        // Shell commands run in the process's directory, so move there for real.
        std::env::set_current_dir(&cwd)?;
    }
    let home = Home::locate()?;

    match cli.command {
        Some(Command::Init) => return init(&home, &cwd, cli.config.as_deref()),
        Some(Command::Trust) => {
            let project = config::project_root(&cwd);
            home.trust(&project)?;
            println!("Trusted project: {}", display_path(&project));
            println!("Its .mcp.json and .trama/config.toml (allow rules, hooks, models) now apply.");
            return Ok(());
        }
        _ => {}
    }

    // Commands that only print: let `trama check | head` end quietly instead of panicking on a
    // closed pipe. Not for the long-running modes, where a closed socket must not kill us.
    #[cfg(unix)]
    if matches!(cli.command, Some(Command::Check | Command::Sessions)) {
        // SAFETY: restoring the default disposition of SIGPIPE is async-signal-safe and happens
        // before any output is written.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    }

    let options = LoadOptions {
        cwd: Some(cwd.clone()),
        home: None,
        config: cli.config.clone(),
        skip_mcp: matches!(cli.command, Some(Command::Check | Command::Sessions)),
    };
    let harness = Arc::new(Harness::load(options).await?);
    if let Some(model) = &cli.model {
        models::check(&harness.config, model)?;
    }

    let session = match (&cli.resume, cli.continue_last) {
        (Some(id), _) => {
            anyhow::ensure!(
                harness.sessions.exists(id),
                "session `{id}` not found (see `trama sessions`)"
            );
            Some(id.clone())
        }
        (None, true) => Some(
            harness
                .sessions
                .latest_for(&cwd)
                .context("no earlier session in this directory")?,
        ),
        (None, false) => None,
    };

    let outcome = match cli.command {
        Some(Command::Check) => {
            check(&harness);
            Ok(())
        }
        Some(Command::Sessions) => {
            sessions(&harness);
            Ok(())
        }
        Some(Command::Gateway) => trama::gateway::run(harness.clone()).await,
        Some(Command::Init | Command::Trust) => unreachable!("handled above"),
        None => {
            let options = RunOptions {
                model: cli.model,
                session,
                plan: cli.plan,
                yolo: cli.yolo,
            };
            match cli.prompt {
                Some(prompt) => headless::run(harness.clone(), prompt, cli.json, options).await,
                None => repl::run(harness.clone(), options).await,
            }
        }
    };
    harness.shutdown().await;
    outcome
}

fn init(home: &Home, cwd: &std::path::Path, extra: Option<&std::path::Path>) -> Result<()> {
    // Read the config first, in case it moves the workspace.
    let project = config::project_root(cwd);
    let workspace_dir = config::load(home, &project, home.is_trusted(&project), extra)
        .ok()
        .and_then(|(config, _)| config.workspace.dir)
        .unwrap_or_else(|| home.default_workspace());
    let created = init_home(home, &Workspace::new(workspace_dir))?;
    if created.is_empty() {
        println!("Already initialized: {}", display_path(&home.0));
    }
    for path in created {
        println!("created  {}", display_path(&path));
    }
    println!("\nNext steps:");
    println!("  1. export ANTHROPIC_API_KEY=...        (or another provider in config.toml)");
    println!("  2. trama check                         (check what gets loaded)");
    println!("  3. trama                               (interactive session)");
    Ok(())
}

fn sessions(harness: &Harness) {
    let list = harness.sessions.list();
    if list.is_empty() {
        println!("No saved sessions.");
    }
    for info in list {
        let when: chrono::DateTime<chrono::Local> = info.modified.into();
        let cwd = info.meta.map(|meta| display_path(&meta.cwd)).unwrap_or_default();
        println!(
            "{:<26} {}  {:<28} {}",
            info.id,
            when.format("%Y-%m-%d %H:%M"),
            cwd,
            info.preview
        );
    }
}

fn yes_no(flag: bool) -> &'static str {
    if flag { "yes" } else { "no" }
}

/// The variable a provider's key is read from, when it needs one.
fn key_variable(harness: &Harness, spec: &str) -> Option<String> {
    let (provider, _) = models::split_spec(spec).ok()?;
    if let Some(custom) = harness.config.providers.get(provider) {
        return custom.api_key_env.clone();
    }
    match provider {
        "anthropic" => Some("ANTHROPIC_API_KEY".to_owned()),
        "openai" => Some("OPENAI_API_KEY".to_owned()),
        _ => None,
    }
}

fn check(harness: &Harness) {
    let config = &harness.config;
    println!("trama {}", env!("CARGO_PKG_VERSION"));
    println!("\nDirectories");
    println!("  home       {}", display_path(&harness.home.0));
    println!(
        "  project    {}  (trusted: {})",
        display_path(&harness.project),
        yes_no(harness.trusted)
    );
    println!("  workspace  {}", display_path(harness.workspace.dir()));

    println!("\nConfiguration");
    if harness.report.files.is_empty() {
        println!("  no file: built-in defaults (create ~/.trama/config.toml with `trama init`)");
    }
    for file in &harness.report.files {
        println!("  {}", display_path(file));
    }
    if !harness.report.ignored_project_keys.is_empty() {
        println!(
            "  ! untrusted project, ignored keys: {}  (`trama trust` to enable them)",
            harness.report.ignored_project_keys.join(", ")
        );
    }

    println!("\nModels");
    let mut rows = vec![("main", config.models.default.as_str())];
    rows.extend(config.models.fallback.iter().map(|spec| ("fallback", spec.as_str())));
    rows.push(("subagent", config.models.subagent()));
    rows.push(("compaction", config.models.compact()));
    for (role, spec) in rows {
        let key = match key_variable(harness, spec) {
            Some(var) if std::env::var(&var).is_ok_and(|value| !value.is_empty()) => format!("{var} is set"),
            Some(var) => format!("! {var} is NOT set"),
            None => "no key required by the config".to_owned(),
        };
        println!("  {role:<14} {spec:<40} {key}");
    }

    println!("\nTools");
    println!("  core   read, write, edit, bash");
    println!(
        "  extra  {}",
        if config.tools.extra.is_empty() {
            "none".to_owned()
        } else {
            config.tools.extra.join(", ")
        }
    );

    println!("\nPermissions (default: {:?})", config.permissions.default);
    println!("  allow  {}", config.permissions.allow.join("  "));
    println!("  deny   {}", config.permissions.deny.join("  "));

    println!("\nSkills");
    if harness.skill_dirs.is_empty() {
        println!("  no folder found (~/.trama/skills, .trama/skills, .claude/skills)");
    }
    for dir in &harness.skill_dirs {
        println!("  {}", display_path(dir));
    }
    for (name, description) in harness.skills() {
        let short: String = description.chars().take(70).collect();
        println!("    {name}: {short}");
    }

    println!("\nMCP");
    if harness.mcp_files.is_empty() && harness.mcp_skipped.is_empty() {
        println!("  no file (~/.trama/mcp.json, <project>/.mcp.json)");
    }
    for file in &harness.mcp_files {
        println!("  {}  [{}]", display_path(file), mcp_servers(file).join(", "));
    }
    for file in &harness.mcp_skipped {
        println!("  ! {} ignored: untrusted project (`trama trust`)", display_path(file));
    }

    if !harness.commands.is_empty() {
        println!("\nCustom commands");
        for command in harness.commands.values() {
            println!("  /{:<16} {}", command.name, command.description);
        }
    }
    if !config.hooks.pre_tool.is_empty() || !config.hooks.post_tool.is_empty() {
        println!(
            "\nHooks: {} pre_tool, {} post_tool",
            config.hooks.pre_tool.len(),
            config.hooks.post_tool.len()
        );
    }

    let gateway = &config.gateway;
    println!("\nGateway");
    println!(
        "  telegram   {}  ({} allowed users)",
        yes_no(gateway.telegram.enabled),
        gateway.telegram.allowed_users.len()
    );
    println!(
        "  slack      {}  ({} allowed users, Socket Mode)",
        yes_no(gateway.slack.enabled),
        gateway.slack.allowed_users.len()
    );
    println!("  http       {}  ({})", yes_no(gateway.http.enabled), gateway.http.bind);
    println!(
        "  heartbeat  {}  (every {} min, checklist: {})",
        yes_no(gateway.heartbeat.enabled),
        gateway.heartbeat.every_minutes,
        if harness.workspace.heartbeat_tasks().is_some() {
            "present"
        } else {
            "empty"
        }
    );
}

/// Server names in an `mcpServers` file, for display only.
fn mcp_servers(file: &std::path::Path) -> Vec<String> {
    let Some(json) = std::fs::read_to_string(file)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
    else {
        return vec!["unreadable file".to_owned()];
    };
    let servers = json.get("mcpServers").unwrap_or(&json);
    servers
        .as_object()
        .map(|map| map.keys().cloned().collect())
        .unwrap_or_default()
}
