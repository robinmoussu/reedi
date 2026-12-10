//! Helpers shared by the unit tests and the integration tests.

pub mod performance_repository;

use std::sync::atomic::AtomicBool;

use ratatui::backend::Backend;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use reediif::diff;
use reediif::diff::DiffAs;
use reediif::model::FileDiff;

use crate::config::UnknownSetting;
use crate::date::DateDisplay;
use crate::fake;
use crate::model::Commit;
use crate::model::Revision;
use crate::settings::DEFAULT_HUNK_CONTEXT;
use crate::theme::Theme;
use crate::view;
use crate::view::DisplayedRows;
use crate::view::ErrorModal;
use crate::view::LEFT_TO_RIGHT_MARK;
use crate::view::PairsCache;
use crate::view::SplitRatio;

/// Never set: the rows built by the tests are never cancelled.
pub static NOT_CANCELLED: AtomicBool = AtomicBool::new(false);

/// Width of the left half of the split rows on a screen `width` columns wide, split 50/50 (as at
/// startup).
pub fn fifty_fifty_left_width(width: u16) -> u16 {
    SplitRatio::default().left_width(width)
}

/// 3 fake commits displayed on at least 6 rows each, for the tests displaying several commits
/// (some of them move the cursor 3 rows below a header, inside the same commit).
pub fn short_commits() -> [Commit; 3] {
    [
        fake::ltr_then_rtl_summary(),
        fake::rtl_summary(),
        fake::rtl_then_ltr_summary(),
    ]
}

/// A 40 lines long file `a.txt`, whose lines are `line <number>`, but the lines 10 and 30, in
/// capitals after the change: two hunks of 7 lines before the change (lines 7 to 13 and 27 to 33),
/// with 13 unchanged lines between them, 6 above the first and 7 below the last.
pub fn file_with_two_hunks() -> FileDiff {
    let before: String = (1..=40).map(|number| format!("line {number}\n")).collect();
    let after = before
        .replace("line 10\n", "LINE 10\n")
        .replace("line 30\n", "LINE 30\n");
    let state = |content: &'static str| {
        Some(diff::FileState {
            path: "a.txt".into(),
            content: content.as_bytes(),
        })
    };
    diff::file(
        state(before.leak()),
        state(after.leak()),
        DiffAs::Text,
        DEFAULT_HUNK_CONTEXT,
    )
}

/// The only item of `items`.
pub fn single<T>(items: &[T]) -> &T {
    let [item] = items else {
        panic!("{} items instead of 1", items.len());
    };
    item
}

/// The file of `commit` at `path`.
pub fn file_at<'a>(commit: &'a Commit, path: &str) -> &'a FileDiff {
    commit
        .files
        .iter()
        .find(|file| file.path == path)
        .unwrap_or_else(|| panic!("{path} is not a file of {}", commit.subject))
}

/// The file of `commit` at `path`, to modify it.
pub fn file_at_mut<'a>(commit: &'a mut Commit, path: &str) -> &'a mut FileDiff {
    commit
        .files
        .iter_mut()
        .find(|file| file.path == path)
        .unwrap_or_else(|| panic!("{path} is not a file of the commit"))
}

/// The revisions displaying `commits`.
pub fn revisions_of(commits: &[Commit]) -> Vec<Revision> {
    commits.iter().cloned().map(Revision::Commit).collect()
}

/// All the rows of `revisions`, on a screen `width` columns wide, split 50/50.
pub fn rows_of_revisions(revisions: &[Revision], width: u16) -> DisplayedRows {
    view::rows(
        revisions,
        &PairsCache::new(revisions.len()),
        width,
        fifty_fifty_left_width(width),
        &Theme::monochrome(),
        /* colors */ None,
        &DateDisplay::for_snapshots(),
        &NOT_CANCELLED,
    )
    .unwrap()
}

/// All the rows of `commits`, on a screen `width` columns wide.
pub fn rows_of(commits: &[Commit], width: u16) -> DisplayedRows {
    rows_of_revisions(&revisions_of(commits), width)
}

/// Index of the first row of the header of each commit of `commits`, on a screen `width` columns
/// wide.
pub fn header_row_indexes(commits: &[Commit], width: u16) -> Vec<usize> {
    commits
        .iter()
        .scan(0, |next_header_row_index, commit| {
            let header_row_index = *next_header_row_index;
            *next_header_row_index += rows_of(std::slice::from_ref(commit), width).len();
            Some(header_row_index)
        })
        .collect()
}

/// Index of the first row of the name of each file of `rows`, in all the revisions.
pub fn file_name_row_indexes(rows: &DisplayedRows) -> Vec<usize> {
    view::first_file_name_rows(rows).collect()
}

/// An error modal displaying 2 unrecognized settings of the config file.
pub fn unknown_settings_error_modal() -> ErrorModal {
    let unknown_setting = |key: &str, value: &str, line_number| UnknownSetting {
        key: key.to_string(),
        value: value.parse().unwrap(),
        line_number,
    };
    ErrorModal::UnknownSettings {
        path: "/home/alice/.config/reedi/config.toml".into(),
        unknown_settings: vec![
            unknown_setting("scrolloff", "3", /* line_number */ 3),
            unknown_setting(
                "keys",
                "{ quit = \"q\", down = \"j\", up = \"k\" }",
                /* line_number */ 5,
            ),
        ],
    }
}

/// `buffer`, without the left-to-right marks, which are invisible in the snapshots.
pub fn without_left_to_right_marks(buffer: &Buffer) -> Buffer {
    let mut buffer = buffer.clone();
    for cell in &mut buffer.content {
        let symbol = cell.symbol().replace(LEFT_TO_RIGHT_MARK, "");
        cell.set_symbol(&symbol);
    }
    buffer
}

/// A backend displaying `buffer`, without the left-to-right marks.
pub fn backend_without_left_to_right_marks(buffer: &Buffer) -> TestBackend {
    let buffer = without_left_to_right_marks(buffer);
    let width = buffer.area.width;
    let mut backend = TestBackend::new(width, buffer.area.height);
    let cells = buffer.content.iter().enumerate().map(|(cell_index, cell)| {
        let (x, y) = (
            cell_index % usize::from(width),
            cell_index / usize::from(width),
        );
        (x as u16, y as u16, cell)
    });
    backend.draw(cells).unwrap();
    backend
}
