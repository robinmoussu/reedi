//! `check_statements <nvim-treesitter-textobjects> [language…]`: checks the statements queries of
//! the languages (default: all of them, see `just check-statements`) on the test corpora of their grammars, fetched and
//! built in the runtime. Prints, by language:
//! - whether its query compiles, and whether it finds statements;
//! - the share of the line breaks of the corpus that are joined;
//! - the joins that break an invariant: a join of a blank line, or of a statement's line with the
//!   first line of a statement it contains (like a block's header and its body), unless that line
//!   starts in a comment or a string;
//! - the joins whose second line starts an item of a block (whose kind looks like one) outside
//!   comments and strings, which a query capturing too few statements makes;
//! - the statements that differ from the `@statement.outer` captures of nvim-treesitter-textobjects,
//!   by rows.
//!
//! The exit status is 1 if a query doesn't compile or an invariant is broken.

use std::collections::BTreeSet;
use std::fs;
use std::ops::Range;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::ExitCode;

use reedi::syntax::Highlighting;
use reedi_highlight::grammar;
use reedi_highlight::runtime::Runtime;
use reedi_highlight::syntax;
use reedi_highlight::syntax::Context;

/// The built-in queries, copied to the user runtime directory, which takes precedence: the data
/// directory has the queries of the last version installed.
const QUERIES_DIRECTORY: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/reedi-highlight/runtime/queries"
);
const STATEMENTS_QUERY_FILE: &str = "statements.scm";
/// The query of nvim-treesitter-textobjects, and its capture of the statements.
const NVIM_QUERY_FILE: &str = "textobjects.scm";
const NVIM_STATEMENT_CAPTURE: &str = "statement.outer";
/// The first line of an nvim query that includes the queries of other languages.
const NVIM_INHERITS_PREFIX: &str = "; inherits:";
/// The words in the kinds of the nodes whose items are statements.
const BLOCK_KIND_WORDS: [&str; 8] = [
    "block",
    "body",
    "program",
    "source_file",
    "statements",
    "module",
    "chunk",
    "compilation_unit",
];
/// The differences listed by language, at most.
const LISTED_DIFFERENCES_COUNT: usize = 3;

fn main() -> ExitCode {
    let mut arguments = std::env::args().skip(1);
    let Some(nvim_directory) = arguments.next() else {
        eprintln!("usage: check_statements <nvim-treesitter-textobjects> [language…]");
        return ExitCode::FAILURE;
    };
    let selected_language_ids: BTreeSet<_> = arguments.collect();
    let nvim_queries = Path::new(&nvim_directory).join("queries");
    let user_directory = tempfile::tempdir().unwrap();
    copy_directory(
        Path::new(QUERIES_DIRECTORY),
        &user_directory.path().join("queries"),
    );
    let runtime = Runtime {
        user_directory: user_directory.path().to_path_buf(),
        ..reedi::syntax::runtime().expect("the runtime directories can be located")
    };
    let highlighting =
        Highlighting::new(runtime.clone(), /* theme */ None).expect("the languages can be read");
    let loader = highlighting.loader();
    let mut language_ids: Vec<_> = fs::read_dir(QUERIES_DIRECTORY)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.join(STATEMENTS_QUERY_FILE).exists())
        .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
        .filter(|language_id| {
            selected_language_ids.is_empty() || selected_language_ids.contains(language_id)
        })
        .collect();
    language_ids.sort();
    if selected_language_ids.is_empty() {
        return check_each_language_in_its_process(&nvim_directory, &language_ids);
    }
    let mut is_valid = true;
    for language_id in language_ids {
        let Some(language) = loader.language_for_name(&language_id) else {
            println!("{language_id}: unknown language");
            is_valid = false;
            continue;
        };
        let grammar_name = loader.language(language).grammar_name().to_string();
        match loader.language(language).compile_statements_query(loader) {
            Ok(Some(_)) => {}
            Ok(None) => {
                println!("{language_id}: grammar {grammar_name} not built");
                continue;
            }
            Err(error) => {
                println!("{language_id}: {error:?}");
                is_valid = false;
                continue;
            }
        }
        let nvim_query = nvim_query(&nvim_queries, &language_id.replace('-', "_"));
        let mut report = LanguageReport::default();
        for example in corpus_examples(&grammar::sources_directory(&runtime, &grammar_name)) {
            let Ok(parsed) = syntax::parse(&example, language, loader, &mut BTreeSet::new()) else {
                continue;
            };
            let statements = parsed.statements(loader);
            let joins = highlighting.text_joins(&parsed, &example);
            let nvim_statements = nvim_query.as_deref().and_then(|query| {
                match parsed.captures(loader, query, NVIM_STATEMENT_CAPTURE) {
                    Ok(captures) => Some(captures),
                    Err(error) => {
                        report.nvim_error.get_or_insert(format!("{error:?}"));
                        None
                    }
                }
            });
            let starts_block_item = |byte: usize| {
                parsed
                    .parent_kind_of_node_at(byte)
                    .is_some_and(|kind| BLOCK_KIND_WORDS.iter().any(|word| kind.contains(word)))
            };
            let is_code = |byte: usize| parsed.context_at(byte) == Context::Code;
            report.add(
                &example,
                &statements,
                &joins,
                ByteKinds { starts_block_item, is_code },
                nvim_statements.as_deref(),
            );
        }
        is_valid &= report.print(&language_id, nvim_query.is_some());
    }
    if is_valid {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Checks each of the languages `language_ids` in a process of its own, as some grammars crash on
/// their own corpus: a crash is reported, but isn't a failure.
fn check_each_language_in_its_process(nvim_directory: &str, language_ids: &[String]) -> ExitCode {
    let executable = std::env::current_exe().unwrap();
    let mut is_valid = true;
    for language_id in language_ids {
        let status = Command::new(&executable)
            .args([nvim_directory, language_id])
            .status()
            .unwrap();
        match status.code() {
            Some(0) => {}
            Some(_) => is_valid = false,
            None => println!("{language_id}: crashed parsing its corpus ({status})"),
        }
    }
    if is_valid {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// What the bytes of a corpus example are part of.
struct ByteKinds<StartsBlockItem, IsCode> {
    /// Whether a byte starts an item of a block.
    starts_block_item: StartsBlockItem,
    /// Whether a byte is outside comments and strings.
    is_code: IsCode,
}

/// What the corpus of a language shows about its statements.
#[derive(Default)]
struct LanguageReport {
    examples_count: usize,
    statements_count: usize,
    line_breaks_count: usize,
    joins_count: usize,
    /// The lines of the joins breaking an invariant, with the next line.
    broken_joins: Vec<String>,
    /// The lines of the joins whose next line starts an item of a block, with the next line.
    block_item_joins: Vec<String>,
    /// The first lines of the statements found only by reedi, or only by nvim.
    reedi_only: Vec<String>,
    nvim_only: Vec<String>,
    differences_count: usize,
    nvim_statements_count: usize,
    /// Why the query of nvim doesn't compile.
    nvim_error: Option<String>,
}

impl LanguageReport {
    /// Adds the `statements`, `joins` and `nvim_statements` (bytes) of the corpus example `text`,
    /// whose bytes are parts of `byte_kinds`.
    fn add(
        &mut self,
        text: &str,
        statements: &[Range<usize>],
        joins: &[bool],
        byte_kinds: ByteKinds<impl Fn(usize) -> bool, impl Fn(usize) -> bool>,
        nvim_statements: Option<&[Range<usize>]>,
    ) {
        let lines: Vec<_> = text.split('\n').collect();
        let line_starts: Vec<_> = lines
            .iter()
            .scan(0, |start, line| {
                let line_start = *start;
                *start += line.len() + 1;
                Some(line_start)
            })
            .collect();
        let row = |byte: usize| line_starts.partition_point(|&start| start <= byte) - 1;
        let rows = |statement: &Range<usize>| {
            row(statement.start)..row(statement.end.saturating_sub(1).max(statement.start))
        };
        self.examples_count += 1;
        self.statements_count += statements.len();
        self.line_breaks_count += lines.len().saturating_sub(1);
        self.joins_count += joins.iter().filter(|&&joins| joins).count();

        let joined = |index: usize| format!("{:?} + {:?}", lines[index], lines[index + 1]);
        // The first byte of the next line that isn't indentation.
        let next_line_start = |index: usize| {
            let next_line = lines[index + 1];
            line_starts[index + 1] + next_line.len() - next_line.trim_start().len()
        };
        let joins_blank_line =
            |index: usize| lines[index].trim().is_empty() || lines[index + 1].trim().is_empty();
        let statement_rows: Vec<_> = statements.iter().map(rows).collect();
        // A statement starting at the first non-blank byte of its line joined with the line of a
        // statement containing it.
        let joins_contained_header = |index: usize| {
            (byte_kinds.is_code)(next_line_start(index))
                && statements
                    .iter()
                    .zip(&statement_rows)
                    .any(|(inner, inner_rows)| {
                        inner_rows.start == index + 1
                            && inner.start == next_line_start(index)
                            && statements
                                .iter()
                                .zip(&statement_rows)
                                .any(|(outer, outer_rows)| {
                                    outer_rows.start <= index
                                        && outer.start <= inner.start
                                        && inner.end <= outer.end
                                })
                    })
        };
        self.broken_joins.extend(
            (0..joins.len())
                .filter(|&index| joins[index])
                .filter(|&index| joins_blank_line(index) || joins_contained_header(index))
                .map(joined),
        );
        self.block_item_joins.extend(
            (0..joins.len())
                .filter(|&index| joins[index])
                .filter(|&index| {
                    let start = next_line_start(index);
                    (byte_kinds.is_code)(start) && (byte_kinds.starts_block_item)(start)
                })
                .map(joined),
        );

        let Some(nvim_statements) = nvim_statements else {
            return;
        };
        self.nvim_statements_count += nvim_statements.len();
        let reedi_rows: BTreeSet<_> = statement_rows
            .iter()
            .map(|rows| (rows.start, rows.end))
            .collect();
        let nvim_rows: BTreeSet<_> = nvim_statements
            .iter()
            .map(rows)
            .map(|rows| (rows.start, rows.end))
            .collect();
        let describe = |&(start, end): &(usize, usize)| {
            format!("rows {start}..={end}: {:?}", lines[start].trim())
        };
        for (only, listed) in [
            (reedi_rows.difference(&nvim_rows), &mut self.reedi_only),
            (nvim_rows.difference(&reedi_rows), &mut self.nvim_only),
        ] {
            let only: Vec<_> = only.collect();
            self.differences_count += only.len();
            listed.extend(
                only.into_iter()
                    .take(LISTED_DIFFERENCES_COUNT.saturating_sub(listed.len()))
                    .map(describe),
            );
        }
    }

    /// Prints the report of the language `language_id`, whose nvim query is found if
    /// `has_nvim_query`, and returns whether it breaks no invariant.
    fn print(&self, language_id: &str, has_nvim_query: bool) -> bool {
        let joined_percentage = if self.line_breaks_count == 0 {
            0.0
        } else {
            100.0 * self.joins_count as f64 / self.line_breaks_count as f64
        };
        println!(
            "{language_id}: {} examples, {} statements, {joined_percentage:.0} % of line breaks joined",
            self.examples_count, self.statements_count,
        );
        if self.examples_count > 0 && self.statements_count == 0 {
            println!("  no statement found");
        }
        for join in self.broken_joins.iter().take(LISTED_DIFFERENCES_COUNT) {
            println!("  broken join: {join}");
        }
        if self.broken_joins.len() > LISTED_DIFFERENCES_COUNT {
            println!("  … {} broken joins", self.broken_joins.len());
        }
        for join in self.block_item_joins.iter().take(LISTED_DIFFERENCES_COUNT) {
            println!("  block item join: {join}");
        }
        if self.block_item_joins.len() > LISTED_DIFFERENCES_COUNT {
            println!("  … {} block item joins", self.block_item_joins.len());
        }
        if let Some(error) = &self.nvim_error {
            println!("  nvim query: {error}");
        } else if has_nvim_query {
            println!(
                "  nvim: {} statements, {} differences",
                self.nvim_statements_count, self.differences_count
            );
            for difference in &self.reedi_only {
                println!("    reedi only: {difference}");
            }
            for difference in &self.nvim_only {
                println!("    nvim only: {difference}");
            }
        }
        self.broken_joins.is_empty()
    }
}

/// The text of the nvim query of `language` in `queries`, with those it inherits, `None` if it
/// has none or doesn't capture statements.
fn nvim_query(queries: &Path, language: &str) -> Option<String> {
    nvim_query_with_inherited(queries, language)
        .filter(|text| text.contains(&format!("@{NVIM_STATEMENT_CAPTURE}")))
}

/// The text of the nvim query of `language` in `queries`, with those it inherits, `None` if it
/// has none.
fn nvim_query_with_inherited(queries: &Path, language: &str) -> Option<String> {
    let text = fs::read_to_string(queries.join(language).join(NVIM_QUERY_FILE)).ok()?;
    let inherited = text
        .lines()
        .next()
        .and_then(|line| line.strip_prefix(NVIM_INHERITS_PREFIX))
        .into_iter()
        .flat_map(|languages| languages.split(','))
        .filter_map(|language| nvim_query_with_inherited(queries, language.trim()));
    Some(
        inherited
            .chain([text.clone()])
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// The code of the examples of the test corpus of the grammar whose sources are in `sources`.
fn corpus_examples(sources: &Path) -> Vec<String> {
    let mut files: Vec<PathBuf> = Vec::new();
    collect_corpus_files(sources, &mut files);
    files.sort();
    files
        .iter()
        .filter_map(|file| fs::read_to_string(file).ok())
        .flat_map(|text| examples(&text))
        .collect()
}

/// Adds to `files` the files of the `corpus` directories in `directory`.
fn collect_corpus_files(directory: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if path.file_name().is_some_and(|name| name == "corpus") {
            files.extend(
                fs::read_dir(&path)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| path.is_file()),
            );
        } else if path
            .file_name()
            .is_some_and(|name| name != "node_modules" && name != ".git")
        {
            collect_corpus_files(&path, files);
        }
    }
}

/// The code of the examples of a corpus file: after a name between two lines of `=`, until a line
/// of `-`.
fn examples(corpus: &str) -> Vec<String> {
    let is_rule = |line: &str, character: char| {
        let rule = line.trim_end().trim_end_matches(|c: char| c != character);
        rule.len() >= 3 && rule.chars().all(|c| c == character)
    };
    let mut examples = Vec::new();
    let mut lines = corpus.lines().peekable();
    while let Some(line) = lines.next() {
        if !is_rule(line, '=') {
            continue;
        }
        // The name, then the closing rule of the header.
        if !lines.by_ref().any(|line| is_rule(line, '=')) {
            break;
        }
        let code: Vec<_> = lines
            .by_ref()
            .take_while(|line| !is_rule(line, '-'))
            .collect();
        examples.push(code.join("\n").trim_matches('\n').to_string() + "\n");
    }
    examples
}

/// Copies the files of `source` to `destination`, recursively.
fn copy_directory(source: &Path, destination: &Path) {
    fs::create_dir_all(destination).unwrap();
    for entry in fs::read_dir(source).unwrap().flatten() {
        let path = entry.path();
        let target = destination.join(entry.file_name());
        if path.is_dir() {
            copy_directory(&path, &target);
        } else {
            fs::copy(&path, &target).unwrap();
        }
    }
}
