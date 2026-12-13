//! The search of the shown content: its patterns, their matches, and the history of the patterns.

use std::fs;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use regex_syntax::ast;
use regex_syntax::hir;
use serde::Deserialize;

use crate::config;
use crate::config::APPLICATION_DIRECTORY;
use crate::view::Half;
use crate::view::SearchedLine;
use crate::view::SearchedRun;

/// How a pattern is read: the setting `search-pattern`, unless a prefix sets it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Syntax {
    /// The characters in order, with any gaps.
    #[default]
    Fuzzy,
    /// Perl syntax.
    Regex,
    /// The text itself.
    Fixed,
}

/// Whether letters match those of the other case: the setting `search-case`, unless a prefix sets
/// it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Case {
    /// Like `Ignorecase` unless the pattern has an uppercase letter.
    #[default]
    Smartcase,
    Ignorecase,
    Noignorecase,
}

/// Where `n` goes: the setting `search-result-direction`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ResultDirection {
    /// `n` goes to the next match, `p` to the previous one.
    #[default]
    Fixed,
    /// `n` goes in the direction of the search (`/` forward, `?` backward), `p` the other way.
    SearchDirection,
}

/// The order a search goes through the rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// `/`.
    Forward,
    /// `?`.
    Backward,
}

impl Direction {
    pub fn reversed(self) -> Self {
        match self {
            Direction::Forward => Direction::Backward,
            Direction::Backward => Direction::Forward,
        }
    }
}

/// The settings of the search.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchSettings {
    pub syntax: Syntax,
    pub case: Case,
    pub result_direction: ResultDirection,
    /// Whether the matches are searched while the pattern is typed.
    pub incremental: bool,
}

impl Default for SearchSettings {
    fn default() -> Self {
        Self {
            syntax: Syntax::default(),
            case: Case::default(),
            result_direction: ResultDirection::default(),
            incremental: true,
        }
    }
}

/// What lines a match can span.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lines {
    One,
    /// The lines of a paragraph or of a statement (see [`SearchedLine::joins_next`]), a line break
    /// being matched by a space, without the start of the next line (see
    /// [`SearchedLine::continuation_start_len`]).
    Joined,
    /// The consecutive lines of a run.
    Shown,
}

/// What a match highlights.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Highlighted {
    Whole,
    /// The text of the capture groups: the characters of a fuzzy pattern, not the gaps between
    /// them.
    Captures,
}

/// `\s` in regex mode: whitespace, continued on the next lines after their indentation and comment
/// marker.
const WHITESPACE: &str = r"(?:[^\S\n]+|[^\S\n]*(?:\n[^\S\n]*(?:[^\w\s]+[^\S\n]*)?)+)";

/// `\n` in regex mode: like [`WHITESPACE`], with at least a line break.
const LINE_BREAK: &str = r"(?:[^\S\n]*(?:\n[^\S\n]*(?:[^\w\s]+[^\S\n]*)?)+)";

/// A space of a fuzzy or fixed pattern spanning joined lines: it also matches their line break.
const JOINED_SPACE: &str = "(?: |\n)";

/// The gap between two characters of a fuzzy pattern: characters of the same word.
const GAP: &str = r"\w*?";

/// A space of a fuzzy pattern spanning joined lines: separators, line breaks included.
const JOINED_SEPARATORS: &str = r"\W+";

/// A space of a fuzzy pattern spanning the shown lines: separators on one line.
const SEPARATORS: &str = r"[^\w\n]+";

/// The prefix setting the syntax or the case of a pattern, or starting it with a `\`.
const PREFIX_START: char = '\\';

/// The engine matching a pattern.
#[derive(Debug)]
enum Matcher {
    Rust(regex::Regex),
    /// For what the Rust engine doesn't support, like the look-arounds and the back references.
    Pcre2(pcre2::bytes::Regex),
}

/// A part of a typed pattern searched as plain characters, since its syntax is invalid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchedAsText {
    /// Its position in the typed pattern, in bytes.
    pub range: Range<usize>,
    pub reason: String,
}

/// A typed pattern, ready to be searched.
#[derive(Debug)]
pub struct Pattern {
    /// The searched regex.
    regex: String,
    /// By byte of [`Self::regex`], the byte of the typed pattern it comes from, if any.
    origins: Vec<Option<usize>>,
    matcher: Matcher,
    lines: Lines,
    highlighted: Highlighted,
    /// The parts of the typed pattern searched as plain characters, in order.
    pub searched_as_text: Vec<SearchedAsText>,
}

/// The syntax and case `typed` sets, from `settings` and its prefixes, and the position of what
/// follows them: an initial `\\` stands for a `\`.
fn read_prefixes(typed: &str, settings: SearchSettings) -> (Syntax, Case, usize) {
    let (mut syntax, mut case) = (settings.syntax, settings.case);
    let mut start = 0;
    let bytes = typed.as_bytes();
    while bytes.get(start) == Some(&(PREFIX_START as u8)) {
        match bytes.get(start + 1) {
            Some(b'R') => syntax = Syntax::Regex,
            Some(b'F') => syntax = Syntax::Fixed,
            Some(b'Z') => syntax = Syntax::Fuzzy,
            Some(b'I') => case = Case::Ignorecase,
            Some(b'C') => case = Case::Noignorecase,
            Some(b'S') => case = Case::Smartcase,
            Some(b'\\') => {
                start += 1;
                break;
            }
            _ => break,
        }
        start += 2;
    }
    (syntax, case, start)
}

/// The length of the prefixes setting the syntax and the case that `typed` starts with.
pub fn prefixes_len(typed: &str) -> usize {
    let (_, _, start) = read_prefixes(typed, SearchSettings::default());
    // Each of these prefixes has 2 bytes; the `\` of `\\` adds 1.
    start - start % 2
}

/// Whether `body` has an uppercase letter that isn't escaped by a `\`.
fn has_uppercase(body: &str) -> bool {
    let mut escaped = false;
    body.chars().any(|c| {
        let is_uppercase = !escaped && c.is_uppercase();
        escaped = !escaped && c == '\\';
        is_uppercase
    })
}

/// Whether `body` has one of the `escaped` characters after a `\` escaping it.
fn has_escaped(body: &str, escaped: &[char]) -> bool {
    let mut is_escaped = false;
    body.chars().any(|c| {
        let found = is_escaped && escaped.contains(&c);
        is_escaped = !is_escaped && c == '\\';
        found
    })
}

/// A regex, with the byte of the typed pattern each of its bytes comes from.
#[derive(Debug, Default)]
struct Translated {
    regex: String,
    origins: Vec<Option<usize>>,
    /// The parts of the typed pattern searched as text when they are invalid: the error found in
    /// one of them makes it all searched as text.
    elements: Vec<Range<usize>>,
}

impl Translated {
    fn push(&mut self, text: &str, origin: Option<usize>) {
        self.regex.push_str(text);
        self.origins.extend(text.bytes().map(|_| origin));
    }

    /// Append `text`, coming from the typed text starting at `origin`, byte for byte.
    fn push_typed(&mut self, text: &str, origin: usize) {
        self.regex.push_str(text);
        self.origins.extend((origin..).take(text.len()).map(Some));
    }

    /// Append the character `c`, typed at `origin`, matching itself.
    fn push_literal(&mut self, c: char, origin: usize) {
        self.push(
            &regex_syntax::escape(c.encode_utf8(&mut [0; 4])),
            Some(origin),
        );
    }

    /// The part of `typed`, the typed pattern, the bytes `span` of the regex come from, extended
    /// to the smallest element containing it, if any.
    fn typed_range(&self, typed: &str, span: Range<usize>) -> Option<Range<usize>> {
        let end = span.end.min(self.origins.len());
        let start = span.start.min(end);
        let origins: Vec<_> = self.origins[start..end].iter().flatten().copied().collect();
        let (first, last) = match (origins.iter().min(), origins.iter().max()) {
            (Some(&first), Some(&last)) => (first, last),
            // Not typed (like a closing parenthesis added): the typed character before it.
            _ => {
                let before = *self.origins[..start].iter().rev().flatten().next()?;
                (before, before)
            }
        };
        let end = last + typed[last..].chars().next().map_or(0, char::len_utf8);
        Some(
            self.elements
                .iter()
                .filter(|element| element.start <= first && end <= element.end)
                .min_by_key(|element| element.len())
                .cloned()
                .unwrap_or(first..end),
        )
    }
}

/// Whether `index` is in one of the `ranges` searched as text, and the end of that range.
fn literal_end(ranges: &[SearchedAsText], index: usize) -> Option<usize> {
    ranges
        .iter()
        .find(|searched| searched.range.contains(&index))
        .map(|searched| searched.range.end)
}

/// Append the characters of `typed[range]` to `translated`, each matching itself.
fn push_literals(translated: &mut Translated, typed: &str, range: Range<usize>) {
    for (offset, c) in typed[range.clone()].char_indices() {
        translated.push_literal(c, range.start + offset);
    }
}

/// The regex of the fixed pattern `typed[start..]`: its characters, a space matching a line break
/// if `lines` is [`Lines::Joined`].
fn translate_fixed(typed: &str, start: usize, lines: Lines) -> Translated {
    let mut translated = Translated::default();
    for (offset, c) in typed[start..].char_indices() {
        if c == ' ' && lines == Lines::Joined {
            push_joined_space(&mut translated, start + offset);
        } else {
            translated.push_literal(c, start + offset);
        }
    }
    translated
}

/// Append [`JOINED_SPACE`] for the space typed at `origin`.
fn push_joined_space(translated: &mut Translated, origin: usize) {
    let (before, after) = JOINED_SPACE.split_once(' ').expect("it has a space");
    translated.push(before, None);
    translated.push(" ", Some(origin));
    translated.push(after, None);
}

/// The regex of the regex pattern `typed[start..]`, whose `\s` and `\n` outside of the classes
/// span the shown lines (see [`WHITESPACE`]), the parts `as_text` being searched as text, and
/// `closings` appended.
fn translate_regex(
    typed: &str,
    start: usize,
    as_text: &[SearchedAsText],
    closings: &str,
) -> Translated {
    let mut translated = Translated::default();
    // The start of each class being read, the innermost last.
    let mut classes: Vec<usize> = Vec::new();
    let mut chars = typed[start..]
        .char_indices()
        .map(|(offset, c)| (start + offset, c))
        .peekable();
    while let Some((index, c)) = chars.next() {
        if let Some(end) = literal_end(as_text, index) {
            push_literals(&mut translated, typed, index..end);
            while chars.next_if(|&(next, _)| next < end).is_some() {}
            continue;
        }
        match c {
            '\\' => match chars.next() {
                Some((_, 's')) if classes.is_empty() => {
                    translated.push(WHITESPACE, Some(index));
                }
                Some((_, 'n')) if classes.is_empty() => {
                    translated.push(LINE_BREAK, Some(index));
                }
                Some((next, escaped)) => {
                    translated.push_typed(&typed[index..next + escaped.len_utf8()], index);
                }
                None => translated.push_typed("\\", index),
            },
            '[' => {
                classes.push(index);
                translated.push_typed("[", index);
                // A `]` right after the opening (and its negation) is a character of the class.
                if let Some((caret, _)) = chars.next_if(|&(_, c)| c == '^') {
                    translated.push_typed("^", caret);
                }
                if let Some((bracket, _)) = chars.next_if(|&(_, c)| c == ']') {
                    translated.push_typed("]", bracket);
                }
            }
            ']' if !classes.is_empty() => {
                let class_start = classes.pop().expect("a class is being read");
                translated.push_typed("]", index);
                if classes.is_empty() {
                    translated.elements.push(class_start..index + 1);
                }
            }
            _ => translated.push_typed(c.encode_utf8(&mut [0; 4]), index),
        }
    }
    // An unclosed class ends with the pattern.
    if let Some(&class_start) = classes.first() {
        translated.elements.push(class_start..typed.len());
    }
    translated.push(closings, None);
    translated
}

/// An element of a fuzzy pattern.
#[derive(Debug)]
enum Node {
    /// Text of the regex, matching characters: highlighted, between gaps.
    Characters(Translated),
    /// Text of the regex matching an empty string (like `^`): no gaps around it.
    Assertion(Translated),
    /// Alternatives, each a sequence of items.
    Group(Vec<Vec<Item>>),
}

/// A quantified element of a fuzzy pattern.
#[derive(Debug)]
struct Item {
    node: Node,
    quantifier: Option<Translated>,
    /// Its position in the typed pattern.
    range: Range<usize>,
}

/// The reader of a fuzzy pattern: the characters are matched in order with any gaps, `\` giving
/// them their regex meaning, like in the "very nomagic" syntax of Vim.
struct FuzzyReader<'a> {
    typed: &'a str,
    position: usize,
    lines: Lines,
    as_text: &'a [SearchedAsText],
    /// The parts searched as text while reading, with why.
    errors: Vec<SearchedAsText>,
}

impl FuzzyReader<'_> {
    /// The escaped character at the position, if it starts with a `\` and isn't searched as text.
    fn peek_escaped(&self) -> Option<char> {
        if literal_end(self.as_text, self.position).is_some() {
            return None;
        }
        let mut chars = self.typed[self.position..].chars();
        match chars.next() {
            Some('\\') => chars.next(),
            _ => None,
        }
    }

    /// Read alternatives until the end, or until `\)` if `in_group`.
    fn alternatives(&mut self, in_group: bool) -> Vec<Vec<Item>> {
        let mut alternatives = vec![Vec::new()];
        loop {
            match self.peek_escaped() {
                Some(')') if in_group => return alternatives,
                Some('|') => {
                    self.position += 2;
                    alternatives.push(Vec::new());
                    continue;
                }
                _ => {}
            }
            if self.position >= self.typed.len() {
                return alternatives;
            }
            let item = self.item(in_group);
            alternatives
                .last_mut()
                .expect("there is an alternative")
                .push(item);
        }
    }

    /// Read a character searched as text, because of `reason`, if any.
    fn literal(&mut self, start: usize, reason: Option<&str>) -> Node {
        let c = self.typed[start..]
            .chars()
            .next()
            .expect("a character is read");
        let mut translated = Translated::default();
        match (c, self.lines) {
            (' ', Lines::Joined) => translated.push(JOINED_SEPARATORS, Some(start)),
            (' ', _) => translated.push(SEPARATORS, Some(start)),
            _ => translated.push_literal(c, start),
        }
        self.position = start + c.len_utf8();
        if let Some(reason) = reason {
            self.errors.push(SearchedAsText {
                range: start - 1..self.position,
                reason: reason.to_string(),
            });
        }
        Node::Characters(translated)
    }

    fn item(&mut self, in_group: bool) -> Item {
        let start = self.position;
        let node = self.node(in_group);
        let quantifier = self.quantifier();
        Item {
            node,
            quantifier,
            range: start..self.position,
        }
    }

    fn node(&mut self, in_group: bool) -> Node {
        let start = self.position;
        // A part searched as text is searched as plain characters: a `\` escaping a character is
        // dropped.
        if let Some(end) = literal_end(self.as_text, start) {
            let escapes = self.typed[start..end].starts_with('\\') && start + 1 < end;
            let start = if escapes { start + 1 } else { start };
            return self.literal(start, /* reason */ None);
        }
        let Some(escaped) = self.peek_escaped() else {
            return self.literal(start, /* reason */ None);
        };
        let after = start + 1 + escaped.len_utf8();
        let typed_regex = |regex: &str| {
            let mut translated = Translated::default();
            translated.push(regex, Some(start + 1));
            translated
        };
        let node = match escaped {
            '(' => {
                self.position = after;
                let alternatives = self.alternatives(/* in_group */ true);
                // An unclosed group ends with the pattern.
                if self.peek_escaped() == Some(')') {
                    self.position += 2;
                }
                return Node::Group(alternatives);
            }
            ')' if !in_group => {
                return self.literal(start + 1, Some("unopened group"));
            }
            '[' => return self.class(start),
            '.' => Node::Characters(typed_regex(".")),
            '^' => Node::Assertion(typed_regex("^")),
            '$' => Node::Assertion(typed_regex("$")),
            '<' | '>' => Node::Assertion(typed_regex(r"\b")),
            // Typed as in a regex.
            'd' | 'D' | 'S' | 'w' | 'W' | 't' => {
                let mut translated = Translated::default();
                translated.push_typed(&self.typed[start..after], start);
                Node::Characters(translated)
            }
            's' => Node::Characters(typed_regex(WHITESPACE)),
            'n' => Node::Characters(typed_regex(LINE_BREAK)),
            '\\' => {
                let mut translated = Translated::default();
                translated.push_literal('\\', start + 1);
                Node::Characters(translated)
            }
            '*' | '+' | '=' | '?' | '{' => {
                return self.literal(start + 1, Some("nothing to repeat"));
            }
            _ => return self.literal(start + 1, Some("unknown escape")),
        };
        self.position = after;
        node
    }

    /// Read the class starting with `\[` at `start`, ending at the next `]` or with the pattern.
    fn class(&mut self, start: usize) -> Node {
        let content_start = start + 2;
        let rest = &self.typed[content_start..];
        // A `]` right after the opening (and its negation) is a character of the class.
        let skipped = usize::from(rest.starts_with('^'));
        let skipped = skipped + usize::from(rest[skipped..].starts_with(']'));
        let mut escaped = false;
        let content_len = rest[skipped..]
            .char_indices()
            .find(|&(_, c)| {
                let is_end = !escaped && c == ']';
                escaped = !escaped && c == '\\';
                is_end
            })
            .map_or(rest.len(), |(offset, _)| skipped + offset);
        let mut translated = Translated::default();
        translated.push("[", Some(start + 1));
        translated.push_typed(&rest[..content_len], content_start);
        self.position = content_start + content_len;
        if self.typed[self.position..].starts_with(']') {
            translated.push_typed("]", self.position);
            self.position += 1;
        } else {
            translated.push("]", None);
        }
        Node::Characters(translated)
    }

    /// Read the quantifier at the position, if any.
    fn quantifier(&mut self) -> Option<Translated> {
        let start = self.position;
        let escaped = self.peek_escaped()?;
        let mut translated = Translated::default();
        match escaped {
            '*' | '+' | '?' => translated.push_typed(&escaped.to_string(), start + 1),
            '=' => translated.push("?", Some(start + 1)),
            '{' => {
                let rest = &self.typed[start + 2..];
                let len = rest
                    .find(|c: char| !(c.is_ascii_digit() || c == ','))
                    .unwrap_or(rest.len());
                translated.push("{", Some(start + 1));
                translated.push_typed(&rest[..len], start + 2);
                self.position = start + 2 + len;
                // `\}` closes it too, like in Vim.
                if self.typed[self.position..].starts_with('}') {
                    translated.push_typed("}", self.position);
                    self.position += 1;
                } else if self.typed[self.position..].starts_with("\\}") {
                    translated.push_typed("}", self.position + 1);
                    self.position += 2;
                } else {
                    translated.push("}", None);
                }
                return Some(translated);
            }
            _ => return None,
        }
        self.position = start + 2;
        Some(translated)
    }
}

/// Append the regex of `alternatives` to `translated`: the characters of each item captured (see
/// [`Highlighted::Captures`]), between gaps.
fn push_alternatives(translated: &mut Translated, alternatives: &[Vec<Item>]) {
    for (i, items) in alternatives.iter().enumerate() {
        if i > 0 {
            translated.push("|", None);
        }
        let mut previous_is_assertion = true;
        for item in items {
            let is_assertion = matches!(item.node, Node::Assertion(_));
            if !previous_is_assertion && !is_assertion {
                translated.push(GAP, None);
            }
            previous_is_assertion = is_assertion;
            match &item.node {
                Node::Characters(characters) => {
                    translated.push("(", None);
                    if item.quantifier.is_some() {
                        translated.push("(?:", None);
                    }
                    translated.regex.push_str(&characters.regex);
                    translated.origins.extend(&characters.origins);
                    if item.quantifier.is_some() {
                        translated.push(")", None);
                    }
                }
                Node::Assertion(assertion) => {
                    translated.regex.push_str(&assertion.regex);
                    translated.origins.extend(&assertion.origins);
                }
                Node::Group(group) => {
                    translated.push("(?:", None);
                    push_alternatives(translated, group);
                    translated.push(")", None);
                }
            }
            if let Some(quantifier) = &item.quantifier {
                translated.regex.push_str(&quantifier.regex);
                translated.origins.extend(&quantifier.origins);
            }
            if matches!(item.node, Node::Characters(_)) {
                translated.push(")", None);
            }
            translated.elements.push(item.range.clone());
            if let Node::Group(group) = &item.node {
                translated
                    .elements
                    .extend(group.iter().flatten().map(|item| item.range.clone()));
            }
        }
    }
}

/// The regex of the fuzzy pattern `typed[start..]`, the parts `as_text` being searched as text,
/// with the parts searched as text while reading it.
fn translate_fuzzy(
    typed: &str,
    start: usize,
    lines: Lines,
    as_text: &[SearchedAsText],
) -> (Translated, Vec<SearchedAsText>) {
    let mut reader = FuzzyReader {
        typed,
        position: start,
        lines,
        as_text,
        errors: Vec::new(),
    };
    let alternatives = reader.alternatives(/* in_group */ false);
    let mut translated = Translated::default();
    push_alternatives(&mut translated, &alternatives);
    (translated, reader.errors)
}

/// Why a regex can't be built.
enum BuildError {
    /// The part `span` (in bytes) of the regex is invalid, because of `reason`.
    Invalid { span: Range<usize>, reason: String },
    /// It needs this text appended to close what it opens.
    Unclosed(&'static str),
}

/// The matcher of `regex`, ignoring the case if `ignore_case`. The Rust engine is used, unless it
/// doesn't support the regex: PCRE2 is then used if `pcre2_allowed`.
fn build(regex: &str, ignore_case: bool, pcre2_allowed: bool) -> Result<Matcher, BuildError> {
    let parsed = ast::parse::Parser::new().parse(regex);
    let unsupported = match &parsed {
        Ok(ast) => match hir::translate::Translator::new().translate(regex, ast) {
            Ok(_) => false,
            Err(error) => {
                return Err(BuildError::Invalid {
                    span: error.span().start.offset..error.span().end.offset,
                    reason: error.kind().to_string(),
                });
            }
        },
        Err(error) => match error.kind() {
            ast::ErrorKind::GroupUnclosed => return Err(BuildError::Unclosed(")")),
            ast::ErrorKind::ClassUnclosed => return Err(BuildError::Unclosed("]")),
            ast::ErrorKind::RepetitionCountUnclosed => return Err(BuildError::Unclosed("}")),
            ast::ErrorKind::UnsupportedLookAround | ast::ErrorKind::UnsupportedBackreference
                if pcre2_allowed =>
            {
                true
            }
            kind => {
                return Err(BuildError::Invalid {
                    span: error.span().start.offset..error.span().end.offset,
                    reason: kind.to_string(),
                });
            }
        },
    };
    if unsupported {
        return pcre2::bytes::RegexBuilder::new()
            .caseless(ignore_case)
            .multi_line(true)
            .utf(true)
            .ucp(true)
            .build(regex)
            .map(Matcher::Pcre2)
            .map_err(|error| {
                let offset = error.offset().unwrap_or(0).min(regex.len());
                let end = regex[offset..]
                    .chars()
                    .next()
                    .map_or(offset, |c| offset + c.len_utf8());
                BuildError::Invalid {
                    span: offset..end,
                    reason: error.to_string(),
                }
            });
    }
    regex::RegexBuilder::new(regex)
        .case_insensitive(ignore_case)
        .multi_line(true)
        .build()
        .map(Matcher::Rust)
        .map_err(|error| BuildError::Invalid {
            span: 0..regex.len(),
            reason: error.to_string(),
        })
}

impl Pattern {
    /// The pattern `typed`, read with `settings` and its prefixes. `None` if nothing follows its
    /// prefixes.
    ///
    /// The invalid parts of the pattern are searched as text (see
    /// [`Self::searched_as_text`]), and what it opens without closing it is closed at its end.
    pub fn new(typed: &str, settings: SearchSettings) -> Option<Self> {
        let (syntax, case, start) = read_prefixes(typed, settings);
        let body = &typed[start..];
        if body.is_empty() {
            return None;
        }
        let ignore_case = match case {
            Case::Ignorecase => true,
            Case::Noignorecase => false,
            Case::Smartcase => !has_uppercase(body),
        };
        let lines = match syntax {
            // In a fuzzy pattern, they span lines like in regex mode.
            Syntax::Regex | Syntax::Fuzzy if has_escaped(body, &['s', 'n']) => Lines::Shown,
            Syntax::Regex => Lines::Shown,
            Syntax::Fuzzy | Syntax::Fixed if body.contains(' ') => Lines::Joined,
            Syntax::Fuzzy | Syntax::Fixed => Lines::One,
        };
        let highlighted = match syntax {
            Syntax::Fuzzy => Highlighted::Captures,
            Syntax::Regex | Syntax::Fixed => Highlighted::Whole,
        };
        let mut as_text: Vec<SearchedAsText> = Vec::new();
        let mut closings = String::new();
        loop {
            let (translated, reading_errors) = match syntax {
                Syntax::Fuzzy => translate_fuzzy(typed, start, lines, &as_text),
                Syntax::Regex => (
                    translate_regex(typed, start, &as_text, &closings),
                    Vec::new(),
                ),
                Syntax::Fixed => (translate_fixed(typed, start, lines), Vec::new()),
            };
            let error = match build(
                &translated.regex,
                ignore_case,
                /* pcre2_allowed */ syntax == Syntax::Regex,
            ) {
                Ok(matcher) => {
                    let mut searched_as_text: Vec<_> =
                        as_text.into_iter().chain(reading_errors).collect();
                    searched_as_text.sort_by_key(|searched| searched.range.start);
                    return Some(Self {
                        regex: translated.regex,
                        origins: translated.origins,
                        matcher,
                        lines,
                        highlighted,
                        searched_as_text,
                    });
                }
                Err(error) => error,
            };
            match error {
                BuildError::Unclosed(closing) => closings.push_str(closing),
                BuildError::Invalid { span, reason } => {
                    let range = translated
                        .typed_range(typed, span)
                        .filter(|range| {
                            !range.is_empty()
                                && range.start >= start
                                && as_text.iter().all(|searched| {
                                    searched.range.end <= range.start
                                        || range.end <= searched.range.start
                                })
                        })
                        // Searched as text from its first invalid part, if it can't be located.
                        .unwrap_or_else(|| {
                            let first = as_text
                                .iter()
                                .map(|searched| searched.range.start)
                                .min()
                                .unwrap_or(typed.len());
                            start..first
                        });
                    if range.is_empty() {
                        // Everything is already searched as text: it is a fixed pattern.
                        let translated = translate_fixed(typed, start, lines);
                        let matcher = build(&translated.regex, ignore_case, false)
                            .ok()
                            .expect("an escaped text is a valid regex");
                        return Some(Self {
                            regex: translated.regex,
                            origins: translated.origins,
                            matcher,
                            lines,
                            highlighted: Highlighted::Whole,
                            searched_as_text: as_text,
                        });
                    }
                    as_text.retain(|searched| {
                        searched.range.end <= range.start || range.end <= searched.range.start
                    });
                    as_text.push(SearchedAsText { range, reason });
                }
            }
        }
    }

    /// The searched regex, and by byte of it, the byte of the typed pattern it comes from. The
    /// syntax colors of the regex give those of the typed pattern.
    pub fn regex(&self) -> (&str, &[Option<usize>]) {
        (&self.regex, &self.origins)
    }

    /// The matches of the pattern in `runs`, in the order of the lines (see [`Match`]): the
    /// matches spanning lines span consecutive lines of a run (see [`Lines`]). An empty match is
    /// not a match. `None` once `cancellation` is set.
    pub fn matches(&self, runs: &[SearchedRun], cancellation: &AtomicBool) -> Option<Vec<Match>> {
        let mut matches = Vec::new();
        for run in runs {
            if cancellation.load(Ordering::Relaxed) {
                return None;
            }
            for unit in units(&run.lines, self.lines) {
                self.unit_matches(run, &unit, &mut matches);
            }
        }
        matches.sort_by_key(|found| (found.start.line_index, found.start.half, found.start.offset));
        Some(matches)
    }

    /// Append the matches of the pattern in `unit`, made of lines of `run`, to `matches`.
    fn unit_matches(&self, run: &SearchedRun, unit: &Unit, matches: &mut Vec<Match>) {
        let mut push = |range: Range<usize>, highlighted: Vec<Range<usize>>| {
            if range.is_empty() {
                return;
            }
            let start = unit.point(run, range.start, /* is_end */ false);
            let ranges = highlighted
                .into_iter()
                .flat_map(|range| unit.line_ranges(run, range))
                .collect();
            matches.push(Match { start, ranges });
        };
        match &self.matcher {
            Matcher::Rust(regex) => match self.highlighted {
                Highlighted::Whole => {
                    for found in regex.find_iter(&unit.text) {
                        push(found.range(), vec![found.range()]);
                    }
                }
                // The captures are slow to find: only from the start of each match.
                Highlighted::Captures => {
                    for found in regex.find_iter(&unit.text) {
                        let captures = regex
                            .captures_at(&unit.text, found.start())
                            .expect("the match starts there");
                        let whole = captures.get(0).expect("the whole match is captured");
                        let highlighted = captures
                            .iter()
                            .skip(1)
                            .flatten()
                            .map(|capture| capture.range())
                            .collect();
                        push(whole.range(), highlighted);
                    }
                }
            },
            Matcher::Pcre2(regex) => {
                for found in regex.find_iter(unit.text.as_bytes()).flatten() {
                    let range = found.start()..found.end();
                    push(range.clone(), vec![range]);
                }
            }
        }
    }
}

/// A position in a line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinePoint {
    /// See [`Row::line_index`](crate::view::Row::line_index).
    pub line_index: usize,
    pub half: Half,
    /// In bytes, in the text of the line (see [`SearchedLine::text`]).
    pub offset: usize,
}

/// A match of a pattern in a revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    /// Its first character, whose row is a stop of `n` and `p`.
    pub start: LinePoint,
    /// The highlighted text: by line, the line, its half and the range of its text, in bytes. The
    /// indentation and comment marker spanned at the start of a line aren't highlighted.
    pub ranges: Vec<(usize, Half, Range<usize>)>,
}

/// A line of a [`Unit`].
#[derive(Debug)]
struct UnitLine {
    /// Its position in the text of the unit.
    start: usize,
    /// Its index in its run.
    index: usize,
    /// The position of its first character in the unit in its text.
    offset: usize,
    /// Its length in the unit.
    len: usize,
}

/// Consecutive lines of a run searched as a single text, separated by `\n`.
#[derive(Debug)]
struct Unit {
    text: String,
    lines: Vec<UnitLine>,
}

impl Unit {
    /// The line containing the byte `position` of the text (the end of a line if `is_end`), and
    /// the position in it.
    fn point(&self, run: &SearchedRun, position: usize, is_end: bool) -> LinePoint {
        let unit_line = self
            .lines
            .iter()
            .rev()
            .find(|line| {
                if is_end {
                    line.start < position || line.start == 0
                } else {
                    line.start <= position
                }
            })
            .expect("the unit has a line at its start");
        let line = &run.lines[unit_line.index];
        LinePoint {
            line_index: line.line_index,
            half: run.half,
            offset: unit_line.offset + (position - unit_line.start).min(unit_line.len),
        }
    }

    /// The ranges of the lines of `run` that the bytes `range` of the text cover, by line, without
    /// the line breaks, nor the starts of the lines spanned but not highlighted.
    fn line_ranges<'a>(
        &'a self,
        run: &'a SearchedRun,
        range: Range<usize>,
    ) -> impl Iterator<Item = (usize, Half, Range<usize>)> + 'a {
        let half = run.half;
        let lines = &run.lines;
        self.lines.iter().filter_map(move |unit_line| {
            let start = range.start.max(unit_line.start);
            let end = range.end.min(unit_line.start + unit_line.len);
            if start >= end {
                return None;
            }
            let line: &SearchedLine = &lines[unit_line.index];
            let mut start = unit_line.offset + start - unit_line.start;
            // A match coming from the previous line spans the start of this one.
            if range.start < unit_line.start {
                start = start.max(line.continuation_start_len);
            }
            let end = unit_line.offset + end - unit_line.start;
            (start < end).then_some((line.line_index, half, start..end))
        })
    }
}

/// The units of `lines`, the lines of a run, a match spanning the `lines` given.
fn units(lines: &[SearchedLine], spanned: Lines) -> Vec<Unit> {
    let single = |index: usize| Unit {
        text: lines[index].text.clone(),
        lines: vec![UnitLine {
            start: 0,
            index,
            offset: 0,
            len: lines[index].text.len(),
        }],
    };
    match spanned {
        Lines::One => (0..lines.len()).map(single).collect(),
        Lines::Shown => {
            let mut unit = Unit { text: String::new(), lines: Vec::new() };
            for (index, line) in lines.iter().enumerate() {
                if index > 0 {
                    unit.text.push('\n');
                }
                unit.lines.push(UnitLine {
                    start: unit.text.len(),
                    index,
                    offset: 0,
                    len: line.text.len(),
                });
                unit.text.push_str(&line.text);
            }
            vec![unit]
        }
        Lines::Joined => {
            let mut units = Vec::new();
            let mut index = 0;
            while index < lines.len() {
                let mut unit = Unit { text: String::new(), lines: Vec::new() };
                loop {
                    let line = &lines[index];
                    let offset = if unit.lines.is_empty() {
                        0
                    } else {
                        unit.text.push('\n');
                        line.continuation_start_len.min(line.text.len())
                    };
                    let joins_next = line.joins_next && index + 1 < lines.len();
                    let text = &line.text[offset..];
                    let text = if joins_next { text.trim_end() } else { text };
                    unit.lines.push(UnitLine {
                        start: unit.text.len(),
                        index,
                        offset,
                        len: text.len(),
                    });
                    unit.text.push_str(text);
                    index += 1;
                    if !joins_next {
                        break;
                    }
                }
                units.push(unit);
            }
            units
        }
    }
}

/// A pattern of the history, with the direction it was searched in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    pub direction: Direction,
    pub pattern: String,
}

/// Number of patterns the history keeps: the oldest ones are forgotten.
const HISTORY_LEN: usize = 100;

/// The path of the history file, `$XDG_STATE_HOME/reedi/search-history`, if it can be located.
fn history_path() -> Option<PathBuf> {
    Some(
        config::base_directory("XDG_STATE_HOME", ".local/state")?
            .join(APPLICATION_DIRECTORY)
            .join("search-history"),
    )
}

/// The patterns of the history file `text`, the oldest first: one by line, after `/` (searched
/// forward) or `?` (backward).
fn parse_history(text: &str) -> Vec<HistoryEntry> {
    text.lines()
        .filter_map(|line| {
            let direction = match line.chars().next()? {
                '/' => Direction::Forward,
                '?' => Direction::Backward,
                _ => return None,
            };
            Some(HistoryEntry {
                direction,
                pattern: line[1..].to_string(),
            })
        })
        .collect()
}

/// The text of the history file of `entries`.
fn history_text(entries: &[HistoryEntry]) -> String {
    entries
        .iter()
        .map(|entry| {
            let direction = match entry.direction {
                Direction::Forward => '/',
                Direction::Backward => '?',
            };
            format!("{direction}{}\n", entry.pattern)
        })
        .collect()
}

/// `entries`, with `entry` added last, and removed from where it was, keeping the last
/// [`HISTORY_LEN`] ones.
fn with_entry(mut entries: Vec<HistoryEntry>, entry: HistoryEntry) -> Vec<HistoryEntry> {
    entries.retain(|kept| kept.pattern != entry.pattern);
    entries.push(entry);
    let excess = entries.len().saturating_sub(HISTORY_LEN);
    entries.drain(..excess);
    entries
}

/// The patterns of the history file, the oldest first. A missing or unreadable file has none.
pub fn read_history() -> Vec<HistoryEntry> {
    history_path()
        .and_then(|path| fs::read_to_string(path).ok())
        .map(|text| parse_history(&text))
        .unwrap_or_default()
}

/// Add `entry` to the history file, as the newest pattern, to what it has now (another reedi may
/// have added patterns), and return its patterns. A failure is ignored: the pattern is then
/// forgotten after this run.
pub fn save_in_history(entry: HistoryEntry) -> Vec<HistoryEntry> {
    let entries = with_entry(read_history(), entry);
    if let Some(path) = history_path() {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(path, history_text(&entries));
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(syntax: Syntax) -> SearchSettings {
        SearchSettings { syntax, ..SearchSettings::default() }
    }

    /// A run of `texts`, each line joining the next one if it ends with `+`, which is removed.
    fn run(texts: &[&str]) -> SearchedRun {
        SearchedRun {
            half: Half::Whole,
            lines: texts
                .iter()
                .enumerate()
                .map(|(line_index, text)| {
                    let joins_next = text.ends_with('+');
                    let text = text.trim_end_matches('+');
                    SearchedLine {
                        line_index,
                        text: text.to_string(),
                        joins_next,
                        continuation_start_len: text.len()
                            - text.trim_start_matches([' ', '/']).len(),
                    }
                })
                .collect(),
        }
    }

    /// The highlighted texts of each match of `typed` in `texts` (see [`run()`]), searched with
    /// `syntax`, their pieces joined by `|`.
    fn found(typed: &str, syntax: Syntax, texts: &[&str]) -> Vec<String> {
        let run = run(texts);
        let pattern = Pattern::new(typed, settings(syntax)).unwrap();
        pattern
            .matches(std::slice::from_ref(&run), &AtomicBool::new(false))
            .unwrap()
            .iter()
            .map(|found| {
                found
                    .ranges
                    .iter()
                    .map(|(line_index, _, range)| &run.lines[*line_index].text[range.clone()])
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .collect()
    }

    fn searched_as_text(typed: &str, syntax: Syntax) -> Vec<(String, String)> {
        Pattern::new(typed, settings(syntax))
            .unwrap()
            .searched_as_text
            .iter()
            .map(|searched| {
                (
                    typed[searched.range.clone()].to_string(),
                    searched.reason.clone(),
                )
            })
            .collect()
    }

    #[test]
    fn fuzzy_pattern_highlights_its_characters_in_order_with_gaps_inside_a_word() {
        assert_eq!(
            found("abc", Syntax::Fuzzy, &["a_b__c", "ab", "c", "a.bc"]),
            ["a|b|c"]
        );
        assert_eq!(
            found("tbldef", Syntax::Fuzzy, &["table_definition"]).len(),
            1
        );
        assert!(found("tbldef", Syntax::Fuzzy, &["table.definition"]).is_empty());
        // Accented letters are letters of the word.
        assert_eq!(found("cs", Syntax::Fuzzy, &["cafés"]), ["c|s"]);
    }

    #[test]
    fn fuzzy_space_matches_separators_between_words() {
        assert_eq!(
            found("tbl def", Syntax::Fuzzy, &["table.definition"]),
            ["t|b|l|.|d|e|f"]
        );
        assert!(found("tbl def", Syntax::Fuzzy, &["table_definition"]).is_empty());
        // The words of the pattern can start inside the words of the text.
        assert_eq!(
            found("tbl def", Syntax::Fuzzy, &["table - undefined"]).len(),
            1
        );
    }

    #[test]
    fn fuzzy_characters_other_than_a_space_are_in_the_same_word_as_their_neighbours() {
        assert_eq!(
            found("tbl.def", Syntax::Fuzzy, &["table.definition"]),
            ["t|b|l|.|d|e|f"]
        );
    }

    #[test]
    fn fuzzy_special_characters_are_text_unless_escaped() {
        assert_eq!(found("a.b", Syntax::Fuzzy, &["axb", "a.b"]), ["a|.|b"]);
        assert_eq!(found(r"a\.b", Syntax::Fuzzy, &["axb"]), ["a|x|b"]);
        assert_eq!(found(r"x\[0-9]\+", Syntax::Fuzzy, &["x_42"]), ["x|42"]);
    }

    #[test]
    fn fuzzy_unclosed_group_and_class_are_closed_at_the_end() {
        assert_eq!(found(r"a\(b", Syntax::Fuzzy, &["ab"]), ["a|b"]);
        assert_eq!(found(r"\[ab", Syntax::Fuzzy, &["b"]), ["b"]);
        assert!(searched_as_text(r"a\(b", Syntax::Fuzzy).is_empty());
    }

    #[test]
    fn faulty_parts_are_searched_as_text() {
        assert_eq!(
            searched_as_text(r"\qa", Syntax::Fuzzy),
            [(r"\q".to_string(), "unknown escape".to_string())]
        );
        assert_eq!(found(r"\qa", Syntax::Fuzzy, &["qa"]), ["q|a"]);
        assert_eq!(found(r"\[z-a]", Syntax::Fuzzy, &["[z-a]"]), ["[|z|-|a|]"]);
        assert_eq!(searched_as_text(r"\[z-a]", Syntax::Fuzzy)[0].0, r"\[z-a]");
        assert_eq!(found(r"[z-a]", Syntax::Regex, &["[z-a]"]), ["[z-a]"]);
        assert_eq!(found(r"+a", Syntax::Regex, &["+a"]), ["+a"]);
        assert_eq!(searched_as_text(r"a)", Syntax::Regex)[0].0, ")");
    }

    #[test]
    fn regex_unclosed_parts_are_closed_at_the_end() {
        assert_eq!(found("a(b|c", Syntax::Regex, &["ac"]), ["ac"]);
        assert_eq!(found("a[bc", Syntax::Regex, &["ac"]), ["ac"]);
        assert_eq!(found("ab{2", Syntax::Regex, &["abb"]), ["abb"]);
    }

    #[test]
    fn regex_unsupported_by_the_rust_engine_uses_pcre2() {
        assert_eq!(found(r"(?<=a)b", Syntax::Regex, &["ab", "cb"]), ["b"]);
        assert_eq!(found(r"(a)\1", Syntax::Regex, &["aa", "ab"]), ["aa"]);
    }

    #[test]
    fn prefixes_set_the_syntax_and_the_case() {
        assert_eq!(found(r"\Ra.c", Syntax::Fuzzy, &["abc"]), ["abc"]);
        assert_eq!(found(r"\Fa.c", Syntax::Regex, &["abc", "a.c"]), ["a.c"]);
        assert_eq!(found(r"\Za.c", Syntax::Regex, &["a.c"]), ["a|.|c"]);
        assert_eq!(found(r"\Ca", Syntax::Fixed, &["A", "a"]), ["a"]);
        assert_eq!(found(r"\IA", Syntax::Fixed, &["a"]), ["a"]);
        assert_eq!(found(r"\R\\d", Syntax::Fuzzy, &["1"]), ["1"]);
    }

    #[test]
    fn smartcase_ignores_the_case_unless_the_pattern_has_an_uppercase_letter() {
        assert_eq!(found("a", Syntax::Fixed, &["A"]), ["A"]);
        assert!(found("A", Syntax::Fixed, &["a"]).is_empty());
        // `\S` is the prefix of smartcase.
        assert_eq!(found(r"\\S", Syntax::Regex, &["a"]), ["a"]);
    }

    #[test]
    fn space_matches_a_joined_line_break_in_fuzzy_and_fixed_modes() {
        let texts = ["// a b+", "// c", "d e"];
        assert_eq!(found("b c", Syntax::Fixed, &texts), ["b|c"]);
        assert_eq!(found("b c", Syntax::Fuzzy, &texts), ["b|c"]);
        assert!(found("c d", Syntax::Fixed, &texts).is_empty());
    }

    #[test]
    fn regex_whitespace_spans_the_shown_lines_and_their_comment_markers() {
        let texts = ["// a b", "// c"];
        assert_eq!(found(r"b\sc", Syntax::Regex, &texts), ["b|c"]);
        assert_eq!(found(r"b\nc", Syntax::Regex, &texts), ["b|c"]);
        assert!(found(r"a\nb", Syntax::Regex, &texts).is_empty());
        assert_eq!(found(r"a\sb", Syntax::Regex, &texts), ["a b"]);
        assert_eq!(found(r"[\s]", Syntax::Regex, &["a b"]), [" "]);
    }

    #[test]
    fn empty_pattern_is_no_pattern() {
        assert!(Pattern::new("", SearchSettings::default()).is_none());
        assert!(Pattern::new(r"\R\I", SearchSettings::default()).is_none());
    }

    #[test]
    fn history_entry_moves_last_and_the_oldest_ones_are_forgotten() {
        let entry = |pattern: &str| HistoryEntry {
            direction: Direction::Forward,
            pattern: pattern.to_string(),
        };
        assert_eq!(
            with_entry(vec![entry("a"), entry("b")], entry("a")),
            [entry("b"), entry("a")]
        );
        let full: Vec<_> = (0..HISTORY_LEN).map(|i| entry(&i.to_string())).collect();
        let entries = with_entry(full, entry("new"));
        assert_eq!(entries.len(), HISTORY_LEN);
        assert_eq!(entries[0], entry("1"));
    }

    #[test]
    fn history_file_has_a_pattern_by_line_after_its_direction() {
        let entries = vec![
            HistoryEntry {
                direction: Direction::Forward,
                pattern: "a b".to_string(),
            },
            HistoryEntry {
                direction: Direction::Backward,
                pattern: "/c".to_string(),
            },
        ];
        let text = history_text(&entries);
        assert_eq!(text, "/a b\n?/c\n");
        assert_eq!(parse_history(&text), entries);
    }
}
