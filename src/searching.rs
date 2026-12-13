//! The search while reedi runs: the line the pattern is typed in, the search of the revisions in
//! the background, and the rows the matches start on.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::iter;
use std::ops::Range;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::sync::mpsc::Receiver;
use std::thread::Scope;
use std::time::Duration;

use ratatui::crossterm::event::KeyCode;
use ratatui::crossterm::event::KeyEvent;
use ratatui::crossterm::event::KeyModifiers;
use ratatui::style::Color;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui_textarea::CursorMove;
use ratatui_textarea::TextArea;
use unicode_width::UnicodeWidthStr;

use crate::date::DateDisplay;
use crate::folding::Foldings;
use crate::folding::RevisionFolding;
use crate::model::Revisions;
use crate::search;
use crate::search::Direction;
use crate::search::HistoryEntry;
use crate::search::Match;
use crate::search::Pattern;
use crate::theme::Theme;
use crate::view;
use crate::view::DisplayedRows;
use crate::view::Half;
use crate::view::PairsCache;
use crate::view::Row;
use crate::view::SearchMark;
use crate::view::SearchMarks;

/// How long the search waits for a revision to be loaded before checking it again.
const LOADING_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// The bits of an ASCII letter kept in its control character (`ctrl+a` is `\x01`).
const CONTROL_CHARACTER_MASK: u8 = 0x1f;

/// What a key does to the search line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineChange {
    /// The pattern is changed.
    Edited,
    /// Nothing, or only the cursor moved.
    Unchanged,
    /// `enter`: the pattern is searched.
    Accepted,
    /// `escape`: the search is cancelled.
    Cancelled,
}

/// The line of the status bar a pattern is typed in, with the editing keys of readline.
#[derive(Debug)]
pub struct SearchLine {
    area: TextArea<'static>,
    pub direction: Direction,
    /// The patterns of the history, the oldest first.
    history: Vec<HistoryEntry>,
    /// The index in [`Self::history`] of the pattern displayed, `None` for the typed one.
    history_index: Option<usize>,
    /// The pattern typed before the history was browsed.
    typed: String,
    /// What the next key does instead of what it usually does.
    pending: Option<Pending>,
}

/// A key waiting for the next one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pending {
    /// `ctrl+v`: the character of the next key is inserted (a control character for `ctrl` and a
    /// letter, a tab for `tab`).
    QuotedInsert,
    /// `ctrl+]`: the cursor goes to the next occurrence of the next character.
    CharacterSearch,
}

/// Whether `c` is part of a word, for the keys moving by words like readline.
fn is_word_character(c: char) -> bool {
    c.is_alphanumeric()
}

impl SearchLine {
    /// An empty search line for a search in `direction`, whose history is `history` (the oldest
    /// first).
    pub fn new(direction: Direction, history: Vec<HistoryEntry>) -> Self {
        Self {
            area: TextArea::default(),
            direction,
            history,
            history_index: None,
            typed: String::new(),
            pending: None,
        }
    }

    /// The pattern.
    pub fn text(&self) -> &str {
        &self.area.lines()[0]
    }

    /// The position of the cursor in the pattern, in characters.
    fn cursor(&self) -> usize {
        self.area.cursor().1
    }

    /// The position of the cursor in the pattern, in bytes.
    fn cursor_byte(&self) -> usize {
        let text = self.text();
        text.char_indices()
            .nth(self.cursor())
            .map_or(text.len(), |(byte, _)| byte)
    }

    /// Replace the pattern by `text`, with the cursor on its character `cursor`, keeping what is
    /// yanked.
    fn replace(&mut self, text: &str, cursor: usize) {
        let yanked = self.area.yank_text();
        self.area.move_cursor(CursorMove::Head);
        self.area.delete_line_by_end();
        self.area.insert_str(text);
        self.area.move_cursor(CursorMove::Jump(
            0,
            u16::try_from(cursor).unwrap_or(u16::MAX),
        ));
        self.area.set_yank_text(yanked);
    }

    /// Insert `text` at the cursor, each of its line breaks replaced by a space, like a pasted
    /// text.
    pub fn paste(&mut self, text: &str) {
        self.area
            .insert_str(text.replace("\r\n", " ").replace(['\r', '\n'], " "));
    }

    /// Display the pattern of the history at `index`, `None` for the typed one.
    fn browse_history(&mut self, index: Option<usize>) -> LineChange {
        if index == self.history_index {
            return LineChange::Unchanged;
        }
        if self.history_index.is_none() {
            self.typed = self.text().to_string();
        }
        self.history_index = index;
        let text = match index {
            Some(index) => self.history[index].pattern.clone(),
            None => self.typed.clone(),
        };
        self.replace(&text, text.chars().count());
        LineChange::Edited
    }

    /// The characters of the pattern, and the position of the cursor in them.
    fn chars(&self) -> (Vec<char>, usize) {
        (self.text().chars().collect(), self.cursor())
    }

    /// The position the cursor goes to after the end of the word under it or after it.
    fn word_end(chars: &[char], cursor: usize) -> usize {
        let start = cursor
            + chars[cursor..]
                .iter()
                .take_while(|&&c| !is_word_character(c))
                .count();
        start
            + chars[start..]
                .iter()
                .take_while(|&&c| is_word_character(c))
                .count()
    }

    /// Apply `key` to the pattern, like readline in emacs mode does, and return what it changes.
    pub fn apply(&mut self, key: KeyEvent) -> LineChange {
        let before = self.text().to_string();
        let change = self.apply_key(key);
        match change {
            LineChange::Unchanged if self.text() != before => LineChange::Edited,
            _ => change,
        }
    }

    /// Like [`Self::apply()`], but [`LineChange::Unchanged`] when the pattern is edited.
    fn apply_key(&mut self, key: KeyEvent) -> LineChange {
        if let Some(pending) = self.pending.take() {
            let c = match key.code {
                KeyCode::Char(c)
                    if key.modifiers.contains(KeyModifiers::CONTROL) && c.is_ascii_alphabetic() =>
                {
                    char::from(c.to_ascii_uppercase() as u8 & CONTROL_CHARACTER_MASK)
                }
                KeyCode::Char(c) => c,
                KeyCode::Tab => '\t',
                _ => return LineChange::Unchanged,
            };
            match pending {
                Pending::QuotedInsert => self.area.insert_char(c),
                Pending::CharacterSearch => {
                    let (chars, cursor) = self.chars();
                    if let Some(offset) = chars.iter().skip(cursor + 1).position(|&next| next == c)
                    {
                        self.replace(&chars.iter().collect::<String>(), cursor + 1 + offset);
                    }
                }
            }
            return LineChange::Unchanged;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let (chars, cursor) = self.chars();
        match (key.code, ctrl, alt) {
            (KeyCode::Enter, false, false) | (KeyCode::Char('m' | 'j'), true, false) => {
                return LineChange::Accepted;
            }
            (KeyCode::Esc, false, false) | (KeyCode::Char('c' | 'g'), true, false) => {
                return LineChange::Cancelled;
            }
            (KeyCode::Up, false, false) | (KeyCode::Char('p'), true, false) => {
                let index = match self.history_index {
                    Some(index) => Some(index.saturating_sub(1)),
                    None => self.history.len().checked_sub(1),
                };
                return self.browse_history(index);
            }
            (KeyCode::Down, false, false) | (KeyCode::Char('n'), true, false) => {
                let index = self
                    .history_index
                    .map(|index| index + 1)
                    .filter(|&index| index < self.history.len());
                return self.browse_history(index);
            }
            (KeyCode::Char('<'), _, true) => {
                let index = if self.history.is_empty() {
                    None
                } else {
                    Some(0)
                };
                return self.browse_history(index);
            }
            (KeyCode::Char('>'), _, true) => return self.browse_history(None),
            (KeyCode::Char('v'), true, false) => self.pending = Some(Pending::QuotedInsert),
            (KeyCode::Char(']'), true, false) => self.pending = Some(Pending::CharacterSearch),
            (KeyCode::Char(c), false, false) => self.area.insert_char(c),
            (KeyCode::Backspace, false, false) | (KeyCode::Char('h'), true, false) => {
                self.area.delete_char();
            }
            (KeyCode::Delete, false, false) | (KeyCode::Char('d'), true, false) => {
                self.area.delete_next_char();
            }
            (KeyCode::Left, false, false) | (KeyCode::Char('b'), true, false) => {
                self.area.move_cursor(CursorMove::Back);
            }
            (KeyCode::Right, false, false) | (KeyCode::Char('f'), true, false) => {
                self.area.move_cursor(CursorMove::Forward);
            }
            (KeyCode::Home, false, false) | (KeyCode::Char('a'), true, false) => {
                self.area.move_cursor(CursorMove::Head);
            }
            (KeyCode::End, false, false) | (KeyCode::Char('e'), true, false) => {
                self.area.move_cursor(CursorMove::End);
            }
            (KeyCode::Char('k'), true, false) => {
                self.area.delete_line_by_end();
            }
            (KeyCode::Char('u'), true, false) => {
                self.area.delete_line_by_head();
            }
            (KeyCode::Char('y'), true, false) => {
                self.area.paste();
            }
            (KeyCode::Char('_' | '7'), true, false) => {
                self.area.undo();
            }
            (KeyCode::Char('b'), false, true) | (KeyCode::Left, true, false) => {
                self.area.move_cursor(CursorMove::WordBack);
            }
            (KeyCode::Char('f'), false, true) | (KeyCode::Right, true, false) => {
                let end = Self::word_end(&chars, cursor);
                self.area
                    .move_cursor(CursorMove::Jump(0, u16::try_from(end).unwrap_or(u16::MAX)));
            }
            (KeyCode::Backspace, false, true) => {
                self.area.delete_word();
            }
            (KeyCode::Char('d'), false, true) => {
                let end = Self::word_end(&chars, cursor);
                self.area.delete_str(end - cursor);
            }
            // The whitespace before the cursor, then the characters up to the previous whitespace.
            (KeyCode::Char('w'), true, false) => {
                let spaces = chars[..cursor]
                    .iter()
                    .rev()
                    .take_while(|c| c.is_whitespace())
                    .count();
                let word = chars[..cursor - spaces]
                    .iter()
                    .rev()
                    .take_while(|c| !c.is_whitespace())
                    .count();
                let len = spaces + word;
                for _ in 0..len {
                    self.area.move_cursor(CursorMove::Back);
                }
                self.area.delete_str(len);
            }
            // The characters before the cursor and under it are swapped, the cursor moving
            // forward; at the end of the pattern, the last two characters.
            (KeyCode::Char('t'), true, false) if chars.len() >= 2 && cursor > 0 => {
                let position = cursor.min(chars.len() - 1);
                let mut chars = chars;
                chars.swap(position - 1, position);
                self.replace(&chars.iter().collect::<String>(), position + 1);
            }
            (KeyCode::Char(case @ ('u' | 'l' | 'c')), false, true) => {
                let end = Self::word_end(&chars, cursor);
                let word: String = chars[cursor..end].iter().collect();
                let changed = match case {
                    'u' => word.to_uppercase(),
                    'l' => word.to_lowercase(),
                    _ => {
                        let first = word.char_indices().find(|(_, c)| is_word_character(*c));
                        match first {
                            Some((index, c)) => {
                                let rest = &word[index + c.len_utf8()..];
                                format!(
                                    "{}{}{}",
                                    &word[..index],
                                    c.to_uppercase(),
                                    rest.to_lowercase()
                                )
                            }
                            None => word.clone(),
                        }
                    }
                };
                let text: String = chars[..cursor].iter().collect::<String>()
                    + &changed
                    + &chars[end..].iter().collect::<String>();
                self.replace(&text, cursor + changed.chars().count());
            }
            // The whitespace around the cursor is deleted.
            (KeyCode::Char('\\'), false, true) => {
                let before = chars[..cursor]
                    .iter()
                    .rev()
                    .take_while(|c| c.is_whitespace())
                    .count();
                let after = chars[cursor..]
                    .iter()
                    .take_while(|c| c.is_whitespace())
                    .count();
                let text: String = chars[..cursor - before]
                    .iter()
                    .chain(&chars[cursor + after..])
                    .collect();
                self.replace(&text, cursor - before);
            }
            // The word before the cursor and the one after it are swapped.
            (KeyCode::Char('t'), false, true) => {
                let second_end = Self::word_end(&chars, cursor);
                let second_start = second_end
                    - chars[..second_end]
                        .iter()
                        .rev()
                        .take_while(|&&c| is_word_character(c))
                        .count();
                let first_end = second_start
                    - chars[..second_start]
                        .iter()
                        .rev()
                        .take_while(|&&c| !is_word_character(c))
                        .count();
                let first_start = first_end
                    - chars[..first_end]
                        .iter()
                        .rev()
                        .take_while(|&&c| is_word_character(c))
                        .count();
                if first_start < first_end && second_start < second_end {
                    let part = |range: Range<usize>| chars[range].iter().collect::<String>();
                    let text = part(0..first_start)
                        + &part(second_start..second_end)
                        + &part(first_end..second_start)
                        + &part(first_start..first_end)
                        + &part(second_end..chars.len());
                    self.replace(&text, second_end);
                }
            }
            _ => {}
        }
        LineChange::Unchanged
    }
}

/// What the search reads.
#[derive(Clone, Copy)]
pub struct SearchInputs<'env> {
    pub revisions: &'env Revisions,
    pub foldings: &'env Foldings,
    pub pairs_cache: &'env PairsCache,
    pub theme: &'env Theme,
    pub dates: &'env DateDisplay,
}

/// The matches of a revision, found in the background.
struct FoundMatches {
    revision_index: usize,
    /// What was shown of the revision when it was searched.
    folding: Arc<RevisionFolding>,
    matches: Vec<Match>,
}

/// The work of a [`SearchJob`] not started yet.
#[derive(Default)]
struct SearchTasks {
    /// The revisions to search, in order.
    revision_indexes: VecDeque<usize>,
    /// The revision the job waits for, until it is loaded.
    waiting_for: Option<usize>,
}

/// The work shared with the thread of a [`SearchJob`].
struct SearchQueue {
    tasks: Mutex<SearchTasks>,
    /// Notified when a task is added, or when the job is dropped.
    changed: Condvar,
    cancellation: AtomicBool,
}

impl SearchQueue {
    fn lock_tasks(&self) -> MutexGuard<'_, SearchTasks> {
        self.tasks
            .lock()
            .expect("no thread panics while holding the lock")
    }

    /// Take the next revision to search, once it is loaded in `revisions`, unless `foldings` hide
    /// it. `None` once the job is dropped.
    fn take_next(&self, revisions: &Revisions, foldings: &Foldings) -> Option<usize> {
        let mut tasks = self.lock_tasks();
        loop {
            if self.cancellation.load(Ordering::Relaxed) {
                return None;
            }
            match tasks.revision_indexes.front() {
                Some(&revision_index)
                    if foldings.get(revision_index).hidden
                        || revisions.get(revision_index).is_some() =>
                {
                    tasks.waiting_for = None;
                    tasks.revision_indexes.pop_front();
                    return Some(revision_index);
                }
                Some(&revision_index) => {
                    tasks.waiting_for = Some(revision_index);
                    tasks = self
                        .changed
                        .wait_timeout(tasks, LOADING_POLL_INTERVAL)
                        .expect("no thread panics while holding the lock")
                        .0;
                }
                None => {
                    tasks = self
                        .changed
                        .wait(tasks)
                        .expect("no thread panics while holding the lock");
                }
            }
        }
    }
}

/// The search of a pattern in the revisions, in a thread. Dropping it cancels it.
struct SearchJob {
    queue: Arc<SearchQueue>,
    found: Receiver<FoundMatches>,
}

impl SearchJob {
    /// Start searching `pattern` in the revisions of `inputs` in a thread of `scope`, in the order
    /// of `revision_indexes`.
    fn spawn<'scope, 'env>(
        scope: &'scope Scope<'scope, 'env>,
        inputs: SearchInputs<'env>,
        pattern: Arc<Pattern>,
        revision_indexes: VecDeque<usize>,
    ) -> Self {
        let queue = Arc::new(SearchQueue {
            tasks: Mutex::new(SearchTasks { revision_indexes, waiting_for: None }),
            changed: Condvar::new(),
            cancellation: AtomicBool::new(false),
        });
        let (sender, found) = mpsc::channel();
        let thread_queue = Arc::clone(&queue);
        scope.spawn(move || {
            while let Some(revision_index) =
                thread_queue.take_next(inputs.revisions, inputs.foldings)
            {
                let folding = inputs.foldings.get(revision_index);
                let matches = if folding.hidden {
                    Vec::new()
                } else if let Some(revision) = inputs.revisions.get(revision_index) {
                    let runs = view::revision_texts(
                        revision,
                        revision_index,
                        &folding,
                        inputs.pairs_cache,
                        inputs.theme,
                        inputs.dates,
                    );
                    match pattern.matches(&runs, &thread_queue.cancellation) {
                        Some(matches) => matches,
                        None => return,
                    }
                } else {
                    // Shown since it was taken: it waits for its loading.
                    thread_queue
                        .lock_tasks()
                        .revision_indexes
                        .push_front(revision_index);
                    continue;
                };
                // The job may have been dropped.
                let _ = sender.send(FoundMatches { revision_index, folding, matches });
            }
        });
        Self { queue, found }
    }

    /// Search the revision `revision_index` next.
    fn search_first(&self, revision_index: usize) {
        let mut tasks = self.queue.lock_tasks();
        if tasks.revision_indexes.front() == Some(&revision_index) {
            return;
        }
        tasks
            .revision_indexes
            .retain(|&index| index != revision_index);
        tasks.revision_indexes.push_front(revision_index);
        self.queue.changed.notify_all();
    }

    /// The revision the job waits for, until it is loaded.
    fn waiting_for(&self) -> Option<usize> {
        self.queue.lock_tasks().waiting_for
    }
}

impl Drop for SearchJob {
    fn drop(&mut self) {
        self.queue.cancellation.store(true, Ordering::Relaxed);
        self.queue.changed.notify_all();
    }
}

/// The matches of a revision.
struct RevisionMatches {
    /// What was shown of the revision when it was searched.
    folding: Arc<RevisionFolding>,
    matches: Vec<Match>,
    /// The rows the matches start on, relative to the first row of the revision, with the version
    /// of the rows (see [`DisplayedRows::version()`]).
    start_rows: Option<(u64, Vec<usize>)>,
    /// By line, the highlighted ranges of its halves, with the index of their match.
    by_line: BTreeMap<usize, Vec<(Half, Range<usize>, usize)>>,
}

impl RevisionMatches {
    fn new(folding: Arc<RevisionFolding>, matches: Vec<Match>) -> Self {
        let mut by_line: BTreeMap<usize, Vec<_>> = BTreeMap::new();
        for (match_index, found) in matches.iter().enumerate() {
            for (line_index, half, range) in &found.ranges {
                by_line
                    .entry(*line_index)
                    .or_default()
                    .push((*half, range.clone(), match_index));
            }
        }
        Self {
            folding,
            matches,
            start_rows: None,
            by_line,
        }
    }

    /// The rows the matches start on, relative to the first row of the revision, whose rows are
    /// `rows`, of version `version`.
    fn start_rows(&mut self, rows: &[Row], version: u64) -> &[usize] {
        if self
            .start_rows
            .as_ref()
            .is_none_or(|(known, _)| *known != version)
        {
            let start_rows = self
                .matches
                .iter()
                .map(|found| {
                    let point = found.start;
                    let first = rows.partition_point(|row| row.line_index < point.line_index);
                    let end = rows.partition_point(|row| row.line_index <= point.line_index);
                    // The last row of the line displaying its half from a position at most the
                    // start; the next line if it isn't displayed.
                    rows[first..end]
                        .iter()
                        .rposition(|row| {
                            row.offset(point.half)
                                .is_some_and(|offset| offset <= point.offset)
                        })
                        .map_or(first, |index| first + index)
                        .min(rows.len().saturating_sub(1))
                })
                .collect();
            self.start_rows = Some((version, start_rows));
        }
        &self.start_rows.as_ref().expect("they were just computed").1
    }

    /// The number of lines the matches start on: the number of stops until the rows are known.
    fn start_lines_count(&self) -> usize {
        self.matches
            .iter()
            .map(|found| found.start.line_index)
            .collect::<BTreeSet<_>>()
            .len()
    }
}

/// The search of a pattern in the revisions, and its matches found so far.
pub struct Search {
    /// The pattern as typed.
    pub typed: String,
    pub direction: Direction,
    job: SearchJob,
    /// By revision, its matches, once it is searched.
    revisions: Vec<Option<RevisionMatches>>,
    /// Whether the matches are highlighted and counted.
    pub is_shown: bool,
}

impl Search {
    /// Start searching `pattern`, typed as `typed`, in `direction`, in the revisions of `inputs`
    /// in a thread of `scope`: from the revision `revision_index`, the revisions in `direction`,
    /// then the others.
    pub fn start<'scope, 'env>(
        scope: &'scope Scope<'scope, 'env>,
        inputs: SearchInputs<'env>,
        pattern: Arc<Pattern>,
        typed: String,
        direction: Direction,
        revision_index: usize,
    ) -> Self {
        let revisions_count = inputs.revisions.len();
        let revision_index = revision_index.min(revisions_count.saturating_sub(1));
        let revision_indexes = match direction {
            Direction::Forward => (revision_index..revisions_count)
                .chain((0..revision_index).rev())
                .collect(),
            Direction::Backward => (0..=revision_index)
                .rev()
                .chain(revision_index + 1..revisions_count)
                .collect(),
        };
        let job = SearchJob::spawn(scope, inputs, pattern, revision_indexes);
        Self {
            typed,
            direction,
            job,
            revisions: (0..revisions_count).map(|_| None).collect(),
            is_shown: true,
        }
    }

    /// Take the matches found in the background, and search again the revisions whose folding
    /// changed in `foldings` since they were searched.
    pub fn poll(&mut self, foldings: &Foldings) {
        while let Ok(found) = self.job.found.try_recv() {
            if foldings.is_current(found.revision_index, &found.folding) {
                self.revisions[found.revision_index] =
                    Some(RevisionMatches::new(found.folding, found.matches));
            } else {
                self.job.search_first(found.revision_index);
            }
        }
        for revision_index in 0..self.revisions.len() {
            if self.revisions[revision_index]
                .as_ref()
                .is_some_and(|matches| !foldings.is_current(revision_index, &matches.folding))
            {
                self.revisions[revision_index] = None;
                self.job.search_first(revision_index);
            }
        }
    }

    /// Whether revisions are still searched.
    pub fn is_busy(&self) -> bool {
        self.revisions.iter().any(Option::is_none)
    }

    /// The revision the search waits for, until it is loaded.
    pub fn waiting_for(&self) -> Option<usize> {
        self.job.waiting_for()
    }

    /// Whether the revision `revision_index` is searched. If it isn't, it is searched next.
    pub fn is_searched_or_searched_next(&self, revision_index: usize) -> bool {
        let is_searched = self.revisions[revision_index].is_some();
        if !is_searched {
            self.job.search_first(revision_index);
        }
        is_searched
    }

    /// Whether the revision `revision_index` is searched and has matches.
    pub fn has_matches(&self, revision_index: usize) -> bool {
        self.revisions[revision_index]
            .as_ref()
            .is_some_and(|matches| !matches.matches.is_empty())
    }

    /// Whether a revision searched has a match.
    pub fn has_some_match(&self) -> bool {
        self.revisions
            .iter()
            .flatten()
            .any(|matches| !matches.matches.is_empty())
    }

    /// The rows of `rows` where the matches of the revision `revision_index` start, in order,
    /// once it is searched and its rows are built.
    pub fn stops(&mut self, rows: &DisplayedRows, revision_index: usize) -> Option<Vec<usize>> {
        if !rows.is_built(revision_index) {
            return None;
        }
        let matches = self.revisions[revision_index].as_mut()?;
        let start = rows.revision_start(revision_index);
        let start_rows = matches.start_rows(
            rows.revision_rows(revision_index),
            rows.version(revision_index),
        );
        let stops: BTreeSet<_> = start_rows.iter().map(|row| start + row).collect();
        Some(stops.into_iter().collect())
    }

    /// The number of the stop on the row `cursor` of `rows` among all the stops, and their number,
    /// `x/y`, followed by `…` until the rows of all the revisions with matches are built and all
    /// the revisions are searched. `None` unless the matches are shown and the cursor is on a
    /// stop.
    pub fn match_count(&mut self, rows: &DisplayedRows, cursor: usize) -> Option<String> {
        if !self.is_shown {
            return None;
        }
        let cursor_revision_index = rows.get(cursor)?.revision_index;
        let (mut stops_count, mut stops_before_count) = (0, 0);
        let mut is_cursor_on_stop = false;
        let mut is_final = true;
        for revision_index in 0..self.revisions.len() {
            let Some(matches) = &self.revisions[revision_index] else {
                is_final = false;
                continue;
            };
            if matches.matches.is_empty() {
                continue;
            }
            let start_lines_count = matches.start_lines_count();
            let count = match self.stops(rows, revision_index) {
                Some(stops) => {
                    if revision_index == cursor_revision_index {
                        is_cursor_on_stop = stops.contains(&cursor);
                        stops_before_count += stops.iter().filter(|&&row| row < cursor).count();
                    }
                    stops.len()
                }
                None => {
                    is_final = false;
                    start_lines_count
                }
            };
            if revision_index < cursor_revision_index {
                stops_before_count += count;
            }
            stops_count += count;
        }
        if !is_cursor_on_stop {
            return None;
        }
        let ellipsis = if is_final { "" } else { "…" };
        Some(format!(
            "{}/{stops_count}{ellipsis}",
            stops_before_count + 1
        ))
    }

    /// The highlighted parts of the lines of the rows `row_indexes` of `rows`, the matches
    /// starting on the row `cursor` being current. Empty unless the matches are shown.
    pub fn marks(
        &mut self,
        rows: &DisplayedRows,
        row_indexes: Range<usize>,
        cursor: usize,
    ) -> SearchMarks {
        let mut marks = SearchMarks::new();
        if !self.is_shown {
            return marks;
        }
        for row_index in row_indexes {
            let Some(row) = rows.get(row_index) else {
                break;
            };
            let revision_index = row.revision_index;
            let start = rows.revision_start(revision_index);
            let version = rows.version(revision_index);
            let Some(matches) = self.revisions[revision_index].as_mut() else {
                continue;
            };
            if !matches.by_line.contains_key(&row.line_index) {
                continue;
            }
            let start_rows = matches
                .start_rows(rows.revision_rows(revision_index), version)
                .to_vec();
            let row_marks: Vec<_> = matches.by_line[&row.line_index]
                .iter()
                .map(|(half, range, match_index)| SearchMark {
                    half: *half,
                    range: range.clone(),
                    is_current: start + start_rows[*match_index] == cursor,
                })
                .collect();
            marks.insert(row_index, row_marks);
        }
        marks
    }
}

/// The colors of the typed pattern `typed`, by byte: `keyword` for its prefixes, then those of
/// its pattern `pattern`, if any, from the colors `regex_colors` gives to a regular expression (see
/// [`typed_colors()`]).
pub fn pattern_colors(
    typed: &str,
    pattern: Option<&Pattern>,
    keyword: Option<Color>,
    regex_colors: impl FnOnce(&str) -> Vec<(Range<usize>, Color)>,
) -> Vec<(Range<usize>, Style)> {
    let prefixes_len = search::prefixes_len(typed);
    let prefixes = keyword
        .filter(|_| prefixes_len > 0)
        .map(|color| (0..prefixes_len, Style::new().fg(color)));
    let body = pattern.map_or_else(Vec::new, |pattern| {
        let (regex, _) = pattern.regex();
        typed_colors(pattern, &regex_colors(regex))
    });
    prefixes.into_iter().chain(body).collect()
}

/// The colors of the typed pattern of `pattern`, from `regex_colors`, those of the bytes of its
/// regular expression (see [`Pattern::regex()`]).
pub fn typed_colors(
    pattern: &Pattern,
    regex_colors: &[(Range<usize>, Color)],
) -> Vec<(Range<usize>, Style)> {
    let (_, origins) = pattern.regex();
    let mut colors: Vec<(Range<usize>, Style)> = Vec::new();
    for (range, color) in regex_colors {
        let style = Style::new().fg(*color);
        for &typed in origins[range.clone()].iter().flatten() {
            match colors.last_mut() {
                Some((last, last_style)) if last.end == typed && *last_style == style => {
                    last.end += 1;
                }
                _ => colors.push((typed..typed + 1, style)),
            }
        }
    }
    colors
}

/// The search line, displayed after the mode: `? ` for a backward search, the pattern, colored by
/// `pattern_colors` (by byte of the pattern) with a space after its prefixes, then the parts of
/// `pattern` searched as text and why, in the error style of `theme`; and the column of the
/// cursor in it, after the space when it is at the end of the prefixes.
pub fn search_line_content(
    line: &SearchLine,
    pattern: Option<&Pattern>,
    pattern_colors: &[(Range<usize>, Style)],
    theme: &Theme,
) -> (Line<'static>, usize) {
    let text = line.text();
    let header = match line.direction {
        Direction::Forward => "",
        Direction::Backward => "? ",
    };
    let prefixes_len = search::prefixes_len(text);
    let mut boundaries: Vec<_> = [0, prefixes_len, text.len()]
        .into_iter()
        .chain(
            pattern_colors
                .iter()
                .flat_map(|(range, _)| [range.start, range.end]),
        )
        .filter(|&boundary| boundary <= text.len() && text.is_char_boundary(boundary))
        .collect();
    boundaries.sort_unstable();
    boundaries.dedup();
    let mut spans: Vec<_> = iter::once(Span::raw(header))
        .chain(boundaries.windows(2).flat_map(|bounds| {
            let style = pattern_colors
                .iter()
                .find(|(range, _)| range.contains(&bounds[0]))
                .map_or(Style::new(), |(_, style)| *style);
            let span = Span::styled(text[bounds[0]..bounds[1]].to_string(), style);
            let space = if bounds[1] == prefixes_len {
                Some(Span::raw(" "))
            } else {
                None
            };
            iter::once(span).chain(space)
        }))
        .collect();
    if let Some(pattern) = pattern {
        let errors: Vec<_> = pattern
            .searched_as_text
            .iter()
            .map(|searched| {
                format!(
                    "`{}` searched as text: {}",
                    &text[searched.range.clone()],
                    searched.reason
                )
            })
            .collect();
        if !errors.is_empty() {
            spans.push(Span::raw("  "));
            spans.push(Span::styled(errors.join(", "), theme.error));
        }
    }
    let cursor_byte = line.cursor_byte();
    let space_before_cursor = usize::from(prefixes_len > 0 && cursor_byte >= prefixes_len);
    (
        Line::from(spans),
        header.width() + text[..cursor_byte].width() + space_before_cursor,
    )
}

#[cfg(test)]
mod tests {
    use ratatui::crossterm::event::KeyEventKind;
    use ratatui::crossterm::event::KeyEventState;

    use super::*;
    use crate::search::SearchSettings;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn text(line: &Line) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    fn typed(text: &str) -> SearchLine {
        let mut line = SearchLine::new(Direction::Forward, Vec::new());
        for c in text.chars() {
            line.apply(key(KeyCode::Char(c), KeyModifiers::NONE));
        }
        line
    }

    #[test]
    fn typed_characters_are_inserted_at_the_cursor() {
        let mut line = typed("ac");
        line.apply(key(KeyCode::Left, KeyModifiers::NONE));
        assert_eq!(
            line.apply(key(KeyCode::Char('b'), KeyModifiers::NONE)),
            LineChange::Edited
        );
        assert_eq!(line.text(), "abc");
    }

    #[test]
    fn ctrl_w_deletes_back_to_the_whitespace_and_ctrl_u_to_the_start() {
        let mut line = typed("a b.c d");
        line.apply(key(KeyCode::Left, KeyModifiers::NONE));
        line.apply(key(KeyCode::Left, KeyModifiers::NONE));
        line.apply(key(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(line.text(), "a  d");
        line.apply(key(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(line.text(), " d");
        line.apply(key(KeyCode::Char('y'), KeyModifiers::CONTROL));
        assert_eq!(line.text(), "a  d");
    }

    #[test]
    fn ctrl_t_transposes_the_characters_around_the_cursor() {
        let mut line = typed("abc");
        line.apply(key(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert_eq!(line.text(), "acb");
    }

    #[test]
    fn alt_f_goes_after_the_end_of_the_word_and_alt_u_upcases_it() {
        let mut line = typed("ab cd");
        line.apply(key(KeyCode::Home, KeyModifiers::NONE));
        line.apply(key(KeyCode::Char('f'), KeyModifiers::ALT));
        line.apply(key(KeyCode::Char('u'), KeyModifiers::ALT));
        assert_eq!(line.text(), "ab CD");
    }

    #[test]
    fn ctrl_v_inserts_the_character_of_the_next_key() {
        let mut line = typed("a");
        line.apply(key(KeyCode::Char('v'), KeyModifiers::CONTROL));
        line.apply(key(KeyCode::Char('w'), KeyModifiers::CONTROL));
        line.apply(key(KeyCode::Char('v'), KeyModifiers::CONTROL));
        line.apply(key(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(line.text(), "a\u{17}\t");
    }

    #[test]
    fn up_and_down_browse_the_history_from_the_newest_and_back_to_the_typed_pattern() {
        let entry = |pattern: &str| HistoryEntry {
            direction: Direction::Forward,
            pattern: pattern.to_string(),
        };
        let mut line = SearchLine::new(Direction::Forward, vec![entry("old"), entry("new")]);
        line.apply(key(KeyCode::Char('x'), KeyModifiers::NONE));
        line.apply(key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(line.text(), "new");
        line.apply(key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(line.text(), "old");
        line.apply(key(KeyCode::Char('>'), KeyModifiers::ALT));
        assert_eq!(line.text(), "x");
        line.apply(key(KeyCode::Char('<'), KeyModifiers::ALT));
        assert_eq!(line.text(), "old");
    }

    #[test]
    fn enter_accepts_and_escape_and_ctrl_c_cancel() {
        let mut line = typed("a");
        assert_eq!(
            line.apply(key(KeyCode::Enter, KeyModifiers::NONE)),
            LineChange::Accepted
        );
        assert_eq!(
            line.apply(key(KeyCode::Esc, KeyModifiers::NONE)),
            LineChange::Cancelled
        );
        assert_eq!(
            line.apply(key(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            LineChange::Cancelled
        );
    }

    #[test]
    fn colors_of_the_regex_go_to_the_typed_characters_it_comes_from() {
        let pattern = Pattern::new(r"\Ra+", SearchSettings::default()).unwrap();
        let (regex, _) = pattern.regex();
        let plus = regex.find('+').unwrap();
        let colors = typed_colors(&pattern, &[(plus..plus + 1, Color::Red)]);
        // After the prefix `\R`.
        assert_eq!(colors, [(3..4, Style::new().fg(Color::Red))]);
    }

    #[test]
    fn search_line_has_a_space_after_the_prefixes_and_ends_with_the_parts_searched_as_text() {
        let line = typed(r"\Ra)");
        let pattern = Pattern::new(line.text(), SearchSettings::default()).unwrap();
        let (content, cursor) = search_line_content(
            &line,
            Some(&pattern),
            /* pattern_colors */ &[],
            &Theme::monochrome(),
        );
        assert_eq!(
            text(&content),
            r"\R a)  `)` searched as text: unopened group"
        );
        // After `\R a)`.
        assert_eq!(cursor, 5);
    }

    #[test]
    fn backward_search_line_starts_with_a_question_mark_and_its_cursor_follows_the_space() {
        let mut line = SearchLine::new(Direction::Backward, Vec::new());
        for c in r"\C".chars() {
            line.apply(key(KeyCode::Char(c), KeyModifiers::NONE));
        }
        let (content, cursor) = search_line_content(
            &line,
            /* pattern */ None,
            /* pattern_colors */ &[],
            &Theme::monochrome(),
        );
        assert_eq!(text(&content), r"? \C ");
        assert_eq!(cursor, 5);
    }

    #[test]
    fn prefixes_have_the_keyword_color() {
        let colors = pattern_colors(
            r"\C\Za",
            /* pattern */ None,
            Some(Color::Red),
            |_| Vec::new(),
        );
        assert_eq!(colors, [(0..4, Style::new().fg(Color::Red))]);
    }

    #[test]
    fn pasted_line_breaks_are_spaces() {
        let mut line = typed("");
        line.paste("a\r\nb\nc  d");
        assert_eq!(line.text(), "a b c  d");
    }
}
