//! The syntax colors of the files, with the grammars, queries and themes of helix (see
//! `reedi-highlight`).

use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::iter;
use std::ops::Range;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::sync::mpsc::Receiver;
use std::thread;

use gix::bstr::BString;
use gix::bstr::ByteSlice;
use ratatui::style::Color;
use reedi_highlight::grammar;
use reedi_highlight::grammar::BuildError;
use reedi_highlight::grammar::BuildStatus;
#[cfg(feature = "network")]
use reedi_highlight::grammar::FetchStatus;
use reedi_highlight::grammar::GrammarConfiguration;
use reedi_highlight::runtime::Runtime;
use reedi_highlight::syntax;
use reedi_highlight::syntax::Context;
use reedi_highlight::syntax::Language;
use reedi_highlight::syntax::Loader;
use reedi_highlight::syntax::ParsedText;
use reedi_highlight::theme;
use reedi_highlight::theme::ThemeError;
use reediif::model::FileChange;
use reediif::model::FileDiff;
use reediif::model::LineKind;

use crate::config;
use crate::config::APPLICATION_DIRECTORY;
use crate::config::Colorscheme;
use crate::config::SyntaxTheme;

/// The theme of the syntax colors on a dark background, unless another one is chosen.
const DEFAULT_DARK_THEME: &str = "monokai";
/// The theme of the syntax colors on a light background, unless another one is chosen.
const DEFAULT_LIGHT_THEME: &str = "github_light";

const RUNTIME_DIRECTORY: &str = "runtime";

/// The prefixes of the lines of a doctest, in a string.
const DOCTEST_PREFIXES: [&str; 2] = [">>>", "..."];

/// The runtime directories: the grammars, queries and themes are written to
/// `$XDG_DATA_HOME/reedi/runtime`, and those of `$XDG_CONFIG_HOME/reedi/runtime` replace them,
/// if both directories can be located.
pub fn runtime() -> Option<Runtime> {
    let data_home = config::base_directory("XDG_DATA_HOME", ".local/share")?;
    let config_home = config::config_home()?;
    Some(Runtime {
        data_directory: data_home
            .join(APPLICATION_DIRECTORY)
            .join(RUNTIME_DIRECTORY),
        user_directory: config_home
            .join(APPLICATION_DIRECTORY)
            .join(RUNTIME_DIRECTORY),
    })
}

/// The theme of the syntax colors set by `syntax-theme` is unknown.
#[derive(Debug)]
pub struct UnknownThemeError(pub ThemeError);

impl fmt::Display for UnknownThemeError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "invalid `syntax-theme`: {}", self.0)
    }
}

impl std::error::Error for UnknownThemeError {}

/// The theme of the syntax colors, in the helix config file, read like helix does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelixTheme {
    Single(String),
    Pair { dark: String, light: String },
}

/// The `theme` of `$XDG_CONFIG_HOME/helix/config.toml`, if it is set.
pub fn helix_theme() -> Option<HelixTheme> {
    let path = config::config_home()?.join("helix").join("config.toml");
    let config: toml::Table = toml::from_str(&fs::read_to_string(path).ok()?).ok()?;
    match config.get("theme")? {
        toml::Value::String(name) => Some(HelixTheme::Single(name.clone())),
        toml::Value::Table(table) => {
            let name = |key| Some(table.get(key)?.as_str()?.to_string());
            Some(HelixTheme::Pair {
                dark: name("dark")?,
                light: name("light")?,
            })
        }
        _ => None,
    }
}

/// Whether `color` is a dark background, `None` if it isn't an RGB color.
fn is_dark(color: theme::Color) -> Option<bool> {
    match color {
        // Relative luminance, as in sRGB.
        theme::Color::Rgb(r, g, b) => {
            let luminance = 0.2126 * f64::from(r) + 0.7152 * f64::from(g) + 0.0722 * f64::from(b);
            Some(luminance < 128.0)
        }
        _ => None,
    }
}

/// The theme of the syntax colors for the reedi `colorscheme`, `None` for the monochrome one:
/// - the `syntax-theme` setting (`setting`), failing if no theme has its name
/// - otherwise, `helix_theme`, if a theme has its name; a single name is used only if the
///   background of its theme matches `colorscheme` (or if it has no RGB background)
/// - otherwise, `monokai` (dark) or `github_light` (light)
pub fn theme(
    setting: Option<&SyntaxTheme>,
    colorscheme: Colorscheme,
    helix_theme: impl FnOnce() -> Option<HelixTheme>,
    loader: &theme::Loader,
) -> Result<Option<theme::Theme>, UnknownThemeError> {
    let dark = match colorscheme {
        Colorscheme::Monochrome => return Ok(None),
        Colorscheme::Dark => true,
        Colorscheme::Light => false,
    };
    let of_background = |dark_name: &str, light_name: &str| {
        if dark {
            dark_name.to_string()
        } else {
            light_name.to_string()
        }
    };
    if let Some(setting) = setting {
        let name = match setting {
            SyntaxTheme::Single(name) => name.clone(),
            SyntaxTheme::Pair { dark, light } => of_background(dark, light),
        };
        return loader.load(&name).map(Some).map_err(UnknownThemeError);
    }
    let from_helix = helix_theme().and_then(|helix_theme| match helix_theme {
        HelixTheme::Single(name) => loader.load(&name).ok().filter(|theme| {
            theme
                .background()
                .and_then(is_dark)
                .is_none_or(|is| is == dark)
        }),
        HelixTheme::Pair { dark, light } => loader.load(&of_background(&dark, &light)).ok(),
    });
    match from_helix {
        Some(theme) => Ok(Some(theme)),
        None => loader
            .load(&of_background(DEFAULT_DARK_THEME, DEFAULT_LIGHT_THEME))
            .map(Some)
            .map_err(UnknownThemeError),
    }
}

/// The loader of the themes of `$XDG_CONFIG_HOME/reedi/themes` (next to the user directory of
/// `runtime`), then of the data directory of `runtime`.
pub fn theme_loader(runtime: &Runtime) -> theme::Loader {
    let user_directory = runtime
        .user_directory
        .parent()
        .map_or_else(|| runtime.user_directory.clone(), Path::to_path_buf);
    theme::Loader::new(&[user_directory, runtime.data_directory.clone()])
}

/// The syntax colors of the lines of a version of a file: for each line, the byte ranges of the
/// line (without its newline) that have a color, sorted.
pub type LinesColors = Vec<Vec<(Range<usize>, Color)>>;

/// A version of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Version {
    /// Before the commit.
    Before,
    /// After the commit.
    After,
}

/// The syntax colors of the versions of a file. A version without colors has no lines.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FileColors {
    pub before: LinesColors,
    pub after: LinesColors,
}

impl FileColors {
    /// Whether none of its lines has colors.
    pub fn is_empty(&self) -> bool {
        self.before.iter().chain(&self.after).all(Vec::is_empty)
    }

    /// The colors of the line `number` (starting at 1) of `version`, empty if it has none.
    pub fn line(&self, version: Version, number: usize) -> &[(Range<usize>, Color)] {
        let lines = match version {
            Version::Before => &self.before,
            Version::After => &self.after,
        };
        number
            .checked_sub(1)
            .and_then(|index| lines.get(index))
            .map_or(&[], Vec::as_slice)
    }
}

/// What the syntax is computed with.
#[derive(Debug)]
pub struct Highlighting {
    loader: Loader,
    /// The theme of the syntax colors, if they are computed.
    theme: Option<theme::Theme>,
    runtime: Runtime,
}

impl Highlighting {
    /// The highlighting of the languages whose grammars are built in `runtime`, with the colors
    /// of `theme`, if any (otherwise without colors). `None` if the languages cannot be read.
    pub fn new(runtime: Runtime, theme: Option<theme::Theme>) -> Option<Self> {
        let scopes = theme
            .as_ref()
            .map_or_else(Vec::new, |theme| theme.scopes().to_vec());
        let loader = Loader::new(runtime.clone(), scopes).ok()?;
        Some(Self { loader, theme, runtime })
    }

    /// The grammars of the languages of the versions of `files` that are not built.
    pub fn missing_grammars<'a>(
        &self,
        files: impl IntoIterator<Item = &'a FileDiff>,
    ) -> BTreeSet<String> {
        files
            .into_iter()
            .flat_map(|file| self.grammars(file))
            .filter(|grammar| !grammar::is_built(&self.runtime, grammar))
            .collect()
    }

    /// The grammars of the languages of the versions of `file`, if they are detected.
    pub fn grammars(&self, file: &FileDiff) -> BTreeSet<String> {
        self.languages(file)
            .into_iter()
            .map(|language| self.loader.language(language).grammar_name().to_string())
            .collect()
    }

    /// The languages of the versions of `file`, if they are detected.
    fn languages(&self, file: &FileDiff) -> BTreeSet<Language> {
        [
            (before_path(file), &file.texts.before),
            (&file.path, &file.texts.after),
        ]
        .into_iter()
        .filter_map(|(path, text)| self.language(path, text.as_deref()?))
        .collect()
    }

    /// The language of `text`, the content of the file at `path` (relative to the root of the
    /// repository), if it is detected.
    fn language(&self, path: &[u8], text: &str) -> Option<Language> {
        // The languages are detected from absolute paths.
        let path = PathBuf::from("/").join(path.to_str_lossy().as_ref());
        self.loader.language_for_file(&path, text)
    }

    /// The loader of the languages.
    pub fn loader(&self) -> &Loader {
        &self.loader
    }

    /// By line of `text`, whose parse is `parsed`, whether it joins the next line, as lines of a
    /// statement or of a paragraph (see `joins()`).
    pub fn text_joins(&self, parsed: &ParsedText, text: &str) -> Vec<bool> {
        self.joins(parsed, &line_starts(text), text)
    }

    /// Parse the versions of `file`.
    fn parse(&self, file: &FileDiff) -> ParsedFile {
        let mut missing_grammars = BTreeSet::new();
        let mut version = |path: &[u8], text: &Option<String>| {
            let text = text.as_deref()?;
            let language = self.language(path, text)?;
            let parsed = syntax::parse(text, language, &self.loader, &mut missing_grammars).ok()?;
            Some(ParsedVersion { parsed, line_starts: line_starts(text) })
        };
        let before = version(before_path(file), &file.texts.before);
        let after = version(&file.path, &file.texts.after);
        ParsedFile { before, after, missing_grammars }
    }

    /// The syntax of the lines of `file`, whose versions are parsed whole: all the lines get colors,
    /// since `+` displays more lines around the hunks, unless there is no theme. The parsed versions
    /// are not kept.
    pub fn file_syntax(&self, file: &FileDiff) -> FileSyntax {
        let parsed = self.parse(file);
        let colors = |version: Version| {
            let (parsed_version, text) = match version {
                Version::Before => (&parsed.before, &file.texts.before),
                Version::After => (&parsed.after, &file.texts.after),
            };
            let (Some(parsed_version), Some(text), Some(theme)) =
                (parsed_version, text, &self.theme)
            else {
                return Vec::new();
            };
            let lines_count = parsed_version.line_starts.len();
            let mut lines = vec![Vec::new(); lines_count];
            self.color_lines(parsed_version, text, theme, 1..lines_count + 1, &mut lines);
            lines
        };
        let ignored_lens = file
            .hunks
            .iter()
            .map(|hunk| {
                hunk.lines
                    .iter()
                    .zip(hunk.line_numbers())
                    .map(|(line, numbers)| {
                        let (parsed_version, number) = match line.kind {
                            LineKind::Removed => (&parsed.before, numbers.before),
                            LineKind::Unchanged | LineKind::Added => (&parsed.after, numbers.after),
                        };
                        let line_start = parsed_version.as_ref().zip(number).and_then(
                            |(parsed_version, number)| parsed_version.line_starts.get(number - 1),
                        );
                        match (parsed_version, line_start) {
                            (Some(parsed_version), Some(&line_start)) => {
                                ignored_len(&parsed_version.parsed, &line.text, line_start)
                            }
                            _ => 0,
                        }
                    })
                    .collect()
            })
            .collect();
        FileSyntax {
            colors: FileColors {
                before: colors(Version::Before),
                after: colors(Version::After),
            },
            ignored_lens,
            missing_grammars: parsed.missing_grammars,
        }
    }

    /// By line of `text`, whose parse is `parsed`, whether it joins the next line: both are lines
    /// of a statement, of a paragraph of comments or of a string, or of a paragraph captured as a
    /// statement (like in Markdown). A line never joins a blank line. Outside comments and
    /// strings, it never joins the first line of a statement (like a block's header and its
    /// body), nor the line after the end of a statement.
    fn joins(&self, parsed: &ParsedText, line_starts: &[usize], text: &str) -> Vec<bool> {
        let lines = lines(text, line_starts);
        let is_blank: Vec<_> = lines
            .iter()
            .zip(line_starts)
            .map(|(line, &line_start)| {
                line[ignored_len(parsed, line, line_start)..]
                    .trim()
                    .is_empty()
            })
            .collect();
        let statement_joins = statement_joins(text, &parsed.statements(&self.loader), line_starts);
        let is_prose = |index: usize| {
            let line = lines[index];
            let line_start = line_starts[index];
            let start_prose = |line_start: usize, line: &str| {
                let indentation_len = line.len() - line.trim_start().len();
                parsed.prose_at(line_start + indentation_len)
            };
            let next_line_prose = start_prose(line_starts[index + 1], lines[index + 1]);
            let is_comment = |prose: &Option<(Context, Range<usize>)>| {
                prose
                    .as_ref()
                    .is_some_and(|(context, _)| *context == Context::Comment)
            };
            // The line break and the start of the next line are in the same comment or string (a
            // line comment can end with the line break), or both lines start in a comment.
            let break_prose = parsed.prose_at(line_start + line.len());
            break_prose.is_some() && break_prose == next_line_prose
                || is_comment(&start_prose(line_start, line)) && is_comment(&next_line_prose)
        };
        (0..lines.len())
            .map(|index| {
                index + 1 < lines.len()
                    && !is_blank[index]
                    && !is_blank[index + 1]
                    && (statement_joins[index] || is_prose(index))
            })
            .collect()
    }

    /// Set, in `lines`, the syntax colors of `theme` of the lines `numbers` (starting at 1) of
    /// `text`, whose parse is `parsed`.
    fn color_lines(
        &self,
        parsed: &ParsedVersion,
        text: &str,
        theme: &theme::Theme,
        numbers: Range<usize>,
        lines: &mut LinesColors,
    ) {
        let line_start =
            |index: usize| parsed.line_starts.get(index).copied().unwrap_or(text.len());
        let indexes = numbers.start - 1..(numbers.end - 1).min(parsed.line_starts.len());
        let range = line_start(indexes.start)..line_start(indexes.end);
        let mut spans = parsed
            .parsed
            .foreground_spans(text, range, &self.loader, theme)
            .into_iter()
            .peekable();
        for index in indexes {
            let start = line_start(index);
            let next_start = line_start(index + 1);
            let end = start + text[start..next_start].trim_end_matches('\n').len();
            let colors = &mut lines[index];
            while let Some(span) = spans.peek() {
                if span.range.start >= end {
                    break;
                }
                let range = span.range.start.max(start)..span.range.end.min(end);
                if !range.is_empty() {
                    colors.push((range.start - start..range.end - start, color(span.color)));
                }
                // A span continuing on the next line is kept for it.
                if span.range.end > next_start {
                    break;
                }
                spans.next();
            }
        }
    }
}

/// The byte offset of the start of each line of `text`.
fn line_starts(text: &str) -> Vec<usize> {
    iter::once(0)
        .chain(text.match_indices('\n').map(|(index, _)| index + 1))
        .collect()
}

/// The lines of `text`, starting at the bytes `line_starts`, without their `\n`.
fn lines<'a>(text: &'a str, line_starts: &[usize]) -> Vec<&'a str> {
    line_starts
        .iter()
        .zip(line_starts.iter().skip(1).copied().chain([text.len()]))
        .map(|(&start, end)| text[start..end].trim_end_matches('\n'))
        .collect()
}

/// By line of `text`, whose lines start at the bytes `line_starts`, whether it joins the next line
/// as a line of one of the `statements` (bytes) spanning both, unless the next line starts a
/// statement, or the line ends one.
fn statement_joins(text: &str, statements: &[Range<usize>], line_starts: &[usize]) -> Vec<bool> {
    let row = |byte: usize| line_starts.partition_point(|&start| start <= byte) - 1;
    let rows: Vec<_> = statements
        .iter()
        .map(|statement| {
            // Some grammars include the whitespace around a node in it.
            let statement_text = &text[statement.clone()];
            let start = statement.end - statement_text.trim_start().len();
            let end = statement.start + statement_text.trim_end().len();
            row(start)..row(end.saturating_sub(1).max(start))
        })
        .collect();
    let mut joins = vec![false; line_starts.len()];
    for rows in &rows {
        joins[rows.clone()].fill(true);
    }
    for rows in &rows {
        if let Some(line_index) = rows.start.checked_sub(1) {
            joins[line_index] = false;
        }
        joins[rows.end] = false;
    }
    joins
}

/// Length of the start of `line`, starting at the byte `line_start` of the text of `parsed`, that
/// the move detection ignores (see [`FileSyntax::ignored_lens`]).
fn ignored_len(parsed: &ParsedText, line: &str, line_start: usize) -> usize {
    let rest = line.trim_start();
    let indentation_len = line.len() - rest.len();
    let prefix_len = match parsed.context_at(line_start + indentation_len) {
        Context::Comment => rest
            .find(|c: char| c.is_alphanumeric() || c.is_whitespace())
            .unwrap_or(rest.len()),
        Context::String => DOCTEST_PREFIXES
            .iter()
            .find(|prefix| rest.starts_with(*prefix))
            .map_or(0, |prefix| prefix.len()),
        Context::Code => 0,
    };
    indentation_len + prefix_len
}

/// A version of a file, parsed.
struct ParsedVersion {
    parsed: ParsedText,
    /// The byte offset of the start of each line of the version.
    line_starts: Vec<usize>,
}

/// The versions of a file, parsed. A version is `None` if it doesn't exist, or if its language is
/// unknown, its grammar isn't built, or it cannot be parsed.
struct ParsedFile {
    before: Option<ParsedVersion>,
    after: Option<ParsedVersion>,
    /// The grammars the parse of the versions needed that can't be loaded (see
    /// [`syntax::parse()`]).
    missing_grammars: BTreeSet<String>,
}

/// The path of `file` before the commit.
fn before_path(file: &FileDiff) -> &BString {
    match &file.change {
        FileChange::Renamed { from } => from,
        _ => &file.path,
    }
}

/// A value of each revision, computed in the background: the value of a revision is replaced when
/// it is computed again (after a grammar is built).
#[derive(Debug)]
pub struct PerRevision<T: ?Sized> {
    /// By revision, its value, once computed.
    revisions: Vec<Mutex<Option<Arc<T>>>>,
}

impl<T: ?Sized> PerRevision<T> {
    /// No value computed yet for `revisions_count` revisions.
    pub fn new(revisions_count: usize) -> Self {
        Self {
            revisions: (0..revisions_count).map(|_| Mutex::new(None)).collect(),
        }
    }

    /// The value of the revision `revision_index`, if it is computed.
    pub fn get(&self, revision_index: usize) -> Option<Arc<T>> {
        self.revisions
            .get(revision_index)?
            .lock()
            .expect("no thread panics while holding the lock")
            .clone()
    }

    /// Replace the value of the revision `revision_index`.
    pub fn set(&self, revision_index: usize, value: Arc<T>) {
        *self.revisions[revision_index]
            .lock()
            .expect("no thread panics while holding the lock") = Some(value);
    }
}

/// What the parse of the versions of a file gives for its lines.
#[derive(Debug, Clone, Default)]
pub struct FileSyntax {
    pub colors: FileColors,
    /// By hunk and line, the length of the start of the line that the move detection ignores: the
    /// punctuation starting a comment line, or a doctest prefix starting a line of a string, with
    /// the indentation before it (0 for the other lines, and those of a version not parsed).
    pub ignored_lens: Vec<Vec<usize>>,
    /// The grammars the parse of the versions needed that can't be loaded: the syntax is computed
    /// again for them once they are built.
    pub missing_grammars: BTreeSet<String>,
}

/// By displayed file, hunk and line of a revision, the length of the start of the line that the
/// move detection ignores (see [`FileSyntax::ignored_lens`]).
pub type IgnoredLens = Vec<Vec<Vec<usize>>>;

/// What the parse of the displayed files of a revision gives.
#[derive(Debug, Default)]
pub struct RevisionSyntax {
    /// By displayed file, the syntax colors of its lines.
    pub colors: Vec<FileColors>,
    /// The ignored starts of the lines, once each displayed file is parsed or known to have no
    /// grammar.
    pub ignored_lens: Option<Arc<IgnoredLens>>,
    /// By displayed file, see [`FileSyntax::missing_grammars`].
    pub missing_grammars: Vec<BTreeSet<String>>,
}

/// The syntax of the displayed files of each revision.
pub type RevisionsSyntax = PerRevision<RevisionSyntax>;

/// What the syntax is computed with, from the settings.
#[derive(Debug, Clone)]
pub struct SyntaxSettings {
    pub runtime: Runtime,
    /// The theme of the syntax colors, if they are displayed: without it, the files are parsed
    /// only for the moved lines.
    pub theme: Option<theme::Theme>,
    /// Whether the missing grammars are fetched and built in the background (`build-grammars`).
    pub build_grammars: bool,
}

/// What happened to the grammars built in the background (see [`build_in_background()`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildEvent {
    /// A grammar is built: the syntax of its language can be computed.
    Built { grammar_id: String },
    /// The C/C++ compiler cannot be run: no grammar is built.
    MissingCompiler(String),
    /// The sources of the grammar cannot be fetched (but for an unreachable network), or it
    /// cannot be built.
    Failed { grammar_id: String, error: String },
    /// A grammar is not built, silently: the network is unreachable, or its sources are missing
    /// without the `network` feature.
    NotBuilt { grammar_id: String },
    /// All the grammars are processed; no event follows.
    Finished,
}

/// Fetches (with the `network` feature) and builds the grammars `grammar_ids` in a thread, which
/// sends what happens to them. Without a C/C++ compiler, nothing is fetched.
pub fn build_in_background(
    runtime: Runtime,
    grammar_ids: BTreeSet<String>,
) -> Receiver<BuildEvent> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        if let Err(BuildError::NoCompiler(error)) = grammar::check_compiler() {
            // reedi may have stopped receiving.
            let _ = sender.send(BuildEvent::MissingCompiler(error));
            let _ = sender.send(BuildEvent::Finished);
            return;
        }
        let grammars: Vec<_> = grammar::grammar_configs()
            .into_iter()
            .filter(|grammar| grammar_ids.contains(&grammar.grammar_id))
            .collect();
        grammar::run_parallel(&grammars, |grammar| {
            // reedi may have stopped receiving.
            let _ = sender.send(fetch_and_build(&runtime, grammar));
        });
        let _ = sender.send(BuildEvent::Finished);
    });
    receiver
}

/// Fetches (with the `network` feature) and builds `grammar`, and returns what happened (see
/// [`build_in_background()`]).
fn fetch_and_build(runtime: &Runtime, grammar: &GrammarConfiguration) -> BuildEvent {
    let grammar_id = grammar.grammar_id.clone();
    let failed = |error: &dyn fmt::Display| BuildEvent::Failed {
        grammar_id: grammar.grammar_id.clone(),
        error: error.to_string(),
    };
    #[cfg(feature = "network")]
    match grammar::fetch_grammar(runtime, grammar) {
        Ok(_) => {}
        Err(grammar::FetchError::Unreachable(_)) => return BuildEvent::NotBuilt { grammar_id },
        Err(error) => return failed(&error),
    }
    match grammar::build_grammar(runtime, grammar) {
        Ok(_) => BuildEvent::Built { grammar_id },
        Err(BuildError::NoCompiler(error)) => BuildEvent::MissingCompiler(error),
        // The sources are put by hand without the `network` feature.
        Err(BuildError::NoSources(_)) if !cfg!(feature = "network") => {
            BuildEvent::NotBuilt { grammar_id }
        }
        Err(error) => failed(&error),
    }
}

/// The terminal color of the helix color `color`.
fn color(color: theme::Color) -> Color {
    match color {
        theme::Color::Reset => Color::Reset,
        theme::Color::Black => Color::Black,
        theme::Color::Red => Color::Red,
        theme::Color::Green => Color::Green,
        theme::Color::Yellow => Color::Yellow,
        theme::Color::Blue => Color::Blue,
        theme::Color::Magenta => Color::Magenta,
        theme::Color::Cyan => Color::Cyan,
        // Helix's gray is the bright black of the terminal, and its light gray the white.
        theme::Color::Gray => Color::DarkGray,
        theme::Color::LightRed => Color::LightRed,
        theme::Color::LightGreen => Color::LightGreen,
        theme::Color::LightYellow => Color::LightYellow,
        theme::Color::LightBlue => Color::LightBlue,
        theme::Color::LightMagenta => Color::LightMagenta,
        theme::Color::LightCyan => Color::LightCyan,
        theme::Color::LightGray => Color::Gray,
        theme::Color::White => Color::White,
        theme::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
        theme::Color::Indexed(index) => Color::Indexed(index),
    }
}

/// Some grammars cannot be fetched or built.
#[derive(Debug)]
pub struct GrammarsError {
    /// What failed: `fetch`, `build`.
    pub action: &'static str,
    pub failures_count: usize,
}

impl fmt::Display for GrammarsError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "{} grammars failed to {}",
            self.failures_count, self.action
        )
    }
}

impl std::error::Error for GrammarsError {}

/// Runs `job` on each grammar, printing which one starts as `<progressive> (<n>/<count>): <id>`,
/// then a summary of the results (`describe` names the status of a success), then each failure.
fn run_on_grammars<Status: Send, Error: fmt::Display + Send>(
    progressive: &str,
    action: &'static str,
    job: impl Fn(&GrammarConfiguration) -> Result<Status, Error> + Sync,
    describe: impl Fn(&Status) -> &'static str,
) -> Result<(), GrammarsError> {
    let grammars = grammar::grammar_configs();
    let total = grammars.len();
    let started_count = AtomicUsize::new(0);
    println!("{progressive} {total} grammars");
    let results = grammar::run_parallel(&grammars, |grammar| {
        let current = started_count.fetch_add(1, Ordering::Relaxed) + 1;
        println!(
            "{progressive} grammars ({current}/{total}): {}",
            grammar.grammar_id
        );
        job(grammar)
    });
    let mut statuses_counts: Vec<(&str, usize)> = Vec::new();
    let mut failures = Vec::new();
    for (grammar_id, result) in results {
        match result {
            Ok(status) => {
                let description = describe(&status);
                match statuses_counts
                    .iter_mut()
                    .find(|(other, _)| *other == description)
                {
                    Some((_, count)) => *count += 1,
                    None => statuses_counts.push((description, 1)),
                }
            }
            Err(error) => failures.push((grammar_id, error)),
        }
    }
    for (description, count) in statuses_counts {
        println!("{count} grammars {description}");
    }
    if failures.is_empty() {
        return Ok(());
    }
    failures.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
    let failures_count = failures.len();
    for (i, (grammar_id, error)) in failures.into_iter().enumerate() {
        println!("Failure {}/{failures_count}: {grammar_id} {error}", i + 1);
    }
    Err(GrammarsError { action, failures_count })
}

/// Writes the built-in queries and themes to `runtime`, then fetches the sources of all the
/// grammars, printing the progress and the failures.
#[cfg(feature = "network")]
pub fn fetch_grammars(runtime: &Runtime) -> Result<(), Box<dyn std::error::Error>> {
    runtime.write_built_in_files()?;
    run_on_grammars(
        "Fetching",
        "fetch",
        |grammar| grammar::fetch_grammar(runtime, grammar),
        |status| match status {
            FetchStatus::GitUpToDate => "up to date",
            FetchStatus::GitUpdated { .. } => "updated",
        },
    )?;
    Ok(())
}

/// Fails, explaining how to put the sources of the grammars in `runtime` by hand, since this
/// reedi cannot fetch them.
#[cfg(not(feature = "network"))]
pub fn fetch_grammars(runtime: &Runtime) -> Result<(), Box<dyn std::error::Error>> {
    Err(format!(
        "this reedi is built without the `network` feature, so it cannot fetch the grammars: put \
         the sources of each grammar in {}, then run `reedi --grammar build`",
        grammar::sources_directory(runtime, "<grammar>").display()
    )
    .into())
}

/// Writes the built-in queries and themes to `runtime`, then builds all the grammars from their
/// sources, printing the progress and the failures.
pub fn build_grammars(runtime: &Runtime) -> Result<(), Box<dyn std::error::Error>> {
    runtime.write_built_in_files()?;
    run_on_grammars(
        "Building",
        "build",
        |grammar| grammar::build_grammar(runtime, grammar),
        |status| match status {
            BuildStatus::AlreadyBuilt => "already built",
            BuildStatus::Built => "built now",
        },
    )?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use reedi_highlight::test_support::runtime_in;
    use reedi_highlight::test_support::rust_grammar;
    use reediif::model::Hunk;
    use reediif::model::Texts;
    use reediif::test_support::line;
    use reediif::test_support::modified;
    use reediif::test_support::unchanged;

    use super::*;

    /// The theme coloring only the keywords (red) and the comments (gray).
    const TEST_THEME: &str = "test";

    /// The backgrounds of the themes written by [`theme_loader_of_test_themes()`], which tell them
    /// apart.
    const DARK: theme::Color = theme::Color::Rgb(0x10, 0x10, 0x10);
    const OTHER_DARK: theme::Color = theme::Color::Rgb(0x20, 0x20, 0x20);
    const LIGHT: theme::Color = theme::Color::Rgb(0xf0, 0xf0, 0xf0);
    const OTHER_LIGHT: theme::Color = theme::Color::Rgb(0xe0, 0xe0, 0xe0);

    /// The test themes other than the default ones (see [`theme_loader_of_test_themes()`]).
    const NIGHT: &str = "night";
    const DAY: &str = "day";
    const PLAIN: &str = "plain";
    /// The name of no theme.
    const MISSING: &str = "missing";

    /// A Rust file, and a line of Rust whose first 2 bytes are a keyword.
    const RUST_PATH: &str = "src/main.rs";
    const RUST_FUNCTION: &str = "fn a() {}\n";

    /// A loader of themes written in `directory`: the default ones (`monokai`, dark, and
    /// `github_light`, light), `night` (dark), `day` (light), and `plain` (without background).
    fn theme_loader_of_test_themes(directory: &Path) -> theme::Loader {
        let themes = directory.join("themes");
        fs::create_dir_all(&themes).unwrap();
        let background = |color: &str| format!("\"ui.background\" = {{ bg = \"{color}\" }}");
        for (name, toml) in [
            (DEFAULT_DARK_THEME, background("#101010")),
            (DEFAULT_LIGHT_THEME, background("#f0f0f0")),
            (NIGHT, background("#202020")),
            (DAY, background("#e0e0e0")),
            (PLAIN, "keyword = \"red\"".to_string()),
        ] {
            fs::write(themes.join(format!("{name}.toml")), toml).unwrap();
        }
        theme::Loader::new(&[directory.to_path_buf()])
    }

    /// The background of the theme chosen by [`theme()`] with these arguments: `None` without
    /// theme, `Some(None)` for a theme without background.
    fn chosen_background(
        setting: Option<&SyntaxTheme>,
        colorscheme: Colorscheme,
        helix_theme: Option<HelixTheme>,
    ) -> Option<Option<theme::Color>> {
        let directory = tempfile::tempdir().unwrap();
        let loader = theme_loader_of_test_themes(directory.path());
        theme(setting, colorscheme, || helix_theme, &loader)
            .unwrap()
            .map(|theme| theme.background())
    }

    fn single(name: &str) -> HelixTheme {
        HelixTheme::Single(name.to_string())
    }

    fn pair() -> HelixTheme {
        HelixTheme::Pair {
            dark: NIGHT.to_string(),
            light: DAY.to_string(),
        }
    }

    #[test]
    fn monochrome_has_no_syntax_colors() {
        let setting = SyntaxTheme::Single(NIGHT.to_string());
        assert_eq!(
            chosen_background(Some(&setting), Colorscheme::Monochrome, Some(pair())),
            None
        );
    }

    #[test]
    fn syntax_theme_setting_comes_first() {
        let setting = SyntaxTheme::Single(NIGHT.to_string());
        // Even on a light background.
        assert_eq!(
            chosen_background(Some(&setting), Colorscheme::Light, Some(pair())),
            Some(Some(OTHER_DARK))
        );
        let setting = SyntaxTheme::Pair {
            dark: NIGHT.to_string(),
            light: DAY.to_string(),
        };
        assert_eq!(
            chosen_background(Some(&setting), Colorscheme::Light, None),
            Some(Some(OTHER_LIGHT))
        );
        assert_eq!(
            chosen_background(Some(&setting), Colorscheme::Dark, None),
            Some(Some(OTHER_DARK))
        );
    }

    #[test]
    fn unknown_syntax_theme_setting_is_an_error() {
        let directory = tempfile::tempdir().unwrap();
        let loader = theme_loader_of_test_themes(directory.path());
        let setting = SyntaxTheme::Single(MISSING.to_string());
        assert!(theme(Some(&setting), Colorscheme::Dark, || None, &loader).is_err());
    }

    #[test]
    fn helix_pair_is_used_for_its_background() {
        assert_eq!(
            chosen_background(None, Colorscheme::Light, Some(pair())),
            Some(Some(OTHER_LIGHT))
        );
        assert_eq!(
            chosen_background(None, Colorscheme::Dark, Some(pair())),
            Some(Some(OTHER_DARK))
        );
    }

    #[test]
    fn helix_single_theme_is_used_only_if_its_background_matches() {
        assert_eq!(
            chosen_background(None, Colorscheme::Dark, Some(single(NIGHT))),
            Some(Some(OTHER_DARK))
        );
        assert_eq!(
            chosen_background(None, Colorscheme::Light, Some(single(NIGHT))),
            Some(Some(LIGHT))
        );
        assert_eq!(
            chosen_background(None, Colorscheme::Light, Some(single(PLAIN))),
            Some(None)
        );
    }

    #[test]
    fn default_themes_are_used_without_other_choice() {
        assert_eq!(
            chosen_background(None, Colorscheme::Dark, None),
            Some(Some(DARK))
        );
        assert_eq!(
            chosen_background(None, Colorscheme::Light, Some(single(MISSING))),
            Some(Some(LIGHT))
        );
    }

    /// A highlighting with a runtime in `directory`, the Rust grammar of the tests, and a theme
    /// coloring only the keywords (red) and the comments (gray).
    pub(crate) fn rust_highlighting(directory: &Path) -> Highlighting {
        let runtime = runtime_in(directory);
        runtime.write_built_in_files().unwrap();
        let themes = directory.join("themes");
        fs::create_dir_all(&themes).unwrap();
        fs::write(
            themes.join(format!("{TEST_THEME}.toml")),
            "keyword = \"red\"\ncomment = \"gray\"",
        )
        .unwrap();
        let theme = theme::Loader::new(&[directory.to_path_buf()])
            .load(TEST_THEME)
            .unwrap();
        let mut highlighting = Highlighting::new(runtime, Some(theme)).unwrap();
        highlighting.loader.set_grammar("rust", rust_grammar());
        highlighting
    }

    /// The file at `path`, whose versions are `before` and `after`, in a single hunk of all their
    /// lines.
    pub(crate) fn file(path: &str, before: Option<&str>, after: Option<&str>) -> FileDiff {
        let lines_count = [before, after]
            .into_iter()
            .flatten()
            .map(|text| text.lines().count())
            .max()
            .unwrap_or(0);
        FileDiff {
            texts: Texts {
                before: before.map(str::to_string),
                after: after.map(str::to_string),
            },
            hunks: vec![unchanged(/* first_line */ 1, lines_count)],
            ..modified(path, Vec::new())
        }
    }

    /// The syntax colors of the lines of `file`, with `highlighting`.
    fn file_colors(highlighting: &Highlighting, file: &FileDiff) -> FileColors {
        highlighting.file_syntax(file).colors
    }

    #[test]
    fn comment_punctuation_and_doctest_prefixes_are_ignored_by_the_move_detection() {
        let directory = tempfile::tempdir().unwrap();
        let highlighting = rust_highlighting(directory.path());
        let lines = ["    /// doc", "#[test]", "let s = \"", ">>> x\";", "// c"];
        let file = FileDiff {
            texts: Texts {
                before: None,
                after: Some(lines.join("\n") + "\n"),
            },
            hunks: vec![Hunk {
                before_first_line: 1,
                after_first_line: 1,
                lines: lines
                    .iter()
                    .map(|text| line(LineKind::Added, text))
                    .collect(),
            }],
            ..modified(RUST_PATH, Vec::new())
        };
        assert_eq!(
            highlighting.file_syntax(&file).ignored_lens,
            [[7, 0, 0, 3, 2]]
        );
    }

    /// The indexes of the lines that join the next line in `joins`.
    fn joined_line_indexes(joins: &[bool]) -> Vec<usize> {
        joins
            .iter()
            .enumerate()
            .filter(|&(_, &joins)| joins)
            .map(|(index, _)| index)
            .collect()
    }

    /// The indexes of the lines of the Rust code `text` that join the next line.
    fn joined_rust_line_indexes(highlighting: &Highlighting, text: &str) -> Vec<usize> {
        let language = highlighting.loader.language_for_name("rust").unwrap();
        let parsed =
            syntax::parse(text, language, &highlighting.loader, &mut BTreeSet::new()).unwrap();
        joined_line_indexes(&highlighting.text_joins(&parsed, text))
    }

    #[test]
    fn lines_of_a_statement_join() {
        let directory = tempfile::tempdir().unwrap();
        let highlighting = rust_highlighting(directory.path());
        let arguments = "fn a() {\n    b(c,\n        d);\n}\n";
        assert_eq!(joined_rust_line_indexes(&highlighting, arguments), [1]);
        let method_chain = "fn a() {\n    b\n        .c();\n}\n";
        assert_eq!(joined_rust_line_indexes(&highlighting, method_chain), [1]);
    }

    #[test]
    fn statements_join_neither_their_block_nor_each_other() {
        let directory = tempfile::tempdir().unwrap();
        let highlighting = rust_highlighting(directory.path());
        let text = "fn a() {\n    b();\n    c();\n}\n";
        assert_eq!(joined_rust_line_indexes(&highlighting, text), []);
        let trailing_expression = "fn a() -> u8 {\n    b\n}\n";
        assert_eq!(
            joined_rust_line_indexes(&highlighting, trailing_expression),
            []
        );
        let strings = "fn a() {\n    \"b\";\n    \"c\";\n}\n";
        assert_eq!(joined_rust_line_indexes(&highlighting, strings), []);
    }

    #[test]
    fn lines_of_a_statement_do_not_join_a_blank_line() {
        let directory = tempfile::tempdir().unwrap();
        let highlighting = rust_highlighting(directory.path());
        let text = "fn a() {\n    b(c,\n\n        d);\n}\n";
        assert_eq!(joined_rust_line_indexes(&highlighting, text), []);
    }

    #[test]
    fn lines_of_a_comment_paragraph_join() {
        let directory = tempfile::tempdir().unwrap();
        let highlighting = rust_highlighting(directory.path());
        // A comment line with only its punctuation separates two paragraphs.
        let text = "// a\n// b\n//\n// c\n";
        assert_eq!(joined_rust_line_indexes(&highlighting, text), [0]);
        let before_code = "fn a() {\n    // b\n    c();\n}\n";
        assert_eq!(joined_rust_line_indexes(&highlighting, before_code), []);
    }

    #[test]
    fn lines_of_a_paragraph_of_a_string_join() {
        let directory = tempfile::tempdir().unwrap();
        let highlighting = rust_highlighting(directory.path());
        let text = "const A: &str = \"a\nb\n\nc\";\n";
        assert_eq!(joined_rust_line_indexes(&highlighting, text), [0]);
    }

    #[test]
    fn colors_of_a_span_over_several_lines_are_split_by_line() {
        let directory = tempfile::tempdir().unwrap();
        let highlighting = rust_highlighting(directory.path());
        let colors = file_colors(
            &highlighting,
            &file(RUST_PATH, None, Some("fn a() {}\n/* b\nc */\n")),
        );
        assert!(colors.before.is_empty());
        assert_eq!(colors.line(Version::After, 1), [(0..2, Color::Red)]);
        assert_eq!(colors.line(Version::After, 2), [(0..4, Color::DarkGray)]);
        assert_eq!(colors.line(Version::After, 3), [(0..4, Color::DarkGray)]);
    }

    #[test]
    fn lines_outside_the_hunks_have_colors_too() {
        let directory = tempfile::tempdir().unwrap();
        let highlighting = rust_highlighting(directory.path());
        let text = RUST_FUNCTION.repeat(3);
        // The second line only.
        let file = FileDiff {
            hunks: vec![unchanged(/* first_line */ 2, /* len */ 1)],
            ..file(RUST_PATH, None, Some(&text))
        };
        let colors = file_colors(&highlighting, &file);
        for number in 1..=3 {
            assert_eq!(colors.line(Version::After, number), [(0..2, Color::Red)]);
        }
    }

    #[test]
    fn each_version_is_highlighted_from_its_own_path() {
        let directory = tempfile::tempdir().unwrap();
        let highlighting = rust_highlighting(directory.path());
        let renamed = FileDiff {
            change: FileChange::Renamed { from: "notes.txt".into() },
            ..file(RUST_PATH, Some(RUST_FUNCTION), Some(RUST_FUNCTION))
        };
        let colors = file_colors(&highlighting, &renamed);
        assert_eq!(colors.line(Version::Before, 1), []);
        assert_eq!(colors.line(Version::After, 1), [(0..2, Color::Red)]);
    }

    #[test]
    fn file_of_an_unknown_language_has_no_colors() {
        let directory = tempfile::tempdir().unwrap();
        let highlighting = rust_highlighting(directory.path());
        let colors = file_colors(
            &highlighting,
            &file("data/palette.xyz", None, Some("fn a\n")),
        );
        assert!(colors.after.is_empty());
    }

    #[test]
    fn missing_grammars_are_those_of_the_detected_languages() {
        let directory = tempfile::tempdir().unwrap();
        let highlighting = rust_highlighting(directory.path());
        let files = [
            file(RUST_PATH, None, Some("")),
            file("scripts/release", Some("#!/usr/bin/env python3\n"), None),
            file("data/palette.xyz", None, Some("")),
        ];
        assert_eq!(
            highlighting.missing_grammars(&files),
            BTreeSet::from(["python".to_string(), "rust".to_string()])
        );
    }

    #[test]
    fn dark_backgrounds_have_a_low_luminance() {
        assert_eq!(is_dark(DARK), Some(true));
        assert_eq!(is_dark(LIGHT), Some(false));
        assert_eq!(is_dark(theme::Color::Black), None);
    }
}
