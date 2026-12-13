//! The styles used by the rendering, for each colorscheme.

use clap::ColorChoice;
use ratatui::style::Color;
use ratatui::style::Modifier;
use ratatui::style::Style;
use terminal_colorsaurus::QueryOptions;
use terminal_colorsaurus::ThemeMode;

use crate::config::Colorscheme;

/// Whether the environment allows colors with `--color=auto`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorEnvironment {
    Allowed,
    /// `NO_COLOR` is set and not empty, or `TERM` is `dumb`, or unset outside of Windows.
    Disabled,
}

impl ColorEnvironment {
    /// Reads the environment.
    pub fn current() -> Self {
        if anstyle_query::no_color() || !anstyle_query::term_supports_color() {
            Self::Disabled
        } else {
            Self::Allowed
        }
    }
}

/// The background color of the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Background {
    Light,
    Dark,
}

/// How much a shade changes each channel of a color.
const SHADE_STEP: u8 = 0x20;

/// Another shade of a color: lighter on a dark background, darker on a light one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shade {
    Lighter,
    Darker,
}

impl Shade {
    /// This shade of `color`, if it is an RGB color.
    pub fn of(self, color: Color) -> Option<Color> {
        let shade = |channel: u8| match self {
            Shade::Lighter => channel.saturating_add(SHADE_STEP),
            Shade::Darker => channel.saturating_sub(SHADE_STEP),
        };
        match color {
            Color::Rgb(r, g, b) => Some(Color::Rgb(shade(r), shade(g), shade(b))),
            _ => None,
        }
    }
}

/// What the space immediately after the `│ <line number> │` block of a diff row displays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineMarkers {
    /// Always a space.
    Blank,
    /// `-` on the rows of a removed line, `+` on those of an added line, `>` on those of a moved
    /// line, `<` on those of a copy of a moved line, `!` on the path row above copies, a space
    /// otherwise.
    Signs,
}

/// The styles of a moved line, or of a copy.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MoveStyle {
    /// The text area.
    pub line: Style,
    pub number: Style,
}

impl MoveStyle {
    /// The style whose text area has the background `line`, and whose number has the color
    /// `number`.
    const fn new(line: Color, number: Color) -> Self {
        Self {
            line: Style::new().bg(line),
            number: Style::new().fg(number).bg(Color::Reset),
        }
    }

    /// This style, with the text in italics.
    const fn italic(self) -> Self {
        Self {
            line: self.line.add_modifier(Modifier::ITALIC),
            ..self
        }
    }
}

const MONOCHROME_MOVE: MoveStyle = MoveStyle { line: Style::new(), number: Style::new() };

/// The matches of the search without color, also without the colors of the theme of the syntax
/// colors (see [`Theme::with_search_colors()`]).
const MONOCHROME_SEARCH_MATCH: Style = Style::new().add_modifier(Modifier::UNDERLINED);

/// The matches of the search starting on the row of the cursor, without color.
const MONOCHROME_CURRENT_SEARCH_MATCH: Style = Style::new().add_modifier(Modifier::REVERSED);

/// All the styles used by the rendering, and the markers of the modified lines.
#[derive(Debug, Clone, PartialEq)]
pub struct Theme {
    pub hash: Style,
    pub author: Style,
    pub date: Style,
    pub decoration_punctuation: Style,
    pub head: Style,
    pub local_branch: Style,
    pub remote_branch: Style,
    pub tag: Style,
    pub file: Style,
    /// The borders of the line number column.
    pub line_number: Style,
    pub removed_line_number: Style,
    pub added_line_number: Style,
    pub unchanged_line_number: Style,
    /// The `↵` marker of the wrapped lines of the diffs.
    pub marker: Style,
    /// The text area of the removed lines.
    pub removed_line: Style,
    /// The text area of the added lines.
    pub added_line: Style,
    /// The lines moved inside their hunk, on both sides.
    pub moved_inside_hunk: MoveStyle,
    /// The removed lines moved to another hunk.
    pub moved_out_of_hunk: MoveStyle,
    /// The added lines moved from another hunk.
    pub moved_into_hunk: MoveStyle,
    /// The copies, on the left, of the removed lines an added line is matched with.
    pub left_copy: MoveStyle,
    /// The copies, on the right, of the added lines a removed line is matched with.
    pub right_copy: MoveStyle,
    /// The changed words of the removed lines (see [`reediif::pairing::changed_ranges()`]),
    /// patching their style.
    pub removed_word: Style,
    /// The changed words of the added lines, patching their style.
    pub added_word: Style,
    /// The changed words of the moved lines and of their copies, patching their style.
    pub moved_word: Style,
    pub revision_separator: Style,
    pub error: Style,
    /// Replacements of the tabs, and of the spaces and U+2800 next to a break, that are not part
    /// of the highlighted whitespace.
    pub dimmed_whitespace: Style,
    /// The text displayed instead of a diff (`no changes`).
    pub placeholder: Style,
    /// Replacements of the highlighted whitespace (see
    /// [`HighlightedWhitespace`](crate::invisible::HighlightedWhitespace)), including the
    /// tabs.
    pub highlighted_whitespace: Style,
    /// Replacements of the other invisible characters.
    pub invisible: Style,
    /// The row of the cursor.
    pub cursor: Style,
    /// The shade the cursor gives to the background colors of the cells of its row that have one.
    pub cursor_shade: Shade,
    /// The name of the review mode, in the status bar.
    pub review_mode: Style,
    /// The name of the search mode, in the status bar.
    pub search_mode: Style,
    /// The text of the matches of the search, patching its style.
    pub search_match: Style,
    /// The text of the matches starting on the row of the cursor, patching its style.
    pub current_search_match: Style,
    /// The status bar, behind the mode, the blank column after it and the content.
    pub status_bar: Style,
    /// The content of the status bar, after the mode.
    pub status_bar_content: Style,
    /// The line standing for hidden content (`hidden-content-color`).
    pub hidden_content: Style,
    /// The separation lines of the hideable groups of revisions, hidden or shown
    /// (`hidden-revisions-separator-color`).
    pub hidden_revisions_separator: Style,
    pub line_markers: LineMarkers,
    /// The colorscheme of the theme, which chooses the theme of the syntax colors (see
    /// [`crate::syntax`]).
    pub colorscheme: Colorscheme,
}

impl Theme {
    /// The theme, whose matches of the search have the background `selection`, and those starting
    /// on the row of the cursor `primary_selection`: like in monochrome without them.
    pub fn with_search_colors(
        self,
        selection: Option<Color>,
        primary_selection: Option<Color>,
    ) -> Self {
        Self {
            search_match: selection.map_or(MONOCHROME_SEARCH_MATCH, |color| Style::new().bg(color)),
            current_search_match: primary_selection
                .map_or(MONOCHROME_CURRENT_SEARCH_MATCH, |color| {
                    Style::new().bg(color)
                }),
            ..self
        }
    }

    /// The colors of git and of `delta` by default, for a dark background.
    pub fn dark() -> Self {
        Self {
            colorscheme: Colorscheme::Dark,
            // Colors used by git by default.
            hash: Style::new().fg(Color::Yellow),
            author: Style::new().fg(Color::Green),
            date: Style::new().fg(Color::Blue),
            decoration_punctuation: Style::new().fg(Color::Yellow),
            head: Style::new().fg(Color::Cyan).bold(),
            local_branch: Style::new().fg(Color::Green).bold(),
            remote_branch: Style::new().fg(Color::Red).bold(),
            tag: Style::new().fg(Color::Yellow).bold(),
            file: Style::new().fg(Color::Blue),
            // The line number column never has the background of the modified lines.
            line_number: Style::new().fg(Color::Blue).bg(Color::Reset),
            // Colors used by `delta` by default.
            removed_line_number: Style::new().fg(Color::Indexed(88)).bg(Color::Reset),
            added_line_number: Style::new().fg(Color::Indexed(28)).bg(Color::Reset),
            unchanged_line_number: Style::new()
                .fg(Color::Rgb(0x44, 0x44, 0x44))
                .bg(Color::Reset),
            marker: Style::new().fg(Color::Blue),
            removed_line: Style::new().bg(Color::Rgb(0x3f, 0x00, 0x01)),
            added_line: Style::new().bg(Color::Rgb(0x00, 0x28, 0x00)),
            // The left side is darker than the right one, and a copy is darker than the line it
            // is beside on the left, lighter on the right.
            moved_inside_hunk: MoveStyle::new(
                Color::Rgb(0x00, 0x00, 0x60),
                Color::Rgb(0x4d, 0x4d, 0xff),
            ),
            moved_out_of_hunk: MoveStyle::new(
                Color::Rgb(0x1e, 0x08, 0x38),
                Color::Rgb(0x85, 0x36, 0xe2),
            ),
            moved_into_hunk: MoveStyle::new(
                Color::Rgb(0x00, 0x40, 0x50),
                Color::Rgb(0x1a, 0xd1, 0xff),
            ),
            left_copy: MoveStyle::new(Color::Rgb(0x11, 0x22, 0x27), Color::Rgb(0x00, 0xb9, 0xf0))
                .italic(),
            right_copy: MoveStyle::new(Color::Rgb(0x32, 0x20, 0x4e), Color::Rgb(0x9e, 0x80, 0xcb))
                .italic(),
            removed_word: Style::new().bg(Color::Rgb(0x90, 0x10, 0x11)).bold(),
            added_word: Style::new().bg(Color::Rgb(0x00, 0x60, 0x00)).bold(),
            moved_word: Style::new().bg(Color::Rgb(0x45, 0x45, 0xab)).bold(),
            revision_separator: Style::new().fg(Color::Red),
            error: Style::new().fg(Color::LightRed).bold(),
            dimmed_whitespace: Style::new().fg(Color::DarkGray),
            placeholder: Style::new().fg(Color::DarkGray),
            highlighted_whitespace: Style::new().fg(Color::Red).bold(),
            invisible: Style::new().fg(Color::Red).bold(),
            cursor: Style::new().bg(Color::Indexed(235)),
            cursor_shade: Shade::Lighter,
            review_mode: Style::new().fg(Color::Black).bg(Color::Blue).bold(),
            // Honey.
            search_mode: Style::new()
                .fg(Color::Black)
                .bg(Color::Rgb(0xeb, 0xa9, 0x37))
                .bold(),
            search_match: MONOCHROME_SEARCH_MATCH,
            current_search_match: MONOCHROME_CURRENT_SEARCH_MATCH,
            status_bar: Style::new(),
            status_bar_content: Style::new().fg(Color::Indexed(248)),
            hidden_content: Style::new().fg(Color::Indexed(248)),
            hidden_revisions_separator: Style::new().fg(Color::Rgb(0x5f, 0x87, 0x5f)),
            line_markers: LineMarkers::Blank,
        }
    }

    /// The colors of git, and of `delta` by default for a light background.
    pub fn light() -> Self {
        Self {
            colorscheme: Colorscheme::Light,
            // Colors used by `delta` by default.
            removed_line_number: Style::new().fg(Color::Red).bg(Color::Reset),
            added_line_number: Style::new().fg(Color::Green).bg(Color::Reset),
            unchanged_line_number: Style::new()
                .fg(Color::Rgb(0xdd, 0xdd, 0xdd))
                .bg(Color::Reset),
            removed_line: Style::new().bg(Color::Rgb(0xff, 0xe0, 0xe0)),
            added_line: Style::new().bg(Color::Rgb(0xd0, 0xff, 0xd0)),
            moved_inside_hunk: MoveStyle::new(
                Color::Rgb(0xe0, 0xe0, 0xff),
                Color::Rgb(0x00, 0x00, 0xc0),
            ),
            moved_out_of_hunk: MoveStyle::new(
                Color::Rgb(0xec, 0xe0, 0xff),
                Color::Rgb(0x60, 0x20, 0xc0),
            ),
            moved_into_hunk: MoveStyle::new(
                Color::Rgb(0xd8, 0xf0, 0xff),
                Color::Rgb(0x00, 0x70, 0xa0),
            ),
            left_copy: MoveStyle::new(Color::Rgb(0xe8, 0xf4, 0xf8), Color::Rgb(0x00, 0x90, 0xc0))
                .italic(),
            right_copy: MoveStyle::new(Color::Rgb(0xf2, 0xec, 0xfa), Color::Rgb(0x80, 0x60, 0xb0))
                .italic(),
            removed_word: Style::new().bg(Color::Rgb(0xff, 0xc0, 0xc0)).bold(),
            added_word: Style::new().bg(Color::Rgb(0xa0, 0xef, 0xa0)).bold(),
            moved_word: Style::new().bg(Color::Rgb(0xc0, 0xc0, 0xff)).bold(),
            dimmed_whitespace: Style::new().fg(Color::Indexed(250)),
            placeholder: Style::new().fg(Color::Indexed(250)),
            cursor: Style::new().bg(Color::Indexed(254)),
            cursor_shade: Shade::Darker,
            status_bar: Style::new().bg(Color::Indexed(252)),
            status_bar_content: Style::new().fg(Color::Indexed(240)),
            hidden_content: Style::new().fg(Color::Indexed(240)),
            // The colors of git are the same.
            ..Self::dark()
        }
    }

    /// No color, only the default foreground and background of the terminal. Bold is kept, the row
    /// of the cursor and the mode use reverse video, and the modified lines are marked with signs.
    pub fn monochrome() -> Self {
        Self {
            colorscheme: Colorscheme::Monochrome,
            hash: Style::new(),
            author: Style::new(),
            date: Style::new(),
            decoration_punctuation: Style::new(),
            head: Style::new().bold(),
            local_branch: Style::new().bold(),
            remote_branch: Style::new().bold(),
            tag: Style::new().bold(),
            file: Style::new(),
            line_number: Style::new(),
            removed_line_number: Style::new(),
            added_line_number: Style::new(),
            unchanged_line_number: Style::new(),
            marker: Style::new(),
            removed_line: Style::new(),
            added_line: Style::new(),
            moved_inside_hunk: MONOCHROME_MOVE,
            moved_out_of_hunk: MONOCHROME_MOVE,
            moved_into_hunk: MONOCHROME_MOVE,
            left_copy: MONOCHROME_MOVE,
            right_copy: MONOCHROME_MOVE,
            removed_word: Style::new().underlined(),
            added_word: Style::new().underlined(),
            moved_word: Style::new().underlined(),
            revision_separator: Style::new(),
            error: Style::new().bold(),
            dimmed_whitespace: Style::new(),
            placeholder: Style::new(),
            highlighted_whitespace: Style::new().bold(),
            invisible: Style::new().bold(),
            cursor: Style::new().reversed(),
            // Without background colors, the shade is never used.
            cursor_shade: Shade::Lighter,
            review_mode: Style::new().reversed().bold(),
            search_mode: Style::new().reversed().bold(),
            search_match: MONOCHROME_SEARCH_MATCH,
            current_search_match: MONOCHROME_CURRENT_SEARCH_MATCH,
            status_bar: Style::new(),
            status_bar_content: Style::new(),
            hidden_content: Style::new().dim(),
            // Unlike the other separation lines, which are neither bold nor dim.
            hidden_revisions_separator: Style::new().bold(),
            line_markers: LineMarkers::Signs,
        }
    }

    /// The theme of `colorscheme`, or if it is unset, the one matching the background of the
    /// terminal returned by `detect` (dark if it cannot be detected).
    fn from_colorscheme(
        colorscheme: Option<Colorscheme>,
        detect: impl FnOnce() -> Option<Background>,
    ) -> Self {
        match colorscheme {
            Some(Colorscheme::Light) => Self::light(),
            Some(Colorscheme::Dark) => Self::dark(),
            Some(Colorscheme::Monochrome) => Self::monochrome(),
            None => match detect() {
                Some(Background::Light) => Self::light(),
                Some(Background::Dark) | None => Self::dark(),
            },
        }
    }

    /// The theme for `--color=color_mode`:
    /// - monochrome if `color_mode` is `never`, or `auto` with a `Disabled` `environment`
    /// - otherwise [`from_colorscheme()`](Self::from_colorscheme)
    pub fn from_color_mode_and_colorscheme(
        color_mode: ColorChoice,
        environment: ColorEnvironment,
        colorscheme: Option<Colorscheme>,
        detect: impl FnOnce() -> Option<Background>,
    ) -> Self {
        match (color_mode, environment) {
            (ColorChoice::Never, _) | (ColorChoice::Auto, ColorEnvironment::Disabled) => {
                Self::monochrome()
            }
            (ColorChoice::Auto, ColorEnvironment::Allowed) | (ColorChoice::Always, _) => {
                Self::from_colorscheme(colorscheme, detect)
            }
        }
    }
}

/// The background color of the terminal, if it can be detected.
pub fn detect() -> Option<Background> {
    match terminal_colorsaurus::theme_mode(QueryOptions::default()).ok()? {
        ThemeMode::Light => Some(Background::Light),
        ThemeMode::Dark => Some(Background::Dark),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Differs from monochrome and from the dark theme used when the background is undetected.
    const COLORED: Option<Colorscheme> = Some(Colorscheme::Light);

    #[test]
    fn shades_are_lighter_or_darker_by_the_same_step_on_each_channel() {
        let color = Color::Rgb(0x10, 0x80, 0xf0);
        assert_eq!(Shade::Lighter.of(color), Some(Color::Rgb(0x30, 0xa0, 0xff)));
        assert_eq!(Shade::Darker.of(color), Some(Color::Rgb(0x00, 0x60, 0xd0)));
        assert_eq!(Shade::Lighter.of(Color::Indexed(1)), None);
    }

    #[test]
    fn colorscheme_is_used_without_detecting_the_background() {
        assert_eq!(
            Theme::from_colorscheme(Some(Colorscheme::Light), || panic!(
                "the background is detected"
            )),
            Theme::light()
        );
        assert_eq!(
            Theme::from_colorscheme(Some(Colorscheme::Dark), || panic!(
                "the background is detected"
            )),
            Theme::dark()
        );
        assert_eq!(
            Theme::from_colorscheme(Some(Colorscheme::Monochrome), || panic!(
                "the background is detected"
            )),
            Theme::monochrome()
        );
    }

    #[test]
    fn unset_colorscheme_uses_the_background_of_the_terminal() {
        assert_eq!(
            Theme::from_colorscheme(None, || Some(Background::Light)),
            Theme::light()
        );
        assert_eq!(
            Theme::from_colorscheme(None, || Some(Background::Dark)),
            Theme::dark()
        );
    }

    #[test]
    fn theme_is_dark_if_the_background_cannot_be_detected() {
        assert_eq!(Theme::from_colorscheme(None, || None), Theme::dark());
    }

    #[test]
    fn never_color_is_monochrome_whatever_the_colorscheme() {
        [
            None,
            Some(Colorscheme::Light),
            Some(Colorscheme::Dark),
            Some(Colorscheme::Monochrome),
        ]
        .into_iter()
        .for_each(|colorscheme| {
            assert_eq!(
                Theme::from_color_mode_and_colorscheme(
                    ColorChoice::Never,
                    ColorEnvironment::Allowed,
                    colorscheme,
                    || panic!("the background is detected")
                ),
                Theme::monochrome(),
                "{colorscheme:?}"
            );
        });
    }

    #[test]
    fn auto_color_uses_the_colorscheme_and_the_background_of_the_terminal() {
        let allowed = ColorEnvironment::Allowed;
        assert_eq!(
            Theme::from_color_mode_and_colorscheme(ColorChoice::Auto, allowed, COLORED, || panic!(
                "the background is detected"
            )),
            Theme::light()
        );
        assert_eq!(
            Theme::from_color_mode_and_colorscheme(ColorChoice::Auto, allowed, None, || Some(
                Background::Light
            )),
            Theme::light()
        );
    }

    #[test]
    fn auto_color_is_monochrome_if_the_environment_disables_the_colors() {
        assert_eq!(
            Theme::from_color_mode_and_colorscheme(
                ColorChoice::Auto,
                ColorEnvironment::Disabled,
                COLORED,
                || panic!("the background is detected")
            ),
            Theme::monochrome()
        );
    }

    #[test]
    fn always_color_ignores_the_environment() {
        let disabled = ColorEnvironment::Disabled;
        assert_eq!(
            Theme::from_color_mode_and_colorscheme(
                ColorChoice::Always,
                disabled,
                COLORED,
                || panic!("the background is detected")
            ),
            Theme::light()
        );
        assert_eq!(
            Theme::from_color_mode_and_colorscheme(ColorChoice::Always, disabled, None, || Some(
                Background::Light
            )),
            Theme::light()
        );
    }
}
