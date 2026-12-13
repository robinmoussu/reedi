//! Realistic fake data, displayed by the `--fake`, `--fake-dirty-directory` and `--fake-small`
//! options. It is read from the files of `etc/fake_commits/`, embedded in the binary.

mod loader;

use crate::model::Commit;
use crate::model::Index;
use crate::model::WorkingDirectory;

/// The descriptions of the folders of the fake commits that can be read by name.
#[cfg(any(test, feature = "test-support"))]
const FILE_CHANGES: &str = "file_changes";
#[cfg(any(test, feature = "test-support"))]
const LINE_WRAPPING: &str = "line_wrapping";
#[cfg(any(test, feature = "test-support"))]
const INVISIBLE_CHARACTERS: &str = "invisible_characters";
#[cfg(any(test, feature = "test-support"))]
const SCROLLOFF_RENAME: &str = "scrolloff_rename";
#[cfg(any(test, feature = "test-support"))]
const SEARCH_RENAME: &str = "search_rename";
#[cfg(any(test, feature = "test-support"))]
const RTL_SUMMARY: &str = "rtl_summary";
#[cfg(any(test, feature = "test-support"))]
const RTL_THEN_LTR_SUMMARY: &str = "rtl_then_ltr_summary";
#[cfg(any(test, feature = "test-support"))]
const LTR_THEN_RTL_SUMMARY: &str = "ltr_then_rtl_summary";
#[cfg(any(test, feature = "test-support"))]
const MOVED_LINES: &str = "moved_lines";
#[cfg(any(test, feature = "test-support"))]
const LINE_JOINING: &str = "line_joining";

/// All the fake commits, in topological order (oldest first): the folders of
/// `etc/fake_commits/`, from the highest index to `00`.
pub fn all() -> Vec<Commit> {
    loader::commit_folders()
        .iter()
        .rev()
        .map(commit_of)
        .collect()
}

/// The fake index and working directory: the folders `etc/fake_commits/index` and
/// `etc/fake_commits/working_directory`.
pub fn dirty_directory() -> (Index, WorkingDirectory) {
    let index = loader::folder(loader::INDEX_FOLDER);
    let working_directory = loader::folder(loader::WORKING_DIRECTORY_FOLDER);
    loader::index_and_working_directory(&index.files, &working_directory.files)
        .unwrap_or_else(|error| panic!("{} and {}: {error}", index.name, working_directory.name))
}

/// A fake commit displayed on fewer rows than a small screen: the folder `etc/fake_commits/small`.
pub fn small() -> Commit {
    commit_of(&loader::folder(loader::SMALL_FOLDER))
}

fn commit_of(folder: &loader::Folder) -> Commit {
    loader::commit(&folder.files).unwrap_or_else(|error| panic!("{}: {error}", folder.name))
}

/// The fake commit whose folder is described by `description`.
#[cfg(any(test, feature = "test-support"))]
fn named(description: &str) -> Commit {
    let folders = loader::embedded();
    let folder = folders
        .iter()
        .find(|folder| {
            loader::parse_folder_name(folder.name).is_ok_and(|(_, other)| other == description)
        })
        .unwrap_or_else(|| panic!("no folder of fake commit is described by {description}"));
    commit_of(folder)
}

/// A commit with all kinds of file changes: added, deleted, renamed, binary and not valid UTF-8
/// files, files without newline at their end, and blocks of lines that are only removed or only
/// added.
#[cfg(any(test, feature = "test-support"))]
pub fn file_changes() -> Commit {
    named(FILE_CHANGES)
}

/// A commit whose lines are too wide for a screen 110 columns wide, in all the areas: header,
/// body, and code (including wide characters, tabs, trailing whitespace and right-to-left text).
#[cfg(any(test, feature = "test-support"))]
pub fn line_wrapping() -> Commit {
    named(LINE_WRAPPING)
}

/// A commit with all kinds of invisible characters, in all the areas: subject, author, body, code
/// with consistent and inconsistent line endings.
#[cfg(any(test, feature = "test-support"))]
pub fn invisible_characters() -> Commit {
    named(INVISIBLE_CHARACTERS)
}

/// A commit modifying two hunks of the same file.
#[cfg(any(test, feature = "test-support"))]
pub fn scrolloff_rename() -> Commit {
    named(SCROLLOFF_RENAME)
}

/// A commit modifying one hunk of a file, and three hunks of another one.
#[cfg(any(test, feature = "test-support"))]
pub fn search_rename() -> Commit {
    named(SEARCH_RENAME)
}

/// A very short commit whose summary is fully in a right-to-left language (Hebrew).
#[cfg(any(test, feature = "test-support"))]
pub fn rtl_summary() -> Commit {
    named(RTL_SUMMARY)
}

/// A very short commit whose summary is in a right-to-left language (Arabic), then in a
/// left-to-right one.
#[cfg(any(test, feature = "test-support"))]
pub fn rtl_then_ltr_summary() -> Commit {
    named(RTL_THEN_LTR_SUMMARY)
}

/// A very short commit whose summary is in a left-to-right language, then in a right-to-left one
/// (Arabic).
#[cfg(any(test, feature = "test-support"))]
pub fn ltr_then_rtl_summary() -> Commit {
    named(LTR_THEN_RTL_SUMMARY)
}

/// A commit moving lines within and between files, one case of the move detection per group of
/// files (see its body).
#[cfg(any(test, feature = "test-support"))]
pub fn moved_lines() -> Commit {
    named(MOVED_LINES)
}

/// A commit rewrapping the lines of paragraphs and statements, with and without real changes (see
/// its body).
#[cfg(any(test, feature = "test-support"))]
pub fn line_joining() -> Commit {
    named(LINE_JOINING)
}

#[cfg(test)]
mod tests {
    use reediif::model::FileChange;
    use reediif::model::FileContentType;
    use reediif::model::LineKind;
    use unicode_bidi::BidiClass;
    use unicode_bidi::bidi_class;

    use super::*;
    use crate::test_support::file_at;
    use crate::test_support::rows_of;
    use crate::test_support::single;
    use crate::view;

    #[test]
    fn small_commit_is_displayed_on_fewer_rows_than_a_small_screen() {
        // The rows of a terminal of 80x24 above the status bar.
        let height = 24 - usize::from(view::STATUS_BAR_HEIGHT);
        let rows = rows_of(&[small()], /* width */ 80);
        assert!(rows.len() < height, "{} rows", rows.len());
    }

    #[test]
    fn folders_are_numbered_from_00_without_gap() {
        let indexes: Vec<_> = loader::commit_folders()
            .iter()
            .map(|folder| loader::parse_folder_name(folder.name).unwrap().0)
            .collect();
        assert!(!indexes.is_empty());
        assert_eq!(indexes, (0..indexes.len()).collect::<Vec<_>>());
    }

    #[test]
    fn all_loads_every_folder() {
        assert_eq!(all().len(), loader::commit_folders().len());
    }

    #[test]
    fn named_functions_return_a_commit_of_all() {
        let hashes: Vec<_> = all().into_iter().map(|commit| commit.hash).collect();
        for commit in [
            file_changes(),
            line_wrapping(),
            invisible_characters(),
            scrolloff_rename(),
            search_rename(),
            rtl_summary(),
            rtl_then_ltr_summary(),
            ltr_then_rtl_summary(),
            line_joining(),
        ] {
            assert!(hashes.contains(&commit.hash), "{}", commit.subject);
        }
    }

    #[test]
    fn fake_descriptions_are_different() {
        let descriptions: Vec<_> = loader::commit_folders()
            .iter()
            .map(|folder| loader::parse_folder_name(folder.name).unwrap().1)
            .collect();
        let unique: std::collections::HashSet<_> = descriptions.iter().collect();
        assert_eq!(unique.len(), descriptions.len());
    }

    #[test]
    fn fake_hashes_are_different() {
        let hashes: Vec<_> = all().into_iter().map(|commit| commit.hash).collect();
        let unique: std::collections::HashSet<_> = hashes.iter().collect();
        assert_eq!(unique.len(), hashes.len());
    }

    #[test]
    fn parent_of_each_fake_commit_is_the_previous_one() {
        let commits = all();
        for pair in commits.windows(2) {
            assert_eq!(pair[1].parent_ids, [pair[0].hash], "{}", pair[1].subject);
        }
    }

    #[test]
    fn parent_of_the_first_fake_commit_is_not_a_fake_commit() {
        let commits = all();
        let hashes: Vec<_> = commits.iter().map(|commit| commit.hash).collect();
        let [parent] = commits[0].parent_ids[..] else {
            panic!("{:?} instead of a single parent", commits[0].parent_ids);
        };
        assert!(!hashes.contains(&parent));
    }

    #[test]
    fn fake_dirty_directory_has_conflicts() {
        let (index, working_directory) = dirty_directory();
        assert!(working_directory.conflicts_count(&index) > 0);
    }

    /// The marker is in an unchanged line, so it is in HEAD.
    #[test]
    fn fake_working_directory_has_a_conflict_marker_already_in_head() {
        let (_, working_directory) = dirty_directory();
        let mut lines = working_directory
            .files
            .iter()
            .flat_map(|file| &file.hunks)
            .flat_map(|hunk| &hunk.lines);
        assert!(
            lines.any(|line| line.kind == LineKind::Unchanged && line.text.starts_with("<<<<<<<"))
        );
    }

    fn repository_file(path: &str) -> String {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(path);
        std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path:?}: {error}"))
    }

    /// Compared with `git check-attr`: git doesn't convert nor warn about the fake data.
    #[test]
    fn git_does_not_modify_the_fake_data() {
        let folders = loader::embedded();
        let paths: Vec<_> = folders
            .iter()
            .flat_map(|folder| {
                folder
                    .files
                    .iter()
                    .map(|file| format!("etc/fake_commits/{}/{}", folder.name, file.name))
            })
            .collect();
        assert!(!paths.is_empty());
        let output = std::process::Command::new("git")
            // Without it, the paths with non-ASCII characters are quoted and escaped.
            .args(["-c", "core.quotePath=false"])
            .args(["check-attr", "text", "whitespace", "--"])
            .args(&paths)
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .unwrap();
        let attributes = String::from_utf8(output.stdout).unwrap();
        for path in &paths {
            assert!(
                attributes.contains(&format!("{path}: text: unset")),
                "{path}"
            );
            assert!(
                attributes.contains(&format!("{path}: whitespace: unset")),
                "{path}"
            );
        }
    }

    #[test]
    fn a_single_glob_of_gitattributes_covers_the_fake_data() {
        let gitattributes = repository_file(".gitattributes");
        let globs: Vec<_> = gitattributes
            .lines()
            .filter(|line| line.contains("etc/fake_commits"))
            .collect();
        assert_eq!(globs.len(), 1, "{globs:?}");
    }

    #[test]
    fn editors_do_not_modify_the_fake_data() {
        let editorconfig = repository_file(".editorconfig");
        let headers: Vec<_> = editorconfig
            .lines()
            .filter(|line| line.contains("etc/fake_commits"))
            .collect();
        assert_eq!(headers, ["[etc/fake_commits/**]"]);
        let section: Vec<_> = editorconfig
            .lines()
            .skip_while(|line| *line != "[etc/fake_commits/**]")
            .skip(1)
            .take_while(|line| !line.starts_with('['))
            .collect();
        for property in [
            "charset",
            "end_of_line",
            "indent_style",
            "insert_final_newline",
            "trim_trailing_whitespace",
        ] {
            assert!(
                section.contains(&format!("{property} = unset").as_str()),
                "{property}"
            );
        }
    }

    #[test]
    fn all_kinds_of_file_changes_are_used() {
        let files = &file_changes().files;
        let changes: Vec<_> = files.iter().map(|file| &file.change).collect();
        assert!(changes.contains(&&FileChange::Added));
        assert!(changes.contains(&&FileChange::Deleted));
        assert!(changes.contains(&&FileChange::Renamed { from: "src/hash.rs".into() }));
        let contents: Vec<_> = files.iter().map(|file| file.content).collect();
        assert!(contents.contains(&FileContentType::Binary));
        assert!(contents.contains(&FileContentType::InvalidUtf8));
    }

    #[test]
    fn some_lines_are_only_removed_or_only_added() {
        let commit = file_changes();
        let release = file_at(&commit, "src/release.rs");
        let kinds = |hunk: usize| -> Vec<_> {
            release.hunks[hunk]
                .lines
                .iter()
                .map(|line| line.kind)
                .filter(|kind| *kind != LineKind::Unchanged)
                .collect()
        };
        assert_eq!(kinds(/* hunk */ 0), [LineKind::Added; 3]);
        assert_eq!(kinds(/* hunk */ 1), [LineKind::Removed; 5]);
    }

    #[test]
    fn some_files_have_no_newline_at_their_end() {
        let commit = file_changes();
        let missing = |path: &str| -> Vec<_> {
            let lines = file_at(&commit, path)
                .hunks
                .iter()
                .flat_map(|hunk| &hunk.lines);
            lines
                .filter(|line| line.missing_newline)
                .map(|line| line.kind)
                .collect()
        };
        assert_eq!(missing("scripts/install.sh"), [LineKind::Unchanged]);
        assert_eq!(missing("config/default.toml"), [LineKind::Removed]);
    }

    /// The direction a letter is written in.
    #[derive(Debug, PartialEq, Eq)]
    enum Direction {
        LeftToRight,
        RightToLeft,
    }

    /// The directions of the letters of the summary of `commit`.
    fn letters_directions(commit: &Commit) -> Vec<Direction> {
        commit
            .subject
            .chars()
            .filter(|c| c.is_alphabetic())
            .map(|c| match bidi_class(c) {
                BidiClass::R | BidiClass::AL => Direction::RightToLeft,
                BidiClass::L => Direction::LeftToRight,
                class => panic!("{c:?} is neither right-to-left nor left-to-right ({class:?})"),
            })
            .collect()
    }

    /// In Hebrew, whose letters are of the bidi class `R`, while the other right-to-left summaries
    /// are in Arabic, whose letters are of the bidi class `AL`.
    #[test]
    fn a_summary_is_fully_in_hebrew() {
        let directions = letters_directions(&rtl_summary());
        assert!(!directions.is_empty());
        assert!(
            directions
                .iter()
                .all(|direction| *direction == Direction::RightToLeft)
        );
        assert!(
            rtl_summary()
                .subject
                .chars()
                .any(|c| bidi_class(c) == BidiClass::R)
        );
    }

    #[test]
    fn a_summary_is_in_arabic_then_in_a_left_to_right_language() {
        let commit = rtl_then_ltr_summary();
        let directions = letters_directions(&commit);
        assert_eq!(directions.first(), Some(&Direction::RightToLeft));
        assert_eq!(directions.last(), Some(&Direction::LeftToRight));
        // Both directions are each in a single block.
        assert_eq!(
            directions
                .windows(2)
                .filter(|pair| pair[0] != pair[1])
                .count(),
            1
        );
        assert!(
            commit
                .subject
                .chars()
                .any(|c| bidi_class(c) == BidiClass::AL)
        );
    }

    #[test]
    fn a_summary_is_in_a_left_to_right_language_then_in_arabic() {
        let commit = ltr_then_rtl_summary();
        let directions = letters_directions(&commit);
        assert_eq!(directions.first(), Some(&Direction::LeftToRight));
        assert_eq!(directions.last(), Some(&Direction::RightToLeft));
        // Both directions are each in a single block.
        assert_eq!(
            directions
                .windows(2)
                .filter(|pair| pair[0] != pair[1])
                .count(),
            1
        );
        assert!(
            commit
                .subject
                .chars()
                .any(|c| bidi_class(c) == BidiClass::AL)
        );
    }

    #[test]
    fn commits_with_a_right_to_left_summary_modify_a_single_ascii_line() {
        for commit in &[
            rtl_summary(),
            rtl_then_ltr_summary(),
            ltr_then_rtl_summary(),
        ] {
            let file = single(&commit.files);
            assert_eq!(file.hunks.len(), 1, "{}", commit.subject);
            let lines = &file.hunks[0].lines;
            let kinds: Vec<_> = lines.iter().map(|line| line.kind).collect();
            assert_eq!(kinds, [LineKind::Removed, LineKind::Added]);
            assert!(lines.iter().all(|line| line.text.is_ascii()));
        }
    }
}
