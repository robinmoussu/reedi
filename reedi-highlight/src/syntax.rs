// Derived from helix helix-core/src/syntax.rs (commit ffcec2ede), by the helix contributors,
// MPL-2.0.

//! The languages, and the syntax colors of a text.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::fmt;
use std::ops::Range;
use std::path::Path;
use std::sync::LazyLock;
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use ropey::Rope;
use tree_house::InjectionLanguageMarker;
pub use tree_house::Language;
use tree_house::LanguageConfig as SyntaxConfig;
use tree_house::LanguageLoader;
use tree_house::highlighter::Highlight;
use tree_house::highlighter::HighlightEvent;
use tree_house::highlighter::Highlighter;
use tree_house::query_iter::QueryIter;
use tree_house::query_iter::QueryIterEvent;
use tree_house::query_iter::QueryLoader;
use tree_house::tree_sitter::Grammar;
use tree_house::tree_sitter::InactiveQueryCursor;
use tree_house::tree_sitter::Query;

use crate::config::Configuration;
use crate::config::FileType;
use crate::config::LanguageConfiguration;
use crate::grammar::LoadError;
use crate::grammar::get_language;
use crate::grammar::load_runtime_file;
use crate::runtime::Runtime;
use crate::theme::Color;
use crate::theme::Theme;

/// The query capturing the statements of a language (see [`STATEMENT_CAPTURE`]). The languages
/// without statements have none.
const STATEMENTS_QUERY_FILE: &str = "statements.scm";
/// The capture of the statements in [`STATEMENTS_QUERY_FILE`], whose other captures are ignored.
const STATEMENT_CAPTURE: &str = "statement";

/// A parse whose duration is not limited: tree-house requires a timeout, this one never expires.
const PARSE_TIMEOUT: Duration = Duration::from_secs(u32::MAX as u64);

#[derive(Debug)]
pub struct LanguageData {
    config: LanguageConfiguration,
    syntax: OnceLock<Option<SyntaxConfig>>,
    /// See [`STATEMENTS_QUERY_FILE`].
    statements: OnceLock<Option<Query>>,
}

/// The highlights of a language cannot be compiled.
#[derive(Debug)]
pub enum CompileError {
    /// The library of the grammar cannot be loaded.
    Grammar(String),
    /// A query is invalid.
    Query(String),
}

impl fmt::Display for CompileError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            CompileError::Grammar(error) | CompileError::Query(error) => write!(f, "{error}"),
        }
    }
}

impl LanguageData {
    fn new(config: LanguageConfiguration) -> Self {
        Self {
            config,
            syntax: OnceLock::new(),
            statements: OnceLock::new(),
        }
    }

    pub fn config(&self) -> &LanguageConfiguration {
        &self.config
    }

    /// The name of the grammar of the language.
    pub fn grammar_name(&self) -> &str {
        self.config
            .grammar
            .as_deref()
            .unwrap_or(&self.config.language_id)
    }

    /// Loads the grammar and compiles the highlights (unless the loader skips them), injections and
    /// locals for the language.
    pub fn compile_syntax_config(
        &self,
        loader: &Loader,
    ) -> Result<Option<SyntaxConfig>, CompileError> {
        let name = &self.config.language_id;
        let Some(grammar) = loader
            .grammar(self.grammar_name())
            .map_err(|error| CompileError::Grammar(error.to_string()))?
        else {
            return Ok(None);
        };
        let read_highlights = |query_filename| match loader.highlights {
            Highlights::Compiled => loader.read_query(name, query_filename),
            Highlights::Skipped => String::new(),
        };
        let highlight_query_text = read_highlights("highlights.scm");
        let injection_query_text = loader.read_query(name, "injections.scm");
        let local_query_text = read_highlights("locals.scm");
        let config = SyntaxConfig::new(
            grammar,
            &highlight_query_text,
            &injection_query_text,
            &local_query_text,
        )
        .map_err(|error| {
            CompileError::Query(format!(
                "Failed to compile highlights for '{name}': {error}"
            ))
        })?;

        reconfigure_highlights(&config, &loader.scopes);

        Ok(Some(config))
    }

    /// Loads the grammar and compiles the query capturing the statements of the language (see
    /// [`STATEMENTS_QUERY_FILE`]), `None` if its grammar isn't built or it has no statements.
    pub fn compile_statements_query(&self, loader: &Loader) -> Result<Option<Query>, CompileError> {
        let name = &self.config.language_id;
        let Some(grammar) = loader
            .grammar(self.grammar_name())
            .map_err(|error| CompileError::Grammar(error.to_string()))?
        else {
            return Ok(None);
        };
        let text = loader.read_query(name, STATEMENTS_QUERY_FILE);
        if text.trim().is_empty() {
            return Ok(None);
        }
        Query::new(grammar, &text, |_pattern, _predicate| Ok(()))
            .map(Some)
            .map_err(|error| {
                CompileError::Query(format!(
                    "Failed to compile statements for '{name}': {error}"
                ))
            })
    }

    /// The compiled query capturing the statements of the language, `None` if its grammar isn't
    /// built, it has no statements or the query cannot be compiled.
    fn statements_query(&self, loader: &Loader) -> Option<&Query> {
        self.statements
            .get_or_init(|| self.compile_statements_query(loader).ok().flatten())
            .as_ref()
    }

    /// The compiled highlights of the language, `None` if its grammar isn't built or they
    /// cannot be compiled.
    fn syntax_config(&self, loader: &Loader) -> Option<&SyntaxConfig> {
        self.syntax
            .get_or_init(|| self.compile_syntax_config(loader).ok().flatten())
            .as_ref()
    }
}

fn reconfigure_highlights(config: &SyntaxConfig, recognized_names: &[String]) {
    config.configure(move |capture_name| {
        let capture_parts: Vec<_> = capture_name.split('.').collect();

        let mut best_index = None;
        let mut best_match_len = 0;
        for (i, recognized_name) in recognized_names.iter().enumerate() {
            let mut len = 0;
            let mut matches = true;
            for (i, part) in recognized_name.split('.').enumerate() {
                match capture_parts.get(i) {
                    Some(capture_part) if *capture_part == part => len += 1,
                    _ => {
                        matches = false;
                        break;
                    }
                }
            }
            if matches && len > best_match_len {
                best_index = Some(i);
                best_match_len = len;
            }
        }
        best_index.map(|idx| Highlight::new(idx as u32))
    });
}

/// Whether a loader compiles the highlights of the languages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Highlights {
    Compiled,
    /// The texts are parsed faster, for their structure only: they can't be highlighted.
    Skipped,
}

#[derive(Debug)]
pub struct Loader {
    runtime: Runtime,
    highlights: Highlights,
    languages: Vec<LanguageData>,
    languages_by_extension: HashMap<String, Language>,
    languages_by_shebang: HashMap<String, Language>,
    languages_glob_matcher: FileTypeGlobMatcher,
    /// The highlight names, `Highlight::idx()` is an index in it.
    scopes: Vec<String>,
    /// The grammars set by the tests, by name, used instead of those of the runtime.
    #[cfg(feature = "test-support")]
    test_grammars: HashMap<String, Grammar>,
}

impl Loader {
    /// A loader of the built-in languages, whose highlights are the `scopes` of a theme.
    pub fn new(runtime: Runtime, scopes: Vec<String>) -> Result<Self, globset::Error> {
        Self::with_highlights(runtime, scopes, Highlights::Compiled)
    }

    /// A loader of the built-in languages, whose highlights, if `highlights` are compiled, are
    /// the `scopes` of a theme.
    pub fn with_highlights(
        runtime: Runtime,
        scopes: Vec<String>,
        highlights: Highlights,
    ) -> Result<Self, globset::Error> {
        let config = Configuration::built_in();
        let mut languages = Vec::with_capacity(config.language.len());
        let mut languages_by_extension = HashMap::new();
        let mut languages_by_shebang = HashMap::new();
        let mut file_type_globs = Vec::new();

        for config in config.language {
            let language = Language::new(languages.len() as u32);

            for file_type in &config.file_types {
                match file_type {
                    FileType::Extension(extension) => {
                        languages_by_extension.insert(extension.clone(), language);
                    }
                    FileType::Glob(glob) => {
                        file_type_globs.push(FileTypeGlob::new(glob.to_owned(), language));
                    }
                };
            }
            for shebang in &config.shebangs {
                languages_by_shebang.insert(shebang.clone(), language);
            }

            languages.push(LanguageData::new(config));
        }

        Ok(Self {
            runtime,
            highlights,
            languages,
            languages_by_extension,
            languages_by_shebang,
            languages_glob_matcher: FileTypeGlobMatcher::new(file_type_globs)?,
            scopes,
            #[cfg(feature = "test-support")]
            test_grammars: HashMap::new(),
        })
    }

    /// Use `grammar` as the grammar `name`, instead of the one of the runtime.
    #[cfg(feature = "test-support")]
    pub fn set_grammar(&mut self, name: &str, grammar: Grammar) {
        self.test_grammars.insert(name.to_string(), grammar);
    }

    /// Compile the highlights of `language` (loading its grammar) now, instead of at their first
    /// use.
    pub fn compile(&self, language: Language) {
        self.language(language).syntax_config(self);
    }

    /// The grammar `name`, `None` if it isn't built.
    fn grammar(&self, name: &str) -> Result<Option<Grammar>, LoadError> {
        #[cfg(feature = "test-support")]
        if let Some(&grammar) = self.test_grammars.get(name) {
            return Ok(Some(grammar));
        }
        get_language(&self.runtime, name)
    }

    pub fn language(&self, lang: Language) -> &LanguageData {
        &self.languages[lang.idx()]
    }

    pub fn language_for_name(&self, name: &str) -> Option<Language> {
        self.languages
            .iter()
            .position(|data| data.config.language_id == name)
            .map(|idx| Language::new(idx as u32))
    }

    pub fn language_for_match(&self, text: &str) -> Option<Language> {
        // PERF: If the name matches up with the id, then this saves the need to do expensive regex.
        let shortcircuit = self.language_for_name(text);
        if shortcircuit.is_some() {
            return shortcircuit;
        }

        // If the name did not match up with a known id, then match on injection regex.

        let mut best_match_length = 0;
        let mut best_match_position = None;
        for (idx, data) in self.languages.iter().enumerate() {
            if let Some(injection_regex) = &data.config.injection_regex
                && let Some(mat) = injection_regex.find(text)
            {
                let length = mat.end() - mat.start();
                if length > best_match_length {
                    best_match_position = Some(idx);
                    best_match_length = length;
                }
            }
        }

        best_match_position.map(|i| Language::new(i as u32))
    }

    /// The language of the file at the absolute `path`, whose content is `text`: from its name,
    /// otherwise from its `#!` line.
    pub fn language_for_file(&self, path: &Path, text: &str) -> Option<Language> {
        self.language_for_filename(path)
            .or_else(|| self.language_for_shebang(text))
    }

    pub fn language_for_filename(&self, path: &Path) -> Option<Language> {
        // Find all the language configurations that match this file name
        // or a suffix of the file name.

        // TODO: content_regex handling conflict resolution
        self.languages_glob_matcher
            .language_for_path(path)
            .or_else(|| {
                path.extension()
                    .and_then(|extension| extension.to_str())
                    .and_then(|extension| self.languages_by_extension.get(extension).copied())
            })
    }

    pub fn language_for_shebang(&self, text: &str) -> Option<Language> {
        // NOTE: this is slightly different than the one for injection markers in tree-house. It
        // is anchored at the beginning.
        const SHEBANG: &str = r"^#!\s*(?:\S*[/\\](?:env\s+(?:\-\S+\s+)*)?)?([^\s\.\d]+)";
        static SHEBANG_REGEX: LazyLock<Regex> = LazyLock::new(|| Regex::new(SHEBANG).unwrap());

        let marker = SHEBANG_REGEX.captures(text)?.get(1)?.as_str();
        self.language_for_shebang_marker(marker)
    }

    fn language_for_shebang_marker(&self, marker: &str) -> Option<Language> {
        self.languages_by_shebang.get(marker).copied()
    }

    /// The text of the query `query_filename` of `lang`, with the queries it inherits.
    fn read_query(&self, lang: &str, query_filename: &str) -> String {
        tree_house::read_query(lang, |language| {
            load_runtime_file(&self.runtime, language, query_filename).unwrap_or_default()
        })
    }
}

impl LanguageLoader for Loader {
    fn language_for_marker(&self, marker: InjectionLanguageMarker) -> Option<Language> {
        match marker {
            InjectionLanguageMarker::Name(name) => self.language_for_name(name),
            InjectionLanguageMarker::Match(text) => self.language_for_match(&String::from(text)),
            InjectionLanguageMarker::Filename(text) => {
                self.language_for_filename(Path::new(&String::from(text)))
            }
            InjectionLanguageMarker::Shebang(text) => {
                self.language_for_shebang_marker(&String::from(text))
            }
        }
    }

    fn get_config(&self, lang: Language) -> Option<&SyntaxConfig> {
        self.languages[lang.idx()].syntax_config(self)
    }
}

#[derive(Debug)]
struct FileTypeGlob {
    glob: globset::Glob,
    language: Language,
}

impl FileTypeGlob {
    pub fn new(glob: globset::Glob, language: Language) -> Self {
        Self { glob, language }
    }
}

#[derive(Debug)]
struct FileTypeGlobMatcher {
    matcher: globset::GlobSet,
    file_types: Vec<FileTypeGlob>,
}

impl FileTypeGlobMatcher {
    fn new(file_types: Vec<FileTypeGlob>) -> Result<Self, globset::Error> {
        let mut builder = globset::GlobSetBuilder::new();
        for file_type in &file_types {
            builder.add(file_type.glob.clone());
        }

        Ok(Self { matcher: builder.build()?, file_types })
    }

    fn language_for_path(&self, path: &Path) -> Option<Language> {
        self.matcher
            .matches(path)
            .iter()
            .filter_map(|idx| self.file_types.get(*idx))
            .max_by_key(|file_type| file_type.glob.glob().len())
            .map(|file_type| file_type.language)
    }
}

/// The text cannot be highlighted.
#[derive(Debug)]
pub enum HighlightError {
    /// The grammar of the language isn't built, or its highlights cannot be compiled.
    NoGrammar,
    /// The text cannot be parsed.
    Parse(String),
}

impl fmt::Display for HighlightError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            HighlightError::NoGrammar => write!(f, "no grammar"),
            HighlightError::Parse(error) => write!(f, "{error}"),
        }
    }
}

/// A part of a text with a foreground color.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForegroundSpan {
    /// The bytes of the part in the text.
    pub range: Range<usize>,
    pub color: Color,
}

/// What a byte of a parsed text is part of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Context {
    Comment,
    String,
    Code,
}

/// A text parsed as a language.
#[derive(Debug)]
pub struct ParsedText {
    syntax: tree_house::Syntax,
    /// The text that was parsed.
    rope: Rope,
}

/// Parses `text` as `language`, whose grammar must be built. Adds to `missing_grammars` the
/// grammars the parse needs that can't be loaded: the one of `language`, or those of the languages
/// injected in `text`, which are then not parsed.
pub fn parse(
    text: &str,
    language: Language,
    loader: &Loader,
    missing_grammars: &mut BTreeSet<String>,
) -> Result<ParsedText, HighlightError> {
    let loader = RecordingLoader {
        loader,
        missing_grammars: RefCell::new(missing_grammars),
    };
    if loader.get_config(language).is_none() {
        return Err(HighlightError::NoGrammar);
    }
    let rope = Rope::from_str(text);
    let syntax = tree_house::Syntax::new(rope.slice(..), language, PARSE_TIMEOUT, &loader)
        .map_err(|error| HighlightError::Parse(error.to_string()))?;
    Ok(ParsedText { syntax, rope })
}

/// A loader adding to `missing_grammars` the grammars of the languages asked for that can't be
/// loaded.
struct RecordingLoader<'a> {
    loader: &'a Loader,
    missing_grammars: RefCell<&'a mut BTreeSet<String>>,
}

impl LanguageLoader for RecordingLoader<'_> {
    fn language_for_marker(&self, marker: InjectionLanguageMarker) -> Option<Language> {
        self.loader.language_for_marker(marker)
    }

    fn get_config(&self, lang: Language) -> Option<&SyntaxConfig> {
        let config = self.loader.get_config(lang);
        if config.is_none() {
            let grammar = self.loader.language(lang).grammar_name().to_string();
            self.missing_grammars.borrow_mut().insert(grammar);
        }
        config
    }
}

/// A loader of the queries capturing the statements of the languages.
struct StatementsLoader<'a> {
    loader: &'a Loader,
}

impl<'a> QueryLoader<'a> for StatementsLoader<'a> {
    fn get_query(&mut self, lang: Language) -> Option<&'a Query> {
        self.loader.language(lang).statements_query(self.loader)
    }
}

impl ParsedText {
    /// The bytes of the nodes of the parsed text captured as `capture_name` by the query
    /// `query_text`, in its language, but not in the languages injected in it.
    pub fn captures(
        &self,
        loader: &Loader,
        query_text: &str,
        capture_name: &str,
    ) -> Result<Vec<Range<usize>>, CompileError> {
        let language = self.syntax.layer(self.syntax.root()).language;
        let grammar = loader
            .get_config(language)
            .ok_or_else(|| CompileError::Grammar("not built".to_string()))?
            .grammar;
        let query = Query::new(grammar, query_text, |_pattern, _predicate| Ok(()))
            .map_err(|error| CompileError::Query(error.to_string()))?;
        let Some(capture) = query.get_capture(capture_name) else {
            return Ok(Vec::new());
        };
        let mut cursor = InactiveQueryCursor::default().execute_query(
            &query,
            &self.syntax.tree().root_node(),
            self.rope.slice(..),
        );
        let mut captures = Vec::new();
        while let Some(matched) = cursor.next_match() {
            captures.extend(
                matched
                    .nodes_for_capture(capture)
                    .map(|node| node.start_byte() as usize..node.end_byte() as usize),
            );
        }
        Ok(captures)
    }

    /// The bytes of the statements of the parsed text, in all its languages, by start then by
    /// decreasing end: a statement is after those containing it.
    pub fn statements(&self, loader: &Loader) -> Vec<Range<usize>> {
        let mut events = QueryIter::<_, ()>::new(
            &self.syntax,
            self.rope.slice(..),
            StatementsLoader { loader },
            ..,
        );
        let mut statements = Vec::new();
        while let Some(event) = events.next() {
            let QueryIterEvent::Match(matched) = event else {
                continue;
            };
            let query = loader
                .language(events.current_language())
                .statements_query(loader);
            if query.is_some_and(|query| query.capture_name(matched.capture) == STATEMENT_CAPTURE) {
                statements
                    .push(matched.node.start_byte() as usize..matched.node.end_byte() as usize);
            }
        }
        statements.sort_by_key(|range| (range.start, std::cmp::Reverse(range.end)));
        statements.dedup();
        statements
    }

    /// What the byte `index` of the parsed text is part of: the innermost comment or string
    /// containing it, in the innermost language at it, if any.
    pub fn context_at(&self, index: usize) -> Context {
        self.prose_at(index)
            .map_or(Context::Code, |(context, _)| context)
    }

    /// The innermost comment or string containing the byte `index` of the parsed text, with its
    /// bytes, if any: in the innermost language at it, or in the language it is injected in, like
    /// a comment whose text is parsed as a language of its own.
    pub fn prose_at(&self, index: usize) -> Option<(Context, Range<usize>)> {
        let index = u32::try_from(index).unwrap_or(u32::MAX);
        let end = index.saturating_add(1);
        let layers: Vec<_> = self.syntax.layers_for_byte_range(index, end).collect();
        // From the innermost language.
        for layer in layers.into_iter().rev() {
            let Some(tree) = self.syntax.layer(layer).tree() else {
                continue;
            };
            let mut node = tree.root_node().descendant_for_byte_range(index, end);
            while let Some(current) = node {
                // The kinds are named by each grammar, like `line_comment` or `string_literal`.
                let kind = current.kind();
                let range = current.start_byte() as usize..current.end_byte() as usize;
                if kind.contains("comment") {
                    return Some((Context::Comment, range));
                }
                if kind.contains("string") {
                    return Some((Context::String, range));
                }
                // The code of an interpolation, like `{a}` in `f"{a}"`, isn't in its string.
                if kind.contains("interpolation") || kind.contains("substitution") {
                    return None;
                }
                node = current.parent();
            }
        }
        None
    }

    /// The kind of the parent of the outermost named node starting at the byte `index` of the
    /// parsed text, in the innermost language at it, if any.
    pub fn parent_kind_of_node_at(&self, index: usize) -> Option<&str> {
        let index = u32::try_from(index).unwrap_or(u32::MAX);
        let mut node = self
            .syntax
            .named_descendant_for_byte_range(index, index.saturating_add(1))
            .filter(|node| node.start_byte() == index)?;
        while let Some(parent) = node.parent()
            && parent.start_byte() == index
        {
            node = parent;
        }
        node.parent().map(|parent| parent.kind())
    }

    /// The parts of the bytes `range` of `text`, the text that was parsed, that have a foreground
    /// color in `theme`, in order. The scopes of the loader must be those of `theme`.
    pub fn foreground_spans(
        &self,
        text: &str,
        range: Range<usize>,
        loader: &Loader,
        theme: &Theme,
    ) -> Vec<ForegroundSpan> {
        let range = range.start.min(text.len())..range.end.min(text.len());
        let rope = Rope::from_str(text);
        let source = rope.slice(..);
        let mut highlighter = Highlighter::new(
            &self.syntax,
            source,
            loader,
            range.start as u32..range.end as u32,
        );
        // The highlights covering the current position, innermost last.
        let mut active_highlights = Vec::new();
        let mut spans: Vec<ForegroundSpan> = Vec::new();
        let mut position = range.start;
        loop {
            let next_position =
                (highlighter.next_event_offset() as usize).clamp(position, range.end);
            let color = active_highlights
                .iter()
                .rev()
                .find_map(|&highlight| theme.foreground(highlight));
            if let Some(color) = color
                && position < next_position
            {
                match spans.last_mut() {
                    Some(last) if last.range.end == position && last.color == color => {
                        last.range.end = next_position;
                    }
                    _ => spans.push(ForegroundSpan { range: position..next_position, color }),
                }
            }
            if next_position == range.end {
                break;
            }
            position = next_position;
            let (event, highlights) = highlighter.advance();
            if let HighlightEvent::Refresh = event {
                active_highlights.clear();
            }
            active_highlights.extend(highlights);
        }
        spans
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    /// The theme coloring only the keywords (red) and the comments (gray).
    const TEST_THEME: &str = "test";
    use crate::test_support::runtime_in;
    use crate::test_support::rust_grammar;
    use crate::theme;

    /// A line of Rust with a keyword (bytes 0 to 2) and a comment (bytes 13 to 19).
    const RUST_LINE: &str = "fn main() {} // end";

    /// The theme coloring only the keywords (red) and the comments (gray).
    fn keywords_and_comments_theme(directory: &Path) -> Theme {
        let themes = directory.join("themes");
        fs::create_dir_all(&themes).unwrap();
        fs::write(
            themes.join(format!("{TEST_THEME}.toml")),
            "keyword = \"red\"\ncomment = \"gray\"",
        )
        .unwrap();
        theme::Loader::new(&[directory.to_path_buf()])
            .load(TEST_THEME)
            .unwrap()
    }

    /// The id of the language of the file at `path` containing `text`, if it is detected.
    fn language_id(path: &str, text: &str) -> Option<String> {
        let directory = tempfile::tempdir().unwrap();
        let loader = Loader::new(runtime_in(directory.path()), Vec::new()).unwrap();
        let language = loader.language_for_file(Path::new(path), text)?;
        Some(loader.language(language).config().language_id.clone())
    }

    #[test]
    fn language_is_detected_from_the_file_name() {
        assert_eq!(language_id("/src/main.rs", ""), Some("rust".to_string()));
        assert_eq!(language_id("/Makefile", ""), Some("make".to_string()));
    }

    #[test]
    fn language_is_detected_from_the_shebang_without_known_file_name() {
        let script = "#!/usr/bin/env python3\nprint()\n";
        assert_eq!(
            language_id("/scripts/release", script),
            Some("python".to_string())
        );
        // The file name comes first.
        assert_eq!(
            language_id("/notes.md", script),
            Some("markdown".to_string())
        );
    }

    #[test]
    fn unknown_language_is_not_detected() {
        assert_eq!(language_id("/data/palette.xyz", "red green\n"), None);
    }

    /// The foreground spans of the Rust code `text`, with `runtime` (whose built-in files are
    /// written) and the Rust grammar of the tests.
    fn rust_spans(runtime: Runtime, theme: &Theme, text: &str) -> Vec<ForegroundSpan> {
        runtime.write_built_in_files().unwrap();
        let mut loader = Loader::new(runtime, theme.scopes().to_vec()).unwrap();
        loader.set_grammar("rust", rust_grammar());
        let language = loader.language_for_name("rust").unwrap();
        parse(text, language, &loader, &mut BTreeSet::new())
            .unwrap()
            .foreground_spans(text, 0..text.len(), &loader, theme)
    }

    #[test]
    fn context_is_the_innermost_comment_or_string() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = runtime_in(directory.path());
        runtime.write_built_in_files().unwrap();
        let mut loader = Loader::new(runtime, Vec::new()).unwrap();
        loader.set_grammar("rust", rust_grammar());
        let language = loader.language_for_name("rust").unwrap();
        let text = "/// doc\nfn f() { g(\"// text\"); } // end\n";
        let parsed = parse(text, language, &loader, &mut BTreeSet::new()).unwrap();
        let context_of = |part: &str| parsed.context_at(text.find(part).unwrap());
        assert_eq!(context_of("/// doc"), Context::Comment);
        assert_eq!(context_of("// text"), Context::String);
        assert_eq!(context_of("// end"), Context::Comment);
        assert_eq!(context_of("fn"), Context::Code);
    }

    #[test]
    fn parse_adds_the_grammars_that_cant_be_loaded() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = runtime_in(directory.path());
        runtime.write_built_in_files().unwrap();
        let mut loader = Loader::new(runtime, Vec::new()).unwrap();
        loader.set_grammar("rust", rust_grammar());
        let python = loader.language_for_name("python").unwrap();
        let mut missing_grammars = BTreeSet::new();
        assert!(parse("import a\n", python, &loader, &mut missing_grammars).is_err());
        assert_eq!(missing_grammars, BTreeSet::from(["python".to_string()]));
        // A comment is injected with its own language.
        let rust = loader.language_for_name("rust").unwrap();
        let mut missing_grammars = BTreeSet::new();
        parse("fn f() {} // end\n", rust, &loader, &mut missing_grammars).unwrap();
        assert_eq!(missing_grammars, BTreeSet::from(["comment".to_string()]));
    }

    #[test]
    fn spans_have_the_foreground_of_their_highlight() {
        let directory = tempfile::tempdir().unwrap();
        let theme = keywords_and_comments_theme(directory.path());
        let spans = rust_spans(runtime_in(directory.path()), &theme, RUST_LINE);
        assert_eq!(
            spans,
            [
                ForegroundSpan { range: 0..2, color: Color::Red },
                ForegroundSpan { range: 13..19, color: Color::Gray },
            ]
        );
    }

    #[test]
    fn user_queries_replace_the_built_in_ones() {
        let directory = tempfile::tempdir().unwrap();
        let theme = keywords_and_comments_theme(directory.path());
        let runtime = runtime_in(directory.path());
        let queries = runtime.user_directory.join("queries").join("rust");
        fs::create_dir_all(&queries).unwrap();
        fs::write(queries.join("highlights.scm"), "(line_comment) @comment").unwrap();
        let spans = rust_spans(runtime, &theme, RUST_LINE);
        assert_eq!(
            spans,
            [ForegroundSpan { range: 13..19, color: Color::Gray }]
        );
    }

    #[test]
    fn spans_of_a_range_include_the_highlights_starting_before_it() {
        let directory = tempfile::tempdir().unwrap();
        let theme = keywords_and_comments_theme(directory.path());
        let runtime = runtime_in(directory.path());
        runtime.write_built_in_files().unwrap();
        let mut loader = Loader::new(runtime, theme.scopes().to_vec()).unwrap();
        loader.set_grammar("rust", rust_grammar());
        let language = loader.language_for_name("rust").unwrap();
        // A comment from byte 0 to 9, then a keyword from 11 to 13.
        let text = "/* a\nb */\n\nfn c() {}\n";
        let parsed = parse(text, language, &loader, &mut BTreeSet::new()).unwrap();
        assert_eq!(
            parsed.foreground_spans(text, 5..15, &loader, &theme),
            [
                ForegroundSpan { range: 5..9, color: Color::Gray },
                ForegroundSpan { range: 11..13, color: Color::Red },
            ]
        );
    }

    #[test]
    fn language_without_grammar_cannot_be_highlighted() {
        let directory = tempfile::tempdir().unwrap();
        let theme = keywords_and_comments_theme(directory.path());
        let runtime = runtime_in(directory.path());
        runtime.write_built_in_files().unwrap();
        let loader = Loader::new(runtime, theme.scopes().to_vec()).unwrap();
        let language = loader.language_for_name("rust").unwrap();
        assert!(matches!(
            parse(RUST_LINE, language, &loader, &mut BTreeSet::new()),
            Err(HighlightError::NoGrammar)
        ));
    }
}
