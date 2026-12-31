//! The agent's home on disk, in plain markdown you can open and edit:
//!
//! - `AGENTS.md`: standing rules for the agent
//! - `SOUL.md`: who the agent is and how it talks
//! - `MEMORY.md`: durable facts, curated by the agent
//! - `memory/YYYY-MM-DD.md`: daily notes, written by the agent
//! - `HEARTBEAT.md`: what to check when the gateway's heartbeat fires
//!
//! Project instructions (`AGENTS.md`, or `CLAUDE.md`, from the working directory upwards) are
//! read too, so the same harness works as a personal agent and as a coding agent.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{Days, Local, NaiveDate};

/// Cap on each file pasted into the system prompt, so one runaway file cannot eat the context.
const MAX_SECTION_CHARS: usize = 12_000;

#[derive(Debug, Clone)]
pub struct Workspace {
    dir: PathBuf,
}

const SOUL_TEMPLATE: &str = "# Soul\n\nYou are trama, a personal agent. You are direct, practical and curious.\n\
Answer in the user's language. When you do not know something, say so.\n";

const AGENTS_TEMPLATE: &str = "# Rules\n\n- Read a file before you change it.\n\
- Prefer small changes you can verify; after a change, run the tests if there are any.\n\
- Do nothing irreversible (deleting, pushing, sending) unless the user asked for it.\n\
- Write down in memory what is worth remembering from one session to the next.\n";

const MEMORY_TEMPLATE: &str =
    "# Memory\n\n<!-- Durable facts about the user and their work. Keep it short and current. -->\n";

const HEARTBEAT_TEMPLATE: &str = "# Heartbeat\n\n<!-- Write below what to check on every heartbeat, one item per line.\n     \
While this file holds only comments, the heartbeat does not call the model. -->\n";

impl Workspace {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn memory_file(&self) -> PathBuf {
        self.dir.join("MEMORY.md")
    }

    pub fn heartbeat_file(&self) -> PathBuf {
        self.dir.join("HEARTBEAT.md")
    }

    pub fn daily_note(&self, date: NaiveDate) -> PathBuf {
        self.dir.join("memory").join(format!("{}.md", date.format("%Y-%m-%d")))
    }

    /// Creates the directory and any missing file from its template. Existing files are left
    /// alone. Returns the files created.
    pub fn init(&self) -> Result<Vec<PathBuf>> {
        crate::private_dir(&self.dir.join("memory"))
            .with_context(|| format!("cannot create {}", self.dir.display()))?;
        let mut created = Vec::new();
        for (name, template) in [
            ("SOUL.md", SOUL_TEMPLATE),
            ("AGENTS.md", AGENTS_TEMPLATE),
            ("MEMORY.md", MEMORY_TEMPLATE),
            ("HEARTBEAT.md", HEARTBEAT_TEMPLATE),
        ] {
            let path = self.dir.join(name);
            if !path.exists() {
                crate::private_file()
                    .create_new(true)
                    .open(&path)?
                    .write_all(template.as_bytes())?;
                created.push(path);
            }
        }
        Ok(created)
    }

    fn read(&self, name: &str) -> Option<String> {
        read_capped(&self.dir.join(name))
    }

    /// The heartbeat checklist, or `None` when the file is missing or has nothing but headings
    /// and comments, in which case the heartbeat costs no model call.
    pub fn heartbeat_tasks(&self) -> Option<String> {
        let body = read_capped(&self.heartbeat_file())?;
        let has_tasks = body
            .lines()
            .map(str::trim)
            .any(|line| !line.is_empty() && !line.starts_with('#'));
        has_tasks.then(|| body.trim().to_owned())
    }

    /// The workspace's part of the system prompt.
    pub fn prompt_sections(&self, today: NaiveDate) -> String {
        let mut out = String::new();
        if let Some(soul) = self.read("SOUL.md") {
            section(&mut out, "Identity (SOUL.md)", &soul);
        }
        if let Some(rules) = self.read("AGENTS.md") {
            section(&mut out, "Standing rules (AGENTS.md)", &rules);
        }
        if let Some(memory) = self.read("MEMORY.md") {
            section(&mut out, "Long-term memory (MEMORY.md)", &memory);
        }
        let yesterday = today.checked_sub_days(Days::new(1));
        for date in yesterday.into_iter().chain([today]) {
            if let Some(note) = read_capped(&self.daily_note(date)) {
                section(&mut out, &format!("Daily note {date}"), &note);
            }
        }
        out.push_str(&format!(
            "## Memory\n\
             Your memory is plain files in {dir}. You wake up without recollection of earlier sessions; these files \
             are the only thing that carries over.\n\
             - Durable facts (preferences, decisions, people, projects): update {memory} with the edit tool. Keep it \
             short; rewrite or remove entries that are no longer true.\n\
             - What happened today (work done, open threads): append to {daily}; create it with the write tool if it \
             does not exist.\n\
             Write things down when you learn them, without being asked and without announcing it. Never store \
             secrets such as passwords, tokens or keys.\n\n",
            dir = self.dir.display(),
            memory = self.memory_file().display(),
            daily = self.daily_note(today).display(),
        ));
        out
    }
}

fn section(out: &mut String, title: &str, body: &str) {
    out.push_str(&format!("## {title}\n{}\n\n", body.trim()));
}

fn read_capped(path: &Path) -> Option<String> {
    let limit = MAX_SECTION_CHARS * 4;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take((limit + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    let truncated = bytes.len() > limit;
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(e) if truncated && e.error_len().is_none() => std::str::from_utf8(&bytes[..e.valid_up_to()]).ok()?,
        Err(_) => return None,
    };
    let text = strip_comments(text);
    if text.trim().is_empty() {
        return None;
    }
    if !truncated && text.chars().nth(MAX_SECTION_CHARS).is_none() {
        return Some(text);
    }
    let mut cut: String = text.chars().take(MAX_SECTION_CHARS).collect();
    cut.push_str(&format!("\n[truncated: read {} for the rest]", path.display()));
    Some(cut)
}

/// Drops `<!-- ... -->` blocks: they are notes for the human editing the file.
fn strip_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        match rest[start..].find("-->") {
            Some(end) => rest = &rest[start + end + 3..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// Project instruction files from `cwd` up to the filesystem root (or the home directory),
/// outermost first so the nearest one has the last word. In each directory `AGENTS.md` wins over
/// `CLAUDE.md`.
pub fn project_instructions(cwd: &Path) -> Vec<(PathBuf, String)> {
    let home = std::env::home_dir();
    let mut found = Vec::new();
    for dir in cwd.ancestors() {
        if Some(dir) == home.as_deref() {
            break;
        }
        for name in ["AGENTS.md", "CLAUDE.md"] {
            let path = dir.join(name);
            if let Some(text) = read_capped(&path) {
                found.push((path, text));
                break;
            }
        }
    }
    found.reverse();
    found
}

/// Where a conversation is happening, which changes how the agent should write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Channel {
    Terminal,
    Headless,
    Telegram,
    Slack,
    Http,
    Heartbeat,
    Subagent,
}

impl Channel {
    fn guidance(&self) -> &'static str {
        match self {
            Self::Terminal => {
                "You are talking to the user in a terminal. Keep answers short; plain text and code blocks only."
            }
            Self::Headless => {
                "You were invoked non-interactively. Nobody can answer questions: do the task and report the result."
            }
            Self::Telegram => {
                "You are talking to the user over Telegram, probably on a phone. Be brief; no tables or long code."
            }
            Self::Slack => {
                "You are talking to the user in a Slack direct message. Be brief. Slack formatting: *bold*, _italic_, \
                 `code`; no tables, no headings."
            }
            Self::Http => {
                "You were called through the local HTTP API. Nobody can answer questions: reply with the result."
            }
            Self::Heartbeat => "This is a scheduled heartbeat, not a message from the user. Nobody is watching.",
            Self::Subagent => "You are a subagent working for a parent agent. Your final message is all it will see.",
        }
    }
}

/// The whole system prompt. Deliberately short: the model already knows how to be a coding
/// agent, so this only says what is specific to this setup. Skills add their own listing.
pub fn system_prompt(workspace: &Workspace, cwd: &Path, channel: &Channel, extra: Option<&str>) -> String {
    let today = Local::now().date_naive();
    let mut out = format!(
        "You are trama, a personal agent that works through tools.\n\
         - File tools take absolute paths. Read a file before you edit it.\n\
         - Use grep and glob to find things rather than guessing paths; use bash to run and verify.\n\
         - A tool call may be refused by the user's permission rules. Do not try to get around a refusal: say what \
         you needed and why.\n\
         - When a listed skill fits the task, load it before you start.\n\
         - Say what you did and what you found, briefly. Do not claim a result you have not checked.\n\
         {channel}\n\n\
         ## Environment\n\
         Working directory: {cwd}\nDate: {date}\nOS: {os}\n\n",
        channel = channel.guidance(),
        cwd = cwd.display(),
        date = today.format("%Y-%m-%d (%A)"),
        os = std::env::consts::OS,
    );
    if *channel != Channel::Subagent {
        out.push_str(&workspace.prompt_sections(today));
    }
    for (path, text) in project_instructions(cwd) {
        section(&mut out, &format!("Project instructions ({})", path.display()), &text);
    }
    if let Some(extra) = extra.filter(|text| !text.trim().is_empty()) {
        section(&mut out, "Task instructions", extra);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_creates_templates_once_and_keeps_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = Workspace::new(tmp.path().join("ws"));
        assert_eq!(ws.init().unwrap().len(), 4);
        std::fs::write(ws.memory_file(), "# Memory\n- uses Rust\n").unwrap();
        assert!(ws.init().unwrap().is_empty());
        assert!(std::fs::read_to_string(ws.memory_file()).unwrap().contains("uses Rust"));
    }

    #[test]
    fn heartbeat_is_idle_until_a_task_is_written() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = Workspace::new(tmp.path());
        assert_eq!(ws.heartbeat_tasks(), None, "no file");
        ws.init().unwrap();
        assert_eq!(ws.heartbeat_tasks(), None, "template has only a heading and a comment");
        std::fs::write(ws.heartbeat_file(), "# Heartbeat\n<!-- note -->\n- check the CI\n").unwrap();
        assert_eq!(ws.heartbeat_tasks().as_deref(), Some("# Heartbeat\n\n- check the CI"));
    }

    #[test]
    fn prompt_carries_memory_and_recent_notes_but_not_old_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = Workspace::new(tmp.path());
        ws.init().unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 30).unwrap();
        std::fs::write(ws.memory_file(), "- prefers short answers\n").unwrap();
        std::fs::write(ws.daily_note(today), "today: refactor\n").unwrap();
        std::fs::write(ws.daily_note(today.pred_opt().unwrap()), "yesterday: bugfix\n").unwrap();
        std::fs::write(
            ws.daily_note(NaiveDate::from_ymd_opt(2026, 12, 1).unwrap()),
            "old note\n",
        )
        .unwrap();
        let prompt = ws.prompt_sections(today);
        assert!(prompt.contains("prefers short answers"));
        assert!(prompt.contains("today: refactor") && prompt.contains("yesterday: bugfix"));
        assert!(!prompt.contains("old note"));
        assert!(
            prompt.contains("2026-12-30.md"),
            "tells the agent where today's note goes"
        );
        assert!(prompt.find("yesterday: bugfix") < prompt.find("today: refactor"));
    }

    #[test]
    fn long_files_are_truncated_with_a_pointer() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("big.md");
        std::fs::write(&path, "x".repeat(MAX_SECTION_CHARS + 50)).unwrap();
        let text = read_capped(&path).unwrap();
        assert!(text.contains("[truncated: read"));
        assert!(text.len() < MAX_SECTION_CHARS + 200);
    }

    #[test]
    fn byte_limit_preserves_multibyte_text() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("large.md");
        std::fs::write(&path, "🌍".repeat(MAX_SECTION_CHARS + 5)).unwrap();
        let text = read_capped(&path).unwrap();
        assert_eq!(text.matches('🌍').count(), MAX_SECTION_CHARS);
        assert!(text.contains("truncated"));
    }

    #[test]
    fn nearest_project_file_comes_last_and_agents_beats_claude() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let inner = root.join("a/b");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(root.join("AGENTS.md"), "outer").unwrap();
        std::fs::write(root.join("CLAUDE.md"), "ignored").unwrap();
        std::fs::write(inner.join("CLAUDE.md"), "inner").unwrap();
        let texts: Vec<String> = project_instructions(&inner)
            .into_iter()
            .map(|(_, text)| text)
            .filter(|text| ["outer", "inner", "ignored"].contains(&text.as_str()))
            .collect();
        assert_eq!(texts, ["outer", "inner"]);
    }

    #[test]
    fn subagents_get_no_personal_memory() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = Workspace::new(tmp.path().join("ws"));
        ws.init().unwrap();
        std::fs::write(ws.memory_file(), "- private fact\n").unwrap();
        let cwd = tmp.path();
        assert!(system_prompt(&ws, cwd, &Channel::Terminal, None).contains("private fact"));
        assert!(!system_prompt(&ws, cwd, &Channel::Subagent, Some("do x")).contains("private fact"));
    }
}
