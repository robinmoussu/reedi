//! Terminal handling and event loop.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::convert::Infallible;
use std::io;
use std::iter;
use std::iter::Peekable;
use std::mem;
use std::ops::Range;
use std::ops::RangeInclusive;
use std::panic;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::sync::mpsc::Receiver;
use std::sync::mpsc::TryRecvError;
use std::thread;
use std::thread::Scope;
use std::time::Duration;
use std::time::Instant;
use std::vec;

use nix::errno::Errno;
use nix::sys::signal;
use nix::sys::signal::Signal;
use ratatui::DefaultTerminal;
use ratatui::crossterm::event;
use ratatui::crossterm::event::DisableBracketedPaste;
use ratatui::crossterm::event::DisableMouseCapture;
use ratatui::crossterm::event::EnableBracketedPaste;
use ratatui::crossterm::event::EnableMouseCapture;
use ratatui::crossterm::event::Event;
use ratatui::crossterm::event::KeyCode;
use ratatui::crossterm::event::KeyModifiers;
use ratatui::crossterm::event::MouseButton;
use ratatui::crossterm::event::MouseEvent;
use ratatui::crossterm::event::MouseEventKind;
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal;
use ratatui::crossterm::terminal::EnterAlternateScreen;
use ratatui::layout::Size;
use ratatui::style::Style;
use ratatui::text::Line;
use reedi_crossterm_compat::PointerShape;
use reedi_crossterm_compat::SetPointerShape;
use throbber_widgets_tui::Throbber;
use throbber_widgets_tui::ThrobberState;
use throbber_widgets_tui::symbols::throbber;

use crate::config::UnknownSetting;
use crate::date::DateDisplay;
use crate::folding;
use crate::folding::Edge;
use crate::folding::FileFolding;
use crate::folding::Foldings;
use crate::folding::RevisionFolding;
use crate::folding::ShownGroups;
use crate::log;
use crate::log::RevisionStream;
use crate::model::HideableGroup;
use crate::model::Revision;
use crate::model::Revisions;
use crate::model::Side;
use crate::search;
use crate::search::Direction;
use crate::search::HistoryEntry;
use crate::search::Pattern;
use crate::search::ResultDirection;
use crate::searching;
use crate::searching::LineChange;
use crate::searching::Search;
use crate::searching::SearchInputs;
use crate::searching::SearchLine;
use crate::settings::Settings;
use crate::state;
use crate::state::State;
use crate::state::Warning;
use crate::syntax;
use crate::syntax::BuildEvent;
use crate::syntax::FileColors;
use crate::syntax::FileSyntax;
use crate::syntax::Highlighting;
use crate::syntax::IgnoredLens;
use crate::syntax::RevisionSyntax;
use crate::syntax::RevisionsSyntax;
use crate::syntax::SyntaxSettings;
use crate::theme::Theme;
use crate::view;
use crate::view::Anchor;
use crate::view::Content;
use crate::view::DisplayedRows;
use crate::view::ErrorModal;
use crate::view::FoldTarget;
use crate::view::Mode;
use crate::view::PairsCache;
use crate::view::Row;
use crate::view::RowsError;
use crate::view::SearchDisplay;
use crate::view::SplitRatio;
use crate::view::StickyFileNameCache;
use crate::viewport;
use crate::viewport::Viewport;
use crate::wrap::TooNarrow;

/// How long to wait for a terminal event before checking whether rows built in the background are
/// ready.
const ROWS_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// How often the syntax colors computed and the grammars built in the background are checked.
const BACKGROUND_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// How long a jump to a match waits for the matches it needs before checking them again.
const SEARCH_POLL_INTERVAL: Duration = Duration::from_millis(1);

/// How long each symbol of the spinner is displayed.
const SPINNER_STEP: Duration = Duration::from_millis(100);

/// The longest time between the two left presses on a row of a double click.
const DOUBLE_CLICK_DELAY: Duration = Duration::from_millis(500);

/// What a key press or a mouse event does in review mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Down,
    Up,
    /// `ctrl+e` or mouse wheel down.
    ScrollDown,
    /// `ctrl+y` or mouse wheel up.
    ScrollUp,
    /// `d` or `ctrl+d`.
    HalfPageDown,
    /// `u` or `ctrl+u`.
    HalfPageUp,
    /// `pagedown` or `ctrl+f`.
    PageDown,
    /// `pageup` or `ctrl+b`.
    PageUp,
    /// `g`.
    First,
    /// `G`.
    Last,
    /// `H`.
    ScreenTop,
    /// `M`.
    ScreenMiddle,
    /// `L`.
    ScreenBottom,
    /// `J` or `ctrl+down`.
    NextRevision,
    /// `K` or `ctrl+up`.
    PreviousRevision,
    /// `f`.
    NextFileOrRevision,
    /// `F`.
    PreviousFileOrRevision,
    /// A left click on the row of this index.
    SetCursor(usize),
    /// `+`.
    Expand,
    /// `-`.
    Collapse,
    /// A double click, on the row of the cursor.
    ToggleFolding,
    /// A digit of the number repeating the next command.
    Digit(u8),
    Quit,
    Suspend,
    /// `ctrl+l`.
    ClearScreen,
    /// `/`.
    SearchForward,
    /// `?`.
    SearchBackward,
    /// `n`.
    NextMatch,
    /// `N` or `p`.
    PreviousMatch,
    /// `escape`.
    HideMatches,
}

/// The number typed before a command, which repeats it (or is the row `g`, `G`, `H` and `L` go
/// to).
#[derive(Debug, Default)]
struct Count(Option<usize>);

impl Count {
    /// The number typed so far, if any. Its leading zeros are ignored, so it is never 0.
    fn pending(&self) -> Option<usize> {
        self.0
    }

    /// Update the number with `event`. Return the action `event` triggers with the number typed
    /// before it, if any, which is then cleared. A digit is added to the number and triggers
    /// nothing. Any other key press, and the mouse events other than moves, cancel the number; key
    /// releases, mouse moves and other events (like resizing the screen) don't.
    fn apply(&mut self, event: &Event) -> Option<(Action, Option<usize>)> {
        if let Event::Mouse(mouse) = event
            && mouse.kind != MouseEventKind::Moved
        {
            self.0 = None;
        }
        let Event::Key(key) = event else {
            return None;
        };
        if !key.is_press() {
            return None;
        }
        match action(event) {
            Some(Action::Digit(digit)) => {
                self.push(digit);
                None
            }
            Some(action) => Some((action, self.0.take())),
            None => {
                self.0 = None;
                None
            }
        }
    }

    /// Add `digit` to the number, unless it is a leading zero. The number saturates.
    fn push(&mut self, digit: u8) {
        if self.0.is_some() || digit != 0 {
            self.0 = Some(
                self.0
                    .unwrap_or(0)
                    .saturating_mul(10)
                    .saturating_add(usize::from(digit)),
            );
        }
    }
}

/// Number of rows `d`/`u` move the screen, `height` rows tall: at least one, and at most half of
/// the rows that the sticky header cannot hide, so that `dd`/`uu` display every row.
fn half_page_len(height: usize) -> usize {
    (height.saturating_sub(view::STICKY_HEADER_MAX_HIDDEN_ROWS_COUNT) / 2).max(1)
}

/// Number of rows `pagedown`/`pageup` move the screen, `height` rows tall: as many as `dd`/`uu`,
/// or as `d`/`u` on a 1-row screen, where `dd`/`uu` would skip rows.
fn page_len(height: usize) -> usize {
    if height <= 1 {
        half_page_len(height)
    } else {
        2 * half_page_len(height)
    }
}

/// Apply the movement `action`, repeated `count` times (or the number it is given, for `First`,
/// `Last`, `ScreenTop` and `ScreenBottom`), to `viewport` on the `rows`, displayed on a screen `height` rows tall (without
/// the status bar). Other actions do nothing.
fn navigate(
    action: Action,
    count: Option<usize>,
    viewport: &mut Viewport,
    rows: &DisplayedRows,
    height: usize,
) {
    let len = rows.len();
    let repeat_count = count.unwrap_or(1);
    match action {
        Action::Down => viewport.move_down(repeat_count, len, height),
        Action::Up => viewport.move_up(repeat_count, height),
        Action::ScrollDown => viewport.scroll_down(repeat_count, len, height),
        Action::ScrollUp => viewport.scroll_up(repeat_count),
        Action::HalfPageDown => {
            viewport.scroll_down(
                half_page_len(height).saturating_mul(repeat_count),
                len,
                height,
            );
        }
        Action::HalfPageUp => {
            viewport.scroll_up(half_page_len(height).saturating_mul(repeat_count))
        }
        Action::PageDown => {
            viewport.scroll_down(page_len(height).saturating_mul(repeat_count), len, height);
        }
        Action::PageUp => viewport.scroll_up(page_len(height).saturating_mul(repeat_count)),
        // A count doesn't change the first and last rows.
        Action::First => viewport.jump(0, len, height),
        Action::Last => viewport.jump(len.saturating_sub(1), len, height),
        Action::ScreenTop => viewport.move_to_screen_row_from_top(repeat_count, len, height),
        Action::ScreenMiddle => viewport.move_to_screen_middle(len, height),
        Action::ScreenBottom => viewport.move_to_screen_row_from_bottom(repeat_count, len, height),
        Action::NextRevision => viewport.jump_and_scroll_to_top_margin(
            view::next_revision(rows, viewport.cursor, repeat_count),
            len,
            height,
        ),
        Action::PreviousRevision => viewport.jump_and_scroll_to_top_margin(
            view::previous_revision(rows, viewport.cursor, repeat_count),
            len,
            height,
        ),
        Action::NextFileOrRevision => viewport.jump_and_scroll_to_top_margin(
            view::next_file_or_revision(rows, viewport.cursor, repeat_count),
            len,
            height,
        ),
        Action::PreviousFileOrRevision => viewport.jump_and_scroll_to_top_margin(
            view::previous_file_or_revision(rows, viewport.cursor, repeat_count),
            len,
            height,
        ),
        Action::SetCursor(row_index) => viewport.cursor = row_index,
        Action::Digit(_)
        | Action::Quit
        | Action::Suspend
        | Action::ClearScreen
        | Action::Expand
        | Action::Collapse
        | Action::ToggleFolding
        | Action::SearchForward
        | Action::SearchBackward
        | Action::NextMatch
        | Action::PreviousMatch
        | Action::HideMatches => {}
    }
}

/// The symbol displayed before the mode name while work runs in the background, which changes
/// every [`SPINNER_STEP`].
#[derive(Debug, Default)]
struct Spinner {
    state: ThrobberState,
    /// When the displayed symbol was first displayed, while work runs in the background.
    shown_since: Option<Instant>,
}

impl Spinner {
    const SET: throbber::Set = throbber::BRAILLE_SIX;

    /// Return the symbol to display at `now`, `None` unless `is_busy`, and step to the next symbol
    /// once the current one has been displayed for [`SPINNER_STEP`].
    fn symbol(&mut self, now: Instant, is_busy: bool) -> Option<&'static str> {
        if !is_busy {
            self.shown_since = None;
            return None;
        }
        let shown_since = self.shown_since.get_or_insert(now);
        if now.duration_since(*shown_since) >= SPINNER_STEP {
            *shown_since = now;
            self.state.calc_next();
            self.state
                .normalize(&Throbber::default().throbber_set(Self::SET));
        }
        let index = usize::try_from(self.state.index()).expect("a normalized index isn't negative");
        Some(Self::SET.symbols[index])
    }
}

/// How fast `reedi` displays and refreshes the screen.
#[derive(Debug, Default, PartialEq)]
pub struct Timing {
    /// From the start of `reedi` until the first frame displaying rows is drawn.
    pub first_full_screen: Option<Duration>,
    /// From the start of `reedi` until the first frame drawn after the first user action is read.
    pub first_user_action_applied: Option<Duration>,
    /// From the start of `reedi` until the first frame displaying the rows of all the revisions,
    /// wrapped for the screen, is drawn.
    pub first_complete_screen: Option<Duration>,
    /// From the start of `reedi` until the first complete frame whose rows also have the syntax
    /// colors of their revisions (computed in the background) is drawn.
    pub first_colored_screen: Option<Duration>,
    /// From the start of `reedi` until the displayed files of all the revisions whose grammar is
    /// built at startup are parsed.
    pub whole_content_parsed: Option<Duration>,
    /// From reading each user action until the next frame is drawn.
    pub refreshes: Vec<Duration>,
    /// From reading each key making a jump to a match until the frame after the jump is drawn.
    pub search_jumps: Vec<Duration>,
}

impl Timing {
    /// The durations in milliseconds, as JSON: `{"first_full_screen_ms": …,
    /// "first_user_action_applied_ms": …, "first_complete_screen_ms": …,
    /// "first_colored_screen_ms": …, "whole_content_parsed_ms": …, "longest_search_jump_ms": …,
    /// "refresh_ms": […]}` (`null` for what doesn't happen).
    pub fn to_json(&self) -> String {
        let milliseconds = |duration: &Duration| format!("{:.3}", duration.as_secs_f64() * 1000.0);
        let first_full_screen = self
            .first_full_screen
            .as_ref()
            .map_or("null".to_string(), milliseconds);
        let first_user_action_applied = self
            .first_user_action_applied
            .as_ref()
            .map_or("null".to_string(), milliseconds);
        let first_complete_screen = self
            .first_complete_screen
            .as_ref()
            .map_or("null".to_string(), milliseconds);
        let first_colored_screen = self
            .first_colored_screen
            .as_ref()
            .map_or("null".to_string(), milliseconds);
        let whole_content_parsed = self
            .whole_content_parsed
            .as_ref()
            .map_or("null".to_string(), milliseconds);
        let longest_search_jump = self
            .search_jumps
            .iter()
            .max()
            .map_or("null".to_string(), milliseconds);
        let refreshes = self
            .refreshes
            .iter()
            .map(milliseconds)
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "{{\"first_full_screen_ms\": {first_full_screen}, \
             \"first_user_action_applied_ms\": {first_user_action_applied}, \
             \"first_complete_screen_ms\": {first_complete_screen}, \
             \"first_colored_screen_ms\": {first_colored_screen}, \
             \"whole_content_parsed_ms\": {whole_content_parsed}, \
             \"longest_search_jump_ms\": {longest_search_jump}, \"refresh_ms\": [{refreshes}]}}\n"
        )
    }
}

/// Which frames are drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Drawing {
    /// Not the frames replaced before being seen: those followed by an event already waiting.
    Seen,
    /// A frame after each key (to measure every refresh).
    EveryKey,
}

/// Display the revisions of `stream` with `settings` until `q` or `ctrl+c` is pressed, and the
/// `unknown_settings` of the config file (its path, and at least one setting) in an error modal
/// over them, if any, until a key is pressed or the mouse is clicked. The `sent_events` are pressed
/// before the keys of the terminal. The frames are drawn as `drawing` says.
///
/// The revisions are loaded in the background, those a movement waits for first, then those
/// nearest to the cursor, alternately below and above it. The first screen is drawn as soon as the
/// rows of the revisions loaded fill it. A movement first builds the rows it goes over or
/// displays (`g` and `G` build those of the first and last revisions), waiting for their revisions
/// to be loaded, and the events following it wait for it. A mouse event waits for the rows of the
/// screen, whose cells it happens on. Unless every key is drawn, the result is the same as if each
/// event were applied once all the revisions are loaded: quitting quits at once, and `g` and `G`
/// cancel the movements waiting before them. Once the first screen is drawn and all the revisions
/// are loaded, the rows of the other revisions are built in the background, in the same order.
///
/// Like `less`, the alternate screen is used, and the screen is redrawn when its size changes.
/// The rows are rewrapped in the background in the same order, the previous ones being displayed
/// until those of the screen are rewrapped. The syntax colors are computed in the background,
/// those of the revisions nearest to the screen first, and the rows displayed on and around the
/// screen are built again with them in the background: they appear after the text. The mouse
/// events are captured while running.
///
/// When quitting, the terminal is restored, then `quit` is called with how fast the screen was
/// displayed since `start`, and refreshed, without waiting for the work in the background. Fails
/// if a revision can't be loaded, if a text area outside of the hunks is too narrow to display a
/// grapheme cluster of its line, or if the terminal can't be set up.
pub fn run(
    mut stream: RevisionStream,
    settings: &Settings,
    unknown_settings: Option<(PathBuf, Vec<UnknownSetting>)>,
    mut sent_events: SentEvents,
    drawing: Drawing,
    start: Instant,
    quit: impl FnOnce(Timing) -> Infallible,
) -> io::Result<Infallible> {
    let mut timing = Timing::default();
    // When the first user action whose refresh is not drawn yet was read.
    let mut user_action_read = None;
    let mut error_modal = unknown_settings
        .map(|(path, unknown_settings)| ErrorModal::UnknownSettings { path, unknown_settings });
    let mut size = None;
    let mut mouse = Mouse::default();
    let mut displayed_pointer_shape = PointerShape::Default;
    let mut viewport = Viewport::default();
    // The row of the screen the cursor stays on until the next move (see
    // [`Viewport::fit_or_pin()`]).
    let mut pinned_screen_row = None;
    let mut sticky_file_name_cache = StickyFileNameCache::default();
    let mut spinner = Spinner::default();
    let mut count = Count::default();
    // The events read while a movement waits for its revisions, in order.
    let mut pending_events = VecDeque::new();
    let mut waiting: Option<Waiting> = None;
    let mut is_first_screen_drawn = false;
    let panic_hook = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        let _ = release_input();
        panic_hook(info);
    }));
    let quit = |timing: Timing| {
        let _ = release_input();
        ratatui::restore();
        quit(timing)
    };
    let revisions = stream.revisions();
    let revisions = &*revisions;
    // The unpushed commits and the todo list entries are hidden at startup.
    let foldings = Foldings::new(
        (0..revisions.len())
            .map(|revision_index| {
                folding::group_folding(
                    revision_index,
                    revisions.groups(),
                    ShownGroups::default(),
                    BTreeMap::new(),
                )
            })
            .collect(),
    );
    let pairs_cache = PairsCache::new(revisions.len());
    // By revision, its estimated number of lines once loaded (see [`estimated_lines_count()`]).
    let mut lines_counts: Vec<_> = (0..revisions.len())
        .map(|revision_index| {
            estimated_lines_count(/* revision */ None, &foldings.get(revision_index))
        })
        .collect();
    with_terminal(|terminal| {
        let widths_of = |screen: Size, ratio: SplitRatio| Widths {
            width: screen.width,
            left_width: ratio.left_width(screen.width),
        };
        let mut displayed = WrappedRows::new(
            DisplayedRows::unbuilt(revisions.len()),
            widths_of(terminal.size()?, mouse.displayed_ratio()),
        );
        // The rows wrapped for the widths of the screen, while they differ from those of the
        // displayed rows, until the rows displayed on the screen are built.
        let mut rewrapped: Option<WrappedRows> = None;
        // Used once the colorizer starts.
        let revisions_syntax = settings
            .syntax
            .as_ref()
            .map(|_| RevisionsSyntax::new(revisions.len()));
        // Whether the rows of each revision are being built with its syntax.
        let mut pending_rows = vec![false; revisions.len()];
        let mut state = state::read();
        // The warnings waiting for the displayed modal to be closed.
        let mut pending_modals = VecDeque::new();
        thread::scope(|scope| {
            // Made in the background, so that the first screen doesn't wait for it, then taken by
            // the colorizer once it is made and all the revisions are loaded.
            let mut highlighting = Some(scope.spawn(|| {
                settings.syntax.as_ref().and_then(|syntax_settings| {
                    let highlighting = Highlighting::new(
                        syntax_settings.runtime.clone(),
                        syntax_settings.theme.clone(),
                    )?;
                    Some((syntax_settings, highlighting))
                })
            }));
            let rows_inputs = RowsInputs {
                revisions,
                foldings: &foldings,
                pairs_cache: &pairs_cache,
                theme: &settings.theme,
                dates: &settings.dates,
            };
            // Builds the missing rows of the displayed or rewrapped rows.
            let mut rows_job: Option<RowsJob> = None;
            let mut colorizer: Option<Colorizer> = None;
            let search_inputs = SearchInputs {
                revisions,
                foldings: &foldings,
                pairs_cache: &pairs_cache,
                theme: &settings.theme,
                dates: &settings.dates,
            };
            // The last search, its matches hidden until the first one.
            let mut search: Option<Search> = None;
            let mut search_mode: Option<SearchMode> = None;
            let mut search_jump: Option<SearchJump> = None;
            // Displayed in the status bar until the next key.
            let mut search_message: Option<&'static str> = None;
            // When the key of the last jump to a match done was read, until it is drawn.
            let mut search_jump_read: Option<Instant> = None;
            loop {
                let loaded_indexes = stream.try_loaded().map_err(io::Error::other)?;
                for &revision_index in &loaded_indexes {
                    lines_counts[revision_index] = estimated_lines_count(
                        revisions.get(revision_index),
                        &foldings.get(revision_index),
                    );
                }
                let all_loaded = stream.all_loaded();
                if all_loaded
                    && let Some(highlighting) =
                        highlighting.take_if(|highlighting| highlighting.is_finished())
                {
                    let highlighting = highlighting
                        .join()
                        .unwrap_or_else(|panic| panic::resume_unwind(panic));
                    if let (Some((syntax_settings, highlighting)), Some(syntax)) =
                        (highlighting, &revisions_syntax)
                    {
                        colorizer = Some(Colorizer::start(
                            scope,
                            rows_inputs,
                            syntax_settings,
                            highlighting,
                            syntax,
                            &state,
                        ));
                    }
                }
                if let Some(colorizer) = &mut colorizer
                    && !loaded_indexes.is_empty()
                {
                    colorizer.add_revisions(&loaded_indexes, &state);
                }
                // The rows are built without syntax until the colorizer computes it.
                let syntax = colorizer.as_ref().and(revisions_syntax.as_ref());
                if error_modal.is_none() {
                    error_modal = pending_modals.pop_front();
                }
                let screen = terminal.size()?;
                let height = usize::from(screen.height.saturating_sub(view::STATUS_BAR_HEIGHT));
                let widths = widths_of(screen, mouse.displayed_ratio());
                if displayed.widths == widths {
                    rewrapped = None;
                } else if rewrapped
                    .as_ref()
                    .is_none_or(|rewrapped| rewrapped.widths != widths)
                {
                    rewrapped = Some(WrappedRows::new(
                        DisplayedRows::unbuilt(revisions.len()),
                        widths,
                    ));
                }
                let anchor = mouse
                    .drag_anchor
                    .or_else(|| displayed.rows.get(viewport.cursor).map(Row::anchor));
                let focus_index = anchor.map_or(0, |anchor| anchor.revision_index);
                stream.set_focus(waiting.map_or(focus_index, |movement| movement.revision_index));
                let job_rows = rewrapped.as_ref().unwrap_or(&displayed);
                // Until the first screen is drawn and all the revisions are loaded, the rows are
                // built at once when needed, but those of a rewrap, to replace the displayed ones.
                if job_rows.rows.all_built()
                    || !(all_loaded && is_first_screen_drawn || rewrapped.is_some())
                {
                    rows_job = None;
                } else if let Some(job) = &rows_job
                    && job.widths == job_rows.widths
                {
                    for &revision_index in &loaded_indexes {
                        if !job_rows.rows.is_built(revision_index) {
                            job.add(revision_index);
                        }
                    }
                } else if (0..revisions.len()).any(|revision_index| {
                    is_buildable(rows_inputs, revision_index)
                        && !job_rows.rows.is_built(revision_index)
                }) {
                    rows_job = Some(RowsJob::spawn(
                        scope,
                        rows_inputs,
                        syntax,
                        &job_rows.rows,
                        job_rows.widths,
                        focus_index,
                    ));
                }
                let mut rows_changed = false;
                if let Some(job) = &rows_job {
                    job.set_focus(focus_index);
                    let drained = drain(&job.built);
                    for built in drained.messages {
                        // Rows built before a change of the folding are built again.
                        if !foldings.is_current(built.revision_index, &built.folding) {
                            if !job_rows_built(
                                &displayed,
                                rewrapped.as_ref(),
                                job.widths,
                                built.revision_index,
                            ) {
                                job.add(built.revision_index);
                            }
                            continue;
                        }
                        let revision_rows = match built.rows {
                            Ok(revision_rows) => revision_rows,
                            Err(RowsError::TooNarrow(error)) => {
                                return Err(io::Error::other(error));
                            }
                            Err(RowsError::Cancelled) => {
                                unreachable!("only a dropped job is cancelled")
                            }
                        };
                        if built.widths == displayed.widths {
                            rows_changed |= displayed.build(
                                built.revision_index,
                                revision_rows,
                                built.syntax,
                                &mut viewport,
                            );
                        } else if let Some(rewrapped) = &mut rewrapped
                            && built.widths == rewrapped.widths
                        {
                            rewrapped.build(
                                built.revision_index,
                                revision_rows,
                                built.syntax,
                                &mut Viewport::default(),
                            );
                        }
                    }
                    if drained.disconnected {
                        rows_job = None;
                    }
                }
                if let Some(new_rows) = rewrapped.take_if(|rewrapped| {
                    is_screen_built_after_replacing(
                        &displayed.rows,
                        &rewrapped.rows,
                        viewport,
                        mouse.drag_anchor,
                        height,
                    )
                }) {
                    replace_rows(
                        &mut displayed.rows,
                        new_rows.rows,
                        &mut viewport,
                        mouse.drag_anchor,
                    );
                    displayed.widths = new_rows.widths;
                    displayed.syntax = new_rows.syntax;
                    rows_changed = true;
                }
                if rewrapped.is_none() {
                    mouse.forget_released_drag();
                }
                if let Some(colorizer) = &mut colorizer {
                    let was_parsed = colorizer.whole_content_parsed;
                    let (built_rows, warnings) = colorizer.poll(&mut state);
                    if !was_parsed
                        && colorizer.whole_content_parsed
                        && timing.whole_content_parsed.is_none()
                    {
                        timing.whole_content_parsed = Some(start.elapsed());
                    }
                    pending_modals.extend(warnings);
                    for built in built_rows {
                        pending_rows[built.revision_index] = false;
                        // Rows built for other widths, or before a change of the folding, are
                        // dropped, and built again if needed.
                        if displayed.widths == built.widths
                            && foldings.is_current(built.revision_index, &built.folding)
                        {
                            let revision_rows = match built.rows {
                                Ok(result) => result,
                                Err(RowsError::TooNarrow(error)) => {
                                    return Err(io::Error::other(error));
                                }
                                Err(RowsError::Cancelled) => {
                                    unreachable!("the rows of a revision are never cancelled")
                                }
                            };
                            rows_changed |= displayed.build(
                                built.revision_index,
                                revision_rows,
                                built.syntax,
                                &mut viewport,
                            );
                        }
                    }
                }
                if size != Some(screen) {
                    pinned_screen_row = None;
                }
                if (rows_changed || size != Some(screen)) && pinned_screen_row.is_none() {
                    viewport.resize(displayed.rows.len(), height);
                }
                size = Some(screen);
                viewport.fit_or_pin(pinned_screen_row, displayed.rows.len(), height);
                if let Some(movement) = waiting
                    && revisions.get(movement.revision_index).is_some()
                {
                    let builder = RowsBuilder::new(rows_inputs, syntax, rows_job.as_ref());
                    waiting = if is_folding(movement.action) {
                        fold_or_wait(
                            movement.action,
                            movement.count,
                            &mut displayed,
                            rewrapped.as_mut(),
                            &mut viewport,
                            &mut pinned_screen_row,
                            height,
                            &builder,
                            settings.expand_context,
                            &mut lines_counts,
                            &stream,
                        )?
                    } else {
                        navigate_or_wait(
                            &mut displayed,
                            movement.action,
                            movement.count,
                            &mut viewport,
                            height,
                            &builder,
                            &stream,
                        )?
                    };
                }
                if let Some(search) = &mut search {
                    search.poll(&foldings);
                    if let Some(revision_index) = search.waiting_for() {
                        stream.request(revision_index);
                    }
                }
                if waiting.is_none()
                    && let Some(jump) = search_jump
                    && let Some(search) = &mut search
                {
                    let target = match jump_target(
                        &jump,
                        search,
                        &mut displayed,
                        &mut viewport,
                        height,
                        &RowsBuilder::new(rows_inputs, syntax, rows_job.as_ref()),
                    ) {
                        Ok(target) => target,
                        Err(NotBuilt::NotLoaded(revision_index)) => {
                            stream.request(revision_index);
                            JumpTarget::Unknown
                        }
                        Err(NotBuilt::TooNarrow(error)) => return Err(io::Error::other(error)),
                    };
                    if target != JumpTarget::Unknown {
                        search_jump = None;
                        search_jump_read = Some(jump.read);
                    }
                    match (target, jump.wait) {
                        (JumpTarget::Unknown, _) => {}
                        (JumpTarget::Found(target), _) => {
                            viewport = target;
                            pinned_screen_row = None;
                        }
                        // While the pattern is typed, the cursor goes back to where it started.
                        (JumpTarget::NoMatches | JumpTarget::NoMoreMatches, JumpWait::Nothing) => {
                            viewport = viewport_at(
                                &displayed.rows,
                                search_mode.as_ref().and_then(|mode| mode.start),
                            );
                        }
                        (JumpTarget::NoMatches, JumpWait::Events) => {
                            search_message = Some("no matches");
                        }
                        (JumpTarget::NoMoreMatches, JumpWait::Events) => {
                            search_message = Some("no more matches");
                        }
                    }
                }
                // Like after a move, only built rows are displayed (the screen may be taller), once
                // they fill it. Nothing is drawn while a movement waits.
                let mut is_screen_built = false;
                if waiting.is_none() {
                    let built = displayed.build_around(
                        viewport.top,
                        /* above_count */ 0,
                        /* below_count */ height,
                        &mut viewport,
                        &RowsBuilder::new(rows_inputs, syntax, rows_job.as_ref()),
                    );
                    match built {
                        Ok(()) => is_screen_built = true,
                        Err(NotBuilt::NotLoaded(revision_index)) => stream.request(revision_index),
                        Err(NotBuilt::TooNarrow(error)) => return Err(io::Error::other(error)),
                    }
                }
                let rows = &displayed.rows;
                let displayed_revision_indexes = displayed_revision_indexes(rows, viewport, height);
                let rows_complete = rewrapped.is_none() && rows.all_built();
                // While the rows of all the revisions are being built, only the colors of the
                // revisions displayed around the screen are computed, so that both are fast.
                if let Some(colorizer) = &colorizer {
                    colorizer.set_focus(displayed_revision_indexes.start);
                    let restriction = if rows_complete {
                        None
                    } else {
                        Some(displayed_revision_indexes_between(
                            rows,
                            viewport.top.saturating_sub(height),
                            viewport.top + 2 * height,
                        ))
                    };
                    colorizer.restrict_to(restriction);
                }
                // The rows displayed on the screen, then those of the screens above and below, are
                // built again with the syntax colors of their revisions.
                if let (Some(colorizer), Some(syntax)) = (&colorizer, syntax)
                    && rewrapped.is_none()
                {
                    colorizer.set_widths(displayed.widths);
                    let around = displayed_revision_indexes_between(
                        rows,
                        viewport.top.saturating_sub(height),
                        viewport.top + 2 * height,
                    );
                    for revision_index in displayed_revision_indexes.clone().chain(around) {
                        if !pending_rows[revision_index]
                            && rows.is_built(revision_index)
                            && needs_rows_with_syntax(
                                syntax.get(revision_index),
                                &displayed.syntax[revision_index],
                            )
                        {
                            colorizer.request_rows(revision_index);
                            pending_rows[revision_index] = true;
                        }
                    }
                }
                let parsing = if rows_complete
                    && colorizer
                        .as_ref()
                        .is_none_or(|colorizer| colorizer.whole_content_parsed)
                    && !pending_rows.contains(&true)
                {
                    Parsing::Done
                } else {
                    Parsing::InProgress
                };
                let poll_interval = if !all_loaded
                    || highlighting.is_some()
                    || rows_job.is_some()
                    || search_jump.is_some()
                    || search.as_ref().is_some_and(Search::is_busy)
                    || pending_rows.contains(&true)
                    || colorizer
                        .as_ref()
                        .is_some_and(|colorizer| !colorizer.whole_content_parsed)
                {
                    Some(ROWS_POLL_INTERVAL)
                } else if colorizer.as_ref().is_some_and(Colorizer::is_building) {
                    Some(BACKGROUND_POLL_INTERVAL)
                } else {
                    None
                };
                // Background work runs while its results are polled.
                let is_busy = poll_interval.is_some();
                // A frame replaced by the one of the next event before being seen is not drawn.
                if is_screen_built
                    && (drawing == Drawing::EveryKey
                        || !event_waiting(&mut sent_events, parsing, &pending_events)?)
                {
                    if let Some(mode) = &mut search_mode
                        && mode.pattern_colors.is_none()
                        && let Some(colorizer) = &colorizer
                    {
                        let highlighting = &colorizer.highlighting;
                        mode.pattern_colors = Some(searching::pattern_colors(
                            mode.line.text(),
                            mode.pattern.as_deref(),
                            highlighting.scope_color("keyword"),
                            |regex| highlighting.regex_colors(regex),
                        ));
                    }
                    let search_display = search_display(
                        search.as_mut(),
                        search_mode.as_ref(),
                        search_message,
                        rows,
                        viewport,
                        height,
                        &settings.theme,
                    );
                    let mode = if search_mode.is_some() {
                        Mode::Search
                    } else {
                        Mode::Review
                    };
                    terminal.draw(|frame| {
                        view::draw(
                            frame,
                            revisions,
                            rows,
                            &lines_counts,
                            &mut viewport,
                            pinned_screen_row,
                            widths.left_width,
                            mode,
                            spinner.symbol(Instant::now(), is_busy),
                            count.pending(),
                            &search_display,
                            error_modal.as_ref(),
                            &settings.theme,
                            &mut sticky_file_name_cache,
                        )
                    })?;
                    let drawn = Instant::now();
                    is_first_screen_drawn = true;
                    if timing.first_full_screen.is_none() && !rows.is_empty() {
                        timing.first_full_screen = Some(drawn - start);
                    }
                    let complete = all_loaded && !rows.is_empty() && rows_complete;
                    if timing.first_complete_screen.is_none() && complete {
                        timing.first_complete_screen = Some(drawn - start);
                    }
                    if timing.first_colored_screen.is_none()
                        && complete
                        && syntax.is_none_or(|syntax| {
                            displayed_revision_indexes.clone().all(|revision_index| {
                                syntax.get(revision_index).is_some_and(|revision_syntax| {
                                    !needs_rows_with_syntax(
                                        Some(revision_syntax),
                                        &displayed.syntax[revision_index],
                                    )
                                })
                            })
                        })
                    {
                        timing.first_colored_screen = Some(drawn - start);
                    }
                    if let Some(read) = user_action_read.take() {
                        timing
                            .first_user_action_applied
                            .get_or_insert(drawn - start);
                        timing.refreshes.push(drawn - read);
                    }
                    if let Some(read) = search_jump_read.take() {
                        timing.search_jumps.push(drawn - read);
                    }
                }
                let is_loading_needed = waiting.is_some() || !is_screen_built;
                if is_loading_needed && !all_loaded {
                    stream.wait(ROWS_POLL_INTERVAL);
                }
                // While a movement waits, quitting quits at once, and `g`/`G` cancel the movements
                // before them, unless every key is drawn.
                if waiting.is_some() {
                    if drawing == Drawing::Seen {
                        while let Some(event) =
                            read_event(&mut sent_events, parsing, Some(Duration::ZERO))?
                        {
                            if is_user_action(&event) {
                                user_action_read.get_or_insert_with(Instant::now);
                            }
                            if action(&event) == Some(Action::Quit) {
                                return Ok(quit(timing));
                            }
                            pending_events.push_back(event);
                            if drop_movements_before_jump(&mut pending_events) {
                                waiting = None;
                            }
                        }
                    }
                    continue;
                }
                // While a jump to a match waits, `ctrl+c` cancels it, and quitting quits at once,
                // unless every key is drawn.
                if search_jump.is_some_and(|jump| jump.wait == JumpWait::Events) {
                    if drawing == Drawing::Seen {
                        if let Some(event) =
                            read_event(&mut sent_events, parsing, Some(SEARCH_POLL_INTERVAL))?
                        {
                            if is_user_action(&event) {
                                user_action_read.get_or_insert_with(Instant::now);
                            }
                            if is_ctrl_c(&event) {
                                search_jump = None;
                            } else if action(&event) == Some(Action::Quit) {
                                return Ok(quit(timing));
                            } else {
                                pending_events.push_back(event);
                            }
                        }
                    } else {
                        thread::sleep(SEARCH_POLL_INTERVAL);
                    }
                    continue;
                }
                let poll_interval = if is_loading_needed && !all_loaded {
                    Some(Duration::ZERO)
                } else {
                    poll_interval
                };
                let event = match pending_events.pop_front() {
                    Some(event) => event,
                    None => match read_event(&mut sent_events, parsing, poll_interval)? {
                        Some(event) => event,
                        None => continue,
                    },
                };
                // A mouse event happens on a cell of the screen: it waits for its rows.
                if let Event::Mouse(_) = event
                    && !is_screen_built
                {
                    pending_events.push_front(event);
                    continue;
                }
                if is_user_action(&event) {
                    user_action_read.get_or_insert_with(Instant::now);
                }
                if let Some(modal) = &error_modal {
                    if let (Some(warning), Event::Key(key)) = (modal.warning(), &event)
                        && key.is_press()
                        && key.code == KeyCode::Char('n')
                        && !state.is_silenced(warning)
                    {
                        state.silenced_warnings.push(warning);
                        state::write(&state);
                    }
                    close_on_key_press_or_click(&event, &mut error_modal);
                    continue;
                }
                if let Some(mode) = &mut search_mode {
                    let change = match &event {
                        Event::Key(key) if key.is_press() => mode.line.apply(*key),
                        Event::Paste(text) => {
                            mode.line.paste(text);
                            LineChange::Edited
                        }
                        _ => LineChange::Unchanged,
                    };
                    let read = Instant::now();
                    let direction = mode.line.direction;
                    let from_revision_index = mode
                        .start_anchor()
                        .map_or(0, |anchor| anchor.revision_index);
                    match change {
                        LineChange::Unchanged => {}
                        LineChange::Edited => {
                            mode.pattern =
                                Pattern::new(mode.line.text(), settings.search).map(Arc::new);
                            mode.pattern_colors = None;
                            search_jump = None;
                            if settings.search.incremental {
                                search = start_search(
                                    scope,
                                    search_inputs,
                                    mode.pattern.clone(),
                                    mode.line.text(),
                                    direction,
                                    from_revision_index,
                                );
                                if search.is_some() {
                                    search_jump = Some(SearchJump {
                                        direction,
                                        from: mode.start_anchor(),
                                        start_row: StartRow::Included,
                                        count: 1,
                                        wait: JumpWait::Nothing,
                                        read,
                                    });
                                } else {
                                    viewport = viewport_at(&displayed.rows, mode.start);
                                }
                            }
                        }
                        LineChange::Accepted => {
                            let mode = search_mode.take().expect("in search mode");
                            let typed = mode.line.text();
                            if mode.pattern.is_none() {
                                // The last results are shown again, without moving.
                                search_jump = None;
                                viewport = viewport_at(&displayed.rows, mode.start);
                                search = mode.previous.or_else(|| {
                                    last_history_search(
                                        scope,
                                        search_inputs,
                                        settings,
                                        from_revision_index,
                                    )
                                });
                            } else {
                                search::save_in_history(HistoryEntry {
                                    direction,
                                    pattern: typed.to_string(),
                                });
                                if search.as_ref().is_none_or(|search| search.typed != typed) {
                                    search = start_search(
                                        scope,
                                        search_inputs,
                                        mode.pattern.clone(),
                                        typed,
                                        direction,
                                        from_revision_index,
                                    );
                                }
                                search_jump = Some(SearchJump {
                                    direction,
                                    from: mode.start_anchor(),
                                    start_row: StartRow::Included,
                                    count: 1,
                                    wait: JumpWait::Events,
                                    read,
                                });
                            }
                            if let Some(search) = &mut search {
                                search.is_shown = true;
                            }
                        }
                        LineChange::Cancelled => {
                            let mode = search_mode.take().expect("in search mode");
                            search_jump = None;
                            viewport = viewport_at(&displayed.rows, mode.start);
                            search = mode.previous;
                        }
                    }
                    continue;
                }
                if matches!(&event, Event::Key(key) if key.is_press()) {
                    search_message = None;
                }
                let builder = RowsBuilder::new(rows_inputs, syntax, rows_job.as_ref());
                if let Event::Mouse(mouse_event) = event {
                    let empty_rows_above_count =
                        viewport.fit_or_pin(pinned_screen_row, displayed.rows.len(), height);
                    match mouse.apply(
                        &mouse_event,
                        &displayed.rows,
                        viewport,
                        empty_rows_above_count,
                        widths,
                        height,
                    ) {
                        Some(Action::ToggleFolding) => {
                            waiting = fold_or_wait(
                                Action::ToggleFolding,
                                /* count */ None,
                                &mut displayed,
                                rewrapped.as_mut(),
                                &mut viewport,
                                &mut pinned_screen_row,
                                height,
                                &builder,
                                settings.expand_context,
                                &mut lines_counts,
                                &stream,
                            )?;
                        }
                        Some(action) => {
                            unpin_before(
                                action,
                                &mut pinned_screen_row,
                                &mut viewport,
                                displayed.rows.len(),
                                height,
                            );
                            waiting = navigate_or_wait(
                                &mut displayed,
                                action,
                                /* count */ None,
                                &mut viewport,
                                height,
                                &builder,
                                &stream,
                            )?;
                        }
                        None => {}
                    }
                    if mouse.pointer_shape != displayed_pointer_shape {
                        execute!(io::stdout(), SetPointerShape(mouse.pointer_shape))?;
                        displayed_pointer_shape = mouse.pointer_shape;
                    }
                }
                match count.apply(&event) {
                    Some((Action::Quit, _)) => return Ok(quit(timing)),
                    Some((Action::Suspend, _)) => {
                        suspend(terminal)?;
                        displayed_pointer_shape = PointerShape::Default;
                    }
                    // The next frame draws the whole screen.
                    Some((Action::ClearScreen, _)) => {
                        clear_screen(terminal)?;
                        hide_matches(search.as_mut(), &mut search_jump);
                    }
                    Some((Action::HideMatches, _)) => {
                        hide_matches(search.as_mut(), &mut search_jump);
                    }
                    Some((action @ (Action::SearchForward | Action::SearchBackward), _)) => {
                        let direction = if action == Action::SearchForward {
                            Direction::Forward
                        } else {
                            Direction::Backward
                        };
                        search_jump = None;
                        let start = displayed
                            .rows
                            .get(viewport.cursor)
                            .map(|row| (row.anchor(), viewport.cursor - viewport.top));
                        search_mode = Some(SearchMode {
                            line: SearchLine::new(direction, search::read_history()),
                            start,
                            previous: search.take(),
                            pattern: None,
                            pattern_colors: None,
                        });
                    }
                    Some((action @ (Action::NextMatch | Action::PreviousMatch), count)) => {
                        let from = displayed.rows.get(viewport.cursor).map(Row::anchor);
                        if search.is_none() {
                            search = last_history_search(
                                scope,
                                search_inputs,
                                settings,
                                from.map_or(0, |anchor| anchor.revision_index),
                            );
                        }
                        if let Some(search) = &mut search {
                            search.is_shown = true;
                            search_jump = Some(SearchJump {
                                direction: jump_direction(
                                    action,
                                    search.direction,
                                    settings.search.result_direction,
                                ),
                                from,
                                start_row: StartRow::Excluded,
                                count: count.unwrap_or(1),
                                wait: JumpWait::Events,
                                read: Instant::now(),
                            });
                        }
                    }
                    Some((action @ (Action::Expand | Action::Collapse), count)) => {
                        waiting = fold_or_wait(
                            action,
                            count,
                            &mut displayed,
                            rewrapped.as_mut(),
                            &mut viewport,
                            &mut pinned_screen_row,
                            height,
                            &builder,
                            settings.expand_context,
                            &mut lines_counts,
                            &stream,
                        )?;
                    }
                    Some((action, count)) => {
                        unpin_before(
                            action,
                            &mut pinned_screen_row,
                            &mut viewport,
                            displayed.rows.len(),
                            height,
                        );
                        waiting = navigate_or_wait(
                            &mut displayed,
                            action,
                            count,
                            &mut viewport,
                            height,
                            &builder,
                            &stream,
                        )?;
                    }
                    None => {}
                }
            }
        })
    })
}

/// Stop keeping the cursor on `pinned_screen_row` (see [`Viewport::fit_or_pin()`]) before
/// `action` moves it, then scroll like [`Viewport::fit()`] the `len` rows on a screen `height` rows
/// tall. A click setting the cursor on a row of the screen moves the pin to that row instead: the
/// screen does not move.
fn unpin_before(
    action: Action,
    pinned_screen_row: &mut Option<usize>,
    viewport: &mut Viewport,
    len: usize,
    height: usize,
) {
    match (action, *pinned_screen_row) {
        (_, None) => {}
        (Action::SetCursor(row_index), Some(screen_row)) => {
            *pinned_screen_row = (screen_row + row_index).checked_sub(viewport.cursor);
        }
        (_, Some(_)) => {
            *pinned_screen_row = None;
            viewport.fit(len, height);
        }
    }
}

/// The indexes of the revisions whose rows are displayed on a screen `height` rows tall (without
/// the status bar), from the row `viewport.top` of `rows`.
fn displayed_revision_indexes(
    rows: &DisplayedRows,
    viewport: Viewport,
    height: usize,
) -> Range<usize> {
    displayed_revision_indexes_between(rows, viewport.top, viewport.top + height)
}

/// The indexes of the revisions whose rows are among the rows `top..bottom` of `rows`.
fn displayed_revision_indexes_between(
    rows: &DisplayedRows,
    top: usize,
    bottom: usize,
) -> Range<usize> {
    let last = rows
        .len()
        .min(bottom)
        .checked_sub(1)
        .filter(|&last| last >= top);
    match (rows.get(top), last.and_then(|last| rows.get(last))) {
        (Some(first), Some(last)) => first.revision_index..last.revision_index + 1,
        _ => 0..0,
    }
}

/// Whether the rows of a revision whose syntax is `syntax`, if computed, are to be built again with
/// it, being built with `rows_syntax`, if known: unless they are built with the same syntax, or it
/// changes nothing (no colors, and the moved lines not known yet).
fn needs_rows_with_syntax(
    syntax: Option<Arc<RevisionSyntax>>,
    rows_syntax: &Option<Arc<RevisionSyntax>>,
) -> bool {
    syntax.is_some_and(|syntax| {
        rows_syntax
            .as_ref()
            .is_none_or(|rows_syntax| !Arc::ptr_eq(rows_syntax, &syntax))
            && (syntax.ignored_lens.is_some() || !syntax.colors.iter().all(FileColors::is_empty))
    })
}

/// Run `f` on the terminal, set up like [`ratatui::run()`] does and capturing the mouse events,
/// then restore the terminal. Fail without running `f` if the terminal can't be set up, with a
/// "no terminal available" error if there is no terminal.
fn with_terminal<R>(f: impl FnOnce(&mut DefaultTerminal) -> io::Result<R>) -> io::Result<R> {
    let mut terminal = ratatui::try_init().map_err(|error| {
        // The terminal may be partially set up.
        let _ = ratatui::try_restore();
        // Without a controlling terminal, `/dev/tty` can't be opened (`ENXIO`), and a file that
        // isn't a terminal can't be set up as one (`ENOTTY`).
        let no_terminal = [Errno::ENXIO, Errno::ENOTTY]
            .into_iter()
            .any(|errno| error.raw_os_error() == Some(errno as i32));
        if no_terminal {
            io::Error::other("no terminal available")
        } else {
            error
        }
    })?;
    let result = execute!(io::stdout(), EnableMouseCapture, EnableBracketedPaste)
        .and_then(|()| f(&mut terminal));
    let released = release_input();
    ratatui::restore();
    result.and_then(|value| released.map(|()| value))
}

/// The keys and mouse events replayed by `--send-keys`, sent from the start, then those of
/// `--send-keys-after-parse`.
#[derive(Debug)]
pub struct SentEvents {
    immediate: Peekable<vec::IntoIter<Event>>,
    after_parse: Peekable<vec::IntoIter<Event>>,
}

impl SentEvents {
    /// The events `immediate` (`--send-keys`), then `after_parse` (`--send-keys-after-parse`).
    pub fn new(immediate: Vec<Event>, after_parse: Vec<Event>) -> Self {
        Self {
            immediate: immediate.into_iter().peekable(),
            after_parse: after_parse.into_iter().peekable(),
        }
    }

    /// The next event to send, if one can be sent while the content is in the `parsing` state.
    fn peek(&mut self, parsing: Parsing) -> Option<&Event> {
        if self.immediate.peek().is_some() {
            return self.immediate.peek();
        }
        match parsing {
            Parsing::Done => self.after_parse.peek(),
            Parsing::InProgress => None,
        }
    }

    /// Send the next event, if one can be sent while the content is in the `parsing` state.
    fn next(&mut self, parsing: Parsing) -> Option<Event> {
        self.peek(parsing)?;
        self.immediate.next().or_else(|| self.after_parse.next())
    }

    /// Whether events remain to be sent.
    fn remain(&mut self) -> bool {
        self.immediate.peek().is_some() || self.after_parse.peek().is_some()
    }
}

/// Whether the events of `--send-keys-after-parse` can be sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Parsing {
    /// The whole content is parsed, and the rows of all the revisions are built, with the syntax
    /// colors of those displayed around the screen.
    Done,
    InProgress,
}

/// Whether an event is waiting: one of `pending_events`, or one that [`read_event()`] would
/// return without waiting.
fn event_waiting(
    sent_events: &mut SentEvents,
    parsing: Parsing,
    pending_events: &VecDeque<Event>,
) -> io::Result<bool> {
    if !pending_events.is_empty() || sent_events.peek(parsing).is_some() {
        Ok(true)
    } else if sent_events.remain() {
        Ok(false)
    } else {
        event::poll(Duration::ZERO)
    }
}

/// The next of `sent_events` that can be pressed while the content is in the `parsing` state,
/// otherwise the next event of the terminal. Return `None` if there is none after
/// `poll_interval`, if any, so that what is done in the background is displayed as soon as it is
/// done.
fn read_event(
    sent_events: &mut SentEvents,
    parsing: Parsing,
    poll_interval: Option<Duration>,
) -> io::Result<Option<Event>> {
    if let Some(event) = sent_events.next(parsing) {
        return Ok(Some(event));
    }
    // The terminal is not read, so that its keys are pressed after the sent ones.
    if sent_events.remain() {
        thread::sleep(poll_interval.map_or(ROWS_POLL_INTERVAL, |interval| {
            interval.min(ROWS_POLL_INTERVAL)
        }));
        return Ok(None);
    }
    match poll_interval {
        Some(interval) if !event::poll(interval)? => Ok(None),
        _ => event::read().map(Some),
    }
}

/// A movement, or an action of [`fold()`], waiting for a revision to be loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Waiting {
    action: Action,
    count: Option<usize>,
    revision_index: usize,
}

/// Apply the movement `action`, repeated `count` times, to `viewport` on `rows`, building the
/// missing rows it needs with `builder` (see [`WrappedRows::navigate()`]). If a revision it needs
/// is not loaded, return the movement, which waits for it, and request it from `stream`.
///
/// Fails if a text area outside of the hunks is too narrow to display a grapheme cluster of its
/// line.
fn navigate_or_wait(
    rows: &mut WrappedRows,
    action: Action,
    count: Option<usize>,
    viewport: &mut Viewport,
    height: usize,
    builder: &RowsBuilder,
    stream: &RevisionStream,
) -> io::Result<Option<Waiting>> {
    match rows.navigate(action, count, viewport, height, builder) {
        Ok(()) => Ok(None),
        Err(NotBuilt::NotLoaded(revision_index)) => {
            stream.request(revision_index);
            Ok(Some(Waiting { action, count, revision_index }))
        }
        Err(NotBuilt::TooNarrow(error)) => Err(io::Error::other(error)),
    }
}

/// Whether a match starting on the row a jump starts from is a result of the jump.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartRow {
    Included,
    Excluded,
}

/// What waits for a jump to a match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JumpWait {
    /// Nothing: the pattern is being typed.
    Nothing,
    /// The events after `enter`, `n` or `p`, until `ctrl+c` cancels the jump.
    Events,
}

/// A jump of the cursor to a match, waiting for the matches it needs.
#[derive(Debug, Clone, Copy)]
struct SearchJump {
    direction: Direction,
    /// The row the jump starts from, if there are rows.
    from: Option<Anchor>,
    start_row: StartRow,
    /// The number of stops the cursor goes over, the last one included.
    count: usize,
    wait: JumpWait,
    /// When the key making the jump was read.
    read: Instant,
}

/// Where a jump goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JumpTarget {
    /// Not known yet: the matches it needs are not all known.
    Unknown,
    /// The cursor and the screen go there.
    Found(Viewport),
    /// There is no match.
    NoMatches,
    /// There is no match in the direction of the jump.
    NoMoreMatches,
}

/// The search mode: the search line, and what `escape` restores.
struct SearchMode {
    line: SearchLine,
    /// The row of the cursor when the search mode started, if there are rows, and its row on the
    /// screen.
    start: Option<(Anchor, usize)>,
    /// The search before the search mode started.
    previous: Option<Search>,
    /// The pattern of the search line, unless it is empty.
    pattern: Option<Arc<Pattern>>,
    /// The colors of the pattern, by byte of the search line, once computed.
    pattern_colors: Option<Vec<(Range<usize>, Style)>>,
}

impl SearchMode {
    /// The row the search starts from, if there are rows.
    fn start_anchor(&self) -> Option<Anchor> {
        self.start.map(|(anchor, _)| anchor)
    }
}

/// The viewport whose cursor is on the row of `start`, which is on the row of the screen `start`
/// gives, the first row if there is none, in `rows`.
fn viewport_at(rows: &DisplayedRows, start: Option<(Anchor, usize)>) -> Viewport {
    start.map_or_else(Viewport::default, |(anchor, screen_row)| {
        let cursor = view::find(rows, anchor);
        Viewport {
            cursor,
            top: cursor.saturating_sub(screen_row),
        }
    })
}

/// Whether `event` is a press of `ctrl+c`.
fn is_ctrl_c(event: &Event) -> bool {
    matches!(
        event,
        Event::Key(key)
            if key.is_press()
                && key.code == KeyCode::Char('c')
                && key.modifiers == KeyModifiers::CONTROL
    )
}

/// Hide the matches of `search`, if any, and cancel `jump`.
fn hide_matches(search: Option<&mut Search>, jump: &mut Option<SearchJump>) {
    if let Some(search) = search {
        search.is_shown = false;
    }
    *jump = None;
}

/// What `search` and `mode` display on the rows around the screen of `viewport`, `height` rows
/// tall, and in the status bar, with `message`, in the styles of `theme`.
fn search_display(
    search: Option<&mut Search>,
    mode: Option<&SearchMode>,
    message: Option<&'static str>,
    rows: &DisplayedRows,
    viewport: Viewport,
    height: usize,
    theme: &Theme,
) -> SearchDisplay {
    let (marks, match_count) = match search {
        Some(search) => (
            // The screen may scroll before being drawn.
            search.marks(
                rows,
                viewport.top.saturating_sub(height)..viewport.top + 2 * height,
                viewport.cursor,
            ),
            search.match_count(rows, viewport.cursor),
        ),
        None => Default::default(),
    };
    SearchDisplay {
        marks,
        line: mode.map(|mode| {
            searching::search_line_content(
                &mode.line,
                mode.pattern.as_deref(),
                mode.pattern_colors.as_deref().unwrap_or_default(),
                theme,
            )
        }),
        message: message.map(|message| Line::styled(message, theme.status_bar_content)),
        match_count,
    }
}

/// The search of `pattern`, typed as `typed`, in `direction` from the revision `revision_index`,
/// in a thread of `scope`, if `pattern` isn't empty.
fn start_search<'scope, 'env>(
    scope: &'scope Scope<'scope, 'env>,
    inputs: SearchInputs<'env>,
    pattern: Option<Arc<Pattern>>,
    typed: &str,
    direction: Direction,
    revision_index: usize,
) -> Option<Search> {
    pattern.map(|pattern| {
        Search::start(
            scope,
            inputs,
            pattern,
            typed.to_string(),
            direction,
            revision_index,
        )
    })
}

/// The search of the last pattern of the history, in its direction, from the revision
/// `revision_index`, searched as `settings` says in a thread of `scope`, if any.
fn last_history_search<'scope, 'env>(
    scope: &'scope Scope<'scope, 'env>,
    inputs: SearchInputs<'env>,
    settings: &Settings,
    revision_index: usize,
) -> Option<Search> {
    let entry = search::read_history().pop()?;
    let pattern = Pattern::new(&entry.pattern, settings.search).map(Arc::new);
    start_search(
        scope,
        inputs,
        pattern,
        &entry.pattern,
        entry.direction,
        revision_index,
    )
}

/// The direction `n` (`NextMatch`) or `p` (`PreviousMatch`) goes in, after a search in
/// `search_direction`, as `result_direction` says.
fn jump_direction(
    action: Action,
    search_direction: Direction,
    result_direction: ResultDirection,
) -> Direction {
    let next = match result_direction {
        ResultDirection::Fixed => Direction::Forward,
        ResultDirection::SearchDirection => search_direction,
    };
    if action == Action::NextMatch {
        next
    } else {
        next.reversed()
    }
}

/// Where `jump` goes with the matches of `search` in the rows of `displayed`, on the screen of
/// `viewport`, `height` rows tall: to the stop `jump.count` stops away in its direction, the screen
/// staying still if the stop is displayed on it (not under its sticky header), otherwise moving to
/// put the stop in its middle (unless the first or last row is displayed), once the matches of the
/// revisions displayed there are known. The rows it needs are built at once with `builder`, moving
/// `viewport` with the rows it is on.
///
/// Fails like [`WrappedRows::build_around()`].
fn jump_target(
    jump: &SearchJump,
    search: &mut Search,
    displayed: &mut WrappedRows,
    viewport: &mut Viewport,
    height: usize,
    builder: &RowsBuilder,
) -> Result<JumpTarget, NotBuilt> {
    let revisions_count = displayed.rows.revisions_count();
    let from_revision_index = jump.from.map_or(0, |anchor| anchor.revision_index);
    let revision_indexes: Vec<usize> = match jump.direction {
        Direction::Forward => (from_revision_index..revisions_count).collect(),
        Direction::Backward => (0..=from_revision_index.min(revisions_count.saturating_sub(1)))
            .rev()
            .collect(),
    };
    let mut remaining_count = jump.count.max(1);
    let mut target = None;
    for revision_index in revision_indexes {
        if !search.is_searched_or_searched_next(revision_index) {
            return Ok(JumpTarget::Unknown);
        }
        if !search.has_matches(revision_index) {
            continue;
        }
        displayed.build_now(revision_index, viewport, builder)?;
        let stops = search
            .stops(&displayed.rows, revision_index)
            .expect("the revision is searched and built");
        let from_row = jump
            .from
            .filter(|anchor| anchor.revision_index == revision_index)
            .map(|anchor| view::find(&displayed.rows, anchor));
        let is_result = |row: usize| match (from_row, jump.direction, jump.start_row) {
            (None, ..) => true,
            (Some(from), Direction::Forward, StartRow::Included) => row >= from,
            (Some(from), Direction::Forward, StartRow::Excluded) => row > from,
            (Some(from), Direction::Backward, StartRow::Included) => row <= from,
            (Some(from), Direction::Backward, StartRow::Excluded) => row < from,
        };
        let results: Vec<usize> = match jump.direction {
            Direction::Forward => stops.into_iter().filter(|&row| is_result(row)).collect(),
            Direction::Backward => stops
                .into_iter()
                .rev()
                .filter(|&row| is_result(row))
                .collect(),
        };
        if let Some(&row) = results.get(remaining_count - 1) {
            target = Some(displayed.rows[row].anchor());
            break;
        }
        remaining_count -= results.len();
    }
    let Some(target) = target else {
        return Ok(if search.has_some_match() {
            JumpTarget::NoMoreMatches
        } else if search.is_busy() {
            JumpTarget::Unknown
        } else {
            JumpTarget::NoMatches
        });
    };
    // The upper one of the two middle rows of an even height, like `M`.
    let middle = height.max(1).saturating_sub(1) / 2;
    let row = view::find(&displayed.rows, target);
    displayed.build_around(
        row,
        /* above_count */ middle,
        /* below_count */ height - middle,
        viewport,
        builder,
    )?;
    let cursor = view::find(&displayed.rows, target);
    let covered_rows_count = view::sticky_header(&displayed.rows, *viewport, height)
        .map_or(0, |header| header.rule_row + 1);
    let is_displayed = cursor
        .checked_sub(viewport.top)
        .is_some_and(|screen_row| (covered_rows_count..height).contains(&screen_row));
    let top = if is_displayed {
        viewport.top
    } else {
        cursor
            .saturating_sub(middle)
            .min(displayed.rows.len().saturating_sub(height))
    };
    let unsearched_count = displayed_revision_indexes_between(&displayed.rows, top, top + height)
        .filter(|&revision_index| !search.is_searched_or_searched_next(revision_index))
        .count();
    if unsearched_count > 0 {
        return Ok(JumpTarget::Unknown);
    }
    Ok(JumpTarget::Found(Viewport { cursor, top }))
}

/// Whether `action` is applied by [`fold()`].
fn is_folding(action: Action) -> bool {
    matches!(
        action,
        Action::Expand | Action::Collapse | Action::ToggleFolding
    )
}

/// Apply `action` (`+`, `-` or a double click), with `count`, like [`fold()`]. If a revision it
/// shows is not loaded, return the action, which waits for it, and request it from `stream`.
///
/// Fails if a text area outside of the hunks is too narrow to display a grapheme cluster of its
/// line.
#[allow(clippy::too_many_arguments)]
fn fold_or_wait(
    action: Action,
    count: Option<usize>,
    displayed: &mut WrappedRows,
    rewrapped: Option<&mut WrappedRows>,
    viewport: &mut Viewport,
    pinned_screen_row: &mut Option<usize>,
    height: usize,
    builder: &RowsBuilder,
    expand_context: usize,
    lines_counts: &mut [Option<usize>],
    stream: &RevisionStream,
) -> io::Result<Option<Waiting>> {
    match fold(
        action,
        count,
        displayed,
        rewrapped,
        viewport,
        pinned_screen_row,
        height,
        builder,
        expand_context,
        lines_counts,
    ) {
        Ok(()) => Ok(None),
        Err(NotBuilt::NotLoaded(revision_index)) => {
            stream.request(revision_index);
            Ok(Some(Waiting { action, count, revision_index }))
        }
        Err(NotBuilt::TooNarrow(error)) => Err(io::Error::other(error)),
    }
}

/// Whether the rows of the revision `revision_index` are built in the rows wrapped for `widths`
/// (`displayed`, or `rewrapped` if any): those the job building rows for `widths` builds.
fn job_rows_built(
    displayed: &WrappedRows,
    rewrapped: Option<&WrappedRows>,
    widths: Widths,
    revision_index: usize,
) -> bool {
    [Some(displayed), rewrapped]
        .into_iter()
        .flatten()
        .filter(|rows| rows.widths == widths)
        .any(|rows| rows.rows.is_built(revision_index))
}

/// Apply `action` (`+`, `-` or a double click), with `count`, to what the cursor of `viewport` is
/// on in `displayed`, on a screen `height` rows tall (without the status bar):
/// - on the separation line of a hideable group of revisions (see [`separator_group()`]), `+`
///   shows them, `-` hides them, and a double click does what `+` or `-` would change; the cursor
///   stays on the line, which is then `scrolloff` rows from the side of the screen they are shown
///   on, or at the same screen position once they are hidden (unless the first row stops the
///   screen), and pinned there (see [`Viewport::fit_or_pin()`]);
/// - on the name of a file (or the rule below it), `+` shows its hunks with their own context
///   lines, `-` hides them, and a double click does what `+` or `-` would change;
/// - on a hunk, `+` displays `count` times `expand_context` more unchanged lines on the side the
///   cursor is closer to (below on a tie), and `-` hides on that side the extra unchanged lines
///   between the edge and the line of the cursor, at least `count` times `expand_context`; a
///   double click on the first or last row of the hunk is `+` above or below it, elsewhere `-`.
///
/// The rows of the revision are built again at once with `builder`, its estimated number of lines
/// updated in `lines_counts`, and those of `rewrapped` built again later. The cursor stays on its
/// line, at the same screen position (unless the first or last row stops the screen): if `-`
/// hides it, it goes to the nearest line left towards the changes.
///
/// Fails like [`WrappedRows::build_now()`], before changing anything if a revision to show next to
/// a separation line is not loaded (see [`unloaded_revision_next_to_line()`]).
#[allow(clippy::too_many_arguments)]
fn fold(
    action: Action,
    count: Option<usize>,
    displayed: &mut WrappedRows,
    rewrapped: Option<&mut WrappedRows>,
    viewport: &mut Viewport,
    pinned_screen_row: &mut Option<usize>,
    height: usize,
    builder: &RowsBuilder,
    expand_context: usize,
    lines_counts: &mut [Option<usize>],
) -> Result<(), NotBuilt> {
    let rows = &displayed.rows;
    let cursor = viewport.cursor;
    if let Some(group) = separator_group(rows, cursor, builder.inputs) {
        return fold_group(
            action,
            group,
            displayed,
            rewrapped,
            viewport,
            pinned_screen_row,
            height,
            builder,
            lines_counts,
        );
    }
    let Some(target) = view::fold_target(rows, cursor) else {
        return Ok(());
    };
    let foldings = builder.inputs.foldings;
    let revision_index = match target {
        FoldTarget::FileName { revision_index, .. } | FoldTarget::Hunk { revision_index, .. } => {
            revision_index
        }
    };
    let revision = &builder.inputs.revisions[revision_index];
    let files = view::displayed_files(revision);
    let mut folding = (*foldings.get(revision_index)).clone();
    let mut towards = None;
    match target {
        FoldTarget::FileName { file_index, .. } => {
            let file_folding = folding.files.entry(file_index).or_default();
            let shows = match action {
                Action::Expand => true,
                Action::Collapse => false,
                _ => file_folding.hidden,
            };
            if shows {
                *file_folding = FileFolding::default();
            } else {
                file_folding.hidden = true;
            }
        }
        FoldTarget::Hunk {
            file_index,
            displayed_hunk_index,
            row_indexes,
            ..
        } => {
            let file = &files[file_index];
            let before_lines_count = view::before_lines_count(file);
            let extra_contexts = folding.extra_contexts(file_index, file.hunks.len());
            let displayed_hunks =
                folding::displayed_hunks(&file.hunks, &extra_contexts, before_lines_count);
            let Some(displayed_hunk) = displayed_hunks.get(displayed_hunk_index) else {
                return Ok(());
            };
            let (first, last) = (*row_indexes.start(), *row_indexes.end());
            let closest = if cursor - first < last - cursor {
                Edge::Top
            } else {
                Edge::Bottom
            };
            let (expands, edge) = match action {
                Action::Expand => (true, closest),
                Action::Collapse => (false, closest),
                _ if cursor == first => (true, Edge::Top),
                _ if cursor == last => (true, Edge::Bottom),
                _ => (false, closest),
            };
            let lines_count = expand_context.saturating_mul(count.unwrap_or(1));
            let file_extra_contexts =
                &mut folding.files.entry(file_index).or_default().extra_contexts;
            if expands {
                folding::expand(
                    &file.hunks,
                    before_lines_count,
                    displayed_hunk,
                    edge,
                    lines_count,
                    file_extra_contexts,
                );
            } else {
                // The lines between the edge and the line of the cursor, included.
                let to_cursor_count = match edge {
                    Edge::Top => rows[cursor].line_index - rows[first].line_index + 1,
                    Edge::Bottom => rows[last].line_index - rows[cursor].line_index + 1,
                };
                folding::collapse(
                    displayed_hunk,
                    edge,
                    lines_count.max(to_cursor_count),
                    file_extra_contexts,
                );
                towards = Some(edge);
            }
        }
    }
    if !foldings.set(revision_index, folding) {
        return Ok(());
    }
    let key = view::row_key(rows, cursor);
    let screen_row = cursor.saturating_sub(viewport.top);
    rebuild_folded(
        revision_index,
        displayed,
        rewrapped,
        viewport,
        builder,
        lines_counts,
    )?;
    if let Some(row_index) = key.and_then(|key| view::find_row_key(&displayed.rows, key, towards)) {
        viewport.cursor = row_index;
        viewport.top = row_index.saturating_sub(screen_row);
    }
    Ok(())
}

/// Build again at once with `builder` the rows of the revision `revision_index` of `displayed`,
/// whose folding changed, moving `viewport` with the rows it is on, and later those of `rewrapped`,
/// and update its estimated number of lines in `lines_counts`.
///
/// Fails like [`WrappedRows::rebuild()`].
fn rebuild_folded(
    revision_index: usize,
    displayed: &mut WrappedRows,
    rewrapped: Option<&mut WrappedRows>,
    viewport: &mut Viewport,
    builder: &RowsBuilder,
    lines_counts: &mut [Option<usize>],
) -> Result<(), NotBuilt> {
    displayed.rebuild(revision_index, viewport, builder)?;
    if let Some(rewrapped) = rewrapped {
        rewrapped.rows.unbuild(revision_index);
        if let Some(rows_job) = builder.rows_job
            && rows_job.widths == rewrapped.widths
        {
            rows_job.add(revision_index);
        }
    }
    let folding = builder.inputs.foldings.get(revision_index);
    lines_counts[revision_index] =
        estimated_lines_count(builder.inputs.revisions.get(revision_index), &folding);
    Ok(())
}

/// Mark as not built the rows of the revision `revision_index` of `displayed` and `rewrapped`,
/// whose folding changed, so that they are built later with `builder`, and update its estimated
/// number of lines in `lines_counts`.
fn unbuild_folded(
    revision_index: usize,
    displayed: &mut WrappedRows,
    rewrapped: Option<&mut WrappedRows>,
    builder: &RowsBuilder,
    lines_counts: &mut [Option<usize>],
) {
    for rows in iter::once(displayed).chain(rewrapped) {
        rows.rows.unbuild(revision_index);
        // A revision not loaded is added to the job once it is.
        if let Some(rows_job) = builder.rows_job
            && rows_job.widths == rows.widths
            && is_buildable(builder.inputs, revision_index)
        {
            rows_job.add(revision_index);
        }
    }
    let folding = builder.inputs.foldings.get(revision_index);
    lines_counts[revision_index] =
        estimated_lines_count(builder.inputs.revisions.get(revision_index), &folding);
}

/// The estimated number of lines of `revision`, if it is loaded, shown as `folding` says (see
/// [`view::estimated_lines_count()`]): 0 if it is hidden, even if it is not loaded.
fn estimated_lines_count(revision: Option<&Revision>, folding: &RevisionFolding) -> Option<usize> {
    if folding.hidden {
        Some(0)
    } else {
        revision.map(|revision| view::estimated_lines_count(revision, folding))
    }
}

/// The hideable group of revisions (see [`crate::model::RevisionGroups::hideable()`]) whose separation line is
/// the row `row_index` of `rows`, if it is one: for the unpushed commits, the line above the index;
/// for the todo list entries, the line below the last revision while they are hidden, otherwise
/// the line above the first one.
fn separator_group(
    rows: &DisplayedRows,
    row_index: usize,
    inputs: RowsInputs,
) -> Option<HideableGroup> {
    let row = rows.get(row_index)?;
    if row.file_index.is_some() || !matches!(row.content, Content::Rule(_)) {
        return None;
    }
    let revision_index = row.revision_index;
    let groups = inputs.revisions.groups();
    let folding = inputs.foldings.get(revision_index);
    let is_hideable = |group| groups.hideable(group).is_some();
    let is_first_row = rows.first_row_index(revision_index) == Some(row_index);
    if is_first_row && folding.separator_above.is_some() {
        if is_hideable(HideableGroup::UnpushedCommits) && revision_index == groups.uncommitted.start
        {
            Some(HideableGroup::UnpushedCommits)
        } else if is_hideable(HideableGroup::TodoEntries)
            && revision_index == groups.todo_entries.start
        {
            Some(HideableGroup::TodoEntries)
        } else {
            None
        }
    } else if folding.separator_below.is_some()
        && is_hideable(HideableGroup::TodoEntries)
        && !groups.todo_entries.contains(&revision_index)
    {
        Some(HideableGroup::TodoEntries)
    } else {
        None
    }
}

/// Whether each hideable group of the revisions of `inputs` is shown.
fn shown_groups(inputs: RowsInputs) -> ShownGroups {
    let groups = inputs.revisions.groups();
    let is_shown = |group| {
        groups
            .hideable(group)
            .is_some_and(|range| !inputs.foldings.get(range.start).hidden)
    };
    ShownGroups {
        unpushed_commits: is_shown(HideableGroup::UnpushedCommits),
        todo_entries: is_shown(HideableGroup::TodoEntries),
    }
}

/// Apply `action` (`+`, `-` or a double click) to the separation line of the hideable `group`, the
/// cursor of `viewport` being on it (see [`fold()`]).
///
/// Fails like [`fold()`].
#[allow(clippy::too_many_arguments)]
fn fold_group(
    action: Action,
    group: HideableGroup,
    displayed: &mut WrappedRows,
    mut rewrapped: Option<&mut WrappedRows>,
    viewport: &mut Viewport,
    pinned_screen_row: &mut Option<usize>,
    height: usize,
    builder: &RowsBuilder,
    lines_counts: &mut [Option<usize>],
) -> Result<(), NotBuilt> {
    let inputs = builder.inputs;
    let groups = inputs.revisions.groups();
    let Some(group_revision_indexes) = groups.hideable(group) else {
        return Ok(());
    };
    let shown = shown_groups(inputs);
    let is_shown = shown.is_shown(group);
    let shows = match action {
        Action::Expand => true,
        Action::Collapse => false,
        _ => !is_shown,
    };
    if shows == is_shown {
        return Ok(());
    }
    let shown = shown.with(group, shows);
    if shows
        && let Some(revision_index) = unloaded_revision_next_to_line(inputs, group, shown, height)
    {
        return Err(NotBuilt::NotLoaded(revision_index));
    }
    let screen_row =
        pinned_screen_row.unwrap_or_else(|| viewport.cursor.saturating_sub(viewport.top));
    for revision_index in 0..inputs.revisions.len() {
        let files = inputs.foldings.get(revision_index).files.clone();
        let folding = folding::group_folding(revision_index, groups, shown, files);
        if !inputs.foldings.set(revision_index, folding) {
            continue;
        }
        if shows && group_revision_indexes.contains(&revision_index) {
            // Built later, but for the rows displayed around the line.
            unbuild_folded(
                revision_index,
                displayed,
                rewrapped.as_deref_mut(),
                builder,
                lines_counts,
            );
        } else {
            rebuild_folded(
                revision_index,
                displayed,
                rewrapped.as_deref_mut(),
                viewport,
                builder,
                lines_counts,
            )?;
        }
    }
    // A row next to the line, which the rows of the shown revisions are built around.
    let next_row_index = match group {
        HideableGroup::UnpushedCommits => displayed.rows.revision_start(groups.uncommitted.start),
        HideableGroup::TodoEntries => displayed.rows.revision_start(groups.todo_entries.start) - 1,
    };
    match displayed.build_around(next_row_index, height, height, viewport, builder) {
        // The revisions further from the line are built once loaded.
        Ok(()) | Err(NotBuilt::NotLoaded(_)) => {}
        Err(error @ NotBuilt::TooNarrow(_)) => return Err(error),
    }
    let rows = &displayed.rows;
    let line_row_index = match group {
        HideableGroup::UnpushedCommits => rows.revision_start(groups.uncommitted.start),
        HideableGroup::TodoEntries if shows => rows.revision_start(groups.todo_entries.start),
        // The line is the last row of the revision above the hidden entries.
        HideableGroup::TodoEntries => rows.revision_start(groups.todo_entries.start) - 1,
    };
    viewport.cursor = line_row_index;
    let scrolloff = viewport::scrolloff(height);
    let line_screen_row = match group {
        _ if !shows => screen_row.min(line_row_index),
        HideableGroup::UnpushedCommits => scrolloff,
        HideableGroup::TodoEntries => height.saturating_sub(scrolloff + 1),
    };
    *pinned_screen_row = Some(line_screen_row);
    viewport.top = line_row_index.saturating_sub(line_screen_row);
    Ok(())
}

/// The first revision not loaded of the hideable `group`, shown as `shown` says, among those
/// displayed by the `height` rows next to its separation line, if any: the revisions from the line
/// until their lines fill these rows.
fn unloaded_revision_next_to_line(
    inputs: RowsInputs,
    group: HideableGroup,
    shown: ShownGroups,
    height: usize,
) -> Option<usize> {
    let groups = inputs.revisions.groups();
    let group_revision_indexes = groups.hideable(group)?;
    let from_line: Vec<_> = match group {
        HideableGroup::UnpushedCommits => group_revision_indexes.rev().collect(),
        HideableGroup::TodoEntries => group_revision_indexes.collect(),
    };
    let mut lines_count = 0;
    for revision_index in from_line {
        if lines_count >= height {
            return None;
        }
        let Some(revision) = inputs.revisions.get(revision_index) else {
            return Some(revision_index);
        };
        let files = inputs.foldings.get(revision_index).files.clone();
        let folding = folding::group_folding(revision_index, groups, shown, files);
        // A lower bound of its number of rows.
        lines_count += view::estimated_lines_count(revision, &folding);
    }
    None
}

/// Whether `event` only moves the cursor or the screen, or does nothing: a key release, a key
/// press of a movement or of a digit, or a turn of the mouse wheel.
fn is_movement(event: &Event) -> bool {
    match event {
        Event::Key(key) if !key.is_press() => true,
        Event::Key(_) => matches!(
            action(event),
            Some(
                Action::Down
                    | Action::Up
                    | Action::ScrollDown
                    | Action::ScrollUp
                    | Action::HalfPageDown
                    | Action::HalfPageUp
                    | Action::PageDown
                    | Action::PageUp
                    | Action::First
                    | Action::Last
                    | Action::ScreenTop
                    | Action::ScreenMiddle
                    | Action::ScreenBottom
                    | Action::NextRevision
                    | Action::PreviousRevision
                    | Action::NextFileOrRevision
                    | Action::PreviousFileOrRevision
                    | Action::Digit(_)
            )
        ),
        Event::Mouse(mouse) => matches!(
            mouse.kind,
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp
        ),
        _ => false,
    }
}

/// If the last of `pending_events` is `g` or `G`, whose result doesn't depend on the movements
/// before it, drop the movements before it (see [`is_movement()`]), back to the first event that
/// isn't one. Return whether the events before it are all dropped: the movement waiting for its
/// revisions, if any, is then useless too.
fn drop_movements_before_jump(pending_events: &mut VecDeque<Event>) -> bool {
    let Some(jump) = pending_events.back() else {
        return false;
    };
    if !matches!(action(jump), Some(Action::First | Action::Last)) {
        return false;
    }
    let jump_index = pending_events.len() - 1;
    let kept_count = pending_events
        .range(..jump_index)
        .rposition(|event| !is_movement(event))
        .map_or(0, |index| index + 1);
    pending_events.drain(kept_count..jump_index);
    kept_count == 0
}

/// Stop receiving the mouse events and the pasted texts, and give the mouse pointer its default
/// shape back.
fn release_input() -> io::Result<()> {
    execute!(
        io::stdout(),
        DisableMouseCapture,
        DisableBracketedPaste,
        SetPointerShape(PointerShape::Default)
    )
}

/// The widths the rows are wrapped for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Widths {
    /// Width of the screen.
    width: u16,
    /// Width of the left half of the split rows.
    left_width: u16,
}

/// What the rows of a revision are built from, but their widths and syntax colors.
#[derive(Clone, Copy)]
struct RowsInputs<'env> {
    revisions: &'env Revisions,
    foldings: &'env Foldings,
    pairs_cache: &'env PairsCache,
    theme: &'env Theme,
    dates: &'env DateDisplay,
}

/// The syntax colors of the displayed files of the revisions, computed in the background, those of
/// the revisions nearest to the screen first, and the rows of the revisions built again with them.
/// Dropping it cancels it.
struct ColorJob {
    queue: Arc<ColorQueue>,
    /// Receives what the threads computed.
    events: Receiver<ColorEvent>,
}

/// What the threads of a [`ColorJob`] computed.
enum ColorEvent {
    /// The displayed files of all the revisions are parsed (and their colors computed).
    WholeContentParsed,
    Rows(BuiltRows),
}

/// The rows of a revision, built in the background.
struct BuiltRows {
    revision_index: usize,
    widths: Widths,
    /// What is shown of the revision in the rows.
    folding: Arc<RevisionFolding>,
    /// The syntax of the revision they are built with, if it was computed.
    syntax: Option<Arc<RevisionSyntax>>,
    /// See [`view::revision_rows()`].
    rows: Result<Vec<Row>, RowsError>,
}

/// The work shared by the threads of a [`ColorJob`].
struct ColorQueue {
    tasks: Mutex<ColorTasks>,
    /// Notified when a task can start, and when the job is dropped.
    changed: Condvar,
    cancellation: AtomicBool,
    /// The index of the first revision displayed on the screen.
    focus: AtomicUsize,
}

/// The work of a [`ColorJob`] not started yet.
struct ColorTasks {
    /// By revision whose displayed files are not all started, the index of the next one whose
    /// syntax is to be computed.
    next_file_indexes: BTreeMap<usize, usize>,
    /// By revision, the syntax of its displayed files computed so far, until they all are.
    files_syntax: Vec<Vec<Option<FileSyntax>>>,
    /// The grammars being built in the background, which the moved lines of the revisions with
    /// files of their languages wait for.
    pending_grammars: BTreeSet<String>,
    /// By revision whose displayed files are all parsed, but which waits for pending grammars: the
    /// ignored starts of its lines, and the grammars of its files.
    waiting: BTreeMap<usize, (IgnoredLens, BTreeSet<String>)>,
    /// The number of displayed files whose colors are not computed yet.
    remaining_files_count: usize,
    /// The revisions whose rows are to be built, in the order they are requested.
    rows_requests: VecDeque<usize>,
    /// The revisions whose rows are being built.
    rows_in_progress: BTreeSet<usize>,
    /// The widths the rows are built for, once known.
    widths: Option<Widths>,
    /// The only revisions whose colors are computed, if they are restricted (see
    /// [`ColorJob::restrict_to()`]).
    restriction: Option<Range<usize>>,
}

/// What a cancelled [`ColorJob`] leaves to the next one: the syntax it computed, and the rows
/// requested from it that it didn't send.
struct CancelledJob {
    /// See [`ColorTasks::files_syntax`].
    files_syntax: Vec<Vec<Option<FileSyntax>>>,
    /// See [`ColorTasks::waiting`].
    waiting: BTreeMap<usize, (IgnoredLens, BTreeSet<String>)>,
    /// See [`ColorTasks::take_unsent_rows_requests()`].
    rows_requests: VecDeque<usize>,
    /// See [`ColorTasks::widths`].
    widths: Option<Widths>,
}

/// A task of the threads of a [`ColorJob`].
enum ColorTask {
    /// Compute the syntax colors of the displayed file `file_index` of the revision
    /// `revision_index`.
    File {
        revision_index: usize,
        file_index: usize,
    },
    /// Build the rows of the revision `revision_index` for `widths`.
    Rows {
        revision_index: usize,
        widths: Widths,
    },
}

impl ColorTasks {
    /// Make `pending_grammars` the grammars being built, and stop waiting for the revisions that
    /// no longer wait for a grammar. Return these revisions, with the ignored starts of their
    /// lines.
    fn settle(&mut self, pending_grammars: &BTreeSet<String>) -> Vec<(usize, IgnoredLens)> {
        self.pending_grammars.clone_from(pending_grammars);
        let settled_indexes: Vec<_> = self
            .waiting
            .iter()
            .filter(|(_, (_, grammars))| grammars.is_disjoint(pending_grammars))
            .map(|(&revision_index, _)| revision_index)
            .collect();
        settled_indexes
            .into_iter()
            .map(|revision_index| {
                let (ignored_lens, _) = self
                    .waiting
                    .remove(&revision_index)
                    .expect("the revision waits");
                (revision_index, ignored_lens)
            })
            .collect()
    }

    /// Take the revisions whose rows are requested but not sent: those being built, then the
    /// others in the order they are requested.
    fn take_unsent_rows_requests(&mut self) -> VecDeque<usize> {
        let mut rows_requests: VecDeque<_> =
            mem::take(&mut self.rows_in_progress).into_iter().collect();
        rows_requests.append(&mut self.rows_requests);
        rows_requests
    }

    /// Take the next task: the rows requested first, else the next displayed file of the revision
    /// nearest to the revision `focus_index` (the one below it on a tie), among those of the
    /// restriction, if any.
    fn take_next(&mut self, focus_index: usize) -> Option<ColorTask> {
        if let Some(widths) = self.widths
            && let Some(revision_index) = self.rows_requests.pop_front()
        {
            self.rows_in_progress.insert(revision_index);
            return Some(ColorTask::Rows { revision_index, widths });
        }
        let allowed = self.restriction.clone().unwrap_or(0..usize::MAX);
        let middle = focus_index.clamp(allowed.start, allowed.end);
        let below = self.next_file_indexes.range(middle..allowed.end).next();
        let above = self
            .next_file_indexes
            .range(allowed.start..middle)
            .next_back();
        let revision_index = match (above, below) {
            (Some((&above, _)), Some((&below, _))) if focus_index - above < below - focus_index => {
                above
            }
            (_, Some((&below, _))) => below,
            (above, None) => *above?.0,
        };
        let next_file_index = self
            .next_file_indexes
            .get_mut(&revision_index)
            .expect("the revision has files not started");
        let file_index = *next_file_index;
        let revision_files_syntax = &self.files_syntax[revision_index];
        match (file_index + 1..revision_files_syntax.len())
            .find(|&index| revision_files_syntax[index].is_none())
        {
            Some(index) => *next_file_index = index,
            None => {
                self.next_file_indexes.remove(&revision_index);
            }
        }
        Some(ColorTask::File { revision_index, file_index })
    }
}

/// Set in `syntax` the syntax of the loaded revisions `revision_indexes` of `revisions` without
/// displayed files, known at once, unless it is set.
fn set_syntax_without_files(
    revisions: &Revisions,
    revision_indexes: impl IntoIterator<Item = usize>,
    syntax: &RevisionsSyntax,
) {
    for revision_index in revision_indexes {
        if let Some(revision) = revisions.get(revision_index)
            && view::displayed_files(revision).is_empty()
            && syntax.get(revision_index).is_none()
        {
            syntax.set(
                revision_index,
                Arc::new(RevisionSyntax {
                    colors: Vec::new(),
                    ignored_lens: Some(Arc::default()),
                    missing_grammars: Vec::new(),
                }),
            );
        }
    }
}

impl ColorJob {
    /// Start computing, in threads of `scope`, the syntax of the displayed files of each loaded
    /// revision of `inputs` (see [`Self::add_revisions()`] for the others) with `highlighting`,
    /// those of the revisions nearest to the focus (see [`Self::set_focus()`]) first, setting it
    /// in `syntax` (made for these revisions), and building the rows requested with
    /// [`Self::request_rows()`]. The moved lines of a revision with a file of a language whose
    /// grammar is among `pending_grammars` wait for it (see [`Self::settle()`]). The syntax
    /// computed by the previous job, if any (`previous`, with the grammars built since), is kept,
    /// but that of the files whose missing grammars include one of these grammars; the rows
    /// requested from it and not sent are built for its widths.
    fn spawn<'scope, 'env>(
        scope: &'scope Scope<'scope, 'env>,
        inputs: RowsInputs<'env>,
        highlighting: Arc<Highlighting>,
        syntax: &'env RevisionsSyntax,
        pending_grammars: BTreeSet<String>,
        previous: Option<(CancelledJob, &BTreeSet<String>)>,
    ) -> Self {
        let revisions = inputs.revisions;
        let no_grammars = BTreeSet::new();
        let (
            mut previous_files_syntax,
            mut previous_waiting,
            rows_requests,
            widths,
            built_grammars,
        ) = match previous {
            Some((cancelled, built_grammars)) => (
                cancelled.files_syntax,
                cancelled.waiting,
                cancelled.rows_requests,
                cancelled.widths,
                built_grammars,
            ),
            None => (
                Vec::new(),
                BTreeMap::new(),
                VecDeque::new(),
                None,
                &no_grammars,
            ),
        };
        let mut waiting = BTreeMap::new();
        let files_syntax: Vec<Vec<Option<FileSyntax>>> = (0..revisions.len())
            .map(|revision_index| {
                // Its syntax is computed once it is loaded (see `Self::add_revisions()`).
                let Some(revision) = revisions.get(revision_index) else {
                    return Vec::new();
                };
                let files_count = view::displayed_files(revision).len();
                let started = previous_files_syntax
                    .get_mut(revision_index)
                    .map(mem::take)
                    .unwrap_or_default();
                let unparsed = || iter::repeat_with(|| None).take(files_count).collect();
                let kept: Vec<Option<FileSyntax>> = if !started.is_empty() {
                    started
                } else if let Some(revision_syntax) = syntax.get(revision_index) {
                    let is_parsed_again = revision_syntax
                        .missing_grammars
                        .iter()
                        .any(|missing_grammars| !missing_grammars.is_disjoint(built_grammars));
                    if !is_parsed_again {
                        // Its syntax is kept whole, its moved lines still waiting if they were.
                        waiting.extend(previous_waiting.remove_entry(&revision_index));
                        return Vec::new();
                    }
                    let ignored_lens = revision_syntax.ignored_lens.as_deref().or_else(|| {
                        previous_waiting
                            .get(&revision_index)
                            .map(|(ignored_lens, _)| ignored_lens)
                    });
                    match ignored_lens {
                        Some(ignored_lens) => revision_syntax
                            .colors
                            .iter()
                            .zip(ignored_lens)
                            .zip(&revision_syntax.missing_grammars)
                            .map(|((colors, ignored_lens), missing_grammars)| {
                                Some(FileSyntax {
                                    colors: colors.clone(),
                                    ignored_lens: ignored_lens.clone(),
                                    missing_grammars: missing_grammars.clone(),
                                })
                            })
                            .collect(),
                        None => unparsed(),
                    }
                } else {
                    unparsed()
                };
                kept.into_iter()
                    .map(|file_syntax| {
                        file_syntax.filter(|file_syntax| {
                            file_syntax.missing_grammars.is_disjoint(built_grammars)
                        })
                    })
                    .collect()
            })
            .collect();
        set_syntax_without_files(revisions, 0..revisions.len(), syntax);
        let next_file_indexes = files_syntax
            .iter()
            .enumerate()
            .filter_map(|(revision_index, revision_files_syntax)| {
                let file_index = revision_files_syntax.iter().position(Option::is_none)?;
                Some((revision_index, file_index))
            })
            .collect();
        let remaining_files_count = files_syntax
            .iter()
            .flatten()
            .filter(|file_syntax| file_syntax.is_none())
            .count();
        let queue = Arc::new(ColorQueue {
            tasks: Mutex::new(ColorTasks {
                next_file_indexes,
                files_syntax,
                pending_grammars: pending_grammars.clone(),
                waiting,
                remaining_files_count,
                rows_requests,
                rows_in_progress: BTreeSet::new(),
                widths,
                restriction: None,
            }),
            changed: Condvar::new(),
            cancellation: AtomicBool::new(false),
            focus: AtomicUsize::new(0),
        });
        let (sender, events) = mpsc::channel();
        if remaining_files_count == 0 {
            let _ = sender.send(ColorEvent::WholeContentParsed);
        }
        for _ in 0..log::threads_count() {
            let queue = Arc::clone(&queue);
            let highlighting = Arc::clone(&highlighting);
            let sender = sender.clone();
            scope.spawn(move || {
                while let Some(task) = queue.wait_for_task() {
                    let event = match task {
                        ColorTask::File { revision_index, file_index } => {
                            let files = view::displayed_files(&revisions[revision_index]);
                            let file_syntax = highlighting.file_syntax(&files[file_index]);
                            let mut tasks = queue.lock_tasks();
                            // The syntax computed is taken once the job is cancelled.
                            if queue.cancellation.load(Ordering::Relaxed) {
                                break;
                            }
                            let revision_files_syntax = &mut tasks.files_syntax[revision_index];
                            revision_files_syntax[file_index] = Some(file_syntax);
                            if revision_files_syntax.iter().all(Option::is_some) {
                                let ((colors, missing_grammars), ignored_lens): (
                                    (Vec<_>, Vec<_>),
                                    IgnoredLens,
                                ) = revision_files_syntax
                                    .drain(..)
                                    .flatten()
                                    .map(|file_syntax| {
                                        (
                                            (file_syntax.colors, file_syntax.missing_grammars),
                                            file_syntax.ignored_lens,
                                        )
                                    })
                                    .unzip();
                                let grammars: BTreeSet<_> = files
                                    .iter()
                                    .flat_map(|file| highlighting.grammars(file))
                                    .collect();
                                let ignored_lens = if grammars.is_disjoint(&tasks.pending_grammars)
                                {
                                    Some(Arc::new(ignored_lens))
                                } else {
                                    tasks
                                        .waiting
                                        .insert(revision_index, (ignored_lens, grammars));
                                    None
                                };
                                syntax.set(
                                    revision_index,
                                    Arc::new(RevisionSyntax {
                                        colors,
                                        ignored_lens,
                                        missing_grammars,
                                    }),
                                );
                            }
                            tasks.remaining_files_count -= 1;
                            if tasks.remaining_files_count > 0 {
                                continue;
                            }
                            ColorEvent::WholeContentParsed
                        }
                        ColorTask::Rows { revision_index, widths } => {
                            let built = build_rows(
                                inputs,
                                Some(syntax),
                                revision_index,
                                widths,
                                &queue.cancellation,
                            );
                            let mut tasks = queue.lock_tasks();
                            // The rows not sent are requested from the next job.
                            if queue.cancellation.load(Ordering::Relaxed) {
                                break;
                            }
                            tasks.rows_in_progress.remove(&revision_index);
                            // Sent with the lock held, so that the rows requested are either sent
                            // or taken by `ColorJob::cancel()`.
                            let _ = sender.send(ColorEvent::Rows(built));
                            continue;
                        }
                    };
                    // The job may have been dropped.
                    let _ = sender.send(event);
                }
            });
        }
        let job = Self { queue, events };
        // The moved lines of the revisions whose syntax is kept may no longer wait.
        job.settle(&pending_grammars, syntax);
        job
    }

    /// Compute also the syntax of the displayed files of the revisions `revision_indexes`, loaded
    /// since the job started, but those whose syntax it computes already.
    ///
    /// Returns whether files are added.
    fn add_revisions(
        &self,
        revisions: &Revisions,
        revision_indexes: &[usize],
        syntax: &RevisionsSyntax,
    ) -> bool {
        let mut tasks = self.queue.lock_tasks();
        let added_indexes: Vec<_> = revision_indexes
            .iter()
            .copied()
            .filter(|revision_index| {
                syntax.get(*revision_index).is_none()
                    && tasks.files_syntax[*revision_index].is_empty()
                    && !tasks.waiting.contains_key(revision_index)
            })
            .collect();
        let added_files_count: usize = added_indexes
            .iter()
            .map(|&revision_index| {
                let files_count = view::displayed_files(&revisions[revision_index]).len();
                if files_count > 0 {
                    tasks.files_syntax[revision_index] =
                        iter::repeat_with(|| None).take(files_count).collect();
                    tasks.next_file_indexes.insert(revision_index, 0);
                }
                files_count
            })
            .sum();
        set_syntax_without_files(revisions, added_indexes, syntax);
        tasks.remaining_files_count += added_files_count;
        self.queue.changed.notify_all();
        added_files_count > 0
    }

    /// Cancel the job, and take what it leaves to the next one: after it, the job only sends the
    /// events sent before.
    fn cancel(&self) -> CancelledJob {
        self.queue.cancellation.store(true, Ordering::Relaxed);
        let mut tasks = self.queue.lock_tasks();
        self.queue.changed.notify_all();
        CancelledJob {
            files_syntax: mem::take(&mut tasks.files_syntax),
            waiting: mem::take(&mut tasks.waiting),
            rows_requests: tasks.take_unsent_rows_requests(),
            widths: tasks.widths,
        }
    }

    /// Build the rows of the revision `revision_index` with its syntax colors, before computing
    /// other colors, once the widths are set (see [`Self::set_widths()`]).
    fn request_rows(&self, revision_index: usize) {
        self.queue
            .lock_tasks()
            .rows_requests
            .push_back(revision_index);
        self.queue.changed.notify_one();
    }

    /// Build the rows for `widths` from now on.
    fn set_widths(&self, widths: Widths) {
        let mut tasks = self.queue.lock_tasks();
        if tasks.widths != Some(widths) {
            tasks.widths = Some(widths);
            self.queue.changed.notify_all();
        }
    }

    /// Compute first the colors of the revisions nearest to the revision `revision_index`.
    fn set_focus(&self, revision_index: usize) {
        self.queue.focus.store(revision_index, Ordering::Relaxed);
    }

    /// Compute only the colors of the revisions `revision_indexes`, if any, otherwise of all of
    /// them.
    fn restrict_to(&self, revision_indexes: Option<Range<usize>>) {
        let mut tasks = self.queue.lock_tasks();
        if tasks.restriction != revision_indexes {
            tasks.restriction = revision_indexes;
            self.queue.changed.notify_all();
        }
    }

    /// Make `pending_grammars` the grammars being built, and set in `syntax` the ignored starts of
    /// the lines of the revisions that no longer wait for a grammar, so that their moved lines are
    /// computed.
    fn settle(&self, pending_grammars: &BTreeSet<String>, syntax: &RevisionsSyntax) {
        let settled = self.queue.lock_tasks().settle(pending_grammars);
        for (revision_index, ignored_lens) in settled {
            let (colors, missing_grammars) = syntax
                .get(revision_index)
                .map(|revision_syntax| {
                    (
                        revision_syntax.colors.clone(),
                        revision_syntax.missing_grammars.clone(),
                    )
                })
                .unwrap_or_default();
            syntax.set(
                revision_index,
                Arc::new(RevisionSyntax {
                    colors,
                    ignored_lens: Some(Arc::new(ignored_lens)),
                    missing_grammars,
                }),
            );
        }
    }
}

impl ColorQueue {
    fn lock_tasks(&self) -> MutexGuard<'_, ColorTasks> {
        self.tasks
            .lock()
            .expect("no thread panics while holding the lock")
    }

    /// Wait for the next task and take it. `None` once the job is dropped.
    fn wait_for_task(&self) -> Option<ColorTask> {
        let mut tasks = self.lock_tasks();
        loop {
            if self.cancellation.load(Ordering::Relaxed) {
                return None;
            }
            if let Some(task) = tasks.take_next(self.focus.load(Ordering::Relaxed)) {
                return Some(task);
            }
            tasks = self
                .changed
                .wait(tasks)
                .expect("no thread panics while holding the lock");
        }
    }
}

impl Drop for ColorJob {
    fn drop(&mut self) {
        self.queue.cancellation.store(true, Ordering::Relaxed);
        // Under the lock, so that no thread is between its check and its wait.
        let _tasks = self.queue.lock_tasks();
        self.queue.changed.notify_all();
    }
}

/// Computes the syntax of the displayed files of the revisions in the background, again for those
/// whose parse needed grammars once they are built in the background (with `build-grammars`), and
/// the rows requested with it.
struct Colorizer<'scope, 'env> {
    scope: &'scope Scope<'scope, 'env>,
    inputs: RowsInputs<'env>,
    settings: &'env SyntaxSettings,
    syntax: &'env RevisionsSyntax,
    /// The highlighting of the job.
    highlighting: Arc<Highlighting>,
    job: ColorJob,
    /// The events of the grammars built in the background, until they are all processed.
    builds: Option<Receiver<BuildEvent>>,
    /// The grammars being built in the background.
    pending_grammars: BTreeSet<String>,
    /// The missing grammars of the files of the revisions loaded while grammars were being built,
    /// built once those are.
    queued_grammars: BTreeSet<String>,
    /// Whether building the grammars failed for lack of a compiler: no other build is started.
    is_compiler_missing: bool,
    /// The grammars that cannot be fetched or built, with their error.
    failures: Vec<(String, String)>,
    /// Whether the files whose grammar is built at startup are parsed: a color job has parsed all
    /// the displayed files.
    whole_content_parsed: bool,
}

impl<'scope, 'env> Colorizer<'scope, 'env> {
    /// Start computing, in threads of `scope`, the syntax of the displayed files of the loaded
    /// revisions of `inputs` (see [`Self::add_revisions()`] for the others) with `highlighting`
    /// (made with `settings`), setting it in `syntax`, and
    /// building their missing grammars in the background (but those that failed with this
    /// version according to `state`), if `settings` say so.
    fn start(
        scope: &'scope Scope<'scope, 'env>,
        inputs: RowsInputs<'env>,
        settings: &'env SyntaxSettings,
        highlighting: Highlighting,
        syntax: &'env RevisionsSyntax,
        state: &State,
    ) -> Self {
        let pending_grammars: BTreeSet<_> = if settings.build_grammars {
            highlighting
                .missing_grammars(inputs.revisions.loaded().flat_map(view::displayed_files))
                .into_iter()
                .filter(|grammar| !state.has_failed(grammar))
                .collect()
        } else {
            BTreeSet::new()
        };
        let builds = if pending_grammars.is_empty() {
            None
        } else {
            Some(syntax::build_in_background(
                settings.runtime.clone(),
                pending_grammars.clone(),
            ))
        };
        let highlighting = Arc::new(highlighting);
        let job = ColorJob::spawn(
            scope,
            inputs,
            Arc::clone(&highlighting),
            syntax,
            pending_grammars.clone(),
            /* previous */ None,
        );
        Self {
            scope,
            inputs,
            settings,
            syntax,
            highlighting,
            job,
            builds,
            pending_grammars,
            queued_grammars: BTreeSet::new(),
            is_compiler_missing: false,
            failures: Vec::new(),
            whole_content_parsed: false,
        }
    }

    /// Compute also the syntax of the revisions `revision_indexes`, loaded since the colorizer
    /// started, building their missing grammars (but those that failed with this version
    /// according to `state`), if the settings say so.
    fn add_revisions(&mut self, revision_indexes: &[usize], state: &State) {
        let revisions = self.inputs.revisions;
        if self.settings.build_grammars && !self.is_compiler_missing {
            let missing_grammars: BTreeSet<_> =
                self.highlighting
                    .missing_grammars(revision_indexes.iter().flat_map(|&revision_index| {
                        view::displayed_files(&revisions[revision_index])
                    }))
                    .into_iter()
                    .filter(|grammar| {
                        !state.has_failed(grammar)
                            && !self.pending_grammars.contains(grammar)
                            && self
                                .failures
                                .iter()
                                .all(|(failed_grammar, _)| failed_grammar != grammar)
                    })
                    .collect();
            self.queued_grammars.extend(missing_grammars);
            self.start_queued_builds();
            // The moved lines of the revisions added wait for the queued grammars too.
            self.job.settle(&self.waited_grammars(), self.syntax);
        }
        if self
            .job
            .add_revisions(revisions, revision_indexes, self.syntax)
        {
            self.whole_content_parsed = false;
        }
    }

    /// Build the queued grammars in the background, unless grammars are being built.
    fn start_queued_builds(&mut self) {
        if self.builds.is_some() || self.queued_grammars.is_empty() {
            return;
        }
        self.pending_grammars = mem::take(&mut self.queued_grammars);
        self.builds = Some(syntax::build_in_background(
            self.settings.runtime.clone(),
            self.pending_grammars.clone(),
        ));
        self.job.settle(&self.pending_grammars, self.syntax);
    }

    /// The grammars the moved lines of a revision wait for: those being built or queued.
    fn waited_grammars(&self) -> BTreeSet<String> {
        self.pending_grammars
            .union(&self.queued_grammars)
            .cloned()
            .collect()
    }

    /// Whether grammars are being built.
    fn is_building(&self) -> bool {
        self.builds.is_some()
    }

    /// See [`ColorJob::request_rows()`].
    fn request_rows(&self, revision_index: usize) {
        self.job.request_rows(revision_index);
    }

    /// See [`ColorJob::set_widths()`].
    fn set_widths(&self, widths: Widths) {
        self.job.set_widths(widths);
    }

    /// See [`ColorJob::set_focus()`].
    fn set_focus(&self, revision_index: usize) {
        self.job.set_focus(revision_index);
    }

    /// See [`ColorJob::restrict_to()`].
    fn restrict_to(&self, revision_indexes: Option<Range<usize>>) {
        self.job.restrict_to(revision_indexes);
    }

    /// The rows built since the previous poll, and the warnings to display: a missing compiler as
    /// soon as it is found, and once all the grammars are built, the failures, which are
    /// remembered in `state` (and its file), unless the warning is silenced in `state`.
    ///
    /// The syntax of the files whose parse needed grammars just built is computed again.
    fn poll(&mut self, state: &mut State) -> (Vec<BuiltRows>, Vec<ErrorModal>) {
        let mut built_rows = Vec::new();
        for event in drain(&self.job.events).messages {
            match event {
                ColorEvent::WholeContentParsed => self.whole_content_parsed = true,
                ColorEvent::Rows(rows) => built_rows.push(rows),
            }
        }
        let Some(builds) = &self.builds else {
            return (built_rows, Vec::new());
        };
        let events = drain(builds);
        let mut built_grammars = BTreeSet::new();
        let mut finished = events.disconnected;
        let mut warnings = Vec::new();
        let pending_grammars_count = self.pending_grammars.len();
        for event in events.messages {
            match event {
                BuildEvent::Built { grammar_id } => {
                    self.pending_grammars.remove(&grammar_id);
                    built_grammars.insert(grammar_id);
                }
                BuildEvent::MissingCompiler(error) => {
                    self.pending_grammars.clear();
                    self.queued_grammars.clear();
                    self.is_compiler_missing = true;
                    if !state.is_silenced(Warning::MissingCompiler) {
                        warnings.push(ErrorModal::MissingCompiler { error });
                    }
                }
                BuildEvent::Failed { grammar_id, error } => {
                    self.pending_grammars.remove(&grammar_id);
                    self.failures.push((grammar_id, error));
                }
                BuildEvent::NotBuilt { grammar_id } => {
                    self.pending_grammars.remove(&grammar_id);
                }
                BuildEvent::Finished => {
                    self.pending_grammars.clear();
                    finished = true;
                }
            }
        }
        if events.disconnected {
            self.pending_grammars.clear();
        }
        let new_highlighting = if !built_grammars.is_empty() {
            Highlighting::new(self.settings.runtime.clone(), self.settings.theme.clone())
        } else {
            None
        };
        if let Some(highlighting) = new_highlighting {
            let cancelled = self.job.cancel();
            self.highlighting = Arc::new(highlighting);
            let job = ColorJob::spawn(
                self.scope,
                self.inputs,
                Arc::clone(&self.highlighting),
                self.syntax,
                self.waited_grammars(),
                Some((cancelled, &built_grammars)),
            );
            let replaced = mem::replace(&mut self.job, job);
            // The new job parses the files again: only the rows are kept.
            built_rows.extend(
                drain(&replaced.events)
                    .messages
                    .into_iter()
                    .filter_map(|event| match event {
                        ColorEvent::Rows(rows) => Some(rows),
                        ColorEvent::WholeContentParsed => None,
                    }),
            );
        } else if self.pending_grammars.len() != pending_grammars_count {
            self.job.settle(&self.waited_grammars(), self.syntax);
        }
        if !finished {
            return (built_rows, warnings);
        }
        self.builds = None;
        self.start_queued_builds();
        let mut failures = std::mem::take(&mut self.failures);
        if !failures.is_empty() {
            for (grammar_id, _) in &failures {
                state
                    .failed_grammars
                    .insert(grammar_id.clone(), state::VERSION.to_string());
            }
            state::write(state);
            if !state.is_silenced(Warning::GrammarFailures) {
                failures.sort_unstable();
                warnings.push(ErrorModal::GrammarFailures(failures));
            }
        }
        (built_rows, warnings)
    }
}

/// The messages received by a channel without waiting.
struct Drained<T> {
    messages: Vec<T>,
    /// Whether the senders are dropped: no message follows.
    disconnected: bool,
}

/// The messages `receiver` has received, without waiting.
fn drain<T>(receiver: &Receiver<T>) -> Drained<T> {
    let mut messages = Vec::new();
    loop {
        match receiver.try_recv() {
            Ok(message) => messages.push(message),
            Err(TryRecvError::Empty) => {
                return Drained { messages, disconnected: false };
            }
            Err(TryRecvError::Disconnected) => {
                return Drained { messages, disconnected: true };
            }
        }
    }
}

/// Whether the rows of the revision `revision_index` of `inputs` can be built: it is loaded, or
/// hidden, without rows.
fn is_buildable(inputs: RowsInputs, revision_index: usize) -> bool {
    inputs.revisions.get(revision_index).is_some() || inputs.foldings.get(revision_index).hidden
}

/// Build the rows of the revision `revision_index` of `inputs` (see [`is_buildable()`]) for
/// `widths`, shown as its current folding says, with its syntax in `syntax`, if any, until
/// `cancellation` is set.
fn build_rows(
    inputs: RowsInputs,
    syntax: Option<&RevisionsSyntax>,
    revision_index: usize,
    widths: Widths,
    cancellation: &AtomicBool,
) -> BuiltRows {
    let revision_syntax = syntax.and_then(|syntax| syntax.get(revision_index));
    let folding = inputs.foldings.get(revision_index);
    let rows = if folding.hidden {
        Ok(Vec::new())
    } else {
        view::revision_rows(
            &inputs.revisions[revision_index],
            revision_index,
            &folding,
            inputs.pairs_cache,
            widths.width,
            widths.left_width,
            inputs.theme,
            syntax,
            inputs.dates,
            cancellation,
        )
        .map(|(rows, _)| rows)
    };
    BuiltRows {
        revision_index,
        widths,
        folding,
        syntax: revision_syntax,
        rows,
    }
}

/// The rows of the revisions not built yet, built in the background for some widths, those of the
/// revisions nearest to the focus first, alternately below and above it. Dropping it cancels it.
struct RowsJob {
    widths: Widths,
    queue: Arc<RowsQueue>,
    /// Receives the rows built.
    built: Receiver<BuiltRows>,
}

/// The work shared by the threads of a [`RowsJob`].
struct RowsQueue {
    tasks: Mutex<RowsTasks>,
    cancellation: AtomicBool,
}

/// The work of a [`RowsJob`] not started yet.
struct RowsTasks {
    /// The revisions whose rows are not started.
    revision_indexes: BTreeSet<usize>,
    /// See [`RowsJob::set_focus()`].
    focus_index: usize,
    /// The side of the focus the next revision is taken from, if it has revisions left.
    next_side: Side,
}

impl RowsTasks {
    /// Take the revision whose rows are built next: the nearest one to the revision `focus_index`
    /// (which is below it), on the side of it whose turn it is.
    fn take_next(&mut self) -> Option<usize> {
        let below = self.revision_indexes.range(self.focus_index..).next();
        let above = self.revision_indexes.range(..self.focus_index).next_back();
        let revision_index = *match self.next_side {
            Side::Below => below.or(above),
            Side::Above => above.or(below),
        }?;
        self.next_side = match self.next_side {
            Side::Below => Side::Above,
            Side::Above => Side::Below,
        };
        self.revision_indexes.remove(&revision_index);
        Some(revision_index)
    }
}

impl RowsJob {
    /// Start building, in threads of `scope`, the rows of the revisions of `inputs` loaded but not
    /// built in `rows`, for `widths`, with the syntax of `syntax` computed so far, those of the
    /// revisions nearest to the revision `focus_index` first.
    fn spawn<'scope, 'env>(
        scope: &'scope Scope<'scope, 'env>,
        inputs: RowsInputs<'env>,
        syntax: Option<&'env RevisionsSyntax>,
        rows: &DisplayedRows,
        widths: Widths,
        focus_index: usize,
    ) -> Self {
        let revision_indexes = (0..rows.revisions_count())
            .filter(|&revision_index| {
                !rows.is_built(revision_index) && is_buildable(inputs, revision_index)
            })
            .collect();
        let queue = Arc::new(RowsQueue {
            tasks: Mutex::new(RowsTasks {
                revision_indexes,
                focus_index,
                next_side: Side::Below,
            }),
            cancellation: AtomicBool::new(false),
        });
        let (sender, built) = mpsc::channel();
        for _ in 0..log::threads_count() {
            let queue = Arc::clone(&queue);
            let sender = sender.clone();
            scope.spawn(move || {
                while let Some(revision_index) = queue.take_next() {
                    let rows =
                        build_rows(inputs, syntax, revision_index, widths, &queue.cancellation);
                    // The job may have been dropped.
                    let _ = sender.send(rows);
                }
            });
        }
        Self { widths, queue, built }
    }

    /// Build first the rows of the revisions nearest to the revision `revision_index`.
    fn set_focus(&self, revision_index: usize) {
        self.queue.lock_tasks().focus_index = revision_index;
    }

    /// Build also the rows of the revision `revision_index`, just loaded.
    fn add(&self, revision_index: usize) {
        self.queue
            .lock_tasks()
            .revision_indexes
            .insert(revision_index);
    }

    /// Don't build the rows of the revision `revision_index` if they are not started.
    fn skip(&self, revision_index: usize) {
        self.queue
            .lock_tasks()
            .revision_indexes
            .remove(&revision_index);
    }
}

impl RowsQueue {
    fn lock_tasks(&self) -> MutexGuard<'_, RowsTasks> {
        self.tasks
            .lock()
            .expect("no thread panics while holding the lock")
    }

    /// Take the next revision whose rows are to be built. `None` once they are all started, or
    /// once the job is dropped.
    fn take_next(&self) -> Option<usize> {
        if self.cancellation.load(Ordering::Relaxed) {
            return None;
        }
        self.lock_tasks().take_next()
    }
}

impl Drop for RowsJob {
    fn drop(&mut self) {
        self.queue.cancellation.store(true, Ordering::Relaxed);
    }
}

/// What builds the missing rows at once.
struct RowsBuilder<'a, 'env> {
    inputs: RowsInputs<'env>,
    syntax: Option<&'env RevisionsSyntax>,
    /// The job building the missing rows in the background, if any, which doesn't build those
    /// built at once.
    rows_job: Option<&'a RowsJob>,
}

impl<'a, 'env> RowsBuilder<'a, 'env> {
    /// The builder of the rows of `inputs`, with the syntax of `syntax` computed so far, telling
    /// `rows_job`, if any, which rows are built at once.
    fn new(
        inputs: RowsInputs<'env>,
        syntax: Option<&'env RevisionsSyntax>,
        rows_job: Option<&'a RowsJob>,
    ) -> Self {
        Self { inputs, syntax, rows_job }
    }
}

/// Why rows can't be built at once.
#[derive(Debug)]
enum NotBuilt {
    /// A text area outside of the hunks is too narrow to display a grapheme cluster of its line.
    TooNarrow(TooNarrow),
    /// The revision of this index is not loaded yet.
    NotLoaded(usize),
}

/// The rows of the revisions wrapped for some widths, those of some revisions being missing until
/// they are built.
struct WrappedRows {
    rows: DisplayedRows,
    widths: Widths,
    /// By revision, the syntax its rows are known to be built with.
    syntax: Vec<Option<Arc<RevisionSyntax>>>,
}

impl WrappedRows {
    /// `rows`, wrapped for `widths`, built without syntax.
    fn new(rows: DisplayedRows, widths: Widths) -> Self {
        let syntax = vec![None; rows.revisions_count()];
        Self { rows, widths, syntax }
    }

    /// Set the rows of the revision `revision_index` to `rows`, built with `syntax`, moving
    /// `viewport` with the rows it is on. Return whether it changes the displayed rows: unless the
    /// revision is built and `rows` are built without syntax (they would replace rows built with
    /// it).
    fn build(
        &mut self,
        revision_index: usize,
        rows: Vec<Row>,
        syntax: Option<Arc<RevisionSyntax>>,
        viewport: &mut Viewport,
    ) -> bool {
        if self.rows.is_built(revision_index) && syntax.is_none() {
            return false;
        }
        self.replace(revision_index, rows, syntax, viewport);
        true
    }

    /// Set the rows of the revision `revision_index` to `rows`, built with `syntax`, moving
    /// `viewport` with the rows it is on.
    fn replace(
        &mut self,
        revision_index: usize,
        rows: Vec<Row>,
        syntax: Option<Arc<RevisionSyntax>>,
        viewport: &mut Viewport,
    ) {
        let old_len = self.rows.revision_rows(revision_index).len();
        let start = self.rows.revision_start(revision_index);
        let len = self.rows.len();
        let new_len = rows.len();
        self.rows.replace_revision_rows(revision_index, rows);
        self.syntax[revision_index] = syntax;
        // The rows after the replaced ones move (those of an unbuilt revision are inserted before
        // the row at its start).
        let moved = start + old_len..len;
        let new_row_index = |row_index: usize| {
            if moved.contains(&row_index) {
                row_index + new_len - old_len
            } else {
                row_index
            }
        };
        viewport.top = new_row_index(viewport.top);
        viewport.cursor = new_row_index(viewport.cursor);
    }

    /// Build again at once with `builder` the rows of the revision `revision_index`, as its
    /// current folding says, moving `viewport` with the rows it is on. A hidden revision has no
    /// rows.
    ///
    /// Fails like [`Self::build_now()`].
    fn rebuild(
        &mut self,
        revision_index: usize,
        viewport: &mut Viewport,
        builder: &RowsBuilder,
    ) -> Result<(), NotBuilt> {
        if builder.inputs.foldings.get(revision_index).hidden {
            self.replace(revision_index, Vec::new(), None, viewport);
            return Ok(());
        }
        if builder.inputs.revisions.get(revision_index).is_none() {
            return Err(NotBuilt::NotLoaded(revision_index));
        }
        let not_cancelled = AtomicBool::new(false);
        let built = build_rows(
            builder.inputs,
            builder.syntax,
            revision_index,
            self.widths,
            &not_cancelled,
        );
        let rows = match built.rows {
            Ok(rows) => rows,
            Err(RowsError::TooNarrow(error)) => return Err(NotBuilt::TooNarrow(error)),
            Err(RowsError::Cancelled) => unreachable!("the rows are not cancelled"),
        };
        self.replace(revision_index, rows, built.syntax, viewport);
        Ok(())
    }

    /// Build at once the rows of the revision `revision_index` with `builder`, unless they are
    /// built, moving `viewport` with the rows it is on.
    ///
    /// Fails if a text area outside of the hunks is too narrow to display a grapheme cluster of
    /// its line, or if the revision is shown and not loaded.
    fn build_now(
        &mut self,
        revision_index: usize,
        viewport: &mut Viewport,
        builder: &RowsBuilder,
    ) -> Result<(), NotBuilt> {
        if self.rows.is_built(revision_index) {
            return Ok(());
        }
        if let Some(rows_job) = builder.rows_job
            && rows_job.widths == self.widths
        {
            rows_job.skip(revision_index);
        }
        self.rebuild(revision_index, viewport, builder)
    }

    /// Build at once with `builder` the missing revisions next to the revisions built around the
    /// row `row_index` (see [`DisplayedRows::built_block()`]), until there are `above_count` rows
    /// above it and `below_count` rows from it, or until the first and last revisions are built,
    /// moving `viewport` with the rows it is on. Nothing is built if there are no rows, but the
    /// first revisions, up to the first one that has rows (the others are hidden).
    ///
    /// Fails like [`Self::build_now()`], once the revisions before the one failing are built.
    fn build_around(
        &mut self,
        row_index: usize,
        above_count: usize,
        below_count: usize,
        viewport: &mut Viewport,
        builder: &RowsBuilder,
    ) -> Result<(), NotBuilt> {
        // Without rows, the first ones are those of the first revision that is not hidden.
        let mut first_revision_index = 0;
        while self.rows.is_empty() && first_revision_index < self.rows.revisions_count() {
            self.build_now(first_revision_index, viewport, builder)?;
            first_revision_index += 1;
        }
        let Some(row) = self.rows.get(row_index) else {
            return Ok(());
        };
        let revision_index = row.revision_index;
        let offset = row_index - self.rows.revision_start(revision_index);
        loop {
            let block = self.rows.built_block(revision_index);
            let row_index = self.rows.revision_start(revision_index) + offset;
            let next_revision_index = if block.start > 0
                && row_index - self.rows.revision_start(block.start) < above_count
            {
                block.start - 1
            } else if block.end < self.rows.revisions_count()
                && self.rows.revision_start(block.end) - row_index < below_count
            {
                block.end
            } else {
                return Ok(());
            };
            self.build_now(next_revision_index, viewport, builder)?;
        }
    }

    /// Build at once with `builder` the missing revisions after those built around the cursor of
    /// `viewport`, until `count` rows where `f` stops (see [`view::starts_file_or_revision()`])
    /// are below the cursor in them, or the last revision is built.
    ///
    /// Fails like [`Self::build_now()`], once the revisions before the one failing are built.
    fn build_stops_below(
        &mut self,
        count: usize,
        viewport: &mut Viewport,
        builder: &RowsBuilder,
    ) -> Result<(), NotBuilt> {
        loop {
            let block = self
                .rows
                .built_block(view::revision_index(&self.rows, viewport.cursor));
            let end = self.rows.revision_start(block.end);
            let enough = (viewport.cursor + 1..end)
                .filter(|&row_index| view::starts_file_or_revision(&self.rows, row_index))
                .nth(count - 1)
                .is_some();
            if enough || block.end == self.rows.revisions_count() {
                return Ok(());
            }
            self.build_now(block.end, viewport, builder)?;
        }
    }

    /// Build at once with `builder` the missing revisions before those built around the cursor of
    /// `viewport`, until `count` rows where `F` stops (see [`view::starts_file_or_revision()`])
    /// are above the cursor in them, or the first revision is built, moving `viewport` with the
    /// rows it is on.
    ///
    /// Fails like [`Self::build_now()`], once the revisions before the one failing are built.
    fn build_stops_above(
        &mut self,
        count: usize,
        viewport: &mut Viewport,
        builder: &RowsBuilder,
    ) -> Result<(), NotBuilt> {
        loop {
            let block = self
                .rows
                .built_block(view::revision_index(&self.rows, viewport.cursor));
            let start = self.rows.revision_start(block.start);
            let enough = (start..viewport.cursor)
                .rev()
                .filter(|&row_index| view::starts_file_or_revision(&self.rows, row_index))
                .nth(count - 1)
                .is_some();
            if enough || block.start == 0 {
                return Ok(());
            }
            self.build_now(block.start - 1, viewport, builder)?;
        }
    }

    /// Build at once with `builder` the missing rows that the movement `action`, repeated `count`
    /// times, goes over or displays, then apply it to `viewport` (see [`navigate()`]), on a screen
    /// `height` rows tall (without the status bar).
    ///
    /// `g` and `G` build the rows of the first and last revisions first: they don't go over the
    /// rows between.
    ///
    /// Fails like [`Self::build_now()`], without applying the movement, once the revisions before
    /// the one failing are built.
    fn navigate(
        &mut self,
        action: Action,
        count: Option<usize>,
        viewport: &mut Viewport,
        height: usize,
        builder: &RowsBuilder,
    ) -> Result<(), NotBuilt> {
        let repeat_count = count.unwrap_or(1);
        let revisions_count = self.rows.revisions_count();
        let moved_rows_count = match action {
            Action::Down | Action::Up | Action::ScrollDown | Action::ScrollUp => Some(repeat_count),
            Action::HalfPageDown | Action::HalfPageUp => {
                Some(half_page_len(height).saturating_mul(repeat_count))
            }
            Action::PageDown | Action::PageUp => {
                Some(page_len(height).saturating_mul(repeat_count))
            }
            _ => None,
        };
        if let Some(moved_rows_count) = moved_rows_count {
            let around_count = moved_rows_count.saturating_add(height);
            self.build_around(
                viewport.cursor,
                around_count,
                around_count,
                viewport,
                builder,
            )?;
        } else if let Some(displayed_revision_indexes) =
            displayed_revision_indexes_of(builder.inputs.foldings, revisions_count)
        {
            let (first_index, last_index) = (
                *displayed_revision_indexes.start(),
                *displayed_revision_indexes.end(),
            );
            let cursor_revision_index = view::revision_index(&self.rows, viewport.cursor);
            let target_row_index = match action {
                Action::First => {
                    self.build_now(first_index, viewport, builder)?;
                    Some(0)
                }
                Action::Last => {
                    self.build_now(last_index, viewport, builder)?;
                    Some(self.rows.len() - 1)
                }
                Action::NextRevision => {
                    let target_index = cursor_revision_index
                        .saturating_add(repeat_count)
                        .min(last_index);
                    self.build_now(target_index, viewport, builder)?;
                    Some(view::next_revision(
                        &self.rows,
                        viewport.cursor,
                        repeat_count,
                    ))
                }
                Action::PreviousRevision => {
                    // The revision the cursor is on counts if the cursor is below its header.
                    for back_count in [repeat_count, repeat_count - 1] {
                        let target_index = cursor_revision_index
                            .saturating_sub(back_count)
                            .max(first_index);
                        self.build_now(target_index, viewport, builder)?;
                    }
                    Some(view::previous_revision(
                        &self.rows,
                        viewport.cursor,
                        repeat_count,
                    ))
                }
                Action::NextFileOrRevision => {
                    self.build_stops_below(repeat_count, viewport, builder)?;
                    Some(view::next_file_or_revision(
                        &self.rows,
                        viewport.cursor,
                        repeat_count,
                    ))
                }
                Action::PreviousFileOrRevision => {
                    self.build_stops_above(repeat_count, viewport, builder)?;
                    Some(view::previous_file_or_revision(
                        &self.rows,
                        viewport.cursor,
                        repeat_count,
                    ))
                }
                // The rows displayed on the screen are built.
                _ => None,
            };
            if let Some(target_row_index) = target_row_index {
                self.build_around(target_row_index, height, height, viewport, builder)?;
            }
        }
        navigate(action, count, viewport, &self.rows, height);
        Ok(())
    }
}

/// The first and last of the `revisions_count` revisions that `foldings` don't hide, `None` if
/// they are all hidden.
fn displayed_revision_indexes_of(
    foldings: &Foldings,
    revisions_count: usize,
) -> Option<RangeInclusive<usize>> {
    let is_displayed = |revision_index: &usize| !foldings.get(*revision_index).hidden;
    let first_index = (0..revisions_count).find(is_displayed)?;
    let last_index = (0..revisions_count).rev().find(is_displayed)?;
    Some(first_index..=last_index)
}

/// Whether the rows displayed on a screen `height` rows tall (without the status bar), from the row
/// `viewport.top` of `rows`, are built: they all are if there are no revisions.
fn is_screen_built(rows: &DisplayedRows, viewport: Viewport, height: usize) -> bool {
    let Some(top_row) = rows.get(viewport.top) else {
        return rows.revisions_count() == 0;
    };
    let block = rows.built_block(top_row.revision_index);
    block.end == rows.revisions_count() || rows.revision_start(block.end) >= viewport.top + height
}

/// Whether the rows displayed on a screen `height` rows tall (without the status bar) would be
/// built in `new_rows` once they replace `rows`, displayed from the row `viewport.top` (see
/// [`replace_rows()`]).
fn is_screen_built_after_replacing(
    rows: &DisplayedRows,
    new_rows: &DisplayedRows,
    viewport: Viewport,
    anchor: Option<Anchor>,
    height: usize,
) -> bool {
    let mut replaced = viewport;
    if let Some(anchor) = anchor.or_else(|| rows.get(viewport.cursor).map(Row::anchor)) {
        if !new_rows.is_built(anchor.revision_index) {
            return false;
        }
        replaced.move_cursor(view::find(new_rows, anchor));
    }
    is_screen_built(new_rows, replaced, height)
}

/// Replace `rows` by `new_rows`, displaying the same lines. The cursor goes, at the same screen
/// position, on the row displaying `anchor`, or if there is none, the character that was the
/// first of its row (see [`Row::anchor()`]).
fn replace_rows(
    rows: &mut DisplayedRows,
    new_rows: DisplayedRows,
    viewport: &mut Viewport,
    anchor: Option<Anchor>,
) {
    let anchor = anchor.or_else(|| rows.get(viewport.cursor).map(Row::anchor));
    if let Some(anchor) = anchor {
        viewport.move_cursor(view::find(&new_rows, anchor));
    }
    *rows = new_rows;
}

/// The ratio of the split rows, which is changed by dragging their separator with the mouse, and
/// the shape of the mouse pointer.
#[derive(Debug, Default)]
struct Mouse {
    ratio: SplitRatio,
    /// The ratio displayed while the separator is dragged, applied when it is released.
    dragged_ratio: Option<SplitRatio>,
    /// The character the cursor was on when the drag started, which it goes back on each time the
    /// rows are rewrapped, until they are wrapped for the applied ratio.
    drag_anchor: Option<Anchor>,
    pointer_shape: PointerShape,
    /// The row of the last left press that set the cursor, and when it happened, until a double
    /// click uses it.
    last_left_press: Option<(usize, Instant)>,
}

impl Mouse {
    fn displayed_ratio(&self) -> SplitRatio {
        self.dragged_ratio.unwrap_or(self.ratio)
    }

    /// Apply `event` to `rows`, displayed from the row `viewport.top` with `widths`, after
    /// `empty_rows_above_count` empty rows on a screen `height` rows tall (without the status bar)
    /// (see [`Viewport::fit_or_pin()`]). Return the action triggered by the wheel or
    /// by a left click on a row, if any.
    ///
    /// Pressing the left button on the separator of a split row starts dragging it: the separator
    /// follows the mouse until the button is released. The pointer has the
    /// [`PointerShape::ColResize`] shape over the separator and while dragging it. Pressing it
    /// anywhere else on a row sets the cursor on that row, unless it was pressed on the same row
    /// less than `DOUBLE_CLICK_DELAY` before: it is then a double click.
    fn apply(
        &mut self,
        event: &MouseEvent,
        rows: &DisplayedRows,
        viewport: Viewport,
        empty_rows_above_count: usize,
        widths: Widths,
        height: usize,
    ) -> Option<Action> {
        let rows_height = height.saturating_sub(empty_rows_above_count);
        // The row of the screen under the rows, unless it is empty.
        let row = usize::from(event.row)
            .checked_sub(empty_rows_above_count)
            .filter(|&row| row < rows_height);
        let header_rows_count = view::sticky_header(rows, viewport, rows_height)
            .map_or(0, |header| header.rule_row + 1);
        let row_index = row.map(|row| viewport.top + row);
        let is_on_separator = event.column == widths.left_width
            && row.is_some_and(|row| row >= header_rows_count)
            && row_index
                .and_then(|row_index| rows.get(row_index))
                .is_some_and(|row| matches!(row.content, Content::Split { .. }));
        let row_index = row_index.filter(|&row_index| row_index < rows.len());
        let action = match event.kind {
            MouseEventKind::Down(MouseButton::Left) if is_on_separator => {
                self.dragged_ratio = Some(self.ratio);
                self.drag_anchor = rows.get(viewport.cursor).map(Row::anchor);
                None
            }
            MouseEventKind::Drag(MouseButton::Left) if self.dragged_ratio.is_some() => {
                self.dragged_ratio = Some(SplitRatio::new(event.column, widths.width));
                None
            }
            MouseEventKind::Up(MouseButton::Left) if self.dragged_ratio.is_some() => {
                self.ratio = SplitRatio::new(event.column, widths.width);
                self.dragged_ratio = None;
                None
            }
            MouseEventKind::Down(MouseButton::Left) if let Some(row_index) = row_index => {
                let now = Instant::now();
                match self.last_left_press.take() {
                    Some((pressed_row_index, pressed))
                        if pressed_row_index == row_index
                            && now - pressed <= DOUBLE_CLICK_DELAY =>
                    {
                        Some(Action::ToggleFolding)
                    }
                    _ => {
                        self.last_left_press = Some((row_index, now));
                        Some(Action::SetCursor(row_index))
                    }
                }
            }
            MouseEventKind::ScrollDown => Some(Action::ScrollDown),
            MouseEventKind::ScrollUp => Some(Action::ScrollUp),
            _ => None,
        };
        self.pointer_shape = if self.dragged_ratio.is_some() || is_on_separator {
            PointerShape::ColResize
        } else {
            PointerShape::Default
        };
        action
    }

    /// Forget the character the cursor was on when the drag started, unless the separator is still
    /// dragged. To call once the rows are wrapped for the applied ratio.
    fn forget_released_drag(&mut self) {
        if self.dragged_ratio.is_none() {
            self.drag_anchor = None;
        }
    }
}

/// Whether `event` is a user action: a key press, or a mouse button or wheel event (not a move).
fn is_user_action(event: &Event) -> bool {
    match event {
        Event::Key(key) => key.is_press(),
        Event::Mouse(mouse) => {
            !matches!(mouse.kind, MouseEventKind::Moved | MouseEventKind::Drag(_))
        }
        _ => false,
    }
}

/// Close `error_modal` if `event` is a key press or a mouse click.
fn close_on_key_press_or_click(event: &Event, error_modal: &mut Option<ErrorModal>) {
    let is_click =
        matches!(event, Event::Mouse(mouse) if matches!(mouse.kind, MouseEventKind::Down(_)));
    if matches!(event, Event::Key(key) if key.is_press()) || is_click {
        *error_modal = None;
    }
}

/// The action triggered by `event`, if any. All other keys are inactive.
fn action(event: &Event) -> Option<Action> {
    let Event::Key(key) = event else {
        return None;
    };
    if !key.is_press() {
        return None;
    }
    match (key.code, key.modifiers) {
        (KeyCode::Char('j') | KeyCode::Down, KeyModifiers::NONE) => Some(Action::Down),
        (KeyCode::Char('k') | KeyCode::Up, KeyModifiers::NONE) => Some(Action::Up),
        (KeyCode::Char('e'), KeyModifiers::CONTROL) => Some(Action::ScrollDown),
        (KeyCode::Char('y'), KeyModifiers::CONTROL) => Some(Action::ScrollUp),
        (KeyCode::Char('d'), KeyModifiers::NONE | KeyModifiers::CONTROL) => {
            Some(Action::HalfPageDown)
        }
        (KeyCode::Char('u'), KeyModifiers::NONE | KeyModifiers::CONTROL) => {
            Some(Action::HalfPageUp)
        }
        (KeyCode::PageDown, KeyModifiers::NONE) | (KeyCode::Char('f'), KeyModifiers::CONTROL) => {
            Some(Action::PageDown)
        }
        (KeyCode::PageUp, KeyModifiers::NONE) | (KeyCode::Char('b'), KeyModifiers::CONTROL) => {
            Some(Action::PageUp)
        }
        (KeyCode::Char('g'), KeyModifiers::NONE) => Some(Action::First),
        (KeyCode::Char('G'), KeyModifiers::NONE | KeyModifiers::SHIFT) => Some(Action::Last),
        (KeyCode::Char('H'), KeyModifiers::NONE | KeyModifiers::SHIFT) => Some(Action::ScreenTop),
        (KeyCode::Char('M'), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
            Some(Action::ScreenMiddle)
        }
        (KeyCode::Char('L'), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
            Some(Action::ScreenBottom)
        }
        (KeyCode::Char('J'), KeyModifiers::NONE | KeyModifiers::SHIFT)
        | (KeyCode::Down, KeyModifiers::CONTROL) => Some(Action::NextRevision),
        (KeyCode::Char('K'), KeyModifiers::NONE | KeyModifiers::SHIFT)
        | (KeyCode::Up, KeyModifiers::CONTROL) => Some(Action::PreviousRevision),
        (KeyCode::Char('f'), KeyModifiers::NONE) => Some(Action::NextFileOrRevision),
        (KeyCode::Char('F'), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
            Some(Action::PreviousFileOrRevision)
        }
        (KeyCode::Char(c @ '0'..='9'), KeyModifiers::NONE) => Some(Action::Digit(c as u8 - b'0')),
        (KeyCode::Char('+'), KeyModifiers::NONE | KeyModifiers::SHIFT) => Some(Action::Expand),
        (KeyCode::Char('-'), KeyModifiers::NONE) => Some(Action::Collapse),
        (KeyCode::Char('q'), KeyModifiers::NONE) => Some(Action::Quit),
        (KeyCode::Char('c'), KeyModifiers::CONTROL) => Some(Action::Quit),
        (KeyCode::Char('z'), KeyModifiers::CONTROL) => Some(Action::Suspend),
        (KeyCode::Char('l'), KeyModifiers::CONTROL) => Some(Action::ClearScreen),
        (KeyCode::Char('/'), KeyModifiers::NONE) => Some(Action::SearchForward),
        (KeyCode::Char('?'), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
            Some(Action::SearchBackward)
        }
        (KeyCode::Char('n'), KeyModifiers::NONE) => Some(Action::NextMatch),
        (KeyCode::Char('N'), KeyModifiers::NONE | KeyModifiers::SHIFT)
        | (KeyCode::Char('p'), KeyModifiers::NONE) => Some(Action::PreviousMatch),
        (KeyCode::Esc, KeyModifiers::NONE) => Some(Action::HideMatches),
        _ => None,
    }
}

/// Put the application in the background until it is resumed (e.g. with `fg`).
///
/// In raw mode, `ctrl+z` is received as a key instead of sending `SIGTSTP`, so the terminal is
/// restored and `SIGTSTP` is sent manually.
fn suspend(terminal: &mut DefaultTerminal) -> io::Result<()> {
    release_input()?;
    ratatui::try_restore()?;
    signal::raise(Signal::SIGTSTP)?;
    // The process is stopped until it receives `SIGCONT`.
    terminal::enable_raw_mode()?;
    execute!(
        io::stdout(),
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )?;
    // The content of the alternate screen may have been modified while suspended.
    clear_screen(terminal)
}

/// Clear the screen, so that the next frame draws all of it, without reading the position of the
/// cursor, hidden anyway: a terminal that doesn't answer would make it fail.
fn clear_screen(terminal: &mut DefaultTerminal) -> io::Result<()> {
    let area = terminal.size()?.into();
    terminal.resize(area)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::ops::Range;

    use ratatui::crossterm::event::KeyEvent;
    use ratatui::crossterm::event::KeyEventKind;

    use super::*;
    use crate::fake;
    use crate::model::Commit;
    use crate::model::Index;
    use crate::model::NextCommit;
    use crate::model::Revision;
    use crate::model::RevisionGroups;
    use crate::model::TodoEntry;
    use crate::model::WorkingDirectory;
    use crate::search::SearchSettings;
    use crate::settings::SCROLLOFF;
    use crate::test_support::fifty_fifty_left_width;
    use crate::test_support::file_name_row_indexes;
    use crate::test_support::file_with_two_hunks;
    use crate::test_support::header_row_indexes;
    use crate::test_support::revisions_of;
    use crate::test_support::rows_of;
    use crate::test_support::rows_of_revisions;
    use crate::test_support::short_commits;
    use crate::view::AnchorOffset;

    fn press(code: KeyCode, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new_with_kind(
            code,
            modifiers,
            KeyEventKind::Press,
        ))
    }

    fn key(code: KeyCode) -> Event {
        press(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> Event {
        press(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    #[test]
    fn spinner_is_hidden_without_background_work() {
        let mut spinner = Spinner::default();
        assert_eq!(spinner.symbol(Instant::now(), /* is_busy */ false), None);
    }

    #[test]
    fn spinner_symbol_changes_after_each_step_only() {
        let mut spinner = Spinner::default();
        let start = Instant::now();
        let first = spinner.symbol(start, /* is_busy */ true);
        assert!(first.is_some());
        assert_eq!(
            spinner.symbol(start + SPINNER_STEP / 2, /* is_busy */ true),
            first
        );
        let second = spinner.symbol(start + SPINNER_STEP, /* is_busy */ true);
        assert!(second.is_some());
        assert_ne!(second, first);
    }

    #[test]
    fn spinner_cycles_through_its_symbols() {
        let mut spinner = Spinner::default();
        let start = Instant::now();
        let symbols: Vec<_> = (0..=2 * Spinner::SET.symbols.len())
            .map(|step| {
                let step = u32::try_from(step).unwrap();
                spinner.symbol(start + SPINNER_STEP * step, /* is_busy */ true)
            })
            .collect();
        let symbols_count = Spinner::SET.symbols.len();
        assert_eq!(
            symbols[..symbols_count],
            symbols[symbols_count..2 * symbols_count]
        );
    }

    #[test]
    fn key_sent_after_the_parse_is_waiting_once_it_is_done() {
        let mut sent_events = SentEvents::new(Vec::new(), keys(&[KeyCode::Char('j')]));
        let no_events = VecDeque::new();
        assert!(!event_waiting(&mut sent_events, Parsing::InProgress, &no_events).unwrap());
        assert!(event_waiting(&mut sent_events, Parsing::Done, &no_events).unwrap());
    }

    #[test]
    fn key_sent_immediately_is_waiting_during_the_parse() {
        let mut sent_events = SentEvents::new(keys(&[KeyCode::Char('j')]), Vec::new());
        assert!(event_waiting(&mut sent_events, Parsing::InProgress, &VecDeque::new()).unwrap());
    }

    #[test]
    fn j_and_down_move_down() {
        assert_eq!(action(&key(KeyCode::Char('j'))), Some(Action::Down));
        assert_eq!(action(&key(KeyCode::Down)), Some(Action::Down));
    }

    #[test]
    fn k_and_up_move_up() {
        assert_eq!(action(&key(KeyCode::Char('k'))), Some(Action::Up));
        assert_eq!(action(&key(KeyCode::Up)), Some(Action::Up));
    }

    #[test]
    fn q_and_ctrl_c_quit() {
        assert_eq!(action(&key(KeyCode::Char('q'))), Some(Action::Quit));
        assert_eq!(action(&ctrl('c')), Some(Action::Quit));
    }

    #[test]
    fn plus_expands_and_minus_collapses() {
        assert_eq!(action(&key(KeyCode::Char('+'))), Some(Action::Expand));
        assert_eq!(
            action(&press(KeyCode::Char('+'), KeyModifiers::SHIFT)),
            Some(Action::Expand)
        );
        assert_eq!(action(&key(KeyCode::Char('-'))), Some(Action::Collapse));
    }

    #[test]
    fn ctrl_z_suspends() {
        assert_eq!(action(&ctrl('z')), Some(Action::Suspend));
    }

    #[test]
    fn ctrl_l_clears_the_screen() {
        assert_eq!(action(&ctrl('l')), Some(Action::ClearScreen));
    }

    #[test]
    fn other_keys_are_inactive() {
        assert_eq!(action(&key(KeyCode::Char('a'))), None);
        assert_eq!(action(&key(KeyCode::Enter)), None);
        assert_eq!(action(&ctrl('j')), None);
        assert_eq!(
            action(&press(KeyCode::Char('Q'), KeyModifiers::SHIFT)),
            None
        );
    }

    #[test]
    fn key_release_is_inactive() {
        let release = Event::Key(KeyEvent::new_with_kind(
            KeyCode::Char('q'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ));
        assert_eq!(action(&release), None);
    }

    #[test]
    fn resize_is_inactive() {
        assert_eq!(
            action(&Event::Resize(/* columns */ 80, /* rows */ 24)),
            None
        );
    }

    #[test]
    fn cursor_moves_row_by_row() {
        let commits = vec![fake::file_changes()];
        let rows = rows_of(&commits, /* width */ 110);
        let mut viewport = Viewport::default();
        viewport.down(rows.len());
        // The header of the first commit is displayed on 2 rows.
        assert_eq!(viewport.cursor, 1);
        assert_eq!(rows[1].line_index, rows[0].line_index);
    }

    /// The widths of a screen `width` columns wide, split 50/50.
    fn fifty_fifty(width: u16) -> Widths {
        Widths {
            width,
            left_width: fifty_fifty_left_width(width),
        }
    }

    /// Run `test` with the inputs of the rows of `revisions`.
    fn with_inputs(revisions: &[Revision], test: impl FnOnce(RowsInputs)) {
        with_loaded_inputs(&Revisions::from(revisions.to_vec()), test);
    }

    /// Return what `test` returns with the inputs of the rows of `revisions`, some of them possibly
    /// not loaded.
    fn with_loaded_inputs<R>(revisions: &Revisions, test: impl FnOnce(RowsInputs) -> R) -> R {
        let theme = Theme::monochrome();
        let dates = DateDisplay::for_snapshots();
        let pairs_cache = PairsCache::new(revisions.len());
        // As at startup.
        let foldings = Foldings::new(
            (0..revisions.len())
                .map(|revision_index| {
                    folding::group_folding(
                        revision_index,
                        revisions.groups(),
                        ShownGroups::default(),
                        BTreeMap::new(),
                    )
                })
                .collect(),
        );
        test(RowsInputs {
            revisions,
            foldings: &foldings,
            pairs_cache: &pairs_cache,
            theme: &theme,
            dates: &dates,
        })
    }

    /// The rows of `revisions` on a screen 110 columns wide, split 50/50, only those of the
    /// revisions `built_revision_indexes` being built.
    fn partially_built(revisions: &[Revision], built_revision_indexes: &[usize]) -> WrappedRows {
        let all_rows = rows_of_revisions(revisions, /* width */ 110);
        let mut rows = WrappedRows::new(
            DisplayedRows::unbuilt(revisions.len()),
            fifty_fifty(/* width */ 110),
        );
        for &revision_index in built_revision_indexes {
            rows.build(
                revision_index,
                all_rows.revision_rows(revision_index).to_vec(),
                /* syntax */ None,
                &mut Viewport::default(),
            );
        }
        rows
    }

    /// The indexes of the revisions of `rows` whose rows are built.
    fn built_revision_indexes(rows: &DisplayedRows) -> Vec<usize> {
        (0..rows.revisions_count())
            .filter(|&revision_index| rows.is_built(revision_index))
            .collect()
    }

    #[test]
    fn rows_are_built_outward_from_the_focus_alternately_below_and_above_it() {
        let mut tasks = RowsTasks {
            revision_indexes: (0..6).collect(),
            focus_index: 2,
            next_side: Side::Below,
        };
        let taken: Vec<_> = iter::from_fn(|| tasks.take_next()).collect();
        assert_eq!(taken, [2, 1, 3, 0, 4, 5]);
    }

    #[test]
    fn rows_job_builds_the_rows_of_the_revisions_not_built() {
        let revisions = revisions_of(&short_commits());
        let rows = partially_built(&revisions, /* built_revision_indexes */ &[1]);
        with_inputs(&revisions, |inputs| {
            thread::scope(|scope| {
                let rows_job = RowsJob::spawn(
                    scope,
                    inputs,
                    /* syntax */ None,
                    &rows.rows,
                    rows.widths,
                    /* focus_index */ 0,
                );
                let built: BTreeSet<_> = rows_job
                    .built
                    .iter()
                    .map(|built| built.revision_index)
                    .collect();
                assert_eq!(built, BTreeSet::from([0, 2]));
            });
        });
    }

    #[test]
    fn building_the_rows_of_a_revision_above_the_screen_keeps_the_screen_on_its_rows() {
        let revisions = revisions_of(&short_commits());
        let mut rows = partially_built(&revisions, /* built_revision_indexes */ &[2]);
        let mut viewport = Viewport { cursor: 2, top: 1 };
        let cursor_row = rows.rows[viewport.cursor].clone();
        let top_row = rows.rows[viewport.top].clone();
        let all_rows = rows_of_revisions(&revisions, /* width */ 110);
        rows.build(
            /* revision_index */ 0,
            all_rows.revision_rows(0).to_vec(),
            /* syntax */ None,
            &mut viewport,
        );
        assert_eq!(rows.rows[viewport.cursor], cursor_row);
        assert_eq!(rows.rows[viewport.top], top_row);
    }

    #[test]
    fn building_the_rows_of_a_revision_below_the_screen_moves_nothing() {
        let revisions = revisions_of(&short_commits());
        let mut rows = partially_built(&revisions, /* built_revision_indexes */ &[0]);
        let mut viewport = Viewport { cursor: 2, top: 1 };
        let all_rows = rows_of_revisions(&revisions, /* width */ 110);
        rows.build(
            /* revision_index */ 1,
            all_rows.revision_rows(1).to_vec(),
            /* syntax */ None,
            &mut viewport,
        );
        assert_eq!(viewport, Viewport { cursor: 2, top: 1 });
    }

    #[test]
    fn rows_built_without_syntax_colors_do_not_replace_built_rows() {
        let revisions = revisions_of(&short_commits());
        let mut rows = partially_built(&revisions, /* built_revision_indexes */ &[0]);
        assert!(!rows.build(
            /* revision_index */ 0,
            Vec::new(),
            /* syntax */ None,
            &mut Viewport::default(),
        ));
        assert!(rows.rows.is_built(0));
    }

    #[test]
    fn building_the_rows_around_a_row_builds_the_revisions_next_to_it_until_there_are_enough() {
        let revisions = revisions_of(&short_commits());
        let mut rows = partially_built(&revisions, /* built_revision_indexes */ &[1]);
        with_inputs(&revisions, |inputs| {
            let builder =
                RowsBuilder::new(inputs, /* syntax */ None, /* rows_job */ None);
            let mut viewport = Viewport::default();
            // The last row of the revision 1, with one row needed below it.
            let row_index = rows.rows.len() - 1;
            rows.build_around(
                row_index,
                /* above_count */ 0,
                /* below_count */ 2,
                &mut viewport,
                &builder,
            )
            .unwrap();
            assert_eq!(built_revision_indexes(&rows.rows), [1, 2]);
        });
        assert_eq!(
            rows.rows.revision_rows(2),
            rows_of_revisions(&revisions, /* width */ 110).revision_rows(2)
        );
    }

    #[test]
    fn building_a_revision_too_narrow_is_an_error() {
        let revisions = revisions_of(&short_commits());
        let mut rows = WrappedRows::new(
            DisplayedRows::unbuilt(revisions.len()),
            fifty_fifty(/* width */ 0),
        );
        with_inputs(&revisions, |inputs| {
            let builder =
                RowsBuilder::new(inputs, /* syntax */ None, /* rows_job */ None);
            assert!(
                rows.build_now(
                    /* revision_index */ 0,
                    &mut Viewport::default(),
                    &builder
                )
                .is_err()
            );
        });
    }

    /// Apply `action` to `viewport` on `rows`, displayed on a screen `height` rows tall, building
    /// the missing rows it needs (see [`WrappedRows::navigate()`]).
    fn navigated_building(
        revisions: &[Revision],
        rows: &mut WrappedRows,
        action: Action,
        viewport: &mut Viewport,
        height: usize,
    ) {
        with_inputs(revisions, |inputs| {
            let builder =
                RowsBuilder::new(inputs, /* syntax */ None, /* rows_job */ None);
            rows.navigate(action, /* count */ None, viewport, height, &builder)
                .unwrap();
        });
    }

    #[test]
    fn navigate_down_into_a_revision_not_built_builds_it_first() {
        let revisions = revisions_of(&short_commits());
        let mut rows = partially_built(&revisions, /* built_revision_indexes */ &[0, 2]);
        let last_row_index = rows.rows.revision_rows(0).len() - 1;
        let mut viewport = Viewport { cursor: last_row_index, top: 0 };
        navigated_building(
            &revisions,
            &mut rows,
            Action::Down,
            &mut viewport,
            /* height */ 3,
        );
        assert_eq!(rows.rows[viewport.cursor].revision_index, 1);
    }

    #[test]
    fn navigate_first_and_last_build_the_first_and_last_revisions_but_not_those_between() {
        // Each commit fills a screen of 1 row.
        let revisions = revisions_of(&[
            fake::ltr_then_rtl_summary(),
            fake::rtl_summary(),
            fake::rtl_then_ltr_summary(),
            fake::rtl_summary(),
        ]);
        let mut rows = partially_built(&revisions, /* built_revision_indexes */ &[1]);
        let mut viewport = Viewport::default();
        navigated_building(
            &revisions,
            &mut rows,
            Action::Last,
            &mut viewport,
            /* height */ 1,
        );
        assert_eq!(built_revision_indexes(&rows.rows), [1, 3]);
        assert_eq!(viewport.cursor, rows.rows.len() - 1);
        navigated_building(
            &revisions,
            &mut rows,
            Action::First,
            &mut viewport,
            /* height */ 1,
        );
        assert_eq!(built_revision_indexes(&rows.rows), [0, 1, 3]);
        assert_eq!(viewport.cursor, 0);
    }

    #[test]
    fn navigate_next_file_or_revision_builds_the_revisions_until_the_next_stop() {
        let commits = [
            fake::file_changes(),
            fake::file_changes(),
            fake::file_changes(),
        ];
        let revisions = revisions_of(&commits);
        let mut rows = partially_built(&revisions, /* built_revision_indexes */ &[0]);
        let last_row_index = rows.rows.revision_rows(0).len() - 1;
        let mut viewport = Viewport { cursor: last_row_index, top: 0 };
        navigated_building(
            &revisions,
            &mut rows,
            Action::NextFileOrRevision,
            &mut viewport,
            /* height */ 1,
        );
        assert_eq!(view::header_row(&rows.rows, 1), Some(viewport.cursor));
        assert!(!rows.rows.is_built(2));
    }

    #[test]
    fn navigate_waits_for_a_revision_not_loaded_then_moves_like_once_all_are_loaded() {
        let revisions = revisions_of(&short_commits());
        let mut expected_rows = partially_built(&revisions, /* built_revision_indexes */ &[0]);
        let last_row_index = expected_rows.rows.revision_rows(0).len() - 1;
        let start = Viewport { cursor: last_row_index, top: 0 };
        let mut expected_viewport = start;
        navigated_building(
            &revisions,
            &mut expected_rows,
            Action::Down,
            &mut expected_viewport,
            /* height */ 3,
        );
        // The revision below the cursor is not loaded yet.
        let loading = Revisions::unloaded(RevisionGroups::new(revisions.len(), 0, 0));
        loading.set(0, revisions[0].clone());
        let mut rows = partially_built(&revisions, /* built_revision_indexes */ &[0]);
        let mut viewport = start;
        let navigate = |rows: &mut WrappedRows, viewport: &mut Viewport| {
            with_loaded_inputs(&loading, |inputs| {
                let builder =
                    RowsBuilder::new(inputs, /* syntax */ None, /* rows_job */ None);
                rows.navigate(
                    Action::Down,
                    /* count */ None,
                    viewport,
                    /* height */ 3,
                    &builder,
                )
            })
        };
        assert!(matches!(
            navigate(&mut rows, &mut viewport),
            Err(NotBuilt::NotLoaded(1))
        ));
        assert_eq!(viewport, start);
        for (revision_index, revision) in revisions.iter().enumerate().skip(1) {
            loading.set(revision_index, revision.clone());
        }
        navigate(&mut rows, &mut viewport).unwrap();
        assert_eq!(viewport, expected_viewport);
        assert_eq!(
            built_revision_indexes(&rows.rows),
            built_revision_indexes(&expected_rows.rows)
        );
    }

    #[test]
    fn jumps_drop_the_movements_waiting_before_them() {
        for jump in [key(KeyCode::Char('g')), key(KeyCode::Char('G'))] {
            let mut pending_events = VecDeque::from([
                key(KeyCode::Char('d')),
                key(KeyCode::Char('3')),
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: 0,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                jump.clone(),
            ]);
            assert!(drop_movements_before_jump(&mut pending_events));
            assert_eq!(pending_events, [jump]);
        }
    }

    #[test]
    fn jumps_keep_the_events_up_to_the_last_one_that_isnt_a_movement() {
        let mut pending_events = VecDeque::from([
            key(KeyCode::Char('d')),
            ctrl('l'),
            key(KeyCode::Char('d')),
            key(KeyCode::Char('G')),
        ]);
        assert!(!drop_movements_before_jump(&mut pending_events));
        assert_eq!(
            pending_events,
            [key(KeyCode::Char('d')), ctrl('l'), key(KeyCode::Char('G'))]
        );
    }

    #[test]
    fn movements_are_kept_without_a_jump() {
        let events = [key(KeyCode::Char('d')), key(KeyCode::Char('j'))];
        let mut pending_events = VecDeque::from(events.clone());
        assert!(!drop_movements_before_jump(&mut pending_events));
        assert_eq!(pending_events, events);
    }

    #[test]
    fn user_actions_are_key_presses_and_mouse_button_and_wheel_events() {
        let mouse = |kind| Event::Mouse(mouse_event(kind, /* column */ 0, /* row */ 0));
        assert!(is_user_action(&key(KeyCode::Char('j'))));
        assert!(is_user_action(&mouse(MouseEventKind::Down(
            MouseButton::Left
        ))));
        assert!(is_user_action(&mouse(MouseEventKind::ScrollDown)));
        assert!(!is_user_action(&mouse(MouseEventKind::Moved)));
        assert!(!is_user_action(&mouse(MouseEventKind::Drag(
            MouseButton::Left
        ))));
        let release = KeyEvent::new_with_kind(
            KeyCode::Char('j'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        );
        assert!(!is_user_action(&Event::Key(release)));
    }

    #[test]
    fn navigate_previous_revision_builds_the_revision_above() {
        let revisions = revisions_of(&short_commits());
        let mut rows = partially_built(&revisions, /* built_revision_indexes */ &[2]);
        // On the header of the last revision, below its separator.
        let mut viewport = Viewport { cursor: 1, top: 0 };
        navigated_building(
            &revisions,
            &mut rows,
            Action::PreviousRevision,
            &mut viewport,
            /* height */ 1,
        );
        assert_eq!(rows.rows[viewport.cursor].revision_index, 1);
        assert_eq!(view::header_row(&rows.rows, 1), Some(viewport.cursor));
    }

    #[test]
    fn screen_is_built_if_the_revisions_from_its_top_row_are_built_until_its_bottom_row() {
        let revisions = revisions_of(&short_commits());
        let rows = partially_built(&revisions, /* built_revision_indexes */ &[0, 2]);
        let first_len = rows.rows.revision_rows(0).len();
        let viewport = Viewport { cursor: 0, top: 0 };
        assert!(is_screen_built(&rows.rows, viewport, first_len));
        assert!(!is_screen_built(&rows.rows, viewport, first_len + 1));
        // The last revision ends the rows.
        let viewport = Viewport { cursor: first_len, top: first_len };
        assert!(is_screen_built(&rows.rows, viewport, /* height */ 100));
    }

    #[test]
    fn replacing_the_rows_at_start_up_keeps_the_cursor_on_the_first_row() {
        // Its content does not matter.
        let new_rows = rows_of(&[fake::ltr_then_rtl_summary()], /* width */ 110);
        let mut rows = DisplayedRows::default();
        let mut viewport = Viewport::default();
        replace_rows(&mut rows, new_rows, &mut viewport, /* anchor */ None);
        assert!(!rows.is_empty());
        assert_eq!(viewport, Viewport::default());
    }

    #[test]
    fn replacing_the_rows_keeps_the_cursor_on_the_first_character_of_its_row() {
        let commits = vec![fake::file_changes()];
        let narrow = rows_of(&commits, /* width */ 60);
        // The second row of the first line of the body (the header is the line 0, then a blank
        // line).
        let cursor = narrow
            .iter()
            .position(|row| row.line_index == 2 && row.anchor_offset != AnchorOffset::Whole(0))
            .unwrap();
        let mut rows = narrow.clone();
        let mut viewport = Viewport { cursor, top: cursor - 3 };
        replace_rows(
            &mut rows,
            rows_of(&commits, /* width */ 110),
            &mut viewport,
            /* anchor */ None,
        );
        // The first line of the body is displayed on a single row.
        assert_eq!(rows[viewport.cursor].line_index, 2);
        assert_eq!(viewport.cursor, view::find(&rows, narrow[cursor].anchor()));
        // At the same screen position.
        assert_eq!(viewport.cursor - viewport.top, 3);
    }

    #[test]
    fn replacing_the_rows_puts_the_cursor_on_the_given_anchor() {
        let commits = vec![fake::file_changes()];
        let narrow = rows_of(&commits, /* width */ 60);
        // A row of the body other than the one of the cursor, as the anchor of a drag that
        // started before the cursor moved there.
        let anchor = narrow[2].anchor();
        let mut rows = narrow.clone();
        let mut viewport = Viewport { cursor: 5, top: 0 };
        replace_rows(
            &mut rows,
            rows_of(&commits, /* width */ 110),
            &mut viewport,
            Some(anchor),
        );
        assert_eq!(viewport.cursor, view::find(&rows, anchor));
    }

    fn mouse_event(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    /// The rows of a commit with a hunk, and the screen row of one of its split rows, which fits
    /// on a screen `MOUSE_SCREEN_HEIGHT` rows tall displaying them from the first row.
    fn rows_with_a_split_row() -> (DisplayedRows, u16) {
        let rows = rows_of(&[fake::file_changes()], MOUSE_SCREEN_WIDTH);
        let split_row = rows
            .iter()
            .position(|row| matches!(row.content, Content::Split { .. }))
            .unwrap();
        assert!(split_row < MOUSE_SCREEN_HEIGHT);
        (rows, u16::try_from(split_row).unwrap())
    }

    const MOUSE_SCREEN_WIDTH: u16 = 110;
    const MOUSE_SCREEN_HEIGHT: usize = 40;

    /// Apply `event` to `mouse`, over `rows` displayed from the first row of a screen
    /// `MOUSE_SCREEN_WIDTH` × `MOUSE_SCREEN_HEIGHT`, with its split rows at their displayed ratio.
    fn apply(mouse: &mut Mouse, event: MouseEvent, rows: &DisplayedRows) -> Option<Action> {
        apply_at(mouse, event, rows, Viewport::default())
    }

    /// Like [`apply()`], with `rows` displayed from the row `viewport.top`.
    fn apply_at(
        mouse: &mut Mouse,
        event: MouseEvent,
        rows: &DisplayedRows,
        viewport: Viewport,
    ) -> Option<Action> {
        apply_below(
            mouse, event, rows, viewport, /* empty_rows_above_count */ 0,
        )
    }

    /// Like [`apply_at()`], with `rows` displayed after `empty_rows_above_count` empty rows.
    fn apply_below(
        mouse: &mut Mouse,
        event: MouseEvent,
        rows: &DisplayedRows,
        viewport: Viewport,
        empty_rows_above_count: usize,
    ) -> Option<Action> {
        let widths = Widths {
            width: MOUSE_SCREEN_WIDTH,
            left_width: displayed_left_width(mouse),
        };
        mouse.apply(
            &event,
            rows,
            viewport,
            empty_rows_above_count,
            widths,
            MOUSE_SCREEN_HEIGHT,
        )
    }

    fn displayed_left_width(mouse: &Mouse) -> u16 {
        mouse.displayed_ratio().left_width(MOUSE_SCREEN_WIDTH)
    }

    fn applied_left_width(mouse: &Mouse) -> u16 {
        mouse.ratio.left_width(MOUSE_SCREEN_WIDTH)
    }

    const LEFT: MouseButton = MouseButton::Left;

    /// The screen row of the header of the first commit, which is not split.
    const HEADER_ROW: u16 = 0;

    #[test]
    fn dragging_the_separator_moves_it_and_releasing_it_applies_the_ratio() {
        let (rows, split_row) = rows_with_a_split_row();
        let mut mouse = Mouse::default();
        let separator = displayed_left_width(&mouse);
        apply(
            &mut mouse,
            mouse_event(MouseEventKind::Down(LEFT), separator, split_row),
            &rows,
        );
        apply(
            &mut mouse,
            mouse_event(MouseEventKind::Drag(LEFT), 40, split_row),
            &rows,
        );
        assert_eq!(displayed_left_width(&mouse), 40);
        assert_eq!(applied_left_width(&mouse), separator);
        apply(
            &mut mouse,
            mouse_event(MouseEventKind::Up(LEFT), 30, split_row),
            &rows,
        );
        assert_eq!(displayed_left_width(&mouse), 30);
        assert_eq!(applied_left_width(&mouse), 30);
    }

    #[test]
    fn only_the_separator_of_a_displayed_split_row_can_be_dragged() {
        let (rows, split_row) = rows_with_a_split_row();
        let separator = displayed_left_width(&Mouse::default());
        let below_the_screen = u16::try_from(MOUSE_SCREEN_HEIGHT).unwrap();
        for (column, row) in [
            (separator - 1, split_row),
            (separator, HEADER_ROW),
            (separator, below_the_screen),
        ] {
            let mut mouse = Mouse::default();
            apply(
                &mut mouse,
                mouse_event(MouseEventKind::Down(LEFT), column, row),
                &rows,
            );
            apply(
                &mut mouse,
                mouse_event(MouseEventKind::Drag(LEFT), 40, split_row),
                &rows,
            );
            assert_eq!(displayed_left_width(&mouse), separator, "{column}, {row}");
        }
    }

    #[test]
    fn separator_cannot_be_dragged_over_the_sticky_file_name() {
        let (rows, split_row) = rows_with_a_split_row();
        // The sticky file name and its rule cover the first 2 screen rows, which display split
        // rows, like the row below them.
        let viewport = Viewport { cursor: 0, top: split_row.into() };
        assert!(
            rows.range(viewport.top..viewport.top + 3)
                .all(|row| matches!(row.content, Content::Split { .. }))
        );
        let separator = displayed_left_width(&Mouse::default());
        let is_dragged_after_press_on = |row| {
            let mut mouse = Mouse::default();
            apply_at(
                &mut mouse,
                mouse_event(MouseEventKind::Down(LEFT), separator, row),
                &rows,
                viewport,
            );
            mouse.dragged_ratio.is_some() && mouse.pointer_shape == PointerShape::ColResize
        };
        assert!(!is_dragged_after_press_on(0));
        assert!(!is_dragged_after_press_on(1));
        assert!(is_dragged_after_press_on(2));
    }

    #[test]
    fn mouse_wheel_scrolls_the_screen_over_the_sticky_file_name() {
        let (rows, split_row) = rows_with_a_split_row();
        let scroll = |kind| {
            apply_at(
                &mut Mouse::default(),
                mouse_event(kind, 0, 0),
                &rows,
                Viewport { cursor: 0, top: split_row.into() },
            )
        };
        assert_eq!(scroll(MouseEventKind::ScrollDown), Some(Action::ScrollDown));
        assert_eq!(scroll(MouseEventKind::ScrollUp), Some(Action::ScrollUp));
    }

    #[test]
    fn pointer_is_a_column_resize_one_over_the_separator_and_while_dragging_it() {
        let (rows, split_row) = rows_with_a_split_row();
        let mut mouse = Mouse::default();
        let separator = displayed_left_width(&mouse);
        apply(
            &mut mouse,
            mouse_event(MouseEventKind::Moved, separator, split_row),
            &rows,
        );
        assert_eq!(mouse.pointer_shape, PointerShape::ColResize);
        apply(
            &mut mouse,
            mouse_event(MouseEventKind::Moved, 40, split_row),
            &rows,
        );
        assert_eq!(mouse.pointer_shape, PointerShape::Default);
        apply(
            &mut mouse,
            mouse_event(MouseEventKind::Down(LEFT), separator, split_row),
            &rows,
        );
        // The separator follows the mouse with a delay: the next event is not over it.
        apply(
            &mut mouse,
            mouse_event(MouseEventKind::Drag(LEFT), 0, HEADER_ROW),
            &rows,
        );
        assert_eq!(mouse.pointer_shape, PointerShape::ColResize);
        apply(
            &mut mouse,
            mouse_event(MouseEventKind::Up(LEFT), 30, HEADER_ROW),
            &rows,
        );
        assert_eq!(mouse.pointer_shape, PointerShape::Default);
    }

    #[test]
    fn left_click_on_a_row_sets_the_cursor_on_it() {
        let (rows, _) = rows_with_a_split_row();
        let viewport = Viewport { cursor: 0, top: 2 };
        assert_eq!(
            apply_at(
                &mut Mouse::default(),
                mouse_event(MouseEventKind::Down(LEFT), 0, 3),
                &rows,
                viewport
            ),
            Some(Action::SetCursor(5))
        );
    }

    #[test]
    fn left_click_below_empty_rows_sets_the_cursor_on_the_row_under_it() {
        let (rows, _) = rows_with_a_split_row();
        let press_at = |row| {
            apply_below(
                &mut Mouse::default(),
                mouse_event(MouseEventKind::Down(LEFT), 0, row),
                &rows,
                Viewport::default(),
                /* empty_rows_above_count */ 2,
            )
        };
        assert_eq!(press_at(3), Some(Action::SetCursor(1)));
        assert_eq!(press_at(1), None);
    }

    #[test]
    fn second_left_press_on_the_same_row_is_a_double_click() {
        let (rows, _) = rows_with_a_split_row();
        let viewport = Viewport { cursor: 0, top: 2 };
        let mut mouse = Mouse::default();
        let mut press_at = |row| {
            apply_at(
                &mut mouse,
                mouse_event(MouseEventKind::Down(LEFT), 0, row),
                &rows,
                viewport,
            )
        };
        assert_eq!(press_at(3), Some(Action::SetCursor(5)));
        assert_eq!(press_at(3), Some(Action::ToggleFolding));
        // A third press starts another double click.
        assert_eq!(press_at(3), Some(Action::SetCursor(5)));
        assert_eq!(press_at(4), Some(Action::SetCursor(6)));
    }

    #[test]
    fn left_presses_too_far_apart_are_not_a_double_click() {
        let (rows, _) = rows_with_a_split_row();
        let viewport = Viewport { cursor: 0, top: 2 };
        let long_ago = Instant::now().checked_sub(DOUBLE_CLICK_DELAY * 2).unwrap();
        let mut mouse = Mouse {
            last_left_press: Some((5, long_ago)),
            ..Mouse::default()
        };
        assert_eq!(
            apply_at(
                &mut mouse,
                mouse_event(MouseEventKind::Down(LEFT), 0, 3),
                &rows,
                viewport
            ),
            Some(Action::SetCursor(5))
        );
    }

    #[test]
    fn left_click_on_the_separator_does_not_set_the_cursor() {
        let (rows, split_row) = rows_with_a_split_row();
        let mut mouse = Mouse::default();
        let separator = displayed_left_width(&mouse);
        assert_eq!(
            apply(
                &mut mouse,
                mouse_event(MouseEventKind::Down(LEFT), separator, split_row),
                &rows
            ),
            None
        );
    }

    #[test]
    fn left_click_below_the_last_row_or_on_the_status_bar_does_nothing() {
        let (rows, _) = rows_with_a_split_row();
        // Only the last row is displayed, on the first row of the screen.
        let viewport = Viewport { cursor: 0, top: rows.len() - 1 };
        let status_bar_row = u16::try_from(MOUSE_SCREEN_HEIGHT).unwrap();
        for row in [1, status_bar_row] {
            assert_eq!(
                apply_at(
                    &mut Mouse::default(),
                    mouse_event(MouseEventKind::Down(LEFT), 0, row),
                    &rows,
                    viewport
                ),
                None,
                "{row}"
            );
        }
    }

    #[test]
    fn mouse_wheel_scrolls_the_screen_like_ctrl_e_and_ctrl_y() {
        let (rows, _) = rows_with_a_split_row();
        let mut mouse = Mouse::default();
        assert_eq!(
            apply(
                &mut mouse,
                mouse_event(MouseEventKind::ScrollDown, 0, 0),
                &rows
            ),
            Some(Action::ScrollDown)
        );
        assert_eq!(
            apply(
                &mut mouse,
                mouse_event(MouseEventKind::ScrollUp, 0, 0),
                &rows
            ),
            Some(Action::ScrollUp)
        );
    }

    #[test]
    fn drag_anchor_is_the_cursor_row_and_is_kept_until_the_drag_is_released() {
        let (rows, split_row) = rows_with_a_split_row();
        let mut mouse = Mouse::default();
        let separator = displayed_left_width(&mouse);
        apply(
            &mut mouse,
            mouse_event(MouseEventKind::Down(LEFT), separator, split_row),
            &rows,
        );
        assert_eq!(mouse.drag_anchor, Some(rows[0].anchor()));
        mouse.forget_released_drag();
        assert_eq!(mouse.drag_anchor, Some(rows[0].anchor()));
        apply(
            &mut mouse,
            mouse_event(MouseEventKind::Up(LEFT), 30, split_row),
            &rows,
        );
        assert_eq!(mouse.drag_anchor, Some(rows[0].anchor()));
        mouse.forget_released_drag();
        assert_eq!(mouse.drag_anchor, None);
    }

    fn error_modal() -> Option<ErrorModal> {
        Some(ErrorModal::UnknownSettings {
            path: "config.toml".into(),
            unknown_settings: Vec::new(),
        })
    }

    #[test]
    fn key_press_closes_the_error_modal() {
        let mut error_modal = error_modal();
        // `q` quits when no error modal is displayed: pressing it must close the modal, whatever
        // the action of the key.
        close_on_key_press_or_click(&key(KeyCode::Char('q')), &mut error_modal);
        assert_eq!(error_modal, None);
    }

    #[test]
    fn mouse_click_closes_the_error_modal() {
        let mut error_modal = error_modal();
        let click = Event::Mouse(mouse_event(MouseEventKind::Down(MouseButton::Right), 0, 0));
        close_on_key_press_or_click(&click, &mut error_modal);
        assert_eq!(error_modal, None);
    }

    #[test]
    fn error_modal_stays_open_until_a_key_is_pressed_or_the_mouse_is_clicked() {
        let mut error_modal = error_modal();
        let release = Event::Key(KeyEvent::new_with_kind(
            KeyCode::Char('q'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ));
        close_on_key_press_or_click(&release, &mut error_modal);
        close_on_key_press_or_click(
            &Event::Resize(/* columns */ 80, /* rows */ 24),
            &mut error_modal,
        );
        for kind in [
            MouseEventKind::Drag(LEFT),
            MouseEventKind::Up(LEFT),
            MouseEventKind::Moved,
            MouseEventKind::ScrollDown,
        ] {
            close_on_key_press_or_click(&Event::Mouse(mouse_event(kind, 0, 0)), &mut error_modal);
        }
        assert!(error_modal.is_some());
    }

    #[test]
    fn ctrl_e_and_ctrl_y_scroll_the_screen() {
        assert_eq!(action(&ctrl('e')), Some(Action::ScrollDown));
        assert_eq!(action(&ctrl('y')), Some(Action::ScrollUp));
    }

    #[test]
    fn d_and_u_move_half_a_screen() {
        assert_eq!(action(&key(KeyCode::Char('d'))), Some(Action::HalfPageDown));
        assert_eq!(action(&key(KeyCode::Char('u'))), Some(Action::HalfPageUp));
    }

    #[test]
    fn ctrl_d_and_ctrl_u_are_the_same_as_d_and_u() {
        assert_eq!(action(&ctrl('d')), Some(Action::HalfPageDown));
        assert_eq!(action(&ctrl('u')), Some(Action::HalfPageUp));
    }

    #[test]
    fn pagedown_and_pageup_move_a_page() {
        assert_eq!(action(&key(KeyCode::PageDown)), Some(Action::PageDown));
        assert_eq!(action(&key(KeyCode::PageUp)), Some(Action::PageUp));
    }

    #[test]
    fn ctrl_f_and_ctrl_b_are_the_same_as_pagedown_and_pageup() {
        assert_eq!(action(&ctrl('f')), Some(Action::PageDown));
        assert_eq!(action(&ctrl('b')), Some(Action::PageUp));
    }

    #[test]
    fn shift_h_m_l_go_to_the_top_middle_and_bottom_of_the_screen() {
        for (letter, expected) in [
            ('H', Action::ScreenTop),
            ('M', Action::ScreenMiddle),
            ('L', Action::ScreenBottom),
        ] {
            assert_eq!(action(&key(KeyCode::Char(letter))), Some(expected));
            assert_eq!(
                action(&press(KeyCode::Char(letter), KeyModifiers::SHIFT)),
                Some(expected)
            );
        }
    }

    #[test]
    fn g_goes_to_the_first_row_and_shift_g_to_the_last_row() {
        assert_eq!(action(&key(KeyCode::Char('g'))), Some(Action::First));
        assert_eq!(action(&key(KeyCode::Char('G'))), Some(Action::Last));
        assert_eq!(
            action(&press(KeyCode::Char('G'), KeyModifiers::SHIFT)),
            Some(Action::Last)
        );
    }

    #[test]
    fn shift_j_and_ctrl_down_go_to_the_next_commit() {
        assert_eq!(
            action(&press(KeyCode::Char('J'), KeyModifiers::SHIFT)),
            Some(Action::NextRevision)
        );
        assert_eq!(action(&key(KeyCode::Char('J'))), Some(Action::NextRevision));
        assert_eq!(
            action(&press(KeyCode::Down, KeyModifiers::CONTROL)),
            Some(Action::NextRevision)
        );
    }

    #[test]
    fn shift_k_and_ctrl_up_go_to_the_previous_commit() {
        assert_eq!(
            action(&press(KeyCode::Char('K'), KeyModifiers::SHIFT)),
            Some(Action::PreviousRevision)
        );
        assert_eq!(
            action(&key(KeyCode::Char('K'))),
            Some(Action::PreviousRevision)
        );
        assert_eq!(
            action(&press(KeyCode::Up, KeyModifiers::CONTROL)),
            Some(Action::PreviousRevision)
        );
    }

    #[test]
    fn f_goes_to_the_next_file_or_revision() {
        assert_eq!(
            action(&key(KeyCode::Char('f'))),
            Some(Action::NextFileOrRevision)
        );
    }

    #[test]
    fn shift_f_goes_to_the_previous_file_or_revision() {
        assert_eq!(
            action(&press(KeyCode::Char('F'), KeyModifiers::SHIFT)),
            Some(Action::PreviousFileOrRevision)
        );
        assert_eq!(
            action(&key(KeyCode::Char('F'))),
            Some(Action::PreviousFileOrRevision)
        );
    }

    #[test]
    fn digits_are_actions() {
        for c in '0'..='9' {
            let digit = c.to_digit(10).unwrap() as u8;
            assert_eq!(action(&key(KeyCode::Char(c))), Some(Action::Digit(digit)));
        }
    }

    fn type_keys(count: &mut Count, keys: &str) {
        keys.chars()
            .for_each(|c| assert_eq!(count.apply(&key(KeyCode::Char(c))), None, "{c}"));
    }

    #[test]
    fn typed_digits_build_a_pending_number() {
        let mut count = Count::default();
        assert_eq!(count.pending(), None);
        type_keys(&mut count, "1");
        assert_eq!(count.pending(), Some(1));
        type_keys(&mut count, "2");
        assert_eq!(count.pending(), Some(12));
    }

    #[test]
    fn the_pending_number_is_given_to_the_next_command_and_cleared() {
        let mut count = Count::default();
        type_keys(&mut count, "5");
        assert_eq!(
            count.apply(&key(KeyCode::Char('j'))),
            Some((Action::Down, Some(5)))
        );
        assert_eq!(count.pending(), None);
        assert_eq!(
            count.apply(&key(KeyCode::Char('j'))),
            Some((Action::Down, None))
        );
    }

    #[test]
    fn command_without_number_has_no_count() {
        let mut count = Count::default();
        assert_eq!(
            count.apply(&key(KeyCode::Char('G'))),
            Some((Action::Last, None))
        );
    }

    #[test]
    fn a_leading_zero_is_ignored() {
        let mut count = Count::default();
        type_keys(&mut count, "0");
        assert_eq!(count.pending(), None);
        type_keys(&mut count, "05");
        assert_eq!(count.pending(), Some(5));
        type_keys(&mut count, "0");
        assert_eq!(count.pending(), Some(50));
    }

    #[test]
    fn zero_alone_does_nothing() {
        let mut count = Count::default();
        type_keys(&mut count, "0");
        assert_eq!(
            count.apply(&key(KeyCode::Char('j'))),
            Some((Action::Down, None))
        );
    }

    #[test]
    fn a_too_large_number_saturates() {
        let mut count = Count::default();
        type_keys(&mut count, &"9".repeat(40));
        assert_eq!(count.pending(), Some(usize::MAX));
        assert_eq!(
            count.apply(&key(KeyCode::Char('j'))),
            Some((Action::Down, Some(usize::MAX)))
        );
    }

    #[test]
    fn any_other_key_cancels_the_pending_number() {
        for event in &[
            key(KeyCode::Enter),
            key(KeyCode::Tab),
            press(KeyCode::BackTab, KeyModifiers::SHIFT),
            key(KeyCode::Char('a')),
            ctrl('j'),
        ] {
            let mut count = Count::default();
            type_keys(&mut count, "5");
            assert_eq!(count.apply(event), None, "{event:?}");
            assert_eq!(count.pending(), None, "{event:?}");
            assert_eq!(
                count.apply(&key(KeyCode::Char('j'))),
                Some((Action::Down, None)),
                "{event:?}"
            );
        }
    }

    #[test]
    fn the_number_is_given_to_every_movement() {
        let shift = |c| press(KeyCode::Char(c), KeyModifiers::SHIFT);
        for (event, expected) in [
            (key(KeyCode::Char('j')), Action::Down),
            (key(KeyCode::Down), Action::Down),
            (key(KeyCode::Char('k')), Action::Up),
            (key(KeyCode::Up), Action::Up),
            (ctrl('e'), Action::ScrollDown),
            (ctrl('y'), Action::ScrollUp),
            (key(KeyCode::Char('d')), Action::HalfPageDown),
            (key(KeyCode::Char('u')), Action::HalfPageUp),
            (ctrl('d'), Action::HalfPageDown),
            (ctrl('u'), Action::HalfPageUp),
            (key(KeyCode::PageDown), Action::PageDown),
            (key(KeyCode::PageUp), Action::PageUp),
            (ctrl('f'), Action::PageDown),
            (ctrl('b'), Action::PageUp),
            (key(KeyCode::Char('g')), Action::First),
            (shift('G'), Action::Last),
            (shift('H'), Action::ScreenTop),
            (shift('M'), Action::ScreenMiddle),
            (shift('L'), Action::ScreenBottom),
            (shift('J'), Action::NextRevision),
            (shift('K'), Action::PreviousRevision),
            (key(KeyCode::Char('f')), Action::NextFileOrRevision),
            (shift('F'), Action::PreviousFileOrRevision),
            (
                press(KeyCode::Down, KeyModifiers::CONTROL),
                Action::NextRevision,
            ),
            (
                press(KeyCode::Up, KeyModifiers::CONTROL),
                Action::PreviousRevision,
            ),
        ] {
            let mut count = Count::default();
            type_keys(&mut count, "3");
            assert_eq!(count.apply(&event), Some((expected, Some(3))), "{event:?}");
        }
    }

    #[test]
    fn key_releases_mouse_moves_and_other_events_keep_the_pending_number() {
        let release = Event::Key(KeyEvent::new_with_kind(
            KeyCode::Char('j'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ));
        let mut count = Count::default();
        type_keys(&mut count, "5");
        assert_eq!(count.apply(&release), None);
        assert_eq!(
            count.apply(&Event::Resize(/* columns */ 80, /* rows */ 24)),
            None
        );
        let mouse_move = Event::Mouse(mouse_event(MouseEventKind::Moved, 0, 0));
        assert_eq!(count.apply(&mouse_move), None);
        assert_eq!(count.pending(), Some(5));
    }

    #[test]
    fn mouse_events_other_than_moves_cancel_the_pending_number() {
        for kind in [
            MouseEventKind::Down(LEFT),
            MouseEventKind::Drag(LEFT),
            MouseEventKind::Up(LEFT),
            MouseEventKind::ScrollDown,
        ] {
            let mut count = Count::default();
            type_keys(&mut count, "5");
            assert_eq!(count.apply(&Event::Mouse(mouse_event(kind, 0, 0))), None);
            assert_eq!(count.pending(), None, "{kind:?}");
        }
    }

    /// Height of the screen, without the status bar.
    const HEIGHT: usize = 20;

    /// The rows of a fake commit displayed on at least 70 rows, for the tests moving inside a
    /// commit (the furthest one displays the rows 30 to 69, on a screen of 40 rows), and between
    /// its files (at least 3, the 2nd one starting at least `SCROLLOFF` rows below the top and
    /// `HEIGHT` rows above the end).
    fn rows_of_a_long_commit() -> DisplayedRows {
        rows_of(&[fake::file_changes()], /* width */ 110)
    }

    /// A fake commit displayed on at least `SCROLLOFF` rows followed by a commit displayed on at
    /// least 70 rows, for the tests where the screen scrolls the header row of the second commit
    /// to `SCROLLOFF` rows below its top (which needs at least `SCROLLOFF` rows above that header
    /// row and `HEIGHT` rows from it to the last row).
    fn short_then_long_commits() -> [Commit; 2] {
        [fake::ltr_then_rtl_summary(), fake::file_changes()]
    }

    /// `viewport` after `action` repeated `count` times on `rows`.
    fn navigated(
        rows: &DisplayedRows,
        action: Action,
        count: Option<usize>,
        viewport: Viewport,
    ) -> Viewport {
        let mut viewport = viewport;
        navigate(action, count, &mut viewport, rows, HEIGHT);
        viewport
    }

    #[test]
    fn navigate_set_cursor_moves_the_cursor_without_moving_the_screen() {
        let rows = rows_of_a_long_commit();
        // The row 12 is the 3rd row of the screen, inside the scrolloff margin.
        assert_eq!(
            navigated(
                &rows,
                Action::SetCursor(12),
                None,
                Viewport { cursor: 20, top: 10 }
            ),
            Viewport { cursor: 12, top: 10 }
        );
    }

    #[test]
    fn navigate_down_and_up_move_the_cursor_row_by_row() {
        let rows = rows_of_a_long_commit();
        assert_eq!(
            navigated(&rows, Action::Down, None, Viewport { cursor: 3, top: 0 }).cursor,
            4
        );
        assert_eq!(
            navigated(&rows, Action::Up, None, Viewport { cursor: 3, top: 0 }).cursor,
            2
        );
    }

    #[test]
    fn navigate_down_and_up_are_repeated() {
        let rows = rows_of_a_long_commit();
        assert_eq!(
            navigated(
                &rows,
                Action::Down,
                /* count */ Some(5),
                Viewport { cursor: 3, top: 0 }
            )
            .cursor,
            8
        );
        assert_eq!(
            navigated(
                &rows,
                Action::Up,
                /* count */ Some(2),
                Viewport { cursor: 3, top: 0 }
            )
            .cursor,
            1
        );
    }

    #[test]
    fn navigate_down_and_up_stop_at_the_first_and_last_rows() {
        let rows = rows_of_a_long_commit();
        let last_row_index = rows.len() - 1;
        assert_eq!(
            navigated(
                &rows,
                Action::Down,
                Some(usize::MAX),
                Viewport { cursor: 3, top: 0 }
            )
            .cursor,
            last_row_index
        );
        assert_eq!(
            navigated(
                &rows,
                Action::Up,
                Some(usize::MAX),
                Viewport { cursor: 30, top: 20 }
            )
            .cursor,
            0
        );
    }

    #[test]
    fn navigate_down_scrolls_to_keep_the_scrolloff() {
        let rows = rows_of_a_long_commit();
        // The 15th row is the 15th row of the screen: the 6th row below it is not displayed.
        assert_eq!(
            navigated(&rows, Action::Down, None, Viewport { cursor: 14, top: 0 }),
            Viewport { cursor: 15, top: 1 }
        );
        assert_eq!(
            navigated(
                &rows,
                Action::Down,
                /* count */ Some(30),
                Viewport { cursor: 0, top: 0 }
            ),
            Viewport { cursor: 30, top: 16 }
        );
    }

    #[test]
    fn navigate_up_scrolls_to_keep_the_scrolloff() {
        let rows = rows_of_a_long_commit();
        assert_eq!(
            navigated(&rows, Action::Up, None, Viewport { cursor: 10, top: 5 }),
            Viewport { cursor: 9, top: 4 }
        );
    }

    #[test]
    fn navigate_scroll_down_and_up_move_a_cursor_inside_the_scrolloff_margin_with_the_screen() {
        let rows = rows_of_a_long_commit();
        let len = rows.len();
        // The cursor is the 3rd row of the screen.
        assert_eq!(
            navigated(
                &rows,
                Action::ScrollDown,
                None,
                Viewport { cursor: 2, top: 0 }
            ),
            Viewport { cursor: 3, top: 1 }
        );
        // The cursor is the 2nd row from the bottom of the screen.
        let top = len - HEIGHT;
        assert_eq!(
            navigated(
                &rows,
                Action::ScrollUp,
                None,
                Viewport { cursor: len - 2, top }
            ),
            Viewport { cursor: len - 3, top: top - 1 }
        );
    }

    #[test]
    fn navigate_scroll_down_and_up_are_repeated() {
        let rows = rows_of_a_long_commit();
        assert_eq!(
            navigated(
                &rows,
                Action::ScrollDown,
                /* count */ Some(3),
                Viewport { cursor: 20, top: 10 }
            ),
            Viewport { cursor: 23, top: 13 }
        );
        assert_eq!(
            navigated(
                &rows,
                Action::ScrollUp,
                /* count */ Some(3),
                Viewport { cursor: 20, top: 10 }
            ),
            Viewport { cursor: 17, top: 7 }
        );
    }

    #[test]
    fn navigate_scroll_does_nothing_at_both_ends() {
        let rows = rows_of_a_long_commit();
        let len = rows.len();
        let top = len - HEIGHT;
        assert_eq!(
            navigated(
                &rows,
                Action::ScrollDown,
                /* count */ Some(2),
                Viewport { cursor: len - 5, top }
            ),
            Viewport { cursor: len - 5, top }
        );
        assert_eq!(
            navigated(
                &rows,
                Action::ScrollUp,
                /* count */ Some(2),
                Viewport { cursor: 5, top: 0 }
            ),
            Viewport { cursor: 5, top: 0 }
        );
    }

    #[test]
    fn navigate_half_page_moves_the_screen_and_the_cursor_by_half_the_rows_not_hidden() {
        let rows = rows_of_a_long_commit();
        // The sticky header can hide 2 of the `HEIGHT` rows: half of the 18 others is 9 rows.
        assert_eq!(
            navigated(
                &rows,
                Action::HalfPageDown,
                None,
                Viewport { cursor: 20, top: 10 }
            ),
            Viewport { cursor: 29, top: 19 }
        );
        assert_eq!(
            navigated(
                &rows,
                Action::HalfPageUp,
                None,
                Viewport { cursor: 40, top: 30 }
            ),
            Viewport { cursor: 31, top: 21 }
        );
    }

    #[test]
    fn navigate_half_page_rounds_down_and_moves_at_least_one_row() {
        let rows = rows_of_a_long_commit();
        // 1 row: fewer than the sticky header can hide. 2 rows: as many as it can hide. 21 rows:
        // an odd number of rows not hidden.
        for (height, scrolled_count) in [(1, 1), (2, 1), (21, 9)] {
            let mut viewport = Viewport { cursor: 10, top: 10 };
            navigate(Action::HalfPageDown, None, &mut viewport, &rows, height);
            assert_eq!(
                viewport,
                Viewport {
                    cursor: 10 + scrolled_count,
                    top: 10 + scrolled_count
                },
                "height {height}"
            );
        }
    }

    #[test]
    fn navigate_half_page_is_repeated() {
        let rows = rows_of_a_long_commit();
        assert_eq!(
            navigated(
                &rows,
                Action::HalfPageDown,
                /* count */ Some(3),
                Viewport { cursor: 20, top: 10 }
            ),
            Viewport { cursor: 47, top: 37 }
        );
        assert_eq!(
            navigated(
                &rows,
                Action::HalfPageUp,
                /* count */ Some(2),
                Viewport { cursor: 40, top: 30 }
            ),
            Viewport { cursor: 22, top: 12 }
        );
    }

    #[test]
    fn navigate_half_page_down_and_up_by_the_same_count_go_back_to_the_starting_position() {
        let rows = rows_of_a_long_commit();
        // The screen stays at least 10 rows away from the first and last rows.
        let start = Viewport { cursor: 35, top: 30 };
        for height in [HEIGHT, HEIGHT + 1] {
            for count in [Some(1), Some(2)] {
                let mut viewport = start;
                navigate(Action::HalfPageDown, count, &mut viewport, &rows, height);
                navigate(Action::HalfPageUp, count, &mut viewport, &rows, height);
                assert_eq!(viewport, start, "height {height}, count {count:?}");
                navigate(Action::HalfPageUp, count, &mut viewport, &rows, height);
                navigate(Action::HalfPageDown, count, &mut viewport, &rows, height);
                assert_eq!(viewport, start, "height {height}, count {count:?}");
            }
        }
    }

    /// Indexes of the `rows` displayed from `viewport.top` on a screen `height` rows tall, without
    /// those hidden behind the sticky header: none while its rule is drawn over the actual rule
    /// (its file name is then drawn over the rows of the actual file name), otherwise all the
    /// rows it covers.
    fn displayed_row_indexes(
        rows: &DisplayedRows,
        viewport: Viewport,
        height: usize,
    ) -> Range<usize> {
        let hidden_count = view::sticky_header(rows, viewport, height)
            .filter(|header| {
                !matches!(
                    rows[viewport.top + header.rule_row].content,
                    Content::Rule(_)
                )
            })
            .map_or(0, |header| header.rule_row + 1);
        (viewport.top + hidden_count).min(rows.len())..(viewport.top + height).min(rows.len())
    }

    /// Indexes of the `rows` displayed at least once on a screen `height` rows tall, from
    /// `viewport`, while `action` is repeated `count` times (`dd` or `uu` with 2) until the screen
    /// stops.
    fn row_indexes_displayed_while_moving(
        rows: &DisplayedRows,
        action: Action,
        count: Option<usize>,
        viewport: Viewport,
        height: usize,
    ) -> BTreeSet<usize> {
        let mut viewport = viewport;
        let mut row_indexes: BTreeSet<_> = displayed_row_indexes(rows, viewport, height).collect();
        loop {
            let before = viewport;
            navigate(action, count, &mut viewport, rows, height);
            if viewport == before {
                return row_indexes;
            }
            row_indexes.extend(displayed_row_indexes(rows, viewport, height));
        }
    }

    #[test]
    fn navigate_half_page_twice_displays_every_row() {
        let rows = rows_of_a_long_commit();
        let len = rows.len();
        // From 5 rows, the sticky rule stops on the second screen row and hides a row.
        for height in 2..=HEIGHT + 1 {
            let first = Viewport::default();
            assert_eq!(
                row_indexes_displayed_while_moving(
                    &rows,
                    Action::HalfPageDown,
                    /* count */ Some(2),
                    first,
                    height
                ),
                (0..len).collect(),
                "height {height}"
            );
            let last = Viewport { cursor: len - height, top: len - height };
            assert_eq!(
                row_indexes_displayed_while_moving(
                    &rows,
                    Action::HalfPageUp,
                    /* count */ Some(2),
                    last,
                    height
                ),
                (0..len).collect(),
                "height {height}"
            );
        }
    }

    #[test]
    fn navigate_half_page_does_nothing_when_the_last_or_first_row_is_displayed() {
        let rows = rows_of_a_long_commit();
        let len = rows.len();
        let top = len - HEIGHT;
        assert_eq!(
            navigated(
                &rows,
                Action::HalfPageDown,
                None,
                Viewport { cursor: len - 15, top }
            ),
            Viewport { cursor: len - 15, top }
        );
        assert_eq!(
            navigated(
                &rows,
                Action::HalfPageUp,
                None,
                Viewport { cursor: 15, top: 0 }
            ),
            Viewport { cursor: 15, top: 0 }
        );
    }

    #[test]
    fn navigate_half_page_scrolls_by_fewer_rows_when_the_last_or_first_row_is_reached() {
        let rows = rows_of_a_long_commit();
        let len = rows.len();
        // Only 3 rows are left below the screen.
        let top = len - HEIGHT - 3;
        assert_eq!(
            navigated(
                &rows,
                Action::HalfPageDown,
                None,
                Viewport { cursor: top + 10, top }
            ),
            Viewport {
                cursor: len - HEIGHT + 10,
                top: len - HEIGHT
            }
        );
        assert_eq!(
            navigated(
                &rows,
                Action::HalfPageDown,
                Some(usize::MAX),
                Viewport { cursor: 20, top: 10 }
            ),
            Viewport {
                cursor: len - HEIGHT + 10,
                top: len - HEIGHT
            }
        );
        assert_eq!(
            navigated(
                &rows,
                Action::HalfPageUp,
                None,
                Viewport { cursor: 15, top: 3 }
            ),
            Viewport { cursor: 12, top: 0 }
        );
        assert_eq!(
            navigated(
                &rows,
                Action::HalfPageUp,
                Some(usize::MAX),
                Viewport { cursor: 20, top: 10 }
            ),
            Viewport { cursor: 10, top: 0 }
        );
    }

    #[test]
    fn navigate_page_moves_like_twice_half_a_page() {
        let rows = rows_of_a_long_commit();
        // The screen stays at least 10 rows away from the first and last rows.
        let start = Viewport { cursor: 35, top: 30 };
        for height in 2..=HEIGHT + 1 {
            for (page, half_page) in [
                (Action::PageDown, Action::HalfPageDown),
                (Action::PageUp, Action::HalfPageUp),
            ] {
                let mut paged = start;
                navigate(page, None, &mut paged, &rows, height);
                let mut half_paged_twice = start;
                navigate(half_page, None, &mut half_paged_twice, &rows, height);
                navigate(half_page, None, &mut half_paged_twice, &rows, height);
                let mut half_paged_with_count = start;
                navigate(
                    half_page,
                    /* count */ Some(2),
                    &mut half_paged_with_count,
                    &rows,
                    height,
                );
                assert_eq!(paged, half_paged_twice, "height {height}, {page:?}");
                assert_eq!(paged, half_paged_with_count, "height {height}, {page:?}");
            }
        }
    }

    #[test]
    fn navigate_page_moves_like_half_a_page_on_a_one_row_screen() {
        let rows = rows_of_a_long_commit();
        let start = Viewport { cursor: 30, top: 30 };
        for (page, half_page) in [
            (Action::PageDown, Action::HalfPageDown),
            (Action::PageUp, Action::HalfPageUp),
        ] {
            let mut paged = start;
            navigate(page, None, &mut paged, &rows, /* height */ 1);
            let mut half_paged = start;
            navigate(half_page, None, &mut half_paged, &rows, /* height */ 1);
            assert_eq!(paged, half_paged, "{page:?}");
        }
    }

    #[test]
    fn navigate_page_is_repeated() {
        let rows = rows_of_a_long_commit();
        // A page of the `HEIGHT` rows is 18 rows.
        assert_eq!(
            navigated(
                &rows,
                Action::PageDown,
                /* count */ Some(2),
                Viewport { cursor: 20, top: 10 }
            ),
            Viewport { cursor: 56, top: 46 }
        );
        assert_eq!(
            navigated(
                &rows,
                Action::PageUp,
                /* count */ Some(2),
                Viewport { cursor: 60, top: 50 }
            ),
            Viewport { cursor: 24, top: 14 }
        );
    }

    #[test]
    fn navigate_page_by_page_displays_every_row() {
        let rows = rows_of_a_long_commit();
        let len = rows.len();
        for height in 1..=HEIGHT + 1 {
            let first = Viewport::default();
            assert_eq!(
                row_indexes_displayed_while_moving(&rows, Action::PageDown, None, first, height),
                (0..len).collect(),
                "height {height}"
            );
            let last = Viewport { cursor: len - height, top: len - height };
            assert_eq!(
                row_indexes_displayed_while_moving(&rows, Action::PageUp, None, last, height),
                (0..len).collect(),
                "height {height}"
            );
        }
    }

    #[test]
    fn navigate_screen_top_and_bottom_go_to_the_row_given_by_the_number() {
        let rows = rows_of_a_long_commit();
        // Far from the scrolloff margins of the `HEIGHT` rows.
        assert_eq!(
            navigated(
                &rows,
                Action::ScreenTop,
                /* count */ Some(8),
                Viewport { cursor: 20, top: 10 }
            ),
            Viewport { cursor: 17, top: 10 }
        );
        assert_eq!(
            navigated(
                &rows,
                Action::ScreenBottom,
                /* count */ Some(8),
                Viewport { cursor: 20, top: 10 }
            ),
            Viewport { cursor: 22, top: 10 }
        );
    }

    #[test]
    fn navigate_first_goes_to_the_first_row() {
        let rows = rows_of_a_long_commit();
        assert_eq!(
            navigated(&rows, Action::First, None, Viewport { cursor: 50, top: 40 }),
            Viewport { cursor: 0, top: 0 }
        );
    }

    #[test]
    fn navigate_last_goes_to_the_last_row_and_scrolls_just_enough_to_display_it() {
        let rows = rows_of_a_long_commit();
        let len = rows.len();
        assert_eq!(
            navigated(&rows, Action::Last, None, Viewport { cursor: 0, top: 0 }),
            Viewport { cursor: len - 1, top: len - HEIGHT }
        );
        // Already displayed: the screen doesn't move more than needed.
        let almost = Viewport { cursor: len - 10, top: len - HEIGHT };
        assert_eq!(
            navigated(&rows, Action::Last, None, almost),
            Viewport { cursor: len - 1, top: len - HEIGHT }
        );
    }

    #[test]
    fn navigate_first_and_last_ignore_the_count() {
        let rows = rows_of_a_long_commit();
        let start = Viewport { cursor: 50, top: 40 };
        for action in [Action::First, Action::Last] {
            assert_eq!(
                navigated(&rows, action, /* count */ Some(5), start),
                navigated(&rows, action, /* count */ None, start),
                "{action:?}"
            );
        }
    }

    #[test]
    fn navigate_last_with_a_too_large_number_goes_to_the_last_row() {
        let rows = rows_of_a_long_commit();
        let len = rows.len();
        assert_eq!(
            navigated(
                &rows,
                Action::Last,
                Some(len + 1),
                Viewport { cursor: 0, top: 0 }
            ),
            Viewport { cursor: len - 1, top: len - HEIGHT }
        );
        assert_eq!(
            navigated(
                &rows,
                Action::Last,
                Some(usize::MAX),
                Viewport { cursor: 0, top: 0 }
            ),
            Viewport { cursor: len - 1, top: len - HEIGHT }
        );
    }

    #[test]
    fn navigate_next_revision_goes_to_the_header_of_the_next_commit() {
        let commits = short_commits();
        let rows = rows_of(&commits, /* width */ 110);
        let headers = header_row_indexes(&commits, /* width */ 110);
        assert_eq!(
            navigated(
                &rows,
                Action::NextRevision,
                None,
                Viewport { cursor: 0, top: 0 }
            )
            .cursor,
            headers[1]
        );
        assert_eq!(
            navigated(
                &rows,
                Action::NextRevision,
                None,
                Viewport { cursor: headers[1] + 3, top: 0 }
            )
            .cursor,
            headers[2]
        );
    }

    #[test]
    fn navigate_next_revision_from_a_separator_goes_to_the_commit_below_its_own() {
        let commits = short_commits();
        let rows = rows_of(&commits, /* width */ 110);
        let headers = header_row_indexes(&commits, /* width */ 110);
        assert_eq!(
            navigated(
                &rows,
                Action::NextRevision,
                None,
                Viewport { cursor: headers[1] - 1, top: 0 }
            )
            .cursor,
            headers[2]
        );
    }

    #[test]
    fn navigate_next_revision_is_repeated_and_stops_on_the_last_commit() {
        let commits = short_commits();
        let rows = rows_of(&commits, /* width */ 110);
        let headers = header_row_indexes(&commits, /* width */ 110);
        assert_eq!(
            navigated(
                &rows,
                Action::NextRevision,
                /* count */ Some(2),
                Viewport { cursor: 0, top: 0 }
            )
            .cursor,
            headers[2]
        );
        assert_eq!(
            navigated(
                &rows,
                Action::NextRevision,
                Some(usize::MAX),
                Viewport { cursor: 0, top: 0 }
            )
            .cursor,
            *headers.last().unwrap()
        );
    }

    #[test]
    fn navigate_next_revision_on_the_last_commit_only_scrolls_the_cursor_row_to_the_top_margin() {
        let commits = short_then_long_commits();
        let rows = rows_of(&commits, /* width */ 110);
        let headers = header_row_indexes(&commits, /* width */ 110);
        let before = Viewport { cursor: headers[1] + 10, top: headers[1] };
        assert_eq!(
            navigated(&rows, Action::NextRevision, None, before),
            Viewport {
                cursor: headers[1] + 10,
                top: headers[1] + 10 - SCROLLOFF
            }
        );
    }

    #[test]
    fn navigate_previous_revision_goes_to_the_header_then_to_the_previous_commit() {
        let commits = short_commits();
        let rows = rows_of(&commits, /* width */ 110);
        let headers = header_row_indexes(&commits, /* width */ 110);
        let middle = Viewport { cursor: headers[2] + 3, top: headers[2] };
        let middle = navigated(&rows, Action::PreviousRevision, None, middle);
        assert_eq!(middle.cursor, headers[2]);
        assert_eq!(
            navigated(&rows, Action::PreviousRevision, None, middle).cursor,
            headers[1]
        );
    }

    #[test]
    fn navigate_previous_revision_from_a_separator_goes_to_the_commit_above_its_own() {
        let commits = short_commits();
        let rows = rows_of(&commits, /* width */ 110);
        let headers = header_row_indexes(&commits, /* width */ 110);
        assert_eq!(
            navigated(
                &rows,
                Action::PreviousRevision,
                None,
                Viewport { cursor: headers[2] - 1, top: 0 }
            )
            .cursor,
            headers[1]
        );
    }

    #[test]
    fn navigate_previous_revision_is_repeated_and_stops_on_the_first_commit() {
        let commits = short_commits();
        let rows = rows_of(&commits, /* width */ 110);
        let headers = header_row_indexes(&commits, /* width */ 110);
        // The first one goes to the header of the commit, the next one to the previous commit.
        let start = Viewport { cursor: headers[2] + 3, top: headers[2] };
        assert_eq!(
            navigated(
                &rows,
                Action::PreviousRevision,
                /* count */ Some(2),
                start
            )
            .cursor,
            headers[1]
        );
        assert_eq!(
            navigated(&rows, Action::PreviousRevision, Some(usize::MAX), start).cursor,
            0
        );
    }

    #[test]
    fn navigate_previous_revision_does_nothing_on_the_header_of_the_first_commit() {
        let rows = rows_of(&short_commits(), /* width */ 110);
        let before = Viewport { cursor: 0, top: 0 };
        assert_eq!(
            navigated(&rows, Action::PreviousRevision, None, before),
            before
        );
    }

    #[test]
    fn navigate_next_and_previous_revision_go_between_the_index_and_the_working_directory() {
        let (index, working_directory) = fake::dirty_directory();
        let rows = rows_of_revisions(
            &[
                Revision::Index(index),
                Revision::WorkingDirectory(working_directory),
            ],
            /* width */ 110,
        );
        let working_directory_header = view::header_row(&rows, /* revision_index */ 1).unwrap();
        let on_index = Viewport { cursor: 0, top: 0 };
        let on_working_directory = navigated(&rows, Action::NextRevision, None, on_index);
        assert_eq!(on_working_directory.cursor, working_directory_header);
        assert_eq!(
            navigated(&rows, Action::PreviousRevision, None, on_working_directory).cursor,
            0
        );
    }

    #[test]
    fn navigate_next_revision_scrolls_its_header_row_to_the_top_margin() {
        let commits = short_then_long_commits();
        let rows = rows_of(&commits, /* width */ 110);
        let headers = header_row_indexes(&commits, /* width */ 110);
        assert_eq!(
            navigated(
                &rows,
                Action::NextRevision,
                None,
                Viewport { cursor: 0, top: 0 }
            ),
            Viewport {
                cursor: headers[1],
                top: headers[1] - SCROLLOFF
            }
        );
    }

    #[test]
    fn navigate_previous_revision_scrolls_its_header_row_to_the_top_margin() {
        let commits = short_then_long_commits();
        let rows = rows_of(&commits, /* width */ 110);
        let headers = header_row_indexes(&commits, /* width */ 110);
        let inside_the_long_commit = Viewport {
            cursor: headers[1] + 30,
            top: headers[1] + 20,
        };
        assert_eq!(
            navigated(
                &rows,
                Action::PreviousRevision,
                None,
                inside_the_long_commit
            ),
            Viewport {
                cursor: headers[1],
                top: headers[1] - SCROLLOFF
            }
        );
    }

    #[test]
    fn navigate_next_revision_does_not_display_empty_space_after_the_last_row() {
        // The last commit is displayed on fewer rows than the screen.
        let commits = short_commits();
        let rows = rows_of(&commits, /* width */ 110);
        let headers = header_row_indexes(&commits, /* width */ 110);
        assert_eq!(
            navigated(
                &rows,
                Action::NextRevision,
                /* count */ Some(2),
                Viewport { cursor: 0, top: 0 }
            ),
            Viewport {
                cursor: headers[2],
                top: rows.len() - HEIGHT
            }
        );
    }

    #[test]
    fn navigate_next_file_scrolls_the_name_of_the_next_file_to_the_top_margin() {
        let rows = rows_of_a_long_commit();
        let name_rows = file_name_row_indexes(&rows);
        assert_eq!(
            navigated(
                &rows,
                Action::NextFileOrRevision,
                None,
                Viewport { cursor: name_rows[0], top: 0 }
            ),
            Viewport {
                cursor: name_rows[1],
                top: name_rows[1] - SCROLLOFF
            }
        );
    }

    #[test]
    fn navigate_next_file_is_repeated() {
        let rows = rows_of_a_long_commit();
        let name_rows = file_name_row_indexes(&rows);
        assert_eq!(
            navigated(
                &rows,
                Action::NextFileOrRevision,
                /* count */ Some(2),
                Viewport { cursor: name_rows[0], top: 0 }
            )
            .cursor,
            name_rows[2]
        );
    }

    #[test]
    fn navigate_previous_file_scrolls_the_name_of_the_file_to_the_top_margin() {
        let rows = rows_of_a_long_commit();
        let name_rows = file_name_row_indexes(&rows);
        // The blank row above the 3rd file is below the name of the 2nd one.
        let below_the_second_file = Viewport {
            cursor: name_rows[2] - 1,
            top: name_rows[1],
        };
        assert_eq!(
            navigated(
                &rows,
                Action::PreviousFileOrRevision,
                None,
                below_the_second_file
            ),
            Viewport {
                cursor: name_rows[1],
                top: name_rows[1] - SCROLLOFF
            }
        );
    }

    #[test]
    fn navigate_previous_file_is_repeated() {
        let rows = rows_of_a_long_commit();
        let name_rows = file_name_row_indexes(&rows);
        // From the blank row above the 3rd file, the first one goes to the name of the 2nd file,
        // the next one to the 1st file.
        assert_eq!(
            navigated(
                &rows,
                Action::PreviousFileOrRevision,
                /* count */ Some(2),
                Viewport {
                    cursor: name_rows[2] - 1,
                    top: name_rows[1]
                }
            )
            .cursor,
            name_rows[0]
        );
    }

    #[test]
    fn navigate_ignores_actions_that_are_not_movements() {
        let rows = rows_of_a_long_commit();
        let before = Viewport { cursor: 20, top: 10 };
        for action in [
            Action::Quit,
            Action::Suspend,
            Action::ClearScreen,
            Action::Digit(3),
        ] {
            assert_eq!(navigated(&rows, action, None, before), before);
        }
    }

    #[test]
    fn navigate_without_rows_does_nothing() {
        for action in [
            Action::Down,
            Action::Last,
            Action::NextRevision,
            Action::NextFileOrRevision,
            Action::PreviousFileOrRevision,
            Action::HalfPageDown,
        ] {
            let mut viewport = Viewport::default();
            navigate(
                action,
                /* count */ Some(3),
                &mut viewport,
                &DisplayedRows::default(),
                HEIGHT,
            );
            assert_eq!(viewport, Viewport::default(), "{action:?}");
        }
    }

    /// The presses of the keys `codes`, without modifiers.
    fn keys(codes: &[KeyCode]) -> Vec<Event> {
        codes
            .iter()
            .map(|&code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE)))
            .collect()
    }

    /// The tasks of revisions of one displayed file each but the revision 3 (two files), the rows
    /// of `rows_requests` being requested, and the colors restricted to `restriction`.
    fn color_tasks(rows_requests: &[usize], restriction: Option<Range<usize>>) -> ColorTasks {
        let files_syntax = vec![
            vec![None],
            vec![None],
            vec![None],
            vec![None, None],
            vec![None],
        ];
        ColorTasks {
            next_file_indexes: (0..files_syntax.len()).map(|index| (index, 0)).collect(),
            remaining_files_count: files_syntax.iter().map(Vec::len).sum(),
            files_syntax,
            pending_grammars: BTreeSet::new(),
            waiting: BTreeMap::new(),
            rows_requests: rows_requests.iter().copied().collect(),
            rows_in_progress: BTreeSet::new(),
            widths: Some(Widths { width: 80, left_width: 40 }),
            restriction,
        }
    }

    /// The tasks taken from `tasks` until there is none, each as its revision and, for a file,
    /// the index of the file.
    fn taken_tasks(mut tasks: ColorTasks, focus_index: usize) -> Vec<(usize, Option<usize>)> {
        iter::from_fn(|| tasks.take_next(focus_index))
            .map(|task| match task {
                ColorTask::Rows { revision_index, .. } => (revision_index, None),
                ColorTask::File { revision_index, file_index } => {
                    (revision_index, Some(file_index))
                }
            })
            .collect()
    }

    /// Wait until `job` has computed the syntax of all the displayed files.
    fn wait_for_whole_content_parsed(job: &ColorJob) {
        while !matches!(job.events.recv().unwrap(), ColorEvent::WholeContentParsed) {}
    }

    #[test]
    fn syntax_computed_again_after_a_build_is_the_syntax_computed_with_the_built_grammar() {
        let directory = tempfile::tempdir().unwrap();
        let highlighting = Arc::new(syntax::tests::rust_highlighting(directory.path()));
        let [mut commit, ..] = short_commits();
        // The Rust grammar is just built, the Python one isn't, the last language is unknown.
        commit.files = vec![
            syntax::tests::file("src/lib.rs", None, Some("fn a() {} // b\n")),
            syntax::tests::file("scripts/c.py", None, Some("import d\n")),
            syntax::tests::file("data/palette.xyz", None, Some("e\n")),
        ];
        let built_grammars = BTreeSet::from(["rust".to_string()]);
        // The syntax computed before the build: the Rust file isn't parsed.
        let mut files_syntax: Vec<_> = commit
            .files
            .iter()
            .map(|file| highlighting.file_syntax(file))
            .collect();
        files_syntax[0] = FileSyntax {
            missing_grammars: built_grammars.clone(),
            ..FileSyntax::default()
        };
        let revisions = Revisions::from(revisions_of(&[commit]));
        let syntax_after_build = RevisionsSyntax::new(revisions.len());
        let ((colors, missing_grammars), ignored_lens) = files_syntax
            .into_iter()
            .map(|file_syntax| {
                (
                    (file_syntax.colors, file_syntax.missing_grammars),
                    file_syntax.ignored_lens,
                )
            })
            .unzip();
        syntax_after_build.set(
            0,
            Arc::new(RevisionSyntax {
                colors,
                ignored_lens: Some(Arc::new(ignored_lens)),
                missing_grammars,
            }),
        );
        let syntax_with_grammar = RevisionsSyntax::new(revisions.len());
        with_loaded_inputs(&revisions, |inputs| {
            thread::scope(|scope| {
                let computed = CancelledJob {
                    files_syntax: vec![Vec::new()],
                    waiting: BTreeMap::new(),
                    rows_requests: VecDeque::new(),
                    widths: None,
                };
                let job = ColorJob::spawn(
                    scope,
                    inputs,
                    Arc::clone(&highlighting),
                    &syntax_after_build,
                    /* pending_grammars */ BTreeSet::new(),
                    Some((computed, &built_grammars)),
                );
                wait_for_whole_content_parsed(&job);
                let job = ColorJob::spawn(
                    scope,
                    inputs,
                    highlighting,
                    &syntax_with_grammar,
                    /* pending_grammars */ BTreeSet::new(),
                    /* previous */ None,
                );
                wait_for_whole_content_parsed(&job);
            });
        });
        let after_build = syntax_after_build.get(0).unwrap();
        let with_grammar = syntax_with_grammar.get(0).unwrap();
        assert!(!with_grammar.colors[0].is_empty());
        assert_eq!(after_build.colors, with_grammar.colors);
        assert_eq!(after_build.ignored_lens, with_grammar.ignored_lens);
        assert_eq!(after_build.missing_grammars, with_grammar.missing_grammars);
    }

    #[test]
    fn syntax_of_a_revision_loaded_after_the_job_started_is_computed_once_added() {
        let directory = tempfile::tempdir().unwrap();
        let highlighting = Arc::new(syntax::tests::rust_highlighting(directory.path()));
        let [mut commit, ..] = short_commits();
        commit.files = vec![syntax::tests::file("src/lib.rs", None, Some("fn a() {}\n"))];
        let [revision] = revisions_of(&[commit]).try_into().unwrap();
        let revisions = Revisions::unloaded(RevisionGroups::new(
            /* commits_count */ 1, /* uncommitted_count */ 0,
            /* todo_entries_count */ 0,
        ));
        let syntax = RevisionsSyntax::new(revisions.len());
        with_loaded_inputs(&revisions, |inputs| {
            thread::scope(|scope| {
                let job = ColorJob::spawn(
                    scope,
                    inputs,
                    highlighting,
                    &syntax,
                    /* pending_grammars */ BTreeSet::new(),
                    /* previous */ None,
                );
                wait_for_whole_content_parsed(&job);
                assert!(syntax.get(0).is_none());
                revisions.set(0, revision);
                assert!(job.add_revisions(&revisions, &[0], &syntax));
                wait_for_whole_content_parsed(&job);
                // Added once.
                assert!(!job.add_revisions(&revisions, &[0], &syntax));
            });
        });
        assert!(!syntax.get(0).unwrap().colors[0].is_empty());
    }

    #[test]
    fn unsent_rows_requests_are_those_being_built_then_those_waiting() {
        let mut tasks = color_tasks(&[4, 1, 3], /* restriction */ None);
        assert!(matches!(
            tasks.take_next(/* focus_index */ 0),
            Some(ColorTask::Rows { revision_index: 4, .. })
        ));
        assert_eq!(tasks.take_unsent_rows_requests(), [4, 1, 3]);
        assert!(tasks.take_unsent_rows_requests().is_empty());
    }

    #[test]
    fn rows_requested_from_a_cancelled_job_are_built_by_the_next_one() {
        let directory = tempfile::tempdir().unwrap();
        let highlighting = Arc::new(syntax::tests::rust_highlighting(directory.path()));
        let revisions = Revisions::from(revisions_of(&short_commits()));
        let syntax = RevisionsSyntax::new(revisions.len());
        let widths = Widths { width: 80, left_width: 40 };
        with_loaded_inputs(&revisions, |inputs| {
            thread::scope(|scope| {
                let spawn = |previous| {
                    ColorJob::spawn(
                        scope,
                        inputs,
                        Arc::clone(&highlighting),
                        &syntax,
                        /* pending_grammars */ BTreeSet::new(),
                        previous,
                    )
                };
                let job = spawn(None);
                // Without widths, the rows wait.
                job.request_rows(1);
                let cancelled = job.cancel();
                let no_grammars = BTreeSet::new();
                let job = spawn(Some((cancelled, &no_grammars)));
                job.set_widths(widths);
                let built = iter::from_fn(|| job.events.recv_timeout(Duration::from_secs(10)).ok())
                    .find_map(|event| match event {
                        ColorEvent::Rows(rows) => Some(rows),
                        ColorEvent::WholeContentParsed => None,
                    })
                    .unwrap();
                assert_eq!((built.revision_index, built.widths), (1, widths));
            });
        });
    }

    #[test]
    fn revisions_stop_waiting_once_none_of_their_grammars_is_pending() {
        let grammars = |names: &[&str]| -> BTreeSet<String> {
            names.iter().map(|name| name.to_string()).collect()
        };
        let mut tasks = color_tasks(&[], /* restriction */ None);
        tasks.pending_grammars = grammars(&["python", "zig"]);
        tasks
            .waiting
            .insert(0, (vec![vec![vec![3]]], grammars(&["rust", "zig"])));
        tasks.waiting.insert(1, (Vec::new(), grammars(&["python"])));
        assert_eq!(
            tasks.settle(&grammars(&["python"])),
            [(0, vec![vec![vec![3]]])]
        );
        assert_eq!(tasks.pending_grammars, grammars(&["python"]));
        assert_eq!(tasks.waiting.keys().copied().collect::<Vec<_>>(), [1]);
    }

    #[test]
    fn requested_rows_then_files_nearest_to_the_focus_are_taken_first() {
        assert_eq!(
            taken_tasks(color_tasks(&[4], None), /* focus_index */ 2),
            [
                (4, None),
                (2, Some(0)),
                // Below the focus on a tie.
                (3, Some(0)),
                (3, Some(1)),
                (1, Some(0)),
                (4, Some(0)),
                (0, Some(0)),
            ]
        );
    }

    #[test]
    fn only_the_files_of_the_restriction_are_taken() {
        // The nearest revision to the focus, 1, is outside of the restriction.
        assert_eq!(
            taken_tasks(color_tasks(&[], Some(2..4)), /* focus_index */ 1),
            [(2, Some(0)), (3, Some(0)), (3, Some(1))]
        );
    }

    #[test]
    fn timing_is_written_in_milliseconds() {
        let timing = Timing {
            first_full_screen: Some(Duration::from_micros(123_456)),
            first_user_action_applied: Some(Duration::from_micros(200_000)),
            first_complete_screen: Some(Duration::from_micros(234_567)),
            first_colored_screen: Some(Duration::from_micros(300_000)),
            whole_content_parsed: Some(Duration::from_micros(345_678)),
            refreshes: vec![Duration::from_micros(1_500), Duration::from_millis(2)],
            search_jumps: vec![Duration::from_micros(4_500), Duration::from_millis(3)],
        };
        assert_eq!(
            timing.to_json(),
            "{\"first_full_screen_ms\": 123.456, \"first_user_action_applied_ms\": 200.000, \
             \"first_complete_screen_ms\": 234.567, \"first_colored_screen_ms\": 300.000, \
             \"whole_content_parsed_ms\": 345.678, \"longest_search_jump_ms\": 4.500, \
             \"refresh_ms\": [1.500, 2.000]}\n"
        );
    }

    #[test]
    fn timing_of_frames_not_drawn_is_null() {
        assert_eq!(
            Timing::default().to_json(),
            "{\"first_full_screen_ms\": null, \"first_user_action_applied_ms\": null, \
             \"first_complete_screen_ms\": null, \"first_colored_screen_ms\": null, \
             \"whole_content_parsed_ms\": null, \"longest_search_jump_ms\": null, \
             \"refresh_ms\": []}\n"
        );
    }

    #[test]
    fn keys_sent_after_the_parse_follow_those_sent_immediately() {
        let mut sent_events =
            SentEvents::new(keys(&[KeyCode::Char('G')]), keys(&[KeyCode::Char('q')]));
        let mut next = || {
            read_event(
                &mut sent_events,
                Parsing::Done,
                /* poll_interval */ None,
            )
            .unwrap()
        };
        assert_eq!(next(), Some(key(KeyCode::Char('G'))));
        assert_eq!(next(), Some(key(KeyCode::Char('q'))));
    }

    #[test]
    fn keys_sent_after_the_parse_wait_for_it() {
        let mut sent_events = SentEvents::new(Vec::new(), keys(&[KeyCode::Char('G')]));
        let mut next = |parsing| {
            read_event(&mut sent_events, parsing, /* poll_interval */ None).unwrap()
        };
        assert_eq!(next(Parsing::InProgress), None);
        assert_eq!(next(Parsing::Done), Some(key(KeyCode::Char('G'))));
    }

    /// The rows of `rows` whose right half displays `text`.
    fn rows_displaying(rows: &DisplayedRows, text: &str) -> Vec<usize> {
        rows.iter()
            .enumerate()
            .filter(|(_, row)| match &row.content {
                Content::Split { right, .. } => right.to_string().contains(text),
                _ => false,
            })
            .map(|(row_index, _)| row_index)
            .collect()
    }

    /// Where `jump` goes, once known, with the matches of `typed` in the rows `rows` of
    /// `revisions`, displayed on the screen of `viewport`, `height` rows tall.
    fn jumped(
        revisions: &[Revision],
        rows: &mut WrappedRows,
        typed: &str,
        jump: &SearchJump,
        viewport: Viewport,
        height: usize,
    ) -> JumpTarget {
        with_loaded_inputs(&Revisions::from(revisions.to_vec()), |inputs| {
            thread::scope(|scope| {
                let search_inputs = SearchInputs {
                    revisions: inputs.revisions,
                    foldings: inputs.foldings,
                    pairs_cache: inputs.pairs_cache,
                    theme: inputs.theme,
                    dates: inputs.dates,
                };
                let pattern = Pattern::new(typed, SearchSettings::default()).map(Arc::new);
                let mut search = start_search(
                    scope,
                    search_inputs,
                    pattern,
                    typed,
                    jump.direction,
                    /* revision_index */ 0,
                )
                .unwrap();
                let builder =
                    RowsBuilder::new(inputs, /* syntax */ None, /* rows_job */ None);
                let deadline = Instant::now() + Duration::from_secs(10);
                let mut viewport = viewport;
                loop {
                    search.poll(inputs.foldings);
                    let target =
                        jump_target(jump, &mut search, rows, &mut viewport, height, &builder)
                            .unwrap();
                    if target != JumpTarget::Unknown {
                        return target;
                    }
                    assert!(Instant::now() < deadline, "the matches are known");
                    thread::sleep(SEARCH_POLL_INTERVAL);
                }
            })
        })
    }

    /// A jump of `count` stops in `direction` from the row `from` of `rows`, `start_row` saying
    /// whether a match starting on it is a result.
    fn jump_from(
        rows: &WrappedRows,
        from: usize,
        direction: Direction,
        start_row: StartRow,
        count: usize,
    ) -> SearchJump {
        SearchJump {
            direction,
            from: Some(rows.rows[from].anchor()),
            start_row,
            count,
            wait: JumpWait::Events,
            read: Instant::now(),
        }
    }

    /// Revisions whose only file is [`file_with_two_hunks()`], whose line `LINE 10` is added once
    /// per revision.
    fn revisions_with_one_match_each() -> Vec<Revision> {
        vec![commit_with_two_hunks(); 3]
    }

    #[test]
    fn next_match_goes_to_the_next_stop_in_the_middle_of_the_screen() {
        let revisions = revisions_with_one_match_each();
        let mut rows = WrappedRows::new(
            rows_of_revisions(&revisions, /* width */ 110),
            fifty_fifty(/* width */ 110),
        );
        let stops = rows_displaying(&rows.rows, "LINE 10");
        assert_eq!(stops.len(), 3);
        let jump = jump_from(&rows, stops[0], Direction::Forward, StartRow::Excluded, 1);
        assert_eq!(
            jumped(
                &revisions,
                &mut rows,
                "LINE 10",
                &jump,
                Viewport::default(),
                /* height */ 11
            ),
            JumpTarget::Found(Viewport { cursor: stops[1], top: stops[1] - 5 })
        );
    }

    #[test]
    fn match_displayed_on_the_screen_does_not_move_it_even_inside_the_scrolloff_margin() {
        let revisions = revisions_with_one_match_each();
        let mut rows = WrappedRows::new(
            rows_of_revisions(&revisions, /* width */ 110),
            fifty_fifty(/* width */ 110),
        );
        let stops = rows_displaying(&rows.rows, "LINE 10");
        let jump = jump_from(&rows, stops[0], Direction::Forward, StartRow::Excluded, 1);
        // The next stop is on the last row of the screen.
        let viewport = Viewport { cursor: stops[0], top: stops[1] - 10 };
        assert_eq!(
            jumped(
                &revisions, &mut rows, "LINE 10", &jump, viewport, /* height */ 11
            ),
            JumpTarget::Found(Viewport { cursor: stops[1], top: viewport.top })
        );
    }

    #[test]
    fn match_under_the_sticky_header_goes_to_the_middle_of_the_screen() {
        let revisions = revisions_with_one_match_each();
        let mut rows = WrappedRows::new(
            rows_of_revisions(&revisions, /* width */ 110),
            fifty_fifty(/* width */ 110),
        );
        let stops = rows_displaying(&rows.rows, "LINE 10");
        let jump = jump_from(&rows, stops[0], Direction::Forward, StartRow::Excluded, 1);
        // The next stop is on the first row of the screen, inside its file.
        let viewport = Viewport { cursor: stops[1], top: stops[1] };
        assert!(view::sticky_header(&rows.rows, viewport, /* height */ 11).is_some());
        assert_eq!(
            jumped(
                &revisions, &mut rows, "LINE 10", &jump, viewport, /* height */ 11
            ),
            JumpTarget::Found(Viewport { cursor: stops[1], top: stops[1] - 5 })
        );
    }

    #[test]
    fn a_count_goes_over_as_many_stops() {
        let revisions = revisions_with_one_match_each();
        let mut rows = WrappedRows::new(
            rows_of_revisions(&revisions, /* width */ 110),
            fifty_fifty(/* width */ 110),
        );
        let stops = rows_displaying(&rows.rows, "LINE 10");
        let jump = jump_from(
            &rows,
            /* from */ 0,
            Direction::Forward,
            StartRow::Excluded,
            2,
        );
        let JumpTarget::Found(viewport) = jumped(
            &revisions,
            &mut rows,
            "LINE 10",
            &jump,
            Viewport::default(),
            /* height */ 11,
        ) else {
            panic!("the second stop is found");
        };
        assert_eq!(viewport.cursor, stops[1]);
    }

    #[test]
    fn search_from_a_stop_includes_it_and_next_match_does_not() {
        let revisions = revisions_with_one_match_each();
        let mut rows = WrappedRows::new(
            rows_of_revisions(&revisions, /* width */ 110),
            fifty_fifty(/* width */ 110),
        );
        let stops = rows_displaying(&rows.rows, "LINE 10");
        for (start_row, expected) in [
            (StartRow::Included, stops[1]),
            (StartRow::Excluded, stops[0]),
        ] {
            let jump = jump_from(&rows, stops[1], Direction::Backward, start_row, 1);
            let JumpTarget::Found(viewport) = jumped(
                &revisions,
                &mut rows,
                "LINE 10",
                &jump,
                Viewport::default(),
                /* height */ 11,
            ) else {
                panic!("a stop is found");
            };
            assert_eq!(viewport.cursor, expected, "{start_row:?}");
        }
    }

    #[test]
    fn jump_beyond_the_last_stop_finds_no_more_matches_and_without_any_no_matches() {
        let revisions = revisions_with_one_match_each();
        let mut rows = WrappedRows::new(
            rows_of_revisions(&revisions, /* width */ 110),
            fifty_fifty(/* width */ 110),
        );
        let stops = rows_displaying(&rows.rows, "LINE 10");
        let jump = jump_from(&rows, stops[2], Direction::Forward, StartRow::Excluded, 1);
        assert_eq!(
            jumped(
                &revisions,
                &mut rows,
                "LINE 10",
                &jump,
                Viewport::default(),
                /* height */ 11
            ),
            JumpTarget::NoMoreMatches
        );
        assert_eq!(
            jumped(
                &revisions,
                &mut rows,
                "LINE 99",
                &jump,
                Viewport::default(),
                /* height */ 11
            ),
            JumpTarget::NoMatches
        );
    }

    #[test]
    fn next_match_direction_follows_the_setting() {
        for (result_direction, expected) in [
            (ResultDirection::Fixed, Direction::Forward),
            (ResultDirection::SearchDirection, Direction::Backward),
        ] {
            assert_eq!(
                jump_direction(Action::NextMatch, Direction::Backward, result_direction),
                expected
            );
            assert_eq!(
                jump_direction(Action::PreviousMatch, Direction::Backward, result_direction),
                expected.reversed()
            );
        }
    }

    /// Number of lines `+` displays in the tests: fewer than the lines around the hunks of
    /// [`file_with_two_hunks()`].
    const EXPAND_CONTEXT: usize = 4;

    /// A commit whose only file is [`file_with_two_hunks()`].
    fn commit_with_two_hunks() -> Revision {
        let mut commit = fake::small();
        commit.files = vec![file_with_two_hunks()];
        Revision::Commit(commit)
    }

    /// Where the cursor is put before an action of [`folded()`]: on the row of a line of a hunk,
    /// by its number before the change, or on the name of the first file.
    #[derive(Clone, Copy)]
    enum CursorOn {
        Line(u32),
        FileName,
    }

    /// Apply each of `actions` (with its count) to all the rows of `revisions`, after putting the
    /// cursor where it says, with the screen at the top. Return the rows, the viewport and the
    /// folding of the first revision.
    fn folded(
        revisions: &[Revision],
        actions: &[(CursorOn, Action, Option<usize>)],
    ) -> (DisplayedRows, Viewport, RevisionFolding) {
        let all_revision_indexes: Vec<_> = (0..revisions.len()).collect();
        let mut rows = partially_built(revisions, &all_revision_indexes);
        let mut viewport = Viewport::default();
        let mut lines_counts = vec![None; revisions.len()];
        let folding = with_inputs_returning(revisions, |inputs| {
            let builder =
                RowsBuilder::new(inputs, /* syntax */ None, /* rows_job */ None);
            for &(cursor_on, action, count) in actions {
                let cursor = match cursor_on {
                    CursorOn::Line(number) => row_of_line(&rows.rows, number),
                    CursorOn::FileName => file_name_row(&rows.rows),
                };
                viewport = Viewport { cursor, top: 0 };
                fold(
                    action,
                    count,
                    &mut rows,
                    /* rewrapped */ None,
                    &mut viewport,
                    /* pinned_screen_row */ &mut None,
                    HEIGHT,
                    &builder,
                    EXPAND_CONTEXT,
                    &mut lines_counts,
                )
                .unwrap();
            }
            (*inputs.foldings.get(0)).clone()
        });
        (rows.rows, viewport, folding)
    }

    /// Return what `test` returns with the inputs of the rows of `revisions`.
    fn with_inputs_returning<R>(revisions: &[Revision], test: impl FnOnce(RowsInputs) -> R) -> R {
        with_loaded_inputs(&Revisions::from(revisions.to_vec()), test)
    }

    /// Index of the first row of `rows` displaying the line numbered `number` before the change.
    fn row_of_line(rows: &DisplayedRows, number: u32) -> usize {
        (0..rows.len())
            .find(|&index| {
                rows[index].line_numbers.before.map(|before| before.get()) == Some(number)
            })
            .unwrap_or_else(|| panic!("no row displays the line {number}"))
    }

    /// Index of the first row of the name of the first file of `rows`.
    fn file_name_row(rows: &DisplayedRows) -> usize {
        view::first_file_name_rows(rows).next().unwrap()
    }

    /// The numbers before the change of the lines displayed by `rows`.
    fn displayed_numbers(rows: &DisplayedRows) -> Vec<u32> {
        let mut numbers: Vec<_> = rows
            .iter()
            .filter_map(|row| row.line_numbers.before.map(|number| number.get()))
            .collect();
        numbers.dedup();
        numbers
    }

    #[test]
    fn minus_on_a_file_name_hides_its_hunks_and_plus_shows_them_with_their_own_context() {
        let revisions = [commit_with_two_hunks()];
        let rows = rows_of_revisions(&revisions, /* width */ 110);
        let (hidden, viewport, folding) =
            folded(&revisions, &[(CursorOn::FileName, Action::Collapse, None)]);
        assert!(folding.is_file_hidden(0));
        assert!(displayed_numbers(&hidden).is_empty());
        // The cursor stays on the name.
        assert_eq!(viewport.cursor, file_name_row(&rows));
        // `+` on the name of a shown file resets the context of its hunks.
        let (shown, _, folding) = folded(
            &revisions,
            &[
                (CursorOn::Line(8), Action::Expand, None),
                (CursorOn::FileName, Action::Collapse, None),
                (CursorOn::FileName, Action::Expand, None),
            ],
        );
        assert!(!folding.is_file_hidden(0));
        assert_eq!(shown, rows);
    }

    #[test]
    fn double_click_on_a_file_name_toggles_its_hunks() {
        let revisions = [commit_with_two_hunks()];
        let rows = rows_of_revisions(&revisions, /* width */ 110);
        let double_click = (CursorOn::FileName, Action::ToggleFolding, None);
        let (_, _, folding) = folded(&revisions, &[double_click]);
        assert!(folding.is_file_hidden(0));
        let (shown, _, _) = folded(&revisions, &[double_click, double_click]);
        assert_eq!(shown, rows);
    }

    #[test]
    fn plus_on_a_hunk_displays_more_lines_on_the_side_closer_to_the_cursor() {
        let revisions = [commit_with_two_hunks()];
        let rows = rows_of_revisions(&revisions, /* width */ 110);
        // The line 8 is the second line of the first hunk (7 to 13).
        let (expanded, viewport, _) =
            folded(&revisions, &[(CursorOn::Line(8), Action::Expand, None)]);
        assert_eq!(
            displayed_numbers(&expanded)[..11],
            [3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]
        );
        // The cursor stays on its line, at the same screen position.
        assert_eq!(viewport.cursor, row_of_line(&expanded, 8));
        assert_eq!(viewport.cursor - viewport.top, row_of_line(&rows, 8));
        // The line 12 is closer to the bottom of the hunk.
        let (expanded, _, _) = folded(&revisions, &[(CursorOn::Line(12), Action::Expand, None)]);
        assert_eq!(row_of_line(&expanded, 17), row_of_line(&expanded, 13) + 4);
        // A count displays as many times more lines, up to the start of the file.
        let (_, _, folding) = folded(&revisions, &[(CursorOn::Line(8), Action::Expand, Some(2))]);
        assert_eq!(folding.extra_contexts(0, 2)[0].above, 6);
    }

    #[test]
    fn plus_merges_hunks_whose_lines_meet() {
        let revisions = [commit_with_two_hunks()];
        // 16 lines would go past the second hunk, 13 lines below the first.
        let (expanded, _, folding) =
            folded(&revisions, &[(CursorOn::Line(12), Action::Expand, Some(4))]);
        assert_eq!(folding.extra_contexts(0, 2)[0].below, 13);
        assert!(matches!(
            view::fold_target(&expanded, row_of_line(&expanded, 30)),
            Some(FoldTarget::Hunk { displayed_hunk_index: 0, .. })
        ));
    }

    #[test]
    fn minus_on_a_hunk_hides_the_extra_lines_from_its_edge_to_the_cursor() {
        let revisions = [commit_with_two_hunks()];
        // 8 lines below the first hunk: 14 to 21.
        let expand = (CursorOn::Line(12), Action::Expand, Some(2));
        // From the edge to the line 15: 7 lines.
        let (collapsed, viewport, folding) = folded(
            &revisions,
            &[expand, (CursorOn::Line(15), Action::Collapse, None)],
        );
        assert_eq!(folding.extra_contexts(0, 2)[0].below, 1);
        // The line of the cursor is hidden: it goes to the nearest line towards the changes.
        assert_eq!(viewport.cursor, row_of_line(&collapsed, 14));
        // From the edge to the line 20: 2 lines, fewer than `EXPAND_CONTEXT`.
        let (collapsed, viewport, folding) = folded(
            &revisions,
            &[expand, (CursorOn::Line(20), Action::Collapse, None)],
        );
        assert_eq!(folding.extra_contexts(0, 2)[0].below, 4);
        assert_eq!(viewport.cursor, row_of_line(&collapsed, 17));
    }

    #[test]
    fn double_click_on_the_first_or_last_row_of_a_hunk_displays_more_lines_there() {
        let revisions = [commit_with_two_hunks()];
        let rows = rows_of_revisions(&revisions, /* width */ 110);
        let double_click = |number| (CursorOn::Line(number), Action::ToggleFolding, None);
        let (_, _, folding) = folded(&revisions, &[double_click(7), double_click(13)]);
        assert_eq!(
            folding.extra_contexts(0, 2)[0],
            folding::ExtraContext { above: 4, below: 4 }
        );
        // Elsewhere, it hides lines.
        let (collapsed, _, _) = folded(
            &revisions,
            &[
                double_click(7),
                (CursorOn::Line(5), Action::ToggleFolding, None),
            ],
        );
        assert_eq!(collapsed, rows);
    }

    /// Two commits, the index and the working directory, then a todo entry.
    fn revisions_with_groups() -> Revisions {
        let commit = || Revision::Commit(fake::small());
        Revisions::from(vec![
            commit(),
            commit(),
            Revision::Index(Index {
                next_commit: NextCommit::RebaseContinue,
                subject: String::new(),
                body: String::new(),
                files: Vec::new(),
            }),
            Revision::WorkingDirectory(WorkingDirectory { files: Vec::new() }),
            Revision::TodoEntry(TodoEntry {
                action: "break".to_string(),
                summary: String::new(),
                body: String::new(),
            }),
        ])
    }

    /// The row of the rows that a test puts the cursor on.
    type CursorRow = fn(&DisplayedRows) -> usize;

    /// Apply each of `actions` to the rows of `revisions`, built on a screen `height` rows tall,
    /// after moving the cursor where it says, from the screen at startup. Return the rows, the
    /// viewport and the number of empty rows above the first row, as displayed after each action.
    fn folded_groups(
        revisions: &Revisions,
        height: usize,
        actions: &[(CursorRow, Action)],
    ) -> Vec<(DisplayedRows, Viewport, usize)> {
        let mut rows = WrappedRows::new(
            DisplayedRows::unbuilt(revisions.len()),
            fifty_fifty(/* width */ 110),
        );
        let mut viewport = Viewport::default();
        let mut pinned_screen_row = None;
        let mut lines_counts = vec![None; revisions.len()];
        with_loaded_inputs(revisions, |inputs| {
            let builder =
                RowsBuilder::new(inputs, /* syntax */ None, /* rows_job */ None);
            (0..revisions.len()).for_each(|revision_index| {
                rows.build_now(revision_index, &mut viewport, &builder)
                    .unwrap();
            });
            actions
                .iter()
                .map(|&(cursor_row, action)| {
                    let cursor = cursor_row(&rows.rows);
                    if cursor != viewport.cursor {
                        unpin_before(
                            Action::Down,
                            &mut pinned_screen_row,
                            &mut viewport,
                            rows.rows.len(),
                            height,
                        );
                        viewport.cursor = cursor;
                    }
                    fold(
                        action,
                        /* count */ None,
                        &mut rows,
                        /* rewrapped */ None,
                        &mut viewport,
                        &mut pinned_screen_row,
                        height,
                        &builder,
                        EXPAND_CONTEXT,
                        &mut lines_counts,
                    )
                    .unwrap();
                    let empty_rows_above_count =
                        viewport.fit_or_pin(pinned_screen_row, rows.rows.len(), height);
                    (rows.rows.clone(), viewport, empty_rows_above_count)
                })
                .collect()
        })
    }

    /// The first row: the line above the index while the unpushed commits are hidden.
    fn first_row(_: &DisplayedRows) -> usize {
        0
    }

    /// The last row: the line below the working directory while the todo entries are hidden.
    fn last_row(rows: &DisplayedRows) -> usize {
        rows.len() - 1
    }

    /// The indexes of the revisions displayed by `rows`.
    fn displayed_revisions(rows: &DisplayedRows) -> Vec<usize> {
        let mut revision_indexes: Vec<_> = rows.iter().map(|row| row.revision_index).collect();
        revision_indexes.dedup();
        revision_indexes
    }

    #[test]
    fn plus_on_the_line_above_the_index_shows_the_unpushed_commits_above_it() {
        let revisions = revisions_with_groups();
        let [(shown, viewport, _), (hidden, hidden_viewport, _)] = folded_groups(
            &revisions,
            HEIGHT,
            &[
                (first_row, Action::Expand),
                (|rows| rows.revision_start(2), Action::Collapse),
            ],
        )
        .try_into()
        .unwrap();
        assert_eq!(displayed_revisions(&shown), [0, 1, 2, 3]);
        // The cursor stays on the line, `scrolloff` rows from the top.
        assert_eq!(viewport.cursor, shown.revision_start(2));
        assert_eq!(viewport.cursor - viewport.top, viewport::scrolloff(HEIGHT));
        assert_eq!(displayed_revisions(&hidden), [2, 3]);
        assert_eq!(hidden_viewport, Viewport::default());
    }

    /// A screen taller than all the rows of [`revisions_with_groups()`].
    const TALL_HEIGHT: usize = 200;

    #[test]
    fn plus_on_the_line_above_a_short_index_leaves_empty_rows_after_the_last_row() {
        let revisions = revisions_with_groups();
        let [(shown, viewport, empty_rows_above_count)] =
            folded_groups(&revisions, TALL_HEIGHT, &[(first_row, Action::Expand)])
                .try_into()
                .unwrap();
        assert_eq!(viewport.cursor, shown.revision_start(2));
        assert_eq!(empty_rows_above_count, 0);
        assert_eq!(
            viewport.cursor - viewport.top,
            viewport::scrolloff(TALL_HEIGHT)
        );
    }

    #[test]
    fn plus_on_the_line_below_a_short_log_leaves_empty_rows_before_the_first_row() {
        let revisions = revisions_with_groups();
        let [(shown, viewport, empty_rows_above_count)] =
            folded_groups(&revisions, TALL_HEIGHT, &[(last_row, Action::Expand)])
                .try_into()
                .unwrap();
        assert_eq!(viewport.cursor, shown.revision_start(4));
        assert_eq!(viewport.top, 0);
        assert_eq!(
            TALL_HEIGHT - 1 - (empty_rows_above_count + viewport.cursor),
            viewport::scrolloff(TALL_HEIGHT)
        );
    }

    #[test]
    fn next_move_unpins_the_line_and_scrolls_the_empty_rows_away() {
        let mut viewport = Viewport { cursor: 8, top: 3 };
        let mut pinned_screen_row = Some(5);
        unpin_before(
            Action::Down,
            &mut pinned_screen_row,
            &mut viewport,
            /* len */ 10,
            /* height */ 20,
        );
        assert_eq!(pinned_screen_row, None);
        assert_eq!(viewport, Viewport { cursor: 8, top: 0 });
    }

    #[test]
    fn click_keeps_the_screen_of_a_pinned_line() {
        let mut viewport = Viewport { cursor: 8, top: 3 };
        let mut pinned_screen_row = Some(5);
        unpin_before(
            Action::SetCursor(6),
            &mut pinned_screen_row,
            &mut viewport,
            /* len */ 10,
            /* height */ 20,
        );
        assert_eq!(pinned_screen_row, Some(3));
        assert_eq!(viewport, Viewport { cursor: 8, top: 3 });
    }

    /// Three unpushed commits, only the last one loaded, then the index and the working
    /// directory.
    fn revisions_with_the_last_commit_loaded() -> Revisions {
        let [_, _, index, working_directory, _]: [Revision; 5] = revisions_with_groups()
            .into_vec()
            .unwrap()
            .try_into()
            .unwrap();
        let revisions = Revisions::unloaded(RevisionGroups::new(
            /* commits_count */ 3, /* uncommitted_count */ 2,
            /* todo_entries_count */ 0,
        ));
        revisions.set(2, Revision::Commit(fake::small()));
        revisions.set(3, index);
        revisions.set(4, working_directory);
        revisions
    }

    /// Apply `+` to the line above the index of `revisions`, built at startup, on a screen
    /// `height` rows tall. Return the result, and the rows and the viewport after it.
    fn plus_above_the_index(
        revisions: &Revisions,
        height: usize,
    ) -> (Result<(), NotBuilt>, DisplayedRows, Viewport) {
        let mut rows = WrappedRows::new(
            DisplayedRows::unbuilt(revisions.len()),
            fifty_fifty(/* width */ 110),
        );
        let mut viewport = Viewport::default();
        let mut lines_counts = vec![None; revisions.len()];
        with_loaded_inputs(revisions, |inputs| {
            let builder =
                RowsBuilder::new(inputs, /* syntax */ None, /* rows_job */ None);
            (0..revisions.len()).for_each(|revision_index| {
                rows.build_now(revision_index, &mut viewport, &builder)
                    .unwrap();
            });
            let result = fold(
                Action::Expand,
                /* count */ None,
                &mut rows,
                /* rewrapped */ None,
                &mut viewport,
                /* pinned_screen_row */ &mut None,
                height,
                &builder,
                EXPAND_CONTEXT,
                &mut lines_counts,
            );
            (result, rows.rows, viewport)
        })
    }

    #[test]
    fn plus_on_the_line_above_the_index_waits_only_for_the_commits_filling_the_screen() {
        let revisions = revisions_with_the_last_commit_loaded();
        let shown =
            ShownGroups::default().with(HideableGroup::UnpushedCommits, /* is_shown */ true);
        let last_commit_folding =
            folding::group_folding(2, revisions.groups(), shown, BTreeMap::new());
        let last_commit_lines_count =
            view::estimated_lines_count(&revisions[2], &last_commit_folding);
        // The lines of the last commit fill the screen.
        let (result, rows, viewport) = plus_above_the_index(&revisions, last_commit_lines_count);
        assert!(result.is_ok());
        assert_eq!(displayed_revisions(&rows), [2, 3, 4]);
        assert_eq!(viewport.cursor, rows.revision_start(3));
        // They don't.
        let (result, ..) = plus_above_the_index(&revisions, last_commit_lines_count + 1);
        assert!(matches!(result, Err(NotBuilt::NotLoaded(1))));
    }

    #[test]
    fn double_click_on_the_line_below_the_last_revision_toggles_the_todo_entries() {
        let revisions = revisions_with_groups();
        // Small enough for the rows not to fit on the screen.
        let height = 7;
        let [(shown, viewport, _), (hidden, hidden_viewport, _)] = folded_groups(
            &revisions,
            height,
            &[
                (last_row, Action::ToggleFolding),
                (|rows| rows.revision_start(4), Action::ToggleFolding),
            ],
        )
        .try_into()
        .unwrap();
        assert_eq!(displayed_revisions(&shown), [2, 3, 4]);
        // The cursor stays on the line, `scrolloff` rows from the bottom.
        assert_eq!(viewport.cursor, shown.revision_start(4));
        assert_eq!(
            viewport.top + height - 1 - viewport.cursor,
            viewport::scrolloff(height)
        );
        assert_eq!(displayed_revisions(&hidden), [2, 3]);
        assert_eq!(hidden_viewport.cursor, hidden.len() - 1);
        assert_eq!(
            hidden_viewport.cursor - hidden_viewport.top,
            viewport.cursor - viewport.top
        );
    }

    #[test]
    fn first_rows_are_those_of_the_first_revision_shown() {
        let revisions = revisions_with_groups();
        let mut rows = WrappedRows::new(
            DisplayedRows::unbuilt(revisions.len()),
            fifty_fifty(/* width */ 110),
        );
        with_loaded_inputs(&revisions, |inputs| {
            let builder =
                RowsBuilder::new(inputs, /* syntax */ None, /* rows_job */ None);
            rows.build_around(
                /* row_index */ 0,
                /* above_count */ 0,
                /* below_count */ HEIGHT,
                &mut Viewport::default(),
                &builder,
            )
            .unwrap();
        });
        assert_eq!(rows.rows[0].revision_index, 2);
    }

    #[test]
    fn revision_movements_skip_the_hidden_revisions() {
        let revisions = revisions_with_groups();
        let mut rows = WrappedRows::new(
            DisplayedRows::unbuilt(revisions.len()),
            fifty_fifty(/* width */ 110),
        );
        let mut viewport = Viewport::default();
        with_loaded_inputs(&revisions, |inputs| {
            let builder =
                RowsBuilder::new(inputs, /* syntax */ None, /* rows_job */ None);
            rows.navigate(Action::Last, None, &mut viewport, HEIGHT, &builder)
                .unwrap();
            rows.navigate(
                Action::NextRevision,
                Some(5),
                &mut viewport,
                HEIGHT,
                &builder,
            )
            .unwrap();
            assert_eq!(rows.rows[viewport.cursor].revision_index, 3);
            rows.navigate(
                Action::PreviousRevision,
                Some(5),
                &mut viewport,
                HEIGHT,
                &builder,
            )
            .unwrap();
            assert_eq!(viewport.cursor, view::header_row(&rows.rows, 2).unwrap());
        });
    }
}
