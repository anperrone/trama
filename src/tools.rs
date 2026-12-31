//! The tools the model sees.
//!
//! Core (always on): `read`, `write`, `edit`, `bash`, all from Strands. Extras, switched on in
//! `tools.extra`: `web_fetch`, `subagent` and `todo` from Strands, and `grep` and `glob`, which
//! Strands does not ship and are defined here.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use globset::GlobBuilder;
use ignore::WalkBuilder;
use regex::RegexBuilder;
use strands::{ToolError, tools};

use crate::permissions::Rules;

const MAX_GREP_MATCHES: usize = 200;
const MAX_GLOB_RESULTS: usize = 500;
const MAX_LINE_CHARS: usize = 300;
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// File search rooted at the working directory. Both tools skip what `.gitignore` skips.
pub struct Search {
    cwd: PathBuf,
    rules: Option<Arc<Rules>>,
}

impl Search {
    pub fn new(cwd: impl Into<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            cwd: cwd.into(),
            rules: None,
        })
    }

    pub(crate) fn with_rules(rules: Arc<Rules>) -> Arc<Self> {
        Arc::new(Self {
            cwd: rules.cwd().to_owned(),
            rules: Some(rules),
        })
    }

    fn root(&self, path: Option<String>) -> PathBuf {
        match path {
            Some(path) if Path::new(&path).is_absolute() => PathBuf::from(path),
            Some(path) => self.cwd.join(path),
            None => self.cwd.clone(),
        }
    }
}

#[tools]
impl Search {
    /// Search file contents with a regular expression. Returns `path:line: text` for each match,
    /// skipping files ignored by git and binary files.
    #[tool]
    pub async fn grep(
        &self,
        /// Regular expression to search for (Rust regex syntax).
        pattern: String,
        /// File or directory to search. Defaults to the working directory.
        path: Option<String>,
        /// Only search files whose path matches this glob, for example "*.rs" or "src/**/*.ts".
        include: Option<String>,
        /// Match case-insensitively.
        ignore_case: Option<bool>,
    ) -> Result<String, ToolError> {
        let root = self.root(path);
        let rules = self.rules.clone();
        tokio::task::spawn_blocking(move || {
            grep_blocking(&root, &pattern, include.as_deref(), ignore_case.unwrap_or(false), rules)
        })
        .await
        .map_err(|error| ToolError::msg(format!("grep failed: {error}")))?
    }

    /// Find files by name with a glob pattern such as "**/*.rs" or "src/*.toml". Returns matching
    /// paths, most recently modified first.
    #[tool]
    pub async fn glob(
        &self,
        /// Glob pattern, relative to the directory searched.
        pattern: String,
        /// Directory to search. Defaults to the working directory.
        path: Option<String>,
    ) -> Result<String, ToolError> {
        let root = self.root(path);
        let rules = self.rules.clone();
        tokio::task::spawn_blocking(move || glob_blocking(&root, &pattern, rules))
            .await
            .map_err(|error| ToolError::msg(format!("glob failed: {error}")))?
    }
}

fn matcher(pattern: &str) -> Result<globset::GlobMatcher, ToolError> {
    // Like git and ripgrep: a pattern without a slash matches at any depth.
    let pattern = if pattern.contains('/') {
        pattern.to_owned()
    } else {
        format!("**/{pattern}")
    };
    GlobBuilder::new(&pattern)
        .literal_separator(true)
        .build()
        .map(|glob| glob.compile_matcher())
        .map_err(|error| ToolError::msg(format!("invalid glob: {error}")))
}

fn files(root: &Path, tool: &'static str, rules: Option<Arc<Rules>>) -> impl Iterator<Item = PathBuf> {
    let resolved = root.canonicalize().ok().filter(|path| path != root);
    let root_path = root.to_owned();
    WalkBuilder::new(root)
        .hidden(false)
        .filter_entry(move |entry| {
            entry.file_name() != ".git"
                && rules.as_ref().is_none_or(|rules| {
                    !rules.path_denied(tool, entry.path())
                        && resolved
                            .as_ref()
                            .is_none_or(|base| !rules.path_denied(tool, &base.join(relative(entry.path(), &root_path))))
                })
        })
        .build()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()))
        .map(ignore::DirEntry::into_path)
}

fn relative<'a>(path: &'a Path, root: &Path) -> &'a Path {
    path.strip_prefix(root).unwrap_or(path)
}

fn grep_blocking(
    root: &Path,
    pattern: &str,
    include: Option<&str>,
    ignore_case: bool,
    rules: Option<Arc<Rules>>,
) -> Result<String, ToolError> {
    if !root.exists() {
        return Err(ToolError::msg(format!("{} does not exist", root.display())));
    }
    let regex = RegexBuilder::new(pattern)
        .case_insensitive(ignore_case)
        .build()
        .map_err(|error| ToolError::msg(format!("invalid regex: {error}")))?;
    let include = include.map(matcher).transpose()?;

    let mut out = Vec::new();
    let mut truncated = false;
    'files: for path in files(root, "grep", rules) {
        if include
            .as_ref()
            .is_some_and(|glob| !glob.is_match(relative(&path, root)))
        {
            continue;
        }
        if std::fs::metadata(&path).is_ok_and(|meta| meta.len() > MAX_FILE_BYTES) {
            continue;
        }
        // Not UTF-8 means binary for our purposes.
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        for (number, line) in text.lines().enumerate() {
            if !regex.is_match(line) {
                continue;
            }
            if out.len() == MAX_GREP_MATCHES {
                truncated = true;
                break 'files;
            }
            let shown: String = line.trim_end().chars().take(MAX_LINE_CHARS).collect();
            out.push(format!("{}:{}: {}", path.display(), number + 1, shown));
        }
    }
    if out.is_empty() {
        return Ok("No matches.".to_owned());
    }
    if truncated {
        out.push(format!(
            "[stopped at {MAX_GREP_MATCHES} matches; narrow the pattern or the path]"
        ));
    }
    Ok(out.join("\n"))
}

fn glob_blocking(root: &Path, pattern: &str, rules: Option<Arc<Rules>>) -> Result<String, ToolError> {
    if !root.is_dir() {
        return Err(ToolError::msg(format!("{} is not a directory", root.display())));
    }
    let glob = matcher(pattern)?;
    // The oldest file (last name on ties) is the first to be evicted.
    let mut found = BinaryHeap::with_capacity(MAX_GLOB_RESULTS);
    let mut total = 0;
    for path in files(root, "glob", rules).filter(|path| glob.is_match(relative(path, root))) {
        total += 1;
        let modified = std::fs::metadata(&path)
            .and_then(|meta| meta.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let item = (Reverse(modified), path);
        if found.len() < MAX_GLOB_RESULTS {
            found.push(item);
        } else if let Some(mut oldest) = found.peek_mut()
            && item < *oldest
        {
            *oldest = item;
        }
    }
    if found.is_empty() {
        return Ok("No files found.".to_owned());
    }
    let mut out: Vec<String> = found
        .into_sorted_vec()
        .into_iter()
        .map(|(_, path)| path.display().to_string())
        .collect();
    if total > MAX_GLOB_RESULTS {
        out.push(format!("[{} more files not shown]", total - MAX_GLOB_RESULTS));
    }
    Ok(out.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("src/deep")).unwrap();
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".gitignore"), "target/\n").unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {\n    println!(\"Hello\");\n}\n").unwrap();
        std::fs::write(root.join("src/deep/lib.rs"), "pub fn hello() {}\n").unwrap();
        std::fs::write(root.join("target/out.rs"), "fn hello_ignored() {}\n").unwrap();
        std::fs::write(root.join("README.md"), "hello docs\n").unwrap();
        std::fs::write(root.join("blob.bin"), [0xff, 0xfe, 0x00, 0x68]).unwrap();
        tmp
    }

    #[test]
    fn grep_finds_matches_with_line_numbers_and_respects_gitignore() {
        let tmp = tree();
        let out = grep_blocking(tmp.path(), "hello", None, false, None).unwrap();
        assert!(out.contains("src/deep/lib.rs:1: pub fn hello() {}"), "{out}");
        assert!(out.contains("README.md:1: hello docs"), "{out}");
        assert!(!out.contains("target"), "{out}");
        assert!(!out.contains("Hello"), "case-sensitive by default: {out}");
    }

    #[test]
    fn grep_filters_by_glob_and_case() {
        let tmp = tree();
        let out = grep_blocking(tmp.path(), "hello", Some("*.rs"), true, None).unwrap();
        assert!(out.contains("src/main.rs:2:"), "{out}");
        assert!(!out.contains("README.md"), "{out}");
    }

    #[test]
    fn grep_reports_no_matches_and_bad_patterns() {
        let tmp = tree();
        assert_eq!(
            grep_blocking(tmp.path(), "zzz_nothing", None, false, None).unwrap(),
            "No matches."
        );
        assert!(grep_blocking(tmp.path(), "(", None, false, None).is_err());
        assert!(grep_blocking(&tmp.path().join("missing"), "x", None, false, None).is_err());
    }

    #[test]
    fn large_globs_keep_the_newest_results_and_break_ties_by_name() {
        let tmp = tempfile::tempdir().unwrap();
        let count = MAX_GLOB_RESULTS * 4;
        for n in 0..count {
            let file = std::fs::File::create(tmp.path().join(format!("{n:04}.rs"))).unwrap();
            let modified = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000 + n as u64 / 2);
            file.set_times(std::fs::FileTimes::new().set_modified(modified))
                .unwrap();
        }
        let started = std::time::Instant::now();
        let output = glob_blocking(tmp.path(), "*.rs", None).unwrap();
        eprintln!("glob {count} files: {:?}", started.elapsed());
        let lines = output.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), MAX_GLOB_RESULTS + 1);
        assert!(lines[0].ends_with("1998.rs") && lines[1].ends_with("1999.rs"));
        assert!(lines[MAX_GLOB_RESULTS - 1].ends_with("1501.rs"));
        assert_eq!(lines[MAX_GLOB_RESULTS], "[1500 more files not shown]");
    }

    #[test]
    fn glob_matches_at_any_depth_without_a_slash() {
        let tmp = tree();
        let out = glob_blocking(tmp.path(), "*.rs", None).unwrap();
        assert!(out.contains("src/main.rs") && out.contains("src/deep/lib.rs"), "{out}");
        assert!(!out.contains("target"), "{out}");
        let top = glob_blocking(tmp.path(), "src/*.rs", None).unwrap();
        assert!(top.contains("src/main.rs") && !top.contains("deep"), "{top}");
        assert_eq!(glob_blocking(tmp.path(), "*.py", None).unwrap(), "No files found.");
    }
}
