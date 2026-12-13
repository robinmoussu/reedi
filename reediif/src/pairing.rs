//! Pairing of the removed and added lines of a hunk, similar to what `delta` does: a removed line
//! is displayed next to an added line only if they are similar enough.

use std::cmp::Ordering;
use std::iter;
use std::ops::Range;
use std::sync::LazyLock;

use foldhash::HashMap;
use gix_imara_diff::Algorithm;
use gix_imara_diff::Diff;
use gix_imara_diff::Token;

use regex::Regex;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::model::DiffLine;
use crate::model::Hunk;
use crate::model::LineKind;

/// Lines are split into words (matching this regex), and the characters between them.
static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\w+").expect("the regex is valid"));

/// A row of a hunk: the indexes (in [`Hunk::lines`]) of the lines displayed in each half.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pair {
    pub before: Option<usize>,
    pub after: Option<usize>,
}

/// The rows of `hunk`, in order.
///
/// An unchanged line is displayed in both halves. Between two unchanged lines, the removed lines
/// and the added lines are split into units: the runs of lines each joining the next one (see
/// [`DiffLine::joins_next`]), compared as a whole (see [`UnitText`]). The units are paired
/// greedily: each removed unit is paired with the first following added unit that is similar
/// enough, and the added units skipped to find it are unpaired. A removed unit with no similar
/// added unit is unpaired. The lines of two paired units are displayed side by side, in order, the
/// extra lines of the longer unit alone.
///
/// Two units are similar enough if their distance is at most `max_distance`: the distance is the
/// proportion of their text that is modified, between 0 (identical) and 1 (nothing in common), with
/// each tab counting as `tab_width` spaces.
pub fn pairs(hunk: &Hunk, max_distance: f64, tab_width: usize) -> Vec<Pair> {
    runs(hunk)
        .into_iter()
        .flat_map(|run| match run {
            Run::Unchanged(indexes) => indexes
                .into_iter()
                .map(|index| Pair { before: Some(index), after: Some(index) })
                .collect(),
            Run::Modified { removed, added } => {
                pair_units(&hunk.lines, &removed, &added, max_distance, tab_width)
            }
        })
        .collect()
}

/// The lines of a hunk between two unchanged lines, or between two modified lines.
enum Run {
    /// The indexes of the unchanged lines.
    Unchanged(Vec<usize>),
    /// The units of the removed lines and of the added lines (see [`pairs()`]), each one the
    /// indexes of its lines.
    Modified {
        removed: Vec<Vec<usize>>,
        added: Vec<Vec<usize>>,
    },
}

/// The runs of the lines of `hunk`, in order.
fn runs(hunk: &Hunk) -> Vec<Run> {
    let lines: Vec<_> = hunk.lines.iter().enumerate().collect();
    lines
        .chunk_by(|(_, a), (_, b)| {
            (a.kind == LineKind::Unchanged) == (b.kind == LineKind::Unchanged)
        })
        .map(|group| {
            let indexes = |kind| {
                group
                    .iter()
                    .filter(move |(_, line)| line.kind == kind)
                    .map(|(index, _)| *index)
                    .collect::<Vec<_>>()
            };
            // The removed (or added) lines of a run are consecutive lines of their version.
            let units = |kind| {
                indexes(kind)
                    .chunk_by(|&previous, _| hunk.lines[previous].joins_next)
                    .map(<[usize]>::to_vec)
                    .collect()
            };
            if group[0].1.kind == LineKind::Unchanged {
                Run::Unchanged(indexes(LineKind::Unchanged))
            } else {
                Run::Modified {
                    removed: units(LineKind::Removed),
                    added: units(LineKind::Added),
                }
            }
        })
        .collect()
}

/// By line of `hunk`, the index of the unit it is in among `units` (see [`pairs()`]), whose lines
/// are added to it, `None` for an unchanged line.
fn unit_indexes(hunk: &Hunk, units: &mut Vec<Vec<usize>>) -> Vec<Option<usize>> {
    let mut unit_indexes = vec![None; hunk.lines.len()];
    for run in runs(hunk) {
        if let Run::Modified { removed, added } = run {
            for unit in removed.into_iter().chain(added) {
                for &index in &unit {
                    unit_indexes[index] = Some(units.len());
                }
                units.push(unit);
            }
        }
    }
    unit_indexes
}

/// The rows displaying the `removed` and `added` units of lines (indexes in `lines`), see
/// [`pairs()`].
fn pair_units(
    lines: &[DiffLine],
    removed: &[Vec<usize>],
    added: &[Vec<usize>],
    max_distance: f64,
    tab_width: usize,
) -> Vec<Pair> {
    // Each unit is compared with several others: it is prepared and tokenized once.
    let prepare = |units: &[Vec<usize>]| {
        units
            .iter()
            .map(|unit| prepared(&UnitText::new(lines, unit).text, tab_width))
            .collect::<Vec<_>>()
    };
    let (removed_texts, added_texts) = (prepare(removed), prepare(added));
    let mut ids = HashMap::default();
    let removed_tokens: Vec<_> = removed_texts
        .iter()
        .map(|text| tokenized(text, &mut ids))
        .collect();
    let added_tokens: Vec<_> = added_texts
        .iter()
        .map(|text| tokenized(text, &mut ids))
        .collect();
    // The rows of the lines of an unpaired unit.
    let alone = |unit: &[usize]| {
        unit.iter()
            .map(|&index| {
                if lines[index].kind == LineKind::Removed {
                    Pair { before: Some(index), after: None }
                } else {
                    Pair { before: None, after: Some(index) }
                }
            })
            .collect::<Vec<_>>()
    };
    let mut next = 0;
    let mut pairs: Vec<_> = removed
        .iter()
        .zip(&removed_tokens)
        .flat_map(|(before, before_tokens)| {
            let similar = added_tokens[next..]
                .iter()
                .position(|after_tokens| is_similar(before_tokens, after_tokens, max_distance));
            let rows: Vec<_> = match similar {
                Some(skipped) => {
                    let after = &added[next + skipped];
                    added[next..next + skipped]
                        .iter()
                        .flat_map(|unit| alone(unit))
                        .chain((0..before.len().max(after.len())).map(|position| Pair {
                            before: before.get(position).copied(),
                            after: after.get(position).copied(),
                        }))
                        .collect()
                }
                None => alone(before),
            };
            next += similar.map_or(0, |skipped| skipped + 1);
            rows
        })
        .collect();
    pairs.extend(added[next..].iter().flat_map(|unit| alone(unit)));
    pairs
}

/// The text of a unit of lines compared as a whole (see [`pairs()`]): its lines separated by a
/// space, without the whitespace ending each line but the last, nor the continuation start of each
/// line but the first (see [`DiffLine::continuation_start_len`]) and the whitespace after it.
struct UnitText {
    text: String,
    /// By line of the unit, its part of [`Self::text`].
    parts: Vec<UnitPart>,
}

/// The part of a line in the text of its unit (see [`UnitText`]).
struct UnitPart {
    /// The byte the part starts at in the text of the unit.
    text_start: usize,
    /// The byte the part starts at in the line.
    line_start: usize,
    len: usize,
}

impl UnitText {
    /// The text of the unit of the lines `unit` (indexes in `lines`).
    fn new(lines: &[DiffLine], unit: &[usize]) -> Self {
        let mut text = String::new();
        let parts = unit
            .iter()
            .enumerate()
            .map(|(position, &index)| {
                let line = &lines[index];
                let start = if position == 0 {
                    0
                } else {
                    // An invalid start is ignored.
                    let start = line.continuation_start_len;
                    let rest = line.text.get(start..).unwrap_or(&line.text);
                    line.text.len() - rest.trim_start().len()
                };
                let end = if position + 1 == unit.len() {
                    line.text.len()
                } else {
                    start + line.text[start..].trim_end().len()
                };
                if position > 0 {
                    text.push(' ');
                }
                let part = UnitPart {
                    text_start: text.len(),
                    line_start: start,
                    len: end - start,
                };
                text.push_str(&line.text[start..end]);
                part
            })
            .collect();
        Self { text, parts }
    }

    /// By line of the unit, the parts of the byte ranges `ranges` of the text of the unit that are
    /// in the line, as byte ranges of the line.
    fn line_ranges(&self, ranges: &[Range<usize>]) -> Vec<Vec<Range<usize>>> {
        self.parts
            .iter()
            .map(|part| {
                let part_end = part.text_start + part.len;
                let line_byte = |text_byte: usize| text_byte - part.text_start + part.line_start;
                ranges
                    .iter()
                    .filter_map(|range| {
                        let start = range.start.max(part.text_start);
                        let end = range.end.min(part_end);
                        if start < end {
                            Some(line_byte(start)..line_byte(end))
                        } else {
                            None
                        }
                    })
                    .collect()
            })
            .collect()
    }
}

/// By line of `hunk`, displayed as `pairs` says (see [`pairs()`]), the byte ranges of its words
/// that differ from the unit its unit is paired with (see [`changed_ranges()`]): `None` for an
/// unchanged line, and for a line of an unpaired unit.
pub fn changed_ranges_by_line(hunk: &Hunk, pairs: &[Pair]) -> Vec<Option<Vec<Range<usize>>>> {
    let mut units = Vec::new();
    let unit_indexes = unit_indexes(hunk, &mut units);
    let mut ranges = vec![None; hunk.lines.len()];
    for pair in pairs {
        let (Some(before), Some(after)) = (pair.before, pair.after) else {
            continue;
        };
        let (Some(removed_unit), Some(added_unit)) = (unit_indexes[before], unit_indexes[after])
        else {
            continue;
        };
        // The first row of two paired units displays their first lines.
        if units[removed_unit][0] != before {
            continue;
        }
        let (removed, added) = (&units[removed_unit], &units[added_unit]);
        let removed_text = UnitText::new(&hunk.lines, removed);
        let added_text = UnitText::new(&hunk.lines, added);
        let (removed_ranges, added_ranges) = changed_ranges(&removed_text.text, &added_text.text);
        for (indexes, text, unit_ranges) in [
            (removed, removed_text, removed_ranges),
            (added, added_text, added_ranges),
        ] {
            for (&index, line_ranges) in indexes.iter().zip(text.line_ranges(&unit_ranges)) {
                ranges[index] = Some(line_ranges);
            }
        }
    }
    ranges
}

/// By line of `hunk`, displayed as `pairs` says, whether it is a line of an unpaired unit (see
/// [`pairs()`]).
pub fn unpaired_lines(hunk: &Hunk, pairs: &[Pair]) -> Vec<bool> {
    let mut units = Vec::new();
    let unit_indexes = unit_indexes(hunk, &mut units);
    let mut is_paired = vec![false; units.len()];
    for pair in pairs {
        if let (Some(before), Some(after)) = (pair.before, pair.after) {
            for unit_index in [unit_indexes[before], unit_indexes[after]]
                .into_iter()
                .flatten()
            {
                is_paired[unit_index] = true;
            }
        }
    }
    unit_indexes
        .iter()
        .map(|unit_index| unit_index.is_some_and(|unit_index| !is_paired[unit_index]))
        .collect()
}

/// The tokens of `line`: its words, and each grapheme cluster between them.
fn tokenize(line: &str) -> Vec<&str> {
    if line.is_ascii() && !line.contains('\r') {
        ascii_tokens(line)
    } else {
        unicode_tokens(line)
    }
}

/// [`tokenize()`] for any line.
fn unicode_tokens(line: &str) -> Vec<&str> {
    let words: Vec<_> = WORD.find_iter(line).collect();
    let ends = iter::once(0).chain(words.iter().map(|word| word.end()));
    let starts = words
        .iter()
        .map(|word| word.start())
        .chain(iter::once(line.len()));
    let words = words
        .iter()
        .map(|word| Some(word.as_str()))
        .chain(iter::once(None));
    ends.zip(starts)
        .zip(words)
        .flat_map(|((end, start), word)| {
            line[end..start]
                .graphemes(/* is_extended */ true)
                .chain(word)
        })
        .collect()
}

/// [`tokenize()`] for an ASCII line without carriage return, in which the words are made of
/// `[A-Za-z0-9_]`, and each other character is a grapheme cluster.
fn ascii_tokens(line: &str) -> Vec<&str> {
    let bytes = line.as_bytes();
    let is_word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let mut start = 0;
    iter::from_fn(|| {
        let first = *bytes.get(start)?;
        let len = if is_word(first) {
            bytes[start..]
                .iter()
                .take_while(|&&byte| is_word(byte))
                .count()
        } else {
            1
        };
        let token = &line[start..start + len];
        start += len;
        Some(token)
    })
    .collect()
}

/// The distance between `before` and `after`, between 0 (identical) and 1 (nothing in common).
///
/// It is the width of the deleted and inserted text, divided by the width of all the text of both
/// lines (ignoring the whitespace at the edges of each group of tokens). Each tab counts as
/// `tab_width` spaces.
#[cfg(test)]
fn distance(before: &str, after: &str, tab_width: usize) -> f64 {
    compare(before, after, tab_width, tokens_distance)
}

/// The result of `comparison` on `before` and `after`, prepared and tokenized with `tab_width`.
#[cfg(test)]
fn compare<T>(
    before: &str,
    after: &str,
    tab_width: usize,
    comparison: impl Fn(&Tokenized, &Tokenized) -> T,
) -> T {
    let (before, after) = (prepared(before, tab_width), prepared(after, tab_width));
    let mut ids = HashMap::default();
    comparison(&tokenized(&before, &mut ids), &tokenized(&after, &mut ids))
}

/// `line` as it is tokenized: with each tab replaced by `tab_width` spaces, and followed by a
/// newline.
pub(crate) fn prepared(line: &str, tab_width: usize) -> String {
    line.replace('\t', &" ".repeat(tab_width)) + "\n"
}

/// A prepared line (see [`prepared()`]), tokenized for its comparisons with other lines.
pub(crate) struct Tokenized<'a> {
    text: &'a str,
    tokens: Vec<&'a str>,
    /// The offset in `text` of each token, then the length of `text`: the tokens cover it.
    offsets: Vec<usize>,
    /// The tokens, interned: equal tokens have the same id.
    ids: Vec<Token>,
    /// Width of all the tokens.
    width: usize,
    /// Width of the tokens without whitespace, which the distance never trims.
    nonblank_width: usize,
    /// The id and the width of each token, and whether it has whitespace, sorted by id.
    sorted: Vec<(u32, usize, bool)>,
}

impl Tokenized<'_> {
    /// The ids of the tokens containing an alphanumeric character.
    pub(crate) fn alphanumeric_ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.tokens
            .iter()
            .zip(&self.ids)
            .filter(|(token, _)| token.chars().any(char::is_alphanumeric))
            .map(|(_, id)| id.0)
    }

    /// The width of the text of the tokens `tokens`, without the whitespace at both ends.
    fn trimmed_width(&self, tokens: Range<usize>) -> usize {
        self.text[self.offsets[tokens.start]..self.offsets[tokens.end]]
            .trim()
            .width()
    }
}

/// `text` tokenized, its tokens interned in `ids`.
pub(crate) fn tokenized<'a>(text: &'a str, ids: &mut HashMap<&'a str, u32>) -> Tokenized<'a> {
    let tokens = tokenize(text);
    let offsets = offsets(&tokens);
    let token_ids = tokens
        .iter()
        .map(|token| intern(token, ids))
        .collect::<Vec<_>>();
    let mut sorted: Vec<_> = tokens
        .iter()
        .zip(&token_ids)
        .map(|(token, id)| (*id, token.width(), token.chars().any(char::is_whitespace)))
        .collect();
    let token_ids = token_ids.into_iter().map(Token).collect();
    sorted.sort_unstable();
    let width = sorted.iter().map(|(_, width, _)| width).sum();
    let nonblank_width = sorted
        .iter()
        .filter(|(_, _, has_whitespace)| !has_whitespace)
        .map(|(_, width, _)| width)
        .sum();
    Tokenized {
        text,
        tokens,
        offsets,
        ids: token_ids,
        width,
        nonblank_width,
        sorted,
    }
}

/// The width of the tokens `x` and `y` (see [`Tokenized::sorted`]) have in common, counted as many
/// times as they are in both, and of those without whitespace.
fn common_widths(x: &[(u32, usize, bool)], y: &[(u32, usize, bool)]) -> (usize, usize) {
    let (mut i, mut j, mut common, mut common_nonblank) = (0, 0, 0, 0);
    while i < x.len() && j < y.len() {
        match x[i].0.cmp(&y[j].0) {
            Ordering::Less => i += 1,
            Ordering::Greater => j += 1,
            Ordering::Equal => {
                let (_, width, has_whitespace) = x[i];
                common += width;
                if !has_whitespace {
                    common_nonblank += width;
                }
                i += 1;
                j += 1;
            }
        }
    }
    (common, common_nonblank)
}

/// Whether the [`distance()`] between the lines tokenized as `x` and `y` is at most
/// `max_distance`.
pub(crate) fn is_similar(x: &Tokenized, y: &Tokenized, max_distance: f64) -> bool {
    let exceeds_max_distance = |changed: usize, kept: usize| {
        changed > 0 && changed as f64 / (changed + 2 * kept) as f64 > max_distance
    };
    // A lower bound of the distance from the widths alone, the cheapest: at most the narrowest
    // line is common, and at least the difference of their widths without whitespace is changed.
    if exceeds_max_distance(
        x.nonblank_width.abs_diff(y.nonblank_width),
        x.width.min(y.width),
    ) {
        return false;
    }
    // A tighter lower bound, still much cheaper than the distance: the kept tokens are common to
    // both lines, so at least the tokens without whitespace that aren't common are changed, and at
    // most the common tokens are kept.
    let (common, common_nonblank) = common_widths(&x.sorted, &y.sorted);
    if exceeds_max_distance(
        x.nonblank_width + y.nonblank_width - 2 * common_nonblank,
        common,
    ) {
        return false;
    }
    tokens_distance(x, y) <= max_distance
}

/// The [`distance()`] between the lines tokenized as `x` and `y`.
///
/// The kept tokens are found by `gix-imara-diff`, with the Myers algorithm, like the lines of the
/// hunks.
pub(crate) fn tokens_distance(x: &Tokenized, y: &Tokenized) -> f64 {
    let mut diff = Diff::default();
    // `num_tokens` is only used by the histogram algorithm.
    diff.compute_with(Algorithm::Myers, &x.ids, &y.ids, /* num_tokens */ 0);
    let (kept_start, changed, kept) =
        diff.hunks()
            .fold((0, 0, 0), |(kept_start, changed, kept), hunk| {
                let (before, after) = (indexes(&hunk.before), indexes(&hunk.after));
                (
                    before.end,
                    changed + x.trimmed_width(before.clone()) + y.trimmed_width(after),
                    kept + x.trimmed_width(kept_start..before.start),
                )
            });
    let kept = kept + x.trimmed_width(kept_start..x.tokens.len());
    let total = changed + 2 * kept;
    if total > 0 {
        changed as f64 / total as f64
    } else {
        0.0
    }
}

/// The parts of `before` and `after` that differ: the byte ranges of their tokens (words, and each
/// grapheme cluster between them, whitespace included) that are not kept, the consecutive ones
/// merged. The kept tokens are found like for the distance (see [`tokens_distance()`]), but on the
/// text as is: a tab differs from spaces.
pub fn changed_ranges(before: &str, after: &str) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
    let mut ids = HashMap::default();
    let (before_ids, before_offsets) = interned_tokens(before, &mut ids);
    let (after_ids, after_offsets) = interned_tokens(after, &mut ids);
    let mut diff = Diff::default();
    // `num_tokens` is only used by the histogram algorithm.
    diff.compute_with(
        Algorithm::Myers,
        &before_ids,
        &after_ids,
        /* num_tokens */ 0,
    );
    let byte_range =
        |offsets: &[usize], tokens: Range<usize>| offsets[tokens.start]..offsets[tokens.end];
    diff.hunks().fold(
        (Vec::new(), Vec::new()),
        |(mut before_ranges, mut after_ranges), hunk| {
            let (removed, added) = (indexes(&hunk.before), indexes(&hunk.after));
            if !removed.is_empty() {
                before_ranges.push(byte_range(&before_offsets, removed));
            }
            if !added.is_empty() {
                after_ranges.push(byte_range(&after_offsets, added));
            }
            (before_ranges, after_ranges)
        },
    )
}

/// The tokens of `line` (see [`tokenize()`]), interned in `ids`, and the offset of each one in
/// `line`, then the length of `line`.
fn interned_tokens<'a>(line: &'a str, ids: &mut HashMap<&'a str, u32>) -> (Vec<Token>, Vec<usize>) {
    let tokens = tokenize(line);
    let token_ids = tokens
        .iter()
        .map(|token| Token(intern(token, ids)))
        .collect();
    (token_ids, offsets(&tokens))
}

/// The id of `token` in `ids`, added if it isn't there yet: equal tokens have the same id.
fn intern<'a>(token: &'a str, ids: &mut HashMap<&'a str, u32>) -> u32 {
    let next_id = u32::try_from(ids.len()).expect("fewer tokens than u32::MAX");
    *ids.entry(token).or_insert(next_id)
}

/// The offset of each of the consecutive `tokens` from the start of the first one, then the
/// length of all of them.
fn offsets(tokens: &[&str]) -> Vec<usize> {
    iter::once(0)
        .chain(tokens.iter().scan(0, |offset, token| {
            *offset += token.len();
            Some(*offset)
        }))
        .collect()
}

/// The indexes of the tokens of a range of `gix-imara-diff`.
fn indexes(range: &Range<u32>) -> Range<usize> {
    range.start as usize..range.end as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::LineKind::Added;
    use crate::model::LineKind::Removed;
    use crate::model::LineKind::Unchanged;
    use crate::test_support::line;

    /// No line of these tests has a tab between non-whitespace characters, so the tab width doesn't
    /// change their distances.
    const TAB_WIDTH: usize = 4;

    /// The lines of these tests are similar if at least half of their text is kept.
    const MAX_DISTANCE: f64 = 0.5;

    fn hunk(lines: &[(LineKind, &str)]) -> Hunk {
        Hunk {
            before_first_line: 1,
            after_first_line: 1,
            lines: lines.iter().map(|(kind, text)| line(*kind, text)).collect(),
        }
    }

    /// The pairs, as `(before, after)` tuples.
    fn pairs_of(
        max_distance: f64,
        lines: &[(LineKind, &str)],
    ) -> Vec<(Option<usize>, Option<usize>)> {
        pairs(&hunk(lines), max_distance, TAB_WIDTH)
            .into_iter()
            .map(|pair| (pair.before, pair.after))
            .collect()
    }

    /// The texts of the `ranges` of `line`.
    fn texts<'a>(line: &'a str, ranges: &[Range<usize>]) -> Vec<&'a str> {
        ranges.iter().map(|range| &line[range.clone()]).collect()
    }

    #[test]
    fn changed_ranges_are_the_tokens_not_kept() {
        let (before, after) = ("let a = b + c;", "let a = d + c * 2;");
        let (removed, added) = changed_ranges(before, after);
        assert_eq!(texts(before, &removed), ["b"]);
        assert_eq!(texts(after, &added), ["d", " * 2"]);
    }

    #[test]
    fn changed_ranges_are_only_the_whitespace_added_or_removed() {
        // Each space is a token: only the removed ones differ (which ones is up to the diff
        // algorithm), not the whole runs of spaces.
        let before = "        a  b";
        let (removed, added) = changed_ranges(before, "    a b");
        assert_eq!(texts(before, &removed), ["    ", " "]);
        assert_eq!(added, Vec::<Range<usize>>::new());
    }

    #[test]
    fn changed_ranges_tell_a_tab_from_spaces() {
        let (before, after) = ("\ta", "    a");
        let (removed, added) = changed_ranges(before, after);
        assert_eq!(texts(before, &removed), ["\t"]);
        assert_eq!(texts(after, &added), ["    "]);
    }

    #[test]
    fn changed_ranges_of_identical_lines_are_empty() {
        assert_eq!(changed_ranges("a b", "a b"), (vec![], vec![]));
    }

    #[test]
    fn changed_ranges_are_byte_ranges_of_whole_grapheme_clusters() {
        // `é` (written as `e` followed by a combining acute accent) is a single grapheme cluster
        // of 3 bytes, `\u{200b}` a single one between the words `ca` and `ches`.
        let (before, after) = ("caches \u{e9}t\u{e9}", "ca\u{200b}ches e\u{301}t\u{e9}");
        let (removed, added) = changed_ranges(before, after);
        assert_eq!(texts(before, &removed), ["caches", "\u{e9}t\u{e9}"]);
        assert_eq!(texts(after, &added), ["ca\u{200b}ches", "e\u{301}t\u{e9}"]);
    }

    #[test]
    fn tokens_are_words_and_grapheme_clusters() {
        assert_eq!(tokenize("ab cd\n"), ["ab", " ", "cd", "\n"]);
        assert_eq!(tokenize("  a.é\n"), [" ", " ", "a", ".", "é", "\n"]);
        assert_eq!(tokenize("!\n"), ["!", "\n"]);
    }

    #[test]
    fn lines_are_similar_if_their_distance_is_at_most_the_maximum() {
        // Lines of close widths, with few tokens in common, and of widths different enough for the
        // distance to be above the maximum whatever their content. `ab cdef` is exactly at
        // `MAX_DISTANCE` from `ab`, and `ab cdefg` just above, though their widths differ the most
        // a similar line allows. `a    b` has more whitespace than text.
        let lines = [
            "let a = b;",
            "let c = d;",
            "fn main() {}",
            "x",
            "let a = b; // a comment much longer than the code before it",
            "\tlet a = b;",
            "ab",
            "ab cdef",
            "ab cdefg",
            "a    b",
        ];
        for max_distance in [0.0, 0.25, MAX_DISTANCE, 0.75, 1.0] {
            for before in lines {
                for after in lines {
                    let similar = compare(before, after, TAB_WIDTH, |x, y| {
                        is_similar(x, y, max_distance)
                    });
                    let distance = distance(before, after, TAB_WIDTH);
                    assert_eq!(
                        similar,
                        distance <= max_distance,
                        "{before:?}, {after:?}, {max_distance}"
                    );
                }
            }
        }
    }

    #[test]
    fn ascii_lines_are_tokenized_like_any_line() {
        let all_but_carriage_return: String = (0..=127_u8)
            .map(char::from)
            .filter(|&c| c != '\r')
            .collect();
        for line in [
            "",
            "a",
            " a",
            "let a_1 = b2(c);\n",
            all_but_carriage_return.as_str(),
        ] {
            assert_eq!(ascii_tokens(line), unicode_tokens(line), "{line:?}");
        }
    }

    #[test]
    fn distance_of_identical_lines_is_zero() {
        assert_eq!(distance("let a = b;", "let a = b;", TAB_WIDTH), 0.0);
        // Whitespace doesn't count.
        assert_eq!(distance("a b", "a  b\t", TAB_WIDTH), 0.0);
    }

    #[test]
    fn distance_of_lines_with_nothing_in_common_is_one() {
        assert_eq!(distance("abc", "def", TAB_WIDTH), 1.0);
    }

    #[test]
    fn distance_is_the_proportion_of_modified_text() {
        // `let ` and ` = 1;` are kept (3 + 4 columns, in both lines), `a` is replaced by `b`.
        assert_eq!(distance("let a = 1;", "let b = 1;", TAB_WIDTH), 2.0 / 16.0);
    }

    #[test]
    fn unchanged_lines_are_paired_with_themselves() {
        assert_eq!(
            // Even if no modification is similar enough.
            pairs_of(
                /* max_distance */ 0.0,
                &[(Unchanged, "a"), (Unchanged, "b")]
            ),
            [(Some(0), Some(0)), (Some(1), Some(1))]
        );
    }

    #[test]
    fn similar_lines_are_paired() {
        assert_eq!(
            pairs_of(
                MAX_DISTANCE,
                &[
                    (Unchanged, "fn a() {"),
                    (Removed, "    let x = 1;"),
                    (Removed, "    let y = 2;"),
                    (Added, "    let x = 10;"),
                    (Added, "    let y = 20;"),
                    (Unchanged, "}"),
                ]
            ),
            [
                (Some(0), Some(0)),
                (Some(1), Some(3)),
                (Some(2), Some(4)),
                (Some(5), Some(5))
            ]
        );
    }

    #[test]
    fn dissimilar_lines_are_unpaired() {
        assert_eq!(
            pairs_of(MAX_DISTANCE, &[(Removed, "abc"), (Added, "def")]),
            [(Some(0), None), (None, Some(1))]
        );
    }

    #[test]
    fn added_lines_skipped_to_find_a_similar_one_are_unpaired() {
        assert_eq!(
            pairs_of(
                MAX_DISTANCE,
                &[
                    (Removed, "let value = compute(input);"),
                    (Added, "// The input is validated first."),
                    (Added, "let value = compute(&input);"),
                    (Added, "return value;"),
                ]
            ),
            [(None, Some(1)), (Some(0), Some(2)), (None, Some(3))]
        );
    }

    #[test]
    fn removed_and_added_only_lines_are_unpaired() {
        assert_eq!(
            // Even if any two lines are similar enough.
            pairs_of(
                /* max_distance */ 1.0,
                &[
                    (Unchanged, "a"),
                    (Removed, "b"),
                    (Unchanged, "c"),
                    (Added, "d")
                ]
            ),
            [
                (Some(0), Some(0)),
                (Some(1), None),
                (Some(2), Some(2)),
                (None, Some(3))
            ]
        );
    }

    /// A line of `kind` joining the next one (see [`DiffLine::joins_next`]), whose first
    /// `continuation_start_len` bytes are ignored when it continues the previous one.
    fn joined(kind: LineKind, text: &str, continuation_start_len: usize) -> DiffLine {
        DiffLine {
            joins_next: true,
            continuation_start_len,
            ..line(kind, text)
        }
    }

    /// A line of `kind` ending its unit, whose first `continuation_start_len` bytes are ignored
    /// when it continues the previous one.
    fn last(kind: LineKind, text: &str, continuation_start_len: usize) -> DiffLine {
        DiffLine {
            continuation_start_len,
            ..line(kind, text)
        }
    }

    fn hunk_of(lines: Vec<DiffLine>) -> Hunk {
        Hunk {
            before_first_line: 1,
            after_first_line: 1,
            lines,
        }
    }

    /// The pairs, as `(before, after)` tuples.
    fn tuples(pairs: &[Pair]) -> Vec<(Option<usize>, Option<usize>)> {
        pairs.iter().map(|pair| (pair.before, pair.after)).collect()
    }

    /// The texts of the changed ranges of each line of `hunk`, displayed as `pairs` says.
    fn changes<'a>(hunk: &'a Hunk, pairs: &[Pair]) -> Vec<Vec<&'a str>> {
        changed_ranges_by_line(hunk, pairs)
            .into_iter()
            .zip(&hunk.lines)
            .map(|(ranges, line)| texts(&line.text, &ranges.unwrap_or_default()))
            .collect()
    }

    #[test]
    fn rewrapped_statement_has_no_changes() {
        // The continuation lines are indented differently.
        let hunk = hunk_of(vec![
            joined(Removed, "call(first, second,", 0),
            last(Removed, "    third);", 4),
            joined(Added, "call(first,", 0),
            last(Added, "        second, third);", 8),
        ]);
        let pairs = pairs(&hunk, MAX_DISTANCE, TAB_WIDTH);
        assert_eq!(tuples(&pairs), [(Some(0), Some(2)), (Some(1), Some(3))]);
        assert_eq!(changes(&hunk, &pairs), vec![Vec::<&str>::new(); 4]);
    }

    #[test]
    fn rewrapped_comment_ignores_the_comment_markers() {
        let hunk = hunk_of(vec![
            joined(Removed, "// one two three", 0),
            last(Removed, "// four", 2),
            joined(Added, "// one two", 0),
            last(Added, "// three four", 2),
        ]);
        let pairs = pairs(&hunk, MAX_DISTANCE, TAB_WIDTH);
        assert_eq!(changes(&hunk, &pairs), vec![Vec::<&str>::new(); 4]);
    }

    #[test]
    fn changes_of_a_rewrapped_statement_are_in_their_lines() {
        let hunk = hunk_of(vec![
            joined(Removed, "call(first, second,", 0),
            last(Removed, "    third);", 4),
            joined(Added, "call(first,", 0),
            last(Added, "    Second, third,);", 4),
        ]);
        let pairs = pairs(&hunk, MAX_DISTANCE, TAB_WIDTH);
        assert_eq!(
            changes(&hunk, &pairs),
            [vec!["second"], vec![], vec![], vec!["Second", ","]]
        );
    }

    #[test]
    fn extra_lines_of_a_paired_unit_are_alone_but_paired() {
        let hunk = hunk_of(vec![
            joined(Removed, "one two", 0),
            joined(Removed, "three four", 0),
            last(Removed, "five", 0),
            joined(Added, "one two three", 0),
            last(Added, "four five", 0),
        ]);
        let pairs = pairs(&hunk, MAX_DISTANCE, TAB_WIDTH);
        assert_eq!(
            tuples(&pairs),
            [(Some(0), Some(3)), (Some(1), Some(4)), (Some(2), None)]
        );
        assert_eq!(unpaired_lines(&hunk, &pairs), [false; 5]);
    }

    #[test]
    fn dissimilar_units_are_unpaired() {
        let hunk = hunk_of(vec![
            joined(Removed, "one two", 0),
            last(Removed, "three", 0),
            last(Added, "four", 0),
        ]);
        let pairs = pairs(&hunk, MAX_DISTANCE, TAB_WIDTH);
        assert_eq!(unpaired_lines(&hunk, &pairs), [true; 3]);
        assert_eq!(changed_ranges_by_line(&hunk, &pairs), [None, None, None]);
    }
}
