//! Rendering of the revisions and of the status bar.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::iter;
use std::ops;
use std::ops::Range;
use std::ops::RangeInclusive;
use std::panic;
use std::path::PathBuf;
use std::slice;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::thread;

use compact_str::format_compact;
use gix::bstr::ByteSlice;
use nonmax::NonMaxU32;
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Constraint;
use ratatui::layout::Layout;
use ratatui::layout::Position;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::widgets::Block;
use ratatui::widgets::BorderType;
use ratatui::widgets::Clear;
use ratatui::widgets::Padding;
use ratatui::widgets::Widget;
use reedi_gix_compat::rebase;
use reediif::model::DiffLine;
use reediif::model::FileChange;
use reediif::model::FileContentType;
use reediif::model::FileDiff;
use reediif::model::Hunk;
use reediif::model::LineKind;
use reediif::model::LineNumbers;
use reediif::moves;
use reediif::moves::LineId;
use reediif::moves::Moves;
use reediif::pairing;
use reediif::pairing::Pair;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthChar;
use unicode_width::UnicodeWidthStr;

use crate::config::UnknownSetting;
use crate::date::DateDisplay;
use crate::folding;
use crate::folding::DisplayedHunk;
use crate::folding::Edge;
use crate::folding::ExtraContext;
use crate::folding::RevisionFolding;
use crate::folding::Separator;
use crate::invisible::FinalCr;
use crate::invisible::Kind;
use crate::log;
use crate::model::Commit;
use crate::model::Decoration;
use crate::model::Index;
use crate::model::NextCommit;
use crate::model::Revision;
use crate::model::Revisions;
use crate::model::TodoEntry;
use crate::model::WorkingDirectory;
use crate::settings::MAX_MOVE_DISTANCE;
use crate::settings::MAX_PAIRING_DISTANCE;
use crate::settings::TAB_WIDTH;
use crate::state::Warning;
use crate::syntax::FileColors;
use crate::syntax::IgnoredLens;
use crate::syntax::RevisionSyntax;
use crate::syntax::RevisionsSyntax;
use crate::syntax::Version;
use crate::theme::LineMarkers;
use crate::theme::MoveStyle;
use crate::theme::Shade;
use crate::theme::Theme;
use crate::viewport::Viewport;
use crate::viewport::scrolloff;
use crate::wrap;
use crate::wrap::Breaks;
use crate::wrap::Segment;
use crate::wrap::SegmentKind;
use crate::wrap::TooNarrow;

/// Displayed in the last column of each half of a diff row followed by a continuation row of the
/// same line.
const WRAP_MARKER: &str = "↵";

/// The end of the line number column of the rows that don't display a modified line: the border
/// followed by a space instead of a modification marker.
const BLANK_CLOSING_BORDER: &str = " │ ";

/// Displayed below the last rows of a hunk, in the half of the version of the file that doesn't
/// end with a newline, if the other version does.
const MISSING_NEWLINE: &str = "\\ No newline at end of file";

/// Displayed in place of the diff of a revision that has no files.
const NO_CHANGES: &str = "no changes";

/// Displayed in place of a hunk whose lines cannot be wrapped.
const HUNK_TOO_NARROW: &str = "This hunk cannot be displayed: the terminal is too narrow.";

/// Put after the first character of each row and after the last character of each column.
///
/// Terminals reordering bidirectional text do it for the whole row. Without it, the punctuation
/// and numbers next to a right-to-left text (like Persian) would be moved with it, even from
/// another column, and a row starting with a right-to-left text may be displayed right-to-left.
pub(crate) const LEFT_TO_RIGHT_MARK: char = '\u{200e}';

/// Displayed in place of a line number in the line number column of a row without one, cut to the
/// width of the column: as many spaces as the digits of the largest `usize`.
const NO_LINE_NUMBER: &str = "                    ";

/// Number of rows of the status bar, on the last line of the screen.
pub const STATUS_BAR_HEIGHT: u16 = 1;

/// The interaction mode, displayed in the status bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Review,
    /// A search pattern is typed.
    Search,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Review => "Review",
            Mode::Search => "Search",
        }
    }
}

/// What a row displays.
#[derive(Debug, Clone, PartialEq)]
pub enum Content {
    Text(Line<'static>),
    /// A horizontal line spanning the whole width.
    Rule(Style),
    /// A row split in a left half (before) and a right half (after), whose widths are given when
    /// it is rendered.
    Split {
        left: Line<'static>,
        right: Line<'static>,
    },
}

/// The minimum width of each half of a split row. A hunk needing more (its line number column, its
/// frame and its widest grapheme cluster) cannot be displayed while its half is narrower.
const MIN_HALF_WIDTH: u16 = 20;

/// Number of columns of a half of a split row that display neither the line number nor the text:
/// `│ `, ` │` followed by the modification marker, and the column of the `↵` marker.
const HALF_FRAME_WIDTH: usize = 6;

/// The part of the width of the screen taken by the left half of the split rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitRatio {
    numerator: u16,
    denominator: u16,
}

impl Default for SplitRatio {
    fn default() -> Self {
        Self { numerator: 1, denominator: 2 }
    }
}

impl SplitRatio {
    /// The ratio giving a left half `left_width` columns wide on a screen `width` columns wide.
    pub fn new(left_width: u16, width: u16) -> Self {
        Self {
            numerator: left_width.min(width),
            denominator: width.max(1),
        }
    }

    /// Width of the left half of a split row `width` columns wide (rounded down, so the right half
    /// gets the extra column of an odd width at 50/50), each half being at least `MIN_HALF_WIDTH`
    /// columns wide. If the row is too narrow for that, it is split 50/50.
    pub fn left_width(self, width: u16) -> u16 {
        if width < MIN_HALF_WIDTH.saturating_mul(2) {
            return width / 2;
        }
        let left_width = u32::from(width) * u32::from(self.numerator) / u32::from(self.denominator);
        u16::try_from(left_width)
            .expect("the ratio is at most 1")
            .clamp(MIN_HALF_WIDTH, width - MIN_HALF_WIDTH)
    }
}

/// Position, in bytes, of the first character displayed on a row in its line, from which
/// [`Row::anchor()`] keeps the cursor on that character when the rows are rewrapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnchorOffset {
    /// The row is not split.
    Whole(usize),
    /// For each half, if it displays text.
    Split {
        left: Option<usize>,
        right: Option<usize>,
    },
}

/// The part of a row an [`Anchor`] is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Half {
    Whole,
    Left,
    Right,
}

/// The first character displayed on a row, which doesn't depend on the width of the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Anchor {
    /// See [`Row::revision_index`].
    pub revision_index: usize,
    /// See [`Row::line_index`].
    pub line_index: usize,
    pub half: Half,
    /// Position of the character in its line, in bytes.
    pub offset: usize,
}

/// A single screen line.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub content: Content,
    /// Index of the line displayed (partially if it is wrapped) by the row, among the lines of its
    /// revision: the separator above it, the headers, the lines of the commit messages and of the
    /// hunks, the file names, the blank lines and the rules. It doesn't depend on the width of the
    /// screen.
    pub line_index: usize,
    pub anchor_offset: AnchorOffset,
    /// Index, among the displayed revisions, of the revision the row belongs to. The separator line
    /// between two revisions is the first line of the next revision (the separator below the last
    /// revision belongs to it).
    pub revision_index: usize,
    /// Index, among the displayed files of the revision, of the file whose name or diff the row
    /// displays. `None` for the other rows.
    pub file_index: Option<NonMaxU32>,
    /// The numbers of the line of a hunk the row displays (or displays the copies of).
    pub line_numbers: RowLineNumbers,
    /// What text of its line each span of the row displays.
    pub sources: RowSources,
}

/// What text of its line each span of a line of a row displays.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineSources {
    /// Index of the first span displaying text of the line: the spans before it display the line
    /// number column.
    pub first_span_index: usize,
    /// By span from [`Self::first_span_index`], the position of the text it displays in the line,
    /// in bytes (see [`wrap::TextRow::sources`]). The spans after them display no text of the line.
    pub ranges: Vec<Range<usize>>,
}

/// What text of its line each span of a row displays, in each half of a split row.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RowSources {
    /// Those of the whole row, if it isn't split.
    pub left: LineSources,
    pub right: LineSources,
}

/// The numbers of the line of a hunk a row displays, in each version of the file it is in. Both
/// are `None` for the rows that display no line of a hunk.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RowLineNumbers {
    pub before: Option<NonMaxU32>,
    pub after: Option<NonMaxU32>,
}

impl RowLineNumbers {
    /// The numbers `before` and `after`, those too large for a `u32` being dropped.
    fn new(before: Option<usize>, after: Option<usize>) -> Self {
        let number = |number: Option<usize>| {
            number
                .and_then(|number| u32::try_from(number).ok())
                .and_then(NonMaxU32::new)
        };
        Self {
            before: number(before),
            after: number(after),
        }
    }

    /// Whether the row displays a line of a hunk.
    pub fn is_some(self) -> bool {
        self.before.is_some() || self.after.is_some()
    }
}

impl Row {
    /// Position of the first character displayed by `half` of the row, if any.
    pub fn offset(&self, half: Half) -> Option<usize> {
        match (self.anchor_offset, half) {
            (AnchorOffset::Whole(offset), Half::Whole) => Some(offset),
            (AnchorOffset::Split { left, .. }, Half::Left) => left,
            (AnchorOffset::Split { right, .. }, Half::Right) => right,
            _ => None,
        }
    }

    /// The first character displayed on the row: the one of the right half of a split row if it
    /// displays text, otherwise the one of the left half.
    pub fn anchor(&self) -> Anchor {
        let (half, offset) = match self.anchor_offset {
            AnchorOffset::Whole(offset) => (Half::Whole, offset),
            AnchorOffset::Split { right: Some(offset), .. } => (Half::Right, offset),
            AnchorOffset::Split { left, .. } => (Half::Left, left.unwrap_or(0)),
        };
        Anchor {
            revision_index: self.revision_index,
            line_index: self.line_index,
            half,
            offset,
        }
    }
}

/// The rows of all the displayed revisions, stored by revision. The rows of a revision may not be
/// built yet: it then has no rows. A built revision has rows unless it is hidden.
#[derive(Debug, Clone, Default)]
pub struct DisplayedRows {
    /// By revision, its rows.
    revisions: Vec<Vec<Row>>,
    /// By revision, whether its rows are built.
    built: Vec<bool>,
    /// By revision, the index of its first row among all the rows, then the number of rows.
    starts: Vec<usize>,
    /// By revision, a number its rows never had before (see [`Self::version()`]).
    versions: Vec<u64>,
}

impl PartialEq for DisplayedRows {
    /// The same rows, whatever their versions.
    fn eq(&self, other: &Self) -> bool {
        (&self.revisions, &self.built, &self.starts)
            == (&other.revisions, &other.built, &other.starts)
    }
}

/// The next version of rows (see [`DisplayedRows::version()`]).
static NEXT_ROWS_VERSION: AtomicU64 = AtomicU64::new(0);

/// A version of rows that no rows had before.
fn new_rows_version() -> u64 {
    NEXT_ROWS_VERSION.fetch_add(1, Ordering::Relaxed)
}

impl DisplayedRows {
    /// The rows whose rows of the revision `revision_index` are `revisions_rows[revision_index]`,
    /// a revision without rows being not built.
    pub fn new(revisions_rows: Vec<Vec<Row>>) -> Self {
        let starts = iter::once(0)
            .chain(revisions_rows.iter().scan(0, |start, rows| {
                *start += rows.len();
                Some(*start)
            }))
            .collect();
        let built = revisions_rows.iter().map(|rows| !rows.is_empty()).collect();
        let versions = revisions_rows.iter().map(|_| new_rows_version()).collect();
        Self {
            revisions: revisions_rows,
            built,
            starts,
            versions,
        }
    }

    /// The version of the rows of the revision `revision_index`: it changes each time they are
    /// set, in any [`DisplayedRows`].
    pub fn version(&self, revision_index: usize) -> u64 {
        self.versions[revision_index]
    }

    /// The rows of `revisions_count` revisions, none of them built.
    pub fn unbuilt(revisions_count: usize) -> Self {
        Self::new(vec![Vec::new(); revisions_count])
    }

    /// The rows `rows`, sorted by revision, of the first revisions.
    pub fn from_rows(rows: Vec<Row>) -> Self {
        let mut revisions_rows: Vec<Vec<Row>> = Vec::new();
        for row in rows {
            if revisions_rows.len() <= row.revision_index {
                revisions_rows.resize_with(row.revision_index + 1, Vec::new);
            }
            revisions_rows[row.revision_index].push(row);
        }
        Self::new(revisions_rows)
    }

    /// Number of rows.
    pub fn len(&self) -> usize {
        self.starts.last().copied().unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Number of revisions, whether their rows are built or not.
    pub fn revisions_count(&self) -> usize {
        self.revisions.len()
    }

    pub fn is_built(&self, revision_index: usize) -> bool {
        self.built.get(revision_index).copied().unwrap_or(false)
    }

    pub fn all_built(&self) -> bool {
        self.built.iter().all(|&built| built)
    }

    /// The largest range of revisions whose rows are built that contains the revision
    /// `revision_index`: their rows follow each other without missing revision. Empty if it is
    /// not built.
    pub fn built_block(&self, revision_index: usize) -> Range<usize> {
        if !self.is_built(revision_index) {
            return revision_index..revision_index;
        }
        let start = self.built[..revision_index]
            .iter()
            .rposition(|&built| !built)
            .map_or(0, |unbuilt_index| unbuilt_index + 1);
        let end = self.built[revision_index..]
            .iter()
            .position(|&built| !built)
            .map_or(self.built.len(), |len| revision_index + len);
        start..end
    }

    /// Index of the first row of the revision `revision_index`, or of the row its rows are
    /// inserted before if it has none. The number of rows if `revision_index` is the number of
    /// revisions.
    pub fn revision_start(&self, revision_index: usize) -> usize {
        self.starts[revision_index]
    }

    /// The revision of the row `row_index`, and the index of the row among those of its revision,
    /// if there is such a row.
    fn locate(&self, row_index: usize) -> Option<(usize, usize)> {
        if row_index >= self.len() {
            return None;
        }
        let revision_index = self.starts.partition_point(|&start| start <= row_index) - 1;
        Some((revision_index, row_index - self.starts[revision_index]))
    }

    /// The row `row_index`, if any.
    pub fn get(&self, row_index: usize) -> Option<&Row> {
        let (revision_index, index) = self.locate(row_index)?;
        Some(&self.revisions[revision_index][index])
    }

    pub fn last(&self) -> Option<&Row> {
        self.revisions.iter().rev().find_map(|rows| rows.last())
    }

    /// The rows `range` (cropped to the rows), in order.
    pub fn range(&self, range: Range<usize>) -> impl DoubleEndedIterator<Item = &Row> {
        let range = range.start.min(self.len())..range.end.min(self.len());
        let first_revision_index = self.locate(range.start).map_or(0, |(index, _)| index);
        let end_revision_index = range
            .end
            .checked_sub(1)
            .and_then(|last| self.locate(last))
            .map_or(0, |(index, _)| index + 1);
        let revision_indexes = if range.is_empty() {
            0..0
        } else {
            first_revision_index..end_revision_index
        };
        revision_indexes.flat_map(move |revision_index| {
            let start = self.starts[revision_index];
            let rows = &self.revisions[revision_index];
            let crop = |row_index: usize| row_index.clamp(start, start + rows.len()) - start;
            &rows[crop(range.start)..crop(range.end)]
        })
    }

    /// All the rows, in order.
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &Row> {
        self.revisions.iter().flatten()
    }

    /// The rows of the revision `revision_index`, if it is displayed.
    pub fn revision_rows(&self, revision_index: usize) -> &[Row] {
        self.revisions
            .get(revision_index)
            .map_or(&[], Vec::as_slice)
    }

    /// Index of the first row of the revision `revision_index`, if it has rows.
    pub fn first_row_index(&self, revision_index: usize) -> Option<usize> {
        if self.revision_rows(revision_index).is_empty() {
            None
        } else {
            Some(self.starts[revision_index])
        }
    }

    /// Replace the rows of the revision `revision_index` by `rows` (which builds them if they are
    /// not built yet), if it is displayed.
    pub fn replace_revision_rows(&mut self, revision_index: usize, rows: Vec<Row>) {
        self.set_revision_rows(revision_index, rows, /* built */ true);
    }

    /// Remove the rows of the revision `revision_index`, which is no longer built, if it is
    /// displayed.
    pub fn unbuild(&mut self, revision_index: usize) {
        self.set_revision_rows(revision_index, Vec::new(), /* built */ false);
    }

    /// Replace the rows of the revision `revision_index` by `rows`, built or not as `built` says, if
    /// it is displayed.
    fn set_revision_rows(&mut self, revision_index: usize, rows: Vec<Row>, built: bool) {
        let Some(revision_rows) = self.revisions.get_mut(revision_index) else {
            return;
        };
        let old_len = revision_rows.len();
        let new_len = rows.len();
        *revision_rows = rows;
        self.built[revision_index] = built;
        self.versions[revision_index] = new_rows_version();
        if new_len != old_len {
            for start in &mut self.starts[revision_index + 1..] {
                *start = *start + new_len - old_len;
            }
        }
    }
}

impl<'a> IntoIterator for &'a DisplayedRows {
    type Item = &'a Row;
    type IntoIter = iter::Flatten<slice::Iter<'a, Vec<Row>>>;

    fn into_iter(self) -> Self::IntoIter {
        self.revisions.iter().flatten()
    }
}

impl ops::Index<usize> for DisplayedRows {
    type Output = Row;

    fn index(&self, row_index: usize) -> &Row {
        self.get(row_index).expect("the row exists")
    }
}

impl Content {
    /// Render the content on the first line of `area`, cropping it if too wide. If it is split,
    /// its left half is `left_width` columns wide.
    fn render(&self, area: Rect, left_width: u16, buf: &mut Buffer) {
        match self {
            Content::Text(line) => {
                set_line(buf, area.x, area.y, line, area.width);
                if area.width > 0 {
                    mark_left_to_right(buf, area.x, area.y);
                }
            }
            Content::Rule(style) => {
                let area = area.intersection(buf.area);
                for x in area.left()..area.right() {
                    buf[(x, area.y)].set_symbol("─").set_style(*style);
                }
            }
            Content::Split { left, right } => {
                let left_width = left_width.min(area.width);
                set_line(buf, area.x, area.y, left, left_width);
                set_line(
                    buf,
                    area.x + left_width,
                    area.y,
                    right,
                    area.width - left_width,
                );
                if left_width > 0 {
                    mark_left_to_right(buf, area.x, area.y);
                    mark_left_to_right(buf, area.x + left_width - 1, area.y);
                }
            }
        }
    }
}

/// Render `line` at `x`, `y`, cropped to `width` columns. The columns after its end (up to `width`)
/// have the background of the style of `line`, if any.
///
/// Like [`Buffer::set_line()`], but the printable ASCII characters are written one per cell, without
/// the grapheme segmentation.
fn set_line(buf: &mut Buffer, x: u16, y: u16, line: &Line, width: u16) {
    let right = (x + width).min(buf.area.right());
    let mut end = x;
    let is_printable_ascii = |byte: u8| (b' '..=b'~').contains(&byte);
    for span in line {
        let style = line.style.patch(span.style);
        let mut rest = span.content.as_ref();
        while !rest.is_empty() && end < right {
            // The last printable ASCII character before another character may start a grapheme
            // cluster with it (like `e` and a combining accent): it is left to the segmentation.
            let ascii_len = match rest.bytes().position(|byte| !is_printable_ascii(byte)) {
                None => rest.len(),
                Some(len) => len.saturating_sub(1),
            };
            for &byte in rest.as_bytes()[..ascii_len]
                .iter()
                .take(usize::from(right - end))
            {
                buf[(end, y)].set_char(char::from(byte)).set_style(style);
                end += 1;
            }
            rest = &rest[ascii_len..];
            if rest.is_empty() || end >= right {
                break;
            }
            // The segmented part ends between two printable ASCII characters, which are always
            // in different grapheme clusters (a character before them may be in the cluster of
            // the first one, like a prepended concatenation mark).
            let segmented_len = rest
                .as_bytes()
                .windows(2)
                .position(|pair| is_printable_ascii(pair[0]) && is_printable_ascii(pair[1]))
                .map_or(rest.len(), |position| position + 1);
            (end, _) = buf.set_stringn(
                end,
                y,
                &rest[..segmented_len],
                usize::from(right - end),
                style,
            );
            rest = &rest[segmented_len..];
        }
    }
    if let Some(background) = line.style.bg {
        let rest = Rect::new(end, y, (x + width).saturating_sub(end), /* height */ 1);
        buf.set_style(rest.intersection(buf.area), Style::new().bg(background));
    }
}

/// Index of the row of `rows` displaying `anchor`.
///
/// If the line of `anchor` is not displayed anymore (like the lines of a hunk replaced by an
/// error message), the first row of the next displayed line.
pub fn find(rows: &DisplayedRows, anchor: Anchor) -> usize {
    let line = (anchor.revision_index, anchor.line_index);
    let first_row_index = rows.first_row_index(anchor.revision_index).unwrap_or(0);
    let revision_rows = rows.revision_rows(anchor.revision_index);
    revision_rows
        .iter()
        .rposition(|row| {
            row.line_index == anchor.line_index
                && row
                    .offset(anchor.half)
                    .is_some_and(|offset| offset <= anchor.offset)
        })
        .map(|index| first_row_index + index)
        .or_else(|| {
            rows.iter()
                .position(|row| (row.revision_index, row.line_index) >= line)
        })
        .unwrap_or(rows.len().saturating_sub(1))
}

/// A part of a line, displayed with `style`.
#[derive(Debug, Clone)]
struct Part {
    text: String,
    style: Style,
    /// The style the replacements of its invisible characters are displayed with, patched with the
    /// style of their kind.
    replacements: Style,
    kind: SegmentKind,
}

impl Part {
    /// A part of the displayed data, like a field of the commit.
    fn content(text: &str, style: Style) -> Self {
        Self {
            text: text.to_string(),
            style,
            replacements: style,
            kind: SegmentKind::Data,
        }
    }

    /// Markup (see [`SegmentKind::Markup`]): separators, labels and messages.
    fn markup(text: &str, style: Style) -> Self {
        Self {
            text: text.to_string(),
            style,
            replacements: style,
            kind: SegmentKind::Markup,
        }
    }

    /// A folder or a file name of a path.
    fn path_component(text: &str, style: Style) -> Self {
        Self {
            text: text.to_string(),
            style,
            replacements: style,
            kind: SegmentKind::PathComponent,
        }
    }
}

/// The style of a piece of `kind`.
fn kind_style(kind: Kind, theme: &Theme) -> Style {
    match kind {
        Kind::Text => Style::new(),
        Kind::DimmedWhitespace => theme.dimmed_whitespace,
        Kind::HighlightedWhitespace => theme.highlighted_whitespace,
        Kind::Replacement => theme.invisible,
    }
}

/// A row displaying a part of a line.
struct WrappedRow {
    /// Position of its first character in the line, in bytes.
    start: usize,
    columns_count: usize,
    spans: Vec<Span<'static>>,
    /// By span, the position of the text it displays in the line, in bytes (see
    /// [`wrap::TextRow::sources`]).
    sources: Vec<Range<usize>>,
}

/// The rows displaying the line made of `parts` (the concatenation of their texts) on rows of
/// `width` columns. Its invisible characters are replaced, the style of each replacement being the
/// one of the replacements of its part, patched with the style of its kind.
///
/// The line is broken at `breaks`. A carriage return ending a part is replaced if `final_cr` is
/// [`FinalCr::Shown`], and hidden otherwise.
fn wrapped(
    parts: &[Part],
    breaks: Breaks,
    final_cr: FinalCr,
    width: usize,
    theme: &Theme,
) -> Result<Vec<WrappedRow>, TooNarrow> {
    let segments: Vec<_> = parts
        .iter()
        .map(|part| Segment { text: &part.text, kind: part.kind })
        .collect();
    let rows = wrap::wrap(&segments, breaks, final_cr, width)?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let spans = row
                .pieces
                .into_iter()
                .map(|(segment, piece)| {
                    let part = &parts[segment];
                    let style = match piece.kind {
                        Kind::Text => part.style,
                        _ => part.replacements.patch(kind_style(piece.kind, theme)),
                    };
                    Span::styled(piece.text, style)
                })
                .collect();
            WrappedRow {
                start: row.start_byte,
                columns_count: row.columns_count,
                spans,
                sources: row.sources,
            }
        })
        .collect())
}

/// Put `LEFT_TO_RIGHT_MARK` after the character displayed at `x`, `y`, if it is in `buf`.
///
/// Terminals attach a zero-width character to the cell before the cursor, and the cursor jumps
/// over the cells that are not modified. So the mark is appended to the symbol of the cell of the
/// character, which is then always written right before it.
fn mark_left_to_right(buf: &mut Buffer, x: u16, y: u16) {
    // The cells covered by a wide character are never written, its own cell is the one before.
    let covered = x > buf.area.x
        && buf
            .cell((x - 1, y))
            .is_some_and(|cell| cell.symbol().width() > 1);
    let x = if covered { x - 1 } else { x };
    if let Some(cell) = buf.cell_mut((x, y)) {
        // Without allocation: the symbol and the mark fit in a `CompactString`.
        let symbol = format_compact!("{}{LEFT_TO_RIGHT_MARK}", cell.symbol());
        cell.set_symbol(&symbol);
    }
}

fn single_decoration_parts(decoration: &Decoration, theme: &Theme) -> Vec<Part> {
    match decoration {
        Decoration::Head(None) => vec![Part::markup("HEAD", theme.head)],
        Decoration::Head(Some(branch)) => vec![
            Part::markup("HEAD", theme.head),
            Part::markup(" -> ", theme.decoration_punctuation),
            Part::content(branch, theme.local_branch),
        ],
        Decoration::LocalBranch(branch) => vec![Part::content(branch, theme.local_branch)],
        Decoration::RemoteBranch(branch) => vec![Part::content(branch, theme.remote_branch)],
        Decoration::Tag(tag) => vec![
            Part::markup("tag: ", theme.tag),
            Part::content(tag, theme.tag),
        ],
    }
}

/// ` ($decorations)`, or nothing if there are no decorations.
fn decoration_parts(decorations: &[Decoration], theme: &Theme) -> Vec<Part> {
    if decorations.is_empty() {
        return Vec::new();
    }
    let decorations = decorations.iter().enumerate().flat_map(|(i, decoration)| {
        let separator = if i > 0 {
            Some(Part::markup(", ", theme.decoration_punctuation))
        } else {
            None
        };
        separator
            .into_iter()
            .chain(single_decoration_parts(decoration, theme))
    });
    iter::once(Part::markup(" (", theme.decoration_punctuation))
        .chain(decorations)
        .chain(iter::once(Part::markup(")", theme.decoration_punctuation)))
        .collect()
}

/// What the index is for, displayed after `index for `: the branch of the next commit, or the
/// command making it during a rebase. `None` if HEAD is detached.
fn next_commit_target(next_commit: &NextCommit, theme: &Theme) -> Option<Part> {
    match next_commit {
        NextCommit::Branch(branch) => {
            Some(Part::content(&branch.shorten().to_str_lossy(), theme.hash))
        }
        NextCommit::DetachedHead => None,
        NextCommit::RebaseContinue => Some(Part::markup("git rebase --continue", theme.hash)),
    }
}

/// `$hash $commit_subject $author $date ($tags, $branches)`, after `$action ` for a commit of the
/// todo list of the rebase in progress, but a `pick`, which looks like the other commits.
///
/// The trailing whitespace of each field is the one ending the field.
fn header_parts(commit: &Commit, theme: &Theme, dates: &DateDisplay) -> Vec<Part> {
    let date = dates.display(commit.date);
    let space = || Part::markup(" ", Style::new());
    let action = commit
        .todo_action
        .iter()
        .filter(|action| !rebase::is_pick(action))
        .flat_map(|action| [Part::content(action, theme.hash), space()]);
    action
        .chain([
            Part::content(&commit.short_hash().to_string(), theme.hash),
            space(),
            Part::content(&commit.subject, Style::new()),
            space(),
            Part::content(&commit.author, theme.author),
            space(),
            Part::content(&date, theme.date),
        ])
        .chain(decoration_parts(&commit.decorations, theme))
        .collect()
}

/// The line number column of a diff row: `│ $line$closing_border`, with `$line` displayed with its
/// style, or `│     $closing_border` without `number`.
fn number_column(
    number: Option<(String, Style)>,
    closing_border: &'static str,
    width: usize,
    theme: &Theme,
) -> [Span<'static>; 3] {
    let number = match number {
        Some((number, style)) => Span::styled(format!("{number:>width$}"), style),
        None => Span::styled(&NO_LINE_NUMBER[..width], theme.line_number),
    };
    [
        Span::styled("│ ", theme.line_number),
        number,
        Span::styled(closing_border, theme.line_number),
    ]
}

/// What a row of a half of a split row displays, for its marker (see [`LineMarkers`]).
#[derive(Debug, Clone, Copy)]
enum HalfRowKind {
    /// A line that is not moved.
    Line(LineKind),
    Moved,
    /// A copy of a line matched with the moved line of the other half.
    Copy,
    /// The path of the file of the copies below.
    Path,
}

/// The end of the line number column of the rows of `kind`: the border followed by their marker,
/// in a single span to keep the rows small.
fn closing_border(kind: HalfRowKind, theme: &Theme) -> &'static str {
    match (theme.line_markers, kind) {
        (LineMarkers::Signs, HalfRowKind::Line(LineKind::Removed)) => " │-",
        (LineMarkers::Signs, HalfRowKind::Line(LineKind::Added)) => " │+",
        (LineMarkers::Signs, HalfRowKind::Moved) => " │>",
        (LineMarkers::Signs, HalfRowKind::Copy) => " │<",
        (LineMarkers::Signs, HalfRowKind::Path) => " │!",
        (LineMarkers::Blank, _) | (LineMarkers::Signs, HalfRowKind::Line(LineKind::Unchanged)) => {
            BLANK_CLOSING_BORDER
        }
    }
}

/// A half of a row displaying only the line number column, without number.
fn filler(number_width: usize, theme: &Theme) -> Line<'static> {
    Line::from_iter(number_column(
        None,
        BLANK_CLOSING_BORDER,
        number_width,
        theme,
    ))
}

/// The style of the text area of a line of `kind`: a background if it is modified.
fn line_style(kind: LineKind, theme: &Theme) -> Style {
    match kind {
        LineKind::Unchanged => Style::new(),
        LineKind::Removed => theme.removed_line,
        LineKind::Added => theme.added_line,
    }
}

/// The style patching the changed words of a line of `kind`.
fn word_style(kind: LineKind, theme: &Theme) -> Style {
    match kind {
        LineKind::Unchanged => Style::new(),
        LineKind::Removed => theme.removed_word,
        LineKind::Added => theme.added_word,
    }
}

/// The kind of the line of `hunk` that is the last one of a version of the file not ending with a
/// newline, while the other version does (see [`Hunk::has_newline_mismatch()`]), if any.
fn missing_newline_kind(hunk: &Hunk) -> Option<LineKind> {
    (0..hunk.lines.len())
        .find(|&index| hunk.has_newline_mismatch(index))
        .map(|index| hunk.lines[index].kind)
}

/// Number of digits needed to display all the line numbers of `hunk`.
fn line_number_width(hunk: &Hunk) -> usize {
    let largest = hunk
        .line_numbers()
        .into_iter()
        .flat_map(|numbers| numbers.before.into_iter().chain(numbers.after))
        .max()
        .unwrap_or(0);
    largest.to_string().len()
}

/// The style of the number of a line of `kind`.
fn line_number_style(kind: LineKind, theme: &Theme) -> Style {
    match kind {
        LineKind::Unchanged => theme.unchanged_line_number,
        LineKind::Removed => theme.removed_line_number,
        LineKind::Added => theme.added_line_number,
    }
}

/// The rows displaying the line made of `parts` in a half of a split row, `width` columns wide,
/// with the position of their first character and what text of the line their spans display. The
/// line number column is `number_width` wide, and displays `number` (with its style) on the first
/// row, then `closing_border` on each row.
///
/// The text area (up to the end of the half) has the style `background`.
///
/// A carriage return ending the line is replaced if `final_cr` is [`FinalCr::Shown`], and hidden
/// otherwise.
#[allow(clippy::too_many_arguments)]
fn half_rows(
    parts: &[Part],
    number: Option<(String, Style)>,
    closing_border: &'static str,
    background: Style,
    number_width: usize,
    width: usize,
    final_cr: FinalCr,
    theme: &Theme,
) -> Result<Vec<(usize, Line<'static>, LineSources)>, TooNarrow> {
    let text_width = text_width(width, number_width);
    let rows = wrapped(parts, Breaks::Words, final_cr, text_width, theme)?;
    let last = rows.len() - 1;
    let mut number = number;
    Ok(rows
        .into_iter()
        .enumerate()
        .map(|(i, row)| {
            let number = number.take();
            let marker = if i < last {
                vec![
                    Span::raw(" ".repeat(text_width.saturating_sub(row.columns_count))),
                    Span::styled(WRAP_MARKER, theme.marker),
                ]
            } else {
                Vec::new()
            };
            let number_column = number_column(number, closing_border, number_width, theme);
            let sources = LineSources {
                first_span_index: number_column.len(),
                ranges: row.sources,
            };
            let spans: Vec<_> = number_column
                .into_iter()
                .chain(row.spans)
                .chain(marker)
                .collect();
            (row.start, Line::from(spans).style(background), sources)
        })
        .collect())
}

/// The parts of the line `text` of a diff, with the style `background`, its `emphasized` byte
/// ranges (sorted, not overlapping) patched with `emphasis`, and the foreground color of its
/// `syntax_colors` byte ranges (sorted, not overlapping), even when emphasized. The replacements
/// of the invisible characters of an emphasized range only take the background of `emphasis`, and
/// never a syntax color.
fn emphasized_parts(
    text: &str,
    emphasized: &[Range<usize>],
    syntax_colors: &[(Range<usize>, Color)],
    background: Style,
    emphasis: Style,
) -> Vec<Part> {
    let emphasized_style = background.patch(emphasis);
    let emphasized_replacements = match emphasis.bg {
        Some(bg) => background.bg(bg),
        None => background,
    };
    let mut boundaries: Vec<_> = iter::once(0)
        .chain(emphasized.iter().flat_map(|range| [range.start, range.end]))
        .chain(
            syntax_colors
                .iter()
                .flat_map(|(range, _)| [range.start, range.end]),
        )
        .chain(iter::once(text.len()))
        .filter(|&boundary| boundary <= text.len())
        .collect();
    boundaries.sort_unstable();
    boundaries.dedup();
    let mut parts: Vec<_> = boundaries
        .windows(2)
        .map(|bounds| {
            let start = bounds[0];
            let (style, replacements) = if emphasized.iter().any(|range| range.contains(&start)) {
                (emphasized_style, emphasized_replacements)
            } else {
                (background, background)
            };
            let style = match syntax_colors
                .iter()
                .find(|(range, _)| range.contains(&start))
            {
                Some((_, color)) => style.fg(*color),
                None => style,
            };
            Part {
                text: text[start..bounds[1]].to_string(),
                style,
                replacements,
                kind: SegmentKind::DataContinued,
            }
        })
        .collect();
    match parts.last_mut() {
        Some(last) => last.kind = SegmentKind::Data,
        None => parts.push(Part::content(text, background)),
    }
    parts
}

/// The byte range a removed or added line `text` displayed alone emphasizes: all of it but its
/// indentation, the whole line if it is only whitespace (which is all trailing).
fn alone_line_range(text: &str) -> Range<usize> {
    let indentation_len = text.len() - text.trim_start().len();
    if indentation_len == text.len() {
        0..text.len()
    } else {
        indentation_len..text.len()
    }
}

/// `ranges` sorted, the overlapping and the consecutive ones merged.
fn merged(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    ranges.sort_unstable_by_key(|range| range.start);
    ranges
        .into_iter()
        .fold(Vec::new(), |mut merged: Vec<Range<usize>>, range| {
            match merged.last_mut() {
                Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
                _ => merged.push(range),
            }
            merged
        })
}

/// The emphasized byte ranges of each line of `hunk`, displayed as `pairs` says: the changed words
/// of the lines of paired units (see [`pairing::changed_ranges_by_line()`]), and those of the
/// other modified lines (see [`alone_line_range()`]). A moved line is emphasized from its matches
/// instead (see [`HunkMoves::emphasis()`]).
fn hunk_emphasis(hunk: &Hunk, pairs: &[Pair]) -> Vec<Vec<Range<usize>>> {
    pairing::changed_ranges_by_line(hunk, pairs)
        .into_iter()
        .zip(&hunk.lines)
        .map(|(changed_ranges, line)| match changed_ranges {
            Some(changed_ranges) => changed_ranges,
            None if line.kind == LineKind::Unchanged => Vec::new(),
            None => {
                let range = alone_line_range(&line.text);
                if range.is_empty() {
                    Vec::new()
                } else {
                    vec![range]
                }
            }
        })
        .collect()
}

/// The rows displaying `MISSING_NEWLINE` in a half of a split row, `width` columns wide, with the
/// position of their first character. The line number column is `number_width` wide.
fn missing_newline_rows(
    number_width: usize,
    width: usize,
    theme: &Theme,
) -> Result<Vec<(usize, Line<'static>, LineSources)>, TooNarrow> {
    let message = Part::markup(MISSING_NEWLINE, theme.error);
    let rows = wrapped(
        &[message],
        Breaks::Words,
        FinalCr::Shown,
        text_width(width, number_width),
        theme,
    )?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let spans: Vec<_> = number_column(None, BLANK_CLOSING_BORDER, number_width, theme)
                .into_iter()
                .chain(row.spans)
                .collect();
            (row.start, Line::from(spans), LineSources::default())
        })
        .collect())
}

/// Width of the text area of a half of a split row, `width` columns wide, whose line number column
/// is `number_width` wide.
fn text_width(width: usize, number_width: usize) -> usize {
    width.saturating_sub(number_width + HALF_FRAME_WIDTH)
}

/// Whether the diff of `commit` is displayed: like `git log -p`, merge commits have none, and
/// neither have the commits of the `reword` entries of the todo list.
fn has_displayed_diff(commit: &Commit) -> bool {
    !commit.is_merge() && !commit.todo_action.as_deref().is_some_and(rebase::is_reword)
}

/// The files whose diff is displayed for `revision`.
pub fn displayed_files(revision: &Revision) -> &[FileDiff] {
    match revision {
        Revision::Commit(commit) if !has_displayed_diff(commit) => &[],
        Revision::Commit(commit) => &commit.files,
        Revision::Index(index) => &index.files,
        Revision::WorkingDirectory(working_directory) => &working_directory.files,
        Revision::TodoEntry(_) => &[],
    }
}

/// The files whose diff is displayed for `revision` (see [`displayed_files()`]), to modify.
pub fn displayed_files_mut(revision: &mut Revision) -> &mut [FileDiff] {
    match revision {
        Revision::Commit(commit) if !has_displayed_diff(commit) => &mut [],
        Revision::Commit(commit) => &mut commit.files,
        Revision::Index(index) => &mut index.files,
        Revision::WorkingDirectory(working_directory) => &mut working_directory.files,
        Revision::TodoEntry(_) => &mut [],
    }
}

/// How the carriage returns ending the lines of `file` are displayed.
fn final_cr(file: &FileDiff) -> FinalCr {
    if file.has_inconsistent_line_endings() {
        FinalCr::Shown
    } else {
        FinalCr::Hidden
    }
}

/// `$file`, with a label if the file is not only modified (like `delta`), and a suffix if it has
/// no hunks because of its content.
fn file_parts(file: &FileDiff, theme: &Theme) -> Vec<Part> {
    file_label(file, theme)
        .into_iter()
        .chain(path_parts(file, theme))
        .chain(file_suffixes(file, theme).into_iter().next())
        .collect()
}

/// The label displayed before the path of `file` if it is not only modified.
fn file_label(file: &FileDiff, theme: &Theme) -> Option<Part> {
    let label = match file.change {
        FileChange::Modified => None,
        FileChange::Added => Some("added: "),
        FileChange::Deleted => Some("removed: "),
        FileChange::Renamed { .. } => Some("renamed: "),
    };
    label.map(|label| Part::markup(label, theme.file))
}

/// The path of `file`, preceded by its old path if it is renamed.
fn path_parts(file: &FileDiff, theme: &Theme) -> Vec<Part> {
    // Invalid UTF-8 is replaced by `�`.
    let path = file.path.to_str_lossy();
    match &file.change {
        FileChange::Renamed { from } => renamed_path_parts(&from.to_str_lossy(), &path, theme),
        _ => path_component_parts(&path, theme.file),
    }
}

/// The old path `from` of a renamed file, an arrow, then its new path `path`.
fn renamed_path_parts(from: &str, path: &str, theme: &Theme) -> Vec<Part> {
    path_component_parts(from, theme.file)
        .into_iter()
        .chain(iter::once(Part::markup(" ⟶ ", theme.file)))
        .chain(path_component_parts(path, theme.file))
        .collect()
}

/// The suffix displayed after the path of `file` if it has no hunks because of its content, then
/// its shorter versions, displayed in the sticky file name when the longer ones don't fit.
fn file_suffixes(file: &FileDiff, theme: &Theme) -> Vec<Part> {
    let (suffixes, style): (&[&str], _) = match file.content {
        FileContentType::Text => (&[], theme.file),
        FileContentType::Binary => (&[" (binary file)", " (binary)"], theme.file),
        FileContentType::InvalidUtf8 => (
            &[" (invalid utf-8 content)", " (invalid utf-8)", " (invalid)"],
            theme.error,
        ),
        FileContentType::Unmerged => (&[" (unmerged path)", " (unmerged)"], theme.file),
    };
    suffixes
        .iter()
        .map(|suffix| Part::markup(suffix, style))
        .collect()
}

/// Minimal number of grapheme clusters kept from the stem of a shortened file name, then from the
/// whole file name, before its folders are hidden.
const MIN_KEPT_FILE_NAME_GRAPHEMES_COUNT: usize = 8;

/// Maximal length of a dot-separated part of a file name belonging to its extension without being
/// its last part (like `tar` in `.tar.gz`).
const MAX_INNER_EXTENSION_LEN: usize = 4;

/// Return whether `part`, a dot-separated part of a file name, can belong to its extension without
/// being its last part: 1 to [`MAX_INNER_EXTENSION_LEN`] ASCII alphanumerics starting with a
/// letter.
fn looks_like_an_extension(part: &str) -> bool {
    (1..=MAX_INNER_EXTENSION_LEN).contains(&part.len())
        && part.starts_with(|c: char| c.is_ascii_alphabetic())
        && part.chars().all(|c| c.is_ascii_alphanumeric())
}

/// Return the index, in the file name `name`, of the dot starting its extension: its last
/// dot-separated part and the parts before it that look like an extension (`.tar.gz`,
/// `.spec.ts`). `None` if `name` has no dot except a leading one.
fn extension_dot_index(name: &str) -> Option<usize> {
    let mut dot_indexes = name
        .rmatch_indices('.')
        .map(|(index, _)| index)
        .filter(|index| *index > 0);
    let last_dot_index = dot_indexes.next()?;
    let mut part_end = last_dot_index;
    let first_dot_index = dot_indexes
        .take_while(|dot_index| {
            let part = &name[dot_index + 1..part_end];
            part_end = *dot_index;
            looks_like_an_extension(part)
        })
        .last();
    Some(first_dot_index.unwrap_or(last_dot_index))
}

fn graphemes_count(text: &str) -> usize {
    text.graphemes(/* is_extended */ true).count()
}

/// Return the first `graphemes_count` grapheme clusters of `text`, or all of `text` if it has fewer.
fn graphemes_start(text: &str, graphemes_count: usize) -> &str {
    text.grapheme_indices(/* is_extended */ true)
        .nth(graphemes_count)
        .map_or(text, |(index, _)| &text[..index])
}

/// Return the shortened versions of `path`, each one narrower than the previous one, with the end
/// of a part replaced by `…`:
/// - the folders, down to `…/`,
/// - the stem of the file name, down to [`MIN_KEPT_FILE_NAME_GRAPHEMES_COUNT`] grapheme clusters,
/// - the extension, keeping its dot,
/// - the whole file name, down to [`MIN_KEPT_FILE_NAME_GRAPHEMES_COUNT`] grapheme clusters,
/// - the whole file name without `…/`, down to `…`.
fn shortened_paths(path: &str) -> Vec<String> {
    let (folder, name) = match path.rsplit_once('/') {
        Some((folder, name)) => (Some(folder), name),
        None => (None, path),
    };
    let folder_prefix = if folder.is_some() { "…/" } else { "" };
    let (stem, extension) = match extension_dot_index(name) {
        Some(index) => (&name[..index], Some(&name[index + 1..])),
        None => (name, None),
    };
    let dotted_extension = extension.map_or(String::new(), |extension| format!(".{extension}"));
    let stem_count = graphemes_count(stem);
    let name_count = graphemes_count(name);
    let min_kept_count = MIN_KEPT_FILE_NAME_GRAPHEMES_COUNT.min(name_count);
    let shortened = |text: &str, kept_count: usize| {
        if kept_count >= graphemes_count(text) {
            text.to_string()
        } else {
            format!("{}…", graphemes_start(text, kept_count))
        }
    };
    let kept_stem = shortened(stem, MIN_KEPT_FILE_NAME_GRAPHEMES_COUNT);
    let folders = folder.into_iter().flat_map(|folder| {
        (0..graphemes_count(folder))
            .rev()
            .map(move |kept_count| format!("{}…/{name}", graphemes_start(folder, kept_count)))
    });
    let stems = (MIN_KEPT_FILE_NAME_GRAPHEMES_COUNT..stem_count)
        .rev()
        .map(|kept_count| {
            format!(
                "{folder_prefix}{}{dotted_extension}",
                shortened(stem, kept_count)
            )
        });
    let kept_stem = &kept_stem;
    let extensions = extension.into_iter().flat_map(|extension| {
        (1..graphemes_count(extension))
            .rev()
            .map(move |kept_count| {
                format!(
                    "{folder_prefix}{kept_stem}.{}",
                    shortened(extension, kept_count)
                )
            })
    });
    let names = (min_kept_count..name_count)
        .rev()
        .map(|kept_count| format!("{folder_prefix}{}", shortened(name, kept_count)));
    let names_without_folder_prefix = (0..=name_count)
        .rev()
        .map(|kept_count| shortened(name, kept_count));
    let mut width = path.width();
    folders
        .chain(stems)
        .chain(extensions)
        .chain(names)
        .chain(names_without_folder_prefix)
        .filter(|candidate| {
            let is_narrower = candidate.width() < width;
            if is_narrower {
                width = candidate.width();
            }
            is_narrower
        })
        .collect()
}

/// Return the versions of the file name of `file`, from the full one to `…`, each one shorter than
/// the previous one: without its label, with its suffix shortened then hidden, with the old path
/// of a renamed file shortened then hidden, then with its path shortened.
fn file_name_candidates(file: &FileDiff, theme: &Theme) -> Vec<Vec<Part>> {
    let path_parts = path_parts(file, theme);
    let with_suffix = |suffix: Option<&Part>| -> Vec<Part> {
        path_parts.iter().cloned().chain(suffix.cloned()).collect()
    };
    let shortened_froms = match &file.change {
        FileChange::Renamed { from } => shortened_paths(&from.to_str_lossy()),
        _ => Vec::new(),
    };
    let path = file.path.to_str_lossy();
    let shortened_paths = shortened_paths(&path);
    let path_only = |path: &str| path_component_parts(path, theme.file);
    iter::once(file_parts(file, theme))
        .chain(
            file_suffixes(file, theme)
                .iter()
                .map(|suffix| with_suffix(Some(suffix))),
        )
        .chain(iter::once(with_suffix(None)))
        .chain(
            shortened_froms
                .iter()
                .map(|from| renamed_path_parts(from, &path, theme)),
        )
        .chain(iter::once(path_only(&path)))
        .chain(shortened_paths.iter().map(|path| path_only(path)))
        .collect()
}

/// Return the rows of the first version of the file name of `file` (see
/// [`file_name_candidates()`]) fitting in `rows_count` rows `width` columns wide, or no rows if
/// none fits.
fn sticky_file_name(
    file: &FileDiff,
    width: usize,
    rows_count: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    file_name_candidates(file, theme)
        .into_iter()
        .filter_map(|parts| wrapped(&parts, Breaks::Anywhere, FinalCr::Shown, width, theme).ok())
        .find(|rows| rows.len() <= rows_count)
        .map(|rows| rows.into_iter().map(|row| Line::from(row.spans)).collect())
        .unwrap_or_default()
}

/// The folders and the file name of `path`, each in its own part (with the `/` between them in
/// their own parts), so that the whitespace at both ends of each of them is highlighted.
fn path_component_parts(path: &str, style: Style) -> Vec<Part> {
    path.split('/')
        .enumerate()
        .flat_map(|(i, component)| {
            let separator = if i == 0 {
                None
            } else {
                Some(Part::content("/", style))
            };
            separator
                .into_iter()
                .chain(iter::once(Part::path_component(component, style)))
        })
        .collect()
}

/// The lines of the version of `file` before the change, without their newline (a carriage return
/// before it is kept).
fn before_lines(file: &FileDiff) -> Vec<&str> {
    file.texts.before.as_deref().map_or_else(Vec::new, |text| {
        text.split_inclusive('\n')
            .map(|line| line.strip_suffix('\n').unwrap_or(line))
            .collect()
    })
}

/// A run of lines of a displayed hunk (see [`folding::Segment`]), with what its rows are built
/// from.
enum HunkSegment<'b> {
    Hunk {
        hunk: &'b Hunk,
        pairs: Vec<Pair>,
        emphasis: Cow<'b, [Vec<Range<usize>>]>,
        moves: Option<HunkMoves<'b>>,
    },
    Context {
        before_numbers: Range<usize>,
        offset: isize,
    },
}

/// What is shown of a revision displayed alone, while nothing is folded (see
/// [`folding::default_folding()`]).
static ONLY_REVISION_FOLDING: RevisionFolding = RevisionFolding {
    hidden: false,
    separator_above: None,
    separator_below: Some(Separator::Plain),
    files: BTreeMap::new(),
};

/// Why the rows could not be built.
#[derive(Debug, PartialEq)]
pub enum RowsError {
    TooNarrow(TooNarrow),
    Cancelled,
}

impl From<TooNarrow> for RowsError {
    fn from(error: TooNarrow) -> Self {
        RowsError::TooNarrow(error)
    }
}

/// The rows being built.
struct Rows<'a> {
    rows: Vec<Row>,
    /// The number of lines added so far (a wrapped line is added as several rows, all with the same
    /// [`Row::line_index`]).
    lines_count: usize,
    /// Index of the revision being added, given to each row added.
    revision_index: usize,
    /// What is shown of the revision being added.
    folding: &'a RevisionFolding,
    /// Index of the file being added, given to each row added. `None` outside of files.
    file_index: Option<NonMaxU32>,
    width: u16,
    /// Width of the left half of the split rows.
    left_width: u16,
    theme: &'a Theme,
    dates: &'a DateDisplay,
    /// Set to stop building the rows.
    cancellation: &'a AtomicBool,
    /// The pairs computed by the previous wraps, if they are kept.
    pairs_cache: Option<&'a PairsCache>,
    /// The files of the revision being added.
    files: &'a [FileDiff],
    /// The pairs and the moved lines of the revision being added, if they are kept in
    /// [`Self::pairs_cache`].
    layout: Option<&'a RevisionLayout>,
    /// The syntax of the revisions, if it is computed.
    syntax: Option<&'a RevisionsSyntax>,
    /// The syntax of [`Self::files`], if it is computed.
    revision_syntax: Option<Arc<RevisionSyntax>>,
    /// The moved lines of [`Self::files`], once they are known.
    moves: Option<Arc<RevisionMoves>>,
    /// The searched lines added so far, when only them are built (see [`revision_texts()`]): no
    /// row is built then.
    texts: Option<Vec<SearchedRun>>,
}

impl<'a> Rows<'a> {
    fn new(
        width: u16,
        left_width: u16,
        theme: &'a Theme,
        dates: &'a DateDisplay,
        cancellation: &'a AtomicBool,
    ) -> Self {
        Self {
            rows: Vec::new(),
            lines_count: 0,
            revision_index: 0,
            folding: &ONLY_REVISION_FOLDING,
            file_index: None,
            width,
            left_width,
            theme,
            dates,
            cancellation,
            pairs_cache: None,
            files: &[],
            layout: None,
            syntax: None,
            revision_syntax: None,
            moves: None,
            texts: None,
        }
    }

    /// Add a line made of a single row.
    fn single(&mut self, content: Content) {
        if self.texts.is_some() {
            self.lines_count += 1;
            return;
        }
        self.rows.push(Row {
            content,
            line_index: self.lines_count,
            anchor_offset: AnchorOffset::Whole(0),
            revision_index: self.revision_index,
            file_index: self.file_index,
            line_numbers: RowLineNumbers::default(),
            sources: RowSources::default(),
        });
        self.lines_count += 1;
    }

    fn blank(&mut self) {
        self.single(Content::Text(Line::default()));
    }

    fn rule(&mut self, style: Style) {
        self.single(Content::Rule(style));
    }

    /// Add a line made of `parts`, using the whole width, broken at `breaks`. A carriage return
    /// ending a part is replaced. It is searched alone unless it is only markup.
    fn text(&mut self, parts: &[Part], breaks: Breaks) -> Result<(), TooNarrow> {
        if let Some(texts) = &mut self.texts {
            if parts.iter().any(|part| part.kind != SegmentKind::Markup) {
                texts.push(SearchedRun {
                    half: Half::Whole,
                    lines: vec![SearchedLine::alone(
                        self.lines_count,
                        parts.iter().map(|part| part.text.as_str()).collect(),
                    )],
                });
            }
            self.lines_count += 1;
            return Ok(());
        }
        let rows = wrapped(parts, breaks, FinalCr::Shown, self.width.into(), self.theme)?;
        let line_index = self.lines_count;
        let revision_index = self.revision_index;
        let file_index = self.file_index;
        self.rows.extend(rows.into_iter().map(|row| Row {
            content: Content::Text(Line::from(row.spans)),
            line_index,
            anchor_offset: AnchorOffset::Whole(row.start),
            revision_index,
            file_index,
            line_numbers: RowLineNumbers::default(),
            sources: RowSources {
                left: LineSources { first_span_index: 0, ranges: row.sources },
                right: LineSources::default(),
            },
        }));
        self.lines_count += 1;
        Ok(())
    }

    /// Add the lines of `displayed`, a displayed hunk of `hunks` (those of the file being added,
    /// whose lines before the change are `before_lines`), or an error message in their place if
    /// they cannot be wrapped.
    ///
    /// A carriage return ending a line is replaced if `final_cr` is [`FinalCr::Shown`], and
    /// hidden otherwise.
    fn displayed_hunk(
        &mut self,
        hunks: &[Hunk],
        displayed: &DisplayedHunk,
        before_lines: &[&str],
        final_cr: FinalCr,
    ) -> Result<(), RowsError> {
        if self.cancellation.load(Ordering::Relaxed) {
            return Err(RowsError::Cancelled);
        }
        if self.texts.is_some() {
            self.hunk_texts(hunks, displayed, before_lines, final_cr);
            return Ok(());
        }
        // Each pair of lines displayed side by side is a line (see `Row::line_index`), and so are
        // `MISSING_NEWLINE` and each unchanged line of the extra context.
        let file_index = self
            .file_index
            .map(|file_index| usize::try_from(file_index.get()).expect("u32 fits in usize"));
        let revision_syntax = self.revision_syntax.clone();
        let files_colors = revision_syntax
            .as_deref()
            .map_or(&[][..], |revision_syntax| revision_syntax.colors.as_slice());
        let revision_moves = self.moves.clone();
        let colors = match (self.layout, file_index) {
            (Some(_), Some(file_index)) => files_colors.get(file_index),
            _ => None,
        };
        let segments: Vec<_> = folding::segments(hunks, displayed)
            .into_iter()
            .map(|segment| match segment {
                folding::Segment::Hunk(hunk_index) => {
                    let hunk = &hunks[hunk_index];
                    let (pairs, emphasis, moves) = match (self.layout, file_index) {
                        (Some(layout), Some(file_index)) => (
                            layout.pairs[file_index][hunk_index].clone(),
                            Cow::Borrowed(layout.emphasis[file_index][hunk_index].as_slice()),
                            revision_moves.as_deref().map(|revision_moves| HunkMoves {
                                moves: &revision_moves.moves,
                                emphasis: &revision_moves.emphasis,
                                line_numbers: &layout.line_numbers,
                                colors: files_colors,
                                files: self.files,
                                file_index,
                                hunk_index,
                            }),
                        ),
                        _ => {
                            let pairs = pairing::pairs(hunk, MAX_PAIRING_DISTANCE, TAB_WIDTH);
                            let emphasis = hunk_emphasis(hunk, &pairs);
                            (pairs, Cow::Owned(emphasis), None)
                        }
                    };
                    HunkSegment::Hunk { hunk, pairs, emphasis, moves }
                }
                folding::Segment::Context { before_numbers, offset } => {
                    HunkSegment::Context { before_numbers, offset }
                }
            })
            .collect();
        let number_width = segments
            .iter()
            .map(|segment| match segment {
                HunkSegment::Hunk { hunk, moves, .. } => line_number_width(hunk).max(
                    moves
                        .as_ref()
                        .map_or(0, |moves| moves.copies_number_width(hunk.lines.len())),
                ),
                HunkSegment::Context { before_numbers, offset } => {
                    let last_before = before_numbers.end - 1;
                    let last_after = last_before.saturating_add_signed(*offset);
                    last_before.max(last_after).to_string().len()
                }
            })
            .max()
            .unwrap_or(0);
        let lens: Vec<_> = segments
            .iter()
            .map(|segment| match segment {
                HunkSegment::Hunk { hunk, pairs, .. } => {
                    pairs.len() + usize::from(missing_newline_kind(hunk).is_some())
                }
                HunkSegment::Context { before_numbers, .. } => before_numbers.len(),
            })
            .collect();
        let start_lines_count = self.lines_count;
        let mut rows = Vec::new();
        let mut is_too_narrow = false;
        for (segment, len) in segments.into_iter().zip(&lens) {
            let segment_rows = match segment {
                HunkSegment::Hunk { hunk, pairs, emphasis, moves } => self.paired_hunk_rows(
                    hunk,
                    pairs,
                    &emphasis,
                    moves,
                    colors,
                    number_width,
                    final_cr,
                ),
                HunkSegment::Context { before_numbers, offset } => self.context_rows(
                    before_lines,
                    before_numbers,
                    offset,
                    colors,
                    number_width,
                    final_cr,
                ),
            };
            match segment_rows {
                Ok(segment_rows) => rows.extend(segment_rows),
                Err(_) => {
                    is_too_narrow = true;
                    break;
                }
            }
            self.lines_count += len;
        }
        self.lines_count = start_lines_count;
        let len: usize = lens.iter().sum();
        if is_too_narrow {
            self.text(
                &[Part::markup(HUNK_TOO_NARROW, self.theme.error)],
                Breaks::Words,
            )?;
            // The error message takes the index of the first line.
            self.lines_count += len.saturating_sub(1);
        } else {
            self.rows.extend(rows);
            self.lines_count += len;
        }
        Ok(())
    }

    /// Add the searched lines of `displayed`, as [`Self::displayed_hunk()`] adds its rows: a run of
    /// the lines of each half. A carriage return ending a line is part of it if `final_cr` is
    /// [`FinalCr::Shown`].
    fn hunk_texts(
        &mut self,
        hunks: &[Hunk],
        displayed: &DisplayedHunk,
        before_lines: &[&str],
        final_cr: FinalCr,
    ) {
        let file_index = self
            .file_index
            .map(|file_index| usize::try_from(file_index.get()).expect("u32 fits in usize"));
        let text = |text: &str| match final_cr {
            FinalCr::Shown => text.to_string(),
            FinalCr::Hidden => text.strip_suffix('\r').unwrap_or(text).to_string(),
        };
        let searched = |line_index: usize, line: &DiffLine| SearchedLine {
            line_index,
            text: text(&line.text),
            joins_next: line.joins_next,
            continuation_start_len: line.continuation_start_len,
        };
        let mut left = Vec::new();
        let mut right = Vec::new();
        for segment in folding::segments(hunks, displayed) {
            match segment {
                folding::Segment::Hunk(hunk_index) => {
                    let hunk = &hunks[hunk_index];
                    let pairs = match (self.layout, file_index) {
                        (Some(layout), Some(file_index)) => {
                            Cow::Borrowed(layout.pairs[file_index][hunk_index].as_slice())
                        }
                        _ => Cow::Owned(pairing::pairs(hunk, MAX_PAIRING_DISTANCE, TAB_WIDTH)),
                    };
                    for (index, pair) in pairs.iter().enumerate() {
                        let line_index = self.lines_count + index;
                        if let Some(before) = pair.before {
                            left.push(searched(line_index, &hunk.lines[before]));
                        }
                        if let Some(after) = pair.after {
                            right.push(searched(line_index, &hunk.lines[after]));
                        }
                    }
                    self.lines_count +=
                        pairs.len() + usize::from(missing_newline_kind(hunk).is_some());
                }
                folding::Segment::Context { before_numbers, .. } => {
                    for before_number in before_numbers {
                        let line = before_lines.get(before_number - 1).copied().unwrap_or("");
                        let line = SearchedLine::alone(self.lines_count, text(line));
                        left.push(line.clone());
                        right.push(line);
                        self.lines_count += 1;
                    }
                }
            }
        }
        let texts = self.texts.as_mut().expect("only the texts are built");
        texts.push(SearchedRun { half: Half::Left, lines: left });
        texts.push(SearchedRun { half: Half::Right, lines: right });
    }

    /// The rows displaying the unchanged lines `before_numbers` (their numbers before the change,
    /// those after it being `offset` further) of the file being added, whose lines before the
    /// change are `before_lines`, with their syntax colors from `colors`, and a line number column
    /// `number_width` wide.
    fn context_rows(
        &self,
        before_lines: &[&str],
        before_numbers: Range<usize>,
        offset: isize,
        colors: Option<&FileColors>,
        number_width: usize,
        final_cr: FinalCr,
    ) -> Result<Vec<Row>, TooNarrow> {
        let left_width = usize::from(self.left_width);
        let right_width = usize::from(self.width - self.left_width);
        let half = |text: &str, version: Version, number: usize, width| {
            let syntax_colors = colors.map_or(&[][..], |colors| colors.line(version, number));
            let parts = emphasized_parts(text, &[], syntax_colors, Style::new(), Style::new());
            half_rows(
                &parts,
                Some((
                    number.to_string(),
                    line_number_style(LineKind::Unchanged, self.theme),
                )),
                closing_border(HalfRowKind::Line(LineKind::Unchanged), self.theme),
                Style::new(),
                number_width,
                width,
                final_cr,
                self.theme,
            )
        };
        let mut rows = Vec::new();
        for (index, before_number) in before_numbers.enumerate() {
            let text = before_lines.get(before_number - 1).copied().unwrap_or("");
            let after_number = before_number.saturating_add_signed(offset);
            let left = half(text, Version::Before, before_number, left_width)?;
            let right = half(text, Version::After, after_number, right_width)?;
            let len = left.len().max(right.len());
            let padded = |rows: Vec<(usize, Line<'static>, LineSources)>| {
                rows.into_iter()
                    .map(|(start, line, sources)| (Some(start), line, sources))
                    .chain(iter::repeat_with(|| {
                        (
                            None,
                            filler(number_width, self.theme),
                            LineSources::default(),
                        )
                    }))
                    .take(len)
            };
            let line_numbers = RowLineNumbers::new(Some(before_number), Some(after_number));
            rows.extend(padded(left).zip(padded(right)).map(
                |((left_start, left, left_sources), (right_start, right, right_sources))| Row {
                    content: Content::Split { left, right },
                    line_index: self.lines_count + index,
                    anchor_offset: AnchorOffset::Split { left: left_start, right: right_start },
                    revision_index: self.revision_index,
                    file_index: self.file_index,
                    line_numbers,
                    sources: RowSources { left: left_sources, right: right_sources },
                },
            ));
        }
        Ok(rows)
    }

    /// Add the lines of `hunk`, alone in its file, without extra context lines (see
    /// [`Self::displayed_hunk()`]).
    #[cfg(test)]
    fn hunk(&mut self, hunk: &Hunk, final_cr: FinalCr) -> Result<(), RowsError> {
        let displayed = DisplayedHunk { hunk_indexes: 0..1, above: 0, below: 0 };
        self.displayed_hunk(slice::from_ref(hunk), &displayed, &[], final_cr)
    }

    /// The rows displaying the lines of `hunk`, the removed and added lines being paired like
    /// `delta` does (see [`Self::paired_hunk_rows()`]).
    #[cfg(test)]
    fn hunk_rows(&self, hunk: &Hunk, final_cr: FinalCr) -> Result<Vec<Row>, TooNarrow> {
        let pairs = pairing::pairs(hunk, MAX_PAIRING_DISTANCE, TAB_WIDTH);
        let emphasis = hunk_emphasis(hunk, &pairs);
        self.paired_hunk_rows(
            hunk, pairs, &emphasis, /* moves */ None, /* colors */ None,
            /* min_number_width */ 0, final_cr,
        )
    }

    /// The rows displaying the lines of `hunk`, paired as `pairs` says, with the byte ranges
    /// `emphasis` of each line emphasized (see [`hunk_emphasis()`]). If one half of a pair has more
    /// rows than the other, or has no line, the other one is padded with rows displaying only the
    /// line number column.
    ///
    /// A line of `moves` is displayed with the colors of a line moved inside its hunk, or to (or
    /// from) another hunk. In the latter case, its other half displays the copies of the lines it
    /// is matched with in other hunks (see [`HunkMoves::copy_rows()`]), the line being padded
    /// beside the path rows above its first copy, with its background. Its emphasized byte ranges
    /// are those of [`HunkMoves::emphasis()`] instead of `emphasis`.
    ///
    /// Each half has the syntax colors of its line in its version of the file, from `colors`.
    ///
    /// The line number column is wide enough for the numbers of the hunk, and at least
    /// `min_number_width` wide.
    ///
    /// If a version of the file doesn't end with a newline, but the other one does, they are
    /// followed by `MISSING_NEWLINE`, in the half of this version.
    #[allow(clippy::too_many_arguments)]
    fn paired_hunk_rows(
        &self,
        hunk: &Hunk,
        pairs: Vec<Pair>,
        emphasis: &[Vec<Range<usize>>],
        moves: Option<HunkMoves>,
        colors: Option<&FileColors>,
        min_number_width: usize,
        final_cr: FinalCr,
    ) -> Result<Vec<Row>, TooNarrow> {
        let number_width = line_number_width(hunk)
            .max(
                moves
                    .as_ref()
                    .map_or(0, |moves| moves.copies_number_width(hunk.lines.len())),
            )
            .max(min_number_width);
        let numbers = hunk.line_numbers();
        let pairs_numbers: Vec<_> = pairs
            .iter()
            .map(|pair| {
                RowLineNumbers::new(
                    pair.before.and_then(|index| numbers[index].before),
                    pair.after.and_then(|index| numbers[index].after),
                )
            })
            .collect();
        let left_width = usize::from(self.left_width);
        let right_width = usize::from(self.width - self.left_width);
        let half = |index: Option<usize>, side: Side, width| {
            index.map_or(Ok(Vec::new()), |index| {
                let line = &hunk.lines[index];
                let (version, number) = match side {
                    Side::Left => (Version::Before, numbers[index].before),
                    Side::Right => (Version::After, numbers[index].after),
                };
                let number = number.expect("the line is in this version");
                let syntax_colors = colors.map_or(&[][..], |colors| colors.line(version, number));
                let moved = moves.as_ref().and_then(|moves| {
                    moves.matches(index)?;
                    let style = match moves.other_hunk_matches(index).next() {
                        Some(_) => side.moved_across_hunks(self.theme),
                        None => self.theme.moved_inside_hunk,
                    };
                    Some((style, moves.emphasis(index)))
                });
                let (row_kind, background, number_style, parts) = match moved {
                    Some((style, emphasized)) => (
                        HalfRowKind::Moved,
                        style.line,
                        style.number,
                        emphasized_parts(
                            &line.text,
                            emphasized,
                            syntax_colors,
                            style.line,
                            self.theme.moved_word,
                        ),
                    ),
                    None => {
                        let background = line_style(line.kind, self.theme);
                        (
                            HalfRowKind::Line(line.kind),
                            background,
                            line_number_style(line.kind, self.theme),
                            emphasized_parts(
                                &line.text,
                                &emphasis[index],
                                syntax_colors,
                                background,
                                word_style(line.kind, self.theme),
                            ),
                        )
                    }
                };
                Ok(half_rows(
                    &parts,
                    Some((number.to_string(), number_style)),
                    closing_border(row_kind, self.theme),
                    background,
                    number_width,
                    width,
                    final_cr,
                    self.theme,
                )?
                .into_iter()
                .map(|(start, line, sources)| (Some(start), line, sources))
                .collect())
            })
        };
        // The other half, on `side`, of a line displayed alone, after the copy displayed last in
        // this half.
        let copies =
            |index: usize, previous: Option<&DisplayedCopy>, side: Side, width| match &moves {
                Some(moves) => moves.copy_rows(
                    index,
                    previous,
                    side,
                    number_width,
                    width,
                    final_cr,
                    self.theme,
                ),
                None => Ok(CopyRows::default()),
            };
        // The rows of a line moved to (or from) another hunk on `side`, below `fillers_count` rows
        // with its background.
        let below = |rows: Vec<HalfRow>, fillers_count, side: Side| {
            let background = side.moved_across_hunks(self.theme).line;
            iter::repeat_with(|| {
                (
                    None,
                    filler(number_width, self.theme).style(background),
                    LineSources::default(),
                )
            })
            .take(fillers_count)
            .chain(rows)
            .collect::<Vec<_>>()
        };
        let mut previous_copies = (None, None);
        let mut lines = pairs
            .into_iter()
            .map(|pair| match (pair.before, pair.after) {
                (Some(before), None) => {
                    let copies =
                        copies(before, previous_copies.1.as_ref(), Side::Right, right_width)?;
                    previous_copies = (None, copies.last);
                    let left = half(pair.before, Side::Left, left_width)?;
                    Ok((below(left, copies.path_rows_count, Side::Left), copies.rows))
                }
                (None, Some(after)) => {
                    let copies = copies(after, previous_copies.0.as_ref(), Side::Left, left_width)?;
                    previous_copies = (copies.last, None);
                    let right = half(pair.after, Side::Right, right_width)?;
                    Ok((
                        copies.rows,
                        below(right, copies.path_rows_count, Side::Right),
                    ))
                }
                _ => {
                    previous_copies = (None, None);
                    Ok((
                        half(pair.before, Side::Left, left_width)?,
                        half(pair.after, Side::Right, right_width)?,
                    ))
                }
            })
            .collect::<Result<Vec<_>, TooNarrow>>()?;
        match missing_newline_kind(hunk) {
            Some(LineKind::Removed) => {
                lines.push((
                    with_starts(missing_newline_rows(number_width, left_width, self.theme)?),
                    Vec::new(),
                ));
            }
            Some(LineKind::Added) => {
                lines.push((
                    Vec::new(),
                    with_starts(missing_newline_rows(number_width, right_width, self.theme)?),
                ));
            }
            Some(LineKind::Unchanged) | None => {}
        }
        Ok(lines
            .into_iter()
            .enumerate()
            .flat_map(|(index, (left, right))| {
                let len = left.len().max(right.len());
                let padded = |rows: Vec<HalfRow>| {
                    rows.into_iter()
                        .chain(iter::repeat_with(|| {
                            (
                                None,
                                filler(number_width, self.theme),
                                LineSources::default(),
                            )
                        }))
                        .take(len)
                };
                let line_index = self.lines_count + index;
                let revision_index = self.revision_index;
                let file_index = self.file_index;
                let line_numbers = pairs_numbers.get(index).copied().unwrap_or_default();
                padded(left)
                    .zip(padded(right))
                    .map(
                        move |(
                            (left_start, left, left_sources),
                            (right_start, right, right_sources),
                        )| {
                            Row {
                                content: Content::Split { left, right },
                                line_index,
                                anchor_offset: AnchorOffset::Split {
                                    left: left_start,
                                    right: right_start,
                                },
                                revision_index,
                                file_index,
                                line_numbers,
                                sources: RowSources { left: left_sources, right: right_sources },
                            }
                        },
                    )
                    .collect::<Vec<_>>()
            })
            .collect())
    }

    /// Add `file`, the displayed file `file_index`: its name and its hunks, or only its name in
    /// the color of hidden content if they are hidden.
    fn file(&mut self, file_index: usize, file: &FileDiff) -> Result<(), RowsError> {
        let final_cr = final_cr(file);
        self.blank();
        self.file_index = u32::try_from(file_index).ok().and_then(NonMaxU32::new);
        if self.folding.is_file_hidden(file_index) {
            let hidden_content = self.theme.hidden_content;
            let parts: Vec<_> = file_parts(file, self.theme)
                .into_iter()
                .map(|part| Part {
                    style: hidden_content,
                    replacements: hidden_content,
                    ..part
                })
                .collect();
            self.text(&parts, Breaks::Anywhere)?;
            self.rule(hidden_content);
            self.file_index = None;
            return Ok(());
        }
        self.text(&file_parts(file, self.theme), Breaks::Anywhere)?;
        self.rule(self.theme.file);
        let extra_contexts = self.folding.extra_contexts(file_index, file.hunks.len());
        let before_lines = if extra_contexts
            .iter()
            .all(|extra| *extra == ExtraContext::default())
        {
            Vec::new()
        } else {
            before_lines(file)
        };
        let displayed = folding::displayed_hunks(&file.hunks, &extra_contexts, before_lines.len());
        displayed
            .iter()
            .enumerate()
            .try_for_each(|(i, displayed)| {
                if i > 0 {
                    self.blank();
                }
                self.displayed_hunk(&file.hunks, displayed, &before_lines, final_cr)
            })?;
        self.file_index = None;
        Ok(())
    }

    /// Add the lines of `body` (a commit message without its subject), below a blank line. They
    /// are searched as a run, whose paragraphs are its runs of lines that are not blank.
    fn body(&mut self, body: &str) -> Result<(), TooNarrow> {
        if body.is_empty() {
            return Ok(());
        }
        self.blank();
        if let Some(texts) = &mut self.texts {
            let lines: Vec<_> = body.split_terminator('\n').collect();
            let is_blank =
                |index: usize| lines.get(index).is_none_or(|line| line.trim().is_empty());
            texts.push(SearchedRun {
                half: Half::Whole,
                lines: lines
                    .iter()
                    .enumerate()
                    .map(|(index, line)| SearchedLine {
                        line_index: self.lines_count + index,
                        text: line.to_string(),
                        joins_next: !is_blank(index) && !is_blank(index + 1),
                        continuation_start_len: line.len() - line.trim_start().len(),
                    })
                    .collect(),
            });
            self.lines_count += lines.len();
            return Ok(());
        }
        // Unlike `str::lines()`, a carriage return ending a line is kept, to be displayed.
        body.split_terminator('\n')
            .try_for_each(|line| self.text(&[Part::content(line, Style::new())], Breaks::Words))
    }

    /// Add the diff of each of `files`, or `NO_CHANGES` if there are none.
    fn diff(&mut self, files: &'a [FileDiff]) -> Result<(), RowsError> {
        self.files = files;
        let revision_index = self.revision_index;
        self.layout = self
            .pairs_cache
            .map(|cache| cache.0[revision_index].get_or_init(|| RevisionLayout::new(files)));
        self.revision_syntax = self.syntax.and_then(|syntax| syntax.get(revision_index));
        let ignored_lens = self
            .revision_syntax
            .as_ref()
            .and_then(|revision_syntax| revision_syntax.ignored_lens.as_ref());
        self.moves = match (self.layout, self.syntax) {
            // The searched lines don't depend on the moved lines.
            _ if self.texts.is_some() => None,
            // Without syntax, no file has a grammar: the moved lines are known at once.
            (Some(layout), None) => Some(layout.moves(files, /* ignored_lens */ None)),
            (Some(layout), Some(_)) => ignored_lens.map(|lens| layout.moves(files, Some(lens))),
            (None, _) => None,
        };
        if files.is_empty() {
            self.blank();
            self.text(
                &[Part::markup(NO_CHANGES, self.theme.placeholder)],
                Breaks::Words,
            )?;
        }
        files
            .iter()
            .enumerate()
            .try_for_each(|(file_index, file)| self.file(file_index, file))
    }

    fn commit(&mut self, commit: &'a Commit) -> Result<(), RowsError> {
        self.text(&header_parts(commit, self.theme, self.dates), Breaks::Words)?;
        self.body(&commit.body)?;
        if !has_displayed_diff(commit) {
            return Ok(());
        }
        self.diff(&commit.files)
    }

    /// `index for $branch $subject`, or `index for git rebase --continue $subject`
    fn index(&mut self, index: &'a Index) -> Result<(), RowsError> {
        let mut header = vec![Part::markup("index", self.theme.hash)];
        if let Some(target) = next_commit_target(&index.next_commit, self.theme) {
            header.push(Part::markup(" for ", self.theme.hash));
            header.push(target);
        }
        if !index.subject.is_empty() {
            header.push(Part::markup(" ", Style::new()));
            header.push(Part::content(&index.subject, Style::new()));
        }
        self.text(&header, Breaks::Words)?;
        self.body(&index.body)?;
        self.diff(&index.files)
    }

    /// `$action $summary`, then the comments of the entry as body.
    fn todo_entry(&mut self, entry: &'a TodoEntry) -> Result<(), RowsError> {
        let mut header = vec![Part::content(&entry.action, self.theme.hash)];
        if !entry.summary.is_empty() {
            header.push(Part::markup(" ", Style::new()));
            header.push(Part::content(&entry.summary, Style::new()));
        }
        self.text(&header, Breaks::Words)?;
        Ok(self.body(&entry.body)?)
    }

    fn working_directory(
        &mut self,
        working_directory: &'a WorkingDirectory,
    ) -> Result<(), RowsError> {
        self.text(
            &[Part::markup("working directory", self.theme.hash)],
            Breaks::Words,
        )?;
        self.diff(&working_directory.files)
    }

    /// Add `revision`, including its separators (see [`RevisionFolding`]), unless it is hidden.
    fn revision(&mut self, revision: &'a Revision) -> Result<(), RowsError> {
        if self.folding.hidden {
            return Ok(());
        }
        if let Some(separator) = self.folding.separator_above {
            self.rule(self.separator_style(separator));
        }
        match revision {
            Revision::Commit(commit) => self.commit(commit)?,
            Revision::Index(index) => self.index(index)?,
            Revision::WorkingDirectory(working_directory) => {
                self.working_directory(working_directory)?
            }
            Revision::TodoEntry(entry) => self.todo_entry(entry)?,
        }
        self.blank();
        if let Some(separator) = self.folding.separator_below {
            self.rule(self.separator_style(separator));
        }
        Ok(())
    }

    fn separator_style(&self, separator: Separator) -> Style {
        match separator {
            Separator::Plain => self.theme.revision_separator,
            Separator::Group => self.theme.hidden_revisions_separator,
        }
    }
}

/// The pairs of the lines of each hunk of the displayed revisions, and their moved lines, computed
/// by the first wrap that needs them: they don't depend on the widths.
pub struct PairsCache(Vec<OnceLock<RevisionLayout>>);

impl PairsCache {
    /// No pairs computed yet for the hunks of `revisions_count` revisions.
    pub fn new(revisions_count: usize) -> Self {
        Self(
            iter::repeat_with(OnceLock::new)
                .take(revisions_count)
                .collect(),
        )
    }
}

/// How the lines of the hunks of a revision are displayed.
struct RevisionLayout {
    /// The pairs of each hunk, by file and by hunk.
    pairs: Vec<Vec<Vec<Pair>>>,
    /// The emphasized byte ranges of each line, by file, hunk and line (see
    /// [`hunk_emphasis()`]).
    emphasis: Vec<Vec<Vec<Vec<Range<usize>>>>>,
    /// The moved lines last computed (see [`Self::moves()`]).
    moves: Mutex<Option<KeptMoves>>,
    /// The line numbers of each hunk, by file and by hunk (see [`Hunk::line_numbers()`]), computed
    /// at their first use.
    line_numbers: Vec<Vec<OnceLock<Vec<LineNumbers>>>>,
}

impl RevisionLayout {
    fn new(files: &[FileDiff]) -> Self {
        let pairs: Vec<Vec<Vec<Pair>>> = files
            .iter()
            .map(|file| {
                file.hunks
                    .iter()
                    .map(|hunk| pairing::pairs(hunk, MAX_PAIRING_DISTANCE, TAB_WIDTH))
                    .collect()
            })
            .collect();
        let emphasis = files
            .iter()
            .zip(&pairs)
            .map(|(file, file_pairs)| {
                file.hunks
                    .iter()
                    .zip(file_pairs)
                    .map(|(hunk, hunk_pairs)| hunk_emphasis(hunk, hunk_pairs))
                    .collect()
            })
            .collect();
        let line_numbers = files
            .iter()
            .map(|file| file.hunks.iter().map(|_| OnceLock::new()).collect())
            .collect();
        Self {
            pairs,
            emphasis,
            moves: Mutex::new(None),
            line_numbers,
        }
    }

    /// The moved lines of `files`, the files of the revision, whose lines start with the ignored
    /// starts `ignored_lens`, if any (see [`moves::moves()`]). They are kept until they are asked
    /// for with other ignored starts.
    fn moves(
        &self,
        files: &[FileDiff],
        ignored_lens: Option<&Arc<IgnoredLens>>,
    ) -> Arc<RevisionMoves> {
        let mut kept = self
            .moves
            .lock()
            .expect("no thread panics while holding the lock");
        if let Some(kept) = &*kept
            && kept.ignored_lens.as_ref().map(Arc::as_ptr) == ignored_lens.map(Arc::as_ptr)
        {
            return Arc::clone(&kept.moves);
        }
        let moves = moves::moves(
            files,
            &self.pairs,
            ignored_lens.map_or(&[][..], |lens| lens.as_slice()),
            MAX_MOVE_DISTANCE,
            TAB_WIDTH,
        );
        let emphasis = MovesEmphasis::new(files, &moves);
        let revision_moves = Arc::new(RevisionMoves { moves, emphasis });
        *kept = Some(KeptMoves {
            ignored_lens: ignored_lens.cloned(),
            moves: Arc::clone(&revision_moves),
        });
        revision_moves
    }
}

/// The moved lines of a revision, with the ignored starts of the lines they are computed with.
struct KeptMoves {
    ignored_lens: Option<Arc<IgnoredLens>>,
    moves: Arc<RevisionMoves>,
}

/// The moved lines of a revision, with their emphasis.
struct RevisionMoves {
    moves: Moves,
    emphasis: MovesEmphasis,
}

/// The emphasized byte ranges of the moved lines of a revision, and of their copies.
#[derive(Default)]
struct MovesEmphasis {
    /// Of each moved line: its words that differ from at least one of the lines it is matched
    /// with.
    lines: HashMap<LineId, Vec<Range<usize>>>,
    /// Of the copy of each line a moved line is matched with, by moved line and copied line: its
    /// words that differ from the moved line.
    copies: HashMap<(LineId, LineId), Vec<Range<usize>>>,
}

impl MovesEmphasis {
    /// The emphasized byte ranges of the lines of `moves`, moved in `files`, and of their copies.
    ///
    /// Each match is compared once (see [`pairing::changed_ranges()`]), from its removed line to
    /// its added line: the changed words of each line are those of the line and of its copy.
    fn new(files: &[FileDiff], moves: &Moves) -> Self {
        let line =
            |line: LineId| &files[line.file_index].hunks[line.hunk_index].lines[line.line_index];
        let mut lines: HashMap<LineId, Vec<Range<usize>>> = HashMap::new();
        let mut copies = HashMap::new();
        let removed_lines = moves
            .iter()
            .filter(|(removed, _)| line(*removed).kind == LineKind::Removed);
        for (removed, found) in removed_lines {
            for &added in found {
                let (removed_ranges, added_ranges) =
                    pairing::changed_ranges(&line(removed).text, &line(added).text);
                lines
                    .entry(removed)
                    .or_default()
                    .extend(removed_ranges.iter().cloned());
                lines
                    .entry(added)
                    .or_default()
                    .extend(added_ranges.iter().cloned());
                copies.insert((removed, added), added_ranges);
                copies.insert((added, removed), removed_ranges);
            }
        }
        let lines = lines
            .into_iter()
            .map(|(line, ranges)| (line, merged(ranges)))
            .collect();
        Self { lines, copies }
    }
}

/// The moved lines of a hunk.
struct HunkMoves<'a> {
    moves: &'a Moves,
    emphasis: &'a MovesEmphasis,
    /// The line numbers of the hunks of the revision (see [`RevisionLayout::line_numbers`]).
    line_numbers: &'a [Vec<OnceLock<Vec<LineNumbers>>>],
    /// The syntax colors of the files of the revision, empty if they have none.
    colors: &'a [FileColors],
    /// The files of the revision of the hunk.
    files: &'a [FileDiff],
    file_index: usize,
    hunk_index: usize,
}

impl HunkMoves<'_> {
    /// The lines the line `line_index` of the hunk is matched with, if it is moved.
    fn matches(&self, line_index: usize) -> Option<&[LineId]> {
        self.moves.matches(self.line(line_index))
    }

    /// The emphasized byte ranges of the moved line `line_index` of the hunk (see
    /// [`MovesEmphasis::lines`]).
    fn emphasis(&self, line_index: usize) -> &[Range<usize>] {
        self.emphasis
            .lines
            .get(&self.line(line_index))
            .map_or(&[], Vec::as_slice)
    }

    /// The emphasized byte ranges of the copy of `copy`, displayed beside the moved line
    /// `line_index` of the hunk (see [`MovesEmphasis::copies`]).
    fn copy_emphasis(&self, line_index: usize, copy: LineId) -> &[Range<usize>] {
        self.emphasis
            .copies
            .get(&(self.line(line_index), copy))
            .map_or(&[], Vec::as_slice)
    }

    /// The lines the line `line_index` of the hunk is matched with in other hunks.
    fn other_hunk_matches(&self, line_index: usize) -> impl Iterator<Item = LineId> + '_ {
        self.matches(line_index)
            .unwrap_or_default()
            .iter()
            .copied()
            .filter(|line| (line.file_index, line.hunk_index) != (self.file_index, self.hunk_index))
    }

    /// The copies displayed beside the line `line_index` of the hunk: its matches in other hunks,
    /// the identical ones (same text, whitespace included) merged into one copy, placed where the
    /// first of them is.
    fn merged_copies(&self, line_index: usize) -> Vec<Vec<LineId>> {
        let mut merged_copies: Vec<Vec<LineId>> = Vec::new();
        self.other_hunk_matches(line_index).for_each(|line| {
            match merged_copies
                .iter_mut()
                .find(|copy| self.text(copy[0]) == self.text(line))
            {
                Some(copy) => copy.push(line),
                None => merged_copies.push(vec![line]),
            }
        });
        merged_copies
    }

    /// The number of digits of the widest line number of the copies displayed beside the
    /// `lines_count` lines of the hunk, 0 if there are none.
    fn copies_number_width(&self, lines_count: usize) -> usize {
        (0..lines_count)
            .flat_map(|line_index| self.merged_copies(line_index).into_iter().flatten())
            .map(|line| self.number(line).to_string().len())
            .max()
            .unwrap_or(0)
    }

    /// The index of the last line of the hunk in the run of merged copies continuing each other
    /// that starts with the merged copy `copy` displayed beside the line `line_index`, and the
    /// last merged copy of that run.
    fn run_end(&self, line_index: usize, copy: &[LineId]) -> (usize, Vec<LineId>) {
        let mut last = copy.to_vec();
        let mut last_line_index = line_index;
        while let Some(next) = self
            .merged_copies(last_line_index + 1)
            .into_iter()
            .find(|next| continues(next, &last))
        {
            last = next;
            last_line_index += 1;
        }
        (last_line_index, last)
    }

    /// The number displayed in the line number column of the merged copy `copy`, starting a run
    /// beside the line `line_index` of the hunk, below the copy `previous` of the same half, if
    /// any: that of the line of `copy` continuing `previous` (its number is one higher), otherwise
    /// that of the line whose run is continued by the row below (its number is one lower),
    /// otherwise that of the first line.
    fn run_start_number(
        &self,
        line_index: usize,
        copy: &[LineId],
        previous: Option<&DisplayedCopy>,
    ) -> usize {
        let numbers: Vec<usize> = copy.iter().map(|&line| self.number(line)).collect();
        let (last_line_index, last) = self.run_end(line_index, copy);
        // The copy of the row below the run: the next one beside its last line, otherwise the
        // first one beside the next line.
        let last_line_copies = self.merged_copies(last_line_index);
        let below = last_line_copies
            .iter()
            .skip_while(|other| **other != last)
            .nth(1)
            .cloned()
            .or_else(|| self.merged_copies(last_line_index + 1).into_iter().next());
        let continuing_above = previous.and_then(|previous| {
            numbers
                .iter()
                .position(|&number| number == previous.number + 1)
        });
        let continued_below = below.and_then(|below| {
            last.iter().position(|&line| {
                below
                    .iter()
                    .any(|&other| self.number(other) == self.number(line) + 1)
            })
        });
        numbers[continuing_above.or(continued_below).unwrap_or(0)]
    }

    /// The rows of the half on `side` next to the moved line `line_index` of the hunk, `width`
    /// columns wide, whose line number column is `number_width` wide, `previous` being the merged
    /// copy displayed last in this half by the previous pair, if any.
    ///
    /// They display the merged copies of the lines it is matched with in other hunks (see
    /// [`HunkMoves::merged_copies()`]), each one below a row displaying the paths of their files
    /// (see [`HunkMoves::path_row()`]), unless it continues the copy of the previous row of the
    /// half, whose number it then continues; otherwise, it displays the number chosen by
    /// [`HunkMoves::run_start_number()`].
    #[allow(clippy::too_many_arguments)]
    fn copy_rows(
        &self,
        line_index: usize,
        previous: Option<&DisplayedCopy>,
        side: Side,
        number_width: usize,
        width: usize,
        final_cr: FinalCr,
        theme: &Theme,
    ) -> Result<CopyRows, TooNarrow> {
        let style = side.copy(theme);
        let copies = self.merged_copies(line_index);
        let text_width = text_width(width, number_width);
        let continues_previous = |copy: &[LineId], previous: Option<&DisplayedCopy>| {
            previous.is_some_and(|previous| continues(copy, &previous.lines))
        };
        let mut displayed = previous.cloned();
        let rows = copies
            .iter()
            .map(|copy| {
                let (path, number) = if continues_previous(copy, displayed.as_ref()) {
                    let previous = displayed.as_ref().expect("the copy continues it");
                    (None, previous.number + 1)
                } else {
                    let (_, last) = self.run_end(line_index, copy);
                    let path = self.path_row(copy, &last, style, number_width, text_width, theme);
                    let number = self.run_start_number(line_index, copy, displayed.as_ref());
                    (Some((None, path, LineSources::default())), number)
                };
                displayed = Some(DisplayedCopy { lines: copy.clone(), number });
                let copy_text = self.text(copy[0]);
                let emphasized = self.copy_emphasis(line_index, copy[0]);
                let copy_rows = half_rows(
                    &emphasized_parts(
                        copy_text,
                        emphasized,
                        self.syntax_colors(copy[0]),
                        style.line,
                        theme.moved_word,
                    ),
                    Some((number.to_string(), style.number)),
                    closing_border(HalfRowKind::Copy, theme),
                    style.line,
                    number_width,
                    width,
                    final_cr,
                    theme,
                )?;
                Ok(path
                    .into_iter()
                    .chain(
                        copy_rows
                            .into_iter()
                            .map(|(_, line, _)| (None, line, LineSources::default())),
                    )
                    .collect::<Vec<_>>())
            })
            .collect::<Result<Vec<_>, TooNarrow>>()?;
        let path_rows_count = copies
            .first()
            .map_or(0, |copy| usize::from(!continues_previous(copy, previous)));
        Ok(CopyRows {
            rows: rows.into_iter().flatten().collect(),
            path_rows_count,
            last: if copies.is_empty() { None } else { displayed },
        })
    }

    /// The row displaying the files of the merged copy `copy`, starting a run of merged copies
    /// ending with `last`, separated by ` / `, shortened to fit in the text area `text_width`
    /// columns wide, with the background of the copies `copy_style`, after a line number column
    /// `number_width` wide.
    ///
    /// If `copy` has several lines, each file is displayed as `this file` if it is the file of the
    /// hunk, otherwise as its path in its version, followed by `: ` and the numbers of its lines
    /// separated by `, `, as ranges `<first>-<last>` for a run of several rows. If that doesn't
    /// fit, or if `copy` has a single line, a file is displayed as `(this file)` or as its path,
    /// followed by ` (<n> copies)` (`(this file, <n> copies)`) if several lines of `copy` are in
    /// it, the paths being shortened until it fits.
    fn path_row(
        &self,
        copy: &[LineId],
        last: &[LineId],
        copy_style: MoveStyle,
        number_width: usize,
        text_width: usize,
        theme: &Theme,
    ) -> Line<'static> {
        // The lines of each file, in the order of the files.
        let files = || copy.chunk_by(|line, next| line.file_index == next.file_index);
        let path = |lines: &[LineId]| {
            let file = &self.files[lines[0].file_index];
            // Invalid UTF-8 is replaced by `�`.
            match (&file.change, self.kind(lines[0])) {
                (FileChange::Renamed { from }, LineKind::Removed) => from.to_str_lossy(),
                _ => file.path.to_str_lossy(),
            }
            .to_string()
        };
        let numbered_parts = if copy.len() > 1 {
            let mut lasts = last.iter();
            let parts = files()
                .enumerate()
                .flat_map(|(i, lines)| {
                    let separator = if i == 0 { "" } else { " / " };
                    let label = if lines[0].file_index == self.file_index {
                        "this file".to_string()
                    } else {
                        path(lines)
                    };
                    let ranges = lines
                        .iter()
                        .zip(lasts.by_ref())
                        .map(|(&first, &last)| {
                            let (first, last) = (self.number(first), self.number(last));
                            if first == last {
                                first.to_string()
                            } else {
                                format!("{first}-{last}")
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    [
                        Part::markup(separator, Style::new()),
                        Part::markup(&format!("{label}: {ranges}"), theme.file),
                    ]
                })
                .collect::<Vec<_>>();
            Some(parts)
        } else {
            None
        };
        // The versions of each file, from the full one to the shortest one.
        let files_candidates: Vec<Vec<Vec<Part>>> = files()
            .map(|lines| {
                let (file_index, copies_count) = (lines[0].file_index, lines.len());
                if file_index == self.file_index {
                    let label = if copies_count == 1 {
                        "(this file)".to_string()
                    } else {
                        format!("(this file, {copies_count} copies)")
                    };
                    return vec![vec![Part::markup(&label, theme.file)]];
                }
                let path = path(lines);
                let suffix = if copies_count > 1 {
                    Some(Part::markup(
                        &format!(" ({copies_count} copies)"),
                        theme.file,
                    ))
                } else {
                    None
                };
                iter::once(path.to_string())
                    .chain(shortened_paths(&path))
                    .map(|path| {
                        path_component_parts(&path, theme.file)
                            .into_iter()
                            .chain(suffix.clone())
                            .collect()
                    })
                    .collect()
            })
            .collect();
        let shortest_count = files_candidates.iter().map(Vec::len).max().unwrap_or(0);
        let spans = numbered_parts
            .into_iter()
            .chain((0..shortest_count).map(|shortening_index| {
                files_candidates
                    .iter()
                    .enumerate()
                    .flat_map(|(i, candidates)| {
                        let separator = if i == 0 {
                            None
                        } else {
                            Some(Part::markup(" / ", Style::new()))
                        };
                        separator.into_iter().chain(
                            candidates[shortening_index.min(candidates.len() - 1)]
                                .iter()
                                .cloned(),
                        )
                    })
                    .collect::<Vec<_>>()
            }))
            .filter_map(|parts| {
                wrapped(&parts, Breaks::Anywhere, FinalCr::Shown, text_width, theme).ok()
            })
            .find(|rows| rows.len() == 1)
            .and_then(|rows| rows.into_iter().next())
            .map_or_else(Vec::new, |row| row.spans);
        let background = copy_style
            .line
            .bg
            .map_or(Style::new(), |color| Style::new().bg(color));
        Line::from_iter(
            number_column(
                None,
                closing_border(HalfRowKind::Path, theme),
                number_width,
                theme,
            )
            .into_iter()
            .chain(spans),
        )
        .style(background)
    }

    /// The number of `line` in the version of the file it is in.
    fn number(&self, line: LineId) -> usize {
        let numbers = &self.line_numbers[line.file_index][line.hunk_index]
            .get_or_init(|| self.files[line.file_index].hunks[line.hunk_index].line_numbers())
            [line.line_index];
        match self.kind(line) {
            LineKind::Removed => numbers.before,
            LineKind::Unchanged | LineKind::Added => numbers.after,
        }
        .expect("the line is in this version")
    }

    /// The syntax colors of `line`, in the version of the file it is in.
    fn syntax_colors(&self, line: LineId) -> &[(Range<usize>, Color)] {
        let version = match self.kind(line) {
            LineKind::Removed => Version::Before,
            LineKind::Unchanged | LineKind::Added => Version::After,
        };
        self.colors
            .get(line.file_index)
            .map_or(&[], |colors| colors.line(version, self.number(line)))
    }

    fn kind(&self, line: LineId) -> LineKind {
        self.files[line.file_index].hunks[line.hunk_index].lines[line.line_index].kind
    }

    /// The line `line_index` of the hunk.
    fn line(&self, line_index: usize) -> LineId {
        LineId {
            file_index: self.file_index,
            hunk_index: self.hunk_index,
            line_index,
        }
    }

    fn text(&self, line: LineId) -> &str {
        &self.files[line.file_index].hunks[line.hunk_index].lines[line.line_index].text
    }
}

/// A half of a split row.
#[derive(Clone, Copy)]
enum Side {
    Left,
    Right,
}

impl Side {
    /// The style of a line on this side moved to (on the left) or from (on the right) another
    /// hunk.
    fn moved_across_hunks(self, theme: &Theme) -> MoveStyle {
        match self {
            Side::Left => theme.moved_out_of_hunk,
            Side::Right => theme.moved_into_hunk,
        }
    }

    /// The style of the copies displayed on this side.
    fn copy(self, theme: &Theme) -> MoveStyle {
        match self {
            Side::Left => theme.left_copy,
            Side::Right => theme.right_copy,
        }
    }
}

/// The rows of a half displaying the copies of the lines a moved line is matched with.
#[derive(Default)]
struct CopyRows {
    /// Their text is not searched: their spans have no sources.
    rows: Vec<HalfRow>,
    /// The number of path rows above the first copy, beside which the moved line is padded.
    path_rows_count: usize,
    /// The last merged copy, continued without path row by a merged copy of the next line.
    last: Option<DisplayedCopy>,
}

/// A merged copy displayed in a half.
#[derive(Clone)]
struct DisplayedCopy {
    lines: Vec<LineId>,
    /// The number displayed in its line number column: that of one of its lines.
    number: usize,
}

/// Whether the merged copy `copy` continues the merged copy `previous`: each of its lines follows
/// the line of `previous` at the same position, in the same hunk.
fn continues(copy: &[LineId], previous: &[LineId]) -> bool {
    copy.len() == previous.len()
        && copy.iter().zip(previous).all(|(line, previous)| {
            (
                previous.file_index,
                previous.hunk_index,
                previous.line_index + 1,
            ) == (line.file_index, line.hunk_index, line.line_index)
        })
}

/// A row of a half of a split row, with the position of its first character in its line (`None`
/// for a padding row), and what text of the line its spans display.
type HalfRow = (Option<usize>, Line<'static>, LineSources);

/// `rows`, with the positions of their first characters as optional.
fn with_starts(rows: Vec<(usize, Line<'static>, LineSources)>) -> Vec<HalfRow> {
    rows.into_iter()
        .map(|(start, line, sources)| (Some(start), line, sources))
        .collect()
}

/// All the rows displaying `revisions` on a screen `width` columns wide, whose split rows have a
/// left half `left_width` columns wide, with the pairs of `pairs_cache` (made for `revisions`),
/// which are computed if missing.
///
/// The revisions are wrapped in parallel, each thread taking the next revision not taken yet.
///
/// Fails if a text area is too narrow to display a grapheme cluster of its line, unless it is in
/// a hunk, which is then replaced by an error message (the error is the one of the first revision
/// that fails). Fails before the next hunk once `cancellation` is set.
#[allow(clippy::too_many_arguments)]
pub fn rows(
    revisions: &[Revision],
    pairs_cache: &PairsCache,
    width: u16,
    left_width: u16,
    theme: &Theme,
    syntax: Option<&RevisionsSyntax>,
    dates: &DateDisplay,
    cancellation: &AtomicBool,
) -> Result<DisplayedRows, RowsError> {
    let next_revision_index = AtomicUsize::new(0);
    let wrap_next_revisions = || {
        iter::from_fn(|| {
            let revision_index = next_revision_index.fetch_add(1, Ordering::Relaxed);
            if revision_index >= revisions.len() {
                return None;
            }
            let result = revision_rows(
                &revisions[revision_index],
                revision_index,
                &folding::default_folding(revision_index, revisions.len()),
                pairs_cache,
                width,
                left_width,
                theme,
                syntax,
                dates,
                cancellation,
            );
            Some((revision_index, result))
        })
        .collect::<Vec<_>>()
    };
    let threads_count = log::threads_count().min(revisions.len()).max(1);
    let mut wrapped: Vec<_> = thread::scope(|scope| {
        let threads: Vec<_> = (0..threads_count)
            .map(|_| scope.spawn(wrap_next_revisions))
            .collect();
        threads
            .into_iter()
            .flat_map(|thread| {
                thread
                    .join()
                    .unwrap_or_else(|panic| panic::resume_unwind(panic))
            })
            .collect()
    });
    wrapped.sort_unstable_by_key(|(revision_index, _)| *revision_index);
    let revisions_rows = wrapped
        .into_iter()
        .map(|(_, result)| result.map(|(rows, _)| rows))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(DisplayedRows::new(revisions_rows))
}

/// The rows displaying `revision`, the revision `revision_index`, shown as `folding` says (see
/// [`rows()`]), and its number of lines.
#[allow(clippy::too_many_arguments)]
pub fn revision_rows(
    revision: &Revision,
    revision_index: usize,
    folding: &RevisionFolding,
    pairs_cache: &PairsCache,
    width: u16,
    left_width: u16,
    theme: &Theme,
    syntax: Option<&RevisionsSyntax>,
    dates: &DateDisplay,
    cancellation: &AtomicBool,
) -> Result<(Vec<Row>, usize), RowsError> {
    let mut rows = Rows::new(width, left_width, theme, dates, cancellation);
    rows.pairs_cache = Some(pairs_cache);
    rows.syntax = syntax;
    rows.revision_index = revision_index;
    rows.folding = folding;
    rows.revision(revision)?;
    Ok((rows.rows, rows.lines_count))
}

/// A line of a revision whose text is searched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchedLine {
    /// See [`Row::line_index`].
    pub line_index: usize,
    /// The displayed line, before its invisible characters are replaced: the positions of the
    /// sources of the rows (see [`Row::sources`]) are in it.
    pub text: String,
    /// Whether it and the next line of its run are lines of one paragraph or one statement (see
    /// [`DiffLine::joins_next`]).
    pub joins_next: bool,
    /// The length of its start ignored when it continues the previous line of its run (see
    /// [`DiffLine::continuation_start_len`]).
    pub continuation_start_len: usize,
}

impl SearchedLine {
    /// The line `text`, of index `line_index`, joining no line.
    fn alone(line_index: usize, text: String) -> Self {
        Self {
            line_index,
            joins_next: false,
            continuation_start_len: text.len() - text.trim_start().len(),
            text,
        }
    }
}

/// Consecutive lines displayed in the same half of their rows (like a version of the lines of a
/// hunk), that a match can span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchedRun {
    pub half: Half,
    pub lines: Vec<SearchedLine>,
}

/// The searched lines of `revision`, the revision `revision_index`, shown as `folding` says (see
/// [`revision_rows()`]), in runs: the shown lines, but the separators, the blank lines, the rules,
/// the lines that are only markup (like [`NO_CHANGES`]) and the copies of the moved lines. A
/// carriage return ending a line is part of it if it is displayed.
#[allow(clippy::too_many_arguments)]
pub fn revision_texts(
    revision: &Revision,
    revision_index: usize,
    folding: &RevisionFolding,
    pairs_cache: &PairsCache,
    theme: &Theme,
    dates: &DateDisplay,
) -> Vec<SearchedRun> {
    let cancellation = AtomicBool::new(false);
    let mut rows = Rows::new(
        /* width */ 0,
        /* left_width */ 0,
        theme,
        dates,
        &cancellation,
    );
    rows.pairs_cache = Some(pairs_cache);
    rows.revision_index = revision_index;
    rows.folding = folding;
    rows.texts = Some(Vec::new());
    rows.revision(revision)
        .expect("nothing is wrapped, and nothing cancels it");
    rows.texts.expect("only the texts are built")
}

/// Estimated number of lines of `revision`, shown as `folding` says (see [`Row::line_index`]),
/// without building its rows: the removed and added lines between two unchanged lines are counted
/// as if they were all paired.
pub fn estimated_lines_count(revision: &Revision, folding: &RevisionFolding) -> usize {
    if folding.hidden {
        return 0;
    }
    let body = match revision {
        Revision::Commit(commit) => commit.body.as_str(),
        Revision::Index(index) => index.body.as_str(),
        Revision::WorkingDirectory(_) => "",
        Revision::TodoEntry(entry) => entry.body.as_str(),
    };
    // A blank line, then the lines of the body.
    let body_lines_count = if body.is_empty() {
        0
    } else {
        1 + body.split_terminator('\n').count()
    };
    let files = displayed_files(revision);
    let diff_lines_count = match revision {
        Revision::Commit(commit) if !has_displayed_diff(commit) => 0,
        Revision::TodoEntry(_) => 0,
        // A blank line, then `NO_CHANGES`.
        _ if files.is_empty() => 2,
        // By file, a blank line, its name and a rule, then its hunks, separated by blank lines.
        _ => files
            .iter()
            .enumerate()
            .map(|(file_index, file)| {
                if folding.is_file_hidden(file_index) {
                    return 3;
                }
                let extra_contexts = folding.extra_contexts(file_index, file.hunks.len());
                let extra_lines_count: usize = extra_contexts
                    .iter()
                    .map(|extra| extra.above + extra.below)
                    .sum();
                3 + file.hunks.len().saturating_sub(1)
                    + extra_lines_count
                    + file
                        .hunks
                        .iter()
                        .map(estimated_hunk_lines_count)
                        .sum::<usize>()
            })
            .sum(),
    };
    let separators_count = usize::from(folding.separator_above.is_some())
        + usize::from(folding.separator_below.is_some());
    // The header, and the blank line ending the revision.
    separators_count + 1 + body_lines_count + diff_lines_count + 1
}

/// Estimated number of lines displaying `hunk`: the removed and added lines between two unchanged
/// lines are counted as if they were all paired.
fn estimated_hunk_lines_count(hunk: &Hunk) -> usize {
    let (lines_count, removed_count, added_count) = hunk.lines.iter().fold(
        (0, 0, 0),
        |(lines_count, removed_count, added_count), line| match line.kind {
            LineKind::Unchanged => (lines_count + removed_count.max(added_count) + 1, 0, 0),
            LineKind::Removed => (lines_count, removed_count + 1, added_count),
            LineKind::Added => (lines_count, removed_count, added_count + 1),
        },
    );
    usize::from(missing_newline_kind(hunk).is_some()) + lines_count + removed_count.max(added_count)
}

/// What a sticky file name is built from (see [`sticky_file_name()`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StickyFileNameKey {
    revision_index: usize,
    file_index: NonMaxU32,
    width: u16,
    rows_count: usize,
}

/// The rows of the last sticky file name drawn, then its rule, kept to be drawn again while it is
/// unchanged. Only valid for the same revisions and theme.
#[derive(Debug, Default)]
pub struct StickyFileNameCache(Option<(StickyFileNameKey, Vec<Content>)>);

/// Rows displayed from `viewport.top`, cropped if they don't fit, under the sticky file name (see
/// [`sticky_header()`]), with the row of the cursor highlighted.
pub struct RowsView<'a> {
    pub rows: &'a DisplayedRows,
    /// The revisions displayed by `rows`, whose files give the sticky file name.
    pub revisions: &'a Revisions,
    pub viewport: Viewport,
    /// Width of the left half of the split rows.
    pub left_width: u16,
    pub theme: &'a Theme,
    /// Used only with `revisions` and `theme`.
    pub sticky_file_name_cache: &'a mut StickyFileNameCache,
    pub search_marks: &'a SearchMarks,
}

/// A part of a line highlighted as a match of the search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchMark {
    pub half: Half,
    /// In bytes, in the line (see [`SearchedLine::text`]).
    pub range: Range<usize>,
    /// Whether the match starts on the row of the cursor.
    pub is_current: bool,
}

/// By row index, the parts of its line highlighted as matches of the search.
pub type SearchMarks = BTreeMap<usize, Vec<SearchMark>>;

/// `line`, whose spans display the text `sources` says of their line, with the text `marks` (in
/// bytes, in the line) patched with their style. A span whose text isn't its source (like a
/// replaced invisible character) is patched whole if a mark covers a part of its source.
fn marked(
    line: &Line<'static>,
    sources: &LineSources,
    marks: &[(Range<usize>, Style)],
) -> Line<'static> {
    let spans = line.spans.iter().enumerate().flat_map(|(index, span)| {
        let Some(source) = index
            .checked_sub(sources.first_span_index)
            .and_then(|source_index| sources.ranges.get(source_index))
        else {
            return vec![span.clone()];
        };
        let overlapping: Vec<_> = marks
            .iter()
            .filter(|(range, _)| range.start < source.end && source.start < range.end)
            .collect();
        if overlapping.is_empty() {
            return vec![span.clone()];
        }
        let text = span.content.as_ref();
        let is_source = text.len() == source.len();
        // The boundaries of the marks in the text of the span.
        let mut boundaries: Vec<_> = [0, text.len()]
            .into_iter()
            .chain(overlapping.iter().flat_map(|(range, _)| {
                [range.start, range.end]
                    .map(|boundary| boundary.clamp(source.start, source.end) - source.start)
            }))
            .filter(|&boundary| {
                (is_source && text.is_char_boundary(boundary))
                    || boundary == 0
                    || boundary == text.len()
            })
            .collect();
        boundaries.sort_unstable();
        boundaries.dedup();
        boundaries
            .windows(2)
            .map(|bounds| {
                let (start, end) = (bounds[0], bounds[1]);
                let style = overlapping
                    .iter()
                    .filter(|(range, _)| {
                        !is_source
                            || (range.start < source.start + end
                                && source.start + start < range.end)
                    })
                    .fold(span.style, |style, (_, mark_style)| {
                        style.patch(*mark_style)
                    });
                Span::styled(text[start..end].to_string(), style)
            })
            .collect()
    });
    Line::from(spans.collect::<Vec<_>>()).style(line.style)
}

impl Row {
    /// The content of the row, with the parts of its line `marks` highlighted with the styles of
    /// the matches of `theme`.
    fn marked_content(&self, marks: &[SearchMark], theme: &Theme) -> Content {
        let styled = |half: Half| -> Vec<(Range<usize>, Style)> {
            marks
                .iter()
                .filter(|mark| mark.half == half)
                .map(|mark| {
                    let style = if mark.is_current {
                        theme.current_search_match
                    } else {
                        theme.search_match
                    };
                    (mark.range.clone(), style)
                })
                .collect()
        };
        match &self.content {
            Content::Text(line) => {
                Content::Text(marked(line, &self.sources.left, &styled(Half::Whole)))
            }
            Content::Split { left, right } => Content::Split {
                left: marked(left, &self.sources.left, &styled(Half::Left)),
                right: marked(right, &self.sources.right, &styled(Half::Right)),
            },
            Content::Rule(_) => self.content.clone(),
        }
    }
}

impl RowsView<'_> {
    /// Draw `header` over the top rows of `area`: its rule, and the file name shortened to fit on
    /// the rows above it, directly above it.
    fn render_sticky_header(&mut self, header: StickyHeader, area: Rect, buf: &mut Buffer) {
        let key = StickyFileNameKey {
            revision_index: header.revision_index,
            file_index: header.file_index,
            width: area.width,
            rows_count: header.rule_row,
        };
        let cache = &mut self.sticky_file_name_cache.0;
        if cache
            .as_ref()
            .is_none_or(|(cached_key, _)| *cached_key != key)
        {
            let file_index = usize::try_from(header.file_index.get()).expect("u32 fits in usize");
            let file = &displayed_files(&self.revisions[header.revision_index])[file_index];
            let names = sticky_file_name(file, area.width.into(), header.rule_row, self.theme);
            let contents = names
                .into_iter()
                .map(Content::Text)
                .chain(iter::once(Content::Rule(self.theme.file)))
                .collect();
            *cache = Some((key, contents));
        }
        let (_, contents) = cache.as_ref().expect("the cache was just filled");
        let covered_rows_count = (header.rule_row + 1).min(area.height.into());
        let covered = Rect {
            height: u16::try_from(covered_rows_count).expect("at most the height of the area"),
            ..area
        };
        Clear.render(covered, buf);
        // The contents are the rows of the file name, then the rule.
        let first_row = header.rule_row + 1 - contents.len();
        (first_row..covered_rows_count)
            .zip(contents)
            .for_each(|(row, content)| {
                let y = area.y + u16::try_from(row).expect("at most the height of the area");
                content.render(Rect { y, height: 1, ..area }, self.left_width, buf);
            });
    }
}

impl Widget for RowsView<'_> {
    fn render(mut self, area: Rect, buf: &mut Buffer) {
        let top = self.viewport.top;
        self.rows
            .range(top..top + usize::from(area.height))
            .zip(area.top()..area.bottom())
            .enumerate()
            .for_each(|(screen_row, (row, y))| {
                let area = Rect { y, height: 1, ..area };
                match self.search_marks.get(&(top + screen_row)) {
                    Some(marks) => {
                        row.marked_content(marks, self.theme)
                            .render(area, self.left_width, buf)
                    }
                    None => row.content.render(area, self.left_width, buf),
                }
            });
        if let Some(header) = sticky_header(self.rows, self.viewport, area.height.into()) {
            self.render_sticky_header(header, area, buf);
        }
        let cursor_y = self
            .viewport
            .cursor
            .checked_sub(self.viewport.top)
            .and_then(|row| u16::try_from(row).ok())
            .filter(|row| *row < area.height);
        if let Some(row) = cursor_y {
            highlight_cursor_row(
                buf,
                Rect { y: area.y + row, height: 1, ..area },
                self.theme.cursor,
                self.theme.cursor_shade,
            );
        }
    }
}

/// Apply the style `cursor` to the cells of `area`, except its background to the cells having a
/// background color of their own (like those of the removed and added lines), which get the
/// `shade` of their color instead. Reverse video is not undone on the cells already in reverse
/// video.
fn highlight_cursor_row(buf: &mut Buffer, area: Rect, cursor: Style, shade: Shade) {
    area.positions().for_each(|position| {
        let cell = &mut buf[position];
        let style = if cell.bg == Color::Reset {
            cursor
        } else {
            Style { bg: shade.of(cell.bg), ..cursor }
        };
        cell.set_style(style);
    });
}

/// Minimal actual scrolloff (see [`scrolloff()`]) with which the sticky rule stops on the second
/// screen row instead of scrolling above the screen like the other rows.
const MIN_SCROLLOFF_FOR_STICKY_RULE: usize = 2;

/// Maximal number of content rows hidden behind the sticky header: one behind its file name and
/// one behind its rule, which stops on the second screen row.
pub const STICKY_HEADER_MAX_HIDDEN_ROWS_COUNT: usize = 2;

/// The file name and the rule of the file displayed on the first screen row, drawn over the top
/// rows of the screen once the first row of that file name is above the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StickyHeader {
    /// Index of the revision of the file among the displayed revisions.
    revision_index: usize,
    /// Index of the file among the displayed files of its revision.
    file_index: NonMaxU32,
    /// Screen row of the rule. The file name is displayed on the rows above it.
    pub rule_row: usize,
}

/// Return the sticky header of `rows` displayed from the row `viewport.top` on a screen `height`
/// rows tall, if any.
pub fn sticky_header(
    rows: &DisplayedRows,
    viewport: Viewport,
    height: usize,
) -> Option<StickyHeader> {
    let top_row = rows.get(viewport.top)?;
    let file_index = top_row.file_index?;
    let is_in_file = |row: &Row| {
        row.revision_index == top_row.revision_index && row.file_index == Some(file_index)
    };
    let name_row_index = viewport.top
        - rows
            .range(0..viewport.top)
            .rev()
            .position(|row| !is_in_file(row))
            .unwrap_or(viewport.top);
    if name_row_index == viewport.top {
        return None;
    }
    let rule_row_index = name_row_index
        + rows
            .range(name_row_index..rows.len())
            .position(|row| matches!(row.content, Content::Rule(_)))?;
    let last_row_index = viewport.top
        + rows
            .range(viewport.top..rows.len())
            .position(|row| !is_in_file(row))
            .unwrap_or(rows.len() - viewport.top)
        - 1;
    let lowest_rule_row = last_row_index
        .saturating_sub(1)
        .max(rule_row_index)
        .checked_sub(viewport.top)?;
    let rule_row = if scrolloff(height) >= MIN_SCROLLOFF_FOR_STICKY_RULE {
        rule_row_index.saturating_sub(viewport.top).max(1)
    } else {
        rule_row_index.checked_sub(viewport.top)?
    };
    Some(StickyHeader {
        revision_index: top_row.revision_index,
        file_index,
        rule_row: rule_row.min(lowest_rule_row),
    })
}

/// Width of the percentage displayed at the end of the status bar, like `100%`.
const PERCENTAGE_WIDTH: usize = 4;

pub struct StatusBar<'a> {
    pub mode: Mode,
    /// Displayed in place of the space before the mode name, while work runs in the background.
    pub spinner: Option<&'static str>,
    /// Displayed after the mode, and a blank column. It is cropped, and its last column displays
    /// `…`, if it doesn't fit before a blank column and the right end.
    pub content: Line<'static>,
    /// The column of the terminal cursor in [`Self::content`], if it is displayed: the content
    /// is then cropped on the left, if needed, so that it is displayed.
    pub content_cursor: Option<usize>,
    /// The number of the match the cursor is on among the matches of the search, displayed before
    /// the percentage, and a blank column, if it fits.
    pub match_count: Option<String>,
    /// Position of the cursor among the rows, displayed right-aligned on the last
    /// [`PERCENTAGE_WIDTH`] columns. Hidden if it doesn't fit after the mode and a blank column.
    pub percentage: Option<Percentage>,
    pub theme: &'a Theme,
}

impl StatusBar<'_> {
    /// The mode name, the width of the content, the right end, and the number of columns cropped
    /// at the start of the content, on the status bar `area`.
    fn layout(&self, area: Rect) -> (Span<'static>, usize, String, usize) {
        let style = match self.mode {
            Mode::Review => self.theme.review_mode,
            Mode::Search => self.theme.search_mode,
        };
        let mode = Span::styled(
            format!("{}{} ", self.spinner.unwrap_or(" "), self.mode.name()),
            style,
        );
        let after_mode_width = usize::from(area.width).saturating_sub(mode.width() + 1);
        let percentage = self.percentage.map(|percentage| {
            let text = match percentage {
                Percentage::Exact(percent) => format!("{percent}%"),
                Percentage::Estimated(percent) => format!("~{percent}%"),
            };
            format!("{text:>PERCENTAGE_WIDTH$}")
        });
        let right_end = [self.match_count.clone(), percentage]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ");
        let right_end = if right_end.width() <= after_mode_width {
            right_end
        } else {
            String::new()
        };
        let content_width = if right_end.is_empty() {
            after_mode_width
        } else {
            // A blank column between the content and the right end.
            after_mode_width.saturating_sub(right_end.width() + 1)
        };
        let cropped_columns_count = self
            .content_cursor
            .map_or(0, |cursor| (cursor + 1).saturating_sub(content_width));
        (mode, content_width, right_end, cropped_columns_count)
    }

    /// The position of the terminal cursor on the status bar `area`, if it is displayed.
    pub fn cursor_position(&self, area: Rect) -> Option<Position> {
        let cursor = self.content_cursor?;
        let (mode, _, _, cropped_columns_count) = self.layout(area);
        let x = usize::from(area.x) + mode.width() + 1 + cursor - cropped_columns_count;
        Some(Position::new(u16::try_from(x).ok()?, area.y))
    }
}

impl Widget for StatusBar<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let (mode, content_width, right_end, cropped_columns_count) = self.layout(area);
        let mut spans = vec![mode, Span::raw(" ")];
        let content = left_cropped(self.content, cropped_columns_count);
        spans.extend(cropped(content, content_width).spans);
        Line::from(spans)
            .style(self.theme.status_bar)
            .render(area, buf);
        if !right_end.is_empty() {
            let width = u16::try_from(right_end.width()).unwrap_or(area.width);
            Span::styled(right_end, self.theme.status_bar_content)
                .render(Rect { x: area.right() - width, width, ..area }, buf);
        }
    }
}

/// `line` without its first `columns_count` columns.
fn left_cropped(line: Line<'static>, columns_count: usize) -> Line<'static> {
    if columns_count == 0 {
        return line;
    }
    let mut skipped = 0;
    let spans: Vec<_> = line
        .spans
        .iter()
        .flat_map(|span| {
            span.content
                .chars()
                .map(|c| (c, span.style))
                .collect::<Vec<_>>()
        })
        .skip_while(|(c, _)| {
            let skip = skipped < columns_count;
            skipped += c.width().unwrap_or(0);
            skip
        })
        .map(|(c, style)| Span::styled(c.to_string(), style))
        .collect();
    Line::from(spans).style(line.style)
}

/// Position of the cursor among the rows, in percent, rounded down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Percentage {
    Exact(usize),
    /// Displayed after a `~`. Below 100: only the last row is at 100 %, where it is exact.
    Estimated(usize),
}

/// Return the position of the row `cursor_row_index` among the `rows`, in percent rounded down:
/// 100 on the last row. `None` if there are no rows.
///
/// Until the rows of all the revisions are built, it is estimated from the estimated numbers of
/// lines of the revisions `lines_counts` (see [`estimated_lines_count()`]; the revisions not loaded
/// count as the average of the others) and the line of the cursor row in its revision. It is exact
/// on the last row.
fn percentage(
    rows: &DisplayedRows,
    cursor_row_index: usize,
    lines_counts: &[Option<usize>],
) -> Option<Percentage> {
    let cursor_row = rows.get(cursor_row_index)?;
    // The revisions after the last one displayed are hidden once they are built.
    let is_last_row = cursor_row_index + 1 == rows.len()
        && (cursor_row.revision_index + 1..rows.revisions_count())
            .all(|revision_index| rows.is_built(revision_index));
    if is_last_row || rows.all_built() {
        return cursor_percentage(cursor_row_index, rows.len()).map(Percentage::Exact);
    }
    let (known_lines_count, known_count) = lines_counts
        .iter()
        .flatten()
        .fold((0, 0), |(sum, count), lines_count| {
            (sum + lines_count, count + 1)
        });
    let average_lines_count = known_lines_count / known_count.max(1);
    let estimated_lines_count = |revision_index: usize| {
        lines_counts
            .get(revision_index)
            .copied()
            .flatten()
            .unwrap_or(average_lines_count)
    };
    let revision_index = cursor_row.revision_index;
    let lines_count_before: usize = (0..revision_index).map(estimated_lines_count).sum();
    let lines_count_from: usize = (revision_index..rows.revisions_count())
        .map(estimated_lines_count)
        .sum();
    // The position in its revision is the fraction of its lines up to the cursor row.
    let built_lines_count = rows
        .revision_rows(revision_index)
        .last()
        .map_or(1, |row| row.line_index + 1);
    let position = lines_count_before * built_lines_count
        + (cursor_row.line_index + 1) * estimated_lines_count(revision_index);
    let percent = position.saturating_mul(100)
        / ((lines_count_before + lines_count_from) * built_lines_count).max(1);
    Some(Percentage::Estimated(percent))
}

/// Return the position of the row `cursor_row_index` among `rows_count` rows, in percent rounded
/// down: 100 on the last row. `None` if there are no rows.
fn cursor_percentage(cursor_row_index: usize, rows_count: usize) -> Option<usize> {
    (cursor_row_index + 1)
        .saturating_mul(100)
        .checked_div(rows_count)
}

/// `line`, if it is at most `width` columns wide, otherwise its first `width - 1` columns followed
/// by `…`, with the style of the last character kept.
fn cropped(line: Line<'static>, width: usize) -> Line<'static> {
    if line.width() <= width {
        return line;
    }
    let kept = width.saturating_sub(1);
    let styled_chars = line.spans.iter().flat_map(|span| {
        span.content
            .chars()
            .map(|c| (c, span.style))
            .collect::<Vec<_>>()
    });
    let mut used = 0;
    let mut chars: Vec<_> = styled_chars
        .take_while(|(c, _)| {
            used += c.width().unwrap_or(0);
            used <= kept
        })
        .collect();
    let style = chars.last().map_or(line.style, |(_, style)| *style);
    chars.push(('…', style));
    Line::from(
        chars
            .into_iter()
            .map(|(c, style)| Span::styled(c.to_string(), style))
            .collect::<Vec<_>>(),
    )
}

/// A message displayed over the revisions, until a key is pressed.
#[derive(Debug, Clone, PartialEq)]
pub enum ErrorModal {
    /// The keys of the config file at `path` that are not settings.
    UnknownSettings {
        path: PathBuf,
        unknown_settings: Vec<UnknownSetting>,
    },
    /// The C/C++ compiler cannot be run, so the grammars cannot be built: `error` says why.
    MissingCompiler { error: String },
    /// The grammars that cannot be fetched or built, with their error.
    GrammarFailures(Vec<(String, String)>),
}

impl ErrorModal {
    fn title(&self) -> String {
        match self {
            ErrorModal::UnknownSettings { path, .. } => {
                format!("Unknown key in config file: {}", path.display())
            }
            ErrorModal::MissingCompiler { .. } => {
                "Grammars cannot be built: no C/C++ compiler".to_string()
            }
            ErrorModal::GrammarFailures(_) => "Grammars cannot be fetched or built".to_string(),
        }
    }

    /// The warning `n` silences, if it can be silenced.
    pub fn warning(&self) -> Option<Warning> {
        match self {
            ErrorModal::UnknownSettings { .. } => None,
            ErrorModal::MissingCompiler { .. } => Some(Warning::MissingCompiler),
            ErrorModal::GrammarFailures(_) => Some(Warning::GrammarFailures),
        }
    }

    /// What closes the modal, displayed in its bottom border.
    fn close_text(&self) -> &'static str {
        match self.warning() {
            Some(_) => CLOSE_OR_SILENCE_MODAL,
            None => CLOSE_MODAL,
        }
    }

    fn lines(&self) -> Vec<String> {
        match self {
            ErrorModal::UnknownSettings { unknown_settings, .. } => unknown_settings
                .iter()
                .map(|unknown_setting| {
                    format!("line {}: {unknown_setting}", unknown_setting.line_number)
                })
                .collect(),
            ErrorModal::MissingCompiler { error } => vec![
                format!("The grammars of the languages cannot be built: {error}"),
                "They are built again at each start of reedi.".to_string(),
            ],
            ErrorModal::GrammarFailures(failures) => iter::once(
                "They are tried again after an update of reedi, or by `reedi --grammar fetch` and \
                 `reedi --grammar build`:"
                    .to_string(),
            )
            .chain(failures.iter().map(|(grammar_id, error)| {
                // The output of the compiler can be long.
                let first_line = error.lines().next().unwrap_or_default();
                format!("{grammar_id}: {first_line}")
            }))
            .collect(),
        }
    }
}

/// Displayed centered in the bottom border of the modals.
const CLOSE_MODAL: &str = "Press any key to close";

/// Displayed centered in the bottom border of the modals of the warnings that can be silenced.
const CLOSE_OR_SILENCE_MODAL: &str = "Press n to never show this again, any other key to close";

/// The blank columns and rows between the border of the error modal and its content.
const ERROR_MODAL_PADDING: u16 = 1;

/// The columns (or rows) of the error modal around its content: its border and its padding, on
/// both sides.
const ERROR_MODAL_FRAME_SIZE: usize = 2 * (1 + ERROR_MODAL_PADDING as usize);

/// `error_modal` centered in the area, with a border and a blank row above and below its content,
/// as wide as its content (at most the width of the area), its long lines being wrapped. The border
/// has heavy lines and the error style, and the title the error style in reverse video.
/// `CLOSE_MODAL` is in the bottom border.
struct ErrorModalView<'a> {
    error_modal: &'a ErrorModal,
    theme: &'a Theme,
}

impl Widget for ErrorModalView<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let title = format!(" {} ", self.error_modal.title());
        let close = format!(" {} ", self.error_modal.close_text());
        let max_width = usize::from(area.width).saturating_sub(ERROR_MODAL_FRAME_SIZE);
        // Like the hunks, the content is not displayed if it is too narrow to be wrapped.
        let rows: Vec<_> = self
            .error_modal
            .lines()
            .iter()
            .map(|line| {
                let line = Part::content(line, Style::new());
                wrapped(
                    &[line],
                    Breaks::Words,
                    FinalCr::Shown,
                    max_width,
                    self.theme,
                )
            })
            .collect::<Result<Vec<_>, _>>()
            .map(|rows| rows.into_iter().flatten().collect())
            .unwrap_or_default();
        let content_width = rows
            .iter()
            .map(|row| row.columns_count)
            .chain([title.width(), close.width()])
            .max()
            .unwrap_or(0)
            .min(max_width);
        let width = u16::try_from(content_width + ERROR_MODAL_FRAME_SIZE)
            .unwrap_or(u16::MAX)
            .min(area.width);
        let height = u16::try_from(rows.len() + ERROR_MODAL_FRAME_SIZE)
            .unwrap_or(u16::MAX)
            .min(area.height);
        let error_modal_area = Rect::new(
            area.x + (area.width - width) / 2,
            area.y + (area.height - height) / 2,
            width,
            height,
        );
        let block = Block::bordered()
            .border_type(BorderType::Thick)
            .title(Line::styled(title, self.theme.error.reversed()))
            .border_style(self.theme.error)
            .title_bottom(Line::styled(close, self.theme.error).centered())
            .padding(Padding::uniform(ERROR_MODAL_PADDING));
        let inner = block.inner(error_modal_area);
        Clear.render(error_modal_area, buf);
        block.render(error_modal_area, buf);
        rows.into_iter()
            .zip(inner.top()..inner.bottom())
            .for_each(|(row, y)| {
                buf.set_line(inner.x, y, &Line::from(row.spans), inner.width);
                if inner.width > 0 {
                    mark_left_to_right(buf, inner.x, y);
                }
            });
    }
}

/// The content of the status bar (after the mode) while the cursor is on the revision `index` of
/// `revisions`, the displayed revisions.
///
/// The summary is displayed as is, but for the left-to-right mark before it, so that its
/// right-to-left text does not move the rest of the status bar.
pub fn revision_status(revisions: &Revisions, index: usize, theme: &Theme) -> Line<'static> {
    let todo_entries = &revisions.groups().todo_entries;
    let todo_position = || {
        format!(
            "todo {}/{}",
            index - todo_entries.start + 1,
            todo_entries.len()
        )
    };
    let text = match &revisions[index] {
        Revision::Commit(commit) => match &commit.todo_action {
            Some(action) => format!(
                "{}: {action} {} {LEFT_TO_RIGHT_MARK}{}",
                todo_position(),
                commit.short_hash(),
                commit.subject
            ),
            None => format!(
                "commit {}/{}: {} {LEFT_TO_RIGHT_MARK}{}",
                index + 1,
                revisions.groups().commits.len(),
                commit.short_hash(),
                commit.subject
            ),
        },
        Revision::TodoEntry(entry) => format!(
            "{}: {} {LEFT_TO_RIGHT_MARK}{}",
            todo_position(),
            entry.action,
            entry.summary
        ),
        Revision::Index(index) => {
            let mut text = match next_commit_target(&index.next_commit, theme) {
                Some(target) => format!("index for {}", target.text),
                None => "index".to_string(),
            };
            if !index.subject.is_empty() {
                text += &format!(": {LEFT_TO_RIGHT_MARK}{}", index.subject);
            }
            text
        }
        Revision::WorkingDirectory(working_directory) => {
            let conflicts_count = (0..revisions.len())
                .filter_map(|revision_index| revisions.get(revision_index))
                .find_map(|revision| match revision {
                    Revision::Index(index) => Some(working_directory.conflicts_count(index)),
                    _ => None,
                })
                .unwrap_or(0);
            let status = Span::styled("working directory", theme.status_bar_content);
            return match conflicts_count {
                0 => Line::from(status),
                count => {
                    let conflicts = if count == 1 { "conflict" } else { "conflicts" };
                    Line::from(vec![
                        status,
                        Span::styled(" ", theme.status_bar_content),
                        Span::styled(format!("({count} {conflicts} left)"), theme.error),
                    ])
                }
            };
        }
    };
    Line::from(Span::styled(text, theme.status_bar_content))
}

/// Index, among the displayed revisions, of the revision displayed by the row `row_index` of
/// `rows`.
///
/// The separator line between two revisions is the first line of the next revision (the
/// separator below the last revision belongs to it).
pub fn revision_index(rows: &DisplayedRows, row_index: usize) -> usize {
    rows.get(row_index)
        .or(rows.last())
        .map_or(0, |row| row.revision_index)
}

/// The content of the status bar (after the mode) while the number `count` is pending: the next
/// command will be repeated `count` times.
pub fn pending_count_status(count: usize, theme: &Theme) -> Line<'static> {
    Line::from(Span::styled(
        format!("The next command will be repeated {count} times"),
        theme.status_bar_content,
    ))
}

/// Row of the header (its first row) of the revision `revision_index` of `rows`, the rows of the
/// displayed revisions. It is below the separator line of the revision, if any.
pub fn header_row(rows: &DisplayedRows, revision_index: usize) -> Option<usize> {
    let first_row_index = rows.first_row_index(revision_index)?;
    if matches!(rows[first_row_index].content, Content::Rule(_)) {
        Some(first_row_index + 1)
    } else {
        Some(first_row_index)
    }
}

/// Row of the header of the revision `count` revisions after the one displayed by the row
/// `row_index` of `rows`, or of the last revision if there are not enough of them, the revisions
/// without rows after it (hidden, or not built) being skipped. It is `row_index` if no revision
/// after its own has rows up to there.
///
/// The separator line between two revisions is the first line of the next revision: it belongs
/// to the revision below it.
pub fn next_revision(rows: &DisplayedRows, row_index: usize, count: usize) -> usize {
    let revision = revision_index(rows, row_index);
    let last_revision_index = rows.revisions_count().saturating_sub(1);
    let target_index = revision.saturating_add(count).min(last_revision_index);
    (revision + 1..=target_index)
        .rev()
        .find_map(|revision_index| header_row(rows, revision_index))
        .unwrap_or(row_index)
}

/// Row of the header of the revision `count` revisions before the one displayed by the row
/// `row_index` of `rows`, where the revision displayed by `row_index` itself counts as the first
/// one if `row_index` is below its header. It is the header of the first revision if there are
/// not enough of them, the revisions without rows before it (hidden, or not built) being
/// skipped, and `row_index` if it is on or above the header of the first revision with rows.
pub fn previous_revision(rows: &DisplayedRows, row_index: usize, count: usize) -> usize {
    let revision = revision_index(rows, row_index);
    let Some(header_row_index) = header_row(rows, revision) else {
        return row_index;
    };
    let revisions_back_count = if row_index > header_row_index {
        count.saturating_sub(1)
    } else {
        count
    };
    (revision.saturating_sub(revisions_back_count)..=revision)
        .find_map(|revision_index| header_row(rows, revision_index))
        .unwrap_or(row_index)
}

/// Number of lines of the version of `file` before the change.
pub fn before_lines_count(file: &FileDiff) -> usize {
    before_lines(file).len()
}

/// A row `+`, `-` and the double clicks act on, but the separator lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FoldTarget {
    /// A row of the name, or the rule below it, of the displayed file `file_index` of the revision
    /// `revision_index`.
    FileName {
        revision_index: usize,
        file_index: usize,
    },
    /// A row of the displayed hunk `displayed_hunk_index` (see [`folding::displayed_hunks()`]) of
    /// the displayed file `file_index` of the revision `revision_index`, whose rows are
    /// `row_indexes`.
    Hunk {
        revision_index: usize,
        file_index: usize,
        displayed_hunk_index: usize,
        row_indexes: RangeInclusive<usize>,
    },
}

/// Whether `row` is the blank row separating two hunks.
fn is_blank(row: &Row) -> bool {
    matches!(&row.content, Content::Text(line) if line.spans.is_empty())
}

/// What `+`, `-` and the double clicks act on at the row `row_index` of `rows`, if anything (but
/// the separator lines).
pub fn fold_target(rows: &DisplayedRows, row_index: usize) -> Option<FoldTarget> {
    let row = rows.get(row_index)?;
    let file = row.file_index?;
    let same_file = |index: usize| {
        rows.get(index).is_some_and(|other| {
            other.revision_index == row.revision_index && other.file_index == Some(file)
        })
    };
    let file_start = (0..=row_index)
        .rev()
        .take_while(|&index| same_file(index))
        .last()?;
    let rule_index = (file_start..=row_index)
        .chain(row_index + 1..)
        .take_while(|&index| same_file(index))
        .find(|&index| matches!(rows[index].content, Content::Rule(_)))?;
    let revision_index = row.revision_index;
    let file_index = usize::try_from(file.get()).expect("u32 fits in usize");
    if row_index <= rule_index {
        return Some(FoldTarget::FileName { revision_index, file_index });
    }
    if is_blank(row) {
        return None;
    }
    let in_hunk = |index: usize| same_file(index) && !is_blank(&rows[index]);
    let first = (rule_index + 1..=row_index)
        .rev()
        .take_while(|&index| in_hunk(index))
        .last()?;
    let last = (row_index..).take_while(|&index| in_hunk(index)).last()?;
    let displayed_hunk_index = (rule_index + 1..first)
        .filter(|&index| is_blank(&rows[index]))
        .count();
    Some(FoldTarget::Hunk {
        revision_index,
        file_index,
        displayed_hunk_index,
        row_indexes: first..=last,
    })
}

/// What tells a row apart from the others of its revision, whatever is folded around it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKey {
    /// The `row_offset`-th row displaying the line of a hunk numbered `numbers`.
    HunkLine {
        revision_index: usize,
        file_index: Option<NonMaxU32>,
        numbers: RowLineNumbers,
        row_offset: usize,
    },
    /// The `row_offset`-th row of a file that displays no line of a hunk (its name or its rule).
    File {
        revision_index: usize,
        file_index: NonMaxU32,
        row_offset: usize,
    },
    /// The `row_offset`-th row of the line `line_index` (outside the files).
    Line {
        revision_index: usize,
        line_index: usize,
        row_offset: usize,
    },
}

/// The key of the row `row_index` of `rows`, if it exists.
pub fn row_key(rows: &DisplayedRows, row_index: usize) -> Option<RowKey> {
    let row = rows.get(row_index)?;
    let revision_index = row.revision_index;
    let offset_among = |is_same: &dyn Fn(&Row) -> bool| {
        (0..row_index)
            .rev()
            .take_while(|&index| is_same(&rows[index]))
            .count()
    };
    Some(match row.file_index {
        Some(file_index) if row.line_numbers.is_some() => RowKey::HunkLine {
            revision_index,
            file_index: Some(file_index),
            numbers: row.line_numbers,
            row_offset: offset_among(&|other| {
                other.revision_index == revision_index && other.line_numbers == row.line_numbers
            }),
        },
        Some(file_index) => RowKey::File {
            revision_index,
            file_index,
            row_offset: offset_among(&|other| {
                other.revision_index == revision_index && other.file_index == Some(file_index)
            }),
        },
        None => RowKey::Line {
            revision_index,
            line_index: row.line_index,
            row_offset: offset_among(&|other| {
                other.revision_index == revision_index && other.line_index == row.line_index
            }),
        },
    })
}

/// The row of `rows` whose key is `key`. A line of a hunk no longer displayed is replaced by the
/// nearest line displayed below it if `towards` is [`Edge::Top`] (the lines above it were hidden),
/// above it if it is [`Edge::Bottom`], and the nearest one otherwise.
pub fn find_row_key(rows: &DisplayedRows, key: RowKey, towards: Option<Edge>) -> Option<usize> {
    let (revision_index, row_offset) = match key {
        RowKey::HunkLine { revision_index, row_offset, .. }
        | RowKey::File { revision_index, row_offset, .. }
        | RowKey::Line { revision_index, row_offset, .. } => (revision_index, row_offset),
    };
    let start = rows.first_row_index(revision_index)?;
    let revision_rows = rows.revision_rows(revision_index);
    let matching_rows = |is_same: &dyn Fn(&Row) -> bool| -> Option<usize> {
        let first = revision_rows.iter().position(is_same)?;
        let count = revision_rows[first..]
            .iter()
            .take_while(|row| is_same(row))
            .count();
        Some(start + first + row_offset.min(count - 1))
    };
    match key {
        RowKey::HunkLine { file_index, numbers, .. } => {
            let in_file = |row: &Row| row.file_index == file_index && row.line_numbers.is_some();
            matching_rows(&|row| in_file(row) && row.line_numbers == numbers).or_else(|| {
                let before = numbers.before?.get();
                let distance = |row: &Row| {
                    let other = row.line_numbers.before?.get();
                    match towards {
                        Some(Edge::Top) if other < before => None,
                        Some(Edge::Bottom) if other > before => None,
                        _ => Some(other.abs_diff(before)),
                    }
                };
                let nearest = revision_rows
                    .iter()
                    .filter(|row| in_file(row))
                    .filter_map(|row| Some((distance(row)?, row.line_numbers)))
                    .min_by_key(|(distance, _)| *distance)?
                    .1;
                matching_rows(&|row| in_file(row) && row.line_numbers == nearest)
            })
        }
        RowKey::File { file_index, .. } => {
            matching_rows(&|row| row.file_index == Some(file_index) && !row.line_numbers.is_some())
        }
        RowKey::Line { line_index, .. } => matching_rows(&|row| row.line_index == line_index),
    }
}

/// Indexes of the first row of the name of each file of `rows`, in all the displayed revisions.
pub fn first_file_name_rows(rows: &DisplayedRows) -> impl Iterator<Item = usize> {
    let file_of = |row: &Row| (row.revision_index, row.file_index);
    rows.iter()
        .enumerate()
        .scan(None, move |previous_file, (row_index, row)| {
            let is_first = row.file_index.is_some() && *previous_file != Some(file_of(row));
            *previous_file = Some(file_of(row));
            Some((row_index, is_first))
        })
        .filter(|&(_, is_first)| is_first)
        .map(|(row_index, _)| row_index)
}

/// Whether the row `row_index` of `rows` is the first row of the name of a file.
pub fn starts_file_name(rows: &DisplayedRows, row_index: usize) -> bool {
    let file_of = |row: &Row| (row.revision_index, row.file_index);
    rows.get(row_index).is_some_and(|row| {
        let previous_file = row_index
            .checked_sub(1)
            .and_then(|previous_index| rows.get(previous_index))
            .map(file_of);
        row.file_index.is_some() && previous_file != Some(file_of(row))
    })
}

/// Whether the row `row_index` of `rows` is where `f` and `F` stop: the first row of the name of
/// a file, or the header of a revision.
pub fn starts_file_or_revision(rows: &DisplayedRows, row_index: usize) -> bool {
    starts_file_name(rows, row_index)
        || rows
            .get(row_index)
            .is_some_and(|row| header_row(rows, row.revision_index) == Some(row_index))
}

/// Row where `f` stops (see [`starts_file_or_revision()`]) `count` stops after the row
/// `row_index` of `rows`, or the last stop if there are not enough of them. It is `row_index` if
/// no stop is below it.
pub fn next_file_or_revision(rows: &DisplayedRows, row_index: usize, count: usize) -> usize {
    (row_index + 1..rows.len())
        .filter(|&stop_row_index| starts_file_or_revision(rows, stop_row_index))
        .take(count)
        .last()
        .unwrap_or(row_index)
}

/// Row where `F` stops (see [`starts_file_or_revision()`]) `count` stops before the row
/// `row_index` of `rows`, or the first stop if there are not enough of them. It is `row_index` if
/// no stop is above it.
pub fn previous_file_or_revision(rows: &DisplayedRows, row_index: usize, count: usize) -> usize {
    (0..row_index.min(rows.len()))
        .rev()
        .filter(|&stop_row_index| starts_file_or_revision(rows, stop_row_index))
        .take(count)
        .last()
        .unwrap_or(row_index)
}

/// What the search displays.
#[derive(Debug, Default)]
pub struct SearchDisplay {
    pub marks: SearchMarks,
    /// The search line in search mode, with the column of the terminal cursor in it.
    pub line: Option<(Line<'static>, usize)>,
    /// Displayed in the status bar instead of the revision the cursor is on.
    pub message: Option<Line<'static>>,
    /// The number of the match the cursor is on, and the number of matches.
    pub match_count: Option<String>,
}

/// Draw `rows` (displaying `revisions`, their split rows having a left half `left_width` columns
/// wide), with the matches of the search highlighted as `search` says, the status bar on the last
/// line of the screen, and `error_modal` over them. The status bar displays the search line in
/// search mode, or the number `pending_count` while there is one, or the message of the search,
/// or the revision the cursor is on; then the match count of the search, and the position of the
/// cursor in percent, estimated with `lines_counts` until the rows of all the revisions are built
/// (see [`percentage()`]).
///
/// `viewport` is first scrolled like [`Viewport::fit_or_pin()`] with `pinned_screen_row`.
/// `sticky_file_name_cache` must be used only with `revisions` and `theme`.
#[allow(clippy::too_many_arguments)]
pub fn draw(
    frame: &mut Frame,
    revisions: &Revisions,
    rows: &DisplayedRows,
    lines_counts: &[Option<usize>],
    viewport: &mut Viewport,
    pinned_screen_row: Option<usize>,
    left_width: u16,
    mode: Mode,
    spinner: Option<&'static str>,
    pending_count: Option<usize>,
    search: &SearchDisplay,
    error_modal: Option<&ErrorModal>,
    theme: &Theme,
    sticky_file_name_cache: &mut StickyFileNameCache,
) {
    let [content, status_bar] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(STATUS_BAR_HEIGHT)])
            .areas(frame.area());
    let empty_rows_above_count =
        viewport.fit_or_pin(pinned_screen_row, rows.len(), content.height.into());
    let viewport = *viewport;
    let [_, rows_area] = Layout::vertical([
        Constraint::Length(u16::try_from(empty_rows_above_count).unwrap_or(u16::MAX)),
        Constraint::Min(0),
    ])
    .areas(content);
    frame.render_widget(
        RowsView {
            rows,
            revisions,
            viewport,
            left_width,
            theme,
            sticky_file_name_cache,
            search_marks: &search.marks,
        },
        rows_area,
    );
    let (content, content_cursor) = if let Some((line, cursor)) = &search.line {
        (line.clone(), Some(*cursor))
    } else if let Some(count) = pending_count {
        (pending_count_status(count, theme), None)
    } else if let Some(message) = &search.message {
        (message.clone(), None)
    } else if revisions.is_empty() {
        (Line::default(), None)
    } else {
        (
            revision_status(revisions, revision_index(rows, viewport.cursor), theme),
            None,
        )
    };
    let status = StatusBar {
        mode,
        spinner,
        content,
        content_cursor,
        match_count: search.match_count.clone(),
        percentage: percentage(rows, viewport.cursor, lines_counts),
        theme,
    };
    let cursor_position = status.cursor_position(status_bar);
    frame.render_widget(status, status_bar);
    if let Some(position) = cursor_position {
        frame.set_cursor_position(position);
    }
    if let Some(error_modal) = error_modal {
        frame.render_widget(ErrorModalView { error_modal, theme }, frame.area());
    }
}

#[cfg(test)]
mod tests {
    use gix::ObjectId;
    use gix::refs::FullName;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::style::Color;
    use ratatui::style::Modifier;
    use reediif::diff::unmerged;
    use reediif::model::Texts;
    use reediif::test_support::line;
    use reediif::test_support::modified;
    use reediif::test_support::unchanged;

    use super::*;
    use crate::fake;
    use crate::folding::FileFolding;
    use crate::test_support::NOT_CANCELLED;
    use crate::test_support::backend_without_left_to_right_marks;
    use crate::test_support::fifty_fifty_left_width;
    use crate::test_support::file_at;
    use crate::test_support::file_at_mut;
    use crate::test_support::file_name_row_indexes;
    use crate::test_support::file_with_two_hunks;
    use crate::test_support::header_row_indexes;
    use crate::test_support::revisions_of;
    use crate::test_support::rows_of;
    use crate::test_support::short_commits;
    use crate::test_support::unknown_settings_error_modal;
    use crate::test_support::without_left_to_right_marks;
    use crate::theme::Theme;

    /// All the rows displaying `revisions` on a screen `width` columns wide, split 50/50.
    fn fifty_fifty_rows(
        revisions: &[Revision],
        width: u16,
        theme: &Theme,
    ) -> Result<DisplayedRows, RowsError> {
        rows(
            revisions,
            &PairsCache::new(revisions.len()),
            width,
            fifty_fifty_left_width(width),
            theme,
            /* syntax */ None,
            &DateDisplay::for_snapshots(),
            &NOT_CANCELLED,
        )
    }

    /// The rows being built for a screen `width` columns wide, split 50/50.
    fn new_rows<'a>(width: u16, theme: &'a Theme, dates: &'a DateDisplay) -> Rows<'a> {
        Rows::new(
            width,
            fifty_fifty_left_width(width),
            theme,
            dates,
            &NOT_CANCELLED,
        )
    }

    /// The rows of `revision`, including the separator below it.
    fn revision_rows(revision: &Revision, width: u16, theme: &Theme) -> Vec<Row> {
        let dates = DateDisplay::for_snapshots();
        let mut rows = new_rows(width, theme, &dates);
        rows.revision(revision).unwrap();
        rows.rows
    }

    fn commit_rows(commit: &Commit, width: u16, theme: &Theme) -> Vec<Row> {
        revision_rows(&Revision::Commit(commit.clone()), width, theme)
    }

    /// The rows of `file`, starting with the blank row above the file name.
    fn file_rows(file: &FileDiff, width: u16, theme: &Theme) -> Vec<Row> {
        let dates = DateDisplay::for_snapshots();
        let mut rows = new_rows(width, theme, &dates);
        rows.file(/* file_index */ 0, file).unwrap();
        rows.rows
    }

    /// A row of the first line.
    fn row(content: Content) -> Row {
        Row {
            content,
            line_index: 0,
            anchor_offset: AnchorOffset::Whole(0),
            revision_index: 0,
            file_index: None,
            line_numbers: RowLineNumbers::default(),
            sources: RowSources::default(),
        }
    }

    fn text(line: &Line) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    fn text_of_row(row: &Row) -> (String, String) {
        match &row.content {
            Content::Text(line) => (text(line), String::new()),
            Content::Split { left, right } => (text(left), text(right)),
            Content::Rule(_) => (String::new(), String::new()),
        }
    }

    /// The text of the first row of `rows` whose left half starts with `prefix`.
    fn row_starting_with(rows: &[Row], prefix: &str) -> (String, String) {
        rows.iter()
            .map(text_of_row)
            .find(|(left, _)| left.starts_with(prefix))
            .unwrap()
    }

    /// The header of `commit`, on a single row.
    fn header(commit: &Commit, theme: &Theme) -> Line<'static> {
        let WrappedRow { spans, .. } = wrapped(
            &header_parts(commit, theme, &DateDisplay::for_snapshots()),
            Breaks::Words,
            FinalCr::Shown,
            /* width */ 1000,
            theme,
        )
        .unwrap()
        .remove(0);
        Line::from(spans)
    }

    /// The style of the first span of `line` whose content is `content`.
    fn style_in(line: &Line, content: &str) -> Style {
        line.spans
            .iter()
            .find(|span| span.content == content)
            .unwrap()
            .style
    }

    /// The style of each character of the first occurrence of `content` in `line`, whatever the
    /// spans `content` is split into.
    fn styles_of(line: &Line, content: &str) -> Vec<Style> {
        let characters: Vec<_> = line
            .spans
            .iter()
            .flat_map(|span| span.content.chars().map(|c| (c, span.style)))
            .collect();
        let len = content.chars().count();
        let start = characters
            .windows(len)
            .position(|window| window.iter().map(|(c, _)| *c).eq(content.chars()))
            .unwrap_or_else(|| panic!("{content:?} is not in {:?}", text(line)));
        characters[start..start + len]
            .iter()
            .map(|(_, style)| *style)
            .collect()
    }

    /// The themes with colors.
    fn themes() -> [Theme; 2] {
        [Theme::dark(), Theme::light()]
    }

    /// The screen displaying `commits`, without the left-to-right marks.
    fn render(
        commits: &[Commit],
        width: u16,
        height: u16,
        viewport: Viewport,
        theme: &Theme,
    ) -> TestBackend {
        render_with_error_modal(commits, width, height, viewport, None, theme)
    }

    #[test]
    fn rows_of_a_pinned_cursor_are_drawn_below_the_empty_rows_above_the_first_row() {
        let commits = [fake::small()];
        let draw_lines = |pinned_screen_row| {
            let (buffer, _) = draw_pinned_with(
                &commits,
                /* width */ 110,
                /* height */ 30,
                Viewport::default(),
                pinned_screen_row,
                /* pending_count */ None,
                /* error_modal */ None,
                &Theme::monochrome(),
            );
            let screen = backend_without_left_to_right_marks(&buffer).to_string();
            screen.lines().map(str::to_string).collect::<Vec<_>>()
        };
        let unpinned = draw_lines(None);
        let pinned = draw_lines(Some(3));
        assert!(
            pinned[..3]
                .iter()
                .all(|line| line.trim_matches(['"', ' ']).is_empty())
        );
        // The rows, without the status bar.
        assert_eq!(pinned[3..29], unpinned[..26]);
    }

    /// The screen displaying `commits` and `error_modal`, without the left-to-right marks.
    fn render_with_error_modal(
        commits: &[Commit],
        width: u16,
        height: u16,
        viewport: Viewport,
        error_modal: Option<&ErrorModal>,
        theme: &Theme,
    ) -> TestBackend {
        let (buffer, _) = draw_with(
            commits,
            width,
            height,
            viewport,
            /* pending_count */ None,
            error_modal,
            theme,
        );
        backend_without_left_to_right_marks(&buffer)
    }

    /// The screen displaying `commits` and the number `pending_count`, without the left-to-right
    /// marks.
    fn render_pending(
        commits: &[Commit],
        width: u16,
        height: u16,
        viewport: Viewport,
        pending_count: usize,
        theme: &Theme,
    ) -> TestBackend {
        let (buffer, _) = draw_with(
            commits,
            width,
            height,
            viewport,
            Some(pending_count),
            /* error_modal */ None,
            theme,
        );
        backend_without_left_to_right_marks(&buffer)
    }

    /// The screen displaying `commits`, with the left-to-right marks, and the viewport after the
    /// screen was drawn.
    fn draw_with(
        commits: &[Commit],
        width: u16,
        height: u16,
        viewport: Viewport,
        pending_count: Option<usize>,
        error_modal: Option<&ErrorModal>,
        theme: &Theme,
    ) -> (Buffer, Viewport) {
        draw_pinned_with(
            commits,
            width,
            height,
            viewport,
            /* pinned_screen_row */ None,
            pending_count,
            error_modal,
            theme,
        )
    }

    /// Like [`draw_with()`], with the cursor pinned on `pinned_screen_row`.
    #[allow(clippy::too_many_arguments)]
    fn draw_pinned_with(
        commits: &[Commit],
        width: u16,
        height: u16,
        viewport: Viewport,
        pinned_screen_row: Option<usize>,
        pending_count: Option<usize>,
        error_modal: Option<&ErrorModal>,
        theme: &Theme,
    ) -> (Buffer, Viewport) {
        let revisions = revisions_of(commits);
        let rows = rows(
            &revisions,
            &PairsCache::new(revisions.len()),
            width,
            fifty_fifty_left_width(width),
            theme,
            /* syntax */ None,
            &DateDisplay::for_snapshots(),
            &NOT_CANCELLED,
        )
        .unwrap();
        let revisions = Revisions::from(revisions);
        let mut viewport = viewport;
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                draw(
                    frame,
                    &revisions,
                    &rows,
                    /* lines_counts */ &[],
                    &mut viewport,
                    pinned_screen_row,
                    fifty_fifty_left_width(width),
                    Mode::Review,
                    /* spinner */ None,
                    pending_count,
                    &SearchDisplay::default(),
                    error_modal,
                    theme,
                    &mut StickyFileNameCache::default(),
                )
            })
            .unwrap();
        (terminal.backend().buffer().clone(), viewport)
    }

    /// All the rows of `commits` on a single screen 110 columns wide, with the cursor on the first
    /// row.
    fn render_on_a_single_screen(commits: &[Commit], theme: &Theme) -> TestBackend {
        let height = fifty_fifty_rows(&revisions_of(commits), /* width */ 110, theme)
            .unwrap()
            .len()
            + 1;
        render(
            commits,
            /* width */ 110,
            height as u16,
            Viewport::default(),
            theme,
        )
    }

    /// The text of each row displaying `commits` on a single screen 110 columns wide, without the
    /// status bar.
    fn screen_rows(commits: &[Commit], theme: &Theme) -> Vec<String> {
        let backend = render_on_a_single_screen(commits, theme);
        let buffer = backend.buffer();
        let height = buffer.area.height - STATUS_BAR_HEIGHT;
        (0..height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect()
            })
            .collect()
    }

    /// A fake commit displayed on a single screen, for the tests where its content does not
    /// matter.
    fn short_commit() -> Commit {
        fake::ltr_then_rtl_summary()
    }

    /// The order of the commits is kept: they are given in reverse topological order (oldest
    /// first).
    #[test]
    fn rows_of_all_commits_are_displayed_one_after_the_other_in_reverse_topological_order() {
        let commits = short_commits();
        let expected: Vec<_> = commits
            .iter()
            .flat_map(|commit| screen_rows(std::slice::from_ref(commit), &Theme::monochrome()))
            .collect();
        assert_eq!(screen_rows(&commits, &Theme::monochrome()), expected);
    }

    #[test]
    fn lines_are_numbered_consecutively_from_the_start_of_their_revision() {
        let rows = fifty_fifty_rows(
            &revisions_of(&short_commits()),
            /* width */ 110,
            &Theme::monochrome(),
        )
        .unwrap();
        assert_eq!(rows[0].line_index, 0);
        assert!(rows.iter().zip(rows.iter().skip(1)).all(|(previous, row)| {
            if row.revision_index == previous.revision_index {
                [previous.line_index, previous.line_index + 1].contains(&row.line_index)
            } else {
                row.line_index == 0
            }
        }));
    }

    #[test]
    fn cursor_row_is_highlighted() {
        let viewport = Viewport { cursor: 2, top: 0 };
        for theme in &themes() {
            let backend = render(
                &[short_commit()],
                /* width */ 110,
                /* height */ 26,
                viewport,
                theme,
            );
            let buffer = backend.buffer();
            let cursor = theme.cursor.bg.unwrap();
            assert!((0..110).all(|x| buffer[(x, 2)].bg == cursor));
            assert!((0..110).all(|x| buffer[(x, 1)].bg == Color::Reset));
            assert!((0..110).all(|x| buffer[(x, 3)].bg == Color::Reset));
        }
    }

    /// The screen displaying `rows`, without revisions, `width` columns wide, with the cursor on
    /// the first row.
    fn render_cursor_on_the_first_of(rows: &[Row], width: u16, theme: &Theme) -> Buffer {
        render_rows_with(
            &[],
            &DisplayedRows::from_rows(rows.to_vec()),
            Rect::new(/* x */ 0, /* y */ 0, width, /* height */ 4),
            Viewport { cursor: 0, top: 0 },
            theme,
            &mut StickyFileNameCache::default(),
        )
    }

    #[test]
    fn cursor_row_shades_the_backgrounds_of_the_modified_lines() {
        for theme in &themes() {
            let cursor = theme.cursor.bg.unwrap();
            // Each half is 20 columns wide: 6 for the line number column, 13 for the text, and 1
            // for the marker.
            let rows = new_rows(/* width */ 40, theme, &DateDisplay::for_snapshots())
                .hunk_rows(&hunk("aaaa bbbb cccc dddd", "aaaa bbbb"), FinalCr::Hidden)
                .unwrap();
            let buf = render_cursor_on_the_first_of(&rows, /* width */ 40, theme);
            // The first row, with the cursor on the second one.
            let without_cursor = render_rows_with(
                &[],
                &DisplayedRows::from_rows(rows),
                Rect::new(
                    /* x */ 0, /* y */ 0, /* width */ 40, /* height */ 4,
                ),
                Viewport { cursor: 1, top: 0 },
                theme,
                &mut StickyFileNameCache::default(),
            );
            (0..40).for_each(|x| {
                let bg = without_cursor[(x, 0)].bg;
                let expected = match bg {
                    Color::Reset => cursor,
                    _ => theme.cursor_shade.of(bg).unwrap(),
                };
                assert_eq!(buf[(x, 0)].bg, expected, "{x}");
            });
            // Below the cursor, the padding of the added line keeps the default background.
            assert!((20..40).all(|x| buf[(x, 1)].bg == Color::Reset));
        }
    }

    #[test]
    fn cursor_row_does_not_undo_reverse_video_without_colors() {
        let theme = Theme::monochrome();
        let mut rows = new_rows(/* width */ 40, &theme, &DateDisplay::for_snapshots())
            .hunk_rows(&hunk("aaaa", "bbbb"), FinalCr::Hidden)
            .unwrap();
        let Content::Split { left, .. } = &mut rows[0].content else {
            panic!("hunk rows are split");
        };
        // An inverted span, like the emphasis of a later task could be.
        left.spans.push(Span::styled("x", Style::new().reversed()));
        let buf = render_cursor_on_the_first_of(&rows, /* width */ 40, &theme);
        assert!((0..40).all(|x| buf[(x, 0)].modifier.contains(Modifier::REVERSED)));
    }

    #[test]
    fn cursor_row_is_highlighted_when_scrolled() {
        let viewport = Viewport { cursor: 30, top: 20 };
        for theme in &themes() {
            let backend = render(
                &[commit_taller_than_a_screen()],
                /* width */ 110,
                /* height */ 26,
                viewport,
                theme,
            );
            let buffer = backend.buffer();
            assert_eq!(buffer[(0, 10)].bg, theme.cursor.bg.unwrap());
            assert_eq!(buffer[(0, 9)].bg, Color::Reset);
        }
    }

    #[test]
    fn cursor_row_is_in_reverse_video_without_colors() {
        let viewport = Viewport { cursor: 2, top: 0 };
        let backend = render(
            &[short_commit()],
            /* width */ 110,
            /* height */ 26,
            viewport,
            &Theme::monochrome(),
        );
        let buffer = backend.buffer();
        assert!((0..110).all(|x| buffer[(x, 2)].modifier.contains(Modifier::REVERSED)));
        assert!((0..110).all(|x| !buffer[(x, 1)].modifier.contains(Modifier::REVERSED)));
        assert!((0..110).all(|x| !buffer[(x, 3)].modifier.contains(Modifier::REVERSED)));
    }

    #[test]
    fn header_is_colored_like_git() {
        let commit = fake::scrolloff_rename();
        for theme in &themes() {
            let header = header(&commit, theme);
            assert_eq!(
                text(&header),
                "3f9a2c1 config: rename scroll_off to scrolloff Alice Martin 12/10/2026 \
                 (HEAD -> main, tag: v1.0, origin/main)"
            );
            assert_eq!(style_in(&header, "3f9a2c1"), theme.hash);
            assert_eq!(style_in(&header, "Alice Martin"), theme.author);
            assert_eq!(style_in(&header, "12/10/2026"), theme.date);
            assert_eq!(style_in(&header, "HEAD"), theme.head);
            assert_eq!(style_in(&header, " -> "), theme.decoration_punctuation);
            assert_eq!(style_in(&header, "main"), theme.local_branch);
            assert_eq!(style_in(&header, "v1.0"), theme.tag);
            assert_eq!(style_in(&header, "origin/main"), theme.remote_branch);
        }
    }

    #[test]
    fn decorations_are_omitted_when_empty() {
        let mut commit = fake::scrolloff_rename();
        // The decorations are displayed between parentheses.
        assert!(text(&header(&commit, &Theme::monochrome())).contains('('));
        commit.decorations.clear();
        assert!(!text(&header(&commit, &Theme::monochrome())).contains('('));
    }

    #[test]
    fn detached_head_is_displayed_without_arrow() {
        let decorations = [
            Decoration::LocalBranch("feature".to_string()),
            Decoration::Head(None),
        ];
        let text: String = decoration_parts(&decorations, &Theme::monochrome())
            .into_iter()
            .map(|part| part.text)
            .collect();
        assert_eq!(text, " (feature, HEAD)");
    }

    /// The next commit on the branch `main`, for the tests of the index.
    fn on_main() -> NextCommit {
        NextCommit::Branch(FullName::try_from("refs/heads/main").unwrap())
    }

    /// The index of `next_commit`, whose message is `subject` and `body`, without files.
    fn index(next_commit: NextCommit, subject: &str, body: &str) -> Index {
        Index {
            next_commit,
            subject: subject.to_string(),
            body: body.to_string(),
            files: Vec::new(),
        }
    }

    /// The text of each row of `revision`, on a screen 110 columns wide.
    fn revision_texts(revision: &Revision) -> Vec<String> {
        revision_rows(revision, /* width */ 110, &Theme::monochrome())
            .iter()
            .map(|row| text_of_row(row).0)
            .collect()
    }

    /// The first row of `revision`, which is not split.
    fn header_line(revision: &Revision, theme: &Theme) -> Line<'static> {
        let rows = revision_rows(revision, /* width */ 110, theme);
        let Content::Text(header) = &rows[0].content else {
            panic!("the header is not a text row");
        };
        header.clone()
    }

    #[test]
    fn index_header_is_for_the_branch_then_the_subject_in_the_color_of_the_hash() {
        let revision = Revision::Index(index(on_main(), "Subject", ""));
        for theme in &themes() {
            let header = header_line(&revision, theme);
            assert_eq!(text(&header), "index for main Subject");
            assert!(
                styles_of(&header, "index for main")
                    .iter()
                    .all(|style| *style == theme.hash)
            );
        }
    }

    #[test]
    fn index_header_of_a_detached_head_has_no_branch() {
        let revision = Revision::Index(index(NextCommit::DetachedHead, "Subject", ""));
        assert_eq!(revision_texts(&revision)[0], "index Subject");
    }

    #[test]
    fn index_header_during_a_rebase_is_for_git_rebase_continue_in_the_color_of_the_hash() {
        let revision = Revision::Index(index(NextCommit::RebaseContinue, "Subject", ""));
        for theme in &themes() {
            let header = header_line(&revision, theme);
            assert_eq!(text(&header), "index for git rebase --continue Subject");
            assert!(
                styles_of(&header, "index for git rebase --continue")
                    .iter()
                    .all(|style| *style == theme.hash)
            );
        }
    }

    #[test]
    fn index_header_without_next_commit_message_has_no_subject() {
        let revision = Revision::Index(index(on_main(), "", ""));
        assert_eq!(revision_texts(&revision)[0], "index for main");
    }

    #[test]
    fn index_body_is_displayed_below_the_header_like_a_commit_body() {
        let revision = Revision::Index(index(on_main(), "Subject", "Line 1.\nLine 2.\n"));
        assert_eq!(
            revision_texts(&revision)[..4],
            ["index for main Subject", "", "Line 1.", "Line 2."]
        );
    }

    #[test]
    fn working_directory_header_is_in_the_color_of_the_hash() {
        let revision = Revision::WorkingDirectory(WorkingDirectory { files: Vec::new() });
        for theme in &themes() {
            let header = header_line(&revision, theme);
            assert_eq!(text(&header), "working directory");
            assert!(
                styles_of(&header, "working directory")
                    .iter()
                    .all(|style| *style == theme.hash)
            );
        }
    }

    /// Hashes of the parents of the commits of the tests of `no changes`.
    const PARENT_HASHES: [&str; 2] = [
        "1111111111111111111111111111111111111111",
        "2222222222222222222222222222222222222222",
    ];

    /// A commit without files, whose parents are the first `parents_count` of `PARENT_HASHES`.
    fn commit_without_files(parents_count: usize) -> Commit {
        let mut commit = short_commit();
        commit.files.clear();
        commit.parent_ids = PARENT_HASHES[..parents_count]
            .iter()
            .map(|hash| ObjectId::from_hex(hash.as_bytes()).unwrap())
            .collect();
        commit
    }

    /// The text of the rows of `revision` from the blank row below its header (or its body), to
    /// its separator.
    fn texts_below_the_metadata(revision: &Revision) -> Vec<String> {
        let texts = revision_texts(revision);
        texts[texts.len() - 4..].to_vec()
    }

    #[test]
    fn revisions_without_files_display_no_changes_where_the_first_file_would_be() {
        let revisions = [
            Revision::Index(index(on_main(), "Subject", "Body.\n")),
            Revision::WorkingDirectory(WorkingDirectory { files: Vec::new() }),
            Revision::Commit(commit_without_files(/* parents_count */ 1)),
            Revision::Commit(commit_without_files(/* parents_count */ 0)),
        ];
        for revision in &revisions {
            // The last row is the separator.
            assert_eq!(
                texts_below_the_metadata(revision),
                ["", "no changes", "", ""],
                "{revision:?}"
            );
        }
    }

    #[test]
    fn no_changes_has_the_placeholder_style() {
        let revision = Revision::WorkingDirectory(WorkingDirectory { files: Vec::new() });
        for theme in &themes() {
            let rows = revision_rows(&revision, /* width */ 110, theme);
            let line = rows
                .iter()
                .find_map(|row| match &row.content {
                    Content::Text(line) if text(line) == "no changes" => Some(line),
                    _ => None,
                })
                .unwrap();
            assert!(
                styles_of(line, "no changes")
                    .iter()
                    .all(|style| *style == theme.placeholder)
            );
        }
    }

    #[test]
    fn merge_commits_without_files_do_not_display_no_changes() {
        let revision = Revision::Commit(commit_without_files(/* parents_count */ 2));
        assert!(!revision_texts(&revision).contains(&"no changes".to_string()));
    }

    /// A fake commit with a body and 2 files, the second one having 3 hunks, for the tests of the
    /// layout.
    fn commit_with_several_files_and_hunks() -> Commit {
        fake::search_rename()
    }

    /// A fake commit displayed on at least 45 rows, taller than a screen of 26 rows, for the tests
    /// scrolling inside a commit.
    fn commit_taller_than_a_screen() -> Commit {
        fake::search_rename()
    }

    /// What a row displays, for the tests of the layout.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum RowKind {
        Blank,
        Text,
        Rule,
        Diff,
    }

    /// What each row of `screen_rows` displays, consecutive rows of the same kind being merged
    /// (so that lines displayed on several rows, and the lines of a hunk, count once).
    fn layout(screen_rows: &[String]) -> Vec<RowKind> {
        let mut kinds: Vec<_> = screen_rows
            .iter()
            .map(|row| {
                if row.chars().all(|c| c == ' ') {
                    RowKind::Blank
                } else if row.chars().all(|c| c == '─') {
                    RowKind::Rule
                } else if row.starts_with('│') {
                    RowKind::Diff
                } else {
                    RowKind::Text
                }
            })
            .collect();
        kinds.dedup();
        kinds
    }

    /// The index of the row of `screen_rows` displaying the name of the file `name`.
    fn file_name_row(screen_rows: &[String], name: &str) -> usize {
        screen_rows
            .iter()
            .position(|row| row.trim_end() == name)
            .unwrap()
    }

    #[test]
    fn header_and_body_are_separated_by_a_blank_row() {
        let rows = screen_rows(
            &[commit_with_several_files_and_hunks()],
            &Theme::monochrome(),
        );
        assert_eq!(
            layout(&rows)[..3],
            [RowKind::Text, RowKind::Blank, RowKind::Text]
        );
        assert!(rows[0].starts_with("8d41e07 search: rename pattern to query"));
        assert_eq!(
            rows[2].trim_end(),
            "`query` is the name used in the status bar."
        );
    }

    #[test]
    fn file_name_has_a_blank_row_above_and_a_rule_below() {
        let rows = screen_rows(
            &[commit_with_several_files_and_hunks()],
            &Theme::monochrome(),
        );
        for name in &["src/app.rs", "src/search.rs"] {
            let index = file_name_row(&rows, name);
            assert_eq!(layout(&rows[index - 1..index]), [RowKind::Blank], "{name}");
            assert_eq!(
                layout(&rows[index + 1..index + 2]),
                [RowKind::Rule],
                "{name}"
            );
        }
    }

    #[test]
    fn hunks_of_a_file_are_separated_by_a_blank_row() {
        let rows = screen_rows(
            &[commit_with_several_files_and_hunks()],
            &Theme::monochrome(),
        );
        // The second file has 3 hunks, then the separator below the commit.
        let index = file_name_row(&rows, "src/search.rs");
        assert_eq!(
            layout(&rows[index + 2..]),
            [
                RowKind::Diff,
                RowKind::Blank,
                RowKind::Diff,
                RowKind::Blank,
                RowKind::Diff,
                RowKind::Blank,
                RowKind::Rule,
            ]
        );
    }

    #[test]
    fn last_file_and_revision_separator_are_separated_by_a_blank_row() {
        // In the monochrome theme, the commit separator and the rule below a file name have the
        // same style.
        let theme = Theme::dark();
        let commits = [commit_with_several_files_and_hunks()];
        let rows = screen_rows(&commits, &theme);
        let layout = layout(&rows);
        assert_eq!(
            layout[layout.len() - 3..],
            [RowKind::Diff, RowKind::Blank, RowKind::Rule]
        );
        let backend = render_on_a_single_screen(&commits, &theme);
        let separator = rows.len() as u16 - 1;
        assert_eq!(
            backend.buffer()[(0, separator)].fg,
            theme.revision_separator.fg.unwrap()
        );
    }

    #[test]
    fn body_is_omitted_when_empty() {
        let mut commit = fake::scrolloff_rename();
        commit.body.clear();
        let rows = commit_rows(&commit, /* width */ 110, &Theme::monochrome());
        assert_eq!(rows[1].content, Content::Text(Line::default()));
        assert_eq!(text_of_row(&rows[2]).0, "src/config.rs");
    }

    #[test]
    fn split_right_half_is_bigger_when_width_is_odd() {
        let row = row(Content::Split {
            left: Line::raw("LLLLLLLLLLLLLLL"),
            right: Line::raw("RRRRRRRRRRRRRRR"),
        });
        let area = Rect::new(
            /* x */ 0, /* y */ 0, /* width */ 21, /* height */ 1,
        );
        let mut buf = Buffer::empty(area);
        row.content
            .render(area, fifty_fifty_left_width(area.width), &mut buf);
        assert_eq!(
            without_left_to_right_marks(&buf),
            Buffer::with_lines(["LLLLLLLLLLRRRRRRRRRRR"])
        );
    }

    #[test]
    fn rows_and_columns_have_a_left_to_right_mark() {
        let area = Rect::new(
            /* x */ 0, /* y */ 0, /* width */ 21, /* height */ 1,
        );
        let symbols = |content: Content| {
            let mut buf = Buffer::empty(area);
            row(content)
                .content
                .render(area, fifty_fifty_left_width(area.width), &mut buf);
            buf.content
                .iter()
                .map(|cell| cell.symbol().to_string())
                .collect::<Vec<_>>()
        };
        let split = symbols(Content::Split {
            left: Line::raw("L"),
            right: Line::raw("R"),
        });
        assert_eq!(split[0], "L\u{200e}");
        assert_eq!(split[9], " \u{200e}");
        assert_eq!(split[1], " ");
        assert_eq!(split[10], "R");
        let text = symbols(Content::Text(Line::raw("T")));
        assert_eq!(text[0], "T\u{200e}");
        assert_eq!(text[9], " ");
    }

    #[test]
    fn left_to_right_mark_is_after_a_wide_character_ending_a_column() {
        let area = Rect::new(
            /* x */ 0, /* y */ 0, /* width */ 20, /* height */ 1,
        );
        let mut buf = Buffer::empty(area);
        // `日` is 2 columns wide, on the last 2 columns of the left half.
        let row = row(Content::Split {
            left: Line::raw("LLLLLLLL日"),
            right: Line::raw("R"),
        });
        row.content
            .render(area, fifty_fifty_left_width(area.width), &mut buf);
        assert_eq!(buf[(8, 0)].symbol(), "日\u{200e}");
        assert_eq!(buf[(9, 0)].symbol(), " ");
    }

    #[test]
    fn line_numbers_are_aligned_per_hunk() {
        let commit = fake::scrolloff_rename();
        for theme in &themes() {
            let rows = new_rows(/* width */ 110, theme, &DateDisplay::for_snapshots())
                .hunk_rows(&file_at(&commit, "src/config.rs").hunks[1], FinalCr::Hidden)
                .unwrap();
            let Content::Split { left, right } = &rows[0].content else {
                panic!("hunk rows are split");
            };
            assert_eq!(text(left), "│  98 │     fn default() -> Self {");
            assert_eq!(text(right), "│  98 │     fn default() -> Self {");
            assert_eq!(left.spans[0].style, theme.line_number);
        }
    }

    #[test]
    fn line_number_width_fits_last_line() {
        assert_eq!(
            line_number_width(&unchanged(/* first_line */ 5, /* len */ 5)),
            1
        );
        assert_eq!(
            line_number_width(&unchanged(/* first_line */ 5, /* len */ 6)),
            2
        );
    }

    #[test]
    fn line_number_width_uses_the_largest_version() {
        let mut hunk = unchanged(/* first_line */ 95, /* len */ 3);
        hunk.after_first_line = 98;
        assert_eq!(line_number_width(&hunk), 3);
        let mut hunk = unchanged(/* first_line */ 98, /* len */ 3);
        hunk.after_first_line = 95;
        assert_eq!(line_number_width(&hunk), 3);
    }

    /// A hunk replacing the line `before` by the line `after`, displayed side by side if they are
    /// similar enough.
    fn hunk(before: &str, after: &str) -> Hunk {
        Hunk {
            before_first_line: 1,
            after_first_line: 1,
            lines: vec![
                line(LineKind::Removed, before),
                line(LineKind::Added, after),
            ],
        }
    }

    #[test]
    fn wrapped_diff_lines_have_a_marker_and_no_line_number_on_continuation_rows() {
        for theme in &themes() {
            // Each half is 12 columns wide: 6 for the line number column, 5 for the text, and 1
            // for the marker.
            let rows = new_rows(/* width */ 24, theme, &DateDisplay::for_snapshots())
                .hunk_rows(&hunk("aaaa bbbb cccc", "aaaa"), FinalCr::Hidden)
                .unwrap();
            let texts: Vec<_> = rows.iter().map(text_of_row).collect();
            assert_eq!(
                texts,
                [
                    ("│ 1 │ aaaa ↵".to_string(), "│ 1 │ aaaa".to_string()),
                    ("│   │ bbbb ↵".to_string(), "│   │ ".to_string()),
                    ("│   │ cccc".to_string(), "│   │ ".to_string()),
                ]
            );
            let Content::Split { left, .. } = &rows[0].content else {
                panic!("hunk rows are split");
            };
            assert_eq!(style_in(left, WRAP_MARKER), theme.marker);
            let area = Rect::new(
                /* x */ 0, /* y */ 0, /* width */ 24, /* height */ 1,
            );
            let mut buf = Buffer::empty(area);
            rows[0]
                .content
                .render(area, fifty_fifty_left_width(area.width), &mut buf);
            let buf = without_left_to_right_marks(&buf);
            // In the last column of the left half.
            assert_eq!(buf[(11, 0)].symbol(), WRAP_MARKER);
        }
    }

    #[test]
    fn marker_is_in_the_last_column_of_the_right_half() {
        let rows = new_rows(
            /* width */ 24,
            &Theme::monochrome(),
            &DateDisplay::for_snapshots(),
        )
        .hunk_rows(&hunk("aaaa", "aaaa bbbb"), FinalCr::Hidden)
        .unwrap();
        let area = Rect::new(
            /* x */ 0, /* y */ 0, /* width */ 24, /* height */ 1,
        );
        let mut buf = Buffer::empty(area);
        rows[0]
            .content
            .render(area, fifty_fifty_left_width(area.width), &mut buf);
        assert_eq!(buf[(23, 0)].symbol(), WRAP_MARKER);
    }

    #[test]
    fn unpaired_lines_have_a_filler_on_the_other_side() {
        let rows = new_rows(
            /* width */ 24,
            &Theme::monochrome(),
            &DateDisplay::for_snapshots(),
        )
        .hunk_rows(&hunk("aaaa", "bbbb"), FinalCr::Hidden)
        .unwrap();
        let texts: Vec<_> = rows.iter().map(text_of_row).collect();
        assert_eq!(
            texts,
            [
                ("│ 1 │-aaaa".to_string(), "│   │ ".to_string()),
                ("│   │ ".to_string(), "│ 1 │+bbbb".to_string()),
            ]
        );
        let anchor_offsets: Vec<_> = rows
            .iter()
            .map(|row| (row.line_index, row.anchor_offset))
            .collect();
        assert_eq!(
            anchor_offsets,
            [
                (0, AnchorOffset::Split { left: Some(0), right: None }),
                (1, AnchorOffset::Split { left: None, right: Some(0) }),
            ]
        );
    }

    #[test]
    fn modified_lines_have_a_modification_marker_in_monochrome() {
        // The leading spaces of the removed line show that the marker replaces the space of the
        // layout, not one of the text.
        let mut hunk = hunk("  aaaa", "bbbb");
        hunk.lines
            .insert(/* index */ 0, line(LineKind::Unchanged, "z"));
        let rows = new_rows(
            /* width */ 30,
            &Theme::monochrome(),
            &DateDisplay::for_snapshots(),
        )
        .hunk_rows(&hunk, FinalCr::Hidden)
        .unwrap();
        let texts: Vec<_> = rows.iter().map(text_of_row).collect();
        assert_eq!(
            texts,
            [
                ("│ 1 │ z".to_string(), "│ 1 │ z".to_string()),
                ("│ 2 │-  aaaa".to_string(), "│   │ ".to_string()),
                ("│   │ ".to_string(), "│ 2 │+bbbb".to_string()),
            ]
        );
    }

    #[test]
    fn each_row_of_a_wrapped_line_has_its_modification_marker_in_monochrome() {
        // Each half is 12 columns wide: 6 for the line number column, 5 for the text, and 1 for
        // the `↵` marker.
        let rows = new_rows(
            /* width */ 24,
            &Theme::monochrome(),
            &DateDisplay::for_snapshots(),
        )
        .hunk_rows(&hunk("aaaa bbbb cccc", "aaaa"), FinalCr::Hidden)
        .unwrap();
        let texts: Vec<_> = rows.iter().map(text_of_row).collect();
        assert_eq!(
            texts,
            [
                ("│ 1 │-aaaa ↵".to_string(), "│ 1 │+aaaa".to_string()),
                ("│   │-bbbb ↵".to_string(), "│   │ ".to_string()),
                ("│   │-cccc".to_string(), "│   │ ".to_string()),
            ]
        );
    }

    #[test]
    fn line_numbers_are_colored_like_delta() {
        let mut hunk = hunk("aaaa bbbb", "aaaa");
        hunk.lines
            .insert(/* index */ 0, line(LineKind::Unchanged, "z"));
        let halves = |row: &Row| match &row.content {
            Content::Split { left, right } => (left.clone(), right.clone()),
            _ => panic!("hunk rows are split"),
        };
        for theme in &themes() {
            let rows = new_rows(/* width */ 40, theme, &DateDisplay::for_snapshots())
                .hunk_rows(&hunk, FinalCr::Hidden)
                .unwrap();
            let (left, right) = halves(&rows[0]);
            assert_eq!(style_in(&left, "1"), theme.unchanged_line_number);
            assert_eq!(style_in(&right, "1"), theme.unchanged_line_number);
            let (left, right) = halves(&rows[1]);
            assert_eq!(style_in(&left, "2"), theme.removed_line_number);
            assert_eq!(style_in(&right, "2"), theme.added_line_number);
            // The borders, and the space after them, keep their color.
            assert_eq!(style_in(&left, "│ "), theme.line_number);
            assert_eq!(styles_of(&left, " │ "), [theme.line_number; 3]);
        }
    }

    /// The background colors of the cells of `row`, rendered `width` columns wide.
    fn backgrounds(row: &Row, width: u16) -> Vec<Color> {
        let area = Rect::new(/* x */ 0, /* y */ 0, width, /* height */ 1);
        let mut buf = Buffer::empty(area);
        row.content
            .render(area, fifty_fifty_left_width(area.width), &mut buf);
        buf.content.iter().map(|cell| cell.bg).collect()
    }

    #[test]
    fn modified_lines_have_a_red_or_green_background_up_to_the_end_of_their_half() {
        for theme in &themes() {
            // The changed words have another shade of the background of their line.
            let removed = [
                theme.removed_line.bg.unwrap(),
                theme.removed_word.bg.unwrap(),
            ];
            let added = [theme.added_line.bg.unwrap(), theme.added_word.bg.unwrap()];
            // Each half is 20 columns wide: 6 for the line number column, 13 for the text, and 1
            // for the marker.
            let rows = new_rows(/* width */ 40, theme, &DateDisplay::for_snapshots())
                .hunk_rows(&hunk("aaaa bbbb cccc dddd", "aaaa bbbb"), FinalCr::Hidden)
                .unwrap();
            let first = backgrounds(&rows[0], /* width */ 40);
            assert!(first[..6].iter().all(|bg| *bg == Color::Reset));
            assert!(first[6..20].iter().all(|bg| removed.contains(bg)));
            assert!(first[20..26].iter().all(|bg| *bg == Color::Reset));
            assert!(first[26..].iter().all(|bg| added.contains(bg)));
            // The continuation row of the removed line, and the padding of the added line.
            let second = backgrounds(&rows[1], /* width */ 40);
            assert!(second[..6].iter().all(|bg| *bg == Color::Reset));
            assert!(second[6..20].iter().all(|bg| removed.contains(bg)));
            assert!(second[20..].iter().all(|bg| *bg == Color::Reset));
        }
    }

    #[test]
    fn replacements_of_modified_lines_keep_their_background() {
        for theme in &themes() {
            // The no-break space is not a changed word.
            let rows = new_rows(/* width */ 40, theme, &DateDisplay::for_snapshots())
                .hunk_rows(&hunk("a\u{a0}b c", "a\u{a0}b d"), FinalCr::Hidden)
                .unwrap();
            let Content::Split { right, .. } = &rows[0].content else {
                panic!("hunk rows are split");
            };
            assert_eq!(
                style_in(right, "⍽"),
                theme.added_line.patch(theme.invisible)
            );
        }
    }

    #[test]
    fn changed_words_of_the_modified_lines_are_emphasized() {
        for theme in [Theme::dark(), Theme::light(), Theme::monochrome()] {
            let rows = new_rows(/* width */ 40, &theme, &DateDisplay::for_snapshots())
                .hunk_rows(&hunk("let a = b;", "let a = c;"), FinalCr::Hidden)
                .unwrap();
            let Content::Split { left, right } = &rows[0].content else {
                panic!("hunk rows are split");
            };
            assert_eq!(style_in(left, "let a = "), theme.removed_line);
            assert_eq!(
                style_in(left, "b"),
                theme.removed_line.patch(theme.removed_word)
            );
            assert_eq!(style_in(right, "let a = "), theme.added_line);
            assert_eq!(
                style_in(right, "c"),
                theme.added_line.patch(theme.added_word)
            );
        }
    }

    #[test]
    fn changed_whitespace_followed_by_text_is_not_trailing() {
        let theme = Theme::dark();
        let rows = new_rows(/* width */ 40, &theme, &DateDisplay::for_snapshots())
            .hunk_rows(&hunk("a b", "a  b"), FinalCr::Hidden)
            .unwrap();
        let Content::Split { right, .. } = &rows[0].content else {
            panic!("hunk rows are split");
        };
        assert_eq!(text_after_number(right), "a  b");
    }

    #[test]
    fn replacements_of_changed_words_keep_their_style_on_the_background_of_the_emphasis() {
        for theme in [Theme::dark(), Theme::light(), Theme::monochrome()] {
            let rows = new_rows(/* width */ 40, &theme, &DateDisplay::for_snapshots())
                .hunk_rows(&hunk("a b", "a\u{a0}b"), FinalCr::Hidden)
                .unwrap();
            let Content::Split { right, .. } = &rows[0].content else {
                panic!("hunk rows are split");
            };
            let background = match theme.added_word.bg {
                Some(bg) => theme.added_line.bg(bg),
                None => theme.added_line,
            };
            assert_eq!(style_in(right, "⍽"), background.patch(theme.invisible));
        }
    }

    /// The emphasized texts of the lines of the hunks of the file at `path` in `commit`, in order.
    fn file_emphasized_texts<'a>(commit: &'a Commit, path: &str) -> Vec<&'a str> {
        file_at(commit, path)
            .hunks
            .iter()
            .flat_map(|hunk| {
                let pairs = pairing::pairs(hunk, MAX_PAIRING_DISTANCE, TAB_WIDTH);
                hunk_emphasis(hunk, &pairs)
                    .into_iter()
                    .zip(&hunk.lines)
                    .flat_map(|(ranges, line)| ranges.into_iter().map(|range| &line.text[range]))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    #[test]
    fn rewrapped_paragraphs_and_statements_emphasize_only_their_real_changes() {
        let directory = tempfile::tempdir().unwrap();
        let mut commit = fake::line_joining();
        crate::syntax::tests::rust_line_joiner(directory.path()).join_lines(&mut commit.files);
        assert_eq!(
            file_emphasized_texts(&commit, "src/report.rs"),
            [
                // write(): the changes of its comment, of the arguments of totals_by_project() and
                // of its method chain, in the removed lines, then in the added ones.
                "billable",
                "QuarterHour",
                "amount",
                "invoiced",
                ", or without hours,",
                "HalfHour",
                ",",
                "invoiced",
                // summary(): its block and its statements, joined differently, are not compared as
                // a whole.
                " return String::new(); }",
                " let amount = total_amount(entries);",
                "return String::new();",
                "}",
                "let amount = total_amount(entries);",
            ]
        );
        // Without grammar.
        assert_eq!(
            file_emphasized_texts(&commit, "notes/rates.xyz"),
            ["team", "company", ", in its first week"]
        );
    }

    #[test]
    fn unchanged_lines_and_fillers_have_no_background() {
        let mut hunk = hunk("aaaa", "bbbb");
        hunk.lines
            .insert(/* index */ 0, line(LineKind::Unchanged, "z"));
        for theme in &themes() {
            let rows = new_rows(/* width */ 40, theme, &DateDisplay::for_snapshots())
                .hunk_rows(&hunk, FinalCr::Hidden)
                .unwrap();
            assert!(
                backgrounds(&rows[0], /* width */ 40)
                    .iter()
                    .all(|bg| *bg == Color::Reset)
            );
            // The removed line is unpaired, so the right half is a filler.
            assert!(
                backgrounds(&rows[1], /* width */ 40)[20..]
                    .iter()
                    .all(|bg| *bg == Color::Reset)
            );
        }
    }

    #[test]
    fn missing_newline_is_displayed_below_the_last_rows_of_both_halves() {
        // Each half is 40 columns wide: the right line is wrapped, not the left one.
        let mut hunk = hunk("aaaa bbbb cccc", "aaaa bbbb cccc dddd eeee ffff gggg hhhh");
        hunk.lines[0].missing_newline = true;
        let rows = new_rows(
            /* width */ 80,
            &Theme::monochrome(),
            &DateDisplay::for_snapshots(),
        )
        .hunk_rows(&hunk, FinalCr::Hidden)
        .unwrap();
        let texts: Vec<_> = rows.iter().map(text_of_row).collect();
        assert_eq!(
            texts,
            [
                (
                    "│ 1 │-aaaa bbbb cccc".to_string(),
                    "│ 1 │+aaaa bbbb cccc dddd eeee ffff    ↵".to_string()
                ),
                ("│   │ ".to_string(), "│   │+gggg hhhh".to_string()),
                (
                    "│   │ \\ No newline at end of file".to_string(),
                    "│   │ ".to_string()
                ),
            ]
        );
        // It is a line of its own.
        assert_eq!(rows[2].line_index, rows[1].line_index + 1);
        assert_eq!(
            rows[2].anchor_offset,
            AnchorOffset::Split { left: Some(0), right: None }
        );
    }

    #[test]
    fn missing_newline_has_the_error_color() {
        let mut hunk = hunk("aaaa", "aaaa bbbb");
        hunk.lines[0].missing_newline = true;
        for theme in &themes() {
            let rows = new_rows(/* width */ 80, theme, &DateDisplay::for_snapshots())
                .hunk_rows(&hunk, FinalCr::Hidden)
                .unwrap();
            let Content::Split { left, .. } = &rows[1].content else {
                panic!("hunk rows are split");
            };
            assert_eq!(style_in(left, MISSING_NEWLINE), theme.error);
        }
    }

    #[test]
    fn missing_newline_is_displayed_below_the_lines_added_after_it() {
        let mut hunk = hunk("aaaa", "aaaa");
        hunk.lines[0].missing_newline = true;
        hunk.lines.push(line(LineKind::Added, "bbbb"));
        let rows = new_rows(
            /* width */ 80,
            &Theme::monochrome(),
            &DateDisplay::for_snapshots(),
        )
        .hunk_rows(&hunk, FinalCr::Hidden)
        .unwrap();
        let texts: Vec<_> = rows.iter().map(text_of_row).collect();
        assert_eq!(
            texts,
            [
                ("│ 1 │-aaaa".to_string(), "│ 1 │+aaaa".to_string()),
                ("│   │ ".to_string(), "│ 2 │+bbbb".to_string()),
                (
                    "│   │ \\ No newline at end of file".to_string(),
                    "│   │ ".to_string()
                ),
            ]
        );
    }

    #[test]
    fn missing_newline_is_counted_as_a_line_when_the_hunk_is_too_narrow() {
        let mut hunk = hunk("aaaa", "aaaa");
        hunk.lines[0].missing_newline = true;
        let theme = Theme::monochrome();
        let dates = DateDisplay::for_snapshots();
        let mut rows = new_rows(/* width */ 12, &theme, &dates);
        rows.hunk(&hunk, FinalCr::Hidden).unwrap();
        // The pair of lines, and the line displaying `MISSING_NEWLINE`.
        assert_eq!(rows.lines_count, 2);
    }

    #[test]
    fn invalid_utf8_suffix_has_the_error_color() {
        let file = FileDiff {
            path: "a".into(),
            change: FileChange::Modified,
            content: FileContentType::InvalidUtf8,
            hunks: Vec::new(),
            texts: Texts::default(),
        };
        for theme in &themes() {
            let Content::Text(name) = &file_rows(&file, /* width */ 110, theme)[1].content else {
                panic!("the file name is not split");
            };
            assert_eq!(style_in(name, "a"), theme.file);
            assert_eq!(style_in(name, " (invalid utf-8 content)"), theme.error);
        }
    }

    #[test]
    fn file_name_has_a_label_and_a_suffix_like_delta() {
        let name = |change, content| {
            let file = FileDiff {
                path: "b".into(),
                change,
                content,
                hunks: Vec::new(),
                texts: Texts::default(),
            };
            text_of_row(&file_rows(&file, /* width */ 110, &Theme::monochrome())[1]).0
        };
        let renamed = FileChange::Renamed { from: "a".into() };
        assert_eq!(name(FileChange::Modified, FileContentType::Text), "b");
        assert_eq!(name(FileChange::Added, FileContentType::Text), "added: b");
        assert_eq!(
            name(FileChange::Deleted, FileContentType::Text),
            "removed: b"
        );
        assert_eq!(name(renamed, FileContentType::Text), "renamed: a ⟶ b");
        assert_eq!(
            name(FileChange::Modified, FileContentType::Binary),
            "b (binary file)"
        );
        assert_eq!(
            name(FileChange::Added, FileContentType::InvalidUtf8),
            "added: b (invalid utf-8 content)"
        );
    }

    #[test]
    fn invalid_utf8_of_the_file_names_is_replaced() {
        let file = FileDiff {
            path: b"caf\xe9.txt".into(),
            change: FileChange::Renamed { from: b"\xff.txt".into() },
            content: FileContentType::Text,
            hunks: Vec::new(),
            texts: Texts::default(),
        };
        let name = text_of_row(&file_rows(&file, /* width */ 110, &Theme::monochrome())[1]).0;
        assert_eq!(name, "renamed: \u{fffd}.txt ⟶ caf\u{fffd}.txt");
    }

    #[test]
    fn unmerged_file_name_is_followed_by_unmerged_path_in_the_file_style() {
        for theme in &themes() {
            let Content::Text(name) = &file_rows(&unmerged("b"), /* width */ 110, theme)[1].content
            else {
                panic!("the file name is not split");
            };
            assert_eq!(text(name), "b (unmerged path)");
            assert!(
                styles_of(name, "b (unmerged path)")
                    .iter()
                    .all(|style| *style == theme.file)
            );
        }
    }

    #[test]
    fn rows_of_a_diff_line_start_at_their_first_character() {
        let rows = new_rows(
            /* width */ 24,
            &Theme::monochrome(),
            &DateDisplay::for_snapshots(),
        )
        .hunk_rows(&hunk("aaaa bbbb cccc", "aaaa"), FinalCr::Hidden)
        .unwrap();
        let anchor_offsets: Vec<_> = rows.iter().map(|row| row.anchor_offset).collect();
        assert_eq!(
            anchor_offsets,
            [
                AnchorOffset::Split { left: Some(0), right: Some(0) },
                AnchorOffset::Split { left: Some(5), right: None },
                AnchorOffset::Split { left: Some(10), right: None },
            ]
        );
        assert!(rows.iter().all(|row| row.line_index == 0));
    }

    #[test]
    fn header_body_and_file_names_are_wrapped_without_marker() {
        let rows = commit_rows(
            &fake::line_wrapping(),
            /* width */ 110,
            &Theme::monochrome(),
        );
        let (header, continuation) = (text_of_row(&rows[0]).0, text_of_row(&rows[1]).0);
        assert_eq!(
            header,
            "b0d4e2a view: wrap the lines too wide for the screen instead of cropping them at its \
             edge Chloé Bernard "
        );
        assert_eq!(continuation, "01/10/2026 (tag: v0.2, origin/line-wrapping)");
        assert_eq!((rows[0].line_index, rows[1].line_index), (0, 0));
        // The first line of the body.
        assert_eq!(rows[3].line_index, rows[4].line_index);
        // The file name is wider than the screen.
        let mut commit = fake::scrolloff_rename();
        file_at_mut(&mut commit, "src/config.rs").path =
            "src/a/very/long/path/to/the/config.rs".into();
        let rows = commit_rows(&commit, /* width */ 20, &Theme::monochrome());
        assert!(rows.iter().all(|row| match &row.content {
            Content::Text(line) => !text(line).contains(WRAP_MARKER),
            _ => true,
        }));
    }

    /// The text of each row of the name of `file`.
    fn file_name_rows(file: &FileDiff, width: u16) -> Vec<String> {
        file_rows(file, width, &Theme::monochrome())
            .iter()
            .skip(1)
            .take_while(|row| !matches!(row.content, Content::Rule(_)))
            .map(|row| text_of_row(row).0)
            .collect()
    }

    #[test]
    fn file_name_is_broken_between_any_two_grapheme_clusters() {
        let file = FileDiff {
            path: "src/config.rs".into(),
            change: FileChange::Renamed { from: "a b/c".into() },
            content: FileContentType::Text,
            hunks: Vec::new(),
            texts: Texts::default(),
        };
        // Neither between words nor at `/`, and the space before the break is replaced.
        assert_eq!(
            file_name_rows(&file, /* width */ 11),
            ["renamed: a∙", "b/c ⟶ src/c", "onfig.rs"]
        );
    }

    #[test]
    fn whitespace_at_both_ends_of_each_folder_and_file_name_is_highlighted() {
        let file = FileDiff {
            path: "new /a b".into(),
            change: FileChange::Renamed { from: " old/ name".into() },
            content: FileContentType::Text,
            hunks: Vec::new(),
            texts: Texts::default(),
        };
        for theme in &themes() {
            let Content::Text(name) = &file_rows(&file, /* width */ 110, theme)[1].content else {
                panic!("the file name is not split");
            };
            // The spaces of the label and of the arrow are not replaced, nor the one inside `a b`.
            assert_eq!(text(name), "renamed: ∙old/∙name ⟶ new∙/a b");
            let highlighted = theme.file.patch(theme.highlighted_whitespace);
            assert_eq!(styles_of(name, "∙"), [highlighted]);
            assert_eq!(styles_of(name, "/∙"), [theme.file, highlighted]);
            assert_eq!(styles_of(name, "w∙"), [theme.file, highlighted]);
        }
    }

    #[test]
    fn header_is_broken_inside_a_field_keeping_its_style() {
        for theme in &themes() {
            let rows = commit_rows(&fake::scrolloff_rename(), /* width */ 93, theme);
            let (first, second) = (&rows[0].content, &rows[1].content);
            let (Content::Text(first), Content::Text(second)) = (first, second) else {
                panic!("the header is not split");
            };
            // The space of the markup before the break is not replaced.
            assert!(text(first).ends_with("(HEAD -> main, tag: "));
            assert_eq!(first.spans.last().unwrap().style, theme.tag);
            assert_eq!(text(second), "v1.0, origin/main)");
            assert_eq!(second.spans[0].style, theme.tag);
        }
    }

    #[test]
    fn tab_stops_of_the_header_are_counted_from_the_start_of_the_row() {
        let mut commit = fake::invisible_characters();
        commit.subject = "xy".to_string();
        commit.author = "a\tb".to_string();
        // The tab is at column 12.
        assert_eq!(
            text(&header(&commit, &Theme::monochrome())),
            "c7e05b9 xy a⇥   b 05/10/2026"
        );
    }

    #[test]
    fn hunk_too_narrow_is_replaced_by_an_error_message() {
        let commit = fake::scrolloff_rename();
        for theme in &themes() {
            // The text area of each half has no column.
            let rows = commit_rows(&commit, /* width */ 12, theme);
            assert!(
                rows.iter()
                    .all(|row| !matches!(row.content, Content::Split { .. }))
            );
            let errors: Vec<_> = rows
                .iter()
                .filter_map(|row| match &row.content {
                    Content::Text(line) if line.spans.first()?.style == theme.error => {
                        Some(row.line_index)
                    }
                    _ => None,
                })
                .collect();
            assert!(!errors.is_empty());
            // The lines after the hunks keep the same index.
            let wide = commit_rows(&commit, /* width */ 110, theme);
            assert_eq!(
                rows.last().unwrap().line_index,
                wide.last().unwrap().line_index
            );
        }
    }

    #[test]
    fn hunk_too_narrow_for_the_error_message_is_an_error() {
        let commit = fake::scrolloff_rename();
        let error = new_rows(
            /* width */ 0,
            &Theme::monochrome(),
            &DateDisplay::for_snapshots(),
        )
        .hunk(&file_at(&commit, "src/config.rs").hunks[0], FinalCr::Hidden)
        .unwrap_err();
        assert!(matches!(
            error,
            RowsError::TooNarrow(TooNarrow { width: 0, .. })
        ));
    }

    #[test]
    fn text_area_too_narrow_outside_of_a_hunk_is_an_error() {
        let mut commit = fake::scrolloff_rename();
        commit.author = "日本".to_string();
        let error = fifty_fifty_rows(
            &[Revision::Commit(commit)],
            /* width */ 1,
            &Theme::monochrome(),
        )
        .unwrap_err();
        assert_eq!(
            error,
            RowsError::TooNarrow(TooNarrow { width: 1, cluster: "日".to_string() })
        );
        assert!(
            fifty_fifty_rows(
                &[Revision::Commit(fake::scrolloff_rename())],
                /* width */ 0,
                &Theme::monochrome(),
            )
            .is_err()
        );
    }

    #[test]
    fn anchor_is_on_the_right_half_if_it_displays_text() {
        let rows = new_rows(
            /* width */ 24,
            &Theme::monochrome(),
            &DateDisplay::for_snapshots(),
        )
        .hunk_rows(&hunk("aaaa bbbb", "aaaa dddd"), FinalCr::Hidden)
        .unwrap();
        assert_eq!(
            rows[1].anchor(),
            Anchor {
                revision_index: 0,
                line_index: 0,
                half: Half::Right,
                offset: 5
            }
        );
        let rows = new_rows(
            /* width */ 24,
            &Theme::monochrome(),
            &DateDisplay::for_snapshots(),
        )
        .hunk_rows(&hunk("aaaa bbbb", "aaaa"), FinalCr::Hidden)
        .unwrap();
        assert_eq!(
            rows[1].anchor(),
            Anchor {
                revision_index: 0,
                line_index: 0,
                half: Half::Left,
                offset: 5
            }
        );
    }

    #[test]
    fn find_returns_the_row_displaying_the_first_character_of_a_row() {
        // Lines are wrapped in all the areas, both at 60 and at 110 columns.
        let revisions = [Revision::Commit(fake::line_wrapping())];
        let wide = fifty_fifty_rows(&revisions, /* width */ 110, &Theme::monochrome()).unwrap();
        let narrow = fifty_fifty_rows(&revisions, /* width */ 60, &Theme::monochrome()).unwrap();
        for row in &narrow {
            let anchor = row.anchor();
            let i = find(&wide, anchor);
            assert_eq!(wide[i].line_index, anchor.line_index);
            // The found row starts at or before the anchor, and the next one after it.
            assert!(wide[i].offset(anchor.half).unwrap() <= anchor.offset);
            let next = wide
                .get(i + 1)
                .filter(|next| next.line_index == anchor.line_index)
                .and_then(|next| next.offset(anchor.half));
            assert!(next.is_none_or(|offset| offset > anchor.offset));
        }
        // Each row is found back on its own screen.
        assert!(
            narrow
                .iter()
                .enumerate()
                .all(|(row_index, row)| find(&narrow, row.anchor()) == row_index)
        );
    }

    /// A row of the revision `revision_index`, displaying its line `line_index`.
    fn row_of(revision_index: usize, line_index: usize) -> Row {
        Row {
            line_index,
            revision_index,
            ..row(Content::Rule(Style::new()))
        }
    }

    /// The revision and line indexes of `rows`.
    fn lines_of<'a>(rows: impl Iterator<Item = &'a Row>) -> Vec<(usize, usize)> {
        rows.map(|row| (row.revision_index, row.line_index))
            .collect()
    }

    #[test]
    fn displayed_rows_are_indexed_across_their_revisions() {
        // The revision 1 has no rows, so that a revision without rows is skipped.
        let rows = DisplayedRows::new(vec![
            vec![row_of(0, 0), row_of(0, 1)],
            Vec::new(),
            vec![row_of(2, 0), row_of(2, 1), row_of(2, 2)],
        ]);
        assert_eq!(rows.len(), 5);
        assert_eq!(
            lines_of(rows.iter()),
            [(0, 0), (0, 1), (2, 0), (2, 1), (2, 2)]
        );
        assert_eq!((rows[2].revision_index, rows[2].line_index), (2, 0));
        assert!(rows.get(5).is_none());
        assert_eq!(lines_of(rows.range(1..4)), [(0, 1), (2, 0), (2, 1)]);
        assert_eq!(lines_of(rows.range(1..4).rev()), [(2, 1), (2, 0), (0, 1)]);
        assert_eq!(lines_of(rows.range(3..10)), [(2, 1), (2, 2)]);
        assert_eq!(lines_of(rows.range(2..2)), []);
        assert_eq!(rows.first_row_index(1), None);
        assert_eq!(rows.first_row_index(2), Some(2));
    }

    #[test]
    fn built_block_is_the_built_revisions_around_a_revision_without_unbuilt_one_between() {
        let rows = DisplayedRows::new(vec![
            vec![row_of(0, 0)],
            Vec::new(),
            vec![row_of(2, 0)],
            vec![row_of(3, 0)],
            Vec::new(),
        ]);
        assert_eq!(rows.built_block(0), 0..1);
        assert_eq!(rows.built_block(1), 1..1);
        assert_eq!(rows.built_block(3), 2..4);
        assert_eq!(rows.revision_start(1), 1);
        assert_eq!(rows.revision_start(5), 3);
    }

    #[test]
    fn replacing_the_rows_of_a_revision_moves_the_rows_below() {
        let mut rows = DisplayedRows::new(vec![vec![row_of(0, 0)], vec![row_of(1, 0)]]);
        rows.replace_revision_rows(0, vec![row_of(0, 0), row_of(0, 1), row_of(0, 2)]);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows.first_row_index(1), Some(3));
        assert_eq!(lines_of(rows.range(2..4)), [(0, 2), (1, 0)]);
    }

    #[test]
    fn find_returns_the_next_line_when_the_line_is_not_displayed() {
        let commit = fake::scrolloff_rename();
        let wide = commit_rows(&commit, /* width */ 110, &Theme::monochrome());
        let narrow = commit_rows(&commit, /* width */ 12, &Theme::monochrome());
        let code = wide
            .iter()
            .find(|row| matches!(row.content, Content::Split { .. }))
            .unwrap();
        let narrow = DisplayedRows::from_rows(narrow);
        let found = &narrow[find(&narrow, code.anchor())];
        assert!(found.line_index >= code.line_index);
    }

    #[test]
    fn rules_and_file_name_are_colored() {
        let commits = [fake::scrolloff_rename()];
        let path = file_at(&commits[0], "src/config.rs").path.to_string();
        for theme in &themes() {
            let screen_rows = screen_rows(&commits, theme);
            let backend = render_on_a_single_screen(&commits, theme);
            let buffer = backend.buffer();
            let last_column = buffer.area.width - 1;
            // File name, then the rule below it.
            let file_name = file_name_row(&screen_rows, &path) as u16;
            assert_eq!(buffer[(0, file_name)].fg, theme.file.fg.unwrap());
            assert_eq!(buffer[(last_column, file_name + 1)].symbol(), "─");
            assert_eq!(
                buffer[(last_column, file_name + 1)].fg,
                theme.file.fg.unwrap()
            );
            // Separator below the commit, on its last row.
            let separator = (screen_rows.len() - 1) as u16;
            assert_eq!(buffer[(last_column, separator)].symbol(), "─");
            assert_eq!(
                buffer[(last_column, separator)].fg,
                theme.revision_separator.fg.unwrap()
            );
        }
    }

    #[test]
    fn status_bar_displays_the_mode() {
        for theme in &themes() {
            let backend = render(
                &[short_commit()],
                /* width */ 110,
                /* height */ 26,
                Viewport::default(),
                theme,
            );
            let buffer = backend.buffer();
            let status_bar: String = (0..8).map(|x| buffer[(x, 25)].symbol()).collect();
            assert_eq!(status_bar, " Review ");
            assert_eq!(buffer[(1, 25)].bg, theme.review_mode.bg.unwrap());
        }
    }

    /// A viewport whose first row and cursor are the row `row_index`.
    fn viewport_on(row_index: usize) -> Viewport {
        Viewport { cursor: row_index, top: row_index }
    }

    /// The last row of `backend`, as text.
    fn status_bar(backend: &TestBackend) -> String {
        status_bar_until(backend, backend.buffer().area.width)
    }

    /// The blank column and the percentage at the end of the status bar.
    const STATUS_BAR_PERCENTAGE_COLUMNS_COUNT: u16 = 5;

    /// The last row of `backend` without the blank column and the percentage at its end, as text.
    fn status_bar_without_percentage(backend: &TestBackend) -> String {
        status_bar_until(
            backend,
            backend.buffer().area.width - STATUS_BAR_PERCENTAGE_COLUMNS_COUNT,
        )
    }

    /// The columns of the last row of `backend` before the column `end_x`, as text.
    fn status_bar_until(backend: &TestBackend, end_x: u16) -> String {
        let buffer = backend.buffer();
        let y = buffer.area.height - 1;
        (0..end_x).map(|x| buffer[(x, y)].symbol()).collect()
    }

    /// The cells of the last row of `backend`, after the mode and the blank column.
    fn status_bar_content_cells(backend: &TestBackend) -> Vec<&ratatui::buffer::Cell> {
        let buffer = backend.buffer();
        let y = buffer.area.height - 1;
        (STATUS_BAR_CONTENT_X..buffer.area.width)
            .map(|x| &buffer[(x, y)])
            .collect()
    }

    /// The first column of the content of the status bar: after ` Review ` and a blank column.
    const STATUS_BAR_CONTENT_X: u16 = 9;

    /// What the status bar displays by default when the cursor is on the commit `index` of
    /// `commits`.
    fn expected_revision_status(commits: &[Commit], index: usize) -> String {
        let commit = &commits[index];
        format!(
            "commit {}/{}: {} {}",
            index + 1,
            commits.len(),
            commit.short_hash(),
            commit.subject
        )
    }

    #[test]
    fn the_header_rows_belong_to_their_commit() {
        let commits = short_commits();
        let rows = rows_of(&commits, /* width */ 110);
        header_row_indexes(&commits, /* width */ 110)
            .into_iter()
            .enumerate()
            .for_each(|(commit, header_row_index)| {
                assert_eq!(revision_index(&rows, header_row_index), commit);
            });
    }

    #[test]
    fn the_separator_is_the_first_line_of_the_next_commit() {
        let commits = short_commits();
        let rows = rows_of(&commits, /* width */ 110);
        let headers = header_row_indexes(&commits, /* width */ 110);
        // The separator is between the blank row ending each commit and the header of the next one.
        headers
            .iter()
            .skip(1)
            .enumerate()
            .for_each(|(previous_commit_index, header_row_index)| {
                assert_eq!(
                    revision_index(&rows, header_row_index - 1),
                    previous_commit_index + 1,
                    "separator"
                );
                assert_eq!(
                    revision_index(&rows, header_row_index - 2),
                    previous_commit_index,
                    "blank row"
                );
                assert_eq!(
                    revision_index(&rows, *header_row_index),
                    previous_commit_index + 1,
                    "header"
                );
            });
    }

    #[test]
    fn the_separator_below_the_last_commit_belongs_to_the_last_commit() {
        let commits = short_commits();
        let rows = rows_of(&commits, /* width */ 110);
        let last_commit_index = commits.len() - 1;
        assert_eq!(revision_index(&rows, rows.len() - 1), last_commit_index);
        assert_eq!(revision_index(&rows, rows.len() - 2), last_commit_index);
    }

    #[test]
    fn all_the_rows_of_a_commit_belong_to_it() {
        let commits = short_commits();
        let rows = rows_of(&commits, /* width */ 110);
        let headers = header_row_indexes(&commits, /* width */ 110);
        headers
            .iter()
            .enumerate()
            .for_each(|(commit, header_row_index)| {
                // Everything but the separator below it, which is the first row of the next commit.
                let end_row_index = headers
                    .get(commit + 1)
                    .map_or(rows.len(), |next_header_row_index| {
                        next_header_row_index - 1
                    });
                for row_index in *header_row_index..end_row_index {
                    assert_eq!(revision_index(&rows, row_index), commit, "{row_index}");
                }
            });
    }

    #[test]
    fn status_bar_displays_the_commit_the_cursor_is_on() {
        let commits = short_commits();
        themes()
            .iter()
            .chain([&Theme::monochrome()])
            .for_each(|theme| {
                // Wide enough to not crop the longest summary.
                header_row_indexes(&commits, /* width */ 200)
                    .into_iter()
                    .enumerate()
                    .for_each(|(commit, header_row_index)| {
                        let backend = render(
                            &commits,
                            /* width */ 200,
                            /* height */ 30,
                            viewport_on(header_row_index),
                            theme,
                        );
                        // Nothing but blanks follows the summary, which may end with a space.
                        let expected =
                            format!(" Review  {}", expected_revision_status(&commits, commit));
                        let status_bar = status_bar_without_percentage(&backend);
                        let after = status_bar.strip_prefix(&expected).expect(&status_bar);
                        assert!(after.chars().all(|c| c == ' '), "{status_bar:?}");
                    });
            });
    }

    #[test]
    fn status_bar_is_updated_when_the_cursor_moves() {
        let commits = short_commits();
        let headers = header_row_indexes(&commits, /* width */ 200);
        // The cursor goes from the middle of the first commit to the separator above the second,
        // which is the first line of the second commit.
        let middle_row_index = headers[0] + 3;
        let viewport = Viewport {
            cursor: middle_row_index,
            top: headers[0],
        };
        assert_eq!(
            status_bar_without_percentage(&render(
                &commits,
                /* width */ 200,
                /* height */ 30,
                viewport,
                &Theme::monochrome()
            ))
            .trim_end(),
            format!(
                " Review  {}",
                expected_revision_status(&commits, /* index */ 0)
            )
        );
        let viewport = Viewport { cursor: headers[1] - 1, top: headers[0] };
        assert_eq!(
            status_bar_without_percentage(&render(
                &commits,
                /* width */ 200,
                /* height */ 30,
                viewport,
                &Theme::monochrome()
            ))
            .trim_end(),
            format!(
                " Review  {}",
                expected_revision_status(&commits, /* index */ 1)
            )
        );
    }

    #[test]
    fn status_bar_counts_the_displayed_commits_and_starts_at_one() {
        let commits = short_commits();
        let count = commits.len();
        let first = status_bar(&render(
            &commits,
            /* width */ 200,
            /* height */ 30,
            viewport_on(/* row_index */ 0),
            &Theme::monochrome(),
        ));
        assert!(first.contains(&format!("commit 1/{count}: ")), "{first}");
        let rows = rows_of(&commits, /* width */ 200);
        let last = status_bar(&render(
            &commits,
            /* width */ 200,
            /* height */ 30,
            viewport_on(rows.len() - 1),
            &Theme::monochrome(),
        ));
        assert!(
            last.contains(&format!("commit {count}/{count}: ")),
            "{last}"
        );
    }

    #[test]
    fn status_bar_summary_is_preceded_by_a_left_to_right_mark() {
        // Summaries fully right-to-left, right-to-left then left-to-right, left-to-right then
        // right-to-left, and fully left-to-right.
        for commit in [
            fake::rtl_summary(),
            fake::rtl_then_ltr_summary(),
            fake::ltr_then_rtl_summary(),
            fake::scrolloff_rename(),
        ] {
            let (buffer, _) = draw_with(
                std::slice::from_ref(&commit),
                /* width */ 200,
                /* height */ 30,
                viewport_on(/* row_index */ 0),
                /* pending_count */ None,
                /* error_modal */ None,
                &Theme::monochrome(),
            );
            let status_bar: String = (0..200 - STATUS_BAR_PERCENTAGE_COLUMNS_COUNT)
                .map(|x| buffer[(x, 29)].symbol())
                .collect();
            let expected = format!(
                " Review  commit 1/1: {} {LEFT_TO_RIGHT_MARK}{}",
                commit.short_hash(),
                commit.subject
            );
            assert_eq!(status_bar.trim_end(), expected);
            // Only before the summary.
            assert_eq!(status_bar.matches(LEFT_TO_RIGHT_MARK).count(), 1);
        }
    }

    #[test]
    fn status_bar_summary_is_not_replaced() {
        let commits = [fake::invisible_characters()];
        let status_bar = status_bar(&render(
            &commits,
            /* width */ 200,
            /* height */ 30,
            viewport_on(/* row_index */ 0),
            &Theme::monochrome(),
        ));
        // The replacements of a zero-width space (`⌁`) and of a trailing space (`∙`).
        assert!(!status_bar.contains('⌁'), "{status_bar}");
        assert!(!status_bar.contains('∙'), "{status_bar}");
        assert!(
            status_bar.contains("lint: add fixtures for"),
            "{status_bar}"
        );
    }

    /// The text of the status bar while the cursor is on the revision `index` of `revisions`.
    fn status_text(revisions: &[Revision], index: usize) -> String {
        text(&revision_status(
            &Revisions::from(revisions.to_vec()),
            index,
            &Theme::monochrome(),
        ))
    }

    /// The index and the working directory, without files.
    fn index_and_working_directory(index: Index) -> [Revision; 2] {
        [
            Revision::Index(index),
            Revision::WorkingDirectory(WorkingDirectory { files: Vec::new() }),
        ]
    }

    /// A todo entry running `make test`, with a comment.
    fn exec_entry() -> Revision {
        Revision::TodoEntry(TodoEntry {
            action: "exec".to_string(),
            summary: "make test".to_string(),
            body: "# Runs the tests.\n".to_string(),
        })
    }

    /// The fake commit [`fake::small()`] as a todo entry applying it with `action`.
    fn todo_commit(action: &str) -> Revision {
        Revision::Commit(Commit {
            todo_action: Some(action.to_string()),
            ..fake::small()
        })
    }

    /// The fake commit [`fake::small()`] as a todo entry picking it.
    fn picked_commit() -> Revision {
        todo_commit("pick")
    }

    #[test]
    fn todo_entry_displays_its_action_its_line_and_its_comments() {
        assert_eq!(
            revision_texts(&exec_entry())[..3],
            ["exec make test", "", "# Runs the tests."]
        );
    }

    #[test]
    fn todo_entry_naming_a_commit_displays_the_action_before_the_hash() {
        let commit = fake::small();
        assert!(
            revision_texts(&todo_commit("squash"))[0].starts_with(&format!(
                "squash {} {}",
                commit.short_hash(),
                commit.subject
            ))
        );
    }

    #[test]
    fn picked_commit_looks_like_a_commit() {
        let commit = Revision::Commit(fake::small());
        for action in ["pick", "p"] {
            assert_eq!(
                revision_texts(&todo_commit(action)),
                revision_texts(&commit)
            );
        }
    }

    #[test]
    fn reworded_commit_displays_its_action_but_no_diff() {
        let commit = fake::small();
        let commit_texts = revision_texts(&Revision::Commit(commit.clone()));
        for action in ["reword", "r"] {
            let texts = revision_texts(&todo_commit(action));
            assert_eq!(texts[0], format!("{action} {}", commit_texts[0]));
            let paths: Vec<_> = commit
                .files
                .iter()
                .map(|file| file.path.to_string())
                .collect();
            // The commit displays the names of its files.
            assert!(commit_texts.iter().any(|text| paths.contains(text)));
            assert!(texts.iter().all(|text| !paths.contains(text)), "{texts:?}");
        }
    }

    #[test]
    fn status_bar_of_a_todo_entry_counts_the_todo_entries() {
        let commit = fake::small();
        let revisions = [
            Revision::Commit(fake::small()),
            picked_commit(),
            exec_entry(),
        ];
        assert_eq!(
            status_text(&revisions, /* index */ 0),
            format!(
                "commit 1/1: {} {LEFT_TO_RIGHT_MARK}{}",
                commit.short_hash(),
                commit.subject
            )
        );
        assert_eq!(
            status_text(&revisions, /* index */ 1),
            format!(
                "todo 1/2: pick {} {LEFT_TO_RIGHT_MARK}{}",
                commit.short_hash(),
                commit.subject
            )
        );
        assert_eq!(
            status_text(&revisions, /* index */ 2),
            format!("todo 2/2: exec {LEFT_TO_RIGHT_MARK}make test")
        );
    }

    #[test]
    fn status_bar_of_the_index_is_for_the_branch_then_the_subject() {
        let revisions = index_and_working_directory(index(on_main(), "Subject", ""));
        assert_eq!(
            status_text(&revisions, /* index */ 0),
            format!("index for main: {LEFT_TO_RIGHT_MARK}Subject")
        );
    }

    #[test]
    fn status_bar_of_the_index_during_a_rebase_is_for_git_rebase_continue() {
        let revisions =
            index_and_working_directory(index(NextCommit::RebaseContinue, "Subject", ""));
        assert_eq!(
            status_text(&revisions, /* index */ 0),
            format!("index for git rebase --continue: {LEFT_TO_RIGHT_MARK}Subject")
        );
    }

    #[test]
    fn status_bar_of_the_index_of_a_detached_head_has_no_branch() {
        let revisions = index_and_working_directory(index(NextCommit::DetachedHead, "Subject", ""));
        assert_eq!(
            status_text(&revisions, /* index */ 0),
            format!("index: {LEFT_TO_RIGHT_MARK}Subject")
        );
    }

    #[test]
    fn status_bar_of_the_index_without_next_commit_message_has_no_subject() {
        let revisions = index_and_working_directory(index(on_main(), "", ""));
        assert_eq!(status_text(&revisions, /* index */ 0), "index for main");
    }

    #[test]
    fn status_bar_of_the_working_directory_without_conflicts_is_working_directory() {
        let revisions = index_and_working_directory(index(on_main(), "Subject", ""));
        assert_eq!(status_text(&revisions, /* index */ 1), "working directory");
    }

    /// The index where `a.txt` is unmerged, and the working directory where `conflicts_count`
    /// conflict markers are added to it.
    fn revisions_with_conflicts(conflicts_count: usize) -> [Revision; 2] {
        let mut index = index(on_main(), "Subject", "");
        index.files.push(unmerged("a.txt"));
        let markers = vec![line(LineKind::Added, "<<<<<<< HEAD"); conflicts_count];
        let working_directory = WorkingDirectory { files: vec![modified("a.txt", markers)] };
        [
            Revision::Index(index),
            Revision::WorkingDirectory(working_directory),
        ]
    }

    #[test]
    fn status_bar_of_the_working_directory_counts_the_conflicts_left_in_the_error_style() {
        let revisions = revisions_with_conflicts(/* conflicts_count */ 2);
        for theme in &themes() {
            let status = revision_status(
                &Revisions::from(revisions.to_vec()),
                /* index */ 1,
                theme,
            );
            assert_eq!(text(&status), "working directory (2 conflicts left)");
            assert!(
                styles_of(&status, "working directory")
                    .iter()
                    .all(|style| *style == theme.status_bar_content)
            );
            assert!(
                styles_of(&status, "(2 conflicts left)")
                    .iter()
                    .all(|style| *style == theme.error)
            );
        }
    }

    #[test]
    fn status_bar_of_the_working_directory_with_a_single_conflict_is_singular() {
        let revisions = revisions_with_conflicts(/* conflicts_count */ 1);
        assert_eq!(
            status_text(&revisions, /* index */ 1),
            "working directory (1 conflict left)"
        );
    }

    #[test]
    fn status_bar_content_is_gray() {
        for (theme, gray, background) in &[
            (Theme::dark(), Color::Indexed(248), Color::Reset),
            (Theme::light(), Color::Indexed(240), Color::Indexed(252)),
        ] {
            let backend = render(
                &[short_commit()],
                /* width */ 200,
                /* height */ 30,
                viewport_on(/* row_index */ 0),
                theme,
            );
            let content = status_bar_content_cells(&backend);
            let texts: Vec<_> = content.iter().filter(|cell| cell.symbol() != " ").collect();
            assert!(!texts.is_empty());
            for cell in &texts {
                assert_eq!(cell.fg, *gray, "{}", cell.symbol());
                assert_eq!(cell.bg, *background, "{}", cell.symbol());
            }
            // The mode keeps its own colors.
            let mode = &backend.buffer()[(1, 29)];
            assert_eq!(mode.bg, theme.review_mode.bg.unwrap());
        }
    }

    #[test]
    fn light_status_bar_has_a_light_gray_background_but_for_the_mode() {
        let theme = Theme::light();
        // Wide enough for the whole commit text, with blank columns after it.
        let backend = render(
            &[short_commit()],
            /* width */ 200,
            /* height */ 30,
            viewport_on(/* row_index */ 0),
            &theme,
        );
        let buffer = backend.buffer();
        for x in 0..8 {
            assert_eq!(buffer[(x, 29)].bg, Color::Blue, "mode {x}");
        }
        // The blank column after the mode, the content and the blank columns after it.
        for x in 8..200 {
            assert_eq!(buffer[(x, 29)].bg, Color::Indexed(252), "{x}");
        }
    }

    #[test]
    fn light_status_bar_background_is_kept_by_the_ellipsis() {
        // Its status bar content is wider than 40 columns.
        let backend = render(
            &[short_commit()],
            /* width */ 40,
            /* height */ 30,
            viewport_on(/* row_index */ 0),
            &Theme::light(),
        );
        let ellipsis = &backend.buffer()[(39 - STATUS_BAR_PERCENTAGE_COLUMNS_COUNT, 29)];
        assert_eq!(ellipsis.symbol(), "…");
        assert_eq!(ellipsis.bg, Color::Indexed(252));
    }

    #[test]
    fn dark_and_monochrome_status_bars_have_no_background_but_for_the_mode() {
        for theme in &[Theme::dark(), Theme::monochrome()] {
            let backend = render(
                &[short_commit()],
                /* width */ 200,
                /* height */ 30,
                viewport_on(/* row_index */ 0),
                theme,
            );
            for x in 8..200 {
                assert_eq!(backend.buffer()[(x, 29)].bg, Color::Reset, "{x}");
            }
        }
    }

    #[test]
    fn status_bar_content_has_no_color_without_colors() {
        let backend = render(
            &[short_commit()],
            /* width */ 200,
            /* height */ 30,
            viewport_on(/* row_index */ 0),
            &Theme::monochrome(),
        );
        for cell in &status_bar_content_cells(&backend) {
            assert_eq!(cell.fg, Color::Reset, "{}", cell.symbol());
            assert_eq!(cell.bg, Color::Reset, "{}", cell.symbol());
            assert!(!cell.modifier.contains(Modifier::REVERSED));
        }
    }

    #[test]
    fn status_bar_content_that_does_not_fit_is_cropped_with_an_ellipsis() {
        // Its status bar content is wider than 90 columns.
        let commits = [fake::file_changes()];
        let full = format!(
            " Review  {}",
            expected_revision_status(&commits, /* index */ 0)
        );
        for width in [40, 60, 90] {
            let backend = render(
                &commits,
                width,
                /* height */ 30,
                viewport_on(/* row_index */ 0),
                &Theme::monochrome(),
            );
            let content_end = usize::from(width - STATUS_BAR_PERCENTAGE_COLUMNS_COUNT);
            let expected: String = full.chars().take(content_end - 1).chain(['…']).collect();
            assert_eq!(status_bar_without_percentage(&backend), expected);
        }
    }

    #[test]
    fn status_bar_content_that_just_fits_is_not_cropped() {
        let commits = [short_commit()];
        let full = format!(
            " Review  {}",
            expected_revision_status(&commits, /* index */ 0)
        );
        let width = full.chars().count() as u16 + STATUS_BAR_PERCENTAGE_COLUMNS_COUNT;
        let backend = render(
            &commits,
            width,
            /* height */ 30,
            viewport_on(/* row_index */ 0),
            &Theme::monochrome(),
        );
        assert_eq!(status_bar_without_percentage(&backend), full);
        // One column less crops it.
        let backend = render(
            &commits,
            width - 1,
            /* height */ 30,
            viewport_on(/* row_index */ 0),
            &Theme::monochrome(),
        );
        assert_eq!(
            status_bar_without_percentage(&backend),
            full.chars()
                .take(full.chars().count() - 2)
                .chain(['…'])
                .collect::<String>()
        );
    }

    #[test]
    fn ellipsis_of_the_cropped_status_bar_content_is_gray() {
        // Its status bar content is wider than 40 columns.
        let backend = render(
            &[short_commit()],
            /* width */ 40,
            /* height */ 30,
            viewport_on(/* row_index */ 0),
            &Theme::dark(),
        );
        let ellipsis = &backend.buffer()[(39 - STATUS_BAR_PERCENTAGE_COLUMNS_COUNT, 29)];
        assert_eq!(ellipsis.symbol(), "…");
        assert_eq!(ellipsis.fg, Color::Indexed(248));
    }

    #[test]
    fn mode_is_in_reverse_video_and_bold_without_colors() {
        let backend = render(
            &[short_commit()],
            /* width */ 110,
            /* height */ 26,
            Viewport::default(),
            &Theme::monochrome(),
        );
        let buffer = backend.buffer();
        let status_bar: String = (0..8).map(|x| buffer[(x, 25)].symbol()).collect();
        assert_eq!(status_bar, " Review ");
        assert!((0..8).all(|x| {
            buffer[(x, 25)]
                .modifier
                .contains(Modifier::REVERSED | Modifier::BOLD)
        }));
    }

    /// The fake commits displaying all the styles: of the file changes, of the invisible
    /// characters, and of the wrapped lines.
    fn commits_with_all_the_styles() -> [Commit; 3] {
        [
            fake::file_changes(),
            fake::invisible_characters(),
            fake::line_wrapping(),
        ]
    }

    #[test]
    fn monochrome_theme_displays_no_color() {
        let backend =
            render_on_a_single_screen(&commits_with_all_the_styles(), &Theme::monochrome());
        assert!(backend.buffer().content.iter().all(|cell| {
            cell.fg == Color::Reset
                && cell.bg == Color::Reset
                && cell.underline_color == Color::Reset
        }));
    }

    #[test]
    fn monochrome_theme_keeps_bold() {
        let commits = commits_with_all_the_styles();
        let bold = |backend: TestBackend| -> Vec<bool> {
            backend
                .buffer()
                .content
                .iter()
                .map(|cell| cell.modifier.contains(Modifier::BOLD))
                .collect()
        };
        // Without colors, the changed words are underlined instead of bold.
        let dark = Theme::dark();
        let dark_without_bold_words = Theme {
            removed_word: dark.removed_word.not_bold(),
            added_word: dark.added_word.not_bold(),
            moved_word: dark.moved_word.not_bold(),
            ..dark
        };
        assert_eq!(
            bold(render_on_a_single_screen(&commits, &Theme::monochrome())),
            bold(render_on_a_single_screen(
                &commits,
                &dark_without_bold_words
            ))
        );
    }

    #[test]
    fn invisible_characters_of_the_header_are_replaced_per_field() {
        let mut commit = fake::invisible_characters();
        commit.decorations = vec![Decoration::LocalBranch("fix\u{200b} ".to_string())];
        for theme in &themes() {
            let header = header(&commit, theme);
            assert_eq!(
                text(&header),
                "c7e05b9 lint: add fixtures for⌁ invisible characters∙ Zoé⍽Durand 05/10/2026 \
                 (fix⌁∙)"
            );
            assert_eq!(style_in(&header, "⍽"), theme.author.patch(theme.invisible));
            assert_eq!(
                style_in(&header, "⌁"),
                theme.local_branch.patch(theme.invisible)
            );
            assert_eq!(
                style_in(&header, "∙"),
                theme.local_branch.patch(theme.highlighted_whitespace)
            );
        }
    }

    #[test]
    fn replacements_are_bold_red_and_tabs_dim_gray() {
        let commit = fake::invisible_characters();
        for theme in &themes() {
            let rows = commit_rows(&commit, /* width */ 110, theme);
            let Content::Text(body) = &rows[2].content else {
                panic!("the body is not split");
            };
            assert_eq!(style_in(body, "⍽"), theme.invisible);
            assert_eq!(style_in(body, "∙"), theme.highlighted_whitespace);
            let makefile = file_rows(file_at(&commit, "Makefile"), /* width */ 110, theme);
            let Content::Split { right, .. } = &makefile[7].content else {
                panic!("hunk rows are split");
            };
            assert_eq!(text(right), "│ 5 │ ⇥   cc $(CFLAGS) -o app main.c");
            assert_eq!(style_in(right, "⇥   "), theme.dimmed_whitespace);
            let Content::Split { right, .. } = &makefile[4].content else {
                panic!("hunk rows are split");
            };
            // A trailing tab is trailing whitespace, and here a changed word too.
            assert_eq!(text(right), "│ 2 │ all: build⇥ ");
            let emphasis = Style::new().bg(theme.added_word.bg.unwrap());
            assert_eq!(
                style_in(right, "⇥ "),
                theme
                    .added_line
                    .patch(emphasis)
                    .patch(theme.highlighted_whitespace)
            );
        }
    }

    #[test]
    fn tab_stops_are_counted_from_the_beginning_of_the_code() {
        let commit = fake::invisible_characters();
        let makefile = file_rows(
            file_at(&commit, "Makefile"),
            /* width */ 110,
            &Theme::monochrome(),
        );
        // `CFLAGS` is 6 columns wide, the next tab stop is at column 8.
        assert_eq!(text_of_row(&makefile[3]).1, "│ 1 │+CFLAGS⇥ = -O2");
    }

    #[test]
    fn carriage_returns_are_hidden_when_line_endings_are_consistent() {
        let commit = fake::invisible_characters();
        let emoji = file_rows(
            file_at(&commit, "tests/fixtures/emoji.rs"),
            /* width */ 110,
            &Theme::monochrome(),
        );
        let (left, right) = row_starting_with(&emoji, "│ 7 │");
        assert_eq!(left, "│ 7 │-const JOINED: &str = \"ab\";");
        assert_eq!(right, "│ 7 │+const JOINED: &str = \"a⌁b⌁\";");
    }

    #[test]
    fn carriage_returns_are_shown_when_line_endings_are_inconsistent() {
        let commit = fake::invisible_characters();
        let script = file_rows(
            file_at(&commit, "scripts/build.bat"),
            /* width */ 110,
            &Theme::monochrome(),
        );
        let (left, right) = row_starting_with(&script, "│ 3 │");
        assert_eq!(left, "│ 3 │-exit /b 0␍");
        assert_eq!(right, "│ 3 │+exit /b 0");
    }

    #[test]
    fn carriage_returns_of_the_body_are_shown() {
        let commit = fake::invisible_characters();
        let rows = commit_rows(&commit, /* width */ 110, &Theme::monochrome());
        assert_eq!(
            text_of_row(&rows[3]).0,
            "The batch script now always uses CRLF line endings.␍"
        );
    }

    #[test]
    fn invisible_characters_of_the_file_name_are_replaced() {
        let mut commit = fake::invisible_characters();
        file_at_mut(&mut commit, "tests/fixtures/lookalike.rs").path = "a\u{a0}b".into();
        let rows = commit_rows(&commit, /* width */ 110, &Theme::monochrome());
        assert!(rows.iter().any(|row| text_of_row(row).0 == "a⍽b"));
    }

    /// The position of the top left corner of the error modal displayed on `backend`.
    fn error_modal_corner(backend: &TestBackend) -> (u16, u16) {
        let buffer = backend.buffer();
        let corner = buffer
            .content
            .iter()
            .position(|cell| cell.symbol() == "┏")
            .unwrap();
        buffer.pos_of(corner)
    }

    #[test]
    fn border_of_the_error_modal_has_the_error_style_and_its_title_in_reverse_video() {
        let error_modal = unknown_settings_error_modal();
        for theme in &themes() {
            let backend = render_with_error_modal(
                &[short_commit()],
                /* width */ 110,
                /* height */ 26,
                Viewport::default(),
                Some(&error_modal),
                theme,
            );
            let buffer = backend.buffer();
            let (x, y) = error_modal_corner(&backend);
            // The corner, and the left border below it.
            for position in [(x, y), (x, y + 1)] {
                assert_eq!(buffer[position].fg, theme.error.fg.unwrap());
                assert_eq!(buffer[position].bg, Color::Reset);
                assert!(!buffer[position].modifier.contains(Modifier::REVERSED));
            }
            // The space before the title, then its first letter.
            assert_eq!(buffer[(x + 2, y)].symbol(), "U");
            for position in [(x + 1, y), (x + 2, y)] {
                assert_eq!(buffer[position].fg, theme.error.fg.unwrap());
                assert!(
                    buffer[position]
                        .modifier
                        .contains(Modifier::REVERSED | Modifier::BOLD)
                );
            }
        }
    }

    #[test]
    fn title_of_the_error_modal_is_in_reverse_video_without_colors() {
        let error_modal = unknown_settings_error_modal();
        let backend = render_with_error_modal(
            &[short_commit()],
            /* width */ 110,
            /* height */ 26,
            Viewport::default(),
            Some(&error_modal),
            &Theme::monochrome(),
        );
        let buffer = backend.buffer();
        let (x, y) = error_modal_corner(&backend);
        assert!(!buffer[(x, y)].modifier.contains(Modifier::REVERSED));
        assert!(
            buffer[(x + 2, y)]
                .modifier
                .contains(Modifier::REVERSED | Modifier::BOLD)
        );
    }

    #[test]
    fn bottom_border_of_the_error_modal_tells_how_to_close_it() {
        let error_modal = unknown_settings_error_modal();
        for theme in &themes() {
            let backend = render_with_error_modal(
                &[short_commit()],
                /* width */ 110,
                /* height */ 26,
                Viewport::default(),
                Some(&error_modal),
                theme,
            );
            let buffer = backend.buffer();
            let (left, top) = error_modal_corner(&backend);
            let bottom = (top..26)
                .find(|&y| buffer[(left, y)].symbol() == "┗")
                .unwrap();
            let right = (left..110)
                .find(|&x| buffer[(x, bottom)].symbol() == "┛")
                .unwrap();
            let border: String = (left + 1..right)
                .map(|x| buffer[(x, bottom)].symbol())
                .collect();
            let (before, after) = border.split_once(" Press any key to close ").unwrap();
            // Centered.
            assert!(before.chars().count().abs_diff(after.chars().count()) <= 1);
            assert!(before.chars().chain(after.chars()).all(|c| c == '━'));
            let start = left + 1 + before.chars().count() as u16;
            for x in start..start + 24 {
                assert_eq!(buffer[(x, bottom)].fg, theme.error.fg.unwrap());
                assert!(!buffer[(x, bottom)].modifier.contains(Modifier::REVERSED));
            }
        }
    }

    /// The rows of the screen displaying a short commit and `error_modal`, 110 columns wide.
    fn screen_rows_with_error_modal(error_modal: &ErrorModal) -> Vec<String> {
        let backend = render_with_error_modal(
            &[short_commit()],
            /* width */ 110,
            /* height */ 26,
            Viewport::default(),
            Some(error_modal),
            &Theme::dark(),
        );
        let buffer = backend.buffer();
        (0..26)
            .map(|y| (0..110).map(|x| buffer[(x, y)].symbol()).collect())
            .collect()
    }

    #[test]
    fn bottom_border_of_a_warning_tells_how_to_silence_it() {
        let rows = screen_rows_with_error_modal(&ErrorModal::MissingCompiler {
            error: "cc not found".to_string(),
        });
        assert!(rows.iter().any(|row| {
            row.contains(" Press n to never show this again, any other key to close ")
        }));
    }

    #[test]
    fn grammar_failures_display_the_first_line_of_each_error() {
        let rows = screen_rows_with_error_modal(&ErrorModal::GrammarFailures(vec![(
            "rust".to_string(),
            "parser.c: error\nscanner.c: error".to_string(),
        )]));
        assert!(rows.iter().any(|row| row.contains("rust: parser.c: error")));
        assert!(!rows.iter().any(|row| row.contains("scanner.c")));
    }

    #[test]
    fn inside_of_the_error_modal_has_the_default_background() {
        let error_modal = unknown_settings_error_modal();
        for theme in &[Theme::dark(), Theme::light(), Theme::monochrome()] {
            let backend = render_with_error_modal(
                &[short_commit()],
                /* width */ 110,
                /* height */ 26,
                Viewport::default(),
                Some(&error_modal),
                theme,
            );
            let buffer = backend.buffer();
            let (x, y) = error_modal_corner(&backend);
            // The blank row, then the padding and the text below it.
            assert_eq!(buffer[(x + 2, y + 2)].symbol(), "l");
            for position in [(x + 1, y + 1), (x + 1, y + 2), (x + 2, y + 2)] {
                assert_eq!(buffer[position].bg, Color::Reset);
                assert!(!buffer[position].modifier.contains(Modifier::REVERSED));
            }
        }
    }

    #[test]
    fn header_row_is_the_row_below_the_separator_of_the_commit() {
        let commits = short_commits();
        let rows = rows_of(&commits, /* width */ 110);
        header_row_indexes(&commits, /* width */ 110)
            .into_iter()
            .enumerate()
            .for_each(|(commit, header_row_index)| {
                assert_eq!(
                    header_row(&rows, commit),
                    Some(header_row_index),
                    "{commit}"
                );
                if commit > 0 {
                    assert!(
                        matches!(rows[header_row_index - 1].content, Content::Rule(_)),
                        "{commit}"
                    );
                }
            });
    }

    #[test]
    fn header_row_of_a_missing_commit_is_none() {
        assert_eq!(
            header_row(
                &rows_of(&[short_commit()], /* width */ 110),
                /* commit */ 1
            ),
            None
        );
        assert_eq!(header_row(&DisplayedRows::default(), /* commit */ 0), None);
    }

    #[test]
    fn next_revision_goes_to_the_header_of_the_next_commit() {
        let commits = short_commits();
        let rows = rows_of(&commits, /* width */ 110);
        let headers = header_row_indexes(&commits, /* width */ 110);
        headers.windows(2).enumerate().for_each(|(commit, pair)| {
            // On the header, then on the second row of the commit, then on its blank last row.
            for row_index in [pair[0], pair[0] + 1, pair[1] - 2] {
                assert_eq!(
                    next_revision(&rows, row_index, /* count */ 1),
                    pair[1],
                    "{commit} {row_index}"
                );
            }
        });
    }

    #[test]
    fn next_revision_from_the_separator_goes_to_the_commit_below_the_one_it_belongs_to() {
        // The separator above the 2nd commit belongs to it: `J` goes to the 3rd commit.
        let commits = short_commits();
        let rows = rows_of(&commits, /* width */ 110);
        let headers = header_row_indexes(&commits, /* width */ 110);
        assert_eq!(
            next_revision(&rows, headers[1] - 1, /* count */ 1),
            headers[2]
        );
    }

    #[test]
    fn next_revision_repeats_and_stops_on_the_last_commit() {
        let commits = short_commits();
        let rows = rows_of(&commits, /* width */ 110);
        let headers = header_row_indexes(&commits, /* width */ 110);
        let last_commit_index = headers.len() - 1;
        assert_eq!(
            next_revision(&rows, /* row_index */ 0, /* count */ 2),
            headers[2]
        );
        assert_eq!(
            next_revision(&rows, headers[0] + 3, /* count */ 2),
            headers[2]
        );
        assert_eq!(
            next_revision(&rows, /* row_index */ 0, last_commit_index + 1),
            headers[last_commit_index]
        );
        assert_eq!(
            next_revision(&rows, /* row_index */ 0, last_commit_index + 10),
            headers[last_commit_index]
        );
        assert_eq!(
            next_revision(&rows, /* row_index */ 0, usize::MAX),
            headers[last_commit_index]
        );
    }

    #[test]
    fn next_revision_does_nothing_on_the_last_commit() {
        let commits = short_commits();
        let rows = rows_of(&commits, /* width */ 110);
        let last_header_row_index = header_row_indexes(&commits, /* width */ 110).pop().unwrap();
        // The header, a row in the middle, and the separator below the last commit.
        for row_index in [
            last_header_row_index,
            last_header_row_index + 2,
            rows.len() - 2,
            rows.len() - 1,
        ] {
            assert_eq!(
                next_revision(&rows, row_index, /* count */ 1),
                row_index,
                "{row_index}"
            );
        }
        assert_eq!(
            next_revision(&rows, last_header_row_index, /* count */ 5),
            last_header_row_index
        );
    }

    #[test]
    fn previous_revision_on_a_row_of_a_commit_goes_to_its_header() {
        let commits = short_commits();
        let rows = rows_of(&commits, /* width */ 110);
        let headers = header_row_indexes(&commits, /* width */ 110);
        headers.windows(2).enumerate().for_each(|(commit, pair)| {
            for row_index in [pair[0] + 1, pair[0] + 3, pair[1] - 2] {
                assert_eq!(
                    previous_revision(&rows, row_index, /* count */ 1),
                    pair[0],
                    "{commit} {row_index}"
                );
            }
        });
    }

    #[test]
    fn previous_revision_on_a_header_goes_to_the_previous_header() {
        let commits = short_commits();
        let rows = rows_of(&commits, /* width */ 110);
        let headers = header_row_indexes(&commits, /* width */ 110);
        headers
            .windows(2)
            .for_each(|pair| assert_eq!(previous_revision(&rows, pair[1], /* count */ 1), pair[0]));
    }

    #[test]
    fn previous_revision_from_the_separator_goes_to_the_header_of_the_commit_above() {
        // The separator above the 3rd commit belongs to it, and is above its header: `K` goes to
        // the 2nd commit.
        let commits = short_commits();
        let rows = rows_of(&commits, /* width */ 110);
        let headers = header_row_indexes(&commits, /* width */ 110);
        assert_eq!(
            previous_revision(&rows, headers[2] - 1, /* count */ 1),
            headers[1]
        );
    }

    #[test]
    fn previous_revision_on_the_separator_below_the_last_commit_goes_to_its_header() {
        let commits = short_commits();
        let rows = rows_of(&commits, /* width */ 110);
        let last_header_row_index = header_row_indexes(&commits, /* width */ 110).pop().unwrap();
        assert_eq!(
            previous_revision(&rows, rows.len() - 1, /* count */ 1),
            last_header_row_index
        );
    }

    #[test]
    fn previous_revision_repeats_and_stops_on_the_first_commit() {
        let commits = short_commits();
        let rows = rows_of(&commits, /* width */ 110);
        let headers = header_row_indexes(&commits, /* width */ 110);
        // The first one goes to the header of the commit, the next ones to the previous commits.
        assert_eq!(
            previous_revision(&rows, headers[2] + 3, /* count */ 2),
            headers[1]
        );
        assert_eq!(
            previous_revision(&rows, headers[2], /* count */ 2),
            headers[0]
        );
        assert_eq!(
            previous_revision(&rows, headers[2] + 3, /* count */ 4),
            headers[0]
        );
        assert_eq!(
            previous_revision(&rows, headers[2] + 3, /* count */ 100),
            headers[0]
        );
        assert_eq!(
            previous_revision(&rows, headers[2] + 3, usize::MAX),
            headers[0]
        );
    }

    #[test]
    fn previous_revision_does_nothing_on_the_header_of_the_first_commit() {
        let rows = rows_of(&short_commits(), /* width */ 110);
        assert_eq!(
            previous_revision(&rows, /* row_index */ 0, /* count */ 1),
            0
        );
        assert_eq!(
            previous_revision(&rows, /* row_index */ 0, /* count */ 5),
            0
        );
        // On the second row of the first commit, it goes to the header.
        assert_eq!(
            previous_revision(&rows, /* row_index */ 1, /* count */ 1),
            0
        );
        assert_eq!(
            previous_revision(&rows, /* row_index */ 3, /* count */ 5),
            0
        );
    }

    /// A commit of 2 files, a commit without files, and a commit of 1 file, for the tests moving
    /// between the files of several revisions. Each file has enough lines for a row 3 rows below
    /// its name to be inside its hunk.
    fn commits_with_and_without_files() -> [Commit; 3] {
        [
            commit_of(vec![
                file_of_unchanged_lines("src/main.rs", /* len */ 5),
                file_of_unchanged_lines("src/lib.rs", /* len */ 5),
            ]),
            commit_of(Vec::new()),
            commit_of(vec![file_of_unchanged_lines(
                "src/app.rs",
                /* len */ 5,
            )]),
        ]
    }

    #[test]
    fn first_file_name_rows_display_the_file_names() {
        let rows = rows_of(&commits_with_and_without_files(), /* width */ 110);
        let names = first_file_name_rows(&rows)
            .map(|row_index| match &rows[row_index].content {
                Content::Text(line) => text(line),
                content => panic!("{content:?}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(names.len(), 3);
        for (name, path) in names
            .iter()
            .zip(["src/main.rs", "src/lib.rs", "src/app.rs"])
        {
            assert!(name.contains(path), "{name}");
        }
    }

    /// The rows of [`commits_with_and_without_files()`], and the rows where `f` and `F` stop, in
    /// order: the header of the 1st commit, its 2 file names, the header of the 2nd commit, which
    /// has no files, and the header and the file name of the 3rd commit.
    fn rows_and_stops() -> (DisplayedRows, [usize; 6]) {
        let commits = commits_with_and_without_files();
        let rows = rows_of(&commits, /* width */ 110);
        let names = file_name_row_indexes(&rows);
        let headers = header_row_indexes(&commits, /* width */ 110);
        let stops = [
            headers[0], names[0], names[1], headers[1], headers[2], names[2],
        ];
        (rows, stops)
    }

    #[test]
    fn next_file_or_revision_goes_to_the_next_file_name_or_revision_header() {
        let (rows, stops) = rows_and_stops();
        stops.windows(2).for_each(|pair| {
            assert_eq!(
                next_file_or_revision(&rows, pair[0], /* count */ 1),
                pair[1]
            );
        });
        // Inside the hunk of the first file.
        assert_eq!(
            next_file_or_revision(&rows, stops[1] + 3, /* count */ 1),
            stops[2]
        );
    }

    #[test]
    fn next_file_or_revision_repeats_and_stops_on_the_last_stop() {
        let (rows, stops) = rows_and_stops();
        assert_eq!(
            next_file_or_revision(&rows, stops[0], /* count */ 2),
            stops[2]
        );
        assert_eq!(
            next_file_or_revision(&rows, stops[1] + 3, /* count */ 2),
            stops[3]
        );
        for count in [10, usize::MAX] {
            assert_eq!(next_file_or_revision(&rows, stops[0], count), stops[5]);
        }
    }

    #[test]
    fn next_file_or_revision_does_nothing_on_and_below_the_last_stop() {
        let (rows, stops) = rows_and_stops();
        // The name of the last file, a row inside its hunk, and the separator below the last
        // commit.
        for row_index in [stops[5], stops[5] + 3, rows.len() - 1] {
            assert_eq!(
                next_file_or_revision(&rows, row_index, /* count */ 1),
                row_index,
                "{row_index}"
            );
        }
        assert_eq!(
            next_file_or_revision(&rows, stops[5], /* count */ 5),
            stops[5]
        );
    }

    #[test]
    fn previous_file_or_revision_inside_a_file_goes_to_its_name() {
        let (rows, stops) = rows_and_stops();
        for name_row_index in [stops[1], stops[2], stops[5]] {
            assert_eq!(
                previous_file_or_revision(&rows, name_row_index + 3, /* count */ 1),
                name_row_index
            );
        }
    }

    #[test]
    fn previous_file_or_revision_goes_to_the_previous_file_name_or_revision_header() {
        let (rows, stops) = rows_and_stops();
        stops.windows(2).for_each(|pair| {
            assert_eq!(
                previous_file_or_revision(&rows, pair[1], /* count */ 1),
                pair[0]
            );
        });
    }

    #[test]
    fn previous_file_or_revision_repeats_and_stops_on_the_first_stop() {
        let (rows, stops) = rows_and_stops();
        // The first one goes to the name of the file, the next ones to the previous stops.
        assert_eq!(
            previous_file_or_revision(&rows, stops[5] + 3, /* count */ 2),
            stops[4]
        );
        assert_eq!(
            previous_file_or_revision(&rows, stops[5], /* count */ 2),
            stops[3]
        );
        for count in [10, usize::MAX] {
            assert_eq!(
                previous_file_or_revision(&rows, stops[5] + 3, count),
                stops[0]
            );
        }
    }

    #[test]
    fn previous_file_or_revision_does_nothing_on_the_first_stop() {
        let (rows, stops) = rows_and_stops();
        for count in [1, 5] {
            assert_eq!(previous_file_or_revision(&rows, stops[0], count), stops[0]);
        }
    }

    #[test]
    fn next_and_previous_file_or_revision_go_to_the_first_row_of_a_wrapped_file_name() {
        // The name of the file of the 1st commit is displayed on 3 rows.
        let commits = [
            commit_with_a_long_file_name(),
            commit_with_a_short_file_name(),
        ];
        let rows = rows_of(&commits, /* width */ 40);
        let name_rows = file_name_row_indexes(&rows);
        let headers = header_row_indexes(&commits, /* width */ 40);
        assert_eq!(
            next_file_or_revision(&rows, name_rows[0] + 1, /* count */ 1),
            headers[1]
        );
        for row_index in [name_rows[0] + 2, headers[1]] {
            assert_eq!(
                previous_file_or_revision(&rows, row_index, /* count */ 1),
                name_rows[0]
            );
        }
    }

    #[test]
    fn pending_count_status_displays_the_number_of_repetitions() {
        let line = pending_count_status(/* count */ 12, &Theme::monochrome());
        assert_eq!(text(&line), "The next command will be repeated 12 times");
    }

    #[test]
    fn pending_count_status_says_times_even_for_one() {
        let line = pending_count_status(/* count */ 1, &Theme::monochrome());
        assert_eq!(text(&line), "The next command will be repeated 1 times");
    }

    #[test]
    fn pending_count_status_displays_a_huge_number_in_full() {
        let line = pending_count_status(usize::MAX, &Theme::monochrome());
        assert_eq!(
            text(&line),
            format!("The next command will be repeated {} times", usize::MAX)
        );
    }

    #[test]
    fn pending_count_status_is_gray_and_not_bold() {
        for theme in &[Theme::dark(), Theme::light(), Theme::monochrome()] {
            let line = pending_count_status(/* count */ 12, theme);
            assert!(!line.spans.is_empty());
            for span in &line.spans {
                assert_eq!(span.style, theme.status_bar_content, "{}", span.content);
                assert!(!span.style.add_modifier.contains(Modifier::BOLD));
            }
        }
    }

    #[test]
    fn status_bar_displays_the_pending_number_instead_of_the_commit() {
        let expected = " Review  The next command will be repeated 12 times";
        let backend = render_pending(
            &[short_commit()],
            /* width */ 200,
            /* height */ 30,
            viewport_on(/* row_index */ 0),
            /* pending_count */ 12,
            &Theme::monochrome(),
        );
        let status_bar = status_bar_without_percentage(&backend);
        let after = status_bar.strip_prefix(expected).expect(&status_bar);
        assert!(after.chars().all(|c| c == ' '), "{status_bar:?}");
        assert!(!status_bar.contains("commit"), "{status_bar}");
    }

    #[test]
    fn status_bar_displays_the_commit_without_pending_number() {
        let commits = [short_commit()];
        let backend = render(
            &commits,
            /* width */ 200,
            /* height */ 30,
            viewport_on(/* row_index */ 0),
            &Theme::monochrome(),
        );
        let status_bar = status_bar(&backend);
        assert!(
            status_bar.contains(&expected_revision_status(&commits, /* index */ 0)),
            "{status_bar}"
        );
        assert!(!status_bar.contains("repeated"), "{status_bar}");
    }

    #[test]
    fn status_bar_pending_number_is_gray() {
        for (theme, gray, background) in &[
            (Theme::dark(), Color::Indexed(248), Color::Reset),
            (Theme::light(), Color::Indexed(240), Color::Indexed(252)),
        ] {
            let backend = render_pending(
                &[short_commit()],
                /* width */ 200,
                /* height */ 30,
                viewport_on(/* row_index */ 0),
                /* pending_count */ 12,
                theme,
            );
            let content = status_bar_content_cells(&backend);
            let texts: Vec<_> = content.iter().filter(|cell| cell.symbol() != " ").collect();
            assert!(!texts.is_empty());
            for cell in &texts {
                assert_eq!(cell.fg, *gray, "{}", cell.symbol());
                assert_eq!(cell.bg, *background, "{}", cell.symbol());
                assert!(!cell.modifier.contains(Modifier::BOLD), "{}", cell.symbol());
            }
        }
    }

    #[test]
    fn status_bar_pending_number_that_does_not_fit_is_cropped_with_an_ellipsis() {
        let full = " Review  The next command will be repeated 12 times";
        let backend = render_pending(
            &[short_commit()],
            /* width */ 30,
            /* height */ 30,
            viewport_on(/* row_index */ 0),
            /* pending_count */ 12,
            &Theme::monochrome(),
        );
        let content_end = usize::from(30 - STATUS_BAR_PERCENTAGE_COLUMNS_COUNT);
        let expected: String = full.chars().take(content_end - 1).chain(['…']).collect();
        assert_eq!(status_bar_without_percentage(&backend), expected);
    }

    #[test]
    fn percentage_is_the_position_of_the_cursor_row_rounded_down() {
        assert_eq!(
            cursor_percentage(/* cursor_row_index */ 0, /* rows_count */ 3),
            Some(33)
        );
        assert_eq!(
            cursor_percentage(/* cursor_row_index */ 1, /* rows_count */ 3),
            Some(66)
        );
        assert_eq!(
            cursor_percentage(/* cursor_row_index */ 2, /* rows_count */ 3),
            Some(100)
        );
    }

    #[test]
    fn percentage_is_estimated_from_the_lines_until_the_rows_of_all_revisions_are_built() {
        // The cursor is on the second of the 2 lines of the first revision, which is estimated to
        // be 4 lines long: its 3rd estimated line out of 4 + 12.
        let rows = DisplayedRows::new(vec![vec![row_of(0, 0), row_of(0, 1)], Vec::new()]);
        assert_eq!(
            percentage(
                &rows,
                /* cursor_row_index */ 1,
                /* lines_counts */ &[Some(4), Some(12)]
            ),
            Some(Percentage::Estimated(25))
        );
        // The second revision, not loaded, counts as the average of the first one.
        assert_eq!(
            percentage(
                &rows,
                /* cursor_row_index */ 1,
                /* lines_counts */ &[Some(4), None]
            ),
            Some(Percentage::Estimated(50))
        );
    }

    #[test]
    fn percentage_is_exact_on_the_last_row_and_once_the_rows_of_all_revisions_are_built() {
        let rows = DisplayedRows::new(vec![Vec::new(), vec![row_of(1, 0), row_of(1, 1)]]);
        assert_eq!(
            percentage(
                &rows,
                /* cursor_row_index */ 1,
                /* lines_counts */ &[Some(4), Some(12)]
            ),
            Some(Percentage::Exact(100))
        );
        let rows = DisplayedRows::new(vec![vec![row_of(0, 0)], vec![row_of(1, 0), row_of(1, 1)]]);
        assert_eq!(
            percentage(
                &rows,
                /* cursor_row_index */ 0,
                /* lines_counts */ &[Some(4), Some(12)]
            ),
            Some(Percentage::Exact(33))
        );
    }

    #[test]
    fn no_percentage_without_rows() {
        assert_eq!(
            cursor_percentage(/* cursor_row_index */ 0, /* rows_count */ 0),
            None
        );
        let backend = render(
            &[],
            /* width */ 40,
            /* height */ 10,
            Viewport::default(),
            &Theme::monochrome(),
        );
        assert_eq!(status_bar(&backend).trim_end(), " Review");
    }

    /// The status bar `width` columns wide displaying `content` and `percentage`.
    fn render_status_bar(content: &str, percentage: Option<Percentage>, width: u16) -> String {
        let area = Rect::new(/* x */ 0, /* y */ 0, width, /* height */ 1);
        let mut buf = Buffer::empty(area);
        StatusBar {
            mode: Mode::Review,
            spinner: None,
            content: Line::raw(content.to_string()),
            content_cursor: None,
            match_count: None,
            percentage,
            theme: &Theme::monochrome(),
        }
        .render(area, &mut buf);
        buffer_row(&buf, /* y */ 0)
    }

    #[test]
    fn match_count_is_displayed_before_the_percentage() {
        let area = Rect::new(
            /* x */ 0, /* y */ 0, /* width */ 30, /* height */ 1,
        );
        let mut buf = Buffer::empty(area);
        StatusBar {
            mode: Mode::Review,
            spinner: None,
            content: Line::raw("abc"),
            content_cursor: None,
            match_count: Some("2/7…".to_string()),
            percentage: Some(Percentage::Exact(42)),
            theme: &Theme::monochrome(),
        }
        .render(area, &mut buf);
        assert_eq!(
            buffer_row(&buf, /* y */ 0),
            " Review  abc         2/7…  42%"
        );
    }

    #[test]
    fn search_line_is_cropped_on_the_left_to_display_its_cursor() {
        let area = Rect::new(
            /* x */ 0, /* y */ 0, /* width */ 14, /* height */ 1,
        );
        let mut buf = Buffer::empty(area);
        let status_bar = StatusBar {
            mode: Mode::Search,
            spinner: None,
            content: Line::raw("/abcdefgh"),
            // After the last character.
            content_cursor: Some(9),
            match_count: None,
            percentage: None,
            theme: &Theme::monochrome(),
        };
        let cursor = status_bar.cursor_position(area);
        status_bar.render(area, &mut buf);
        assert_eq!(buffer_row(&buf, /* y */ 0), " Search  efgh");
        assert_eq!(cursor, Some(Position::new(/* x */ 13, /* y */ 0)));
    }

    #[test]
    #[expect(clippy::single_range_in_vec_init, reason = "a list of ranges")]
    fn marks_patch_the_style_of_their_part_of_the_line() {
        let line = Line::from(vec![Span::raw(" 1 "), Span::raw("abcdef")]);
        let sources = LineSources { first_span_index: 1, ranges: vec![0..6] };
        let underlined = Style::new().underlined();
        let marked = marked(&line, &sources, &[(2..4, underlined)]);
        let styled: Vec<_> = marked
            .spans
            .iter()
            .map(|span| (span.content.as_ref(), span.style == underlined))
            .collect();
        assert_eq!(
            styled,
            [(" 1 ", false), ("ab", false), ("cd", true), ("ef", false)]
        );
    }

    #[test]
    fn a_mark_patches_the_whole_span_replacing_its_text() {
        // A tab displayed as 4 columns.
        let line = Line::from(vec![Span::raw("a"), Span::raw("→   ")]);
        let sources = LineSources {
            first_span_index: 0,
            ranges: vec![0..1, 1..2],
        };
        let underlined = Style::new().underlined();
        let marked = marked(&line, &sources, &[(1..2, underlined)]);
        let styled: Vec<_> = marked
            .spans
            .iter()
            .map(|span| (span.content.as_ref(), span.style == underlined))
            .collect();
        assert_eq!(styled, [("a", false), ("→   ", true)]);
    }

    #[test]
    fn spinner_replaces_the_space_before_the_mode_name() {
        let area = Rect::new(
            /* x */ 0, /* y */ 0, /* width */ 10, /* height */ 1,
        );
        let mut buf = Buffer::empty(area);
        StatusBar {
            mode: Mode::Review,
            spinner: Some("⠷"),
            content: Line::default(),
            content_cursor: None,
            match_count: None,
            percentage: None,
            theme: &Theme::monochrome(),
        }
        .render(area, &mut buf);
        assert_eq!(buffer_row(&buf, /* y */ 0), "⠷Review");
        assert_eq!(buf[(0, 0)].style(), buf[(1, 0)].style());
    }

    #[test]
    fn percentage_is_right_aligned_on_the_last_4_columns() {
        for (percentage, expected) in [
            (Percentage::Exact(0), "  0%"),
            (Percentage::Exact(42), " 42%"),
            (Percentage::Exact(100), "100%"),
            (Percentage::Estimated(5), " ~5%"),
            (Percentage::Estimated(42), "~42%"),
        ] {
            let status_bar = render_status_bar("", Some(percentage), /* width */ 20);
            assert_eq!(status_bar, format!(" Review{}{expected}", " ".repeat(9)));
        }
    }

    #[test]
    fn status_bar_content_is_cropped_before_a_blank_column_and_the_percentage() {
        // It would fit in the 20 columns left after the mode and the blank column without the
        // percentage.
        let content = "abcdefghijklmnopqr";
        assert_eq!(
            render_status_bar(content, Some(Percentage::Exact(42)), /* width */ 29),
            " Review  abcdefghijklmn…  42%"
        );
    }

    #[test]
    fn percentage_is_hidden_if_it_does_not_fit_after_the_mode_and_a_blank_column() {
        // The narrowest status bar with the percentage, then one column narrower.
        assert_eq!(
            render_status_bar("abc", Some(Percentage::Exact(42)), /* width */ 13),
            " Review   42%"
        );
        assert_eq!(
            render_status_bar("abc", Some(Percentage::Exact(42)), /* width */ 12),
            " Review  abc"
        );
    }

    #[test]
    fn status_bar_ends_with_the_percentage_of_the_cursor_row() {
        let commits = [short_commit()];
        let rows = rows_of(&commits, /* width */ 110);
        let backend = render(
            &commits,
            /* width */ 110,
            /* height */ 30,
            viewport_on(rows.len() - 1),
            &Theme::monochrome(),
        );
        assert!(status_bar(&backend).ends_with(" 100%"));
    }

    #[test]
    fn percentage_is_displayed_while_a_number_is_pending() {
        let commits = [short_commit()];
        let rows = rows_of(&commits, /* width */ 110);
        let backend = render_pending(
            &commits,
            /* width */ 110,
            /* height */ 30,
            viewport_on(rows.len() - 1),
            /* pending_count */ 12,
            &Theme::monochrome(),
        );
        assert!(status_bar(&backend).ends_with(" 100%"));
    }

    #[test]
    fn percentage_is_gray() {
        for (theme, gray, background) in &[
            (Theme::dark(), Color::Indexed(248), Color::Reset),
            (Theme::light(), Color::Indexed(240), Color::Indexed(252)),
        ] {
            let backend = render(
                &[short_commit()],
                /* width */ 110,
                /* height */ 30,
                viewport_on(/* row_index */ 0),
                theme,
            );
            let buffer = backend.buffer();
            let texts: Vec<_> = (110 - 4..110)
                .map(|x| &buffer[(x, 29)])
                .filter(|cell| cell.symbol() != " ")
                .collect();
            assert!(!texts.is_empty());
            for cell in &texts {
                assert_eq!(cell.fg, *gray, "{}", cell.symbol());
                assert_eq!(cell.bg, *background, "{}", cell.symbol());
            }
        }
    }

    #[test]
    fn draw_keeps_a_cursor_inside_the_scrolloff_margin_where_it_is() {
        // The cursor is the 3rd row of the screen, and the 27th one on the second screen.
        for (cursor, top) in [(12, 10), (36, 10)] {
            let viewport = Viewport { cursor, top };
            let (_, drawn) = draw_with(
                &[commit_taller_than_a_screen()],
                /* width */ 110,
                /* height */ 30,
                viewport,
                /* pending_count */ None,
                /* error_modal */ None,
                &Theme::monochrome(),
            );
            assert_eq!(drawn, viewport);
        }
    }

    #[test]
    fn draw_scrolls_to_display_a_cursor_below_the_screen() {
        let commits = [commit_taller_than_a_screen()];
        // The screen is not stopped by the last row.
        assert!(rows_of(&commits, /* width */ 110).len() > 40);
        let viewport = Viewport { cursor: 40, top: 0 };
        let (_, drawn) = draw_with(
            &commits,
            /* width */ 110,
            /* height */ 26,
            viewport,
            /* pending_count */ None,
            /* error_modal */ None,
            &Theme::monochrome(),
        );
        // The rows 16 to 40 are displayed above the status bar.
        assert_eq!(drawn, Viewport { cursor: 40, top: 16 });
    }

    #[test]
    fn draw_scrolls_to_display_a_cursor_above_the_screen() {
        let viewport = Viewport { cursor: 10, top: 20 };
        let (_, drawn) = draw_with(
            &[commit_taller_than_a_screen()],
            /* width */ 110,
            /* height */ 26,
            viewport,
            /* pending_count */ None,
            /* error_modal */ None,
            &Theme::monochrome(),
        );
        assert_eq!(drawn, Viewport { cursor: 10, top: 10 });
    }

    #[test]
    fn draw_does_not_display_empty_space_after_the_last_row() {
        let commits = [commit_taller_than_a_screen()];
        let len = rows_of(&commits, /* width */ 110).len();
        let viewport = Viewport { cursor: len - 1, top: len - 1 };
        let (_, drawn) = draw_with(
            &commits,
            /* width */ 110,
            /* height */ 26,
            viewport,
            /* pending_count */ None,
            /* error_modal */ None,
            &Theme::monochrome(),
        );
        assert_eq!(drawn.top, len - 25);
    }

    #[test]
    fn split_row_is_rendered_at_the_given_left_width() {
        let row = row(Content::Split {
            left: Line::raw("LLLLLLLLLLLLLLL"),
            right: Line::raw("RRRRRRRRRRRRRRR"),
        });
        let area = Rect::new(
            /* x */ 0, /* y */ 0, /* width */ 21, /* height */ 1,
        );
        let mut buf = Buffer::empty(area);
        row.content.render(area, /* left_width */ 6, &mut buf);
        assert_eq!(
            without_left_to_right_marks(&buf),
            Buffer::with_lines(["LLLLLLRRRRRRRRRRRRRRR"])
        );
    }

    #[test]
    fn hunk_halves_are_wrapped_at_the_given_left_width() {
        let dates = DateDisplay::for_snapshots();
        let theme = Theme::monochrome();
        // The left half is 12 columns wide: 6 for the line number column, 5 for the text, and 1
        // for the `↵` marker. The right half is 28 columns wide.
        let rows = Rows::new(
            /* width */ 40,
            /* left_width */ 12,
            &theme,
            &dates,
            &NOT_CANCELLED,
        )
        .hunk_rows(&hunk("aaaa bbbb", "aaaa bbbb"), FinalCr::Hidden)
        .unwrap();
        let texts: Vec<_> = rows.iter().map(text_of_row).collect();
        assert_eq!(
            texts,
            [
                ("│ 1 │-aaaa ↵".to_string(), "│ 1 │+aaaa bbbb".to_string()),
                ("│   │-bbbb".to_string(), "│   │ ".to_string()),
            ]
        );
    }

    #[test]
    fn rows_are_the_same_with_the_pairs_of_a_wrap_at_another_width() {
        let revisions = revisions_of(&fake::all());
        let theme = Theme::monochrome();
        let wrapped = |pairs_cache: &PairsCache, width| {
            rows(
                &revisions,
                pairs_cache,
                width,
                fifty_fifty_left_width(width),
                &theme,
                /* colors */ None,
                &DateDisplay::for_snapshots(),
                &NOT_CANCELLED,
            )
            .unwrap()
        };
        let pairs_cache = PairsCache::new(revisions.len());
        wrapped(&pairs_cache, /* width */ 200);
        assert_eq!(
            wrapped(&pairs_cache, /* width */ 80),
            wrapped(&PairsCache::new(revisions.len()), /* width */ 80)
        );
    }

    #[test]
    fn lines_are_drawn_like_ratatui_draws_them() {
        // Printable ASCII, a combining accent and a prepended concatenation mark (in a grapheme
        // cluster with the character after them), wide characters, an emoji sequence, and a line
        // cropped in the middle of a wide character.
        for text in [
            "let a = b;",
            "e\u{301}tait",
            "ab\u{600}12",
            "a日本b",
            "x👍🏽y",
            "abcdefghi日",
        ] {
            let line = Line::from(vec![
                Span::raw(text),
                Span::styled("z", Style::new().bold()),
            ]);
            let area = Rect::new(0, 0, /* width */ 10, /* height */ 1);
            let mut expected = Buffer::empty(area);
            expected.set_line(0, 0, &line, area.width);
            let mut drawn = Buffer::empty(area);
            set_line(&mut drawn, 0, 0, &line, area.width);
            assert_eq!(drawn, expected, "{text:?}");
        }
    }

    #[test]
    fn rows_error_is_the_one_of_the_first_revision_too_narrow() {
        // Revisions wrapped by several threads: a later one may fail first.
        let revision = |subject| Revision::Index(index(on_main(), subject, ""));
        let revisions: Vec<_> = iter::repeat_n("a", 10)
            .chain(["日"])
            .chain(iter::repeat_n("a", 10))
            .chain(["本"])
            .map(revision)
            .collect();
        let result = rows(
            &revisions,
            &PairsCache::new(revisions.len()),
            /* width */ 1,
            /* left_width */ 1,
            &Theme::monochrome(),
            /* syntax */ None,
            &DateDisplay::for_snapshots(),
            &NOT_CANCELLED,
        );
        assert!(
            matches!(&result, Err(RowsError::TooNarrow(error)) if error.cluster == "日"),
            "{result:?}"
        );
    }

    #[test]
    fn cancelled_rows_are_not_built() {
        let cancellation = AtomicBool::new(true);
        let revisions = [Revision::Commit(fake::scrolloff_rename())];
        let result = rows(
            &revisions,
            &PairsCache::new(revisions.len()),
            /* width */ 110,
            /* left_width */ 55,
            &Theme::monochrome(),
            /* syntax */ None,
            &DateDisplay::for_snapshots(),
            &cancellation,
        );
        assert_eq!(result, Err(RowsError::Cancelled));
    }

    #[test]
    fn split_ratio_is_fifty_fifty_at_startup_with_the_right_half_bigger_if_odd() {
        let ratio = SplitRatio::default();
        assert_eq!(ratio.left_width(/* width */ 110), 55);
        assert_eq!(ratio.left_width(/* width */ 111), 55);
    }

    #[test]
    fn split_ratio_is_kept_when_the_width_changes() {
        let ratio = SplitRatio::new(/* left_width */ 30, /* width */ 100);
        assert_eq!(ratio.left_width(/* width */ 200), 60);
        // Rounded down.
        assert_eq!(ratio.left_width(/* width */ 155), 46);
    }

    #[test]
    fn split_ratio_keeps_each_half_at_least_20_columns_wide() {
        let narrow_left = SplitRatio::new(/* left_width */ 10, /* width */ 100);
        assert_eq!(narrow_left.left_width(/* width */ 100), 20);
        let narrow_right = SplitRatio::new(/* left_width */ 90, /* width */ 100);
        assert_eq!(narrow_right.left_width(/* width */ 100), 80);
    }

    #[test]
    fn split_ratio_is_fifty_fifty_if_the_halves_cannot_be_wide_enough() {
        let ratio = SplitRatio::new(/* left_width */ 10, /* width */ 100);
        assert_eq!(ratio.left_width(/* width */ 39), 19);
    }

    /// A commit of `files`, for the tests of the sticky file name.
    fn commit_of(files: Vec<FileDiff>) -> Commit {
        let mut commit = commit_without_files(/* parents_count */ 1);
        commit.files = files;
        commit
    }

    /// The text file at `path`, modified by a hunk of `len` unchanged lines.
    fn file_of_unchanged_lines(path: &str, len: usize) -> FileDiff {
        FileDiff {
            hunks: vec![unchanged(/* first_line */ 1, len)],
            ..modified(path, Vec::new())
        }
    }

    /// The indexes of the first row of the name of the `file_index`-th file of `rows`, of its
    /// rule, and of its last row.
    fn file_row_indexes(rows: &DisplayedRows, file_index: u32) -> (usize, usize, usize) {
        let is_in_file = |row: &Row| row.file_index == NonMaxU32::new(file_index);
        let name = rows.iter().position(is_in_file).unwrap();
        let rule = name
            + rows
                .range(name..rows.len())
                .position(|row| matches!(row.content, Content::Rule(_)))
                .unwrap();
        let last = rows.len() - 1 - rows.iter().rev().position(is_in_file).unwrap();
        (name, rule, last)
    }

    /// The screen row of the sticky rule of `rows` displayed from the row `top` on a screen
    /// `height` rows tall, if there is a sticky file name.
    fn sticky_rule_row(rows: &DisplayedRows, top: usize, height: usize) -> Option<usize> {
        sticky_header(rows, viewport_on(top), height).map(|header| header.rule_row)
    }

    /// Tall enough for an actual scrolloff of `SCROLLOFF`.
    const STICKY_SCREEN_HEIGHT: usize = 20;

    /// A file name displayed on a single row of a screen 40 columns wide, followed by enough
    /// lines to be scrolled, then by another file.
    fn commit_with_a_short_file_name() -> Commit {
        commit_of(vec![
            file_of_unchanged_lines("src/main.rs", /* len */ 40),
            file_of_unchanged_lines("src/lib.rs", /* len */ 40),
        ])
    }

    /// A file name displayed on 3 rows of a screen 40 columns wide, followed by enough lines to
    /// be scrolled.
    fn commit_with_a_long_file_name() -> Commit {
        commit_of(vec![file_of_unchanged_lines(
            "src/a/folder/whose/path/is/so/long/that/it/is/displayed/on/three/rows/of/the/screen.rs",
            /* len */ 40,
        )])
    }

    #[test]
    fn sticky_file_name_appears_once_the_first_row_of_the_file_name_is_above_the_screen() {
        let rows = rows_of(&[commit_with_a_short_file_name()], /* width */ 40);
        let (name, _, _) = file_row_indexes(&rows, /* file_index */ 0);
        let rule_row = |top| sticky_rule_row(&rows, top, STICKY_SCREEN_HEIGHT);
        assert_eq!(rule_row(name), None);
        assert!(rule_row(name + 1).is_some());
    }

    #[test]
    fn no_sticky_file_name_when_the_first_screen_row_belongs_to_no_file() {
        let rows = rows_of(&[commit_with_a_short_file_name()], /* width */ 40);
        let (_, _, last) = file_row_indexes(&rows, /* file_index */ 0);
        // The header of the commit, and the blank row between the two files.
        for top in [0, last + 1] {
            assert_eq!(
                sticky_rule_row(&rows, top, STICKY_SCREEN_HEIGHT),
                None,
                "{top}"
            );
        }
    }

    #[test]
    fn sticky_rule_is_on_its_row_until_it_reaches_the_second_row() {
        let rows = rows_of(&[commit_with_a_long_file_name()], /* width */ 40);
        let (name, rule, _) = file_row_indexes(&rows, /* file_index */ 0);
        assert_eq!(rule, name + 3);
        let rule_row = |top| sticky_rule_row(&rows, top, STICKY_SCREEN_HEIGHT);
        assert_eq!(rule_row(name + 1), Some(2));
        assert_eq!(rule_row(name + 2), Some(1));
        assert_eq!(rule_row(rule), Some(1));
        assert_eq!(rule_row(rule + 10), Some(1));
    }

    #[test]
    fn sticky_rule_is_pushed_up_by_the_last_row_of_the_file() {
        let rows = rows_of(&[commit_with_a_short_file_name()], /* width */ 40);
        let (_, _, last) = file_row_indexes(&rows, /* file_index */ 0);
        let rule_row = |top| sticky_rule_row(&rows, top, STICKY_SCREEN_HEIGHT);
        assert_eq!(rule_row(last - 2), Some(1));
        // Without file name above it.
        assert_eq!(rule_row(last - 1), Some(0));
        assert_eq!(rule_row(last), None);
    }

    #[test]
    fn sticky_rule_is_pushed_above_the_screen_with_an_actual_scrolloff_smaller_than_2() {
        let rows = rows_of(&[commit_with_a_long_file_name()], /* width */ 40);
        let (name, rule, _) = file_row_indexes(&rows, /* file_index */ 0);
        // An actual scrolloff of 1.
        let rule_row = |top| sticky_rule_row(&rows, top, /* height */ 4);
        assert_eq!(rule_row(name + 1), Some(2));
        assert_eq!(rule_row(name + 2), Some(1));
        assert_eq!(rule_row(rule), Some(0));
        assert_eq!(rule_row(rule + 1), None);
    }

    #[test]
    fn sticky_rule_of_a_file_without_hunks_stays_on_its_row() {
        let binary = FileDiff {
            content: FileContentType::Binary,
            hunks: Vec::new(),
            ..modified("image.png", Vec::new())
        };
        let commit = commit_of(vec![
            binary,
            file_of_unchanged_lines("src/main.rs", /* len */ 40),
        ]);
        let rows = rows_of(&[commit], /* width */ 40);
        let (_, rule, _) = file_row_indexes(&rows, /* file_index */ 0);
        assert_eq!(sticky_rule_row(&rows, rule, STICKY_SCREEN_HEIGHT), Some(0));
    }

    /// The text of each of `candidates`.
    fn candidate_texts(candidates: &[Vec<Part>]) -> Vec<String> {
        candidates
            .iter()
            .map(|parts| parts.iter().map(|part| part.text.as_str()).collect())
            .collect()
    }

    #[test]
    fn file_name_is_shortened_by_its_label_then_its_suffix_then_its_old_path_then_its_path() {
        let file = FileDiff {
            path: "c/d.rs".into(),
            change: FileChange::Renamed { from: "a/b.rs".into() },
            content: FileContentType::InvalidUtf8,
            hunks: Vec::new(),
            texts: Texts::default(),
        };
        let candidates = file_name_candidates(&file, &Theme::monochrome());
        assert_eq!(
            candidate_texts(&candidates),
            [
                "renamed: a/b.rs ⟶ c/d.rs (invalid utf-8 content)",
                "a/b.rs ⟶ c/d.rs (invalid utf-8 content)",
                "a/b.rs ⟶ c/d.rs (invalid utf-8)",
                "a/b.rs ⟶ c/d.rs (invalid)",
                "a/b.rs ⟶ c/d.rs",
                "b.rs ⟶ c/d.rs",
                "b.… ⟶ c/d.rs",
                "b… ⟶ c/d.rs",
                "… ⟶ c/d.rs",
                "c/d.rs",
                "d.rs",
                "d.…",
                "d…",
                "…",
            ]
        );
    }

    #[test]
    fn path_is_shortened_one_column_at_a_time() {
        // A folder, a stem longer than `MIN_KEPT_FILE_NAME_GRAPHEMES_COUNT` and an extension of
        // more than 1 character, so that each step shortens something.
        assert_eq!(
            shortened_paths("docs/long_filename.html"),
            [
                // The folders.
                "do…/long_filename.html",
                "d…/long_filename.html",
                "…/long_filename.html",
                // The stem, down to 8 graphemes.
                "…/long_filena….html",
                "…/long_filen….html",
                "…/long_file….html",
                "…/long_fil….html",
                // The extension, keeping its dot.
                "…/long_fil….ht…",
                "…/long_fil….h…",
                // The file name, down to 8 graphemes.
                "…/long_filen…",
                "…/long_file…",
                "…/long_fil…",
                // Without the folders.
                "long_file…",
                "long_fil…",
                "long_fi…",
                "long_f…",
                "long_…",
                "long…",
                "lon…",
                "lo…",
                "l…",
                "…",
            ]
        );
    }

    #[test]
    fn extension_is_the_last_part_of_the_name_and_the_short_parts_before_it() {
        let extension = |name| extension_dot_index(name).map(|index| &name[index..]);
        assert_eq!(extension("archive.tar.gz"), Some(".tar.gz"));
        assert_eq!(extension("view.spec.ts"), Some(".spec.ts"));
        // Parts of 1 to 4 ASCII alphanumerics starting with a letter.
        assert_eq!(extension("meeting.2_notes.md"), Some(".md"));
        assert_eq!(extension("a.release.md"), Some(".md"));
        // Not a leading dot.
        assert_eq!(extension(".vimrc"), None);
        assert_eq!(extension("Makefile"), None);
    }

    /// The screen displaying the rows of `commits` from `viewport.top` on a screen `width` ×
    /// `height` with `theme`, without the status bar.
    fn render_rows(
        commits: &[Commit],
        width: u16,
        height: u16,
        viewport: Viewport,
        theme: &Theme,
    ) -> Buffer {
        render_rows_with(
            &revisions_of(commits),
            &rows_of(commits, width),
            Rect::new(/* x */ 0, /* y */ 0, width, height),
            viewport,
            theme,
            &mut StickyFileNameCache::default(),
        )
    }

    /// The screen displaying `rows` (of `revisions`) from `viewport.top` in `area` with `theme`
    /// and `sticky_file_name_cache`, without the status bar.
    fn render_rows_with(
        revisions: &[Revision],
        rows: &DisplayedRows,
        area: Rect,
        viewport: Viewport,
        theme: &Theme,
        sticky_file_name_cache: &mut StickyFileNameCache,
    ) -> Buffer {
        let mut buf = Buffer::empty(area);
        RowsView {
            rows,
            revisions: &Revisions::from(revisions.to_vec()),
            viewport,
            left_width: fifty_fifty_left_width(area.width),
            theme,
            sticky_file_name_cache,
            search_marks: &SearchMarks::new(),
        }
        .render(area, &mut buf);
        without_left_to_right_marks(&buf)
    }

    #[test]
    fn sticky_file_names_drawn_again_are_drawn_like_new_ones() {
        let commits = fake::all();
        let revisions = revisions_of(&commits);
        let area = Rect::new(
            /* x */ 0, /* y */ 0, /* width */ 110, /* height */ 10,
        );
        let rows = rows_of(&commits, area.width);
        let theme = Theme::monochrome();
        let mut sticky_file_name_cache = StickyFileNameCache::default();
        // The cache only depends on the sticky header: the top rows where it changes fill the
        // cache, and the rows after them reuse it. The others reuse it like the latter.
        let headers: Vec<_> = (0..rows.len())
            .map(|top| sticky_header(&rows, viewport_on(top), usize::from(area.height)))
            .collect();
        let tops = (0..rows.len()).filter(|&top| {
            let changed = |top: usize| top == 0 || headers[top] != headers[top - 1];
            changed(top) || changed(top.saturating_sub(1))
        });
        for top in tops {
            let viewport = Viewport { top, cursor: top };
            let render = |cache: &mut StickyFileNameCache| {
                render_rows_with(&revisions, &rows, area, viewport, &theme, cache)
            };
            assert_eq!(
                render(&mut sticky_file_name_cache),
                render(&mut StickyFileNameCache::default()),
                "top row {top}"
            );
        }
    }

    /// The text of the row `y` of `buf`, without its trailing spaces.
    fn buffer_row(buf: &Buffer, y: u16) -> String {
        let row: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
        row.trim_end().to_string()
    }

    #[test]
    fn sticky_file_name_and_its_rule_are_drawn_over_the_top_rows() {
        let commits = [commit_with_a_short_file_name()];
        let rows = rows_of(&commits, /* width */ 40);
        let (_, rule, _) = file_row_indexes(&rows, /* file_index */ 0);
        let top = rule + 5;
        let buf = render_rows(
            &commits,
            /* width */ 40,
            /* height */ 20,
            viewport_on(top),
            &Theme::monochrome(),
        );
        assert_eq!(buffer_row(&buf, 0), "src/main.rs");
        assert_eq!(buffer_row(&buf, 1), "─".repeat(40));
        let (left, right) = text_of_row(&rows[top + 2]);
        let left_width = usize::from(fifty_fifty_left_width(/* width */ 40));
        assert_eq!(
            buffer_row(&buf, 2),
            format!("{left:left_width$}{right}").trim_end()
        );
    }

    #[test]
    fn sticky_file_name_is_shortened_to_the_rows_above_its_rule() {
        let commits = [commit_with_a_long_file_name()];
        let rows = rows_of(&commits, /* width */ 40);
        let (name, _, _) = file_row_indexes(&rows, /* file_index */ 0);
        let buf = render_rows(
            &commits,
            /* width */ 40,
            /* height */ 20,
            viewport_on(name + 2),
            &Theme::monochrome(),
        );
        // The end of the folders is replaced, so that the name fits the 40 columns of its row.
        assert_eq!(
            buffer_row(&buf, 0),
            "src/a/folder/whose/path/is/so…/screen.rs"
        );
        assert_eq!(buffer_row(&buf, 1), "─".repeat(40));
    }

    #[test]
    fn rows_above_a_shortened_file_name_are_blank() {
        // `removed: abcdefgh` is displayed on 3 rows, `abcdefgh` on 1.
        let file = FileDiff {
            change: FileChange::Deleted,
            ..file_of_unchanged_lines("abcdefgh", /* len */ 40)
        };
        let commits = [commit_of(vec![file])];
        let rows = rows_of(&commits, /* width */ 8);
        let (name, rule, _) = file_row_indexes(&rows, /* file_index */ 0);
        assert_eq!(rule, name + 3);
        let buf = render_rows(
            &commits,
            /* width */ 8,
            /* height */ 20,
            viewport_on(name + 1),
            &Theme::monochrome(),
        );
        assert_eq!(buffer_row(&buf, 0), "");
        assert_eq!(buffer_row(&buf, 1), "abcdefgh");
        assert_eq!(buffer_row(&buf, 2), "─".repeat(8));
    }

    #[test]
    fn cursor_row_is_highlighted_over_the_sticky_file_name() {
        let commits = [commit_with_a_long_file_name()];
        let rows = rows_of(&commits, /* width */ 40);
        let (name, _, _) = file_row_indexes(&rows, /* file_index */ 0);
        let viewport = Viewport { cursor: name + 2, top: name + 1 };
        for theme in &themes() {
            let buf = render_rows(
                &commits, /* width */ 40, /* height */ 20, viewport, theme,
            );
            // The second row of the file name, shortened to 2 rows.
            assert_ne!(buffer_row(&buf, 1), "");
            let cursor = theme.cursor.bg.unwrap();
            assert!((0..40).all(|x| buf[(x, 1)].bg == cursor));
            assert!((0..40).all(|x| buf[(x, 0)].bg != cursor));
        }
    }

    /// Long enough to be a block of moved lines alone.
    const MOVED_LINE: &str = "let configuration = Configuration::read_from_the_disk();";

    /// A commit of `files` (path and lines), each modified by a single hunk.
    fn commit_of_files(files: &[(&str, &[(LineKind, &str)])]) -> Commit {
        commit_of(
            files
                .iter()
                .map(|(path, lines)| {
                    modified(
                        path,
                        lines.iter().map(|(kind, text)| line(*kind, text)).collect(),
                    )
                })
                .collect(),
        )
    }

    /// The split rows of the hunks of `commits`, displayed with `theme` on a screen wide enough for
    /// their lines not to be wrapped.
    fn hunk_halves(commits: &[Commit], theme: &Theme) -> Vec<(Line<'static>, Line<'static>)> {
        fifty_fifty_rows(&revisions_of(commits), /* width */ 200, theme)
            .unwrap()
            .iter()
            .filter_map(|row| match &row.content {
                Content::Split { left, right } => Some((left.clone(), right.clone())),
                _ => None,
            })
            .collect()
    }

    /// The text of `line` after its line number column and its marker, without the spaces ending
    /// it.
    fn text_after_number(line: &Line) -> String {
        let after_border = text(line).split_once(" │").unwrap().1.to_string();
        after_border
            .chars()
            .skip(1)
            .collect::<String>()
            .trim_end()
            .to_string()
    }

    /// The content of the line number column of `line`, without its spaces.
    fn number_of(line: &Line) -> String {
        text(line)
            .trim_start_matches("│ ")
            .split(" │")
            .next()
            .unwrap()
            .trim()
            .to_string()
    }

    /// The index of the row whose left half displays `text`.
    fn left_row_index(halves: &[(Line, Line)], text: &str) -> usize {
        halves
            .iter()
            .position(|(left, _)| text_after_number(left) == text)
            .unwrap()
    }

    /// The texts of the `ranges` of `line`.
    fn range_texts<'a>(line: &'a str, ranges: &[Range<usize>]) -> Vec<&'a str> {
        ranges.iter().map(|range| &line[range.clone()]).collect()
    }

    /// The texts of the emphasized byte ranges of each line of a hunk made of `lines`.
    fn emphasized_texts<'a>(lines: &[(LineKind, &'a str)]) -> Vec<Vec<&'a str>> {
        let hunk = Hunk {
            before_first_line: 1,
            after_first_line: 1,
            lines: lines.iter().map(|(kind, text)| line(*kind, text)).collect(),
        };
        let pairs = pairing::pairs(&hunk, MAX_PAIRING_DISTANCE, TAB_WIDTH);
        hunk_emphasis(&hunk, &pairs)
            .iter()
            .zip(lines)
            .map(|(ranges, (_, text))| range_texts(text, ranges))
            .collect()
    }

    #[test]
    fn removed_and_added_lines_displayed_side_by_side_emphasize_their_changed_words() {
        let texts = emphasized_texts(&[
            (LineKind::Removed, "let total = a + b;"),
            (LineKind::Added, "let total = a + c;"),
        ]);
        assert_eq!(texts, [vec!["b"], vec!["c"]]);
    }

    #[test]
    fn removed_and_added_lines_displayed_alone_emphasize_all_but_their_indentation() {
        // Lines with nothing in common, so that they are not paired, the added one with trailing
        // spaces.
        let texts = emphasized_texts(&[
            (LineKind::Removed, "    fn a() {}"),
            (LineKind::Added, "\tlet x = 1;  "),
        ]);
        assert_eq!(texts, [vec!["fn a() {}"], vec!["let x = 1;  "]]);
    }

    #[test]
    fn whitespace_only_line_displayed_alone_is_emphasized_whole() {
        let texts = emphasized_texts(&[(LineKind::Added, "    ")]);
        assert_eq!(texts, [vec!["    "]]);
    }

    #[test]
    fn unchanged_lines_are_not_emphasized() {
        let texts = emphasized_texts(&[(LineKind::Unchanged, "a b")]);
        assert_eq!(texts, [Vec::<&str>::new()]);
    }

    /// The moved lines of the first hunk of the file `file_index` of `commit`, laid out in
    /// `layout`.
    fn hunk_moves<'a>(
        commit: &'a Commit,
        layout: &'a RevisionLayout,
        revision_moves: &'a RevisionMoves,
        file_index: usize,
    ) -> HunkMoves<'a> {
        HunkMoves {
            moves: &revision_moves.moves,
            emphasis: &revision_moves.emphasis,
            line_numbers: &layout.line_numbers,
            colors: &[],
            files: &commit.files,
            file_index,
            hunk_index: 0,
        }
    }

    #[test]
    fn moved_line_emphasizes_its_words_that_differ_from_at_least_one_of_its_matches() {
        // Below an identical line, so that the lines are matched across files.
        let first_copy = MOVED_LINE.replace("let configuration", "let settings");
        let second_copy = MOVED_LINE.replace("read_from_the_disk", "read_from_the_network");
        let commit = commit_of_files(&[
            (
                "a.rs",
                &[
                    (LineKind::Removed, "fn main() {"),
                    (LineKind::Removed, MOVED_LINE),
                ],
            ),
            (
                "b.rs",
                &[
                    (LineKind::Added, "fn main() {"),
                    (LineKind::Added, &first_copy),
                ],
            ),
            (
                "c.rs",
                &[
                    (LineKind::Added, "fn main() {"),
                    (LineKind::Added, &second_copy),
                ],
            ),
        ]);
        let layout = RevisionLayout::new(&commit.files);
        let revision_moves = layout.moves(&commit.files, /* ignored_lens */ None);
        let moves = hunk_moves(&commit, &layout, &revision_moves, /* file_index */ 0);
        assert_eq!(moves.matches(/* line_index */ 1).unwrap().len(), 2);
        let emphasized = moves.emphasis(/* line_index */ 1);
        assert_eq!(
            range_texts(MOVED_LINE, emphasized),
            ["configuration", "read_from_the_disk"]
        );
    }

    #[test]
    fn changed_words_of_the_moved_lines_and_of_their_copies_are_emphasized() {
        // Below an identical line, so that the lines are matched across files.
        let edited = MOVED_LINE.replace("let configuration", "let settings");
        let commit = commit_of_files(&[
            (
                "a.rs",
                &[
                    (LineKind::Removed, "fn main() {"),
                    (LineKind::Removed, MOVED_LINE),
                ],
            ),
            (
                "b.rs",
                &[(LineKind::Added, "fn main() {"), (LineKind::Added, &edited)],
            ),
        ]);
        for theme in [Theme::dark(), Theme::light(), Theme::monochrome()] {
            let halves = hunk_halves(std::slice::from_ref(&commit), &theme);
            let (moved, copy) = &halves[left_row_index(&halves, MOVED_LINE)];
            let moved_style = theme.moved_out_of_hunk.line;
            assert_eq!(style_in(moved, "let "), moved_style);
            assert_eq!(
                style_in(moved, "configuration"),
                moved_style.patch(theme.moved_word)
            );
            assert_eq!(style_in(copy, "let "), theme.right_copy.line);
            assert_eq!(
                style_in(copy, "settings"),
                theme.right_copy.line.patch(theme.moved_word)
            );
        }
    }

    #[test]
    fn copy_emphasizes_its_words_that_differ_from_the_moved_line() {
        // Below an identical line, so that the lines are matched across files.
        let edited = MOVED_LINE.replace("let configuration", "let settings");
        let copy = format!("    {edited}");
        let commit = commit_of_files(&[
            (
                "a.rs",
                &[
                    (LineKind::Removed, "fn main() {"),
                    (LineKind::Removed, MOVED_LINE),
                ],
            ),
            (
                "b.rs",
                &[(LineKind::Added, "fn main() {"), (LineKind::Added, &copy)],
            ),
        ]);
        let layout = RevisionLayout::new(&commit.files);
        let revision_moves = layout.moves(&commit.files, /* ignored_lens */ None);
        let moves = hunk_moves(&commit, &layout, &revision_moves, /* file_index */ 0);
        let found = moves.matches(/* line_index */ 1).unwrap();
        let emphasized = moves.copy_emphasis(/* line_index */ 1, found[0]);
        assert_eq!(range_texts(&copy, emphasized), ["    ", "settings"]);
    }

    /// The line number column and the text of each right half of `halves`.
    fn right_numbers_and_texts(halves: &[(Line, Line)]) -> Vec<(String, String)> {
        halves
            .iter()
            .map(|(_, right)| (number_of(right), text_after_number(right)))
            .collect()
    }

    /// A line number column and a text, as compared to the ones of a half.
    fn number_and_text(number: &str, text: &str) -> (String, String) {
        (number.to_string(), text.to_string())
    }

    /// The syntax colors of the tests: a line whose first 3 bytes have `color`.
    fn first_word_colored(color: Color) -> Vec<(Range<usize>, Color)> {
        vec![(0..3, color)]
    }

    /// The syntax of a single revision whose files have the syntax colors `files_colors`, and no
    /// ignored start of line.
    fn syntax_with_colors(files_colors: Vec<FileColors>) -> RevisionsSyntax {
        let syntax = RevisionsSyntax::new(1);
        syntax.set(
            0,
            Arc::new(RevisionSyntax {
                colors: files_colors,
                ignored_lens: Some(Arc::default()),
                ..RevisionSyntax::default()
            }),
        );
        syntax
    }

    /// The split rows of the hunks of `commit`, with its `syntax` and `theme`, on a screen `width`
    /// columns wide.
    fn colored_hunk_rows(
        commit: &Commit,
        syntax: &RevisionsSyntax,
        width: u16,
        theme: &Theme,
    ) -> Vec<Row> {
        let revisions = revisions_of(std::slice::from_ref(commit));
        rows(
            &revisions,
            &PairsCache::new(revisions.len()),
            width,
            fifty_fifty_left_width(width),
            theme,
            Some(syntax),
            &DateDisplay::for_snapshots(),
            &NOT_CANCELLED,
        )
        .unwrap()
        .iter()
        .filter(|row| matches!(row.content, Content::Split { .. }))
        .cloned()
        .collect()
    }

    /// A commit modifying a single file: an unchanged line, then a removed line paired with an
    /// added one, each starting with a 3-letter word.
    fn commit_of_a_modified_line() -> Commit {
        commit_of_files(&[(
            "a.rs",
            &[
                (LineKind::Unchanged, "let a = 1;"),
                (LineKind::Removed, "let b = 2;"),
                (LineKind::Added, "let c = 3;"),
            ],
        )])
    }

    /// The syntax colors of [`commit_of_a_modified_line()`]: the first word of its unchanged line
    /// is blue, of its removed line magenta, of its added line yellow.
    fn colors_of_a_modified_line() -> RevisionsSyntax {
        syntax_with_colors(vec![FileColors {
            before: vec![
                first_word_colored(Color::Blue),
                first_word_colored(Color::Magenta),
            ],
            after: vec![
                first_word_colored(Color::Blue),
                first_word_colored(Color::Yellow),
            ],
        }])
    }

    #[test]
    fn lines_of_the_hunks_have_the_syntax_foreground_of_their_version() {
        let commit = commit_of_a_modified_line();
        for theme in &themes() {
            let rows = colored_hunk_rows(
                &commit,
                &colors_of_a_modified_line(),
                /* width */ 200,
                theme,
            );
            let halves: Vec<_> = rows
                .iter()
                .map(|row| match &row.content {
                    Content::Split { left, right } => {
                        (style_in(left, "let"), style_in(right, "let"))
                    }
                    _ => unreachable!(),
                })
                .collect();
            let [(unchanged_left, unchanged_right), (removed, added)] = halves[..] else {
                panic!("{halves:?}");
            };
            assert_eq!(unchanged_left.fg, Some(Color::Blue));
            assert_eq!(unchanged_right.fg, Some(Color::Blue));
            assert_eq!(removed.fg, Some(Color::Magenta));
            assert_eq!(added.fg, Some(Color::Yellow));
            // Only the foreground changes.
            assert_eq!(removed.bg, theme.removed_line.bg);
            assert_eq!(added.bg, theme.added_line.bg);
        }
    }

    #[test]
    fn cursor_row_keeps_the_syntax_foreground() {
        let commit = commit_of_a_modified_line();
        for theme in &themes() {
            // Each half is 20 columns wide, its text starting after 6 columns.
            let rows = colored_hunk_rows(
                &commit,
                &colors_of_a_modified_line(),
                /* width */ 40,
                theme,
            );
            let buf = render_cursor_on_the_first_of(&rows[1..], /* width */ 40, theme);
            assert!((6..9).all(|x| buf[(x, 0)].fg == Color::Magenta));
            assert!((26..29).all(|x| buf[(x, 0)].fg == Color::Yellow));
        }
    }

    #[test]
    fn emphasized_words_keep_their_syntax_foreground() {
        let background = Style::new().bg(Color::Red);
        let emphasis = Style::new().bg(Color::LightRed).bold();
        let parts = emphasized_parts(
            "ab cd",
            std::slice::from_ref(&(3..5)),
            &[(3..5, Color::Blue)],
            background,
            emphasis,
        );
        let emphasized = parts.iter().find(|part| part.text == "cd").unwrap();
        assert_eq!(emphasized.style, background.patch(emphasis).fg(Color::Blue));
    }

    #[test]
    fn replacements_of_invisible_characters_have_no_syntax_foreground() {
        let background = Style::new().bg(Color::Red);
        let emphasis = Style::new().bg(Color::LightRed).bold();
        let parts = emphasized_parts(
            "a\tb",
            std::slice::from_ref(&(0..3)),
            &[(0..3, Color::Blue)],
            background,
            emphasis,
        );
        assert!(
            parts
                .iter()
                .all(|part| part.replacements == Style::new().bg(Color::LightRed))
        );
    }

    #[test]
    fn copy_of_a_moved_line_has_the_syntax_colors_of_its_match() {
        let commit = commit_of_files(&[
            ("a.rs", &[(LineKind::Removed, MOVED_LINE)]),
            ("b.rs", &[(LineKind::Added, MOVED_LINE)]),
        ]);
        let colors = syntax_with_colors(vec![
            FileColors {
                before: vec![first_word_colored(Color::Blue)],
                after: Vec::new(),
            },
            FileColors {
                before: Vec::new(),
                after: vec![first_word_colored(Color::Yellow)],
            },
        ]);
        for theme in &themes() {
            let halves: Vec<_> = colored_hunk_rows(&commit, &colors, /* width */ 200, theme)
                .into_iter()
                .filter_map(|row| match row.content {
                    Content::Split { left, right } => Some((left, right)),
                    _ => None,
                })
                .collect();
            let [_, (removed, removed_copy), _, (added_copy, added)] = &halves[..] else {
                panic!("{halves:?}");
            };
            assert_eq!(style_in(removed, "let").fg, Some(Color::Blue));
            assert_eq!(style_in(removed_copy, "let").fg, Some(Color::Yellow));
            assert_eq!(style_in(added, "let").fg, Some(Color::Yellow));
            assert_eq!(style_in(added_copy, "let").fg, Some(Color::Blue));
        }
    }

    #[test]
    fn revision_rows_replaced_with_its_colors_are_like_all_the_rows_built_with_them() {
        // Several revisions, so that the rewrapped one has neighbors, or is the last one.
        let commits = [
            commit_of_a_modified_line(),
            commit_of_a_modified_line(),
            commit_of_a_modified_line(),
        ];
        let revisions = revisions_of(&commits);
        let pairs_cache = PairsCache::new(revisions.len());
        let theme = Theme::dark();
        let dates = DateDisplay::for_snapshots();
        let all_rows = |syntax: Option<&RevisionsSyntax>| {
            rows(
                &revisions,
                &pairs_cache,
                /* width */ 80,
                fifty_fifty_left_width(80),
                &theme,
                syntax,
                &dates,
                &NOT_CANCELLED,
            )
            .unwrap()
        };
        for revision_index in [1, 2] {
            let colors = RevisionsSyntax::new(revisions.len());
            colors.set(
                revision_index,
                Arc::new(RevisionSyntax {
                    colors: vec![FileColors {
                        before: vec![first_word_colored(Color::Blue); 2],
                        after: vec![first_word_colored(Color::Yellow); 2],
                    }],
                    ignored_lens: Some(Arc::default()),
                    ..RevisionSyntax::default()
                }),
            );
            let mut rows = all_rows(None);
            // The colors change the rows.
            assert_ne!(rows, all_rows(Some(&colors)));
            let (revision_rows, _) = super::revision_rows(
                &revisions[revision_index],
                revision_index,
                &folding::default_folding(revision_index, revisions.len()),
                &pairs_cache,
                /* width */ 80,
                fifty_fifty_left_width(80),
                &theme,
                Some(&colors),
                &dates,
                &NOT_CANCELLED,
            )
            .unwrap();
            rows.replace_revision_rows(revision_index, revision_rows);
            assert_eq!(rows, all_rows(Some(&colors)), "{revision_index}");
        }
    }

    #[test]
    fn moved_lines_have_the_moved_colors_and_a_copy_of_their_match_below_its_path() {
        let commit = commit_of_files(&[
            ("a.rs", &[(LineKind::Removed, MOVED_LINE)]),
            ("b.rs", &[(LineKind::Added, MOVED_LINE)]),
        ]);
        for theme in &themes() {
            let halves = hunk_halves(std::slice::from_ref(&commit), theme);
            let [
                (_, removed_path),
                (removed, removed_copy),
                (added_path, _),
                (added_copy, added),
            ] = &halves[..]
            else {
                panic!("{halves:?}");
            };
            assert_eq!(
                style_in(removed, MOVED_LINE).bg,
                theme.moved_out_of_hunk.line.bg
            );
            assert_eq!(
                style_in(added, MOVED_LINE).bg,
                theme.moved_into_hunk.line.bg
            );
            assert_eq!(style_in(removed, "1"), theme.moved_out_of_hunk.number);
            assert_eq!(text_after_number(removed_path), "b.rs");
            assert_eq!(text_after_number(added_path), "a.rs");
            // Identical lines still display a copy.
            for copy in [removed_copy, added_copy] {
                assert_eq!(number_of(copy), "1");
                assert_eq!(text_after_number(copy), MOVED_LINE);
            }
        }
    }

    #[test]
    fn other_half_of_a_modified_moved_line_displays_a_copy_of_its_match() {
        // Below an identical line, so that it is matched across files.
        let edited = MOVED_LINE.replace("let configuration", "let settings");
        let commit = commit_of_files(&[
            (
                "a.rs",
                &[
                    (LineKind::Removed, "fn main() {"),
                    (LineKind::Removed, MOVED_LINE),
                ],
            ),
            (
                "b.rs",
                &[(LineKind::Added, "fn main() {"), (LineKind::Added, &edited)],
            ),
        ]);
        for theme in &themes() {
            let halves = hunk_halves(std::slice::from_ref(&commit), theme);
            let (_, copy) = &halves[left_row_index(&halves, MOVED_LINE)];
            assert_eq!(number_of(copy), "2");
            assert_eq!(text_after_number(copy), edited);
            assert_eq!(style_in(copy, "let "), theme.right_copy.line);
            let copy_index = halves
                .iter()
                .position(|(_, right)| text_after_number(right) == edited)
                .unwrap();
            assert_eq!(text_after_number(&halves[copy_index].0), MOVED_LINE);
        }
    }

    #[test]
    fn copies_of_a_duplicated_line_are_on_their_own_rows_below_their_paths() {
        let (http, grpc) = (
            MOVED_LINE.replace("disk()", "disk(http)"),
            MOVED_LINE.replace("disk()", "disk(grpc)"),
        );
        let commit = commit_of_files(&[
            (
                "a.rs",
                &[
                    (LineKind::Removed, "fn main() {"),
                    (LineKind::Removed, MOVED_LINE),
                ],
            ),
            (
                "b.rs",
                &[(LineKind::Added, "fn main() {"), (LineKind::Added, &http)],
            ),
            (
                "c.rs",
                &[(LineKind::Added, "fn main() {"), (LineKind::Added, &grpc)],
            ),
        ]);
        let halves = hunk_halves(std::slice::from_ref(&commit), &Theme::monochrome());
        let moved = left_row_index(&halves, MOVED_LINE);
        assert_eq!(
            right_numbers_and_texts(&halves[moved - 1..=moved + 2]),
            [
                number_and_text("", "b.rs"),
                number_and_text("2", &http),
                number_and_text("", "c.rs"),
                number_and_text("2", &grpc),
            ]
        );
    }

    #[test]
    fn identical_copies_are_merged_into_one_row() {
        let edited = MOVED_LINE.replace("let configuration", "let settings");
        let commit = commit_of_files(&[
            (
                "a.rs",
                &[
                    (LineKind::Removed, "fn main() {"),
                    (LineKind::Removed, MOVED_LINE),
                ],
            ),
            (
                "b.rs",
                &[(LineKind::Added, "fn main() {"), (LineKind::Added, &edited)],
            ),
            (
                "c.rs",
                &[(LineKind::Added, "fn main() {"), (LineKind::Added, &edited)],
            ),
        ]);
        let halves = hunk_halves(std::slice::from_ref(&commit), &Theme::monochrome());
        let moved = left_row_index(&halves, MOVED_LINE);
        // The merged copy of `edited` continues the merged copy of `fn main() {` (no path row).
        assert_eq!(
            right_numbers_and_texts(&halves[moved - 2..=moved]),
            [
                number_and_text("", "b.rs: 1-2 / c.rs: 1-2"),
                number_and_text("1", "fn main() {"),
                number_and_text("2", &edited),
            ]
        );
        assert_ne!(text_after_number(&halves[moved + 1].1), edited);
    }

    #[test]
    fn copies_from_another_hunk_of_the_file_are_below_this_file() {
        let mut file = modified("a.rs", vec![line(LineKind::Removed, MOVED_LINE)]);
        file.hunks.push(Hunk {
            before_first_line: 21,
            after_first_line: 20,
            lines: vec![line(LineKind::Added, MOVED_LINE)],
        });
        let halves = hunk_halves(&[commit_of(vec![file])], &Theme::monochrome());
        let moved = left_row_index(&halves, MOVED_LINE);
        assert_eq!(
            right_numbers_and_texts(&halves[moved - 1..=moved]),
            [
                number_and_text("", "(this file)"),
                number_and_text("20", MOVED_LINE),
            ]
        );
    }

    #[test]
    fn identical_copies_of_a_file_display_their_numbers() {
        let commit = commit_of_files(&[
            ("a.rs", &[(LineKind::Removed, MOVED_LINE)]),
            (
                "b.rs",
                &[
                    (LineKind::Added, MOVED_LINE),
                    (LineKind::Unchanged, ""),
                    (LineKind::Added, MOVED_LINE),
                ],
            ),
        ]);
        let halves = hunk_halves(std::slice::from_ref(&commit), &Theme::monochrome());
        let moved = left_row_index(&halves, MOVED_LINE);
        assert_eq!(
            right_numbers_and_texts(&halves[moved - 1..=moved]),
            [
                number_and_text("", "b.rs: 1, 3"),
                number_and_text("1", MOVED_LINE),
            ]
        );
    }

    #[test]
    fn identical_copies_of_a_file_are_counted_if_their_numbers_do_not_fit() {
        // Short enough to fit in the narrow right half, long enough to be moved.
        const SHORT_LINE: &str = "read_configuration_file();";
        // 8 copies: `b.rs: 1, 3, 5, 7, 9, 11, 13, 15` doesn't fit, `b.rs (8 copies)` does.
        let copies: Vec<_> = (0..8)
            .flat_map(|_| [(LineKind::Added, SHORT_LINE), (LineKind::Unchanged, "")])
            .collect();
        let commit = commit_of_files(&[
            ("a.rs", &[(LineKind::Removed, SHORT_LINE)]),
            ("b.rs", &copies),
        ]);
        let theme = Theme::monochrome();
        let halves: Vec<_> =
            fifty_fifty_rows(&revisions_of(&[commit]), /* width */ 70, &theme)
                .unwrap()
                .iter()
                .filter_map(|row| match &row.content {
                    Content::Split { left, right } => Some((left.clone(), right.clone())),
                    _ => None,
                })
                .collect();
        let moved = left_row_index(&halves, SHORT_LINE);
        assert_eq!(
            right_numbers_and_texts(&halves[moved - 1..=moved]),
            [
                number_and_text("", "b.rs (8 copies)"),
                number_and_text("1", SHORT_LINE),
            ]
        );
    }

    #[test]
    fn merged_copy_displays_the_number_continuing_the_row_above() {
        const FIRST_LINE: &str = "terminal.enter_the_alternate_screen();";
        // `FIRST_LINE` is copied to `c.rs` only, at line 8, and `MOVED_LINE` to `b.rs` at line 1
        // and to `c.rs` at line 9: its merged copy displays 9, continuing the copy above.
        let c = iter::repeat_n((LineKind::Unchanged, ""), 7)
            .chain([(LineKind::Added, FIRST_LINE), (LineKind::Added, MOVED_LINE)])
            .collect::<Vec<_>>();
        let commit = commit_of_files(&[
            (
                "a.rs",
                &[
                    (LineKind::Removed, FIRST_LINE),
                    (LineKind::Removed, MOVED_LINE),
                ],
            ),
            ("b.rs", &[(LineKind::Added, MOVED_LINE)]),
            ("c.rs", &c),
        ]);
        let halves = hunk_halves(std::slice::from_ref(&commit), &Theme::monochrome());
        let first = left_row_index(&halves, FIRST_LINE);
        assert_eq!(
            right_numbers_and_texts(&halves[first - 1..=first + 2]),
            [
                number_and_text("", "c.rs"),
                number_and_text("8", FIRST_LINE),
                number_and_text("", "b.rs: 1 / c.rs: 9"),
                number_and_text("9", MOVED_LINE),
            ]
        );
    }

    /// The split rows of the files at `paths` in the moved-lines fake commit, displayed in
    /// monochrome on a screen wide enough for their lines not to be wrapped, each as its two halves
    /// without their trailing spaces, separated by ` ┃ `.
    fn moved_lines_rows(paths: &[&str]) -> Vec<String> {
        let commit = fake::moved_lines();
        let syntax = RevisionsSyntax::new(1);
        syntax.set(
            0,
            Arc::new(RevisionSyntax {
                colors: vec![FileColors::default(); commit.files.len()],
                ignored_lens: Some(Arc::new(doc_ignored_lens(&commit.files))),
                ..RevisionSyntax::default()
            }),
        );
        moved_lines_rows_with(&commit, paths, &syntax)
    }

    /// The rows of the files `paths` of `commit`, displayed with `syntax`, like
    /// [`moved_lines_rows()`].
    fn moved_lines_rows_with(
        commit: &Commit,
        paths: &[&str],
        syntax: &RevisionsSyntax,
    ) -> Vec<String> {
        let revisions = revisions_of(std::slice::from_ref(commit));
        let file_indexes: Vec<_> = paths
            .iter()
            .map(|path| {
                let file_index = commit
                    .files
                    .iter()
                    .position(|file| file.path == *path)
                    .unwrap_or_else(|| panic!("no file {path}"));
                NonMaxU32::new(u32::try_from(file_index).unwrap())
            })
            .collect();
        rows(
            &revisions,
            &PairsCache::new(revisions.len()),
            /* width */ 240,
            fifty_fifty_left_width(240),
            &Theme::monochrome(),
            Some(syntax),
            &DateDisplay::for_snapshots(),
            &NOT_CANCELLED,
        )
        .unwrap()
        .iter()
        .filter(|row| file_indexes.contains(&row.file_index))
        .filter_map(|row| match &row.content {
            Content::Split { left, right } => Some(format!(
                "{} ┃ {}",
                text(left).trim_end(),
                text(right).trim_end()
            )),
            _ => None,
        })
        .collect()
    }

    /// The ignored starts of the lines of `files` that tree-sitter gives for their doc comments
    /// (`///`) and doctests (`>>>`, `...`), the only comments and strings starting the moved lines
    /// of [`fake::moved_lines()`].
    fn doc_ignored_lens(files: &[FileDiff]) -> IgnoredLens {
        files
            .iter()
            .map(|file| {
                file.hunks
                    .iter()
                    .map(|hunk| {
                        hunk.lines
                            .iter()
                            .map(|line| {
                                let rest = line.text.trim_start();
                                let indentation_len = line.text.len() - rest.len();
                                ["///", ">>>", "..."]
                                    .iter()
                                    .find(|prefix| rest.starts_with(*prefix))
                                    .map_or(0, |prefix| indentation_len + prefix.len())
                            })
                            .collect()
                    })
                    .collect()
            })
            .collect()
    }

    #[test]
    fn moved_lines_are_displayed_once_the_syntax_of_their_revision_is_computed() {
        let commit = fake::moved_lines();
        let paths = ["src/duration.rs", "tests/duration.rs"];
        let is_moved = |row: &String| row.contains("│<") || row.contains("│>");
        let not_computed = RevisionsSyntax::new(1);
        let rows = moved_lines_rows_with(&commit, &paths, &not_computed);
        assert!(!rows.iter().any(is_moved), "{rows:#?}");
        assert!(moved_lines_rows(&paths).iter().any(is_moved));
    }

    /// Assert that `rows` are one of `renderings`.
    fn assert_rows_are_one_of(rows: Vec<String>, renderings: &[&[&str]]) {
        assert!(
            renderings.iter().any(|rendering| rows == *rendering),
            "{rows:#?}"
        );
    }

    /// The lines `abcd` become `acbd`, `b` edited: `b` moves down, inside its hunk, so it has no copy.
    #[test]
    fn swapped_line_edited_and_moving_down_is_moved_inside_its_hunk() {
        assert_eq!(
            moved_lines_rows(&["src/queue.rs"]),
            [
                "│   │ ┃ │ 1 │+use std::cmp::Reverse;",
                "│ 1 │ use std::collections::VecDeque; ┃ │ 2 │ use std::collections::VecDeque;",
                "│ 2 │ use std::time::Instant; ┃ │ 3 │ use std::time::Instant;",
                "│ 3 │ ┃ │ 4 │",
                "│  8 │ /// Orders the pending requests, and drops those that can no longer be sent. ┃ │  9 │ /// Orders the pending requests, and drops those that can no longer be sent.",
                "│  9 │ pub fn schedule(queue: &mut VecDeque<Request>) { ┃ │ 10 │ pub fn schedule(queue: &mut VecDeque<Request>) {",
                "│ 10 │     let now = Instant::now(); ┃ │ 11 │     let now = Instant::now();",
                "│ 11 │>    queue.make_contiguous().sort_by_key(|request| request.priority); ┃ │    │",
                "│ 12 │     queue.retain(|request| request.is_valid() && !request.is_expired(now)); ┃ │ 12 │     queue.retain(|request| request.is_valid() && !request.is_expired(now));",
                "│    │ ┃ │ 13 │>    queue.make_contiguous().sort_by_key(|request| Reverse(request.priority));",
                "│ 13 │     queue.truncate(MAXIMUM_QUEUE_LENGTH); ┃ │ 14 │     queue.truncate(MAXIMUM_QUEUE_LENGTH);",
                "│ 14 │ } ┃ │ 15 │ }",
            ]
        );
    }

    /// The lines `abcd` become `acbd`, `c` edited: `c` moves up, inside its hunk, so it has no copy.
    #[test]
    fn swapped_line_edited_and_moving_up_is_moved_inside_its_hunk() {
        assert_eq!(
            moved_lines_rows(&["src/cache.rs"]),
            [
                "│  5 │     /// Removes the expired entries, and those beyond the capacity. ┃ │  5 │     /// Removes the expired entries, and those beyond the capacity.",
                "│  6 │     pub fn evict(&mut self, now: Instant) -> io::Result<()> { ┃ │  6 │     pub fn evict(&mut self, now: Instant) -> io::Result<()> {",
                "│  7 │         self.remove_expired_entries(now); ┃ │  7 │         self.remove_expired_entries(now);",
                "│    │ ┃ │  8 │>        self.flush_dirty_entries(&self.disk, Flush::Background)?;",
                "│  8 │         self.entries.shrink_to(self.capacity); ┃ │  9 │         self.entries.shrink_to(self.capacity);",
                "│  9 │>        self.flush_dirty_entries(&self.disk)?; ┃ │    │",
                "│ 10 │         self.statistics.record_eviction(self.entries.len()); ┃ │ 10 │         self.statistics.record_eviction(self.entries.len());",
                "│ 11 │         Ok(()) ┃ │ 11 │         Ok(())",
                "│ 12 │     } ┃ │ 12 │     }",
            ]
        );
    }

    /// A block moved unchanged to another file, with a blank line at its edge, which is not moved.
    #[test]
    fn block_moved_unchanged_to_another_file_has_copies_below_its_path() {
        // `use std::time::Duration;` is shorter than a block of moved lines needs: it may be moved
        // or not.
        assert_rows_are_one_of(
            moved_lines_rows(&["src/net/retry.rs", "src/net/backoff.rs"]),
            &[
                &[
                    "│    │ ┃ │  1 │+use std::time::Duration;",
                    "│    │ ┃ │  2 │+",
                    "│    │!src/net/retry.rs ┃ │    │",
                    "│  5 │<const INITIAL_DELAY: Duration = Duration::from_millis(100); ┃ │  3 │>const INITIAL_DELAY: Duration = Duration::from_millis(100);",
                    "│    │ ┃ │  4 │+",
                    "│    │!src/net/retry.rs ┃ │    │",
                    "│ 21 │</// Returns the delay before the attempt `attempt_index`, doubled after each attempt. ┃ │  5 │>/// Returns the delay before the attempt `attempt_index`, doubled after each attempt.",
                    "│ 22 │<pub fn backoff_delay(attempt_index: u32) -> Duration { ┃ │  6 │>pub fn backoff_delay(attempt_index: u32) -> Duration {",
                    "│ 23 │<    INITIAL_DELAY * 2u32.pow(attempt_index) ┃ │  7 │>    INITIAL_DELAY * 2u32.pow(attempt_index)",
                    "│ 24 │<} ┃ │  8 │>}",
                    "│ 1 │ use std::thread; ┃ │ 1 │ use std::thread;",
                    "│ 2 │-use std::time::Duration; ┃ │   │",
                    "│   │ ┃ │ 2 │+",
                    "│   │ ┃ │ 3 │+use super::backoff::backoff_delay;",
                    "│ 3 │ ┃ │ 4 │",
                    "│ 4 │ const MAXIMUM_ATTEMPTS: u32 = 5; ┃ │ 5 │ const MAXIMUM_ATTEMPTS: u32 = 5;",
                    "│   │ ┃ │   │!src/net/backoff.rs",
                    "│ 5 │>const INITIAL_DELAY: Duration = Duration::from_millis(100); ┃ │ 3 │<const INITIAL_DELAY: Duration = Duration::from_millis(100);",
                    "│ 6 │ ┃ │ 6 │",
                    "│ 7 │ /// Calls `operation` until it succeeds, waiting longer after each failure. ┃ │ 7 │ /// Calls `operation` until it succeeds, waiting longer after each failure.",
                    "│ 8 │ pub fn retry<T, E>(mut operation: impl FnMut() -> Result<T, E>) -> Result<T, E> { ┃ │ 8 │ pub fn retry<T, E>(mut operation: impl FnMut() -> Result<T, E>) -> Result<T, E> {",
                    "│ 17 │         } ┃ │ 17 │         }",
                    "│ 18 │     } ┃ │ 18 │     }",
                    "│ 19 │ } ┃ │ 19 │ }",
                    "│ 20 │- ┃ │    │",
                    "│    │ ┃ │    │!src/net/backoff.rs",
                    "│ 21 │>/// Returns the delay before the attempt `attempt_index`, doubled after each attempt. ┃ │  5 │</// Returns the delay before the attempt `attempt_index`, doubled after each attempt.",
                    "│ 22 │>pub fn backoff_delay(attempt_index: u32) -> Duration { ┃ │  6 │<pub fn backoff_delay(attempt_index: u32) -> Duration {",
                    "│ 23 │>    INITIAL_DELAY * 2u32.pow(attempt_index) ┃ │  7 │<    INITIAL_DELAY * 2u32.pow(attempt_index)",
                    "│ 24 │>} ┃ │  8 │<}",
                ],
                &[
                    "│       │!src/client.rs / src/net/retry.rs ┃ │       │",
                    "│ 3 / 2 │<use std::time::Duration; ┃ │     1 │>use std::time::Duration;",
                    "│       │!src/duration.rs ┃ │       │",
                    "│     7 │</// use std::time::Duration; ┃ │       │",
                    "│       │ ┃ │     2 │+",
                    "│       │!src/net/retry.rs ┃ │       │",
                    "│     5 │<const INITIAL_DELAY: Duration = Duration::from_millis(100); ┃ │     3 │>const INITIAL_DELAY: Duration = Duration::from_millis(100);",
                    "│       │ ┃ │     4 │+",
                    "│       │!src/net/retry.rs ┃ │       │",
                    "│    21 │</// Returns the delay before the attempt `attempt_index`, doubled after each attempt. ┃ │     5 │>/// Returns the delay before the attempt `attempt_index`, doubled after each attempt.",
                    "│    22 │<pub fn backoff_delay(attempt_index: u32) -> Duration { ┃ │     6 │>pub fn backoff_delay(attempt_index: u32) -> Duration {",
                    "│    23 │<    INITIAL_DELAY * 2u32.pow(attempt_index) ┃ │     7 │>    INITIAL_DELAY * 2u32.pow(attempt_index)",
                    "│    24 │<} ┃ │     8 │>}",
                    "│         1 │ use std::thread; ┃ │         1 │ use std::thread;",
                    "│           │ ┃ │           │!src/net/backoff.rs / src/net/connection.rs / tests/duration.rs",
                    "│         2 │>use std::time::Duration; ┃ │ 1 / 3 / 2 │<use std::time::Duration;",
                    "│           │ ┃ │         2 │+",
                    "│           │ ┃ │         3 │+use super::backoff::backoff_delay;",
                    "│         3 │ ┃ │         4 │",
                    "│         4 │ const MAXIMUM_ATTEMPTS: u32 = 5; ┃ │         5 │ const MAXIMUM_ATTEMPTS: u32 = 5;",
                    "│           │ ┃ │           │!src/net/backoff.rs",
                    "│         5 │>const INITIAL_DELAY: Duration = Duration::from_millis(100); ┃ │         3 │<const INITIAL_DELAY: Duration = Duration::from_millis(100);",
                    "│         6 │ ┃ │         6 │",
                    "│         7 │ /// Calls `operation` until it succeeds, waiting longer after each failure. ┃ │         7 │ /// Calls `operation` until it succeeds, waiting longer after each failure.",
                    "│         8 │ pub fn retry<T, E>(mut operation: impl FnMut() -> Result<T, E>) -> Result<T, E> { ┃ │         8 │ pub fn retry<T, E>(mut operation: impl FnMut() -> Result<T, E>) -> Result<T, E> {",
                    "│ 17 │         } ┃ │ 17 │         }",
                    "│ 18 │     } ┃ │ 18 │     }",
                    "│ 19 │ } ┃ │ 19 │ }",
                    "│ 20 │- ┃ │    │",
                    "│    │ ┃ │    │!src/net/backoff.rs",
                    "│ 21 │>/// Returns the delay before the attempt `attempt_index`, doubled after each attempt. ┃ │  5 │</// Returns the delay before the attempt `attempt_index`, doubled after each attempt.",
                    "│ 22 │>pub fn backoff_delay(attempt_index: u32) -> Duration { ┃ │  6 │<pub fn backoff_delay(attempt_index: u32) -> Duration {",
                    "│ 23 │>    INITIAL_DELAY * 2u32.pow(attempt_index) ┃ │  7 │<    INITIAL_DELAY * 2u32.pow(attempt_index)",
                    "│ 24 │>} ┃ │  8 │<}",
                ],
            ],
        );
    }

    /// Constants moved to another file, only one of them unchanged, with the code reading that one,
    /// unchanged.
    #[test]
    fn block_moved_to_another_file_with_a_single_identical_line_has_copies_below_its_path() {
        // `use std::time::Duration;` is shorter than a block of moved lines needs: it may be moved
        // or not.
        assert_rows_are_one_of(
            moved_lines_rows(&["src/client.rs", "src/net/connection.rs"]),
            &[
                &[
                    "│  1 │-use std::io::{self, Read, Write}; ┃ │  1 │+use std::io::{self, Write};",
                    "│  2 │ use std::net::{SocketAddr, TcpStream}; ┃ │  2 │ use std::net::{SocketAddr, TcpStream};",
                    "│    │ ┃ │    │!src/net/connection.rs",
                    "│  3 │>use std::time::Duration; ┃ │  3 │<use std::time::Duration;",
                    "│  4 │ ┃ │  3 │",
                    "│    │ ┃ │    │!src/net/connection.rs",
                    "│  5 │>const CONNECT_TIMEOUT: Duration = Duration::from_secs(30); ┃ │  5 │<pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);",
                    "│  6 │>const READ_TIMEOUT: Duration = Duration::from_secs(30); ┃ │  6 │<pub const READ_TIMEOUT: Duration = Duration::from_secs(60);",
                    "│  7 │>const MAXIMUM_RESPONSE_LENGTH: usize = 10 * 1024 * 1024; ┃ │  7 │<const MAXIMUM_RESPONSE_LENGTH: usize = 10 * 1024 * 1024;",
                    "│    │ ┃ │  4 │+use crate::net::connection::{read_response, CONNECT_TIMEOUT, READ_TIMEOUT};",
                    "│  8 │ ┃ │  5 │",
                    "│  9 │ /// Sends `request` to `address` and returns the response. ┃ │  6 │ /// Sends `request` to `address` and returns the response.",
                    "│ 10 │ pub fn send(address: &SocketAddr, request: &[u8]) -> io::Result<Vec<u8>> { ┃ │  7 │ pub fn send(address: &SocketAddr, request: &[u8]) -> io::Result<Vec<u8>> {",
                    "│ 11 │     let mut stream = TcpStream::connect_timeout(address, CONNECT_TIMEOUT)?; ┃ │  8 │     let mut stream = TcpStream::connect_timeout(address, CONNECT_TIMEOUT)?;",
                    "│ 12 │     stream.set_read_timeout(Some(READ_TIMEOUT))?; ┃ │  9 │     stream.set_read_timeout(Some(READ_TIMEOUT))?;",
                    "│ 13 │     stream.write_all(request)?; ┃ │ 10 │     stream.write_all(request)?;",
                    "│    │ ┃ │    │!src/net/connection.rs",
                    "│ 14 │>    let mut response = Vec::new(); ┃ │ 11 │<    let mut response = Vec::new();",
                    "│ 15 │>    stream.by_ref().take(MAXIMUM_RESPONSE_LENGTH as u64).read_to_end(&mut response)?; ┃ │ 12 │<    stream.by_ref().take(MAXIMUM_RESPONSE_LENGTH as u64).read_to_end(&mut response)?;",
                    "│ 16 │>    Ok(response) ┃ │ 13 │<    Ok(response)",
                    "│    │ ┃ │ 11 │+    read_response(&mut stream)",
                    "│ 17 │ } ┃ │ 12 │ }",
                    "│    │ ┃ │  1 │+use std::io::{self, Read};",
                    "│    │ ┃ │  2 │+use std::net::TcpStream;",
                    "│    │!src/client.rs ┃ │    │",
                    "│  3 │<use std::time::Duration; ┃ │  3 │>use std::time::Duration;",
                    "│    │ ┃ │  4 │+",
                    "│    │!src/client.rs ┃ │    │",
                    "│  5 │<const CONNECT_TIMEOUT: Duration = Duration::from_secs(30); ┃ │  5 │>pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);",
                    "│  6 │<const READ_TIMEOUT: Duration = Duration::from_secs(30); ┃ │  6 │>pub const READ_TIMEOUT: Duration = Duration::from_secs(60);",
                    "│  7 │<const MAXIMUM_RESPONSE_LENGTH: usize = 10 * 1024 * 1024; ┃ │  7 │>const MAXIMUM_RESPONSE_LENGTH: usize = 10 * 1024 * 1024;",
                    "│    │ ┃ │  8 │+",
                    "│    │ ┃ │  9 │+/// Reads the response from `stream`, up to `MAXIMUM_RESPONSE_LENGTH` bytes.",
                    "│    │ ┃ │ 10 │+pub fn read_response(stream: &mut TcpStream) -> io::Result<Vec<u8>> {",
                    "│    │!src/client.rs ┃ │    │",
                    "│ 14 │<    let mut response = Vec::new(); ┃ │ 11 │>    let mut response = Vec::new();",
                    "│ 15 │<    stream.by_ref().take(MAXIMUM_RESPONSE_LENGTH as u64).read_to_end(&mut response)?; ┃ │ 12 │>    stream.by_ref().take(MAXIMUM_RESPONSE_LENGTH as u64).read_to_end(&mut response)?;",
                    "│ 16 │<    Ok(response) ┃ │ 13 │>    Ok(response)",
                    "│    │ ┃ │ 14 │+}",
                ],
                &[
                    "│         1 │-use std::io::{self, Read, Write}; ┃ │         1 │+use std::io::{self, Write};",
                    "│         2 │ use std::net::{SocketAddr, TcpStream}; ┃ │         2 │ use std::net::{SocketAddr, TcpStream};",
                    "│           │ ┃ │           │!src/net/backoff.rs / src/net/connection.rs / tests/duration.rs",
                    "│         3 │>use std::time::Duration; ┃ │ 1 / 3 / 2 │<use std::time::Duration;",
                    "│         4 │ ┃ │         3 │",
                    "│           │ ┃ │           │!src/net/connection.rs",
                    "│         5 │>const CONNECT_TIMEOUT: Duration = Duration::from_secs(30); ┃ │         5 │<pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);",
                    "│         6 │>const READ_TIMEOUT: Duration = Duration::from_secs(30); ┃ │         6 │<pub const READ_TIMEOUT: Duration = Duration::from_secs(60);",
                    "│         7 │>const MAXIMUM_RESPONSE_LENGTH: usize = 10 * 1024 * 1024; ┃ │         7 │<const MAXIMUM_RESPONSE_LENGTH: usize = 10 * 1024 * 1024;",
                    "│           │ ┃ │         4 │+use crate::net::connection::{read_response, CONNECT_TIMEOUT, READ_TIMEOUT};",
                    "│         8 │ ┃ │         5 │",
                    "│         9 │ /// Sends `request` to `address` and returns the response. ┃ │         6 │ /// Sends `request` to `address` and returns the response.",
                    "│        10 │ pub fn send(address: &SocketAddr, request: &[u8]) -> io::Result<Vec<u8>> { ┃ │         7 │ pub fn send(address: &SocketAddr, request: &[u8]) -> io::Result<Vec<u8>> {",
                    "│        11 │     let mut stream = TcpStream::connect_timeout(address, CONNECT_TIMEOUT)?; ┃ │         8 │     let mut stream = TcpStream::connect_timeout(address, CONNECT_TIMEOUT)?;",
                    "│        12 │     stream.set_read_timeout(Some(READ_TIMEOUT))?; ┃ │         9 │     stream.set_read_timeout(Some(READ_TIMEOUT))?;",
                    "│        13 │     stream.write_all(request)?; ┃ │        10 │     stream.write_all(request)?;",
                    "│           │ ┃ │           │!src/net/connection.rs",
                    "│        14 │>    let mut response = Vec::new(); ┃ │        11 │<    let mut response = Vec::new();",
                    "│        15 │>    stream.by_ref().take(MAXIMUM_RESPONSE_LENGTH as u64).read_to_end(&mut response)?; ┃ │        12 │<    stream.by_ref().take(MAXIMUM_RESPONSE_LENGTH as u64).read_to_end(&mut response)?;",
                    "│        16 │>    Ok(response) ┃ │        13 │<    Ok(response)",
                    "│           │ ┃ │        11 │+    read_response(&mut stream)",
                    "│        17 │ } ┃ │        12 │ }",
                    "│       │ ┃ │     1 │+use std::io::{self, Read};",
                    "│       │ ┃ │     2 │+use std::net::TcpStream;",
                    "│       │!src/client.rs / src/net/retry.rs ┃ │       │",
                    "│ 3 / 2 │<use std::time::Duration; ┃ │     3 │>use std::time::Duration;",
                    "│       │!src/duration.rs ┃ │       │",
                    "│     7 │</// use std::time::Duration; ┃ │       │",
                    "│       │ ┃ │     4 │+",
                    "│       │!src/client.rs ┃ │       │",
                    "│     5 │<const CONNECT_TIMEOUT: Duration = Duration::from_secs(30); ┃ │     5 │>pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);",
                    "│     6 │<const READ_TIMEOUT: Duration = Duration::from_secs(30); ┃ │     6 │>pub const READ_TIMEOUT: Duration = Duration::from_secs(60);",
                    "│     7 │<const MAXIMUM_RESPONSE_LENGTH: usize = 10 * 1024 * 1024; ┃ │     7 │>const MAXIMUM_RESPONSE_LENGTH: usize = 10 * 1024 * 1024;",
                    "│       │ ┃ │     8 │+",
                    "│       │ ┃ │     9 │+/// Reads the response from `stream`, up to `MAXIMUM_RESPONSE_LENGTH` bytes.",
                    "│       │ ┃ │    10 │+pub fn read_response(stream: &mut TcpStream) -> io::Result<Vec<u8>> {",
                    "│       │!src/client.rs ┃ │       │",
                    "│    14 │<    let mut response = Vec::new(); ┃ │    11 │>    let mut response = Vec::new();",
                    "│    15 │<    stream.by_ref().take(MAXIMUM_RESPONSE_LENGTH as u64).read_to_end(&mut response)?; ┃ │    12 │>    stream.by_ref().take(MAXIMUM_RESPONSE_LENGTH as u64).read_to_end(&mut response)?;",
                    "│    16 │<    Ok(response) ┃ │    13 │>    Ok(response)",
                    "│       │ ┃ │    14 │+}",
                ],
            ],
        );
    }

    /// A line moved to another hunk of its file.
    #[test]
    fn line_moved_to_another_hunk_of_its_file_has_copies_below_this_file() {
        assert_eq!(
            moved_lines_rows(&["src/request.rs"]),
            [
                "│  1 │ use std::time::Instant; ┃ │  1 │ use std::time::Instant;",
                "│  2 │ ┃ │  2 │",
                "│    │!(this file) ┃ │    │",
                "│ 19 │<const MAXIMUM_BODY_LENGTH: usize = 1 << 20; ┃ │  3 │>const MAXIMUM_BODY_LENGTH: usize = 1 << 20;",
                "│    │ ┃ │  4 │+",
                "│  3 │ pub struct Request { ┃ │  5 │ pub struct Request {",
                "│  4 │     pub priority: u8, ┃ │  6 │     pub priority: u8,",
                "│  5 │     pub deadline: Instant, ┃ │  7 │     pub deadline: Instant,",
                "│ 15 │         now > self.deadline ┃ │ 17 │         now > self.deadline",
                "│ 16 │     } ┃ │ 18 │     }",
                "│ 17 │ } ┃ │ 19 │ }",
                "│ 18 │- ┃ │    │",
                "│    │ ┃ │    │!(this file)",
                "│ 19 │>const MAXIMUM_BODY_LENGTH: usize = 1 << 20; ┃ │  3 │<const MAXIMUM_BODY_LENGTH: usize = 1 << 20;",
            ]
        );
    }

    /// A block duplicated to three files: a line unchanged in all three, a line edited the same way
    /// in all three, a line edited in only one of them, and lines one row lower in one of them.
    #[test]
    fn identical_copies_of_a_duplicated_block_are_merged() {
        assert_eq!(
            moved_lines_rows(&[
                "src/parser.rs",
                "src/gateway.rs",
                "src/proxy.rs",
                "src/server.rs"
            ]),
            [
                "│  1 │ use crate::parser::Limits; ┃ │  1 │ use crate::parser::Limits;",
                "│  2 │ ┃ │  2 │",
                "│    │!src/parser.rs ┃ │    │",
                "│  8 │<const MAXIMUM_HEADER_COUNT: usize = 100; ┃ │  3 │>const MAXIMUM_HEADER_COUNT: usize = 100;",
                "│  9 │<const MAXIMUM_HEADER_LENGTH: usize = 8 * 1024; ┃ │  4 │>const MAXIMUM_HEADER_LENGTH: usize = 8192;",
                "│ 10 │<const MAXIMUM_LINE_LENGTH: usize = 8192; ┃ │  5 │>const MAXIMUM_LINE_LENGTH: usize = 8192;",
                "│    │ ┃ │  6 │+",
                "│  3 │ /// Limits of the requests forwarded by the gateway. ┃ │  7 │ /// Limits of the requests forwarded by the gateway.",
                "│  4 │ /// The upstream servers check them again. ┃ │  8 │ /// The upstream servers check them again.",
                "│  5 │ pub fn forwarded_limits() -> Limits { ┃ │  9 │ pub fn forwarded_limits() -> Limits {",
                "│  6 │-    Limits::default() ┃ │ 10 │+    Limits {",
                "│    │!src/parser.rs ┃ │    │",
                "│ 15 │<            header_count: MAXIMUM_HEADER_COUNT, ┃ │ 11 │>        header_count: MAXIMUM_HEADER_COUNT,",
                "│ 16 │<            header_length: MAXIMUM_HEADER_LENGTH, ┃ │ 12 │>        header_length: MAXIMUM_HEADER_LENGTH,",
                "│ 17 │<            line_length: MAXIMUM_LINE_LENGTH, ┃ │ 13 │>        line_length: MAXIMUM_LINE_LENGTH,",
                "│ 18 │<        } ┃ │ 14 │>    }",
                "│  7 │ } ┃ │ 15 │ }",
                "│  4 │     pub header_length: usize, ┃ │  4 │     pub header_length: usize,",
                "│  5 │     pub line_length: usize, ┃ │  5 │     pub line_length: usize,",
                "│  6 │ } ┃ │  6 │ }",
                "│  7 │- ┃ │    │",
                "│    │ ┃ │    │!src/gateway.rs: 3-4 / src/proxy.rs: 3-4 / src/server.rs: 3-4",
                "│  8 │>const MAXIMUM_HEADER_COUNT: usize = 100; ┃ │  3 │<const MAXIMUM_HEADER_COUNT: usize = 100;",
                "│  9 │>const MAXIMUM_HEADER_LENGTH: usize = 8 * 1024; ┃ │  4 │<const MAXIMUM_HEADER_LENGTH: usize = 8192;",
                "│    │ ┃ │    │!src/gateway.rs: 5 / src/server.rs: 5",
                "│ 10 │>const MAXIMUM_LINE_LENGTH: usize = 8192; ┃ │  5 │<const MAXIMUM_LINE_LENGTH: usize = 8192;",
                "│    │ ┃ │    │!src/proxy.rs",
                "│    │ ┃ │  5 │<const MAXIMUM_LINE_LENGTH: usize = 16384;",
                "│ 11 │- ┃ │    │",
                "│ 12 │-impl Default for Limits { ┃ │    │",
                "│ 13 │-    fn default() -> Self { ┃ │    │",
                "│ 14 │-        Self { ┃ │    │",
                "│    │ ┃ │    │!src/gateway.rs: 11-14 / src/proxy.rs: 10-13 / src/server.rs: 10-13",
                "│ 15 │>            header_count: MAXIMUM_HEADER_COUNT, ┃ │ 11 │<        header_count: MAXIMUM_HEADER_COUNT,",
                "│ 16 │>            header_length: MAXIMUM_HEADER_LENGTH, ┃ │ 12 │<        header_length: MAXIMUM_HEADER_LENGTH,",
                "│ 17 │>            line_length: MAXIMUM_LINE_LENGTH, ┃ │ 13 │<        line_length: MAXIMUM_LINE_LENGTH,",
                "│ 18 │>        } ┃ │ 14 │<    }",
                "│ 19 │-    } ┃ │    │",
                "│ 20 │-} ┃ │    │",
                "│  1 │ use crate::parser::Limits; ┃ │  1 │ use crate::parser::Limits;",
                "│  2 │ ┃ │  2 │",
                "│    │!src/parser.rs ┃ │    │",
                "│  8 │<const MAXIMUM_HEADER_COUNT: usize = 100; ┃ │  3 │>const MAXIMUM_HEADER_COUNT: usize = 100;",
                "│  9 │<const MAXIMUM_HEADER_LENGTH: usize = 8 * 1024; ┃ │  4 │>const MAXIMUM_HEADER_LENGTH: usize = 8192;",
                "│ 10 │<const MAXIMUM_LINE_LENGTH: usize = 8192; ┃ │  5 │>const MAXIMUM_LINE_LENGTH: usize = 16384;",
                "│    │ ┃ │  6 │+",
                "│  3 │ /// Limits of the responses received by the proxy. ┃ │  7 │ /// Limits of the responses received by the proxy.",
                "│  4 │ pub fn response_limits() -> Limits { ┃ │  8 │ pub fn response_limits() -> Limits {",
                "│  5 │-    Limits::default() ┃ │  9 │+    Limits {",
                "│    │!src/parser.rs ┃ │    │",
                "│ 15 │<            header_count: MAXIMUM_HEADER_COUNT, ┃ │ 10 │>        header_count: MAXIMUM_HEADER_COUNT,",
                "│ 16 │<            header_length: MAXIMUM_HEADER_LENGTH, ┃ │ 11 │>        header_length: MAXIMUM_HEADER_LENGTH,",
                "│ 17 │<            line_length: MAXIMUM_LINE_LENGTH, ┃ │ 12 │>        line_length: MAXIMUM_LINE_LENGTH,",
                "│ 18 │<        } ┃ │ 13 │>    }",
                "│  6 │ } ┃ │ 14 │ }",
                "│  1 │ use crate::parser::Limits; ┃ │  1 │ use crate::parser::Limits;",
                "│  2 │ ┃ │  2 │",
                "│    │!src/parser.rs ┃ │    │",
                "│  8 │<const MAXIMUM_HEADER_COUNT: usize = 100; ┃ │  3 │>const MAXIMUM_HEADER_COUNT: usize = 100;",
                "│  9 │<const MAXIMUM_HEADER_LENGTH: usize = 8 * 1024; ┃ │  4 │>const MAXIMUM_HEADER_LENGTH: usize = 8192;",
                "│ 10 │<const MAXIMUM_LINE_LENGTH: usize = 8192; ┃ │  5 │>const MAXIMUM_LINE_LENGTH: usize = 8192;",
                "│    │ ┃ │  6 │+",
                "│  3 │ /// Limits of the requests received by the server. ┃ │  7 │ /// Limits of the requests received by the server.",
                "│  4 │ pub fn request_limits() -> Limits { ┃ │  8 │ pub fn request_limits() -> Limits {",
                "│  5 │-    Limits::default() ┃ │  9 │+    Limits {",
                "│    │!src/parser.rs ┃ │    │",
                "│ 15 │<            header_count: MAXIMUM_HEADER_COUNT, ┃ │ 10 │>        header_count: MAXIMUM_HEADER_COUNT,",
                "│ 16 │<            header_length: MAXIMUM_HEADER_LENGTH, ┃ │ 11 │>        header_length: MAXIMUM_HEADER_LENGTH,",
                "│ 17 │<            line_length: MAXIMUM_LINE_LENGTH, ┃ │ 12 │>        line_length: MAXIMUM_LINE_LENGTH,",
                "│ 18 │<        } ┃ │ 13 │>    }",
                "│  6 │ } ┃ │ 14 │ }",
            ]
        );
    }

    /// A block of two files deduplicated into a third one, one of its lines differing in one of the two files.
    #[test]
    fn identical_copies_of_a_deduplicated_block_are_merged() {
        assert_eq!(
            moved_lines_rows(&["src/download.rs", "src/progress.rs", "src/upload.rs"]),
            [
                "│   │ ┃ │ 1 │+use crate::progress::progress_percent;",
                "│ 1 │ use crate::transfer::Transfer; ┃ │ 2 │ use crate::transfer::Transfer;",
                "│ 2 │ ┃ │ 3 │",
                "│ 3 │ /// Reports the progress of `transfer` to the user. ┃ │ 4 │ /// Reports the progress of `transfer` to the user.",
                "│  5 │ pub fn report_download(transfer: &Transfer) { ┃ │  6 │ pub fn report_download(transfer: &Transfer) {",
                "│  6 │     println!(\"downloaded {}%\", progress_percent(transfer.done, transfer.total)); ┃ │  7 │     println!(\"downloaded {}%\", progress_percent(transfer.done, transfer.total));",
                "│  7 │ } ┃ │  8 │ }",
                "│  8 │- ┃ │    │",
                "│    │ ┃ │    │!src/progress.rs",
                "│  9 │>fn progress_percent(done: u64, total: u64) -> u8 { ┃ │  2 │<pub fn progress_percent(done: u64, total: u64) -> u8 {",
                "│ 10 │>    if total == 0 { ┃ │  3 │<    if total == 0 {",
                "│ 11 │>        return 100; ┃ │  4 │<        return 100;",
                "│ 12 │>    } ┃ │  5 │<    }",
                "│ 13 │>    ((done * 100) / total) as u8 ┃ │  6 │<    (done * 100 / total) as u8",
                "│ 14 │>} ┃ │  7 │<}",
                "│    │ ┃ │  1 │+/// Returns the percentage of `total` that `done` represents, 100 if `total` is 0.",
                "│    │!src/download.rs: 9-12 / src/upload.rs: 8-11 ┃ │    │",
                "│  9 │<fn progress_percent(done: u64, total: u64) -> u8 { ┃ │  2 │>pub fn progress_percent(done: u64, total: u64) -> u8 {",
                "│ 10 │<    if total == 0 { ┃ │  3 │>    if total == 0 {",
                "│ 11 │<        return 100; ┃ │  4 │>        return 100;",
                "│ 12 │<    } ┃ │  5 │>    }",
                "│    │!src/download.rs ┃ │    │",
                "│ 13 │<    ((done * 100) / total) as u8 ┃ │  6 │>    (done * 100 / total) as u8",
                "│    │!src/upload.rs ┃ │    │",
                "│ 12 │<    (done * 100 / total) as u8 ┃ │    │",
                "│    │!src/download.rs: 14 / src/upload.rs: 13 ┃ │    │",
                "│ 13 │<} ┃ │  7 │>}",
                "│    │ ┃ │  1 │+use crate::progress::progress_percent;",
                "│  1 │ use crate::transfer::Transfer; ┃ │  2 │ use crate::transfer::Transfer;",
                "│  2 │ ┃ │  3 │",
                "│  3 │ /// Reports the progress of `transfer` to the user. ┃ │  4 │ /// Reports the progress of `transfer` to the user.",
                "│  4 │ pub fn report_upload(transfer: &Transfer) { ┃ │  5 │ pub fn report_upload(transfer: &Transfer) {",
                "│  5 │     println!(\"uploaded {}%\", progress_percent(transfer.done, transfer.total)); ┃ │  6 │     println!(\"uploaded {}%\", progress_percent(transfer.done, transfer.total));",
                "│  6 │ } ┃ │  7 │ }",
                "│  7 │- ┃ │    │",
                "│    │ ┃ │    │!src/progress.rs",
                "│  8 │>fn progress_percent(done: u64, total: u64) -> u8 { ┃ │  2 │<pub fn progress_percent(done: u64, total: u64) -> u8 {",
                "│  9 │>    if total == 0 { ┃ │  3 │<    if total == 0 {",
                "│ 10 │>        return 100; ┃ │  4 │<        return 100;",
                "│ 11 │>    } ┃ │  5 │<    }",
                "│ 12 │>    (done * 100 / total) as u8 ┃ │  6 │<    (done * 100 / total) as u8",
                "│ 13 │>} ┃ │  7 │<}",
            ]
        );
    }

    /// Inline scripts moved to JavaScript files, reindented, one unedited and one edited.
    #[test]
    fn inline_scripts_moved_to_javascript_files_are_moved_reindented() {
        assert_eq!(
            moved_lines_rows(&["static/index.html", "static/theme.js", "static/upload.js"]),
            [
                "│  2 │ <html> ┃ │  2 │ <html>",
                "│  3 │   <head> ┃ │  3 │   <head>",
                "│  4 │     <title>Upload</title> ┃ │  4 │     <title>Upload</title>",
                "│  5 │-    <script> ┃ │  5 │+    <script src=\"theme.js\"></script>",
                "│    │ ┃ │    │!static/theme.js",
                "│  6 │>      const theme = localStorage.getItem(\"theme\") ?? \"light\"; ┃ │  1 │<const theme = localStorage.getItem(\"theme\") ?? \"light\";",
                "│  7 │>      document.documentElement.dataset.theme = theme; ┃ │  2 │<document.documentElement.dataset.theme = theme;",
                "│  8 │-    </script> ┃ │    │",
                "│  9 │   </head> ┃ │  6 │   </head>",
                "│ 10 │   <body> ┃ │  7 │   <body>",
                "│ 11 │     <form id=\"upload\"> ┃ │  8 │     <form id=\"upload\">",
                "│ 12 │       <input type=\"file\" name=\"file\"> ┃ │  9 │       <input type=\"file\" name=\"file\">",
                "│ 13 │       <button>Send</button> ┃ │ 10 │       <button>Send</button>",
                "│ 14 │     </form> ┃ │ 11 │     </form>",
                "│ 15 │-    <script> ┃ │ 12 │+    <script src=\"upload.js\"></script>",
                "│    │ ┃ │    │!static/upload.js",
                "│ 16 │>      const form = document.getElementById(\"upload\"); ┃ │  1 │<const form = document.querySelector(\"#upload\");",
                "│ 17 │>      form.addEventListener(\"submit\", async (event) => { ┃ │  2 │<form.addEventListener(\"submit\", async (event) => {",
                "│ 18 │>        event.preventDefault(); ┃ │  3 │<  event.preventDefault();",
                "│ 19 │>        const response = await fetch(\"/upload\", { method: \"POST\", body: new FormData(form) }); ┃ │  4 │<  const response = await fetch(\"/upload\", { method: \"POST\", body: new FormData(form) });",
                "│ 20 │>        if (!response.ok) { ┃ │  5 │<  if (!response.ok) {",
                "│ 21 │>          alert(\"Upload failed: \" + response.status); ┃ │  6 │<    alert(`Upload failed: ${response.status}`);",
                "│ 22 │>        } ┃ │  7 │<  }",
                "│ 23 │>      }); ┃ │  8 │<});",
                "│ 24 │-    </script> ┃ │    │",
                "│ 25 │   </body> ┃ │ 13 │   </body>",
                "│ 26 │ </html> ┃ │ 14 │ </html>",
                "│   │!static/index.html ┃ │   │",
                "│ 6 │<      const theme = localStorage.getItem(\"theme\") ?? \"light\"; ┃ │ 1 │>const theme = localStorage.getItem(\"theme\") ?? \"light\";",
                "│ 7 │<      document.documentElement.dataset.theme = theme; ┃ │ 2 │>document.documentElement.dataset.theme = theme;",
                "│    │!static/index.html ┃ │    │",
                "│ 16 │<      const form = document.getElementById(\"upload\"); ┃ │  1 │>const form = document.querySelector(\"#upload\");",
                "│ 17 │<      form.addEventListener(\"submit\", async (event) => { ┃ │  2 │>form.addEventListener(\"submit\", async (event) => {",
                "│ 18 │<        event.preventDefault(); ┃ │  3 │>  event.preventDefault();",
                "│ 19 │<        const response = await fetch(\"/upload\", { method: \"POST\", body: new FormData(form) }); ┃ │  4 │>  const response = await fetch(\"/upload\", { method: \"POST\", body: new FormData(form) });",
                "│ 20 │<        if (!response.ok) { ┃ │  5 │>  if (!response.ok) {",
                "│ 21 │<          alert(\"Upload failed: \" + response.status); ┃ │  6 │>    alert(`Upload failed: ${response.status}`);",
                "│ 22 │<        } ┃ │  7 │>  }",
                "│ 23 │<      }); ┃ │  8 │>});",
            ]
        );
    }

    /// A Rust doc comment moved to a test file, without its `///` prefix and reindented, its last two lines edited.
    #[test]
    fn rust_doc_comment_moved_to_a_test_file_is_moved_without_its_prefix() {
        // `use std::time::Duration;` is shorter than a block of moved lines needs: it may be moved
        // or not.
        assert_rows_are_one_of(
            moved_lines_rows(&["src/duration.rs", "tests/duration.rs"]),
            &[
                &[
                    "│  1 │ use std::time::Duration; ┃ │  1 │ use std::time::Duration;",
                    "│  2 │ ┃ │  2 │",
                    "│  3 │ /// Parses a duration written as a number followed by a unit (`ms`, `s` or `m`). ┃ │  3 │ /// Parses a duration written as a number followed by a unit (`ms`, `s` or `m`).",
                    "│  4 │-/// ┃ │    │",
                    "│  5 │-/// ``` ┃ │    │",
                    "│    │ ┃ │    │!tests/duration.rs",
                    "│  6 │>/// use relay::duration::parse_duration; ┃ │  1 │<use relay::duration::parse_duration;",
                    "│  7 │>/// use std::time::Duration; ┃ │  2 │<use std::time::Duration;",
                    "│  8 │-/// ┃ │    │",
                    "│    │ ┃ │    │!tests/duration.rs",
                    "│  9 │>/// assert_eq!(parse_duration(\"250ms\"), Some(Duration::from_millis(250))); ┃ │  6 │<    assert_eq!(parse_duration(\"250ms\"), Some(Duration::from_millis(250)));",
                    "│ 10 │>/// assert_eq!(parse_duration(\"3s\"), Some(Duration::from_secs(3))); ┃ │  7 │<    assert_eq!(parse_duration(\"3s\"), Some(Duration::from_secs(3)));",
                    "│ 11 │>/// assert_eq!(parse_duration(\"2m\"), Some(Duration::from_secs(120))); ┃ │  8 │<    assert_eq!(parse_duration(\"2m\"), Some(Duration::from_secs(120)));",
                    "│    │ ┃ │    │!tests/duration.rs",
                    "│ 12 │>/// assert_eq!(parse_duration(\"3h\"), None); ┃ │ 13 │<    assert_eq!(parse_duration(\"3h\"), None, \"unknown unit\");",
                    "│ 13 │>/// assert_eq!(parse_duration(\"s\"), None); ┃ │ 14 │<    assert_eq!(parse_duration(\"s\"), None, \"missing value\");",
                    "│ 14 │-/// ``` ┃ │    │",
                    "│ 15 │ pub fn parse_duration(text: &str) -> Option<Duration> { ┃ │  4 │ pub fn parse_duration(text: &str) -> Option<Duration> {",
                    "│ 16 │     let unit_start = text.find(|c: char| !c.is_ascii_digit())?; ┃ │  5 │     let unit_start = text.find(|c: char| !c.is_ascii_digit())?;",
                    "│ 17 │     let value: u64 = text[..unit_start].parse().ok()?; ┃ │  6 │     let value: u64 = text[..unit_start].parse().ok()?;",
                    "│    │!src/duration.rs ┃ │    │",
                    "│  6 │</// use relay::duration::parse_duration; ┃ │  1 │>use relay::duration::parse_duration;",
                    "│  7 │</// use std::time::Duration; ┃ │  2 │>use std::time::Duration;",
                    "│    │ ┃ │  3 │+",
                    "│    │ ┃ │  4 │+#[test]",
                    "│    │ ┃ │  5 │+fn parses_each_unit() {",
                    "│    │!src/duration.rs ┃ │    │",
                    "│  9 │</// assert_eq!(parse_duration(\"250ms\"), Some(Duration::from_millis(250))); ┃ │  6 │>    assert_eq!(parse_duration(\"250ms\"), Some(Duration::from_millis(250)));",
                    "│ 10 │</// assert_eq!(parse_duration(\"3s\"), Some(Duration::from_secs(3))); ┃ │  7 │>    assert_eq!(parse_duration(\"3s\"), Some(Duration::from_secs(3)));",
                    "│ 11 │</// assert_eq!(parse_duration(\"2m\"), Some(Duration::from_secs(120))); ┃ │  8 │>    assert_eq!(parse_duration(\"2m\"), Some(Duration::from_secs(120)));",
                    "│    │ ┃ │  9 │+}",
                    "│    │ ┃ │ 10 │+",
                    "│    │ ┃ │ 11 │+#[test]",
                    "│    │ ┃ │ 12 │+fn rejects_unknown_or_missing_parts() {",
                    "│    │!src/duration.rs ┃ │    │",
                    "│ 12 │</// assert_eq!(parse_duration(\"3h\"), None); ┃ │ 13 │>    assert_eq!(parse_duration(\"3h\"), None, \"unknown unit\");",
                    "│ 13 │</// assert_eq!(parse_duration(\"s\"), None); ┃ │ 14 │>    assert_eq!(parse_duration(\"s\"), None, \"missing value\");",
                    "│    │ ┃ │ 15 │+}",
                ],
                &[
                    "│         1 │ use std::time::Duration; ┃ │         1 │ use std::time::Duration;",
                    "│         2 │ ┃ │         2 │",
                    "│         3 │ /// Parses a duration written as a number followed by a unit (`ms`, `s` or `m`). ┃ │         3 │ /// Parses a duration written as a number followed by a unit (`ms`, `s` or `m`).",
                    "│         4 │-/// ┃ │           │",
                    "│         5 │-/// ``` ┃ │           │",
                    "│           │ ┃ │           │!tests/duration.rs",
                    "│         6 │>/// use relay::duration::parse_duration; ┃ │         1 │<use relay::duration::parse_duration;",
                    "│           │ ┃ │           │!src/net/backoff.rs / src/net/connection.rs / tests/duration.rs",
                    "│         7 │>/// use std::time::Duration; ┃ │ 1 / 3 / 2 │<use std::time::Duration;",
                    "│         8 │-/// ┃ │           │",
                    "│           │ ┃ │           │!tests/duration.rs",
                    "│         9 │>/// assert_eq!(parse_duration(\"250ms\"), Some(Duration::from_millis(250))); ┃ │         6 │<    assert_eq!(parse_duration(\"250ms\"), Some(Duration::from_millis(250)));",
                    "│        10 │>/// assert_eq!(parse_duration(\"3s\"), Some(Duration::from_secs(3))); ┃ │         7 │<    assert_eq!(parse_duration(\"3s\"), Some(Duration::from_secs(3)));",
                    "│        11 │>/// assert_eq!(parse_duration(\"2m\"), Some(Duration::from_secs(120))); ┃ │         8 │<    assert_eq!(parse_duration(\"2m\"), Some(Duration::from_secs(120)));",
                    "│           │ ┃ │           │!tests/duration.rs",
                    "│        12 │>/// assert_eq!(parse_duration(\"3h\"), None); ┃ │        13 │<    assert_eq!(parse_duration(\"3h\"), None, \"unknown unit\");",
                    "│        13 │>/// assert_eq!(parse_duration(\"s\"), None); ┃ │        14 │<    assert_eq!(parse_duration(\"s\"), None, \"missing value\");",
                    "│        14 │-/// ``` ┃ │           │",
                    "│        15 │ pub fn parse_duration(text: &str) -> Option<Duration> { ┃ │         4 │ pub fn parse_duration(text: &str) -> Option<Duration> {",
                    "│        16 │     let unit_start = text.find(|c: char| !c.is_ascii_digit())?; ┃ │         5 │     let unit_start = text.find(|c: char| !c.is_ascii_digit())?;",
                    "│        17 │     let value: u64 = text[..unit_start].parse().ok()?; ┃ │         6 │     let value: u64 = text[..unit_start].parse().ok()?;",
                    "│       │!src/duration.rs ┃ │       │",
                    "│     6 │</// use relay::duration::parse_duration; ┃ │     1 │>use relay::duration::parse_duration;",
                    "│       │!src/client.rs / src/net/retry.rs ┃ │       │",
                    "│ 3 / 2 │<use std::time::Duration; ┃ │     2 │>use std::time::Duration;",
                    "│       │!src/duration.rs ┃ │       │",
                    "│     7 │</// use std::time::Duration; ┃ │       │",
                    "│       │ ┃ │     3 │+",
                    "│       │ ┃ │     4 │+#[test]",
                    "│       │ ┃ │     5 │+fn parses_each_unit() {",
                    "│       │!src/duration.rs ┃ │       │",
                    "│     9 │</// assert_eq!(parse_duration(\"250ms\"), Some(Duration::from_millis(250))); ┃ │     6 │>    assert_eq!(parse_duration(\"250ms\"), Some(Duration::from_millis(250)));",
                    "│    10 │</// assert_eq!(parse_duration(\"3s\"), Some(Duration::from_secs(3))); ┃ │     7 │>    assert_eq!(parse_duration(\"3s\"), Some(Duration::from_secs(3)));",
                    "│    11 │</// assert_eq!(parse_duration(\"2m\"), Some(Duration::from_secs(120))); ┃ │     8 │>    assert_eq!(parse_duration(\"2m\"), Some(Duration::from_secs(120)));",
                    "│       │ ┃ │     9 │+}",
                    "│       │ ┃ │    10 │+",
                    "│       │ ┃ │    11 │+#[test]",
                    "│       │ ┃ │    12 │+fn rejects_unknown_or_missing_parts() {",
                    "│       │!src/duration.rs ┃ │       │",
                    "│    12 │</// assert_eq!(parse_duration(\"3h\"), None); ┃ │    13 │>    assert_eq!(parse_duration(\"3h\"), None, \"unknown unit\");",
                    "│    13 │</// assert_eq!(parse_duration(\"s\"), None); ┃ │    14 │>    assert_eq!(parse_duration(\"s\"), None, \"missing value\");",
                    "│       │ ┃ │    15 │+}",
                ],
            ],
        );
    }

    /// A Python doctest moved to a test file, without its `>>>` and `...` prefixes, two of its lines edited.
    #[test]
    fn python_doctest_moved_to_a_test_file_is_moved_without_its_prefixes() {
        assert_eq!(
            moved_lines_rows(&["tools/units.py", "tests/test_units.py"]),
            [
                "│    │ ┃ │  1 │+from tools.units import parse_size",
                "│    │ ┃ │  2 │+",
                "│    │ ┃ │  3 │+",
                "│    │ ┃ │  4 │+def test_each_unit_is_parsed():",
                "│    │!tools/units.py ┃ │    │",
                "│  4 │<    >>> assert parse_size(\"512B\") == 512 ┃ │  5 │>    assert parse_size(\"512B\") == 512",
                "│  5 │<    >>> assert parse_size(\"4KiB\") == 4096 ┃ │  6 │>    assert parse_size(\"4KiB\") == 4096",
                "│  6 │<    >>> assert parse_size(\"2MiB\") == 2 * 1024 * 1024 ┃ │  7 │>    assert parse_size(\"2MiB\") == 2 * 1024 * 1024",
                "│    │ ┃ │  8 │+",
                "│    │ ┃ │  9 │+",
                "│    │ ┃ │ 10 │+def test_sizes_of_several_texts():",
                "│    │!tools/units.py ┃ │    │",
                "│  7 │<    >>> sizes = [parse_size(text) ┃ │ 11 │>    sizes = [parse_size(text)",
                "│  8 │<    ...          for text in [\"1B\", \"1KiB\", \"1MiB\"]] ┃ │ 12 │>             for text in (\"1B\", \"1KiB\", \"1MiB\")]",
                "│  9 │<    >>> assert sizes == [1, 1024, 1024 * 1024] ┃ │ 13 │>    assert sizes == [1, 1024, 1048576]",
                "│  1 │ def parse_size(text): ┃ │  1 │ def parse_size(text):",
                "│  2 │-    \"\"\"Return the number of bytes of `text`, a number followed by `B`, `KiB` or `MiB`. ┃ │  2 │+    \"\"\"Return the number of bytes of `text`, a number followed by `B`, `KiB` or `MiB`.\"\"\"",
                "│  3 │- ┃ │    │",
                "│    │ ┃ │    │!tests/test_units.py",
                "│  4 │>    >>> assert parse_size(\"512B\") == 512 ┃ │  5 │<    assert parse_size(\"512B\") == 512",
                "│  5 │>    >>> assert parse_size(\"4KiB\") == 4096 ┃ │  6 │<    assert parse_size(\"4KiB\") == 4096",
                "│  6 │>    >>> assert parse_size(\"2MiB\") == 2 * 1024 * 1024 ┃ │  7 │<    assert parse_size(\"2MiB\") == 2 * 1024 * 1024",
                "│    │ ┃ │    │!tests/test_units.py",
                "│  7 │>    >>> sizes = [parse_size(text) ┃ │ 11 │<    sizes = [parse_size(text)",
                "│  8 │>    ...          for text in [\"1B\", \"1KiB\", \"1MiB\"]] ┃ │ 12 │<             for text in (\"1B\", \"1KiB\", \"1MiB\")]",
                "│  9 │>    >>> assert sizes == [1, 1024, 1024 * 1024] ┃ │ 13 │<    assert sizes == [1, 1024, 1048576]",
                "│ 10 │-    \"\"\" ┃ │    │",
                "│ 11 │     units = {\"B\": 1, \"KiB\": 1024, \"MiB\": 1024 * 1024} ┃ │  3 │     units = {\"B\": 1, \"KiB\": 1024, \"MiB\": 1024 * 1024}",
                "│ 12 │     value = text.rstrip(\"BKMi\") ┃ │  4 │     value = text.rstrip(\"BKMi\")",
                "│ 13 │     return int(value) * units[text[len(value):]] ┃ │  5 │     return int(value) * units[text[len(value):]]",
            ]
        );
    }

    #[test]
    fn block_moved_from_a_commit_to_another_is_not_moved() {
        let commits = [
            commit_of_files(&[("a.rs", &[(LineKind::Removed, MOVED_LINE)])]),
            commit_of_files(&[("b.rs", &[(LineKind::Added, MOVED_LINE)])]),
        ];
        let theme = Theme::dark();
        let halves = hunk_halves(&commits, &theme);
        assert_eq!(halves[0].0.style.bg, theme.removed_line.bg);
        assert_eq!(halves[1].1.style.bg, theme.added_line.bg);
    }

    /// The rows of `file`, the only displayed file of its revision, shown as `file_folding` says.
    fn folded_file_rows(file: &FileDiff, file_folding: FileFolding, theme: &Theme) -> Vec<Row> {
        let dates = DateDisplay::for_snapshots();
        let folding = RevisionFolding {
            files: BTreeMap::from([(0, file_folding)]),
            ..RevisionFolding::default()
        };
        let mut rows = new_rows(/* width */ 80, theme, &dates);
        rows.folding = &folding;
        rows.file(/* file_index */ 0, file).unwrap();
        rows.rows
    }

    /// The numbers before the change of the lines displayed by `rows`, by displayed hunk.
    fn displayed_before_numbers(rows: &[Row]) -> Vec<Vec<u32>> {
        rows.iter()
            .fold(Vec::new(), |mut hunks: Vec<Vec<u32>>, row| {
                if is_blank(row) || hunks.is_empty() {
                    hunks.push(Vec::new());
                }
                if let Some(number) = row.line_numbers.before {
                    hunks.last_mut().unwrap().push(number.get());
                }
                hunks
            })
            .into_iter()
            .filter(|numbers| !numbers.is_empty())
            .collect()
    }

    #[test]
    fn hidden_file_displays_only_its_name_and_rule_in_the_hidden_content_color() {
        let file = file_with_two_hunks();
        let theme = Theme::dark();
        let hidden = FileFolding { hidden: true, ..FileFolding::default() };
        let rows = folded_file_rows(&file, hidden, &theme);
        let texts: Vec<_> = rows.iter().map(text_of_row).collect();
        assert_eq!(
            texts,
            [
                (String::new(), String::new()),
                ("a.txt".to_string(), String::new()),
                (String::new(), String::new())
            ]
        );
        let Content::Text(name) = &rows[1].content else {
            panic!("the name is a text");
        };
        assert_eq!(style_in(name, "a.txt"), theme.hidden_content);
        assert_eq!(rows[2].content, Content::Rule(theme.hidden_content));
    }

    /// The separation lines of the rows of a commit, above and below it, both displayed as
    /// `separator` says.
    fn separation_lines(separator: Separator, theme: &Theme) -> (Content, Content) {
        let folding = RevisionFolding {
            separator_above: Some(separator),
            separator_below: Some(separator),
            ..RevisionFolding::default()
        };
        let dates = DateDisplay::for_snapshots();
        let mut rows = new_rows(/* width */ 80, theme, &dates);
        rows.folding = &folding;
        let commit = Revision::Commit(fake::small());
        rows.revision(&commit).unwrap();
        let rows = rows.rows;
        (
            rows.first().unwrap().content.clone(),
            rows.last().unwrap().content.clone(),
        )
    }

    #[test]
    fn separation_lines_of_the_hideable_groups_have_the_hidden_revisions_separator_color() {
        let theme = Theme::dark();
        let group_line = Content::Rule(theme.hidden_revisions_separator);
        assert_eq!(
            separation_lines(Separator::Group, &theme),
            (group_line.clone(), group_line)
        );
        let separator = Content::Rule(theme.revision_separator);
        assert_eq!(
            separation_lines(Separator::Plain, &theme),
            (separator.clone(), separator)
        );
    }

    #[test]
    fn extra_context_lines_are_displayed_around_their_hunk() {
        let file = file_with_two_hunks();
        let extra_contexts = BTreeMap::from([
            (0, ExtraContext { above: 2, below: 0 }),
            (1, ExtraContext { above: 0, below: 4 }),
        ]);
        let rows = folded_file_rows(
            &file,
            FileFolding { hidden: false, extra_contexts },
            &Theme::monochrome(),
        );
        assert_eq!(
            displayed_before_numbers(&rows),
            [(5..=13).collect::<Vec<_>>(), (27..=37).collect::<Vec<_>>()]
        );
        // The extra lines are unchanged lines, numbered in both versions.
        assert_eq!(
            row_starting_with(&rows, "│  5 │"),
            ("│  5 │ line 5".to_string(), "│  5 │ line 5".to_string())
        );
    }

    #[test]
    fn hunks_whose_extra_context_lines_meet_are_displayed_as_one() {
        let file = file_with_two_hunks();
        let extra_contexts = BTreeMap::from([
            (0, ExtraContext { above: 0, below: 10 }),
            (1, ExtraContext { above: 6, below: 0 }),
        ]);
        let rows = folded_file_rows(
            &file,
            FileFolding { hidden: false, extra_contexts },
            &Theme::monochrome(),
        );
        assert_eq!(
            displayed_before_numbers(&rows),
            [(7..=33).collect::<Vec<_>>()]
        );
    }

    /// The rows of the revision displaying only `file`, its file 0.
    fn single_file_rows(file: &FileDiff) -> DisplayedRows {
        let mut commit = short_commit();
        commit.files = vec![file.clone()];
        DisplayedRows::new(vec![commit_rows(
            &commit,
            /* width */ 80,
            &Theme::monochrome(),
        )])
    }

    #[test]
    fn fold_targets_are_the_file_names_and_the_hunks() {
        let rows = single_file_rows(&file_with_two_hunks());
        let name_row_index = (0..rows.len())
            .find(|&index| text_of_row(&rows[index]).0 == "a.txt")
            .unwrap();
        let file_name = FoldTarget::FileName { revision_index: 0, file_index: 0 };
        assert_eq!(fold_target(&rows, name_row_index), Some(file_name.clone()));
        // The rule below the name.
        assert_eq!(fold_target(&rows, name_row_index + 1), Some(file_name));
        // The header is not in a file.
        assert_eq!(fold_target(&rows, 0), None);
        let blank_row_index = (name_row_index + 2..rows.len())
            .find(|&index| is_blank(&rows[index]))
            .unwrap();
        let first_hunk = (name_row_index + 2)..=(blank_row_index - 1);
        for row_index in first_hunk.clone() {
            assert_eq!(
                fold_target(&rows, row_index),
                Some(FoldTarget::Hunk {
                    revision_index: 0,
                    file_index: 0,
                    displayed_hunk_index: 0,
                    row_indexes: first_hunk.clone(),
                })
            );
        }
        // The blank row between the hunks.
        assert_eq!(fold_target(&rows, blank_row_index), None);
        assert!(matches!(
            fold_target(&rows, blank_row_index + 1),
            Some(FoldTarget::Hunk { displayed_hunk_index: 1, .. })
        ));
    }

    #[test]
    fn row_key_finds_the_same_line_once_rows_are_inserted_above() {
        let file = file_with_two_hunks();
        let rows = single_file_rows(&file);
        let row_index = (0..rows.len())
            .find(|&index| rows[index].line_numbers.before.map(|number| number.get()) == Some(30))
            .unwrap();
        let key = row_key(&rows, row_index).unwrap();
        let mut commit = short_commit();
        let mut expanded = file.clone();
        // A line inserted above the hunks.
        expanded.hunks[0]
            .lines
            .insert(0, line(LineKind::Unchanged, "line 6"));
        expanded.hunks[0].before_first_line -= 1;
        expanded.hunks[0].after_first_line -= 1;
        commit.files = vec![expanded];
        let new_rows = DisplayedRows::new(vec![commit_rows(
            &commit,
            /* width */ 80,
            &Theme::monochrome(),
        )]);
        assert_eq!(
            find_row_key(&new_rows, key, /* towards */ None),
            Some(row_index + 1)
        );
    }

    #[test]
    fn row_key_of_a_hidden_line_finds_the_nearest_line_towards_the_changes() {
        let file = file_with_two_hunks();
        let extra_contexts = BTreeMap::from([(0, ExtraContext { above: 3, below: 0 })]);
        let expanded = single_file_rows_folded(&file, extra_contexts);
        let row_of_line = |rows: &DisplayedRows, number: u32| {
            (0..rows.len())
                .find(|&index| {
                    rows[index].line_numbers.before.map(|number| number.get()) == Some(number)
                })
                .unwrap()
        };
        // The line 5 is one of the extra lines above the first hunk.
        let key = row_key(&expanded, row_of_line(&expanded, 5)).unwrap();
        let rows = single_file_rows(&file);
        assert_eq!(
            find_row_key(&rows, key, Some(Edge::Top)),
            Some(row_of_line(&rows, 7))
        );
    }

    /// The rows of the revision displaying only `file`, its file 0, with `extra_contexts`.
    fn single_file_rows_folded(
        file: &FileDiff,
        extra_contexts: BTreeMap<usize, ExtraContext>,
    ) -> DisplayedRows {
        let mut commit = short_commit();
        commit.files = vec![file.clone()];
        let theme = Theme::monochrome();
        let dates = DateDisplay::for_snapshots();
        let folding = RevisionFolding {
            files: BTreeMap::from([(0, FileFolding { hidden: false, extra_contexts })]),
            ..RevisionFolding::default()
        };
        let mut rows = new_rows(/* width */ 80, &theme, &dates);
        rows.folding = &folding;
        let revision = Revision::Commit(commit);
        rows.revision(&revision).unwrap();
        DisplayedRows::new(vec![rows.rows])
    }
}
