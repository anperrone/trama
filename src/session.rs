//! Conversation transcripts as JSON Lines, one file per session, append-only.
//!
//! Line kinds: `meta` (first line), `message` (every message as it is added) and `compaction`
//! (the whole live history, written when summarization rewrites it). Resuming replays the last
//! `compaction`, if any, and the messages after it, so the file keeps the full story while the
//! agent restarts from the compacted one.

use std::borrow::Cow;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use anyhow::{Context, Result};
use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};
use strands::types::Message;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Meta {
    pub id: String,
    pub cwd: PathBuf,
    pub created: DateTime<Utc>,
    pub model: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Record<'a> {
    Meta(Meta),
    Message { message: Cow<'a, Message> },
    Compaction { messages: Cow<'a, [Message]> },
}

/// Session ids become file names, so anything outside `[A-Za-z0-9_-]` is replaced.
pub fn sanitize_id(raw: &str) -> String {
    let id: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .take(80)
        .collect();
    if id.is_empty() { "session".to_owned() } else { id }
}

pub fn new_id() -> String {
    // Sortable, and unique enough for one person's sessions.
    let now = Local::now();
    format!(
        "{}-{:04x}",
        now.format("%Y%m%d-%H%M%S"),
        now.timestamp_subsec_micros() & 0xffff
    )
}

#[derive(Debug, Clone)]
pub struct SessionStore {
    dir: PathBuf,
}

#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub id: String,
    pub modified: SystemTime,
    pub meta: Option<Meta>,
    /// The first thing the user said, as a label.
    pub preview: String,
}

impl SessionStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{}.jsonl", sanitize_id(id)))
    }

    pub fn exists(&self, id: &str) -> bool {
        self.path(id).is_file()
    }

    /// Opens `id` for appending, creating it with a `meta` line when new.
    pub fn open(&self, id: &str, cwd: &Path, model: &str) -> Result<SessionLog> {
        crate::private_dir(&self.dir).with_context(|| format!("cannot create {}", self.dir.display()))?;
        let id = sanitize_id(id);
        let path = self.path(&id);
        let mut file = crate::private_file()
            .create(true)
            .read(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("cannot open {}", path.display()))?;
        let is_new = file.metadata()?.len() == 0;
        if !is_new {
            finish_line(&mut file)?;
        }
        let log = SessionLog {
            id: id.clone(),
            path,
            file: Arc::new(Mutex::new(file)),
        };
        if is_new {
            log.append(&Record::Meta(Meta {
                id,
                cwd: cwd.to_path_buf(),
                created: Utc::now(),
                model: model.to_owned(),
            }))?;
        }
        Ok(log)
    }

    /// Reads back the messages to feed the agent to continue a session. A line that does not
    /// parse (a torn write after a crash, say) is skipped instead of losing the whole session.
    pub fn load(&self, id: &str) -> Result<Vec<Message>> {
        let path = self.path(id);
        let file = File::open(&path).with_context(|| format!("session `{id}` not found ({})", path.display()))?;
        let mut reader = BufReader::new(file);
        // Scan large logs for checkpoints without deserializing superseded tool results.
        let mut messages = Vec::new();
        if reader.get_ref().metadata()?.len() > 1024 * 1024 {
            let mut line = Vec::new();
            let mut offset = 0;
            let mut resume = 0;
            loop {
                line.clear();
                let count = reader.read_until(b'\n', &mut line)?;
                if count == 0 {
                    break;
                }
                offset += count as u64;
                if line.starts_with(br#"{"type":"compaction""#)
                    && let Ok(Record::Compaction { messages: live }) = serde_json::from_slice(&line)
                {
                    messages = live.into_owned();
                    resume = offset;
                }
            }
            reader.seek(SeekFrom::Start(resume))?;
        }
        for line in reader.split(b'\n') {
            match serde_json::from_slice::<Record>(&line?) {
                Ok(Record::Message { message }) => messages.push(message.into_owned()),
                Ok(Record::Compaction { messages: live }) => messages = live.into_owned(),
                Ok(Record::Meta(_)) | Err(_) => {}
            }
        }
        Ok(messages)
    }

    /// Sessions, most recently used first.
    pub fn list(&self) -> Vec<SessionInfo> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut sessions: Vec<SessionInfo> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let path = entry.path();
                if path.extension()? != "jsonl" {
                    return None;
                }
                let id = path.file_stem()?.to_string_lossy().into_owned();
                let modified = entry.metadata().ok()?.modified().ok()?;
                let (meta, preview) = peek(&path);
                Some(SessionInfo {
                    id,
                    modified,
                    meta,
                    preview,
                })
            })
            .collect();
        sessions.sort_by_key(|session| std::cmp::Reverse(session.modified));
        sessions
    }

    /// The most recent session started in `cwd`, for `--continue`.
    pub fn latest_for(&self, cwd: &Path) -> Option<String> {
        self.list()
            .into_iter()
            .find(|session| session.meta.as_ref().is_some_and(|meta| meta.cwd == cwd))
            .map(|session| session.id)
    }

    /// Moves a session aside so its id can start fresh (`/new` on a gateway channel). Returns
    /// the archive's id.
    pub fn archive(&self, id: &str) -> Result<Option<String>> {
        let path = self.path(id);
        if !path.is_file() {
            return Ok(None);
        }
        let suffix = new_id();
        let mut prefix = sanitize_id(id);
        prefix.truncate(79 - suffix.len());
        let archived = format!("{prefix}-{suffix}");
        std::fs::rename(&path, self.path(&archived))?;
        Ok(Some(archived))
    }
}

fn peek(path: &Path) -> (Option<Meta>, String) {
    let Ok(file) = File::open(path) else {
        return (None, String::new());
    };
    let mut meta = None;
    for line in BufReader::new(file).lines().map_while(Result::ok).take(50) {
        match serde_json::from_str::<Record>(&line) {
            Ok(Record::Meta(found)) => meta = Some(found),
            Ok(Record::Message { message }) => {
                let text = message.text();
                if !text.trim().is_empty() {
                    let preview = text
                        .split_whitespace()
                        .flat_map(|word| word.chars().chain([' ']))
                        .take(70)
                        .collect::<String>();
                    return (meta, preview.trim_end().to_owned());
                }
            }
            _ => {}
        }
    }
    (meta, String::new())
}

// Isolate a torn record without discarding a complete one that only lacks its newline.
fn finish_line(file: &mut File) -> Result<()> {
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0];
    file.read_exact(&mut last)?;
    if last[0] != b'\n' {
        file.write_all(b"\n")?;
    }
    Ok(())
}

/// An open transcript. Cheap to clone; clones append to the same file.
#[derive(Debug, Clone)]
pub struct SessionLog {
    id: String,
    path: PathBuf,
    file: Arc<Mutex<File>>,
}

impl SessionLog {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn append(&self, record: &Record<'_>) -> Result<()> {
        let mut line = serde_json::to_string(record)?;
        line.push('\n');
        let mut file = self.file.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(record, Record::Compaction { .. }) {
            // A checkpoint can also be a retry after a partial write in this process.
            finish_line(&mut file)?;
        }
        // One write per record, so a crash can tear at most the last line.
        file.write_all(line.as_bytes())?;
        Ok(())
    }

    pub fn message(&self, message: &Message) -> Result<()> {
        self.append(&Record::Message {
            message: Cow::Borrowed(message),
        })
    }

    pub fn compaction(&self, messages: &[Message]) -> Result<()> {
        self.append(&Record::Compaction {
            messages: Cow::Borrowed(messages),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;

    fn texts(messages: &[Message]) -> Vec<String> {
        messages.iter().map(Message::text).collect()
    }

    #[test]
    fn round_trips_messages_in_order() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SessionStore::new(tmp.path());
        let log = store.open("s1", Path::new("/work"), "anthropic/x").unwrap();
        log.message(&Message::user("hello")).unwrap();
        log.message(&Message::assistant("hi there")).unwrap();
        assert_eq!(texts(&store.load("s1").unwrap()), ["hello", "hi there"]);
        let meta = store.list().remove(0).meta.unwrap();
        assert_eq!((meta.id.as_str(), meta.model.as_str()), ("s1", "anthropic/x"));
    }

    #[test]
    fn reopening_appends_without_a_second_meta_line() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SessionStore::new(tmp.path());
        store
            .open("s", Path::new("/a"), "m/1")
            .unwrap()
            .message(&Message::user("one"))
            .unwrap();
        store
            .open("s", Path::new("/b"), "m/2")
            .unwrap()
            .message(&Message::user("two"))
            .unwrap();
        assert_eq!(texts(&store.load("s").unwrap()), ["one", "two"]);
        assert_eq!(store.list().remove(0).meta.unwrap().cwd, Path::new("/a"));
        let raw = std::fs::read_to_string(tmp.path().join("s.jsonl")).unwrap();
        assert_eq!(raw.matches("\"type\":\"meta\"").count(), 1);
    }

    #[test]
    fn resume_starts_from_the_last_compaction() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SessionStore::new(tmp.path());
        let log = store.open("s", Path::new("/w"), "m/x").unwrap();
        for text in ["a", "b", "c"] {
            log.message(&Message::user(text)).unwrap();
        }
        log.compaction(&[Message::user("summary of a b"), Message::user("c")])
            .unwrap();
        log.message(&Message::assistant("d")).unwrap();
        assert_eq!(texts(&store.load("s").unwrap()), ["summary of a b", "c", "d"]);
        // Nothing was deleted: the file still has the original messages.
        let raw = std::fs::read_to_string(log.path()).unwrap();
        assert_eq!(raw.lines().count(), 6);
    }

    #[test]
    fn large_transcripts_resume_after_the_last_complete_checkpoint() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SessionStore::new(tmp.path());
        let log = store.open("large", tmp.path(), "m/x").unwrap();
        log.message(&Message::user("x".repeat(1_100_000))).unwrap();
        log.compaction(&[Message::user("early")]).unwrap();
        log.compaction(&[Message::user("latest")]).unwrap();
        log.message(&Message::assistant("done")).unwrap();
        OpenOptions::new()
            .append(true)
            .open(log.path())
            .unwrap()
            .write_all(br#"{"type":"compaction","messages":["#)
            .unwrap();
        assert_eq!(texts(&store.load("large").unwrap()), ["latest", "done"]);
    }

    #[test]
    fn a_torn_last_line_does_not_lose_the_session() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SessionStore::new(tmp.path());
        let log = store.open("s", Path::new("/w"), "m/x").unwrap();
        log.message(&Message::user("whole")).unwrap();
        let mut file = OpenOptions::new().append(true).open(log.path()).unwrap();
        file.write_all(b"{\"type\":\"message\",\"message\":{\"role\":\"us")
            .unwrap();
        assert_eq!(texts(&store.load("s").unwrap()), ["whole"]);
        drop(file);
        drop(log);

        let resumed = store.open("s", Path::new("/w"), "m/x").unwrap();
        resumed.message(&Message::user("after restart")).unwrap();
        resumed.message(&Message::assistant("reply")).unwrap();
        assert_eq!(texts(&store.load("s").unwrap()), ["whole", "after restart", "reply"]);
    }

    #[test]
    fn reopening_preserves_a_complete_record_without_a_final_newline() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SessionStore::new(tmp.path());
        let log = store.open("s", Path::new("/w"), "m/x").unwrap();
        log.message(&Message::user("whole")).unwrap();
        let file = OpenOptions::new().write(true).open(log.path()).unwrap();
        file.set_len(file.metadata().unwrap().len() - 1).unwrap();
        drop(file);
        drop(log);
        let resumed = store.open("s", Path::new("/w"), "m/x").unwrap();
        resumed.message(&Message::assistant("reply")).unwrap();
        assert_eq!(texts(&store.load("s").unwrap()), ["whole", "reply"]);
    }

    #[test]
    fn ids_cannot_escape_the_sessions_directory() {
        assert_eq!(sanitize_id("../../etc/passwd"), "------etc-passwd");
        assert_eq!(sanitize_id("telegram:42"), "telegram-42");
        assert_eq!(sanitize_id(""), "session");
        let tmp = tempfile::tempdir().unwrap();
        let store = SessionStore::new(tmp.path().join("sessions"));
        let log = store.open("../escape", Path::new("/w"), "m/x").unwrap();
        assert!(log.path().starts_with(tmp.path().join("sessions")));
    }

    #[test]
    fn lists_newest_first_and_finds_the_latest_for_a_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SessionStore::new(tmp.path());
        store
            .open("old", Path::new("/proj"), "m/x")
            .unwrap()
            .message(&Message::user("first  message"))
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        store
            .open("other", Path::new("/elsewhere"), "m/x")
            .unwrap()
            .message(&Message::user("x"))
            .unwrap();
        let list = store.list();
        assert_eq!(list.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["other", "old"]);
        assert_eq!(list[1].preview, "first message");
        assert_eq!(store.latest_for(Path::new("/proj")).as_deref(), Some("old"));
        assert_eq!(store.latest_for(Path::new("/nowhere")), None);
    }

    #[test]
    fn archive_frees_the_id() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SessionStore::new(tmp.path());
        store
            .open("telegram-1", Path::new("/w"), "m/x")
            .unwrap()
            .message(&Message::user("x"))
            .unwrap();
        let archived = store.archive("telegram-1").unwrap().unwrap();
        assert!(!store.exists("telegram-1"));
        assert_eq!(texts(&store.load(&archived).unwrap()), ["x"]);
        assert_eq!(store.archive("telegram-1").unwrap(), None);
    }
}
