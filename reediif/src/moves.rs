//! Detection of the lines moved within a revision: a removed line and an added line that are not
//! displayed side by side, but are identical or similar enough (see [`moves()`]).

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ops::Range;

use foldhash::HashMap;

use crate::model::FileDiff;
use crate::model::LineKind;
use crate::pairing::Pair;
use crate::pairing::Tokenized;
use crate::pairing::is_similar;
use crate::pairing::prepared;
use crate::pairing::tokenized;
use crate::pairing::tokens_distance;

/// The number of alphanumeric characters (counted on the left side) a block of moved lines needs,
/// like git.
pub const MIN_BLOCK_ALPHANUMERICS_COUNT: usize = 20;

/// The prefixes of doc comment and doctest lines (see [`doc_prefix_len()`]). The longest ones
/// first, since a prefix can start with another one.
const DOC_PREFIXES: [&str; 5] = ["///", "//!", ">>>", "...", "#"];

/// The largest number of removed lines, and of added lines, a text or a word can be found in to be
/// rare: identical lines whose text is more frequent don't make their neighbors considered, and a
/// more frequent word doesn't make the lines of different files containing it compared.
const MAX_RARE_LINES_COUNT: usize = 8;

/// A line of a revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LineId {
    /// Index of the file among the files of the revision.
    pub file_index: usize,
    /// Index of the hunk among the hunks of the file.
    pub hunk_index: usize,
    /// Index of the line among the lines of the hunk.
    pub line_index: usize,
}

/// The moved lines of a revision, with the lines they are matched with on the other side.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Moves(HashMap<LineId, Vec<LineId>>);

impl Moves {
    /// The lines `line` is matched with, in their order in the revision, if it is moved.
    pub fn matches(&self, line: LineId) -> Option<&[LineId]> {
        self.0.get(&line).map(Vec::as_slice)
    }

    /// Each moved line, with the lines it is matched with, in no particular order.
    pub fn iter(&self) -> impl Iterator<Item = (LineId, &[LineId])> {
        self.0.iter().map(|(line, found)| (*line, found.as_slice()))
    }
}

/// The moved lines of the revision of `files`, whose lines are displayed as `pairs` says (by file,
/// then by hunk).
///
/// A removed line and an added line that aren't displayed side by side are compared ignoring the
/// whitespace at both ends of each one, and the start of each line given by `ignored_lens` (by
/// file, hunk and line, its length in bytes), like the prefix of a doc comment, so that a block
/// moved from documentation to code (or back) is matched. They are similar
/// if they are at most `max_distance` apart (see [`crate::pairing::pairs()`]), and matched if:
/// - they are identical, and their text is rare (see [`MAX_RARE_LINES_COUNT`]),
/// - or they are similar and in the same file (identical lines with a frequent text excepted),
/// - or they are similar, and their closest non-blank lines above or below are matched with each
///   other,
/// - or they are similar, in different files, share a rare word, and form a run of at least 2
///   such pairs following each other on both sides (see [`similar_runs()`]).
///
/// A match between non-identical lines is then dropped if both of its lines have a better match
/// (nearer), and a match only found in a run if one of its lines has one.
///
/// A line without alphanumeric character is only matched through its neighbors, and a blank line
/// (empty once compared, see [`RevisionLines::compared()`]) only through [`blank_pairs()`]. The consecutive pairs
/// of matched non-blank lines, whose lines are consecutive on both sides (ignoring the blank
/// lines), form a block. A block whose lines on the left side have fewer than
/// [`MIN_BLOCK_ALPHANUMERICS_COUNT`] alphanumeric characters isn't moved. A line matched with
/// several lines is duplicated (or deduplicated): all its matches are kept.
pub fn moves(
    files: &[FileDiff],
    pairs: &[Vec<Vec<Pair>>],
    ignored_lens: &[Vec<Vec<usize>>],
    max_distance: f64,
    tab_width: usize,
) -> Moves {
    let revision_lines = RevisionLines { files, ignored_lens };
    let candidates = Candidates::new(revision_lines, pairs);
    if candidates.removed.is_empty() || candidates.added.is_empty() {
        return Moves::default();
    }
    let texts = |lines: &[LineId]| {
        lines
            .iter()
            .map(|line| prepared(revision_lines.compared(*line), tab_width))
            .collect::<Vec<_>>()
    };
    let (removed_texts, added_texts) = (texts(&candidates.removed), texts(&candidates.added));
    let mut ids = foldhash::HashMap::default();
    let removed_tokens: Vec<_> = removed_texts
        .iter()
        .map(|text| tokenized(text, &mut ids))
        .collect();
    let added_tokens: Vec<_> = added_texts
        .iter()
        .map(|text| tokenized(text, &mut ids))
        .collect();
    let has_alphanumeric = |text: &str| text.chars().any(char::is_alphanumeric);
    let similar = |removed: usize, added: usize| {
        is_similar(&removed_tokens[removed], &added_tokens[added], max_distance)
    };
    let mut removed_counts: HashMap<&str, usize> = HashMap::default();
    removed_texts
        .iter()
        .for_each(|text| *removed_counts.entry(text.as_str()).or_default() += 1);
    let mut added_by_text: HashMap<&str, Vec<usize>> = HashMap::default();
    added_texts.iter().enumerate().for_each(|(added, text)| {
        added_by_text.entry(text.as_str()).or_default().push(added);
    });
    let is_rare = |text: &str| {
        removed_counts.get(text).copied().unwrap_or(0) <= MAX_RARE_LINES_COUNT
            && added_by_text.get(text).map_or(0, Vec::len) <= MAX_RARE_LINES_COUNT
    };
    // The pairs `(removed, added)`, by index in the candidates.
    let mut matched = BTreeSet::new();
    removed_texts
        .iter()
        .enumerate()
        .filter(|(_, text)| has_alphanumeric(text) && is_rare(text))
        .for_each(|(removed, text)| {
            added_by_text
                .get(text.as_str())
                .into_iter()
                .flatten()
                .for_each(|&added| {
                    matched.insert((removed, added));
                });
        });
    let added_has_alphanumeric: Vec<_> = added_texts
        .iter()
        .map(|text| has_alphanumeric(text))
        .collect();
    (0..candidates.removed.len())
        .filter(|&removed| has_alphanumeric(&removed_texts[removed]))
        .for_each(|removed| {
            candidates
                .added_of_file(candidates.removed[removed].file_index)
                .filter(|&added| {
                    added_has_alphanumeric[added]
                        && (removed_texts[removed] != added_texts[added]
                            || is_rare(&removed_texts[removed]))
                })
                .filter(|&added| similar(removed, added))
                .for_each(|added| {
                    matched.insert((removed, added));
                });
        });
    let seeds: Vec<_> = matched.iter().copied().collect();
    add_neighbors(&mut matched, seeds, &candidates, similar);
    let runs_only = similar_runs(
        &candidates,
        &removed_tokens,
        &added_tokens,
        &matched,
        similar,
    );
    matched.extend(runs_only.iter().copied());
    add_neighbors(
        &mut matched,
        runs_only.iter().copied().collect(),
        &candidates,
        similar,
    );
    let distance = |removed: usize, added: usize| {
        if removed_texts[removed] == added_texts[added] {
            0.0
        } else {
            tokens_distance(&removed_tokens[removed], &added_tokens[added])
        }
    };
    let matched = without_worse_matches(matched, &runs_only, distance);
    let blocks = blocks(&matched, &candidates);
    let moved_blocks: Vec<_> = blocks
        .into_iter()
        .filter(|block| {
            block
                .iter()
                .map(|(removed, _)| {
                    removed_texts[*removed]
                        .chars()
                        .filter(|c| c.is_alphanumeric())
                        .count()
                })
                .sum::<usize>()
                >= MIN_BLOCK_ALPHANUMERICS_COUNT
        })
        .collect();
    let mut moves: HashMap<LineId, Vec<LineId>> = HashMap::default();
    moved_blocks.iter().for_each(|block| {
        let lines = block
            .iter()
            .map(|&(removed, added)| (candidates.removed[removed], candidates.added[added]));
        let blank_lines = block.iter().zip(&block[1..]).flat_map(
            |((removed_upper, added_upper), (removed_lower, added_lower))| {
                blank_pairs(
                    files,
                    &blank_candidates_between(
                        revision_lines,
                        &candidates.removed,
                        candidates.removed[*removed_upper],
                        candidates.removed[*removed_lower],
                    ),
                    &blank_candidates_between(
                        revision_lines,
                        &candidates.added,
                        candidates.added[*added_upper],
                        candidates.added[*added_lower],
                    ),
                )
            },
        );
        lines.chain(blank_lines).for_each(|(removed, added)| {
            moves.entry(removed).or_default().push(added);
            moves.entry(added).or_default().push(removed);
        });
    });
    moves
        .values_mut()
        .for_each(|matches| matches.sort_unstable());
    Moves(moves)
}

/// Add to `matched` the similar pairs (see `similar`) of the closest non-blank lines above or below
/// the lines of the `pending` pairs, then of the pairs added, until no pair is added.
fn add_neighbors(
    matched: &mut BTreeSet<(usize, usize)>,
    mut pending: Vec<(usize, usize)>,
    candidates: &Candidates,
    similar: impl Fn(usize, usize) -> bool,
) {
    while let Some((removed, added)) = pending.pop() {
        [
            (
                candidates.removed_above[removed],
                candidates.added_above[added],
            ),
            (
                candidates.removed_below[removed],
                candidates.added_below[added],
            ),
        ]
        .into_iter()
        .filter_map(|(removed, added)| Some((removed?, added?)))
        .filter(|pair| !matched.contains(pair) && similar(pair.0, pair.1))
        .collect::<Vec<_>>()
        .into_iter()
        .for_each(|pair| {
            matched.insert(pair);
            pending.push(pair);
        });
    }
}

/// The similar pairs (see `similar`) of lines of different files, not in `matched`, that share a
/// rare word (an alphanumeric token found in at most [`MAX_RARE_LINES_COUNT`] added lines), and
/// whose closest non-blank lines above or below form another such pair.
///
/// Comparing only the lines sharing a rare word keeps the number of comparisons close to the number
/// of lines, where comparing every removed line with every added line of the revision wouldn't.
fn similar_runs(
    candidates: &Candidates,
    removed_tokens: &[Tokenized],
    added_tokens: &[Tokenized],
    matched: &BTreeSet<(usize, usize)>,
    similar: impl Fn(usize, usize) -> bool,
) -> BTreeSet<(usize, usize)> {
    let mut added_by_word: HashMap<u32, Vec<usize>> = HashMap::default();
    added_tokens.iter().enumerate().for_each(|(added, tokens)| {
        tokens
            .alphanumeric_ids()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .for_each(|id| added_by_word.entry(id).or_default().push(added));
    });
    let similar_pairs: BTreeSet<_> = removed_tokens
        .iter()
        .enumerate()
        .flat_map(|(removed, tokens)| {
            tokens
                .alphanumeric_ids()
                .filter_map(|id| added_by_word.get(&id))
                .filter(|added_lines| added_lines.len() <= MAX_RARE_LINES_COUNT)
                .flatten()
                .copied()
                .filter(|&added| {
                    candidates.removed[removed].file_index != candidates.added[added].file_index
                })
                .collect::<BTreeSet<_>>()
                .into_iter()
                .map(move |added| (removed, added))
        })
        .filter(|pair| !matched.contains(pair) && similar(pair.0, pair.1))
        .collect();
    similar_pairs
        .iter()
        .copied()
        .filter(|&(removed, added)| {
            [
                (
                    candidates.removed_above[removed],
                    candidates.added_above[added],
                ),
                (
                    candidates.removed_below[removed],
                    candidates.added_below[added],
                ),
            ]
            .into_iter()
            .any(|neighbors| match neighbors {
                (Some(removed), Some(added)) => similar_pairs.contains(&(removed, added)),
                _ => false,
            })
        })
        .collect()
}

/// `matched` without the pairs whose two lines both have a better match (one at a smaller
/// `distance`), nor the pairs of `runs_only` one of whose lines has a better match.
fn without_worse_matches(
    matched: BTreeSet<(usize, usize)>,
    runs_only: &BTreeSet<(usize, usize)>,
    distance: impl Fn(usize, usize) -> f64,
) -> BTreeSet<(usize, usize)> {
    let distances: HashMap<(usize, usize), f64> = matched
        .iter()
        .map(|&(removed, added)| ((removed, added), distance(removed, added)))
        .collect();
    let mut best_of_removed: HashMap<usize, f64> = HashMap::default();
    let mut best_of_added: HashMap<usize, f64> = HashMap::default();
    distances.iter().for_each(|(&(removed, added), &distance)| {
        let best = best_of_removed.entry(removed).or_insert(distance);
        *best = best.min(distance);
        let best = best_of_added.entry(added).or_insert(distance);
        *best = best.min(distance);
    });
    matched
        .into_iter()
        .filter(|pair| {
            let distance = distances[pair];
            let (removed_has_better, added_has_better) = (
                best_of_removed[&pair.0] < distance,
                best_of_added[&pair.1] < distance,
            );
            if runs_only.contains(pair) {
                !removed_has_better && !added_has_better
            } else {
                !(removed_has_better && added_has_better)
            }
        })
        .collect()
}

/// The blocks of the `matched` pairs, in order of appearance on the left side (then on the right
/// side): the pairs following each other on both sides.
fn blocks(matched: &BTreeSet<(usize, usize)>, candidates: &Candidates) -> Vec<Vec<(usize, usize)>> {
    let mut blocks: Vec<Vec<(usize, usize)>> = Vec::new();
    // The block of each pair that can be followed by the pair below it on both sides.
    let mut block_ending_with: BTreeMap<(usize, usize), usize> = BTreeMap::new();
    for &(removed, added) in matched {
        let previous = candidates.removed_above[removed]
            .zip(candidates.added_above[added])
            .and_then(|previous| block_ending_with.remove(&previous));
        let block_index = match previous {
            Some(block_index) => {
                blocks[block_index].push((removed, added));
                block_index
            }
            None => {
                blocks.push(vec![(removed, added)]);
                blocks.len() - 1
            }
        };
        block_ending_with.insert((removed, added), block_index);
    }
    blocks
}

/// The blank lines of `candidates` (sorted) strictly between the lines `upper` and `lower` of the
/// same hunk.
fn blank_candidates_between(
    revision_lines: RevisionLines,
    candidates: &[LineId],
    upper: LineId,
    lower: LineId,
) -> Vec<LineId> {
    (upper.line_index + 1..lower.line_index)
        .map(|line_index| LineId { line_index, ..upper })
        .filter(|line| revision_lines.is_blank(*line) && candidates.binary_search(line).is_ok())
        .collect()
}

/// The pairs of the blank lines `removed` and `added`, which lie between the same two lines of a
/// block: first the ones with the same text (whitespace included), then the others from the top.
/// The lines left over are not moved.
fn blank_pairs(files: &[FileDiff], removed: &[LineId], added: &[LineId]) -> Vec<(LineId, LineId)> {
    let mut added_left: Vec<_> = added.iter().copied().map(Some).collect();
    let mut removed_left = Vec::new();
    let mut pairs: Vec<_> = removed
        .iter()
        .filter_map(|&removed| {
            let same_text = added_left
                .iter_mut()
                .find(|added| added.is_some_and(|added| text(files, added) == text(files, removed)))
                .and_then(Option::take);
            if same_text.is_none() {
                removed_left.push(removed);
            }
            Some((removed, same_text?))
        })
        .collect();
    pairs.extend(
        removed_left
            .into_iter()
            .zip(added_left.into_iter().flatten()),
    );
    pairs
}

/// The removed and added lines of a revision that are not displayed side by side, which can be
/// moved, with their closest non-blank neighbors in their version of the file.
struct Candidates {
    removed: Vec<LineId>,
    added: Vec<LineId>,
    /// For each removed candidate, the removed candidate that is the closest non-blank line above
    /// it in the before version, if any.
    removed_above: Vec<Option<usize>>,
    removed_below: Vec<Option<usize>>,
    /// For each added candidate, the added candidate that is the closest non-blank line above it in
    /// the after version, if any.
    added_above: Vec<Option<usize>>,
    added_below: Vec<Option<usize>>,
}

impl Candidates {
    fn new(revision_lines: RevisionLines, pairs: &[Vec<Vec<Pair>>]) -> Self {
        let files = revision_lines.files;
        let unpaired = |kind: LineKind| {
            files
                .iter()
                .zip(pairs)
                .enumerate()
                .flat_map(|(file_index, (file, file_pairs))| {
                    file.hunks.iter().zip(file_pairs).enumerate().flat_map(
                        move |(hunk_index, (_, hunk_pairs))| {
                            hunk_pairs.iter().filter_map(move |pair| {
                                match (kind, pair.before, pair.after) {
                                    (LineKind::Removed, Some(line_index), None)
                                    | (LineKind::Added, None, Some(line_index)) => {
                                        Some(LineId { file_index, hunk_index, line_index })
                                    }
                                    _ => None,
                                }
                            })
                        },
                    )
                })
                .collect::<Vec<_>>()
        };
        let (mut removed, mut added) = (unpaired(LineKind::Removed), unpaired(LineKind::Added));
        removed.sort_unstable();
        added.sort_unstable();
        let neighbors = |lines: &[LineId], other_kind: LineKind| {
            let positions: HashMap<LineId, usize> = lines
                .iter()
                .enumerate()
                .map(|(index, line)| (*line, index))
                .collect();
            // The closest non-blank line to `line` in its version (skipping the lines of the
            // other one), in the direction `step`, if it is a candidate.
            let next = |line: &LineId, step: isize| {
                let hunk_lines = &files[line.file_index].hunks[line.hunk_index].lines;
                let mut line_index = line.line_index;
                loop {
                    line_index = line_index.checked_add_signed(step)?;
                    let neighbor = hunk_lines.get(line_index)?;
                    let neighbor_id = LineId { line_index, ..*line };
                    if neighbor.kind != other_kind && !revision_lines.is_blank(neighbor_id) {
                        return positions.get(&neighbor_id).copied();
                    }
                }
            };
            (
                lines.iter().map(|line| next(line, -1)).collect::<Vec<_>>(),
                lines.iter().map(|line| next(line, 1)).collect::<Vec<_>>(),
            )
        };
        let (removed_above, removed_below) = neighbors(&removed, LineKind::Added);
        let (added_above, added_below) = neighbors(&added, LineKind::Removed);
        Self {
            removed,
            added,
            removed_above,
            removed_below,
            added_above,
            added_below,
        }
    }

    /// The indexes of the added candidates of the file `file_index`.
    fn added_of_file(&self, file_index: usize) -> Range<usize> {
        self.added
            .partition_point(|line| line.file_index < file_index)
            ..self
                .added
                .partition_point(|line| line.file_index <= file_index)
    }
}

/// Length, in bytes, of the start of `text` up to the end of the prefix of a doc comment or doctest
/// line (`///`, `//!`, `#`, `>>>`, `...`) it starts with after its indentation, if any (0
/// otherwise).
pub fn doc_prefix_len(text: &str) -> usize {
    let indentation_len = text.len() - text.trim_start().len();
    DOC_PREFIXES
        .iter()
        .find(|prefix| text[indentation_len..].starts_with(*prefix))
        .map_or(0, |prefix| indentation_len + prefix.len())
}

/// The lines of a revision, with the start of each one ignored when they are compared (see
/// [`moves()`]).
#[derive(Clone, Copy)]
struct RevisionLines<'a> {
    files: &'a [FileDiff],
    /// By file, hunk and line, the length of its ignored start, in bytes.
    ignored_lens: &'a [Vec<Vec<usize>>],
}

impl<'a> RevisionLines<'a> {
    /// `line` as moved lines are compared: without its ignored start, nor the whitespace at both
    /// ends of the rest.
    fn compared(self, line: LineId) -> &'a str {
        let ignored_len = self.ignored_lens[line.file_index][line.hunk_index][line.line_index];
        text(self.files, line)
            .get(ignored_len..)
            .unwrap_or_default()
            .trim()
    }

    /// Whether `line` is blank once compared (see [`Self::compared()`]), like a line of whitespace
    /// or an empty doc comment line.
    fn is_blank(self, line: LineId) -> bool {
        self.compared(line).is_empty()
    }
}

/// The text of `line` in `files`.
fn text(files: &[FileDiff], line: LineId) -> &str {
    &files[line.file_index].hunks[line.hunk_index].lines[line.line_index].text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::LineKind::Added;
    use crate::model::LineKind::Removed;
    use crate::model::LineKind::Unchanged;
    use crate::pairing::pairs;
    use crate::test_support::line;
    use crate::test_support::modified;

    /// Like the settings of `reedi`.
    const MAX_PAIRING_DISTANCE: f64 = 0.6;
    const MAX_MOVE_DISTANCE: f64 = 0.4;
    const TAB_WIDTH: usize = 4;

    /// Lines long enough (more than [`MIN_BLOCK_ALPHANUMERICS_COUNT`] alphanumeric characters) to
    /// be a block alone, and with nothing in common with each other.
    const LONG: [&str; 4] = [
        "let configuration = Configuration::read_from_the_disk();",
        "    terminal.enter_the_alternate_screen_and_hide_the_cursor();",
        "fn record_the_statistics_of_this_eviction(cache: &Cache) {}",
        "assert_eq!(parse_duration(\"1h30m\"), Ok(Duration::from_secs(5400)));",
    ];

    /// A file at `path` modified by a single hunk of `lines` (kind and text).
    fn file(path: &str, lines: &[(LineKind, &str)]) -> FileDiff {
        modified(
            path,
            lines.iter().map(|(kind, text)| line(*kind, text)).collect(),
        )
    }

    fn moves_of(files: &[FileDiff]) -> Moves {
        let pairs: Vec<Vec<Vec<Pair>>> = files
            .iter()
            .map(|file| {
                file.hunks
                    .iter()
                    .map(|hunk| pairs(hunk, MAX_PAIRING_DISTANCE, TAB_WIDTH))
                    .collect()
            })
            .collect();
        let ignored_lens: Vec<Vec<Vec<usize>>> = files
            .iter()
            .map(|file| {
                file.hunks
                    .iter()
                    .map(|hunk| {
                        hunk.lines
                            .iter()
                            .map(|line| doc_prefix_len(&line.text))
                            .collect()
                    })
                    .collect()
            })
            .collect();
        moves(files, &pairs, &ignored_lens, MAX_MOVE_DISTANCE, TAB_WIDTH)
    }

    /// The line `line_index` of the single hunk of the file `file_index`.
    fn id(file_index: usize, line_index: usize) -> LineId {
        LineId { file_index, hunk_index: 0, line_index }
    }

    /// The lines matched with the line `line_index` of the file `file_index`.
    fn matched(moves: &Moves, file_index: usize, line_index: usize) -> &[LineId] {
        moves
            .matches(id(file_index, line_index))
            .unwrap_or_default()
    }

    #[test]
    fn identical_lines_moved_across_files_are_matched_in_a_block() {
        let files = [
            file("a.rs", &[(Removed, LONG[0]), (Removed, LONG[1])]),
            file("b.rs", &[(Added, LONG[0]), (Added, LONG[1])]),
        ];
        let moves = moves_of(&files);
        assert_eq!(matched(&moves, 0, 0), [id(1, 0)]);
        assert_eq!(matched(&moves, 0, 1), [id(1, 1)]);
        assert_eq!(matched(&moves, 1, 1), [id(0, 1)]);
    }

    #[test]
    fn whitespace_at_both_ends_is_ignored() {
        let files = [
            file("a.rs", &[(Removed, LONG[0])]),
            file("b.rs", &[(Added, &format!("\t  {}  ", LONG[0]))]),
        ];
        assert_eq!(matched(&moves_of(&files), 0, 0).len(), 1);
    }

    #[test]
    fn blocks_of_fewer_than_20_alphanumeric_characters_are_not_moved() {
        // 10 alphanumeric characters: `leta1letb2`.
        let files = [
            file("a.rs", &[(Removed, "let a = 1;"), (Removed, "let b = 2;")]),
            file("b.rs", &[(Added, "let a = 1;"), (Added, "let b = 2;")]),
        ];
        assert_eq!(moves_of(&files), Moves::default());
    }

    #[test]
    fn similar_lines_of_a_file_are_matched() {
        // Two groups of modified lines, so that the lines are not displayed side by side.
        let edited = LONG[0].replace("let configuration", "let settings");
        let files = [file(
            "a.rs",
            &[(Removed, LONG[0]), (Unchanged, LONG[2]), (Added, &edited)],
        )];
        assert_eq!(matched(&moves_of(&files), 0, 0), [id(0, 2)]);
    }

    #[test]
    fn similar_lines_of_different_files_are_matched_only_next_to_a_match() {
        let edited = LONG[0].replace("let configuration", "let settings");
        let alone = [
            file("a.rs", &[(Removed, LONG[0])]),
            file("b.rs", &[(Added, &edited)]),
        ];
        assert_eq!(moves_of(&alone), Moves::default());
        // Below an identical line.
        let below_a_match = [
            file("a.rs", &[(Removed, LONG[1]), (Removed, LONG[0])]),
            file("b.rs", &[(Added, LONG[1]), (Added, &edited)]),
        ];
        assert_eq!(matched(&moves_of(&below_a_match), 0, 1), [id(1, 1)]);
    }

    #[test]
    fn neighbors_of_similar_neighbors_are_matched() {
        // Only the first line is identical: the third one is matched through the second one.
        let (second, third) = (
            LONG[0].replace("let configuration", "let settings"),
            LONG[1].replace("terminal", "screen"),
        );
        let files = [
            file(
                "a.rs",
                &[(Removed, LONG[3]), (Removed, LONG[0]), (Removed, LONG[1])],
            ),
            file(
                "b.rs",
                &[(Added, LONG[3]), (Added, &second), (Added, &third)],
            ),
        ];
        let moves = moves_of(&files);
        assert_eq!(matched(&moves, 0, 2), [id(1, 2)]);
    }

    #[test]
    fn lines_without_alphanumeric_characters_are_only_matched_next_to_a_match() {
        let files = [
            file(
                "a.rs",
                &[(Removed, LONG[0]), (Removed, "}"), (Removed, "}")],
            ),
            file("b.rs", &[(Added, "}"), (Added, LONG[0]), (Added, "}")]),
        ];
        let moves = moves_of(&files);
        // The first `}` is below the moved line on both sides, the second one isn't.
        assert_eq!(matched(&moves, 0, 1), [id(1, 2)]);
        assert_eq!(matched(&moves, 0, 2), []);
        assert_eq!(matched(&moves, 1, 0), []);
    }

    #[test]
    fn lines_displayed_side_by_side_are_not_moved() {
        let files = [
            file("a.rs", &[(Removed, LONG[0]), (Added, LONG[0])]),
            file("b.rs", &[(Added, LONG[0])]),
        ];
        let moves = moves_of(&files);
        assert_eq!(matched(&moves, 0, 0), []);
        assert_eq!(matched(&moves, 1, 0), []);
    }

    #[test]
    fn lines_matched_with_several_lines_are_duplicated() {
        let files = [
            file("a.rs", &[(Removed, LONG[0])]),
            file("b.rs", &[(Added, LONG[0])]),
            file("c.rs", &[(Added, LONG[0])]),
        ];
        let moves = moves_of(&files);
        assert_eq!(matched(&moves, 0, 0), [id(1, 0), id(2, 0)]);
        assert_eq!(matched(&moves, 2, 0), [id(0, 0)]);
    }

    #[test]
    fn swapped_blocks_are_matched() {
        // The blocks are swapped on the right side.
        let files = [
            file(
                "a.rs",
                &[(Removed, LONG[0]), (Unchanged, LONG[2]), (Removed, LONG[1])],
            ),
            file(
                "b.rs",
                &[(Added, LONG[1]), (Unchanged, LONG[3]), (Added, LONG[0])],
            ),
        ];
        let moves = moves_of(&files);
        assert_eq!(matched(&moves, 0, 0), [id(1, 2)]);
        assert_eq!(matched(&moves, 0, 2), [id(1, 0)]);
    }

    #[test]
    fn reindented_blocks_are_matched() {
        // Like an inline script of an HTML file moved to a JavaScript file.
        let files = [
            file(
                "index.html",
                &[
                    (Removed, &format!("      {}", LONG[0])),
                    (Removed, &format!("        {}", LONG[1])),
                ],
            ),
            file(
                "rows.js",
                &[(Added, LONG[0]), (Added, &format!("  {}", LONG[1]))],
            ),
        ];
        let moves = moves_of(&files);
        assert_eq!(matched(&moves, 0, 0), [id(1, 0)]);
        assert_eq!(matched(&moves, 0, 1), [id(1, 1)]);
    }

    #[test]
    fn blocks_moved_from_doc_comments_to_code_are_matched() {
        let files = [
            file(
                "lib.rs",
                &[
                    (Removed, &format!("/// {}", LONG[0])),
                    (Removed, &format!("///     {}", LONG[1])),
                ],
            ),
            file(
                "tests.rs",
                &[(Added, LONG[0]), (Added, &format!("    {}", LONG[1]))],
            ),
            file("lib.py", &[(Removed, &format!("    >>> {}", LONG[3]))]),
            file("test_lib.py", &[(Added, &format!("    {}", LONG[3]))]),
        ];
        let moves = moves_of(&files);
        assert_eq!(matched(&moves, 0, 0), [id(1, 0)]);
        assert_eq!(matched(&moves, 0, 1), [id(1, 1)]);
        assert_eq!(matched(&moves, 2, 0), [id(3, 0)]);
    }

    #[test]
    fn doc_prefixes_are_found_only_at_the_start_of_a_line() {
        assert_eq!(doc_prefix_len("  /// let a = 1;  "), 5);
        assert_eq!(doc_prefix_len("#[test]"), 1);
        assert_eq!(doc_prefix_len("let a = 1; // ///"), 0);
    }

    #[test]
    fn neighbors_are_the_closest_non_blank_lines() {
        let edited = LONG[0].replace("let configuration", "let settings");
        let files = [
            file(
                "a.rs",
                &[(Removed, LONG[1]), (Removed, ""), (Removed, LONG[0])],
            ),
            file("b.rs", &[(Added, LONG[1]), (Added, &edited)]),
        ];
        let moves = moves_of(&files);
        assert_eq!(matched(&moves, 0, 2), [id(1, 1)]);
        // Only removed: not moved.
        assert_eq!(matched(&moves, 0, 1), []);
    }

    #[test]
    fn blank_lines_inside_a_block_are_moved_with_it() {
        let files = [
            file(
                "a.rs",
                &[(Removed, LONG[0]), (Removed, ""), (Removed, LONG[1])],
            ),
            file("b.rs", &[(Added, LONG[0]), (Added, "  "), (Added, LONG[1])]),
        ];
        assert_eq!(matched(&moves_of(&files), 0, 1), [id(1, 1)]);
    }

    #[test]
    fn blank_lines_with_the_same_whitespace_are_paired_first() {
        let files = [
            file(
                "a.rs",
                &[
                    (Removed, LONG[0]),
                    (Removed, ""),
                    (Removed, "  "),
                    (Removed, LONG[1]),
                ],
            ),
            file("b.rs", &[(Added, LONG[0]), (Added, "  "), (Added, LONG[1])]),
        ];
        let moves = moves_of(&files);
        assert_eq!(matched(&moves, 0, 2), [id(1, 1)]);
        assert_eq!(matched(&moves, 0, 1), []);
    }

    #[test]
    fn other_blank_lines_are_paired_from_the_top() {
        let files = [
            file(
                "a.rs",
                &[
                    (Removed, LONG[0]),
                    (Removed, ""),
                    (Removed, ""),
                    (Removed, LONG[1]),
                ],
            ),
            file("b.rs", &[(Added, LONG[0]), (Added, "  "), (Added, LONG[1])]),
        ];
        let moves = moves_of(&files);
        assert_eq!(matched(&moves, 0, 1), [id(1, 1)]);
        assert_eq!(matched(&moves, 0, 2), []);
    }

    #[test]
    fn blank_lines_at_the_edges_of_a_block_are_not_moved() {
        let files = [
            file("a.rs", &[(Removed, ""), (Removed, LONG[0]), (Removed, "")]),
            file("b.rs", &[(Added, ""), (Added, LONG[0]), (Added, "")]),
        ];
        let moves = moves_of(&files);
        assert_eq!(matched(&moves, 0, 1), [id(1, 1)]);
        assert_eq!(matched(&moves, 0, 0), []);
        assert_eq!(matched(&moves, 0, 2), []);
    }

    #[test]
    fn empty_doc_comment_lines_are_blank() {
        let files = [
            file(
                "lib.rs",
                &[
                    (Removed, &format!("/// {}", LONG[0])),
                    (Removed, "///"),
                    (Removed, &format!("/// {}", LONG[1])),
                ],
            ),
            file(
                "tests.rs",
                &[(Added, LONG[0]), (Added, ""), (Added, LONG[1])],
            ),
        ];
        assert_eq!(matched(&moves_of(&files), 0, 1), [id(1, 1)]);
    }

    #[test]
    fn similar_lines_farther_apart_than_the_move_distance_are_not_matched() {
        // Close enough to be displayed side by side (0.48), but not to be moved.
        let files = [file(
            "README.md",
            &[
                (Removed, "- [Line numbers](#line-numbers)"),
                (Unchanged, LONG[2]),
                (Added, "### Line numbers"),
            ],
        )];
        assert_eq!(moves_of(&files), Moves::default());
    }

    #[test]
    fn runs_of_similar_lines_of_different_files_are_matched_without_matched_neighbor() {
        // Both lines are edited, and their neighbors are not moved.
        let files = [
            file(
                "lib.rs",
                &[
                    (Unchanged, LONG[2]),
                    (Removed, "/// assert_eq!(parse_duration(\"3h\"), None);"),
                    (Removed, "/// assert_eq!(parse_duration(\"s\"), None);"),
                ],
            ),
            file(
                "tests.rs",
                &[
                    (Added, LONG[3]),
                    (
                        Added,
                        "    assert_eq!(parse_duration(\"3h\"), None, \"unknown unit\");",
                    ),
                    (
                        Added,
                        "    assert_eq!(parse_duration(\"s\"), None, \"missing value\");",
                    ),
                ],
            ),
        ];
        let moves = moves_of(&files);
        assert_eq!(matched(&moves, 0, 1), [id(1, 1)]);
        assert_eq!(matched(&moves, 0, 2), [id(1, 2)]);
    }

    #[test]
    fn match_of_different_lines_is_dropped_if_both_lines_have_a_better_one() {
        // `client.rs` line 1 is nearer to `connection.rs` line 1, and `backoff.rs` line 1 is
        // identical to `retry.rs` line 0.
        let (timeout, nearer, farther) = (
            "const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);",
            "const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);",
            "const CONNECT_TIMEOUT: Duration = Duration::from_millis(500);",
        );
        let files = [
            file("client.rs", &[(Removed, LONG[0]), (Removed, timeout)]),
            file("connection.rs", &[(Added, LONG[0]), (Added, nearer)]),
            file("retry.rs", &[(Removed, farther)]),
            file("backoff.rs", &[(Added, LONG[0]), (Added, farther)]),
        ];
        assert_eq!(matched(&moves_of(&files), 0, 1), [id(1, 1)]);
    }

    #[test]
    fn match_only_found_in_a_run_is_dropped_if_one_line_has_a_better_one() {
        // The rows of a table, deleted, and the last one added in another file: only the
        // identical row is matched.
        let rows = [
            (
                "    <td><a href=\"https://packages.example.org/arch/git-delta\">Arch</a></td>",
                "    <td><code>pacman install git-delta</code></td>",
            ),
            (
                "    <td><a href=\"https://packages.example.org/openbsd/git-delta\">OpenBSD</a></td>",
                "    <td><code>pkg install git-delta</code></td>",
            ),
        ];
        let files = [
            file(
                "README.md",
                &[
                    (Removed, rows[0].0),
                    (Removed, rows[0].1),
                    (Removed, rows[1].0),
                    (Removed, rows[1].1),
                ],
            ),
            file("installation.md", &[(Added, rows[1].0), (Added, rows[1].1)]),
        ];
        let moves = moves_of(&files);
        assert_eq!(matched(&moves, 0, 0), []);
        assert_eq!(matched(&moves, 0, 1), []);
        assert_eq!(matched(&moves, 0, 2), [id(1, 0)]);
    }

    #[test]
    fn frequent_identical_lines_do_not_make_their_neighbors_considered() {
        // `</tr>` is in more removed lines than a rare text, so the rows below it on the left are
        // not matched with the row below it on the right, except the identical one.
        let row = |name: &str| format!("    <td><code>install delta from {name}</code></td>");
        let names = [
            "arch", "brew", "cargo", "dnf", "emerge", "nix", "pkg", "port", "zypper",
        ];
        let removed: Vec<_> = names
            .iter()
            .chain(&["openbsd"])
            .flat_map(|name| ["  </tr>".to_string(), row(name)])
            .collect();
        let removed_lines: Vec<_> = removed
            .iter()
            .map(|text| (Removed, text.as_str()))
            .collect();
        let added = row("openbsd");
        let files = [
            file("README.md", &removed_lines),
            file("installation.md", &[(Added, "  </tr>"), (Added, &added)]),
        ];
        let moves = moves_of(&files);
        assert_eq!(matched(&moves, 0, 1), []);
        assert_eq!(matched(&moves, 0, 19), [id(1, 1)]);
    }

    #[test]
    fn moves_of_a_revision_without_removed_lines_are_empty() {
        let files = [file("a.rs", &[(Added, LONG[0])])];
        assert_eq!(moves_of(&files), Moves::default());
    }
}
