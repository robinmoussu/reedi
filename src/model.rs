//! Data model of the revisions displayed by `reedi`.

use gix::ObjectId;
use gix::bstr::ByteSlice;
use gix::date::Time;
use gix::refs::FullName;
use reediif::model::FileContentType;
use reediif::model::FileDiff;
use reediif::model::LineKind;
use std::fmt::Display;
use std::iter;
use std::ops;
use std::ops::Range;
use std::sync::OnceLock;

/// The start of the line that starts a conflict, written by git in the unmerged files.
pub const CONFLICT_MARKER: &str = "<<<<<<<";

/// Something displayed like a commit: a diff and its metadata.
#[derive(Debug, Clone)]
pub enum Revision {
    Commit(Commit),
    Index(Index),
    WorkingDirectory(WorkingDirectory),
    TodoEntry(TodoEntry),
}

impl From<Commit> for Revision {
    fn from(commit: Commit) -> Self {
        Revision::Commit(commit)
    }
}

/// The displayed revisions, each of them set once it is loaded.
#[derive(Debug)]
pub struct Revisions {
    revisions: Box<[OnceLock<Revision>]>,
    groups: RevisionGroups,
}

impl Revisions {
    /// The revisions of `groups`, none of them loaded.
    pub fn unloaded(groups: RevisionGroups) -> Self {
        Self {
            revisions: iter::repeat_with(OnceLock::new)
                .take(groups.todo_entries.end)
                .collect(),
            groups,
        }
    }

    /// The number of revisions, including those not loaded yet.
    pub fn len(&self) -> usize {
        self.revisions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.revisions.is_empty()
    }

    pub fn groups(&self) -> &RevisionGroups {
        &self.groups
    }

    /// The revision `index`, if it is loaded.
    pub fn get(&self, index: usize) -> Option<&Revision> {
        self.revisions[index].get()
    }

    /// Set the revision `index`, just loaded. Panics if it is already set.
    pub fn set(&self, index: usize, revision: Revision) {
        assert!(
            self.revisions[index].set(revision).is_ok(),
            "a revision is loaded once"
        );
    }

    /// The revisions loaded, in order.
    pub fn loaded(&self) -> impl Iterator<Item = &Revision> {
        self.revisions.iter().filter_map(OnceLock::get)
    }

    /// The revisions, in order, `None` for those not loaded.
    pub fn into_options(self) -> Vec<Option<Revision>> {
        self.revisions
            .into_iter()
            .map(OnceLock::into_inner)
            .collect()
    }

    /// The revisions, if they are all loaded.
    pub fn into_vec(self) -> Option<Vec<Revision>> {
        self.revisions
            .into_iter()
            .map(OnceLock::into_inner)
            .collect()
    }
}

/// The groups are those of the kinds of the revisions: the commits up to the first other revision,
/// then the index and the working directory, then the rest.
impl From<Vec<Revision>> for Revisions {
    fn from(revisions: Vec<Revision>) -> Self {
        let kind_count = |start: usize, is_kind: fn(&Revision) -> bool| {
            revisions[start..]
                .iter()
                .take_while(|revision| is_kind(revision))
                .count()
        };
        let commits_count = kind_count(
            0,
            |revision| matches!(revision, Revision::Commit(commit) if commit.todo_action.is_none()),
        );
        let uncommitted_count = kind_count(commits_count, |revision| {
            matches!(revision, Revision::Index(_) | Revision::WorkingDirectory(_))
        });
        let groups = RevisionGroups::new(
            commits_count,
            uncommitted_count,
            revisions.len() - commits_count - uncommitted_count,
        );
        Self {
            revisions: revisions.into_iter().map(OnceLock::from).collect(),
            groups,
        }
    }
}

/// The displayed revisions by kind, in their order: the commits, the uncommitted changes (the index
/// and the working directory), then the entries of the todo list of the rebase in progress.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RevisionGroups {
    pub commits: Range<usize>,
    pub uncommitted: Range<usize>,
    pub todo_entries: Range<usize>,
}

impl RevisionGroups {
    /// The groups of `commits_count` commits, `uncommitted_count` uncommitted changes and
    /// `todo_entries_count` todo entries.
    pub fn new(commits_count: usize, uncommitted_count: usize, todo_entries_count: usize) -> Self {
        let uncommitted_end = commits_count + uncommitted_count;
        Self {
            commits: 0..commits_count,
            uncommitted: commits_count..uncommitted_end,
            todo_entries: uncommitted_end..uncommitted_end + todo_entries_count,
        }
    }

    /// The revisions of `group`, `None` if there are none, or if they are always shown.
    pub fn hideable(&self, group: HideableGroup) -> Option<Range<usize>> {
        let range = match group {
            // Without uncommitted changes, only the commits are displayed.
            HideableGroup::UnpushedCommits if self.uncommitted.is_empty() => return None,
            HideableGroup::UnpushedCommits => &self.commits,
            HideableGroup::TodoEntries => &self.todo_entries,
        };
        if range.is_empty() {
            None
        } else {
            Some(range.clone())
        }
    }

    /// The hideable group of the revision `revision_index`, if it is in one.
    pub fn hideable_group_of(&self, revision_index: usize) -> Option<HideableGroup> {
        [HideableGroup::UnpushedCommits, HideableGroup::TodoEntries]
            .into_iter()
            .find(|&group| {
                self.hideable(group)
                    .is_some_and(|range| range.contains(&revision_index))
            })
    }
}

/// Revisions shown or hidden together, by `+`, `-` or a double click on the separation line next
/// to them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HideableGroup {
    /// The commits not pushed yet, displayed above the uncommitted changes.
    UnpushedCommits,
    /// The entries of the todo list of the rebase in progress, displayed after the last revision.
    TodoEntries,
}

impl ops::Index<usize> for Revisions {
    type Output = Revision;

    /// Panics if the revision `index` is not loaded.
    fn index(&self, index: usize) -> &Revision {
        self.get(index).expect("the revision is loaded")
    }
}

/// A side of a revision, in the displayed order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Above,
    Below,
}

/// A commit and its diff.
#[derive(Debug, Clone)]
pub struct Commit {
    pub hash: ObjectId,
    /// Length of the short form of `hash`: git picks the shortest unambiguous length (at least
    /// `core.abbrev`), which may differ from one commit to another.
    pub hash_abbrev_len: usize,
    pub subject: String,
    /// Author name (without email).
    pub author: String,
    /// Author email.
    pub email: String,
    /// Author date.
    pub date: Time,
    /// What `git log --pretty='%d'` displays (`HEAD`, branches, tags).
    pub decorations: Vec<Decoration>,
    /// Commit message without the subject line.
    pub body: String,
    /// In the order of the commit (a merge commit has several parents).
    pub parent_ids: Vec<ObjectId>,
    pub files: Vec<FileDiff>,
    /// The command (with its options, like `fixup -C`) of the entry naming the commit in the todo
    /// list of the rebase in progress, `None` for a commit of the history.
    pub todo_action: Option<String>,
}

impl Commit {
    /// Whether the commit has several parents.
    pub fn is_merge(&self) -> bool {
        self.parent_ids.len() > 1
    }

    /// Returns the short form of `hash`, as displayed.
    pub fn short_hash(&self) -> impl Display + '_ {
        self.hash.to_hex_with_len(self.hash_abbrev_len)
    }
}

/// An entry of the todo list of the rebase in progress naming no commit (`exec`, `break`, `label`…).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TodoEntry {
    /// Its command, as written.
    pub action: String,
    /// The rest of its line.
    pub summary: String,
    /// The comment lines following it, as written.
    pub body: String,
}

/// The changes staged for the next commit (`git diff --cached`), and its message.
#[derive(Debug, Clone)]
pub struct Index {
    pub next_commit: NextCommit,
    /// The subject of the next commit message, empty if there is none.
    pub subject: String,
    /// The next commit message without the subject line.
    pub body: String,
    pub files: Vec<FileDiff>,
}

/// How the next commit is made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NextCommit {
    /// By `git commit`, on the branch HEAD is attached to.
    Branch(FullName),
    /// By `git commit`, on a detached HEAD.
    DetachedHead,
    /// By `git rebase --continue`, a rebase being in progress.
    RebaseContinue,
}

impl Index {
    /// Whether the file at `path` is unmerged.
    pub fn is_unmerged(&self, path: &gix::bstr::BStr) -> bool {
        self.files
            .iter()
            .any(|file| file.path == path && file.content == FileContentType::Unmerged)
    }
}

/// The changes that are not staged (`git diff`).
#[derive(Debug, Clone)]
pub struct WorkingDirectory {
    pub files: Vec<FileDiff>,
}

impl WorkingDirectory {
    /// Counts the conflicts left: the `<<<<<<<` markers added to the files that are unmerged in
    /// `index` (a marker already in HEAD is not a conflict).
    pub fn conflicts_count(&self, index: &Index) -> usize {
        self.files
            .iter()
            .filter(|file| index.is_unmerged(file.path.as_bstr()))
            .flat_map(|file| &file.hunks)
            .flat_map(|hunk| &hunk.lines)
            .filter(|line| line.kind == LineKind::Added && line.text.starts_with(CONFLICT_MARKER))
            .count()
    }
}

/// A ref pointing to a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decoration {
    /// `HEAD`, with the local branch it is attached to, if any (`HEAD -> main`).
    Head(Option<String>),
    LocalBranch(String),
    RemoteBranch(String),
    Tag(String),
}

#[cfg(test)]
mod tests {
    use crate::fake;
    use gix::ObjectId;
    use reediif::diff::unmerged;
    use reediif::model::LineKind;
    use reediif::test_support::line;
    use reediif::test_support::modified;

    use super::*;

    const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn short_hash_has_the_abbreviation_length_of_its_commit() {
        let mut commit = fake::scrolloff_rename();
        commit.hash = ObjectId::from_hex(HASH.as_bytes()).unwrap();
        for len in [7, 10, 40] {
            commit.hash_abbrev_len = len;
            assert_eq!(commit.short_hash().to_string(), &HASH[..len]);
        }
    }

    /// The start of a conflict, as written by git.
    const MARKER: &str = "<<<<<<< HEAD";

    /// The index where the files at `unmerged_paths` are unmerged.
    fn index_with_unmerged(unmerged_paths: &[&str]) -> Index {
        Index {
            next_commit: NextCommit::DetachedHead,
            subject: String::new(),
            body: String::new(),
            files: unmerged_paths.iter().copied().map(unmerged).collect(),
        }
    }

    #[test]
    fn conflicts_are_the_markers_added_to_the_unmerged_files() {
        let working_directory = WorkingDirectory {
            files: vec![
                modified(
                    "a.txt",
                    vec![
                        line(LineKind::Added, MARKER),
                        line(LineKind::Unchanged, "unchanged"),
                        line(LineKind::Added, MARKER),
                    ],
                ),
                modified("b.txt", vec![line(LineKind::Added, MARKER)]),
            ],
        };
        let index = index_with_unmerged(&["a.txt", "b.txt"]);
        assert_eq!(working_directory.conflicts_count(&index), 3);
    }

    #[test]
    fn markers_already_in_head_are_not_conflicts() {
        let working_directory = WorkingDirectory {
            files: vec![modified(
                "a.txt",
                vec![
                    line(LineKind::Unchanged, MARKER),
                    line(LineKind::Removed, MARKER),
                    line(LineKind::Added, MARKER),
                ],
            )],
        };
        let index = index_with_unmerged(&["a.txt"]);
        assert_eq!(working_directory.conflicts_count(&index), 1);
    }

    #[test]
    fn markers_of_files_that_are_not_unmerged_are_not_conflicts() {
        let working_directory = WorkingDirectory {
            files: vec![modified("a.txt", vec![line(LineKind::Added, MARKER)])],
        };
        let index = index_with_unmerged(&["b.txt"]);
        assert_eq!(working_directory.conflicts_count(&index), 0);
    }
}
