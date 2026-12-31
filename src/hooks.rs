//! Shell hooks around tool calls, configured under `[hooks]`.
//!
//! Each hook is a shell command that receives the event as JSON on stdin:
//! `{"event": "pre_tool", "tool": "bash", "input": {...}, "cwd": "..."}`, plus `"result"` and
//! `"status"` for `post_tool`. A `pre_tool` hook that exits with code 2 blocks the call and its
//! stderr goes back to the model; any other failure is reported and the call goes on.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use strands::hooks::{AfterToolCallEvent, BeforeToolCallEvent};
use strands::interventions::{InterventionAction, InterventionHandler, InterventionResult};
use strands::types::ToolResultContent;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::config::{HookEntry, HooksConfig};
use crate::permissions::wild_match;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const BLOCK_EXIT_CODE: i32 = 2;
const MAX_STDERR_BYTES: u64 = 16 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub enum HookOutcome {
    Ok,
    /// Exit code 2: stop the tool call, with the hook's stderr as the reason.
    Block(String),
    /// Any other failure. Reported, never blocking: a broken hook must not wedge the agent.
    Failed(String),
}

pub struct ShellHooks {
    config: HooksConfig,
    cwd: PathBuf,
}

impl ShellHooks {
    pub fn new(config: HooksConfig, cwd: impl Into<PathBuf>) -> Self {
        Self {
            config,
            cwd: cwd.into(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.config.pre_tool.is_empty() && self.config.post_tool.is_empty()
    }

    fn timeout(&self) -> Duration {
        self.config.timeout_secs.map_or(DEFAULT_TIMEOUT, Duration::from_secs)
    }

    async fn run(&self, entry: &HookEntry, payload: &Value) -> HookOutcome {
        let spawned = Command::new("sh")
            .arg("-c")
            .arg(&entry.command)
            .current_dir(&self.cwd)
            .env("TRAMA_HOOK_EVENT", payload["event"].as_str().unwrap_or_default())
            .env("TRAMA_TOOL", payload["tool"].as_str().unwrap_or_default())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(error) => return HookOutcome::Failed(format!("`{}`: {error}", entry.command)),
        };
        let mut stdin = child.stdin.take().expect("piped stdin");
        let mut stderr = child.stderr.take().expect("piped stderr");
        let exchange = async {
            // Drain stderr while writing: a hook may fill its output pipe before reading stdin.
            let write = async move {
                let _ = stdin.write_all(payload.to_string().as_bytes()).await;
            };
            let read = async {
                let mut bytes = Vec::new();
                (&mut stderr).take(MAX_STDERR_BYTES).read_to_end(&mut bytes).await?;
                tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await?;
                std::io::Result::Ok(bytes)
            };
            let (_, status, bytes) = tokio::join!(write, child.wait(), read);
            std::io::Result::Ok((status?, bytes?))
        };
        let (status, bytes) = match tokio::time::timeout(self.timeout(), exchange).await {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => return HookOutcome::Failed(format!("`{}`: {error}", entry.command)),
            Err(_) => return HookOutcome::Failed(format!("`{}`: timed out after {:?}", entry.command, self.timeout())),
        };
        if status.success() {
            return HookOutcome::Ok;
        }
        let stderr = String::from_utf8_lossy(&bytes).trim().to_owned();
        if status.code() == Some(BLOCK_EXIT_CODE) {
            let reason = if stderr.is_empty() {
                format!("blocked by hook `{}`", entry.command)
            } else {
                stderr
            };
            return HookOutcome::Block(reason);
        }
        HookOutcome::Failed(format!("`{}` exited with {status}: {stderr}", entry.command))
    }

    /// Runs the `pre_tool` hooks for `tool`, in order, stopping at the first that blocks.
    pub async fn pre_tool(&self, tool: &str, input: &Value) -> HookOutcome {
        let payload = json!({"event": "pre_tool", "tool": tool, "input": input, "cwd": self.cwd});
        for entry in self
            .config
            .pre_tool
            .iter()
            .filter(|entry| wild_match(&entry.matcher, tool))
        {
            match self.run(entry, &payload).await {
                HookOutcome::Ok => {}
                HookOutcome::Failed(why) => eprintln!("[hook] {why}"),
                block @ HookOutcome::Block(_) => return block,
            }
        }
        HookOutcome::Ok
    }

    pub async fn post_tool(&self, tool: &str, input: &Value, status: &str, result: &str) {
        let payload = json!({
            "event": "post_tool", "tool": tool, "input": input, "status": status, "result": result, "cwd": self.cwd,
        });
        for entry in self
            .config
            .post_tool
            .iter()
            .filter(|entry| wild_match(&entry.matcher, tool))
        {
            if let HookOutcome::Failed(why) | HookOutcome::Block(why) = self.run(entry, &payload).await {
                eprintln!("[hook] {why}");
            }
        }
    }
}

#[async_trait]
impl InterventionHandler for ShellHooks {
    fn name(&self) -> &str {
        "trama:hooks"
    }

    async fn before_tool_call(&self, event: &mut BeforeToolCallEvent) -> InterventionResult<BeforeToolCallEvent> {
        let (tool, input) = (event.tool_use().name.clone(), event.tool_use().input.clone());
        Ok(match self.pre_tool(&tool, &input).await {
            HookOutcome::Block(reason) => InterventionAction::deny(reason),
            _ => InterventionAction::proceed(),
        })
    }

    async fn after_tool_call(&self, event: &mut AfterToolCallEvent) -> InterventionResult<AfterToolCallEvent> {
        if self.config.post_tool.is_empty() {
            return Ok(InterventionAction::proceed());
        }
        let (tool, input) = (event.tool_use().name.clone(), event.tool_use().input.clone());
        let status = if event.error().is_some() { "error" } else { "success" };
        let text: String = event
            .result()
            .content
            .iter()
            .filter_map(|content| match content {
                ToolResultContent::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        self.post_tool(&tool, &input, status, &text).await;
        Ok(InterventionAction::proceed())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn hooks(pre: &[(&str, &str)], post: &[(&str, &str)], dir: &std::path::Path) -> ShellHooks {
        let entries = |list: &[(&str, &str)]| {
            list.iter()
                .map(|(matcher, command)| HookEntry {
                    matcher: (*matcher).to_owned(),
                    command: (*command).to_owned(),
                })
                .collect()
        };
        ShellHooks::new(
            HooksConfig {
                pre_tool: entries(pre),
                post_tool: entries(post),
                timeout_secs: Some(2),
            },
            dir,
        )
    }

    #[tokio::test]
    async fn exit_code_two_blocks_with_stderr_as_reason() {
        let tmp = tempfile::tempdir().unwrap();
        let h = hooks(&[("bash", "echo 'no pushes on Friday' >&2; exit 2")], &[], tmp.path());
        assert_eq!(
            h.pre_tool("bash", &json!({"command": "git push"})).await,
            HookOutcome::Block("no pushes on Friday".to_owned())
        );
        assert_eq!(
            h.pre_tool("read", &json!({})).await,
            HookOutcome::Ok,
            "the matcher is on the tool name"
        );
    }

    #[tokio::test]
    async fn other_failures_and_timeouts_do_not_block() {
        let tmp = tempfile::tempdir().unwrap();
        let h = hooks(&[("*", "exit 1"), ("*", "sleep 30")], &[], tmp.path());
        assert_eq!(h.pre_tool("bash", &json!({})).await, HookOutcome::Ok);
    }

    #[tokio::test]
    async fn timeout_includes_blocked_stdin_and_stderr_is_bounded() {
        let tmp = tempfile::tempdir().unwrap();
        let mut h = hooks(
            &[
                ("*", "sleep 10"),
                ("*", "head -c 131072 /dev/zero >&2; cat >/dev/null; exit 2"),
            ],
            &[],
            tmp.path(),
        );
        h.config.timeout_secs = Some(1);
        let input = json!({"text":"a".repeat(2_000_000)});
        let result = tokio::time::timeout(Duration::from_secs(4), h.run(&h.config.pre_tool[0], &input))
            .await
            .unwrap();
        assert!(matches!(result, HookOutcome::Failed(reason) if reason.contains("timed out")));
        assert!(
            matches!(h.run(&h.config.pre_tool[1], &input).await, HookOutcome::Block(reason) if reason.len() == MAX_STDERR_BYTES as usize)
        );
    }

    #[tokio::test]
    async fn the_event_arrives_as_json_on_stdin() {
        let tmp = tempfile::tempdir().unwrap();
        let h = hooks(&[], &[("edit", "cat > seen.json")], tmp.path());
        h.post_tool("edit", &json!({"path": "/x"}), "success", "done").await;
        let seen: Value =
            serde_json::from_str(&std::fs::read_to_string(tmp.path().join("seen.json")).unwrap()).unwrap();
        assert_eq!(seen["event"], "post_tool");
        assert_eq!(seen["tool"], "edit");
        assert_eq!(seen["input"]["path"], "/x");
        assert_eq!(seen["result"], "done");
    }
}
