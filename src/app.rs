//! Terminal handling and event loop.

use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::convert::Infallible;
use std::io;
use std::iter;
use std::iter::Peekable;
use std::ops::Range;
use std::panic;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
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
use ratatui::crossterm::event::DisableMouseCapture;
use ratatui::crossterm::event::EnableMouseCapture;
use ratatui::crossterm::event::Event;
use ratatui::crossterm::event::KeyCode;
use ratatui::crossterm::event::KeyEvent;
use ratatui::crossterm::event::KeyModifiers;
use ratatui::crossterm::event::MouseButton;
use ratatui::crossterm::event::MouseEvent;
use ratatui::crossterm::event::MouseEventKind;
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal;
use ratatui::crossterm::terminal::EnterAlternateScreen;
use reedi_crossterm_compat::PointerShape;
use reedi_crossterm_compat::SetPointerShape;
use reedi_highlight::syntax::Language;
use reediif::model::FileDiff;

use crate::config::UnknownSetting;
use crate::date::DateDisplay;
use crate::log;
use crate::log::RevisionStream;
use crate::model::Revision;
use crate::settings::Settings;
use crate::state;
use crate::state::State;
use crate::state::Warning;
use crate::syntax;
use crate::syntax::BuildEvent;
use crate::syntax::Highlighting;
use crate::syntax::ParsedFile;
use crate::syntax::RevisionsColors;
use crate::syntax::RevisionsParses;
use crate::syntax::SyntaxSettings;
use crate::theme::Theme;
use crate::view;
use crate::view::Anchor;
use crate::view::Content;
use crate::view::ErrorModal;
use crate::view::Mode;
use crate::view::PairsCache;
use crate::view::Row;
use crate::view::RowsError;
use crate::view::SplitRatio;
use crate::view::StickyFileNameCache;
use crate::viewport::Viewport;
use crate::wrap::TooNarrow;

/// How long to wait for a terminal event before checking whether the rows being rewrapped are
/// built.
const REWRAP_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// How often the syntax colors computed and the grammars built in the background are checked.
const BACKGROUND_POLL_INTERVAL: Duration = Duration::from_millis(100);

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
    NextFile,
    /// `F`.
    PreviousFile,
    /// A left click on the row of this index.
    SetCursor(usize),
    /// A digit of the number repeating the next command.
    Digit(u8),
    Quit,
    Suspend,
    /// `ctrl+l`.
    ClearScreen,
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
    rows: &[Row],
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
        Action::First => viewport.jump(repeat_count.saturating_sub(1), len, height),
        Action::Last => {
            let row_index = count.map_or(len.saturating_sub(1), |row_number| {
                row_number.saturating_sub(1)
            });
            viewport.jump(row_index, len, height);
        }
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
        Action::NextFile => viewport.jump_and_scroll_to_top_margin(
            view::next_file(rows, viewport.cursor, repeat_count),
            len,
            height,
        ),
        Action::PreviousFile => viewport.jump_and_scroll_to_top_margin(
            view::previous_file(rows, viewport.cursor, repeat_count),
            len,
            height,
        ),
        Action::SetCursor(row_index) => viewport.cursor = row_index,
        Action::Digit(_) | Action::Quit | Action::Suspend | Action::ClearScreen => {}
    }
}

/// How fast `reedi` displays and refreshes the screen.
#[derive(Debug, Default, PartialEq)]
pub struct Timing {
    /// From the start of `reedi` until the first frame displaying rows is drawn.
    pub first_full_screen: Option<Duration>,
    /// From the start of `reedi` until the first frame fully displaying its rows (wrapped, with the
    /// syntax colors of the files whose grammar is built at startup) is drawn.
    pub first_complete_screen: Option<Duration>,
    /// From the start of `reedi` until the displayed files of all the revisions whose grammar is
    /// built at startup are parsed.
    pub whole_content_parsed: Option<Duration>,
    /// From reading each key until the next frame is drawn.
    pub refreshes: Vec<Duration>,
}

impl Timing {
    /// The durations in milliseconds, as JSON: `{"first_full_screen_ms": …,
    /// "first_complete_screen_ms": …, "whole_content_parsed_ms": …, "refresh_ms": […]}` (`null`
    /// for what doesn't happen).
    pub fn to_json(&self) -> String {
        let milliseconds = |duration: &Duration| format!("{:.3}", duration.as_secs_f64() * 1000.0);
        let first_full_screen = self
            .first_full_screen
            .as_ref()
            .map_or("null".to_string(), milliseconds);
        let first_complete_screen = self
            .first_complete_screen
            .as_ref()
            .map_or("null".to_string(), milliseconds);
        let whole_content_parsed = self
            .whole_content_parsed
            .as_ref()
            .map_or("null".to_string(), milliseconds);
        let refreshes = self
            .refreshes
            .iter()
            .map(milliseconds)
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "{{\"first_full_screen_ms\": {first_full_screen}, \
             \"first_complete_screen_ms\": {first_complete_screen}, \
             \"whole_content_parsed_ms\": {whole_content_parsed}, \"refresh_ms\": [{refreshes}]}}\n"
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
/// over them, if any, until a key is pressed or the mouse is clicked. The `sent_keys` are pressed
/// before the keys of the terminal. The frames are drawn as `drawing` says.
///
/// The first screen is drawn as soon as the revisions received fill it, and stays displayed until
/// the rows of all the revisions are built; quitting can be pressed from then on, and the other
/// keys once all the revisions are received.
///
/// Like `less`, the alternate screen is used, and the screen is redrawn when its size changes.
/// The rows are rewrapped in the background, the previous ones being displayed meanwhile. The
/// files are parsed in the background, and the syntax colors of a revision are computed when it is
/// displayed. The mouse events are captured while running.
///
/// When quitting, the terminal is restored, then `quit` is called with how fast the screen was
/// displayed since `start`, and refreshed, without waiting for the work in the background. Fails
/// if a revision can't be loaded, if a text area outside of the hunks is too narrow to display a
/// grapheme cluster of its line, or if the terminal can't be set up.
pub fn run(
    stream: RevisionStream,
    settings: &Settings,
    unknown_settings: Option<(PathBuf, Vec<UnknownSetting>)>,
    mut sent_keys: SentKeys,
    drawing: Drawing,
    start: Instant,
    quit: impl FnOnce(Timing) -> Infallible,
) -> io::Result<Infallible> {
    let mut timing = Timing::default();
    // When the first key whose refresh is not drawn yet was read.
    let mut key_read = None;
    let mut error_modal = unknown_settings
        .map(|(path, unknown_settings)| ErrorModal::UnknownSettings { path, unknown_settings });
    let mut size = None;
    let mut mouse = Mouse::default();
    let mut displayed_pointer_shape = PointerShape::Default;
    let mut viewport = Viewport::default();
    let mut sticky_file_name_cache = StickyFileNameCache::default();
    let mut count = Count::default();
    // The events of the terminal read while the revisions were received.
    let mut pending_events = VecDeque::new();
    let panic_hook = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        let _ = release_mouse();
        panic_hook(info);
    }));
    let quit = |timing: Timing| {
        let _ = release_mouse();
        ratatui::restore();
        quit(timing)
    };
    with_terminal(|terminal| {
        let received = receive_revisions(
            terminal,
            stream,
            mouse.displayed_ratio(),
            error_modal.as_ref(),
            settings,
            &mut sent_keys,
            &mut pending_events,
        )?;
        let (revisions, pairs_cache, received_rows) = match received {
            Received::All { revisions, pairs_cache, rows } => (revisions, pairs_cache, rows),
            Received::Quit { first_full_screen } => {
                timing.first_full_screen = first_full_screen.map(|drawn| drawn - start);
                return Ok(quit(timing));
            }
        };
        let revisions = &revisions;
        let min_half_width = view::min_half_width(revisions);
        // The widths the displayed rows are wrapped for, if any.
        let (mut rows, mut rows_widths, mut rows_display_all_revisions) = match received_rows {
            Some(received) => {
                timing.first_full_screen = received.drawn.map(|drawn| drawn - start);
                let rows_display_all_revisions = received.revisions_count == revisions.len();
                (
                    received.rows,
                    Some(received.widths),
                    rows_display_all_revisions,
                )
            }
            None => (Vec::new(), None, false),
        };
        let wrapped_widths = if rows_display_all_revisions {
            rows_widths
        } else {
            None
        };
        let parses = settings
            .syntax
            .as_ref()
            .map(|_| RevisionsParses::new(revisions.len()));
        let colors = settings
            .syntax
            .as_ref()
            .map(|_| RevisionsColors::new(revisions.len()));
        // Whether the displayed rows of each revision have its syntax colors.
        let mut colored_rows = vec![false; revisions.len()];
        let mut state = state::read();
        // The warnings waiting for the displayed modal to be closed.
        let mut pending_modals = VecDeque::new();
        thread::scope(|scope| {
            let mut rewrapper = Rewrapper::new(
                scope,
                revisions,
                &pairs_cache,
                wrapped_widths,
                &settings.theme,
                colors.as_ref(),
                &settings.dates,
            );
            let mut colorizer = match (&settings.syntax, &parses, &colors) {
                (Some(syntax), Some(parses), Some(colors)) => {
                    Colorizer::start(scope, revisions, syntax, parses, colors, &state)
                }
                _ => None,
            };
            loop {
                if let Some(colorizer) = &mut colorizer {
                    let was_parsing = colorizer.is_parsing();
                    let (uncolored, warnings) = colorizer.poll(&mut state);
                    for revision_index in uncolored {
                        colored_rows[revision_index] = false;
                    }
                    if was_parsing
                        && colorizer.whole_content_parsed
                        && timing.whole_content_parsed.is_none()
                    {
                        timing.whole_content_parsed = Some(start.elapsed());
                    }
                    pending_modals.extend(warnings);
                }
                if error_modal.is_none() {
                    error_modal = pending_modals.pop_front();
                }
                let screen = terminal.size()?;
                let height = usize::from(screen.height.saturating_sub(view::STATUS_BAR_HEIGHT));
                let widths = Widths {
                    width: screen.width,
                    left_width: mouse
                        .displayed_ratio()
                        .left_width(screen.width, min_half_width),
                };
                let new_rows = rewrapper.poll_rows_for(widths).map_err(io::Error::other)?;
                let rows_replaced = new_rows.is_some();
                if let Some(new_rows) = new_rows {
                    replace_rows(&mut rows, new_rows, &mut viewport, mouse.drag_anchor);
                    rows_widths = Some(widths);
                    rows_display_all_revisions = true;
                    colored_rows.fill(false);
                }
                if !rewrapper.is_running() {
                    mouse.forget_released_drag();
                }
                if rows_replaced || size != Some(screen) {
                    viewport.resize(rows.len(), height);
                    size = Some(screen);
                }
                // The rows displayed on the screen get the syntax colors of their revisions.
                viewport.fit(rows.len(), height);
                let displayed_revision_indexes =
                    displayed_revision_indexes(&rows, viewport, height);
                if let Some(colorizer) = &colorizer
                    && rows_widths == Some(widths)
                {
                    for revision_index in displayed_revision_indexes.clone() {
                        if colorizer.color(revision_index) {
                            colored_rows[revision_index] = false;
                        }
                        if !colored_rows[revision_index] && colorizer.is_colored(revision_index) {
                            view::rewrap_revision(
                                &mut rows,
                                revisions,
                                revision_index,
                                &pairs_cache,
                                widths.width,
                                widths.left_width,
                                &settings.theme,
                                colors.as_ref(),
                                &settings.dates,
                            )
                            .map_err(io::Error::other)?;
                            colored_rows[revision_index] = true;
                            viewport.resize(rows.len(), height);
                        }
                    }
                }
                let parsing = if rows_display_all_revisions
                    && !rewrapper.is_running()
                    && colorizer
                        .as_ref()
                        .is_none_or(|colorizer| colorizer.whole_content_parsed)
                {
                    Parsing::Done
                } else {
                    Parsing::InProgress
                };
                // A frame replaced by the one of the next event before being seen is not drawn.
                if drawing == Drawing::EveryKey
                    || !event_waiting(&mut sent_keys, parsing, &pending_events)?
                {
                    terminal.draw(|frame| {
                        view::draw(
                            frame,
                            revisions,
                            &rows,
                            &mut viewport,
                            widths.left_width,
                            Mode::Review,
                            count.pending(),
                            error_modal.as_ref(),
                            &settings.theme,
                            &mut sticky_file_name_cache,
                        )
                    })?;
                    let drawn = Instant::now();
                    if timing.first_full_screen.is_none() && !rows.is_empty() {
                        timing.first_full_screen = Some(drawn - start);
                    }
                    if timing.first_complete_screen.is_none()
                        && !rows.is_empty()
                        && colorizer.as_ref().is_none_or(|colorizer| {
                            rows_widths == Some(widths)
                                && displayed_revision_indexes.clone().all(|revision_index| {
                                    colorizer.is_colored(revision_index)
                                        && colored_rows[revision_index]
                                })
                        })
                    {
                        timing.first_complete_screen = Some(drawn - start);
                    }
                    if let Some(read) = key_read.take() {
                        timing.refreshes.push(drawn - read);
                    }
                }
                let poll_interval = if rewrapper.is_running()
                    || colorizer.as_ref().is_some_and(Colorizer::is_parsing)
                {
                    Some(REWRAP_POLL_INTERVAL)
                } else if colorizer.as_ref().is_some_and(Colorizer::is_running) {
                    Some(BACKGROUND_POLL_INTERVAL)
                } else {
                    None
                };
                let Some(event) =
                    next_event(&mut sent_keys, parsing, &mut pending_events, poll_interval)?
                else {
                    continue;
                };
                if let Event::Key(_) = event {
                    key_read.get_or_insert_with(Instant::now);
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
                if let Event::Mouse(mouse_event) = event {
                    if let Some(action) = mouse.apply(&mouse_event, &rows, viewport, widths, height)
                    {
                        navigate(action, None, &mut viewport, &rows, height);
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
                    Some((Action::ClearScreen, _)) => terminal.clear()?,
                    Some((action, count)) => navigate(action, count, &mut viewport, &rows, height),
                    None => {}
                }
            }
        })
    })
}

/// The indexes of the revisions whose rows are displayed on a screen `height` rows tall (without
/// the status bar), from the row `viewport.top` of `rows`.
fn displayed_revision_indexes(rows: &[Row], viewport: Viewport, height: usize) -> Range<usize> {
    let displayed = rows
        .get(viewport.top..rows.len().min(viewport.top + height))
        .unwrap_or_default();
    match (displayed.first(), displayed.last()) {
        (Some(first), Some(last)) => first.revision_index..last.revision_index + 1,
        _ => 0..0,
    }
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
    let result = execute!(io::stdout(), EnableMouseCapture).and_then(|()| f(&mut terminal));
    let released = release_mouse();
    ratatui::restore();
    result.and_then(|value| released.map(|()| value))
}

/// The keys replayed by `--send-keys`, pressed once the first screen is drawn, then those of
/// `--send-keys-after-parse`.
#[derive(Debug)]
pub struct SentKeys {
    immediate: Peekable<vec::IntoIter<KeyEvent>>,
    after_parse: Peekable<vec::IntoIter<KeyEvent>>,
}

impl SentKeys {
    /// The keys `immediate` (`--send-keys`), then `after_parse` (`--send-keys-after-parse`).
    pub fn new(immediate: Vec<KeyEvent>, after_parse: Vec<KeyEvent>) -> Self {
        Self {
            immediate: immediate.into_iter().peekable(),
            after_parse: after_parse.into_iter().peekable(),
        }
    }

    /// The next key to press, if one can be pressed while the content is in the `parsing` state.
    fn peek(&mut self, parsing: Parsing) -> Option<&KeyEvent> {
        if self.immediate.peek().is_some() {
            return self.immediate.peek();
        }
        match parsing {
            Parsing::Done => self.after_parse.peek(),
            Parsing::InProgress => None,
        }
    }

    /// Press the next key, if one can be pressed while the content is in the `parsing` state.
    fn next(&mut self, parsing: Parsing) -> Option<KeyEvent> {
        self.peek(parsing).copied()?;
        self.immediate.next().or_else(|| self.after_parse.next())
    }

    /// Whether keys remain to be pressed.
    fn remain(&mut self) -> bool {
        self.immediate.peek().is_some() || self.after_parse.peek().is_some()
    }
}

/// Whether the keys of `--send-keys-after-parse` can be pressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Parsing {
    /// The whole content is parsed, and the rows of all the revisions are built.
    Done,
    InProgress,
}

/// Whether [`next_event()`] would return an event without waiting.
fn event_waiting(
    sent_keys: &mut SentKeys,
    parsing: Parsing,
    pending_events: &VecDeque<Event>,
) -> io::Result<bool> {
    if sent_keys.peek(parsing).is_some() {
        Ok(true)
    } else if sent_keys.remain() {
        Ok(false)
    } else if !pending_events.is_empty() {
        Ok(true)
    } else {
        event::poll(Duration::ZERO)
    }
}

/// The next of `sent_keys` that can be pressed while the content is in the `parsing` state,
/// otherwise the next of `pending_events` (read from the terminal while the revisions were
/// received), otherwise the next event of the terminal. Return `None` if there is none after
/// `poll_interval`, if any, so that what is done in the background is displayed as soon as it is
/// done.
fn next_event(
    sent_keys: &mut SentKeys,
    parsing: Parsing,
    pending_events: &mut VecDeque<Event>,
    poll_interval: Option<Duration>,
) -> io::Result<Option<Event>> {
    if let Some(key) = sent_keys.next(parsing) {
        return Ok(Some(Event::Key(key)));
    }
    // The terminal is not read, so that its keys are pressed after the sent ones.
    if sent_keys.remain() {
        thread::sleep(REWRAP_POLL_INTERVAL);
        return Ok(None);
    }
    if let Some(event) = pending_events.pop_front() {
        return Ok(Some(event));
    }
    match poll_interval {
        Some(interval) if !event::poll(interval)? => Ok(None),
        _ => event::read().map(Some),
    }
}

/// Whether quitting is pressed, by the next of `sent_keys` that can be pressed while the revisions
/// are received, otherwise by an event of the terminal. The other events of the terminal are
/// pushed to `pending_events`.
fn quit_pressed(
    sent_keys: &mut SentKeys,
    pending_events: &mut VecDeque<Event>,
) -> io::Result<bool> {
    if let Some(&key) = sent_keys.peek(Parsing::InProgress) {
        let quit = action(&Event::Key(key)) == Some(Action::Quit);
        if quit {
            sent_keys.next(Parsing::InProgress);
        }
        return Ok(quit);
    }
    // The terminal is not read, so that its keys are pressed after the sent ones.
    if sent_keys.remain() {
        return Ok(false);
    }
    while event::poll(Duration::ZERO)? {
        let event = event::read()?;
        if action(&event) == Some(Action::Quit) {
            return Ok(true);
        }
        pending_events.push_back(event);
    }
    Ok(false)
}

/// Stop receiving the mouse events, and give the mouse pointer its default shape back.
fn release_mouse() -> io::Result<()> {
    execute!(
        io::stdout(),
        DisableMouseCapture,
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

/// The rows built while receiving the revisions.
struct ReceivedRows {
    rows: Vec<Row>,
    widths: Widths,
    /// Number of revisions displayed by `rows`, the first ones.
    revisions_count: usize,
    /// When the first screen displaying `rows` was drawn, if it was.
    drawn: Option<Instant>,
}

/// What [`receive_revisions()`] ends with.
enum Received {
    /// All the revisions, with the pairs computed to draw the first screen, and the last rows built
    /// (those of the first screen if it was drawn).
    All {
        revisions: Vec<Revision>,
        pairs_cache: PairsCache,
        rows: Option<ReceivedRows>,
    },
    /// Quitting is pressed once the first screen, drawn when it was, is drawn.
    Quit { first_full_screen: Option<Instant> },
}

/// The revisions of `stream`, received while drawing the first screen, with the `ratio` of the
/// split rows and `error_modal` over them, as soon as the rows of the revisions received fill it.
/// Once it is drawn, quitting is pressed by the next of `sent_keys` or the terminal, whose other
/// events are pushed to `pending_events`.
fn receive_revisions(
    terminal: &mut DefaultTerminal,
    stream: RevisionStream,
    ratio: SplitRatio,
    error_modal: Option<&ErrorModal>,
    settings: &Settings,
    sent_keys: &mut SentKeys,
    pending_events: &mut VecDeque<Event>,
) -> io::Result<Received> {
    let mut revisions = Vec::with_capacity(stream.len());
    let mut pairs_cache = PairsCache::default();
    let mut received_rows: Option<ReceivedRows> = None;
    for revision in stream {
        let revision = revision.map_err(io::Error::other)?;
        pairs_cache.push(&revision);
        revisions.push(revision);
        if let Some(drawn) = received_rows.as_ref().and_then(|received| received.drawn) {
            if quit_pressed(sent_keys, pending_events)? {
                return Ok(Received::Quit { first_full_screen: Some(drawn) });
            }
            continue;
        }
        let screen = terminal.size()?;
        let height = usize::from(screen.height.saturating_sub(view::STATUS_BAR_HEIGHT));
        let left_width = ratio.left_width(screen.width, view::min_half_width(&revisions));
        let not_cancelled = AtomicBool::new(false);
        // A text area too narrow is reported by the wrap of all the revisions.
        let Ok(rows) = view::rows(
            &revisions,
            &pairs_cache,
            screen.width,
            left_width,
            &settings.theme,
            // The colors are computed once all the revisions are loaded.
            /* colors */
            None,
            &settings.dates,
            &not_cancelled,
        ) else {
            continue;
        };
        let fills_screen = rows.len() >= height;
        let received = received_rows.insert(ReceivedRows {
            rows,
            widths: Widths { width: screen.width, left_width },
            revisions_count: revisions.len(),
            drawn: None,
        });
        if !fills_screen {
            continue;
        }
        let mut viewport = Viewport::default();
        viewport.resize(received.rows.len(), height);
        terminal.draw(|frame| {
            view::draw(
                frame,
                &revisions,
                &received.rows,
                &mut viewport,
                left_width,
                Mode::Review,
                /* pending_count */ None,
                error_modal,
                &settings.theme,
                &mut StickyFileNameCache::default(),
            )
        })?;
        received.drawn = Some(Instant::now());
    }
    Ok(Received::All {
        revisions,
        pairs_cache,
        rows: received_rows,
    })
}

/// The displayed files of the revisions being parsed in the background. Dropping it cancels it.
struct ParseJob {
    cancellation: Arc<AtomicBool>,
    /// Receives the index of each revision whose files are parsed.
    parsed: Receiver<usize>,
}

impl ParseJob {
    /// Start parsing, in threads of `scope`, the displayed files of each of `revisions` with
    /// `highlighting`, in the order they are displayed, setting them in `parses` (made for
    /// `revisions`).
    fn spawn<'scope, 'env>(
        scope: &'scope Scope<'scope, 'env>,
        revisions: &'env [Revision],
        highlighting: Arc<Highlighting>,
        parses: &'env RevisionsParses,
    ) -> Self {
        let cancellation = Arc::new(AtomicBool::new(false));
        let (sender, parsed) = mpsc::channel();
        let thread_cancellation = Arc::clone(&cancellation);
        scope.spawn(move || {
            // Each language is compiled before the first file that needs it, as a task of its
            // own: the files of the same language don't wait for the first one, and the languages
            // are compiled in parallel.
            let mut compiled = BTreeSet::new();
            let tasks: Vec<_> = revisions
                .iter()
                .enumerate()
                .flat_map(|(revision_index, revision)| {
                    let files = view::displayed_files(revision);
                    let languages: BTreeSet<_> = files
                        .iter()
                        .flat_map(|file| highlighting.languages(file))
                        .filter(|language| compiled.insert(*language))
                        .collect();
                    languages
                        .into_iter()
                        .map(ParseTask::Compile)
                        .chain(files.iter().enumerate().map(move |(file_index, file)| {
                            ParseTask::File { revision_index, file_index, file }
                        }))
                        .collect::<Vec<_>>()
                })
                .collect();
            let revisions_parses: Vec<_> = revisions
                .iter()
                .map(|revision| {
                    Mutex::new(RevisionParses::new(view::displayed_files(revision).len()))
                })
                .collect();
            // The revisions without displayed files are parsed at once.
            for (revision_index, revision_parses) in revisions_parses.iter().enumerate() {
                let mut revision_parses = revision_parses
                    .lock()
                    .expect("no thread panics while holding the lock");
                if let Some(files) = revision_parses.take_files() {
                    parses.set(revision_index, files);
                    let _ = sender.send(revision_index);
                }
            }
            let next_task_index = AtomicUsize::new(0);
            let run_next_tasks = || {
                while let Some(task) = tasks.get(next_task_index.fetch_add(1, Ordering::Relaxed)) {
                    if thread_cancellation.load(Ordering::Relaxed) {
                        return;
                    }
                    let (revision_index, file_index, file) = match *task {
                        ParseTask::Compile(language) => {
                            highlighting.compile(language);
                            continue;
                        }
                        ParseTask::File { revision_index, file_index, file } => {
                            (revision_index, file_index, file)
                        }
                    };
                    let parsed_file = highlighting.parse(file);
                    let mut revision_parses = revisions_parses[revision_index]
                        .lock()
                        .expect("no thread panics while holding the lock");
                    revision_parses.files[file_index] = Some(parsed_file);
                    if let Some(files) = revision_parses.take_files() {
                        parses.set(revision_index, files);
                        // The job may have been dropped.
                        let _ = sender.send(revision_index);
                    }
                }
            };
            let threads_count = log::threads_count().min(tasks.len()).max(1);
            thread::scope(|scope| {
                for _ in 0..threads_count {
                    scope.spawn(run_next_tasks);
                }
            });
        });
        Self { cancellation, parsed }
    }
}

/// A task of the threads parsing the files.
enum ParseTask<'a> {
    /// Compile the highlights of a language.
    Compile(Language),
    /// Parse the displayed file `file_index` of the revision `revision_index`.
    File {
        revision_index: usize,
        file_index: usize,
        file: &'a FileDiff,
    },
}

/// The displayed files of a revision, being parsed.
struct RevisionParses {
    /// Each file, once parsed.
    files: Vec<Option<ParsedFile>>,
}

impl RevisionParses {
    /// No file parsed yet among `files_count` files.
    fn new(files_count: usize) -> Self {
        Self {
            files: iter::repeat_with(|| None).take(files_count).collect(),
        }
    }

    /// Take all the parsed files, if they are all parsed.
    fn take_files(&mut self) -> Option<Arc<[ParsedFile]>> {
        if self.files.iter().all(Option::is_some) {
            Some(self.files.drain(..).flatten().collect())
        } else {
            None
        }
    }
}

impl Drop for ParseJob {
    fn drop(&mut self) {
        self.cancellation.store(true, Ordering::Relaxed);
    }
}

/// Parses the displayed files of the revisions in the background, again each time grammars are
/// built in the background (with `build-grammars`), and computes the syntax colors of a revision
/// once it is displayed.
struct Colorizer<'scope, 'env> {
    scope: &'scope Scope<'scope, 'env>,
    revisions: &'env [Revision],
    settings: &'env SyntaxSettings,
    parses: &'env RevisionsParses,
    colors: &'env RevisionsColors,
    highlighting: Arc<Highlighting>,
    job: Option<ParseJob>,
    /// The events of the grammars built in the background, until they are all processed.
    builds: Option<Receiver<BuildEvent>>,
    /// The error of the compiler, if it cannot be run.
    missing_compiler: Option<String>,
    /// The grammars that cannot be fetched or built, with their error.
    failures: Vec<(String, String)>,
    /// Whether the files whose grammar is built at startup are parsed: a parse job has finished.
    whole_content_parsed: bool,
}

impl<'scope, 'env> Colorizer<'scope, 'env> {
    /// Start parsing, in threads of `scope`, the displayed files of `revisions` with `settings`,
    /// setting them in `parses`, and building their missing grammars in the background (but those
    /// that failed with this version according to `state`), if `settings` say so. The colors are
    /// set in `colors`. `None` if the languages cannot be read.
    fn start(
        scope: &'scope Scope<'scope, 'env>,
        revisions: &'env [Revision],
        settings: &'env SyntaxSettings,
        parses: &'env RevisionsParses,
        colors: &'env RevisionsColors,
        state: &State,
    ) -> Option<Self> {
        let highlighting = Arc::new(Highlighting::new(
            settings.runtime.clone(),
            settings.theme.clone(),
        )?);
        let builds = if settings.build_grammars {
            let missing_grammars: BTreeSet<_> = highlighting
                .missing_grammars(revisions.iter().flat_map(view::displayed_files))
                .into_iter()
                .filter(|grammar| !state.has_failed(grammar))
                .collect();
            if missing_grammars.is_empty() {
                None
            } else {
                Some(syntax::build_in_background(
                    settings.runtime.clone(),
                    missing_grammars,
                ))
            }
        } else {
            None
        };
        Some(Self {
            scope,
            revisions,
            settings,
            parses,
            colors,
            job: Some(ParseJob::spawn(
                scope,
                revisions,
                Arc::clone(&highlighting),
                parses,
            )),
            highlighting,
            builds,
            missing_compiler: None,
            failures: Vec::new(),
            whole_content_parsed: false,
        })
    }

    /// Whether files are being parsed.
    fn is_parsing(&self) -> bool {
        self.job.is_some()
    }

    /// Whether files are being parsed, or grammars built.
    fn is_running(&self) -> bool {
        self.job.is_some() || self.builds.is_some()
    }

    /// Compute the syntax colors of the revision `revision_index`, unless they are computed or its
    /// files are not parsed yet. Return whether they are computed now.
    fn color(&self, revision_index: usize) -> bool {
        if self.colors.get(revision_index).is_some() {
            return false;
        }
        let Some(parsed_files) = self.parses.get(revision_index) else {
            return false;
        };
        let files = view::displayed_files(&self.revisions[revision_index]);
        let files_colors: Arc<[_]> = files
            .iter()
            .zip(parsed_files.iter())
            .map(|(file, parsed_file)| self.highlighting.hunk_colors(file, parsed_file))
            .collect();
        self.colors.set(revision_index, files_colors);
        true
    }

    /// Whether the syntax colors of the revision `revision_index` are computed.
    fn is_colored(&self, revision_index: usize) -> bool {
        self.colors.get(revision_index).is_some()
    }

    /// The revisions whose syntax colors are dropped since the previous poll, because their files
    /// are parsed again, and the warnings to display. Once all the grammars are built, the
    /// failures are remembered in `state` (and its file), and warned about, like a missing
    /// compiler, unless the warning is silenced in `state`.
    ///
    /// The files are parsed again when grammars are built.
    fn poll(&mut self, state: &mut State) -> (Vec<usize>, Vec<ErrorModal>) {
        let mut uncolored = Vec::new();
        if let Some(job) = &self.job {
            let messages = drain(&job.parsed);
            for revision_index in messages.messages {
                if self.colors.remove(revision_index) {
                    uncolored.push(revision_index);
                }
            }
            if messages.disconnected {
                self.job = None;
                self.whole_content_parsed = true;
            }
        }
        let Some(builds) = &self.builds else {
            return (uncolored, Vec::new());
        };
        let events = drain(builds);
        let mut built = false;
        let mut finished = events.disconnected;
        for event in events.messages {
            match event {
                BuildEvent::Built => built = true,
                BuildEvent::MissingCompiler(error) => self.missing_compiler = Some(error),
                BuildEvent::Failed { grammar_id, error } => self.failures.push((grammar_id, error)),
                BuildEvent::Finished => finished = true,
            }
        }
        if built
            && let Some(highlighting) =
                Highlighting::new(self.settings.runtime.clone(), self.settings.theme.clone())
        {
            self.highlighting = Arc::new(highlighting);
            // Replaces (and cancels) the running job.
            self.job = Some(ParseJob::spawn(
                self.scope,
                self.revisions,
                Arc::clone(&self.highlighting),
                self.parses,
            ));
        }
        if !finished {
            return (uncolored, Vec::new());
        }
        self.builds = None;
        let mut warnings = Vec::new();
        if let Some(error) = self.missing_compiler.take()
            && !state.is_silenced(Warning::MissingCompiler)
        {
            warnings.push(ErrorModal::MissingCompiler { error });
        }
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
        (uncolored, warnings)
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

/// Rows being built in the background. Dropping it cancels it.
struct RewrapJob {
    widths: Widths,
    cancellation: Arc<AtomicBool>,
    result: Receiver<Result<Vec<Row>, RowsError>>,
}

impl RewrapJob {
    /// Start building, in a thread of `scope`, the rows displaying `revisions` for `widths`.
    fn spawn<'scope, 'env>(
        scope: &'scope Scope<'scope, 'env>,
        revisions: &'env [Revision],
        pairs_cache: &'env PairsCache,
        widths: Widths,
        theme: &'env Theme,
        colors: Option<&'env RevisionsColors>,
        dates: &'env DateDisplay,
    ) -> Self {
        let cancellation = Arc::new(AtomicBool::new(false));
        let (sender, result) = mpsc::channel();
        let thread_cancellation = Arc::clone(&cancellation);
        scope.spawn(move || {
            let rows = view::rows(
                revisions,
                pairs_cache,
                widths.width,
                widths.left_width,
                theme,
                colors,
                dates,
                &thread_cancellation,
            );
            // The job may have been dropped.
            let _ = sender.send(rows);
        });
        Self { widths, cancellation, result }
    }
}

impl Drop for RewrapJob {
    fn drop(&mut self) {
        self.cancellation.store(true, Ordering::Relaxed);
    }
}

/// Rewraps the rows in the background when the widths they are displayed with change.
struct Rewrapper<'scope, 'env> {
    scope: &'scope Scope<'scope, 'env>,
    revisions: &'env [Revision],
    /// The pairs of the hunks of `revisions`, kept from one rewrap to the next.
    pairs_cache: &'env PairsCache,
    theme: &'env Theme,
    colors: Option<&'env RevisionsColors>,
    dates: &'env DateDisplay,
    /// The widths the displayed rows are wrapped for, if any.
    wrapped_widths: Option<Widths>,
    job: Option<RewrapJob>,
}

impl<'scope, 'env> Rewrapper<'scope, 'env> {
    /// A rewrapper of the rows displaying `revisions`, in the threads of `scope`, with the pairs of
    /// `pairs_cache` (made for `revisions`), and the syntax colors of `colors`, the displayed rows
    /// being wrapped for `wrapped_widths`, if any.
    fn new(
        scope: &'scope Scope<'scope, 'env>,
        revisions: &'env [Revision],
        pairs_cache: &'env PairsCache,
        wrapped_widths: Option<Widths>,
        theme: &'env Theme,
        colors: Option<&'env RevisionsColors>,
        dates: &'env DateDisplay,
    ) -> Self {
        Self {
            scope,
            revisions,
            pairs_cache,
            theme,
            colors,
            dates,
            wrapped_widths,
            job: None,
        }
    }

    /// Make progress on rewrapping the rows for `widths`, and return them once they are built, if
    /// they are not displayed yet. A running rewrap for other widths is cancelled.
    ///
    /// Fails if a text area outside of the hunks is too narrow to display a grapheme cluster of
    /// its line.
    fn poll_rows_for(&mut self, widths: Widths) -> Result<Option<Vec<Row>>, TooNarrow> {
        self.start_rewrapping_for(widths);
        let Some(result) = self.job.as_ref().and_then(|job| job.result.try_recv().ok()) else {
            return Ok(None);
        };
        self.job = None;
        match result {
            Ok(rows) => {
                self.wrapped_widths = Some(widths);
                Ok(Some(rows))
            }
            Err(RowsError::TooNarrow(error)) => Err(error),
            // Only a dropped job is cancelled.
            Err(RowsError::Cancelled) => Ok(None),
        }
    }

    /// Start rewrapping the rows for `widths`, unless the displayed rows are wrapped for them or
    /// are being rewrapped for them. A running rewrap for other widths is cancelled.
    fn start_rewrapping_for(&mut self, widths: Widths) {
        if self.wrapped_widths == Some(widths) {
            self.job = None;
        } else if self.job.as_ref().is_none_or(|job| job.widths != widths) {
            self.job = Some(RewrapJob::spawn(
                self.scope,
                self.revisions,
                self.pairs_cache,
                widths,
                self.theme,
                self.colors,
                self.dates,
            ));
        }
    }

    fn is_running(&self) -> bool {
        self.job.is_some()
    }
}

/// Replace `rows` by `new_rows`, displaying the same lines. The cursor goes, at the same screen
/// position, on the row displaying `anchor`, or if there is none, the character that was the
/// first of its row (see [`Row::anchor()`]).
fn replace_rows(
    rows: &mut Vec<Row>,
    new_rows: Vec<Row>,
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
}

impl Mouse {
    fn displayed_ratio(&self) -> SplitRatio {
        self.dragged_ratio.unwrap_or(self.ratio)
    }

    /// Apply `event` to `rows`, displayed from the row `viewport.top` with `widths`, on a screen
    /// `height` rows tall (without the status bar). Return the action triggered by the wheel or
    /// by a left click on a row, if any.
    ///
    /// Pressing the left button on the separator of a split row starts dragging it: the separator
    /// follows the mouse until the button is released. The pointer has the
    /// [`PointerShape::ColResize`] shape over the separator and while dragging it. Pressing it
    /// anywhere else on a row sets the cursor on that row.
    fn apply(
        &mut self,
        event: &MouseEvent,
        rows: &[Row],
        viewport: Viewport,
        widths: Widths,
        height: usize,
    ) -> Option<Action> {
        let row = usize::from(event.row);
        let header_rows_count =
            view::sticky_header(rows, viewport, height).map_or(0, |header| header.rule_row + 1);
        let is_on_separator = event.column == widths.left_width
            && row >= header_rows_count
            && row < height
            && rows
                .get(viewport.top + row)
                .is_some_and(|row| matches!(row.content, Content::Split { .. }));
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
            MouseEventKind::Down(MouseButton::Left)
                if row < height && viewport.top + row < rows.len() =>
            {
                Some(Action::SetCursor(viewport.top + row))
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
        (KeyCode::Char('f'), KeyModifiers::NONE) => Some(Action::NextFile),
        (KeyCode::Char('F'), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
            Some(Action::PreviousFile)
        }
        (KeyCode::Char(c @ '0'..='9'), KeyModifiers::NONE) => Some(Action::Digit(c as u8 - b'0')),
        (KeyCode::Char('q'), KeyModifiers::NONE) => Some(Action::Quit),
        (KeyCode::Char('c'), KeyModifiers::CONTROL) => Some(Action::Quit),
        (KeyCode::Char('z'), KeyModifiers::CONTROL) => Some(Action::Suspend),
        (KeyCode::Char('l'), KeyModifiers::CONTROL) => Some(Action::ClearScreen),
        _ => None,
    }
}

/// Put the application in the background until it is resumed (e.g. with `fg`).
///
/// In raw mode, `ctrl+z` is received as a key instead of sending `SIGTSTP`, so the terminal is
/// restored and `SIGTSTP` is sent manually.
fn suspend(terminal: &mut DefaultTerminal) -> io::Result<()> {
    release_mouse()?;
    ratatui::try_restore()?;
    signal::raise(Signal::SIGTSTP)?;
    // The process is stopped until it receives `SIGCONT`.
    terminal::enable_raw_mode()?;
    execute!(io::stdout(), EnterAlternateScreen, EnableMouseCapture)?;
    // The content of the alternate screen may have been modified while suspended.
    terminal.clear()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::ops::Range;

    use ratatui::crossterm::event::KeyEventKind;

    use super::*;
    use crate::fake;
    use crate::model::Commit;
    use crate::settings::SCROLLOFF;
    use crate::test_support::fifty_fifty_left_width;
    use crate::test_support::file_name_row_indexes;
    use crate::test_support::header_row_indexes;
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
    fn key_sent_after_the_parse_is_waiting_once_it_is_done() {
        let mut sent_keys = SentKeys::new(Vec::new(), keys(&[KeyCode::Char('j')]));
        let no_events = VecDeque::new();
        assert!(!event_waiting(&mut sent_keys, Parsing::InProgress, &no_events).unwrap());
        assert!(event_waiting(&mut sent_keys, Parsing::Done, &no_events).unwrap());
    }

    #[test]
    fn key_sent_immediately_is_waiting_during_the_parse() {
        let mut sent_keys = SentKeys::new(keys(&[KeyCode::Char('j')]), Vec::new());
        assert!(event_waiting(&mut sent_keys, Parsing::InProgress, &VecDeque::new()).unwrap());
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

    /// Run `test` with a rewrapper of `revisions`.
    fn with_rewrapper(revisions: &[Revision], test: impl FnOnce(&mut Rewrapper)) {
        let theme = Theme::monochrome();
        let dates = DateDisplay::for_snapshots();
        let pairs_cache = PairsCache::new(revisions);
        thread::scope(|scope| {
            test(&mut Rewrapper::new(
                scope,
                revisions,
                &pairs_cache,
                /* wrapped_widths */ None,
                &theme,
                /* colors */ None,
                &dates,
            ))
        });
    }

    /// Poll `rewrapper` for the rows wrapped for `widths` until its rewrap is finished (see
    /// [`Rewrapper::poll_rows_for()`]).
    fn poll_rows_until_finished(
        rewrapper: &mut Rewrapper,
        widths: Widths,
    ) -> Result<Option<Vec<Row>>, TooNarrow> {
        loop {
            let rows = rewrapper.poll_rows_for(widths)?;
            if rows.is_some() || !rewrapper.is_running() {
                return Ok(rows);
            }
        }
    }

    /// The cancellation of the rewrap running in `rewrapper`.
    fn cancellation(rewrapper: &Rewrapper) -> Arc<AtomicBool> {
        let job = rewrapper.job.as_ref().expect("a rewrap is running");
        Arc::clone(&job.cancellation)
    }

    #[test]
    fn rows_are_polled_once_for_each_width() {
        // Its content does not matter.
        let revisions = [Revision::Commit(fake::ltr_then_rtl_summary())];
        with_rewrapper(&revisions, |rewrapper| {
            assert!(
                poll_rows_until_finished(rewrapper, fifty_fifty(/* width */ 110))
                    .unwrap()
                    .is_some()
            );
            assert!(
                rewrapper
                    .poll_rows_for(fifty_fifty(/* width */ 110))
                    .unwrap()
                    .is_none()
            );
            assert!(!rewrapper.is_running());
            assert!(
                poll_rows_until_finished(rewrapper, fifty_fifty(/* width */ 60))
                    .unwrap()
                    .is_some()
            );
        });
    }

    #[test]
    fn polling_the_rows_for_a_too_narrow_screen_is_an_error() {
        // Its content does not matter.
        let revisions = [Revision::Commit(fake::ltr_then_rtl_summary())];
        with_rewrapper(&revisions, |rewrapper| {
            assert!(poll_rows_until_finished(rewrapper, fifty_fifty(/* width */ 0)).is_err());
        });
    }

    #[test]
    fn rewrapping_for_the_widths_being_rewrapped_keeps_the_running_rewrap() {
        // Its content does not matter.
        let revisions = [Revision::Commit(fake::ltr_then_rtl_summary())];
        with_rewrapper(&revisions, |rewrapper| {
            rewrapper.start_rewrapping_for(fifty_fifty(/* width */ 110));
            let running = cancellation(rewrapper);
            rewrapper.start_rewrapping_for(fifty_fifty(/* width */ 110));
            assert!(Arc::ptr_eq(&running, &cancellation(rewrapper)));
            assert!(!running.load(Ordering::Relaxed));
        });
    }

    #[test]
    fn polling_the_rows_for_other_widths_cancels_the_running_rewrap() {
        // Its content does not matter.
        let revisions = [Revision::Commit(fake::ltr_then_rtl_summary())];
        with_rewrapper(&revisions, |rewrapper| {
            rewrapper.start_rewrapping_for(fifty_fifty(/* width */ 60));
            let running = cancellation(rewrapper);
            let rows = poll_rows_until_finished(rewrapper, fifty_fifty(/* width */ 110)).unwrap();
            assert!(running.load(Ordering::Relaxed));
            assert_eq!(rows, Some(rows_of_revisions(&revisions, /* width */ 110)));
        });
    }

    #[test]
    fn replacing_the_rows_at_start_up_keeps_the_cursor_on_the_first_row() {
        // Its content does not matter.
        let new_rows = rows_of(&[fake::ltr_then_rtl_summary()], /* width */ 110);
        let mut rows = Vec::new();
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
    fn rows_with_a_split_row() -> (Vec<Row>, u16) {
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
    fn apply(mouse: &mut Mouse, event: MouseEvent, rows: &[Row]) -> Option<Action> {
        apply_at(mouse, event, rows, Viewport::default())
    }

    /// Like [`apply()`], with `rows` displayed from the row `viewport.top`.
    fn apply_at(
        mouse: &mut Mouse,
        event: MouseEvent,
        rows: &[Row],
        viewport: Viewport,
    ) -> Option<Action> {
        let widths = Widths {
            width: MOUSE_SCREEN_WIDTH,
            left_width: displayed_left_width(mouse),
        };
        mouse.apply(&event, rows, viewport, widths, MOUSE_SCREEN_HEIGHT)
    }

    fn displayed_left_width(mouse: &Mouse) -> u16 {
        mouse
            .displayed_ratio()
            .left_width(MOUSE_SCREEN_WIDTH, /* min_half_width */ 0)
    }

    fn applied_left_width(mouse: &Mouse) -> u16 {
        mouse
            .ratio
            .left_width(MOUSE_SCREEN_WIDTH, /* min_half_width */ 0)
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
            rows[viewport.top..viewport.top + 3]
                .iter()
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
    fn f_goes_to_the_next_file() {
        assert_eq!(action(&key(KeyCode::Char('f'))), Some(Action::NextFile));
    }

    #[test]
    fn shift_f_goes_to_the_previous_file() {
        assert_eq!(
            action(&press(KeyCode::Char('F'), KeyModifiers::SHIFT)),
            Some(Action::PreviousFile)
        );
        assert_eq!(action(&key(KeyCode::Char('F'))), Some(Action::PreviousFile));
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
            key(KeyCode::Esc),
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
            (key(KeyCode::Char('f')), Action::NextFile),
            (shift('F'), Action::PreviousFile),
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
    fn rows_of_a_long_commit() -> Vec<Row> {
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
        rows: &[Row],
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
    fn displayed_row_indexes(rows: &[Row], viewport: Viewport, height: usize) -> Range<usize> {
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
        rows: &[Row],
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
    fn navigate_first_with_a_number_goes_to_that_row_counted_from_the_top() {
        let rows = rows_of_a_long_commit();
        assert_eq!(
            navigated(
                &rows,
                Action::First,
                /* count */ Some(1),
                Viewport { cursor: 50, top: 40 }
            ),
            Viewport { cursor: 0, top: 0 }
        );
        assert_eq!(
            navigated(
                &rows,
                Action::First,
                /* count */ Some(5),
                Viewport { cursor: 50, top: 40 }
            ),
            Viewport { cursor: 4, top: 0 }
        );
        assert_eq!(
            navigated(
                &rows,
                Action::First,
                /* count */ Some(30),
                Viewport { cursor: 0, top: 0 }
            ),
            Viewport { cursor: 29, top: 15 }
        );
    }

    #[test]
    fn navigate_first_with_a_too_large_number_goes_to_the_last_row() {
        let rows = rows_of_a_long_commit();
        let len = rows.len();
        assert_eq!(
            navigated(
                &rows,
                Action::First,
                Some(len + 1),
                Viewport { cursor: 0, top: 0 }
            ),
            Viewport { cursor: len - 1, top: len - HEIGHT }
        );
        assert_eq!(
            navigated(
                &rows,
                Action::First,
                Some(usize::MAX),
                Viewport { cursor: 0, top: 0 }
            ),
            Viewport { cursor: len - 1, top: len - HEIGHT }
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
    fn navigate_last_with_a_number_goes_to_that_row_counted_from_the_top() {
        let rows = rows_of_a_long_commit();
        assert_eq!(
            navigated(
                &rows,
                Action::Last,
                /* count */ Some(1),
                Viewport { cursor: 50, top: 40 }
            ),
            Viewport { cursor: 0, top: 0 }
        );
        assert_eq!(
            navigated(
                &rows,
                Action::Last,
                /* count */ Some(5),
                Viewport { cursor: 50, top: 40 }
            ),
            Viewport { cursor: 4, top: 0 }
        );
        // Like `g`.
        assert_eq!(
            navigated(
                &rows,
                Action::Last,
                /* count */ Some(30),
                Viewport { cursor: 0, top: 0 }
            ),
            navigated(
                &rows,
                Action::First,
                /* count */ Some(30),
                Viewport { cursor: 0, top: 0 }
            )
        );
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
                Action::NextFile,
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
                Action::NextFile,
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
            navigated(&rows, Action::PreviousFile, None, below_the_second_file),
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
                Action::PreviousFile,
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
            Action::NextFile,
            Action::PreviousFile,
            Action::HalfPageDown,
        ] {
            let mut viewport = Viewport::default();
            navigate(action, /* count */ Some(3), &mut viewport, &[], HEIGHT);
            assert_eq!(viewport, Viewport::default(), "{action:?}");
        }
    }

    /// The presses of the keys `codes`, without modifiers.
    fn keys(codes: &[KeyCode]) -> Vec<KeyEvent> {
        codes
            .iter()
            .map(|&code| KeyEvent::new(code, KeyModifiers::NONE))
            .collect()
    }

    #[test]
    fn timing_is_written_in_milliseconds() {
        let timing = Timing {
            first_full_screen: Some(Duration::from_micros(123_456)),
            first_complete_screen: Some(Duration::from_micros(234_567)),
            whole_content_parsed: Some(Duration::from_micros(345_678)),
            refreshes: vec![Duration::from_micros(1_500), Duration::from_millis(2)],
        };
        assert_eq!(
            timing.to_json(),
            "{\"first_full_screen_ms\": 123.456, \"first_complete_screen_ms\": 234.567, \
             \"whole_content_parsed_ms\": 345.678, \"refresh_ms\": [1.500, 2.000]}\n"
        );
    }

    #[test]
    fn timing_of_frames_not_drawn_is_null() {
        assert_eq!(
            Timing::default().to_json(),
            "{\"first_full_screen_ms\": null, \"first_complete_screen_ms\": null, \
             \"whole_content_parsed_ms\": null, \"refresh_ms\": []}\n"
        );
    }

    #[test]
    fn keys_sent_after_the_parse_follow_those_sent_immediately() {
        let mut sent_keys = SentKeys::new(keys(&[KeyCode::Char('G')]), keys(&[KeyCode::Char('q')]));
        let mut no_events = VecDeque::new();
        let mut next = || {
            next_event(
                &mut sent_keys,
                Parsing::Done,
                &mut no_events,
                /* poll_interval */ None,
            )
            .unwrap()
        };
        assert_eq!(next(), Some(key(KeyCode::Char('G'))));
        assert_eq!(next(), Some(key(KeyCode::Char('q'))));
    }

    #[test]
    fn keys_sent_after_the_parse_wait_for_it() {
        let mut sent_keys = SentKeys::new(Vec::new(), keys(&[KeyCode::Char('G')]));
        let mut no_events = VecDeque::new();
        let mut next = |parsing| {
            next_event(
                &mut sent_keys,
                parsing,
                &mut no_events,
                /* poll_interval */ None,
            )
            .unwrap()
        };
        assert_eq!(next(Parsing::InProgress), None);
        assert_eq!(next(Parsing::Done), Some(key(KeyCode::Char('G'))));
    }

    #[test]
    fn events_read_while_receiving_follow_the_sent_keys() {
        let mut sent_keys = SentKeys::new(keys(&[KeyCode::Char('G')]), Vec::new());
        let mut pending_events = VecDeque::from([key(KeyCode::Char('j'))]);
        let mut next = || {
            next_event(
                &mut sent_keys,
                Parsing::InProgress,
                &mut pending_events,
                /* poll_interval */ None,
            )
            .unwrap()
        };
        assert_eq!(next(), Some(key(KeyCode::Char('G'))));
        assert_eq!(next(), Some(key(KeyCode::Char('j'))));
    }

    #[test]
    fn quitting_is_pressed_only_by_the_next_sent_key() {
        let mut pending_events = VecDeque::new();
        let mut quitting = SentKeys::new(keys(&[KeyCode::Char('q')]), Vec::new());
        assert!(quit_pressed(&mut quitting, &mut pending_events).unwrap());
        let mut moving_first =
            SentKeys::new(keys(&[KeyCode::Char('j'), KeyCode::Char('q')]), Vec::new());
        assert!(!quit_pressed(&mut moving_first, &mut pending_events).unwrap());
        // The key that doesn't quit stays to be pressed.
        assert_eq!(
            moving_first.next(Parsing::InProgress),
            Some(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE))
        );
    }
}
