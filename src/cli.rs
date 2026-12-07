//! The command line options of `reedi`.

use std::error::Error;
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use clap::ArgGroup;
use clap::ColorChoice;
use clap::CommandFactory;
use clap::Parser;
use jiff::Timestamp;
use jiff::Zoned;
use jiff::fmt::strtime;
use jiff::tz::TimeZone;
use modalkit_key::parse::parse_macro_str;
use ratatui::crossterm::event::Event;
use ratatui::crossterm::event::KeyEvent;
use ratatui::crossterm::event::KeyModifiers;
use ratatui::crossterm::event::MouseButton;
use ratatui::crossterm::event::MouseEvent;
use ratatui::crossterm::event::MouseEventKind;

use crate::date;

use crate::date::DateFormat;
use crate::date::DateParseError;

/// The options displaying fake data, which exclude each other.
const FAKE_DATA_OPTIONS: &str = "fake_data";

/// `reedi` is a review editor: a TUI to review (and edit) unpushed commits, or uncommitted changes.
#[derive(Debug, Parser)]
#[command(version, group(ArgGroup::new(FAKE_DATA_OPTIONS).args(["fake", "fake_dirty_directory", "fake_small"])))]
pub struct Cli {
    /// Display the fake commits instead of those of the repository.
    #[arg(long, hide = true)]
    pub fake: bool,
    /// Display the fake index and working directory instead of those of the repository.
    #[arg(long, hide = true)]
    pub fake_dirty_directory: bool,
    /// Display a single small fake commit instead of the commits of the repository.
    #[arg(long, hide = true)]
    pub fake_small: bool,
    /// The current date (any format of `git commit --date`), used by the `relative` and `human`
    /// date formats.
    #[arg(long, hide = true, requires = FAKE_DATA_OPTIONS)]
    pub fake_now: Option<String>,
    /// The current timezone (IANA name or fixed offset), used by the `-local` and `human` date
    /// formats, and by `--fake-now` when it has no offset.
    #[arg(long, hide = true, requires = FAKE_DATA_OPTIONS)]
    pub fake_timezone: Option<String>,
    /// How dates are displayed (any value of `git log --date=`). Defaults to the `log.date` git
    /// setting, then to `human`.
    #[arg(long)]
    pub date_format: Option<DateFormat>,
    /// When to use colors.
    #[arg(long = "color", value_name = "WHEN", default_value_t, value_enum)]
    pub color_mode: ColorChoice,
    /// Keys and mouse events sent once the first screen is drawn, before those of the terminal
    /// (see [`Events`]).
    #[arg(long, hide = true)]
    pub send_keys: Option<Events>,
    /// Keys and mouse events sent after those of `--send-keys`, once the whole content is parsed
    /// and the rows of all the revisions are built, before those of the terminal (see [`Events`]).
    #[arg(long, hide = true)]
    pub send_keys_after_parse: Option<Events>,
    /// Print the help of the hidden options.
    #[arg(long, hide = true)]
    pub help_hidden: bool,
    /// Write to this file, in milliseconds, the time from the start to the first full screen, and
    /// the duration of each refresh after a key.
    #[arg(long, hide = true)]
    pub timing: Option<PathBuf>,
    /// Draw after every key, even when the next key is already waiting, so that `--timing`
    /// measures every refresh.
    #[arg(long, hide = true)]
    pub draw_every_key: bool,
    /// Fetch or build the grammars of all the languages, then exit.
    #[arg(long, value_name = "ACTION", value_enum)]
    pub grammar: Option<GrammarAction>,
}

/// What `--grammar` does to the grammars of all the languages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum GrammarAction {
    /// Fetch the sources of the grammars.
    Fetch,
    /// Build the grammars from their sources.
    Build,
}

/// The help of the hidden options only.
pub fn hidden_help() -> String {
    Cli::command()
        .disable_help_flag(true)
        .disable_version_flag(true)
        .help_template("Hidden options:\n{options}")
        .mut_args(|arg| {
            let is_hidden = arg.is_hide_set();
            arg.hide(!is_hidden)
        })
        .render_help()
        .to_string()
}

/// A sequence of keys and mouse events, written in Vim's key notation (`3jG<C-d>q`), the mouse
/// events with the screen cell they happen on, counted from 0 at the top left (`<LeftMouse:40,10>`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Events(pub Vec<Event>);

impl FromStr for Events {
    type Err = InvalidEvents;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let invalid = || InvalidEvents { input: text.to_string() };
        let mut events = Vec::new();
        let mut rest = text;
        while !rest.is_empty() {
            let mouse_event = rest.match_indices('<').find_map(|(start, _)| {
                let (event, len) = mouse_event(&rest[start..])?;
                Some((start, event, len))
            });
            let keys_len = mouse_event.map_or(rest.len(), |(start, _, _)| start);
            if keys_len > 0 {
                let (_, keys) = parse_macro_str(&rest[..keys_len]).map_err(|_| invalid())?;
                events.extend(keys.into_iter().map(|key| Event::Key(KeyEvent::from(key))));
            }
            rest = &rest[keys_len..];
            if let Some((_, event, len)) = mouse_event {
                events.push(Event::Mouse(event));
                rest = &rest[len..];
            }
        }
        if events.is_empty() {
            return Err(invalid());
        }
        Ok(Events(events))
    }
}

/// The mouse event `text` starts with, like `<LeftMouse:40,10>`, with its length in bytes.
fn mouse_event(text: &str) -> Option<(MouseEvent, usize)> {
    let end = text.find('>')?;
    let (name, cell) = text[1..end].split_once(':')?;
    let kind = match name {
        "ScrollWheelDown" => MouseEventKind::ScrollDown,
        "ScrollWheelUp" => MouseEventKind::ScrollUp,
        "LeftMouse" => MouseEventKind::Down(MouseButton::Left),
        "LeftDrag" => MouseEventKind::Drag(MouseButton::Left),
        "LeftRelease" => MouseEventKind::Up(MouseButton::Left),
        _ => return None,
    };
    let (column, row) = cell.split_once(',')?;
    let event = MouseEvent {
        kind,
        column: column.parse().ok()?,
        row: row.parse().ok()?,
        modifiers: KeyModifiers::NONE,
    };
    Some((event, end + 1))
}

/// A text is not a sequence of keys and mouse events (see [`Events`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidEvents {
    pub input: String,
}

impl fmt::Display for InvalidEvents {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "invalid keys (expected Vim's key notation, like 3jG<C-d>q, and mouse events, like \
             <LeftMouse:40,10>): {}",
            self.input
        )
    }
}

impl Error for InvalidEvents {}

/// An option of the command line is invalid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliError {
    /// `--fake-timezone` is neither an IANA name nor a fixed offset.
    InvalidTimezone(String),
    /// `--fake-now` is not a date that `git commit --date` accepts.
    InvalidNow(DateParseError),
}

impl Cli {
    /// The current date: `--fake-now` in `--fake-timezone` if they are set, otherwise the date and
    /// timezone of the system.
    pub fn now(&self) -> Result<Zoned, CliError> {
        let timezone = match &self.fake_timezone {
            Some(text) => parse_timezone(text)?,
            None => TimeZone::system(),
        };
        let now = Timestamp::now().to_zoned(timezone.clone());
        let Some(text) = &self.fake_now else {
            return Ok(now);
        };
        let time = date::parse(text, &now).map_err(CliError::InvalidNow)?;
        let timestamp = Timestamp::from_second(time.seconds)
            .map_err(|_| CliError::InvalidNow(DateParseError { input: text.clone() }))?;
        Ok(timestamp.to_zoned(timezone))
    }
}

/// An IANA name (`Europe/Paris`), or a fixed offset (`+02:00`, `-0530`, `+02`).
fn parse_timezone(text: &str) -> Result<TimeZone, CliError> {
    if let Ok(timezone) = TimeZone::get(text) {
        return Ok(timezone);
    }
    // `%z` parses `-0530`, and `%:::z` parses `+02:00` and `+02`.
    ["%z", "%:::z"]
        .into_iter()
        .find_map(|format| strtime::parse(format, text).ok()?.offset())
        .map(TimeZone::fixed)
        .ok_or_else(|| CliError::InvalidTimezone(text.to_string()))
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            CliError::InvalidTimezone(text) => write!(
                f,
                "invalid --fake-timezone: {text} (expected an IANA name or an offset like +02:00)"
            ),
            CliError::InvalidNow(error) => write!(f, "invalid --fake-now: {error}"),
        }
    }
}

impl Error for CliError {}

#[cfg(test)]
mod tests {
    use clap::error::ErrorKind;
    use ratatui::crossterm::event::KeyCode;
    use ratatui::crossterm::event::KeyModifiers;

    use super::*;
    use crate::date::DateStyle;
    use reedi_gix_compat::date::DisplayedIn;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(["reedi"].iter().chain(args))
    }

    #[test]
    fn options_are_unset_by_default() {
        let cli = parse(&[]).unwrap();
        assert!(!cli.fake);
        assert!(!cli.fake_dirty_directory);
        assert!(!cli.fake_small);
        assert_eq!(cli.date_format, None);
        assert_eq!(cli.send_keys, None);
        assert_eq!(cli.send_keys_after_parse, None);
        assert_eq!(cli.timing, None);
        assert!(!cli.draw_every_key);
        assert_eq!(cli.grammar, None);
    }

    #[test]
    fn color_is_auto_by_default() {
        assert_eq!(parse(&[]).unwrap().color_mode, ColorChoice::Auto);
    }

    #[test]
    fn color_is_never_auto_or_always() {
        let color_mode = |value| parse(&["--color", value]).unwrap().color_mode;
        assert_eq!(color_mode("never"), ColorChoice::Never);
        assert_eq!(color_mode("auto"), ColorChoice::Auto);
        assert_eq!(color_mode("always"), ColorChoice::Always);
    }

    #[test]
    fn invalid_color_is_an_error() {
        let error = parse(&["--color", "sometimes"]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidValue);
    }

    #[test]
    fn grammar_is_fetch_or_build() {
        let grammar = |value| parse(&["--grammar", value]).unwrap().grammar;
        assert_eq!(grammar("fetch"), Some(GrammarAction::Fetch));
        assert_eq!(grammar("build"), Some(GrammarAction::Build));
        let error = parse(&["--grammar", "clean"]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidValue);
    }

    #[test]
    fn timing_is_the_path_of_a_file() {
        let cli = parse(&["--timing", "timing.json"]).unwrap();
        assert_eq!(cli.timing, Some(PathBuf::from("timing.json")));
    }

    #[test]
    fn date_format_is_parsed_like_git() {
        let cli = parse(&["--date-format", "iso-local"]).unwrap();
        let iso_local = DateFormat {
            style: DateStyle::Iso,
            displayed_in: DisplayedIn::LocalTimezone,
        };
        assert_eq!(cli.date_format, Some(iso_local));
    }

    #[test]
    fn invalid_date_format_is_an_error() {
        let error = parse(&["--date-format", "bogus"]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ValueValidation);
        assert!(error.to_string().contains("unknown date format bogus"));
    }

    #[test]
    fn fake_small_conflicts_with_the_other_fake_data_options() {
        for other in ["--fake", "--fake-dirty-directory"] {
            let error = parse(&["--fake-small", other]).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::ArgumentConflict, "{other}");
        }
    }

    #[test]
    fn fake_dirty_directory_conflicts_with_fake() {
        let error = parse(&["--fake", "--fake-dirty-directory"]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ArgumentConflict);
    }

    #[test]
    fn fake_now_and_timezone_require_a_fake_option() {
        let now = parse(&["--fake-now", "yesterday"]).unwrap_err();
        assert_eq!(now.kind(), ErrorKind::MissingRequiredArgument);
        let timezone = parse(&["--fake-timezone", "Europe/Paris"]).unwrap_err();
        assert_eq!(timezone.kind(), ErrorKind::MissingRequiredArgument);
        let fake = [
            "--fake",
            "--fake-now",
            "yesterday",
            "--fake-timezone",
            "UTC",
        ];
        assert!(parse(&fake).is_ok());
        let fake_dirty_directory = [
            "--fake-dirty-directory",
            "--fake-now",
            "yesterday",
            "--fake-timezone",
            "UTC",
        ];
        assert!(parse(&fake_dirty_directory).is_ok());
    }

    #[test]
    fn send_keys_are_parsed_like_vim() {
        let cli = parse(&["--send-keys", "3G<C-d>q"]).unwrap();
        let key = |c, modifiers| Event::Key(KeyEvent::new(KeyCode::Char(c), modifiers));
        let keys = vec![
            key('3', KeyModifiers::NONE),
            key('G', KeyModifiers::NONE),
            key('d', KeyModifiers::CONTROL),
            key('q', KeyModifiers::NONE),
        ];
        assert_eq!(cli.send_keys, Some(Events(keys)));
    }

    #[test]
    fn sent_mouse_events_have_a_vim_name_and_a_screen_cell() {
        let cli = parse(&[
            "--send-keys",
            "j<LeftMouse:40,10><LeftDrag:52,10>q<ScrollWheelUp:0,3>",
        ])
        .unwrap();
        let mouse = |kind, column, row| {
            Event::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };
        let key = |c| Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        assert_eq!(
            cli.send_keys,
            Some(Events(vec![
                key('j'),
                mouse(MouseEventKind::Down(MouseButton::Left), 40, 10),
                mouse(MouseEventKind::Drag(MouseButton::Left), 52, 10),
                key('q'),
                mouse(MouseEventKind::ScrollUp, 0, 3),
            ]))
        );
    }

    /// Any other text is a sequence of keys: like in Vim, an unknown `<…>` is the keys of its
    /// characters.
    #[test]
    fn empty_send_keys_is_an_error() {
        let error = parse(&["--send-keys", ""]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ValueValidation);
        assert!(error.to_string().contains("invalid keys"));
    }

    #[test]
    fn fake_now_is_in_the_fake_timezone() {
        let args = [
            "--fake",
            "--fake-now",
            "2026-10-12 14:32:07 +0200",
            "--fake-timezone",
            "America/New_York",
        ];
        let now = parse(&args).unwrap().now().unwrap();
        assert_eq!(now.timestamp().as_second(), 1_791_808_327);
        assert_eq!(now.time_zone().iana_name(), Some("America/New_York"));
    }

    #[test]
    fn fake_now_without_offset_is_in_the_fake_timezone() {
        let args = [
            "--fake",
            "--fake-now",
            "2026-10-12 14:32:07",
            "--fake-timezone",
            "+02:00",
        ];
        let now = parse(&args).unwrap().now().unwrap();
        assert_eq!(now.timestamp().as_second(), 1_791_808_327);
        assert_eq!(now.offset().seconds(), 7200);
    }

    #[test]
    fn invalid_fake_timezone_is_an_error() {
        let args = ["--fake", "--fake-timezone", "Mars/Olympus"];
        assert_eq!(
            parse(&args).unwrap().now(),
            Err(CliError::InvalidTimezone("Mars/Olympus".to_string()))
        );
    }

    #[test]
    fn invalid_fake_now_is_an_error() {
        let args = ["--fake", "--fake-now", "not a date"];
        let invalid = DateParseError { input: "not a date".to_string() };
        assert_eq!(
            parse(&args).unwrap().now(),
            Err(CliError::InvalidNow(invalid))
        );
    }
}
