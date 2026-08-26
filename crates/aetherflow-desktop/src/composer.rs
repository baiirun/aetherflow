use std::{
    cell::RefCell,
    cmp::Reverse,
    collections::{BinaryHeap, VecDeque},
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use aetherflow_pi::RpcSlashCommand;

const MAX_INDEXED_FILES: usize = 100_000;
const MAX_COMPLETIONS: usize = 20;

#[derive(Clone, Debug, Eq, PartialEq)]
enum ComposerQuery {
    File {
        start: usize,
        query: String,
        quoted: bool,
    },
    Command {
        query: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ComposerSuggestion {
    pub(crate) label: String,
    pub(crate) detail: Option<String>,
    source_text: String,
    replacement_range: Range<usize>,
    replacement: String,
}

impl ComposerSuggestion {
    pub(crate) fn apply(&self, current_text: &str) -> Option<String> {
        if current_text != self.source_text
            || !current_text.is_char_boundary(self.replacement_range.start)
            || !current_text.is_char_boundary(self.replacement_range.end)
        {
            return None;
        }
        let mut completed = current_text.to_owned();
        completed.replace_range(self.replacement_range.clone(), &self.replacement);
        Some(completed)
    }
}

pub(crate) struct ComposerCompletionRequest {
    source_text: String,
    offset: usize,
    query: ComposerQuery,
    files: Arc<Vec<String>>,
    commands: Vec<RpcSlashCommand>,
    completion_generation: Arc<AtomicU64>,
    generation: u64,
}

impl ComposerCompletionRequest {
    pub(crate) fn source_text(&self) -> &str {
        &self.source_text
    }

    pub(crate) fn offset(&self) -> usize {
        self.offset
    }

    pub(crate) fn complete(self) -> Vec<ComposerSuggestion> {
        let replacement_range = match &self.query {
            ComposerQuery::File { start, .. } => *start..self.offset,
            ComposerQuery::Command { .. } => 0..self.offset,
        };
        match self.query {
            ComposerQuery::File { query, quoted, .. } => file_completions(
                &self.files,
                &query,
                quoted,
                &self.source_text,
                replacement_range,
                &self.completion_generation,
                self.generation,
            ),
            ComposerQuery::Command { query } => {
                command_completions(&self.commands, &query, &self.source_text, replacement_range)
            }
        }
    }
}

pub(crate) struct ComposerCompletionProvider {
    root: RefCell<Option<PathBuf>>,
    commands: RefCell<Vec<RpcSlashCommand>>,
    files: RefCell<Arc<Vec<String>>>,
    completion_generation: Arc<AtomicU64>,
}

impl ComposerCompletionProvider {
    pub(crate) fn new() -> Self {
        Self {
            root: RefCell::new(None),
            commands: RefCell::new(Vec::new()),
            files: RefCell::new(Arc::new(Vec::new())),
            completion_generation: Arc::new(AtomicU64::new(0)),
        }
    }

    pub(crate) fn set_root(&self, root: Option<PathBuf>) -> bool {
        if *self.root.borrow() == root {
            return false;
        }
        *self.root.borrow_mut() = root;
        self.commands.borrow_mut().clear();
        *self.files.borrow_mut() = Arc::new(Vec::new());
        true
    }

    pub(crate) fn root(&self) -> Option<PathBuf> {
        self.root.borrow().clone()
    }

    pub(crate) fn set_commands(&self, commands: Vec<RpcSlashCommand>) {
        *self.commands.borrow_mut() = commands;
    }

    pub(crate) fn set_files(&self, files: Vec<String>) {
        *self.files.borrow_mut() = Arc::new(files);
    }

    pub(crate) fn request(&self, text: String, offset: usize) -> Option<ComposerCompletionRequest> {
        let Some(query) = composer_query(&text, offset) else {
            self.completion_generation.fetch_add(1, Ordering::AcqRel);
            return None;
        };
        let files = self.files.borrow().clone();
        let commands = self.commands.borrow().clone();
        let generation = self.completion_generation.fetch_add(1, Ordering::AcqRel) + 1;
        Some(ComposerCompletionRequest {
            source_text: text,
            offset,
            query,
            files,
            commands,
            completion_generation: self.completion_generation.clone(),
            generation,
        })
    }
}

fn composer_query(text: &str, offset: usize) -> Option<ComposerQuery> {
    let before_cursor = text.get(..offset)?;
    if let Some(query) = before_cursor.strip_prefix('/')
        && !query.chars().any(char::is_whitespace)
    {
        return Some(ComposerQuery::Command {
            query: query.to_owned(),
        });
    }

    if let Some(start) = before_cursor.rfind("@\"")
        && (start == 0
            || before_cursor[..start]
                .chars()
                .next_back()
                .is_some_and(char::is_whitespace))
        && !before_cursor[start + 2..].contains('"')
    {
        return Some(ComposerQuery::File {
            start,
            query: before_cursor[start + 2..].to_owned(),
            quoted: true,
        });
    }

    let start = before_cursor
        .char_indices()
        .rev()
        .find_map(|(index, character)| {
            character
                .is_whitespace()
                .then_some(index + character.len_utf8())
        })
        .unwrap_or(0);
    let token = &before_cursor[start..];
    token.strip_prefix('@').map(|query| {
        let quoted = query.starts_with('"');
        ComposerQuery::File {
            start,
            query: query.strip_prefix('"').unwrap_or(query).to_owned(),
            quoted,
        }
    })
}

fn command_completions(
    commands: &[RpcSlashCommand],
    query: &str,
    source_text: &str,
    replacement_range: Range<usize>,
) -> Vec<ComposerSuggestion> {
    let mut matches = commands
        .iter()
        .filter_map(|command| fuzzy_score(&command.name, query).map(|score| (score, command)))
        .collect::<Vec<_>>();
    matches.sort_by_key(|(score, command)| {
        (Reverse(*score), command.name.len(), command.name.clone())
    });
    matches
        .into_iter()
        .take(MAX_COMPLETIONS)
        .map(|(_, command)| ComposerSuggestion {
            label: format!("/{}", command.name),
            detail: command.description.clone(),
            source_text: source_text.to_owned(),
            replacement_range: replacement_range.clone(),
            replacement: format!("/{} ", command.name),
        })
        .collect()
}

fn file_completions(
    files: &[String],
    query: &str,
    quoted: bool,
    source_text: &str,
    replacement_range: Range<usize>,
    completion_generation: &AtomicU64,
    generation: u64,
) -> Vec<ComposerSuggestion> {
    let mut matches = BinaryHeap::new();
    for path in files {
        if completion_generation.load(Ordering::Acquire) != generation {
            return Vec::new();
        }
        let Some(score) = fuzzy_score(path, query) else {
            continue;
        };
        let candidate = (Reverse(score), path.len(), path.clone());
        if matches.len() < MAX_COMPLETIONS {
            matches.push(candidate);
        } else if matches.peek().is_some_and(|worst| candidate < *worst) {
            matches.pop();
            matches.push(candidate);
        }
    }
    let mut matches = matches.into_vec();
    matches.sort();
    matches
        .into_iter()
        .map(|(Reverse(_), _, path)| {
            let quoted = quoted || path.chars().any(char::is_whitespace);
            let replacement = if quoted {
                format!("@\"{path}\" ")
            } else {
                format!("@{path} ")
            };
            ComposerSuggestion {
                label: path,
                detail: Some("File".to_owned()),
                source_text: source_text.to_owned(),
                replacement_range: replacement_range.clone(),
                replacement,
            }
        })
        .collect()
}

pub(crate) fn index_workspace_files(root: &Path) -> Vec<String> {
    let mut queue = VecDeque::from([root.to_owned()]);
    let mut files = Vec::new();
    while let Some(directory) = queue.pop_front() {
        let Ok(entries) = std::fs::read_dir(directory) else {
            continue;
        };
        for entry in entries.flatten() {
            if files.len() >= MAX_INDEXED_FILES {
                break;
            }
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                if !ignored_directory(&entry.file_name().to_string_lossy()) {
                    queue.push_back(path);
                }
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let Ok(relative) = path.strip_prefix(root) else {
                continue;
            };
            let display = relative.to_string_lossy().replace('\\', "/");
            files.push(display);
        }
        if files.len() >= MAX_INDEXED_FILES {
            break;
        }
    }
    files
}

fn ignored_directory(name: &str) -> bool {
    matches!(name, ".git" | "node_modules" | "target")
}

fn fuzzy_score(candidate: &str, query: &str) -> Option<u32> {
    if query.is_empty() {
        return Some(1);
    }
    let candidate = candidate.to_lowercase();
    let query = query.to_lowercase();
    let file_name = candidate.rsplit('/').next().unwrap_or(&candidate);
    if file_name == query {
        return Some(100);
    }
    if file_name.starts_with(&query) {
        return Some(80);
    }
    if file_name.contains(&query) {
        return Some(60);
    }
    if candidate.contains(&query) {
        return Some(40);
    }
    let mut characters = candidate.chars();
    query
        .chars()
        .all(|needle| characters.by_ref().any(|candidate| candidate == needle))
        .then_some(20)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_file_mentions_at_token_boundaries() {
        assert_eq!(
            composer_query("review @src/mai please", 15),
            Some(ComposerQuery::File {
                start: 7,
                query: "src/mai".to_owned(),
                quoted: false,
            })
        );
        assert_eq!(
            composer_query("review @\"docs/design no", 23),
            Some(ComposerQuery::File {
                start: 7,
                query: "docs/design no".to_owned(),
                quoted: true,
            })
        );
        assert_eq!(composer_query("email@example.com", 17), None);
    }

    #[test]
    fn slash_commands_only_complete_at_the_start() {
        assert_eq!(
            composer_query("/skill:tes", 10),
            Some(ComposerQuery::Command {
                query: "skill:tes".to_owned(),
            })
        );
        assert_eq!(composer_query("try /skill:tes", 14), None);
        assert_eq!(composer_query("/skill:test args", 16), None);
    }

    #[test]
    fn fuzzy_matching_prefers_file_names_to_parent_paths() {
        assert!(fuzzy_score("src/main.rs", "main") > fuzzy_score("main/helpers.rs", "main"));
        assert_eq!(fuzzy_score("src/main.rs", "smr"), Some(20));
        assert_eq!(fuzzy_score("src/main.rs", "xyz"), None);
    }

    #[test]
    fn file_completion_quotes_paths_with_spaces() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("design notes.md"), "notes").unwrap();

        let files = index_workspace_files(root.path());
        let generation = AtomicU64::new(1);
        let items = file_completions(&files, "design", false, "@design", 0..7, &generation, 1);

        assert_eq!(items[0].apply("@design").unwrap(), "@\"design notes.md\" ");
    }

    #[test]
    fn stale_completion_does_not_replace_newer_input() {
        let suggestion = ComposerSuggestion {
            label: "/skill:test".to_owned(),
            detail: None,
            source_text: "/skill:t".to_owned(),
            replacement_range: 0..8,
            replacement: "/skill:test ".to_owned(),
        };

        assert_eq!(
            suggestion.apply("/skill:t"),
            Some("/skill:test ".to_owned())
        );
        assert_eq!(suggestion.apply("/skill:te"), None);
    }
}
