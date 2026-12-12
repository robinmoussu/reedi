//! The state of a rebase in progress.

use std::fs;
use std::io;
use std::path::Path;

use gix::refs::FullName;
use gix_hash::ObjectId;

/// The files holding the commit the commits are replayed onto, relative to the git directory:
/// for `git rebase --merge` (the default), then for `git rebase --apply`.
const ONTO_FILES: [&str; 2] = ["rebase-merge/onto", "rebase-apply/onto"];

/// The files holding the rebased branch, relative to the git directory, like `ONTO_FILES`.
const HEAD_NAME_FILES: [&str; 2] = ["rebase-merge/head-name", "rebase-apply/head-name"];

/// The content of the first of `files` (relative to `git_dir`) that exists, without its final
/// newline, or `None` if none exists.
fn first_existing(git_dir: &Path, files: [&str; 2]) -> io::Result<Option<Vec<u8>>> {
    for file in files {
        match fs::read(git_dir.join(file)) {
            Ok(content) => return Ok(Some(content.trim_ascii_end().to_vec())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

/// The commit the commits are replayed onto by the rebase in progress in the repository whose git
/// directory is `git_dir`, or `None` if no rebase is in progress.
///
/// Fails if the file holding it cannot be read, or doesn't hold a hash.
pub fn onto(git_dir: &Path) -> io::Result<Option<ObjectId>> {
    first_existing(git_dir, ONTO_FILES)?
        .map(|content| {
            ObjectId::from_hex(&content)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
        })
        .transpose()
}

/// The branch rebased by the rebase in progress in the repository whose git directory is
/// `git_dir`, or `None` if no rebase is in progress or if it rebases a detached HEAD.
///
/// Fails if the file holding it cannot be read.
pub fn rebased_branch(git_dir: &Path) -> io::Result<Option<FullName>> {
    // A detached HEAD is written `detached HEAD`, which is not a reference name.
    Ok(first_existing(git_dir, HEAD_NAME_FILES)?
        .and_then(|content| FullName::try_from(gix::bstr::BString::from(content)).ok()))
}

/// The todo list of `git rebase --merge`, relative to the git directory.
const TODO_LIST_FILE: &str = "rebase-merge/git-rebase-todo";

/// The directory of the patches of `git rebase --apply` (and of `git am`), relative to the git
/// directory.
const APPLY_DIRECTORY: &str = "rebase-apply";

/// The file of [`APPLY_DIRECTORY`] that `git rebase --apply` writes, but not `git am`.
const REBASING_FILE: &str = "rebasing";

/// The files of [`APPLY_DIRECTORY`] holding the number of the patch being applied, and of the last
/// one.
const NEXT_FILE: &str = "next";
const LAST_FILE: &str = "last";

/// The command of the todo list applying a commit as it is.
const PICK: &str = "pick";
/// The abbreviation of [`PICK`].
const PICK_ABBREVIATION: &str = "p";

/// The command of the todo list applying a commit with a new message.
const REWORD: &str = "reword";
/// The abbreviation of [`REWORD`].
const REWORD_ABBREVIATION: &str = "r";

/// The commands of the todo list that apply a commit, by full and abbreviated name.
const COMMIT_COMMANDS: [&str; 10] = [
    PICK,
    PICK_ABBREVIATION,
    REWORD,
    REWORD_ABBREVIATION,
    "edit",
    "e",
    "squash",
    "s",
    "fixup",
    "f",
];

/// Whether the todo list `action` (see [`TodoItem::action`]) applies its commit as it is.
pub fn is_pick(action: &str) -> bool {
    [PICK, PICK_ABBREVIATION].contains(&action)
}

/// Whether the todo list `action` (see [`TodoItem::action`]) applies its commit with a new
/// message.
pub fn is_reword(action: &str) -> bool {
    [REWORD, REWORD_ABBREVIATION].contains(&action)
}

/// An entry of the todo list of a rebase in progress.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TodoItem {
    /// The command and its options, as written (`pick`, `fixup -C`, `exec`…).
    pub action: String,
    /// The commit applied by the commands of `COMMIT_COMMANDS`, as written.
    pub commit: Option<String>,
    /// The rest of the line.
    pub rest: String,
    /// The comment lines directly following the entry, up to a blank line or the next entry, as
    /// written.
    pub comments: Vec<String>,
}

/// The entries of the todo list of the rebase in progress in the repository whose git directory is
/// `git_dir`, whose comment lines start with `comment_prefix`, or for `git rebase --apply`, its
/// patches not applied yet (see [`remaining_patches()`]). Empty if no rebase is in progress.
///
/// Fails if the todo list or the patches cannot be read.
pub fn todo_list(git_dir: &Path, comment_prefix: &str) -> io::Result<Vec<TodoItem>> {
    match fs::read(git_dir.join(TODO_LIST_FILE)) {
        Ok(content) => Ok(parsed_todo_list(
            &String::from_utf8_lossy(&content),
            comment_prefix,
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => remaining_patches(git_dir),
        Err(error) => Err(error),
    }
}

/// The patches of the `git rebase --apply` in progress in the repository whose git directory is
/// `git_dir` that follow the one being applied, as `pick` entries naming the commit each one comes
/// from. Empty if no such rebase is in progress.
///
/// Fails if a file of the rebase cannot be read, or if a number of patches is invalid.
fn remaining_patches(git_dir: &Path) -> io::Result<Vec<TodoItem>> {
    let directory = git_dir.join(APPLY_DIRECTORY);
    if !directory.join(REBASING_FILE).try_exists()? {
        return Ok(Vec::new());
    }
    let patch_number = |file: &str| -> io::Result<usize> {
        fs::read_to_string(directory.join(file))?
            .trim()
            .parse()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    };
    let next = patch_number(NEXT_FILE)?;
    let last = patch_number(LAST_FILE)?;
    (next + 1..=last)
        .map(|number| {
            let patch = fs::read(directory.join(format!("{number:04}")))?;
            Ok(patch_item(&patch))
        })
        .collect()
}

/// The `pick` entry of the `patch` of `git rebase --apply`, naming the commit of its first line
/// (`From $hash $date`), if any.
fn patch_item(patch: &[u8]) -> TodoItem {
    let first_line = patch
        .split(|&byte| byte == b'\n')
        .next()
        .unwrap_or_default();
    let commit = String::from_utf8_lossy(first_line)
        .strip_prefix("From ")
        .and_then(|rest| rest.split_whitespace().next())
        .map(str::to_string);
    TodoItem {
        action: PICK.to_string(),
        commit,
        rest: String::new(),
        comments: Vec::new(),
    }
}

/// The entries of the todo list `content`, like [`todo_list()`].
fn parsed_todo_list(content: &str, comment_prefix: &str) -> Vec<TodoItem> {
    let mut items: Vec<TodoItem> = Vec::new();
    // Whether the comment lines are those of the last entry.
    let mut is_after_entry = false;
    for line in content.lines() {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() {
            is_after_entry = false;
        } else if line.trim_start().starts_with(comment_prefix) {
            if is_after_entry && let Some(item) = items.last_mut() {
                item.comments.push(line.to_string());
            }
        } else {
            items.push(parsed_todo_line(line.trim()));
            is_after_entry = true;
        }
    }
    items
}

/// The entry of the todo list written `line`, without comments.
fn parsed_todo_line(line: &str) -> TodoItem {
    let (command, rest) = split_word(line);
    if !COMMIT_COMMANDS.contains(&command) {
        return TodoItem {
            action: command.to_string(),
            commit: None,
            rest: rest.to_string(),
            comments: Vec::new(),
        };
    }
    let mut action = command.to_string();
    let mut rest = rest;
    // Options, like `fixup -C`, come before the commit.
    while rest.starts_with('-') {
        let (option, after) = split_word(rest);
        action = format!("{action} {option}");
        rest = after;
    }
    let (commit, rest) = split_word(rest);
    TodoItem {
        action,
        commit: Some(commit.to_string()).filter(|commit| !commit.is_empty()),
        rest: rest.to_string(),
        comments: Vec::new(),
    }
}

/// The first word of `text` (which starts with no whitespace), and the rest, without the
/// whitespace starting it.
fn split_word(text: &str) -> (&str, &str) {
    let (word, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    (word, rest.trim_start())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(action: &str, commit: Option<&str>, rest: &str, comments: &[&str]) -> TodoItem {
        TodoItem {
            action: action.to_string(),
            commit: commit.map(str::to_string),
            rest: rest.to_string(),
            comments: comments.iter().map(|comment| comment.to_string()).collect(),
        }
    }

    #[test]
    fn entries_applying_a_commit_name_it_after_their_options() {
        let content = "pick 1234abc Subject\nf -C 5678def Other subject\n";
        assert_eq!(
            parsed_todo_list(content, "#"),
            [
                item("pick", Some("1234abc"), "Subject", &[]),
                item("f -C", Some("5678def"), "Other subject", &[]),
            ]
        );
    }

    /// The help written by git is separated from the entries by a blank line.
    #[test]
    fn comment_lines_directly_after_an_entry_are_its_comments() {
        let content = "# Before.\nexec make test\n# Runs the tests.\n#  Indented.\nbreak\n\n\
            # Rebase 1234abc..5678def onto 1234abc (2 commands)\n";
        assert_eq!(
            parsed_todo_list(content, "#"),
            [
                item(
                    "exec",
                    None,
                    "make test",
                    &["# Runs the tests.", "#  Indented."]
                ),
                item("break", None, "", &[]),
            ]
        );
    }

    /// A rebase stopped at the 2nd of 4 patches, whose last one has no `From` line.
    #[test]
    fn remaining_patches_follow_the_one_being_applied() {
        let git_dir = tempfile::tempdir().unwrap();
        let directory = git_dir.path().join(APPLY_DIRECTORY);
        fs::create_dir(&directory).unwrap();
        for (file, content) in [
            (REBASING_FILE, ""),
            (NEXT_FILE, "2\n"),
            (LAST_FILE, "4\n"),
            ("0001", "From 1111111 Mon Sep 17 00:00:00 2001\n"),
            ("0002", "From 2222222 Mon Sep 17 00:00:00 2001\n"),
            (
                "0003",
                "From 3333333 Mon Sep 17 00:00:00 2001\nSubject: Third\n",
            ),
            ("0004", "Subject: Fourth\n"),
        ] {
            fs::write(directory.join(file), content).unwrap();
        }
        assert_eq!(
            todo_list(git_dir.path(), "#").unwrap(),
            [
                item("pick", Some("3333333"), "", &[]),
                item("pick", None, "", &[]),
            ]
        );
    }

    /// `git am` applies patches in the same directory, without rebasing.
    #[test]
    fn patches_applied_by_git_am_are_no_todo_entries() {
        let git_dir = tempfile::tempdir().unwrap();
        let directory = git_dir.path().join(APPLY_DIRECTORY);
        fs::create_dir(&directory).unwrap();
        for (file, content) in [
            (NEXT_FILE, "1\n"),
            (LAST_FILE, "2\n"),
            ("0002", "From 2222222 Mon Sep 17 00:00:00 2001\n"),
        ] {
            fs::write(directory.join(file), content).unwrap();
        }
        assert!(todo_list(git_dir.path(), "#").unwrap().is_empty());
    }

    #[test]
    fn comment_lines_start_with_the_comment_prefix() {
        let content = "label onto\n; Comment.\n# Not a comment.\n";
        assert_eq!(
            parsed_todo_list(content, ";"),
            [
                item("label", None, "onto", &["; Comment."]),
                item("#", None, "Not a comment.", &[]),
            ]
        );
    }
}
