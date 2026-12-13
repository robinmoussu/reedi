//! Computation of the hunks of a file, from its before and after versions.

use std::ops::Range;
use std::str;

use bstr::BStr;
use bstr::BString;
use gix_imara_diff::Algorithm;
use gix_imara_diff::Diff;
use gix_imara_diff::InternedInput;
use gix_imara_diff::Token;
use gix_imara_diff::sources;

use crate::model::DiffLine;
use crate::model::FileChange;
use crate::model::FileContentType;
use crate::model::FileDiff;
use crate::model::Hunk;
use crate::model::LineKind;
use crate::model::Texts;

/// The path and content of a file, before or after a commit.
#[derive(Debug, Clone, Copy)]
pub struct FileState<'a> {
    /// Like in git, it may not be valid UTF-8.
    pub path: &'a BStr,
    pub content: &'a [u8],
}

/// Whether a file is diffed as binary or as text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffAs {
    Binary,
    Text,
    /// Binary if a version contains a NUL byte, like git.
    Auto,
}

impl DiffAs {
    /// How a file is diffed when its before and after versions are diffed as `before` and
    /// `after`: like git, binary if either is, otherwise text if either is.
    pub fn of_versions(before: DiffAs, after: DiffAs) -> DiffAs {
        let versions = [before, after];
        if versions.contains(&DiffAs::Binary) {
            DiffAs::Binary
        } else if versions.contains(&DiffAs::Text) {
            DiffAs::Text
        } else {
            DiffAs::Auto
        }
    }
}

/// The diff of the file at `path`, unmerged in the index, as `git diff --cached` displays it: it
/// has no version in the index, so it has no hunks.
pub fn unmerged(path: impl Into<BString>) -> FileDiff {
    FileDiff {
        path: path.into(),
        change: FileChange::Modified,
        content: FileContentType::Unmerged,
        hunks: Vec::new(),
        texts: Texts::default(),
    }
}

/// The modifications of a file from `before` to `after` (`None` if the file doesn't exist in that
/// version), with `context` unchanged lines around the modified lines.
///
/// Files diffed as binary (according to `diff_as`), and files with a version that is not valid
/// UTF-8, have no hunks.
///
/// # Panics
///
/// If the file exists in none of the versions.
pub fn file<'a>(
    before: Option<FileState<'a>>,
    after: Option<FileState<'a>>,
    diff_as: DiffAs,
    context: usize,
) -> FileDiff {
    let (path, change) = match (before, after) {
        (None, Some(after)) => (after.path, FileChange::Added),
        (Some(before), None) => (before.path, FileChange::Deleted),
        (Some(before), Some(after)) if before.path == after.path => {
            (after.path, FileChange::Modified)
        }
        (Some(before), Some(after)) => (
            after.path,
            FileChange::Renamed { from: before.path.to_owned() },
        ),
        (None, None) => panic!("the file exists in at least one version"),
    };
    let before = before.map(|state| state.content);
    let after = after.map(|state| state.content);
    let binary = match diff_as {
        DiffAs::Binary => true,
        DiffAs::Text => false,
        DiffAs::Auto => [before, after]
            .into_iter()
            .flatten()
            .any(|content| content.contains(&0)),
    };
    // A missing version is empty.
    let text = |content: Option<&'a [u8]>| str::from_utf8(content.unwrap_or_default()).ok();
    let (content, hunks, texts) = match text(before).zip(text(after)) {
        _ if binary => (FileContentType::Binary, Vec::new(), Texts::default()),
        Some((before_text, after_text)) => {
            let texts = Texts {
                before: before.map(|_| before_text.to_string()),
                after: after.map(|_| after_text.to_string()),
            };
            let hunks = hunks(before_text, after_text, context);
            (FileContentType::Text, hunks, texts)
        }
        None => (FileContentType::InvalidUtf8, Vec::new(), Texts::default()),
    };
    FileDiff {
        path: path.to_owned(),
        change,
        content,
        hunks,
        texts,
    }
}

/// The hunks modifying `before` into `after`, with `context` unchanged lines around the modified
/// lines.
///
/// The lines are compared like git does by default: with the Myers algorithm, and the indent
/// heuristic to choose between equivalent diffs. Like git, the changes separated by at most
/// `2 * context` unchanged lines are in the same hunk.
fn hunks(before: &str, after: &str, context: usize) -> Vec<Hunk> {
    let input = InternedInput::new(sources::lines(before), sources::lines(after));
    let mut diff = Diff::compute(Algorithm::Myers, &input);
    diff.postprocess_lines(&input);
    let line = |token: &Token, kind| {
        let text = input.interner[*token];
        let (text, missing_newline) = match text.strip_suffix('\n') {
            Some(text) => (text, false),
            None => (text, true),
        };
        DiffLine {
            kind,
            text: text.to_string(),
            missing_newline,
            // Known from the syntax of the file, once it is parsed.
            joins_next: false,
            continuation_start_len: 0,
        }
    };
    // The lines of `range` in the version of the file of `kind`.
    let lines = |range: Range<u32>, kind| {
        let tokens = if kind == LineKind::Added {
            &input.after
        } else {
            &input.before
        };
        tokens[range.start as usize..range.end as usize]
            .iter()
            .map(move |token| line(token, kind))
    };
    let unchanged = |range: Range<u32>| lines(range, LineKind::Unchanged);
    // What `gix-imara-diff` calls a hunk is a single run of removed and added lines, without
    // context: what git calls a change (`xdchange_t`). The definition we use for `Hunk`, like the
    // hunks of git, groups several changes with the unchanged lines around them.
    let changes: Vec<_> = diff.hunks().collect();
    let before_len = input.before.len() as u32;
    let context = context as u32;
    changes
        .chunk_by(|previous, next| next.before.start - previous.before.end <= 2 * context)
        .map(|changes| {
            let (first, last) = (&changes[0], &changes[changes.len() - 1]);
            // The unchanged lines before a change are the same in both versions.
            let leading = first.before.start.min(context);
            let trailing = (before_len - last.before.end).min(context);
            let mut position = first.before.start - leading;
            let mut hunk_lines: Vec<_> = changes
                .iter()
                .flat_map(|change| {
                    let unchanged = unchanged(position..change.before.start);
                    position = change.before.end;
                    unchanged
                        .chain(lines(change.before.clone(), LineKind::Removed))
                        .chain(lines(change.after.clone(), LineKind::Added))
                })
                .collect();
            hunk_lines.extend(unchanged(position..last.before.end + trailing));
            Hunk {
                before_first_line: (first.before.start - leading) as usize + 1,
                after_first_line: (first.after.start - leading) as usize + 1,
                lines: hunk_lines,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::LineKind::Added;
    use crate::model::LineKind::Removed;
    use crate::model::LineKind::Unchanged;

    #[test]
    fn diff_as_of_versions_is_binary_first_then_text() {
        let cases = [
            (DiffAs::Text, DiffAs::Binary, DiffAs::Binary),
            (DiffAs::Binary, DiffAs::Auto, DiffAs::Binary),
            (DiffAs::Auto, DiffAs::Text, DiffAs::Text),
            (DiffAs::Auto, DiffAs::Auto, DiffAs::Auto),
        ];
        for (before, after, expected) in cases {
            assert_eq!(
                DiffAs::of_versions(before, after),
                expected,
                "{before:?} {after:?}"
            );
        }
    }

    /// The tests of the context and of the separation of the hunks need 3 lines of context.
    const CONTEXT: usize = 3;

    fn state<'a>(path: &'a str, content: &'a str) -> Option<FileState<'a>> {
        Some(FileState {
            path: path.into(),
            content: content.as_bytes(),
        })
    }

    fn modified(before: &str, after: &str) -> FileDiff {
        file(
            /* before */ state("a", before),
            /* after */ state("a", after),
            DiffAs::Text,
            CONTEXT,
        )
    }

    /// The lines `first_number..=last_number`, each one ending with a newline.
    fn numbered(first_number: usize, last_number: usize) -> String {
        (first_number..=last_number)
            .map(|number| format!("{number}\n"))
            .collect()
    }

    /// The kind and text of the lines of `hunk`.
    fn lines(hunk: &Hunk) -> Vec<(LineKind, &str)> {
        hunk.lines
            .iter()
            .map(|line| (line.kind, line.text.as_str()))
            .collect()
    }

    #[test]
    fn identical_versions_have_no_hunks() {
        let diff = modified("a\nb\n", "a\nb\n");
        assert_eq!(diff.change, FileChange::Modified);
        assert_eq!(diff.content, FileContentType::Text);
        assert!(diff.hunks.is_empty());
    }

    #[test]
    fn modified_lines_are_surrounded_by_three_unchanged_lines() {
        let before = numbered(/* first_number */ 1, /* last_number */ 20);
        let after = before.replace("10\n", "ten\n");
        let diff = modified(&before, &after);
        assert_eq!(diff.hunks.len(), 1);
        let hunk = &diff.hunks[0];
        assert_eq!((hunk.before_first_line, hunk.after_first_line), (7, 7));
        assert_eq!(
            lines(hunk),
            [
                (Unchanged, "7"),
                (Unchanged, "8"),
                (Unchanged, "9"),
                (Removed, "10"),
                (Added, "ten"),
                (Unchanged, "11"),
                (Unchanged, "12"),
                (Unchanged, "13"),
            ]
        );
    }

    #[test]
    fn context_is_cropped_at_the_edges_of_the_file() {
        let diff = modified("1\n2\n3\n", "one\n2\nthree\n");
        assert_eq!(diff.hunks.len(), 1);
        assert_eq!(
            lines(&diff.hunks[0]),
            [
                (Removed, "1"),
                (Added, "one"),
                (Unchanged, "2"),
                (Removed, "3"),
                (Added, "three"),
            ]
        );
    }

    #[test]
    fn changes_separated_by_at_most_six_lines_are_in_the_same_hunk() {
        let before = numbered(/* first_number */ 1, /* last_number */ 30);
        // 6 unchanged lines between them.
        let after = before
            .replace("10\n", "ten\n")
            .replace("17\n", "seventeen\n");
        assert_eq!(modified(&before, &after).hunks.len(), 1);
        // 7 unchanged lines between them.
        let after = before
            .replace("10\n", "ten\n")
            .replace("18\n", "eighteen\n");
        let diff = modified(&before, &after);
        assert_eq!(diff.hunks.len(), 2);
        let second = &diff.hunks[1];
        assert_eq!(second.before_first_line, 15);
        assert_eq!(lines(second)[0], (Unchanged, "15"));
    }

    #[test]
    fn line_numbers_of_each_version_are_counted_separately() {
        let before = numbered(/* first_number */ 1, /* last_number */ 20);
        // The line 2 is removed, and a line is added after the line 15.
        let after = numbered(/* first_number */ 1, /* last_number */ 1)
            + &numbered(/* first_number */ 3, /* last_number */ 15)
            + "fifteen\n"
            + &numbered(/* first_number */ 16, /* last_number */ 20);
        let diff = modified(&before, &after);
        assert_eq!(diff.hunks.len(), 2);
        assert_eq!(
            (
                diff.hunks[1].before_first_line,
                diff.hunks[1].after_first_line
            ),
            (13, 12)
        );
    }

    #[test]
    fn carriage_returns_are_kept() {
        let diff = modified("a\r\nb\r\n", "a\r\nc\r\n");
        assert_eq!(
            lines(&diff.hunks[0]),
            [(Unchanged, "a\r"), (Removed, "b\r"), (Added, "c\r")]
        );
    }

    #[test]
    fn missing_newline_is_a_modification() {
        let diff = modified("a\nb", "a\nb\n");
        let hunk = &diff.hunks[0];
        assert_eq!(
            lines(hunk),
            [(Unchanged, "a"), (Removed, "b"), (Added, "b")]
        );
        let missing: Vec<_> = hunk.lines.iter().map(|line| line.missing_newline).collect();
        assert_eq!(missing, [false, true, false]);
    }

    #[test]
    fn added_and_deleted_files_have_only_added_or_removed_lines() {
        let added = file(
            /* before */ None,
            /* after */ state("a", "x\ny\n"),
            DiffAs::Text,
            CONTEXT,
        );
        assert_eq!(added.change, FileChange::Added);
        assert_eq!(lines(&added.hunks[0]), [(Added, "x"), (Added, "y")]);
        assert_eq!(added.hunks[0].after_first_line, 1);
        let deleted = file(
            /* before */ state("a", "x\n"),
            /* after */ None,
            DiffAs::Text,
            CONTEXT,
        );
        assert_eq!(deleted.path, "a");
        assert_eq!(deleted.change, FileChange::Deleted);
        assert_eq!(lines(&deleted.hunks[0]), [(Removed, "x")]);
    }

    #[test]
    fn renamed_file_is_displayed_with_its_new_path() {
        let diff = file(
            /* before */ state("a", "x\n"),
            /* after */ state("b", "x\n"),
            DiffAs::Text,
            CONTEXT,
        );
        assert_eq!(diff.path, "b");
        assert_eq!(diff.change, FileChange::Renamed { from: "a".into() });
        assert!(diff.hunks.is_empty());
    }

    #[test]
    fn binary_files_have_no_hunks() {
        let diff = file(
            /* before */ state("a", "x\0"),
            /* after */ state("a", "y\0"),
            DiffAs::Binary,
            CONTEXT,
        );
        assert_eq!(diff.content, FileContentType::Binary);
        assert!(diff.hunks.is_empty());
    }

    #[test]
    fn auto_files_are_binary_if_a_version_has_a_nul_byte() {
        let diff = file(
            /* before */ state("a", "x\n"),
            /* after */ state("a", "y\0"),
            DiffAs::Auto,
            CONTEXT,
        );
        assert_eq!(diff.content, FileContentType::Binary);
        let diff = file(
            /* before */ state("a", "x\n"),
            /* after */ state("a", "y\n"),
            DiffAs::Auto,
            CONTEXT,
        );
        assert_eq!(diff.content, FileContentType::Text);
    }

    #[test]
    fn text_files_with_a_nul_byte_are_diffed_as_text() {
        let diff = file(
            /* before */ state("a", "x\0"),
            /* after */ state("a", "y\0"),
            DiffAs::Text,
            CONTEXT,
        );
        assert_eq!(diff.content, FileContentType::Text);
        assert!(!diff.hunks.is_empty());
    }

    #[test]
    fn files_that_are_not_valid_utf8_have_no_hunks() {
        let invalid = FileState { path: "a".into(), content: b"caf\xe9\n" };
        let diff = file(
            /* before */ state("a", "cafe\n"),
            /* after */ Some(invalid),
            DiffAs::Text,
            CONTEXT,
        );
        assert_eq!(diff.content, FileContentType::InvalidUtf8);
        assert!(diff.hunks.is_empty());
        let diff = file(
            /* before */ Some(invalid),
            /* after */ None,
            DiffAs::Text,
            CONTEXT,
        );
        assert_eq!(diff.content, FileContentType::InvalidUtf8);
    }
}
