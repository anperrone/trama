//! The interactive terminal: streaming output, slash commands, confirmations, plan mode.

use std::io::{BufRead, Write};
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use rustyline::DefaultEditor;
use rustyline::error::ReadlineError;
use serde_json::Value;
use strands::CancelOptions;

use crate::harness::{AgentSpec, Conversation, Harness, RunOptions, TurnEvent, display_path};
use crate::permissions::{ApprovalRequest, Approver, Decision, YoloApprover, subject};
use crate::session;
use crate::workspace::Channel;

const DIM: &str = "\x1b[2m";
const RED: &str = "\x1b[31m";
const BOLD: &str = "\x1b[1m";
const RESET: &str = "\x1b[0m";

/// Asks on the terminal. Tool calls can run concurrently, so questions are taken one at a time.
#[derive(Default)]
pub struct TerminalApprover {
    turn: tokio::sync::Mutex<()>,
}

pub fn parse_answer(answer: &str) -> Decision {
    match answer.trim().to_lowercase().as_str() {
        "y" | "yes" => Decision::Allow,
        "a" | "always" => Decision::AllowAlways,
        _ => Decision::Deny,
    }
}

#[async_trait]
impl Approver for TerminalApprover {
    async fn approve(&self, request: &ApprovalRequest) -> Decision {
        let _one_at_a_time = self.turn.lock().await;
        let summary = request.summary();
        let answer = tokio::task::spawn_blocking(move || {
            eprint!("\n{BOLD}  Permission needed{RESET}  {summary}\n  [y]es  [n]o  [a]lways this session > ");
            let _ = std::io::stderr().flush();
            let mut line = String::new();
            // End of input (a closed terminal) reads as "no".
            match std::io::stdin().lock().read_line(&mut line) {
                Ok(0) | Err(_) => String::new(),
                Ok(_) => line,
            }
        })
        .await
        .unwrap_or_default();
        parse_answer(&answer)
    }
}

/// Prints a turn as it streams.
struct Printer {
    at_line_start: bool,
}

impl Printer {
    fn fresh_line(&mut self) {
        if !self.at_line_start {
            println!();
            self.at_line_start = true;
        }
    }
}

/// The one thing worth showing about a call: its command, path or URL.
fn call_label(name: &str, input: &Value) -> String {
    let cwd = std::env::current_dir().unwrap_or_default();
    let mut label: String = match name {
        "bash" | "shell" | "read" | "write" | "edit" | "web_fetch" => subject(name, input, &cwd),
        "grep" | "glob" => input["pattern"].as_str().unwrap_or_default().to_owned(),
        "subagent" => input["task"].as_str().unwrap_or_default().to_owned(),
        "skills" => input["skill_name"].as_str().unwrap_or_default().to_owned(),
        _ => input.to_string(),
    };
    label = label.split_whitespace().collect::<Vec<_>>().join(" ");
    if label.chars().count() > 100 {
        label = label.chars().take(100).collect::<String>() + "…";
    }
    label
}

impl Printer {
    fn event(&mut self, event: TurnEvent<'_>) {
        match event {
            TurnEvent::Text(delta) => {
                print!("{delta}");
                let _ = std::io::stdout().flush();
                if let Some(last) = delta.chars().last() {
                    self.at_line_start = last == '\n';
                }
            }
            TurnEvent::ToolStart { name, input } => {
                self.fresh_line();
                println!("{DIM}  ⏺ {name}  {}{RESET}", call_label(name, input));
            }
            TurnEvent::ToolEnd { name, ok: false } => {
                self.fresh_line();
                println!("{RED}  ✗ {name} failed{RESET}");
            }
            TurnEvent::ToolEnd { .. } => {}
        }
    }
}

const HELP: &str = "\
  /help              this list
  /model [id]        show or switch the model (provider/model-id), keeping the conversation
  /plan [on|off]     plan mode: read-only, the agent proposes before it acts
  /new               new session
  /sessions          saved sessions
  /resume <id>       resume a session
  /tools             available tools
  /skills            available skills
  /status            model, session, tokens used
  /quit              exit (also Ctrl-D)
  Ctrl-C             stops the running turn";

enum Flow {
    Continue,
    Quit,
    /// Send this text to the model.
    Prompt(String),
}

struct Repl {
    harness: Arc<Harness>,
    conversation: Conversation,
    approver: Arc<dyn Approver>,
    tokens: (u64, u64),
}

impl Repl {
    async fn switch_session(&mut self, id: &str) -> Result<()> {
        let spec = AgentSpec::new(Channel::Terminal, self.approver.clone()).with(
            Some(self.conversation.model().to_owned()),
            self.conversation.plan_mode(),
        );
        let next = Conversation::open(self.harness.clone(), id, spec)?;
        let previous = std::mem::replace(&mut self.conversation, next);
        previous.close().await;
        Ok(())
    }

    async fn command(&mut self, line: &str) -> Flow {
        let (name, rest) = match line[1..].split_once(char::is_whitespace) {
            Some((name, rest)) => (name, rest.trim()),
            None => (&line[1..], ""),
        };
        match name {
            "help" | "?" => {
                println!("{HELP}");
                for command in self.harness.commands.values() {
                    println!("  /{:<17} {}", command.name, command.description);
                }
            }
            "quit" | "exit" | "q" => return Flow::Quit,
            "model" if rest.is_empty() => {
                println!("  model: {}", self.conversation.model());
                let fallback = &self.harness.config.models.fallback;
                if !fallback.is_empty() {
                    println!("  fallback: {}", fallback.join(", "));
                }
            }
            "model" => match self.conversation.set_model(rest).await {
                Ok(()) => println!("  model: {rest}"),
                Err(error) => println!("{RED}  {error:#}{RESET}"),
            },
            "plan" => {
                let on = match rest {
                    "on" => true,
                    "off" => false,
                    _ => !self.conversation.plan_mode(),
                };
                self.conversation.set_plan_mode(on);
                println!("  plan mode: {}", if on { "on (read-only)" } else { "off" });
            }
            "new" => match self.switch_session(&session::new_id()).await {
                Ok(()) => println!("  new session: {}", self.conversation.session_id()),
                Err(error) => println!("{RED}  {error:#}{RESET}"),
            },
            "sessions" => {
                for info in self.harness.sessions.list().into_iter().take(15) {
                    println!("  {:<24} {}", info.id, info.preview);
                }
            }
            "resume" if rest.is_empty() => println!("  usage: /resume <id>  (see /sessions)"),
            "resume" if !self.harness.sessions.exists(rest) => println!("  session `{rest}` not found"),
            "resume" => match self.switch_session(rest).await {
                Ok(()) => println!(
                    "  resumed {} ({} messages)",
                    self.conversation.session_id(),
                    self.conversation.message_count()
                ),
                Err(error) => println!("{RED}  {error:#}{RESET}"),
            },
            "tools" => {
                let mut names: Vec<String> = self
                    .conversation
                    .agent()
                    .tools()
                    .iter()
                    .map(|tool| tool.name().to_owned())
                    .collect();
                names.sort();
                println!("  {}", names.join(", "));
            }
            "skills" => {
                let skills = self.harness.skills();
                if skills.is_empty() {
                    println!("  no skills (folders: ~/.trama/skills, .trama/skills, .claude/skills)");
                }
                for (name, description) in skills {
                    println!("  {name}: {description}");
                }
            }
            "status" => {
                println!("  model:    {}", self.conversation.model());
                println!(
                    "  session:  {} ({} messages)",
                    self.conversation.session_id(),
                    self.conversation.message_count()
                );
                println!("  tokens:   {} in, {} out", self.tokens.0, self.tokens.1);
                println!(
                    "  plan:     {}",
                    if self.conversation.plan_mode() { "on" } else { "off" }
                );
            }
            other => match self.harness.commands.get(other) {
                Some(command) => return Flow::Prompt(command.render(rest)),
                None => println!("  unknown command: /{other}  (/help for the list)"),
            },
        }
        Flow::Continue
    }

    async fn turn(&mut self, prompt: &str) {
        let cancel = self.conversation.cancel_handle();
        let mut printer = Printer { at_line_start: true };
        let mut print = |event: TurnEvent<'_>| printer.event(event);
        let outcome = {
            let turn = self.conversation.turn(prompt, &mut print);
            tokio::pin!(turn);
            loop {
                tokio::select! {
                    outcome = &mut turn => break outcome,
                    _ = tokio::signal::ctrl_c() => {
                        cancel.cancel(CancelOptions::default());
                        eprintln!("\n{DIM}  interrupted{RESET}");
                    }
                }
            }
        };
        printer.fresh_line();
        match outcome {
            Ok(outcome) => self.tokens = (outcome.input_tokens, outcome.output_tokens),
            Err(error) => println!("{RED}  error: {error:#}{RESET}"),
        }
    }
}

pub async fn run(harness: Arc<Harness>, options: RunOptions) -> Result<()> {
    let approver: Arc<dyn Approver> = if options.yolo {
        Arc::new(YoloApprover)
    } else {
        Arc::new(TerminalApprover::default())
    };
    let spec = AgentSpec::new(Channel::Terminal, approver.clone()).with(options.model, options.plan);
    let id = options.session.unwrap_or_else(session::new_id);
    let conversation = Conversation::open(harness.clone(), &id, spec)?;

    println!(
        "{BOLD}trama{RESET} {}  ·  {}  ·  {}",
        env!("CARGO_PKG_VERSION"),
        conversation.model(),
        display_path(&harness.cwd)
    );
    if conversation.message_count() > 0 {
        println!(
            "{DIM}  session {} resumed ({} messages){RESET}",
            conversation.session_id(),
            conversation.message_count()
        );
    }
    if !harness.trusted && (!harness.report.ignored_project_keys.is_empty() || !harness.mcp_skipped.is_empty()) {
        println!(
            "{DIM}  untrusted project: its .mcp.json and project configuration are ignored (deny rules excepted).\n  \
             Run `trama trust` to enable them.{RESET}"
        );
    }
    if options.yolo {
        println!("{RED}  --yolo: no confirmations; only deny rules still apply{RESET}");
    }
    println!("{DIM}  /help for commands{RESET}");

    let mut repl = Repl {
        harness: harness.clone(),
        conversation,
        approver,
        tokens: (0, 0),
    };
    let history = harness.home.0.join("history");
    let mut editor = DefaultEditor::new()?;
    let _ = editor.load_history(&history);

    loop {
        let prompt = if repl.conversation.plan_mode() { "plan> " } else { "> " };
        // The line editor blocks, so it takes a blocking thread and hands itself back.
        let (returned, line) = tokio::task::spawn_blocking(move || {
            let line = editor.readline(prompt);
            (editor, line)
        })
        .await?;
        editor = returned;
        let line = match line {
            Ok(line) => line,
            Err(ReadlineError::Interrupted) => continue,
            Err(ReadlineError::Eof) => break,
            Err(error) => return Err(error.into()),
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let _ = editor.add_history_entry(line);
        let prompt = if line.starts_with('/') {
            match repl.command(line).await {
                Flow::Continue => continue,
                Flow::Quit => break,
                Flow::Prompt(prompt) => prompt,
            }
        } else {
            line.to_owned()
        };
        repl.turn(&prompt).await;
    }

    if crate::private_file().create(true).append(true).open(&history).is_ok() {
        let _ = editor.save_history(&history);
    }
    println!(
        "{DIM}  session saved: trama --resume {}{RESET}",
        repl.conversation.session_id()
    );
    repl.conversation.close().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn only_an_explicit_yes_approves() {
        assert_eq!(parse_answer("y\n"), Decision::Allow);
        assert_eq!(parse_answer(" Yes "), Decision::Allow);
        assert_eq!(parse_answer("YES"), Decision::Allow);
        assert_eq!(parse_answer("a"), Decision::AllowAlways);
        assert_eq!(parse_answer("n"), Decision::Deny);
        assert_eq!(
            parse_answer(""),
            Decision::Deny,
            "Enter alone, or a closed terminal, is a no"
        );
        assert_eq!(parse_answer("maybe"), Decision::Deny);
    }

    #[test]
    fn call_labels_are_one_short_line() {
        assert_eq!(
            call_label("bash", &json!({"command": "cargo test\n  --all"})),
            "cargo test --all"
        );
        assert_eq!(call_label("grep", &json!({"pattern": "TODO"})), "TODO");
        let long = call_label("bash", &json!({"command": "x".repeat(500)}));
        assert_eq!(long.chars().count(), 101);
    }
}
