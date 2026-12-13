#!/usr/bin/env -S cargo +nightly -Zscript --quiet
---
[package]
edition = "2024"

[dependencies]
clap = { version = "4.6.7", features = ["derive"] }
serde_json = "1.0.154"
thousands = "0.2.0"
---
//! `etc/compare.rs [base]`: display the performance differences between the working tree and
//! `base` (default: `HEAD`), with the results saved by `etc/measure.rs`: the working tree is
//! measured if its results aren't saved yet, and `base` after a confirmation (see
//! `etc/profiling.md`).
//!
//! `etc/compare.rs --results <base> <new> [<base> <new>…]`: compare result files, each the
//! measurements of a revision on one repository.
//!
//! Print which parts of the identities differ, a table of the measures, and a warning for each
//! measure that degrades by more than its threshold and for each target of the README that is
//! exceeded, in which case the exit status is 1. A time that degrades by more than its threshold
//! only gets a note if the difference is at most `MIN_TIME_DIFFERENCE_S`, or, in a scenario or a
//! bench that counts instructions, if they don't degrade by more than their threshold: times vary
//! between runs of the same binary.

use std::fs;
use std::io;
use std::io::IsTerminal;
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::process::ExitCode;
use std::process::Stdio;

use clap::Parser;

use serde_json::Map;
use serde_json::Value;
use thousands::Separable;
use thousands::SeparatorPolicy;
use thousands::policies::COMMA_SEPARATOR;

/// The script measuring a revision, relative to the working tree.
const MEASURE_SCRIPT: &str = "etc/measure.rs";

const INSTRUCTIONS_THRESHOLD: f64 = 0.01;

/// The degradation of a measure above which a remark is printed, as a fraction of its base value,
/// and what the measure is.
const THRESHOLDS: [(&str, f64, Kind); 13] = [
    ("instructions", INSTRUCTIONS_THRESHOLD, Kind::Stable),
    ("cpu_time_s", 0.05, Kind::Seconds),
    ("wall_time_s", 0.05, Kind::Seconds),
    ("peak_memory_kb", 0.05, Kind::Stable),
    ("first_full_screen_ms", 0.05, Kind::Milliseconds),
    ("first_user_action_applied_ms", 0.05, Kind::Milliseconds),
    ("first_complete_screen_ms", 0.05, Kind::Milliseconds),
    ("first_colored_screen_ms", 0.05, Kind::Milliseconds),
    ("whole_content_parsed_ms", 0.05, Kind::Milliseconds),
    ("longest_refresh_ms", 0.05, Kind::Milliseconds),
    ("longest_search_jump_ms", 0.05, Kind::Milliseconds),
    // The fastest time of a bench, a wall time.
    ("fastest_s", 0.05, Kind::Seconds),
    // The wall time of the test suite.
    ("total_s", 0.05, Kind::Seconds),
];

/// The thousands separators of the whole numbers, like the counts of instructions.
const THOUSANDS_SEPARATOR: SeparatorPolicy = SeparatorPolicy {
    separator: "'",
    ..COMMA_SEPARATOR
};

/// The difference of a time, in seconds, up to which its degradation only gets a note.
const MIN_TIME_DIFFERENCE_S: f64 = 0.005;

/// Whether a measure varies between runs of the same binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Stable,
    /// A time in seconds, which varies.
    Seconds,
    /// A time in milliseconds, which varies.
    Milliseconds,
}

impl Kind {
    /// Convert `value`, a measure of this kind, to seconds, if it is a time.
    fn to_seconds(self, value: f64) -> Option<f64> {
        match self {
            Kind::Stable => None,
            Kind::Seconds => Some(value),
            Kind::Milliseconds => Some(value / 1000.0),
        }
    }
}

/// What is printed after a measure.
#[derive(Debug, PartialEq)]
enum Remark {
    /// A broken threshold or an exceeded target, which makes the exit status 1.
    Warning(String),
    /// A time degraded by more than its threshold, by too little to make the exit status 1.
    Note(String),
}

impl Remark {
    /// Whether the remark makes the exit status 1.
    fn blocks(&self) -> bool {
        matches!(self, Remark::Warning(_))
    }

    fn text(&self) -> &str {
        match self {
            Remark::Warning(text) | Remark::Note(text) => text,
        }
    }
}

/// The scenario that opens `reedi`, applies a key then quits, whose wall time is the time to open
/// and quit, and in which the first user actions are measured.
const OPEN_SCENARIO: &str = "open";

/// The targets of the README: the measure, the maximal value, and the scenarios it applies to.
const TARGETS: [(&str, f64, Scenarios); 6] = [
    ("peak_memory_kb", 500.0 * 1024.0, Scenarios::All),
    ("wall_time_s", 0.2, Scenarios::Open),
    // The time to open.
    ("first_user_action_applied_ms", 1000.0, Scenarios::Open),
    ("first_full_screen_ms", 200.0, Scenarios::All),
    ("longest_refresh_ms", 500.0, Scenarios::All),
    ("longest_search_jump_ms", 500.0, Scenarios::All),
];

/// The scenarios a target applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scenarios {
    All,
    /// Only [`OPEN_SCENARIO`].
    Open,
}

#[derive(Debug, Parser)]
struct Arguments {
    /// Compare these result files, by pairs of a base and a new one, instead of revisions.
    #[arg(long, num_args = 2.., conflicts_with = "base")]
    results: Vec<PathBuf>,
    /// The revision compared with the working tree.
    base: Option<String>,
}

fn main() -> ExitCode {
    let arguments = Arguments::parse();
    let root = output(Command::new("git").args(["rev-parse", "--show-toplevel"]));
    std::env::set_current_dir(root).unwrap();
    let paths = if arguments.results.is_empty() {
        let base = arguments.base.as_deref().unwrap_or("HEAD");
        match measured_pairs(base) {
            Some(paths) => paths,
            None => return ExitCode::FAILURE,
        }
    } else {
        arguments.results
    };
    if paths.len() % 2 != 0 {
        eprintln!("--results takes pairs of files");
        return ExitCode::FAILURE;
    }
    let mut broken = false;
    for pair in paths.chunks(2) {
        let [base, new] = [&pair[0], &pair[1]].map(|path| read(path));
        broken |= print_comparison(&base, &new);
    }
    if broken {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// The stdout of `command`, without its final newline. Panics if it fails.
fn output(command: &mut Command) -> String {
    let output = command.stderr(Stdio::inherit()).output().unwrap();
    assert!(output.status.success(), "{command:?} failed");
    String::from_utf8(output.stdout)
        .unwrap()
        .trim_end()
        .to_string()
}

/// Run `etc/measure.rs` with `args`, its output shown. Panics if it fails.
fn measure(args: &[&str]) {
    let status = Command::new(MEASURE_SCRIPT).args(args).status().unwrap();
    assert!(status.success(), "{MEASURE_SCRIPT} {args:?} failed");
}

/// The result files of `revision` (`None`: the working tree), one per measured repository.
fn result_files(revision: Option<&str>) -> Vec<PathBuf> {
    output(
        Command::new(MEASURE_SCRIPT)
            .arg("--result-files")
            .args(revision),
    )
    .lines()
    .map(PathBuf::from)
    .collect()
}

/// The result files of `base` and of the working tree, by pairs, measuring the working tree if
/// its results aren't saved, and `base` if the user confirms it. `None` if the user doesn't.
fn measured_pairs(base: &str) -> Option<Vec<PathBuf>> {
    measure(&["--generate"]);
    let mut new_files = result_files(None);
    if !new_files.iter().all(|file| file.exists()) {
        measure(&["--no-generate"]);
        new_files = result_files(None);
    }
    let mut base_files = result_files(Some(base));
    if !base_files.iter().all(|file| file.exists()) {
        print!("Build and measure {base}? [Y/n] ");
        io::stdout().flush().unwrap();
        let mut answer = String::new();
        io::stdin().read_line(&mut answer).unwrap();
        if answer.trim().eq_ignore_ascii_case("n") {
            return None;
        }
        measure(&["--no-generate", base]);
        base_files = result_files(Some(base));
    }
    Some(
        base_files
            .into_iter()
            .zip(new_files)
            .flat_map(|(base, new)| [base, new])
            .collect(),
    )
}

fn read(path: &PathBuf) -> Value {
    let text =
        fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// Print the comparison of the measurements `base` and `new` of one repository. Return whether a
/// threshold or a target is broken.
fn print_comparison(base: &Value, new: &Value) -> bool {
    let repository = new["repository"].as_str().unwrap_or("?");
    println!("== repository: {repository}");
    let differences = identity_differences(&base["identity"], &new["identity"], "");
    println!("identity differs in: {}", differences.join(", "));
    let mut broken = false;
    let is_colored = io::stdout().is_terminal();
    let empty = Map::new();
    let groups =
        |measurements: &Value| measurements["groups"].as_object().unwrap_or(&empty).clone();
    let (base_groups, new_groups) = (groups(base), groups(new));
    for (group, new_measures) in &new_groups {
        println!("\n{group:<24} {:>14} {:>14} {:>9}", "base", "new", "diff");
        let base_measures = base_groups.get(group);
        let base_value_of =
            |measure: &str| base_measures.and_then(|measures| measures[measure].as_f64());
        let instructions_difference = difference(
            base_value_of("instructions"),
            new_measures["instructions"].as_f64(),
        );
        for (measure, new_value) in new_measures.as_object().unwrap_or(&empty) {
            let base_value = base_value_of(measure);
            let new_value = new_value.as_f64();
            let remarks = remarks(
                group,
                measure,
                base_value,
                new_value,
                instructions_difference,
            );
            broken |= remarks.iter().any(Remark::blocks);
            let colors = if is_colored {
                colors(
                    &remarks,
                    change(
                        measure,
                        base_value,
                        new_value,
                        instructions_difference,
                        Direction::Improvement,
                    ),
                )
            } else {
                Colors::default()
            };
            let line_start = colors.line.map_or("", Color::escape_sequence);
            let difference = format!(
                "{:>9}",
                difference(base_value, new_value).map_or("–".to_string(), |difference| format!(
                    "{:+.1} %",
                    difference * 100.0
                ))
            );
            let difference = match colors.difference {
                // The color of the line goes on after the difference.
                Some(color) => format!(
                    "{}{difference}{COLOR_RESET}{line_start}",
                    color.escape_sequence()
                ),
                None => difference,
            };
            println!(
                "{line_start}{measure:<24} {:>14} {:>14} {difference}  {}{}",
                formatted(base_value),
                formatted(new_value),
                remarks
                    .iter()
                    .map(Remark::text)
                    .collect::<Vec<_>>()
                    .join(", "),
                if colors.line.is_some() { COLOR_RESET } else { "" }
            );
        }
    }
    println!();
    broken
}

/// The dotted paths of the fields that differ between the identities `base` and `new`, below
/// `prefix`.
fn identity_differences(base: &Value, new: &Value, prefix: &str) -> Vec<String> {
    match (base, new) {
        (Value::Object(base_fields), Value::Object(new_fields)) => {
            let mut names = base_fields
                .keys()
                .chain(new_fields.keys())
                .collect::<Vec<_>>();
            names.sort();
            names.dedup();
            names
                .into_iter()
                .flat_map(|name| {
                    let path = if prefix.is_empty() {
                        name.clone()
                    } else {
                        format!("{prefix}.{name}")
                    };
                    let missing = Value::Null;
                    identity_differences(
                        base_fields.get(name).unwrap_or(&missing),
                        new_fields.get(name).unwrap_or(&missing),
                        &path,
                    )
                })
                .collect()
        }
        _ if base == new => Vec::new(),
        _ => vec![prefix.to_string()],
    }
}

/// The relative difference from `base` to `new`, if both are known and `base` isn't 0.
fn difference(base: Option<f64>, new: Option<f64>) -> Option<f64> {
    match (base, new) {
        (Some(base), Some(new)) if base != 0.0 => Some((new - base) / base),
        _ => None,
    }
}

/// The remarks on `measure` of `group` going from `base` to `new`: its threshold broken, and the
/// target it exceeds. `instructions_difference` is the relative difference of the instructions of
/// `group`, if it counts them.
fn remarks(
    group: &str,
    measure: &str,
    base: Option<f64>,
    new: Option<f64>,
    instructions_difference: Option<f64>,
) -> Vec<Remark> {
    let degradation = degradation(measure, base, new, instructions_difference);
    let is_open = group.split(' ').any(|word| word == OPEN_SCENARIO);
    let exceeded = TARGETS
        .iter()
        .filter(|(name, _, scenarios)| {
            *name == measure && (*scenarios == Scenarios::All || is_open)
        })
        .find(|(_, target, _)| new.is_some_and(|new| new > *target))
        .map(|(_, target, _)| {
            Remark::Warning(format!(
                "WARNING: above the target of the README ({target})"
            ))
        });
    degradation.into_iter().chain(exceeded).collect()
}

/// The remark on `measure` going from `base` to `new`, if it degrades by more than its threshold.
/// `instructions_difference` is the relative difference of the instructions of its scenario, if it
/// counts them.
fn degradation(
    measure: &str,
    base: Option<f64>,
    new: Option<f64>,
    instructions_difference: Option<f64>,
) -> Option<Remark> {
    let change = change(
        measure,
        base,
        new,
        instructions_difference,
        Direction::Degradation,
    )?;
    let &(_, threshold, _) = THRESHOLDS.iter().find(|(name, _, _)| *name == measure)?;
    let text = format!("degraded by more than {:.0} %", threshold * 100.0);
    Some(match change {
        Change::WithinNoise(Noise::SmallTimeDifference) => Remark::Note(format!(
            "note: {text} (less than {} ms)",
            MIN_TIME_DIFFERENCE_S * 1000.0
        )),
        Change::WithinNoise(Noise::StableInstructions) => Remark::Note(format!(
            "note: {text} (instructions within {:.0} %)",
            INSTRUCTIONS_THRESHOLD * 100.0
        )),
        Change::Real => Remark::Warning(format!("WARNING: {text}")),
    })
}

/// Which way a measure changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    Degradation,
    Improvement,
}

/// A change of a measure by more than its threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    Real,
    /// A change of a time that can be explained by its variations between runs.
    WithinNoise(Noise),
}

/// Why a change of a time can be explained by its variations between runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Noise {
    /// The difference is at most [`MIN_TIME_DIFFERENCE_S`].
    SmallTimeDifference,
    /// The instructions of its scenario don't change by more than their threshold the same way.
    StableInstructions,
}

/// The change of `measure` from `base` to `new` in `direction`, if it's by more than its threshold.
/// `instructions_difference` is the relative difference of the instructions of its scenario, if it
/// counts them.
fn change(
    measure: &str,
    base: Option<f64>,
    new: Option<f64>,
    instructions_difference: Option<f64>,
    direction: Direction,
) -> Option<Change> {
    let &(_, threshold, kind) = THRESHOLDS.iter().find(|(name, _, _)| *name == measure)?;
    let (base, new) = base.zip(new)?;
    // The changes in `direction` are positive.
    let sign = match direction {
        Direction::Degradation => 1.0,
        Direction::Improvement => -1.0,
    };
    if !difference(Some(base), Some(new)).is_some_and(|difference| difference * sign > threshold) {
        return None;
    }
    let stable_instructions = instructions_difference
        .is_some_and(|difference| difference * sign <= INSTRUCTIONS_THRESHOLD);
    Some(match kind.to_seconds((new - base) * sign) {
        Some(time_difference_s) if time_difference_s <= MIN_TIME_DIFFERENCE_S => {
            Change::WithinNoise(Noise::SmallTimeDifference)
        }
        Some(_) if stable_instructions => Change::WithinNoise(Noise::StableInstructions),
        Some(_) | None => Change::Real,
    })
}

/// The colors of the line of a measure.
#[derive(Debug, Default, PartialEq)]
struct Colors {
    line: Option<Color>,
    /// The color of the difference, inside the line.
    difference: Option<Color>,
}

/// The colors of the line of a measure with `remarks` and `improvement`: red for a warning, yellow
/// for a note with the difference in red, green for an improvement, and only the difference in
/// green for an improvement within the noise, which would get a note as a degradation.
fn colors(remarks: &[Remark], improvement: Option<Change>) -> Colors {
    let (line, difference) = if remarks.iter().any(Remark::blocks) {
        (Some(Color::Red), None)
    } else if !remarks.is_empty() {
        (Some(Color::Yellow), Some(Color::Red))
    } else {
        match improvement {
            Some(Change::Real) => (Some(Color::Green), None),
            Some(Change::WithinNoise(_)) => (None, Some(Color::Green)),
            None => (None, None),
        }
    };
    Colors { line, difference }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Color {
    Red,
    Yellow,
    Green,
}

impl Color {
    /// The escape sequence that starts writing in the color on a terminal.
    fn escape_sequence(self) -> &'static str {
        match self {
            Color::Red => "\x1b[31m",
            Color::Yellow => "\x1b[33m",
            Color::Green => "\x1b[32m",
        }
    }
}

/// The escape sequence that ends writing in a color on a terminal.
const COLOR_RESET: &str = "\x1b[0m";

/// `value` with 3 decimals, or with thousands separators if it's a whole number, like the counts of
/// instructions.
fn formatted(value: Option<f64>) -> String {
    match value {
        Some(value) if value.fract() == 0.0 => value.separate_by_policy(THOUSANDS_SEPARATOR),
        Some(value) => format!("{value:.3}"),
        None => "–".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// A scenario that counts instructions, which no target is specific to.
    const TEST_GROUP: &str = "200x50 scroll";

    fn warning(text: &str) -> Remark {
        Remark::Warning(text.to_string())
    }

    fn note(text: &str) -> Remark {
        Remark::Note(text.to_string())
    }

    #[test]
    fn instructions_warn_above_1_percent() {
        assert!(remarks(TEST_GROUP, "instructions", Some(100.0), Some(100.5), None).is_empty());
        assert_eq!(
            remarks(TEST_GROUP, "instructions", Some(100.0), Some(102.0), None).len(),
            1
        );
    }

    #[test]
    fn times_warn_above_5_percent() {
        // A bench, which doesn't count instructions, with differences above
        // `MIN_TIME_DIFFERENCE_S`.
        let remarks = |new| remarks(TEST_GROUP, "fastest_s", Some(1.0), Some(new), None);
        assert!(remarks(1.04).is_empty());
        assert_eq!(
            remarks(1.06),
            [warning("WARNING: degraded by more than 5 %")]
        );
    }

    #[test]
    fn times_only_get_a_note_if_they_degrade_by_at_most_5_ms() {
        // A bench, which doesn't count instructions, degraded by 100 %.
        assert_eq!(
            remarks(TEST_GROUP, "fastest_s", Some(0.0004), Some(0.0008), None),
            [note("note: degraded by more than 5 % (less than 5 ms)")]
        );
        assert_eq!(
            remarks(TEST_GROUP, "fastest_s", Some(0.010), Some(0.020), None),
            [warning("WARNING: degraded by more than 5 %")]
        );
    }

    #[test]
    fn times_only_get_a_note_if_the_instructions_degrade_by_at_most_1_percent() {
        // 60 ms more, above `MIN_TIME_DIFFERENCE_S`.
        let remarks = |instructions_difference| {
            remarks(
                TEST_GROUP,
                "cpu_time_s",
                Some(1.0),
                Some(1.06),
                Some(instructions_difference),
            )
        };
        assert_eq!(
            remarks(0.01),
            [note(
                "note: degraded by more than 5 % (instructions within 1 %)"
            )]
        );
        assert_eq!(
            remarks(0.02),
            [warning("WARNING: degraded by more than 5 %")]
        );
    }

    #[test]
    fn times_degraded_by_at_most_5_ms_only_get_a_note_even_if_the_instructions_degrade() {
        // 10 % and 0.5 ms more, with instructions degraded by 2 %.
        assert_eq!(
            remarks(
                TEST_GROUP,
                "wall_time_s",
                Some(0.005),
                Some(0.0055),
                Some(0.02)
            ),
            [note("note: degraded by more than 5 % (less than 5 ms)")]
        );
    }

    #[test]
    fn measures_that_are_not_times_warn_even_if_the_instructions_dont_degrade() {
        assert_eq!(
            remarks(
                TEST_GROUP,
                "peak_memory_kb",
                Some(100.0),
                Some(110.0),
                Some(0.0)
            ),
            [warning("WARNING: degraded by more than 5 %")]
        );
    }

    #[test]
    fn measures_better_by_more_than_their_threshold_improve() {
        let improvement = |new| {
            change(
                "instructions",
                Some(100.0),
                Some(new),
                None,
                Direction::Improvement,
            )
        };
        assert_eq!(improvement(98.0), Some(Change::Real));
        assert_eq!(improvement(99.5), None);
    }

    #[test]
    fn time_improvements_with_stable_instructions_are_within_the_noise() {
        // 60 ms less, above `MIN_TIME_DIFFERENCE_S`.
        let improvement = |instructions_difference| {
            change(
                "cpu_time_s",
                Some(1.0),
                Some(0.94),
                Some(instructions_difference),
                Direction::Improvement,
            )
        };
        assert_eq!(improvement(-0.02), Some(Change::Real));
        assert_eq!(
            improvement(-0.01),
            Some(Change::WithinNoise(Noise::StableInstructions))
        );
    }

    #[test]
    fn time_improvements_of_at_most_5_ms_are_within_the_noise() {
        // The fastest time of a bench, which doesn't count instructions, 50 % but 0.5 ms less.
        assert_eq!(
            change(
                "fastest_s",
                Some(0.001),
                Some(0.0005),
                None,
                Direction::Improvement
            ),
            Some(Change::WithinNoise(Noise::SmallTimeDifference))
        );
    }

    #[test]
    fn times_in_milliseconds_only_get_a_note_if_they_degrade_by_at_most_5_ms() {
        // Without instructions, so that only the difference of the times decides.
        let remarks = |new| {
            remarks(
                TEST_GROUP,
                "longest_refresh_ms",
                Some(10.0),
                Some(new),
                None,
            )
        };
        assert_eq!(
            remarks(14.0),
            [note("note: degraded by more than 5 % (less than 5 ms)")]
        );
        assert_eq!(
            remarks(16.0),
            [warning("WARNING: degraded by more than 5 %")]
        );
    }

    #[test]
    fn warnings_are_red_and_improvements_green() {
        let warning = warning("WARNING: degraded by more than 5 %");
        assert_eq!(
            colors(&[warning], None),
            Colors { line: Some(Color::Red), difference: None }
        );
        assert_eq!(
            colors(&[], Some(Change::Real)),
            Colors { line: Some(Color::Green), difference: None }
        );
        assert_eq!(colors(&[], None), Colors::default());
    }

    #[test]
    fn changes_within_the_noise_only_color_their_difference_as_a_change() {
        let note = note("note: degraded by more than 5 % (less than 5 ms)");
        assert_eq!(
            colors(&[note], None),
            Colors { line: Some(Color::Yellow), difference: Some(Color::Red) }
        );
        assert_eq!(
            colors(&[], Some(Change::WithinNoise(Noise::SmallTimeDifference))),
            Colors { line: None, difference: Some(Color::Green) }
        );
    }

    #[test]
    fn whole_numbers_get_thousands_separators() {
        assert_eq!(formatted(Some(28041752537.0)), "28'041'752'537");
        assert_eq!(formatted(Some(956521.0)), "956'521");
        assert_eq!(formatted(Some(53.0)), "53");
        assert_eq!(formatted(Some(0.083)), "0.083");
    }

    #[test]
    fn only_warnings_block() {
        assert!(warning("WARNING: degraded by more than 5 %").blocks());
        assert!(!note("note: degraded by more than 5 % (less than 5 ms)").blocks());
    }

    #[test]
    fn improvements_dont_warn() {
        assert!(remarks(TEST_GROUP, "instructions", Some(100.0), Some(50.0), None).is_empty());
    }

    #[test]
    fn missing_measures_dont_warn() {
        assert!(remarks(TEST_GROUP, "instructions", None, Some(100.0), None).is_empty());
        assert_eq!(difference(None, Some(1.0)), None);
    }

    #[test]
    fn zero_base_has_no_difference() {
        assert_eq!(difference(Some(0.0), Some(1.0)), None);
        assert!(remarks(TEST_GROUP, "instructions", Some(0.0), Some(1.0), None).is_empty());
    }

    #[test]
    fn targets_warn_even_without_base() {
        let remarks = remarks(TEST_GROUP, "first_full_screen_ms", None, Some(250.0), None);
        assert_eq!(remarks.len(), 1);
    }

    #[test]
    fn time_to_open_and_quit_is_only_the_wall_time_of_opening() {
        assert_eq!(
            remarks("200x50 open", "wall_time_s", None, Some(0.3), None).len(),
            1
        );
        assert!(remarks(TEST_GROUP, "wall_time_s", None, Some(0.3), None).is_empty());
    }

    #[test]
    fn time_to_open_warns_above_1_second() {
        assert!(
            remarks(
                "200x50 open",
                "first_user_action_applied_ms",
                None,
                Some(900.0),
                None
            )
            .is_empty()
        );
        assert_eq!(
            remarks(
                "200x50 open",
                "first_user_action_applied_ms",
                None,
                Some(1100.0),
                None
            )
            .len(),
            1
        );
    }

    #[test]
    fn identity_differences_name_the_changed_parts() {
        let base = json!({"source": "a", "repository": {"head": "b", "index": "c"}, "script": "d"});
        let new = json!({"source": "e", "repository": {"head": "b", "index": "f"}, "script": "d"});
        assert_eq!(
            identity_differences(&base, &new, ""),
            ["repository.index", "source"]
        );
    }
}
