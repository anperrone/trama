//! Custom slash commands: a markdown file `review.md` in a commands directory becomes `/review`.
//!
//! The file's body is the prompt. `$ARGUMENTS` is replaced with whatever follows the command; if
//! the body does not use it, the arguments are appended. An optional frontmatter block may carry
//! a `description:` shown by `/help`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    pub name: String,
    pub description: String,
    pub body: String,
    pub source: PathBuf,
}

impl Command {
    pub fn render(&self, arguments: &str) -> String {
        let arguments = arguments.trim();
        if self.body.contains("$ARGUMENTS") {
            self.body.replace("$ARGUMENTS", arguments)
        } else if arguments.is_empty() {
            self.body.clone()
        } else {
            format!("{}\n\n{arguments}", self.body)
        }
    }
}

/// Splits an optional `---` frontmatter block from the body and pulls `description:` out of it.
fn parse(text: &str) -> (String, String) {
    let Some(rest) = text.strip_prefix("---") else {
        return (String::new(), text.trim().to_owned());
    };
    let Some((front, body)) = rest.split_once("\n---") else {
        return (String::new(), text.trim().to_owned());
    };
    let description = front
        .lines()
        .find_map(|line| line.trim().strip_prefix("description:"))
        .map(|value| value.trim().trim_matches(['"', '\'']).to_owned())
        .unwrap_or_default();
    (description, body.trim().to_owned())
}

/// Loads commands from `dirs`; a later directory overrides an earlier one on a name clash, so
/// pass them from most general to most specific.
pub fn load(dirs: &[PathBuf]) -> BTreeMap<String, Command> {
    let mut commands = BTreeMap::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        for path in entries.filter_map(Result::ok).map(|entry| entry.path()) {
            if path.extension().is_none_or(|ext| ext != "md") {
                continue;
            }
            let Some(name) = valid_name(&path) else { continue };
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let (description, body) = parse(&text);
            if body.is_empty() {
                continue;
            }
            commands.insert(
                name.clone(),
                Command {
                    name,
                    description,
                    body,
                    source: path,
                },
            );
        }
    }
    commands
}

fn valid_name(path: &Path) -> Option<String> {
    let name = path.file_stem()?.to_str()?.to_lowercase();
    let ok = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    ok.then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_substituted_or_appended() {
        let with = Command {
            name: "fix".into(),
            description: String::new(),
            body: "Fix issue $ARGUMENTS and add a test.".into(),
            source: PathBuf::new(),
        };
        assert_eq!(with.render(" 42 "), "Fix issue 42 and add a test.");
        let without = Command {
            body: "Review the changes.".into(),
            ..with.clone()
        };
        assert_eq!(without.render("src/main.rs"), "Review the changes.\n\nsrc/main.rs");
        assert_eq!(without.render(""), "Review the changes.");
    }

    #[test]
    fn frontmatter_description_is_optional() {
        assert_eq!(
            parse("---\ndescription: \"Review\"\n---\nBody\n"),
            ("Review".to_owned(), "Body".to_owned())
        );
        assert_eq!(parse("Body only\n"), (String::new(), "Body only".to_owned()));
        assert_eq!(
            parse("--- not closed\ntext"),
            (String::new(), "--- not closed\ntext".to_owned())
        );
    }

    #[test]
    fn later_directories_override_and_bad_names_are_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let (global, project) = (tmp.path().join("g"), tmp.path().join("p"));
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(global.join("review.md"), "global").unwrap();
        std::fs::write(global.join("deploy.md"), "deploy").unwrap();
        std::fs::write(project.join("Review.md"), "project").unwrap();
        std::fs::write(project.join("has space.md"), "x").unwrap();
        std::fs::write(project.join("notes.txt"), "x").unwrap();
        std::fs::write(project.join("empty.md"), "  ").unwrap();
        let commands = load(&[global, project, tmp.path().join("missing")]);
        assert_eq!(commands.keys().collect::<Vec<_>>(), ["deploy", "review"]);
        assert_eq!(commands["review"].body, "project");
    }
}
