//! What `+`, `-` and the double clicks show or hide: the unpushed commits, the todo list entries of
//! a rebase, the hunks of a file, and the context lines of a hunk.

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;
use std::sync::Mutex;

use reediif::model::Hunk;
use reediif::model::LineKind;

use crate::model::HideableGroup;
use crate::model::RevisionGroups;

/// How a separator line between revisions is displayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Separator {
    /// In the color of the separators.
    Plain,
    /// In the color of the hideable groups of revisions: the line next to a group, hidden or
    /// shown, that shows or hides it.
    Group,
}

/// The unchanged lines displayed around a hunk beyond its own context lines (the
/// `default-hunk-context` ones).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExtraContext {
    pub above: usize,
    pub below: usize,
}

/// What is shown of a displayed file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileFolding {
    /// Whether its hunks are hidden.
    pub hidden: bool,
    /// By hunk, its extra context lines. A hunk without an entry has none.
    pub extra_contexts: BTreeMap<usize, ExtraContext>,
}

/// What is shown of a revision.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RevisionFolding {
    /// Whether the revision has no rows: it is among the hidden unpushed commits or todo list
    /// entries.
    pub hidden: bool,
    /// The separator line above its header, if any.
    pub separator_above: Option<Separator>,
    /// The separator line below its last row, if any.
    pub separator_below: Option<Separator>,
    /// By displayed file, what is shown of it. A file without an entry is shown with its hunks.
    pub files: BTreeMap<usize, FileFolding>,
}

impl RevisionFolding {
    /// Whether the hunks of the displayed file `file_index` are hidden.
    pub fn is_file_hidden(&self, file_index: usize) -> bool {
        self.files.get(&file_index).is_some_and(|file| file.hidden)
    }

    /// The extra context lines of each of the `hunks_count` hunks of the displayed file
    /// `file_index`.
    pub fn extra_contexts(&self, file_index: usize, hunks_count: usize) -> Vec<ExtraContext> {
        let extra_contexts = self.files.get(&file_index).map(|file| &file.extra_contexts);
        (0..hunks_count)
            .map(|hunk_index| {
                extra_contexts
                    .and_then(|extra_contexts| extra_contexts.get(&hunk_index))
                    .copied()
                    .unwrap_or_default()
            })
            .collect()
    }
}

/// What is shown of the revision `revision_index` among `revisions_count` revisions while nothing
/// is hidden: a separator above it unless it is the first one, and below it if it is the last one.
pub fn default_folding(revision_index: usize, revisions_count: usize) -> RevisionFolding {
    RevisionFolding {
        separator_above: (revision_index > 0).then_some(Separator::Plain),
        separator_below: (revision_index + 1 == revisions_count).then_some(Separator::Plain),
        ..RevisionFolding::default()
    }
}

/// Whether the revisions of each hideable group (see [`RevisionGroups::hideable()`]) are shown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ShownGroups {
    pub unpushed_commits: bool,
    pub todo_entries: bool,
}

impl ShownGroups {
    /// Whether the revisions of `group` are shown.
    pub fn is_shown(self, group: HideableGroup) -> bool {
        match group {
            HideableGroup::UnpushedCommits => self.unpushed_commits,
            HideableGroup::TodoEntries => self.todo_entries,
        }
    }

    /// `self`, the revisions of `group` being shown if `is_shown`.
    pub fn with(self, group: HideableGroup, is_shown: bool) -> Self {
        match group {
            HideableGroup::UnpushedCommits => Self { unpushed_commits: is_shown, ..self },
            HideableGroup::TodoEntries => Self { todo_entries: is_shown, ..self },
        }
    }
}

/// What is shown of the revision `revision_index` of `groups`, while the hideable groups `shown`
/// are shown, its files being shown as `files` says: a separator between the displayed revisions,
/// above the first one if it hides unpushed commits, and below the last one. The line of each
/// hideable group (above the uncommitted changes, and above the todo entries or below the last
/// revision) is a [`Separator::Group`].
pub fn group_folding(
    revision_index: usize,
    groups: &RevisionGroups,
    shown: ShownGroups,
    files: BTreeMap<usize, FileFolding>,
) -> RevisionFolding {
    let is_hidden = |group| groups.hideable(group).is_some() && !shown.is_shown(group);
    if groups
        .hideable_group_of(revision_index)
        .is_some_and(is_hidden)
    {
        return RevisionFolding {
            hidden: true,
            files,
            ..RevisionFolding::default()
        };
    }
    // The hideable groups are the first and the last revisions.
    let first_displayed_index = if is_hidden(HideableGroup::UnpushedCommits) {
        groups.uncommitted.start
    } else {
        0
    };
    let displayed_end = if is_hidden(HideableGroup::TodoEntries) {
        groups.todo_entries.start
    } else {
        groups.todo_entries.end
    };
    let starts_after_line =
        |group, start| revision_index == start && groups.hideable(group).is_some();
    let separator_above = if revision_index == first_displayed_index {
        is_hidden(HideableGroup::UnpushedCommits).then_some(Separator::Group)
    } else if starts_after_line(HideableGroup::UnpushedCommits, groups.uncommitted.start)
        || starts_after_line(HideableGroup::TodoEntries, groups.todo_entries.start)
    {
        Some(Separator::Group)
    } else {
        Some(Separator::Plain)
    };
    let separator_below = if is_hidden(HideableGroup::TodoEntries) {
        Separator::Group
    } else {
        Separator::Plain
    };
    RevisionFolding {
        hidden: false,
        separator_above,
        separator_below: (revision_index + 1 == displayed_end).then_some(separator_below),
        files,
    }
}

/// What is shown of each revision, shared with the threads building the rows. Each change replaces
/// the folding of the revisions it changes, so that rows built with the previous one can be told
/// apart (see [`Foldings::is_current()`]).
#[derive(Debug, Default)]
pub struct Foldings(Mutex<Vec<Arc<RevisionFolding>>>);

impl Foldings {
    /// `foldings`, by revision.
    pub fn new(foldings: Vec<RevisionFolding>) -> Self {
        Self(Mutex::new(foldings.into_iter().map(Arc::new).collect()))
    }

    /// The folding of the revision `revision_index`.
    pub fn get(&self, revision_index: usize) -> Arc<RevisionFolding> {
        Arc::clone(&self.lock()[revision_index])
    }

    /// Replace the folding of the revision `revision_index` by `folding`, unless they are equal.
    /// Return whether it is replaced.
    pub fn set(&self, revision_index: usize, folding: RevisionFolding) -> bool {
        let mut foldings = self.lock();
        if *foldings[revision_index] == folding {
            return false;
        }
        foldings[revision_index] = Arc::new(folding);
        true
    }

    /// Whether `folding` is the current folding of the revision `revision_index`.
    pub fn is_current(&self, revision_index: usize, folding: &Arc<RevisionFolding>) -> bool {
        Arc::ptr_eq(&self.lock()[revision_index], folding)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Arc<RevisionFolding>>> {
        self.0
            .lock()
            .expect("no thread panics while holding the lock")
    }
}

/// A hunk as displayed: consecutive hunks of a file whose context lines meet, with the extra
/// context lines around them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayedHunk {
    /// The hunks of the file it displays.
    pub hunk_indexes: Range<usize>,
    /// Number of unchanged lines displayed above its first hunk, beyond the hunk's own.
    pub above: usize,
    /// Number of unchanged lines displayed below its last hunk, beyond the hunk's own.
    pub below: usize,
}

/// Number of lines of `hunk` in the version of the file before the change.
fn before_len(hunk: &Hunk) -> usize {
    hunk.lines
        .iter()
        .filter(|line| line.kind != LineKind::Added)
        .count()
}

/// Number of lines of `hunk` in the version of the file after the change.
fn after_len(hunk: &Hunk) -> usize {
    hunk.lines
        .iter()
        .filter(|line| line.kind != LineKind::Removed)
        .count()
}

/// Number of unchanged lines between the hunk `hunk_index` of `hunks` and the previous hunk (or
/// the start of the file).
pub fn gap_above(hunks: &[Hunk], hunk_index: usize) -> usize {
    let previous_end = hunk_index.checked_sub(1).map_or(1, |previous| {
        hunks[previous].before_first_line + before_len(&hunks[previous])
    });
    hunks[hunk_index]
        .before_first_line
        .saturating_sub(previous_end)
}

/// Number of unchanged lines between the hunk `hunk_index` of `hunks` and the next hunk (or the
/// end of the file, which has `before_lines_count` lines before the change).
pub fn gap_below(hunks: &[Hunk], hunk_index: usize, before_lines_count: usize) -> usize {
    let hunk = &hunks[hunk_index];
    let end = hunk.before_first_line + before_len(hunk);
    let next_start = hunks
        .get(hunk_index + 1)
        .map_or(before_lines_count + 1, |next| next.before_first_line);
    next_start.saturating_sub(end)
}

/// The hunks `hunks` of a file, which has `before_lines_count` lines before the change, as
/// displayed with `extra_contexts` (by hunk) around them: a hunk whose extra context lines meet
/// those of the next one is displayed with it.
pub fn displayed_hunks(
    hunks: &[Hunk],
    extra_contexts: &[ExtraContext],
    before_lines_count: usize,
) -> Vec<DisplayedHunk> {
    let mut displayed: Vec<DisplayedHunk> = Vec::new();
    for (hunk_index, extra) in extra_contexts.iter().enumerate().take(hunks.len()) {
        let above = extra.above.min(gap_above(hunks, hunk_index));
        let below = extra
            .below
            .min(gap_below(hunks, hunk_index, before_lines_count));
        match displayed.last_mut() {
            Some(last) if hunk_index > 0 && last.below + above >= gap_above(hunks, hunk_index) => {
                last.hunk_indexes.end = hunk_index + 1;
                last.below = below;
            }
            _ => displayed.push(DisplayedHunk {
                hunk_indexes: hunk_index..hunk_index + 1,
                above,
                below,
            }),
        }
    }
    displayed
}

/// A run of lines of a displayed hunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Segment {
    /// The lines of the hunk of this index.
    Hunk(usize),
    /// Unchanged lines, by their numbers in the version before the change, and the difference
    /// between their numbers after and before the change.
    Context {
        before_numbers: Range<usize>,
        offset: isize,
    },
}

/// Difference between the numbers after and before the change of the unchanged lines between the
/// hunk `hunk_index` of `hunks` and the next one.
fn offset_after(hunks: &[Hunk], hunk_index: usize) -> isize {
    let hunk = &hunks[hunk_index];
    let after_end = hunk.after_first_line + after_len(hunk);
    let before_end = hunk.before_first_line + before_len(hunk);
    after_end as isize - before_end as isize
}

/// The segments of `displayed`, a displayed hunk of `hunks`, in order.
pub fn segments(hunks: &[Hunk], displayed: &DisplayedHunk) -> Vec<Segment> {
    let first = &hunks[displayed.hunk_indexes.start];
    let mut segments = Vec::new();
    if displayed.above > 0 {
        segments.push(Segment::Context {
            before_numbers: first.before_first_line - displayed.above..first.before_first_line,
            offset: first.after_first_line as isize - first.before_first_line as isize,
        });
    }
    for hunk_index in displayed.hunk_indexes.clone() {
        if hunk_index > displayed.hunk_indexes.start {
            let previous = &hunks[hunk_index - 1];
            let start = previous.before_first_line + before_len(previous);
            let end = hunks[hunk_index].before_first_line;
            if start < end {
                segments.push(Segment::Context {
                    before_numbers: start..end,
                    offset: offset_after(hunks, hunk_index - 1),
                });
            }
        }
        segments.push(Segment::Hunk(hunk_index));
    }
    if displayed.below > 0 {
        let last_index = displayed.hunk_indexes.end - 1;
        let last = &hunks[last_index];
        let start = last.before_first_line + before_len(last);
        segments.push(Segment::Context {
            before_numbers: start..start + displayed.below,
            offset: offset_after(hunks, last_index),
        });
    }
    segments
}

/// A side of a hunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edge {
    Top,
    Bottom,
}

/// Display `lines_count` more unchanged lines on the `edge` side of `displayed`, a displayed hunk
/// of `hunks` (a file with `before_lines_count` lines before the change), in `extra_contexts` (by
/// hunk), as many as there are.
pub fn expand(
    hunks: &[Hunk],
    before_lines_count: usize,
    displayed: &DisplayedHunk,
    edge: Edge,
    lines_count: usize,
    extra_contexts: &mut BTreeMap<usize, ExtraContext>,
) {
    match edge {
        Edge::Top => {
            let hunk_index = displayed.hunk_indexes.start;
            let extra = extra_contexts.entry(hunk_index).or_default();
            extra.above = extra
                .above
                .min(gap_above(hunks, hunk_index))
                .saturating_add(lines_count)
                .min(gap_above(hunks, hunk_index));
        }
        Edge::Bottom => {
            let hunk_index = displayed.hunk_indexes.end - 1;
            let gap = gap_below(hunks, hunk_index, before_lines_count);
            let extra = extra_contexts.entry(hunk_index).or_default();
            extra.below = extra.below.min(gap).saturating_add(lines_count).min(gap);
        }
    }
}

/// Hide `lines_count` of the extra unchanged lines on the `edge` side of `displayed`, a displayed
/// hunk, in `extra_contexts` (by hunk), as many as there are.
pub fn collapse(
    displayed: &DisplayedHunk,
    edge: Edge,
    lines_count: usize,
    extra_contexts: &mut BTreeMap<usize, ExtraContext>,
) {
    let (hunk_index, displayed_count) = match edge {
        Edge::Top => (displayed.hunk_indexes.start, displayed.above),
        Edge::Bottom => (displayed.hunk_indexes.end - 1, displayed.below),
    };
    let remaining_count = displayed_count.saturating_sub(lines_count);
    let extra = extra_contexts.entry(hunk_index).or_default();
    match edge {
        Edge::Top => extra.above = remaining_count,
        Edge::Bottom => extra.below = remaining_count,
    }
}

#[cfg(test)]
mod tests {
    use reediif::model::DiffLine;

    use super::*;

    /// A hunk starting at the line `first_line` of both versions, with `context` unchanged lines
    /// around one removed and one added line.
    fn hunk(first_line: usize, context: usize) -> Hunk {
        let line = |kind| DiffLine {
            kind,
            text: String::new(),
            missing_newline: false,
        };
        let unchanged = || (0..context).map(|_| line(LineKind::Unchanged));
        Hunk {
            before_first_line: first_line,
            after_first_line: first_line,
            lines: unchanged()
                .chain([line(LineKind::Removed), line(LineKind::Added)])
                .chain(unchanged())
                .collect(),
        }
    }

    /// Two hunks of 7 lines before the change: lines 11 to 17 and 31 to 37, in a 50 lines long
    /// file, so that 10 lines are above the first, 13 between them, and 13 below the last.
    fn two_hunks() -> Vec<Hunk> {
        vec![hunk(11, 3), hunk(31, 3)]
    }

    const LINES_COUNT: usize = 50;

    #[test]
    fn gaps_are_the_unchanged_lines_between_the_hunks_and_the_ends_of_the_file() {
        let hunks = two_hunks();
        assert_eq!(gap_above(&hunks, 0), 10);
        assert_eq!(gap_below(&hunks, 0, LINES_COUNT), 13);
        assert_eq!(gap_above(&hunks, 1), 13);
        assert_eq!(gap_below(&hunks, 1, LINES_COUNT), 13);
    }

    #[test]
    fn hunks_are_displayed_alone_without_extra_context() {
        let hunks = two_hunks();
        let displayed = displayed_hunks(&hunks, &[ExtraContext::default(); 2], LINES_COUNT);
        assert_eq!(
            displayed,
            [
                DisplayedHunk { hunk_indexes: 0..1, above: 0, below: 0 },
                DisplayedHunk { hunk_indexes: 1..2, above: 0, below: 0 }
            ]
        );
    }

    #[test]
    fn hunks_whose_extra_context_lines_meet_are_displayed_together() {
        let hunks = two_hunks();
        let extra_contexts = [
            ExtraContext { above: 2, below: 6 },
            ExtraContext { above: 7, below: 1 },
        ];
        assert_eq!(
            displayed_hunks(&hunks, &extra_contexts, LINES_COUNT),
            [DisplayedHunk { hunk_indexes: 0..2, above: 2, below: 1 }]
        );
        let extra_contexts = [
            ExtraContext { above: 2, below: 6 },
            ExtraContext { above: 6, below: 1 },
        ];
        assert_eq!(
            displayed_hunks(&hunks, &extra_contexts, LINES_COUNT).len(),
            2
        );
    }

    #[test]
    fn extra_context_stops_at_the_ends_of_the_file() {
        let hunks = two_hunks();
        let extra_contexts = [
            ExtraContext { above: 100, below: 0 },
            ExtraContext { above: 0, below: 100 },
        ];
        assert_eq!(
            displayed_hunks(&hunks, &extra_contexts, LINES_COUNT),
            [
                DisplayedHunk { hunk_indexes: 0..1, above: 10, below: 0 },
                DisplayedHunk { hunk_indexes: 1..2, above: 0, below: 13 }
            ]
        );
    }

    #[test]
    fn segments_are_the_extra_context_lines_and_the_hunks_in_order() {
        let mut hunks = two_hunks();
        // The second hunk adds a line: the lines after it are one number further after the change.
        hunks[1].lines.push(DiffLine {
            kind: LineKind::Added,
            text: String::new(),
            missing_newline: false,
        });
        let displayed = DisplayedHunk { hunk_indexes: 0..2, above: 2, below: 3 };
        assert_eq!(
            segments(&hunks, &displayed),
            [
                Segment::Context { before_numbers: 9..11, offset: 0 },
                Segment::Hunk(0),
                Segment::Context { before_numbers: 18..31, offset: 0 },
                Segment::Hunk(1),
                Segment::Context { before_numbers: 38..41, offset: 1 },
            ]
        );
    }

    #[test]
    fn expanding_adds_lines_up_to_the_gap() {
        let hunks = two_hunks();
        let mut extra_contexts = BTreeMap::new();
        let displayed = DisplayedHunk { hunk_indexes: 0..1, above: 0, below: 0 };
        expand(
            &hunks,
            LINES_COUNT,
            &displayed,
            Edge::Top,
            4,
            &mut extra_contexts,
        );
        assert_eq!(extra_contexts[&0], ExtraContext { above: 4, below: 0 });
        expand(
            &hunks,
            LINES_COUNT,
            &displayed,
            Edge::Top,
            10,
            &mut extra_contexts,
        );
        assert_eq!(extra_contexts[&0].above, 10);
        let displayed = DisplayedHunk { hunk_indexes: 1..2, above: 0, below: 0 };
        expand(
            &hunks,
            LINES_COUNT,
            &displayed,
            Edge::Bottom,
            4,
            &mut extra_contexts,
        );
        assert_eq!(extra_contexts[&1], ExtraContext { above: 0, below: 4 });
    }

    #[test]
    fn collapsing_removes_lines_down_to_the_hunk_own_context() {
        let mut extra_contexts = BTreeMap::from([(0, ExtraContext { above: 10, below: 5 })]);
        let displayed = DisplayedHunk { hunk_indexes: 0..1, above: 10, below: 5 };
        collapse(&displayed, Edge::Top, 4, &mut extra_contexts);
        assert_eq!(extra_contexts[&0], ExtraContext { above: 6, below: 5 });
        collapse(&displayed, Edge::Bottom, 10, &mut extra_contexts);
        assert_eq!(extra_contexts[&0], ExtraContext { above: 6, below: 0 });
    }

    /// The separators and whether each revision is hidden, by revision of `groups`, while `shown`
    /// are shown.
    fn group_separators(
        groups: &RevisionGroups,
        shown: ShownGroups,
    ) -> Vec<(bool, Option<Separator>, Option<Separator>)> {
        (0..groups.todo_entries.end)
            .map(|revision_index| {
                let folding = group_folding(revision_index, groups, shown, BTreeMap::new());
                (
                    folding.hidden,
                    folding.separator_above,
                    folding.separator_below,
                )
            })
            .collect()
    }

    /// Uncommitted changes, with commits above them and todo entries below them.
    fn all_groups() -> RevisionGroups {
        RevisionGroups::new(
            /* commits_count */ 2, /* uncommitted_count */ 2,
            /* todo_entries_count */ 1,
        )
    }

    #[test]
    fn hidden_groups_leave_their_lines_next_to_the_displayed_revisions() {
        use Separator::*;
        assert_eq!(
            group_separators(&all_groups(), ShownGroups::default()),
            [
                (true, None, None),
                (true, None, None),
                (false, Some(Group), None),
                (false, Some(Plain), Some(Group)),
                (true, None, None),
            ]
        );
    }

    #[test]
    fn shown_groups_keep_their_lines() {
        use Separator::*;
        let shown = ShownGroups {
            unpushed_commits: true,
            todo_entries: true,
        };
        assert_eq!(
            group_separators(&all_groups(), shown),
            [
                (false, None, None),
                (false, Some(Plain), None),
                (false, Some(Group), None),
                (false, Some(Plain), None),
                (false, Some(Group), Some(Plain)),
            ]
        );
    }

    #[test]
    fn commits_without_uncommitted_changes_are_always_shown() {
        use Separator::*;
        let groups = RevisionGroups::new(
            /* commits_count */ 2, /* uncommitted_count */ 0,
            /* todo_entries_count */ 1,
        );
        assert_eq!(
            group_separators(&groups, ShownGroups::default()),
            [
                (false, None, None),
                (false, Some(Plain), Some(Group)),
                (true, None, None),
            ]
        );
    }
}
