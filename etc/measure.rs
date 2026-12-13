#!/usr/bin/env -S cargo +nightly -Zscript --quiet
---
[package]
edition = "2024"

[dependencies]
clap = { version = "4.6.7", features = ["derive"] }
reedi = { path = "..", features = ["test-support"] }
serde_json = "1.0.154"
tempfile = "3.27.0"
---
//! `etc/measure.rs [--generate | --result-files | --no-generate] [revision]`: measure the performance of
//! `revision` (default: the working tree) on the generated repositories, and save the results of
//! each repository in `target/performance/<key>.json` (see `etc/profiling.md`). Changing this
//! file changes the identity of the results.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Instant;

use clap::Parser;
use reedi::test_git::Directory;
use reedi::test_git::Git;
use reedi::test_support::performance_repository;
use reedi::test_support::performance_repository::Uncommitted;
use serde_json::Map;
use serde_json::Value;
use serde_json::json;

/// The directory of the results, the builds and the repositories, relative to the working tree.
const PERFORMANCE_DIRECTORY: &str = "target/performance";
/// The target directory of `just perf`: same profile and `RUSTFLAGS`, so that its cache is shared.
const PROFILING_TARGET_DIRECTORY: &str = "target/frame-pointers";
const PROFILING_RUSTFLAGS: &str = "-C force-frame-pointers=yes";
/// Where the tests of the measured revisions are built, apart from their binaries, which use
/// another profile.
const TESTS_TARGET_DIRECTORY: &str = "target/performance/tests";
/// The repositories measured: without uncommitted changes, and with both staged and unstaged
/// changes.
const MEASURED_REPOSITORIES: [Uncommitted; 2] = [Uncommitted::None, Uncommitted::Both];
/// The width and height of the terminals.
const TERMINALS: [(u16, u16); 2] = [(200, 50), (48, 24)];
/// The number of runs of each scenario, of which the median of each measure is kept.
const RUNS_COUNT: usize = 5;
/// The number of half screens the screen scrolls after the cursor went down the whole screen, one
/// `j` per row, each of them drawn: 2.5 screens.
const SCROLLED_HALF_SCREENS_COUNT: usize = 5;
/// The number of `n` after the search of [`Scenario::Search`].
const SEARCH_NEXT_COUNT: usize = 5;
/// The option replaying keys once the whole content is parsed, which the revisions measured before
/// it don't have: they replay the keys with `--send-keys` instead.
const SEND_KEYS_AFTER_PARSE: &str = "--send-keys-after-parse";
/// The keys replayed as the first user action: one per action (each new action is added).
const FIRST_ACTION_KEYS: [&str; 18] = [
    "j", "k", "<C-e>", "<C-y>", "d", "u", "<PageDown>", "<PageUp>", "g", "G", "H", "M", "L", "J",
    "K", "f", "F", "<C-l>",
];
/// The mouse events replayed as the first user action.
const FIRST_ACTION_MOUSE_EVENTS: [&str; 3] = ["ScrollWheelDown", "ScrollWheelUp", "LeftMouse"];

/// What `reedi` does in a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scenario {
    /// Open, move the cursor down, then quit, every key drawn: the screen is drawn before quitting.
    /// Each of [`first_actions()`] is also replayed as the first user action, the longest time to
    /// apply one being kept.
    Open,
    /// Move the cursor down the screen, scroll [`SCROLLED_HALF_SCREENS_COUNT`] half screens, then
    /// quit, once the whole content is parsed.
    Scroll,
    /// Move half a screen down until the last row is displayed, then quit, once the whole content
    /// is parsed.
    HalfPage,
    /// Search a fuzzy pattern with a space, go to the next match [`SEARCH_NEXT_COUNT`] times, then
    /// quit, once the whole content is parsed.
    Search,
}

const SCENARIOS: [Scenario; 4] = [
    Scenario::Open,
    Scenario::Scroll,
    Scenario::HalfPage,
    Scenario::Search,
];

impl Scenario {
    fn name(self) -> &'static str {
        match self {
            Scenario::Open => "open",
            Scenario::Scroll => "scroll",
            Scenario::HalfPage => "half-page",
            Scenario::Search => "search",
        }
    }
}
/// The file whose hash is part of the identity of the results.
const MEASUREMENT_SOURCE: &str = "etc/measure.rs";

#[derive(Debug, Parser)]
struct Arguments {
    /// Only generate the repositories again.
    #[arg(long, conflicts_with_all = ["result_files", "no_generate"])]
    generate: bool,
    /// Only print the path of the result file of each repository, without generating them.
    #[arg(long, conflicts_with = "no_generate")]
    result_files: bool,
    /// Measure on the repositories as they are, without generating them again.
    #[arg(long)]
    no_generate: bool,
    /// The revision to measure (any tree-ish), the working tree if absent.
    revision: Option<String>,
}

fn main() {
    let arguments = Arguments::parse();
    let root = PathBuf::from(output(
        Command::new("git").args(["rev-parse", "--show-toplevel"]),
    ));
    std::env::set_current_dir(&root).unwrap();
    let performance = root.join(PERFORMANCE_DIRECTORY);
    if !arguments.result_files && !arguments.no_generate {
        generate_repositories(&performance);
    }
    if arguments.generate {
        return;
    }
    let revision = arguments.revision.as_deref();
    let tree = source_tree(revision);
    if arguments.result_files {
        for uncommitted in MEASURED_REPOSITORIES {
            let repository = repository_path(&performance, uncommitted);
            println!(
                "{}",
                result_file(&performance, &identity(&tree, &repository)).display()
            );
        }
        return;
    }
    let sources = sources(&performance, &tree, revision);
    let binary = binary(&performance, &tree, &sources);
    let config = performance.join("config");
    fs::create_dir_all(config.join("reedi")).unwrap();
    // Without a colorscheme, reedi asks the terminal for its background color, and `script`
    // never answers.
    fs::write(config.join("reedi/config.toml"), "colorscheme = \"dark\"\n").unwrap();
    for uncommitted in MEASURED_REPOSITORIES {
        let repository = repository_path(&performance, uncommitted);
        let identity = identity(&tree, &repository);
        let mut groups = Map::new();
        let after_parse = supports(&binary, SEND_KEYS_AFTER_PARSE);
        for (width, height) in TERMINALS {
            for scenario in SCENARIOS {
                eprintln!(
                    "measuring {}, {width}x{height} {}",
                    uncommitted.name(),
                    scenario.name()
                );
                let runs_of = |keys: &(String, bool)| {
                    (0..RUNS_COUNT)
                        .map(|_| {
                            run(
                                &binary,
                                &repository,
                                &config,
                                (width, height),
                                keys,
                                after_parse,
                            )
                        })
                        .collect::<Vec<_>>()
                };
                let runs = runs_of(&keys(scenario, &repository, (width, height)));
                let mut measures = medians(&runs);
                if scenario == Scenario::Open {
                    let longest = first_actions(height)
                        .into_iter()
                        .filter_map(|action| {
                            let runs = runs_of(&(format!("{action}q"), false));
                            let applied =
                                medians(&runs)["first_user_action_applied_ms"].as_f64()?;
                            Some((action, applied))
                        })
                        .max_by(|(_, a), (_, b)| a.total_cmp(b));
                    if let Some((action, applied)) = &longest {
                        eprintln!("longest first user action: {action} ({applied:.3} ms)");
                    }
                    measures["first_user_action_applied_ms"] =
                        json!(longest.map(|(_, applied)| applied));
                } else {
                    // Its keys are replayed once the whole content is parsed.
                    measures
                        .as_object_mut()
                        .unwrap()
                        .remove("first_user_action_applied_ms");
                }
                if scenario == Scenario::HalfPage {
                    measures["longest_refresh_ms"] = json!(longest_fastest_refresh(&runs));
                }
                groups.insert(format!("{width}x{height} {}", scenario.name()), measures);
            }
        }
        eprintln!("benchmarking {}", uncommitted.name());
        groups.extend(benches(&sources, &repository));
        // The tests don't use the generated repositories: they run once, with the first one.
        if uncommitted == MEASURED_REPOSITORIES[0] {
            eprintln!("testing");
            groups.extend(tests(&sources));
        }
        let results = json!({
            "identity": identity,
            "repository": uncommitted.name(),
            "groups": groups,
        });
        let path = result_file(&performance, &identity);
        fs::write(&path, serde_json::to_string_pretty(&results).unwrap()).unwrap();
        println!("{}", path.display());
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

fn git(args: &[&str]) -> String {
    output(Command::new("git").args(args))
}

fn repository_path(performance: &Path, uncommitted: Uncommitted) -> PathBuf {
    performance.join("repositories").join(uncommitted.name())
}

/// Generate the measured repositories again, with the generator of the working tree.
fn generate_repositories(performance: &Path) {
    for uncommitted in MEASURED_REPOSITORIES {
        let path = repository_path(performance, uncommitted);
        if path.exists() {
            fs::remove_dir_all(&path).unwrap();
        }
        let git = Git::on_branch_in(Directory::Persistent(path));
        performance_repository::generate(&git, uncommitted);
    }
}

/// The tree of the files of the index of the repository `directory`, with the changes of its
/// working tree: those of the tracked files only if `untracked` is `Untracked::Excluded`.
fn working_tree(directory: &Path, untracked: Untracked) -> String {
    let git_directory = output(
        Command::new("git")
            .current_dir(directory)
            .args(["rev-parse", "--absolute-git-dir"]),
    );
    let index = tempfile::NamedTempFile::new().unwrap();
    fs::copy(Path::new(&git_directory).join("index"), index.path()).unwrap();
    let add = match untracked {
        Untracked::Excluded => "--update",
        Untracked::Included => "--all",
    };
    let git_with_index = |args: &[&str]| {
        output(
            Command::new("git")
                .current_dir(directory)
                .env("GIT_INDEX_FILE", index.path())
                .args(args),
        )
    };
    git_with_index(&["add", add]);
    git_with_index(&["write-tree"])
}

/// Whether [`working_tree()`] includes the untracked files.
#[derive(Debug, Clone, Copy)]
enum Untracked {
    Excluded,
    Included,
}

/// The tree of `revision`, or of the tracked files of the working tree.
fn source_tree(revision: Option<&str>) -> String {
    match revision {
        Some(revision) => git(&["rev-parse", &format!("{revision}^{{tree}}")]),
        None => working_tree(Path::new("."), Untracked::Excluded),
    }
}

/// The identity of the repository at `path`: everything that changes what `reedi` displays.
fn repository_identity(path: &Path) -> Value {
    // The index of the repository being committed to, set by git for its hooks, is ignored.
    let git_in = |args: &[&str]| {
        output(
            Command::new("git")
                .current_dir(path)
                .env_remove("GIT_INDEX_FILE")
                .args(args),
        )
    };
    let config = git_in(&["config", "--list", "--local"]);
    let config_hash = output(
        Command::new("sh")
            .current_dir(path)
            .args(["-c", "git config --list --local | git hash-object --stdin"]),
    );
    debug_assert!(!config.is_empty());
    json!({
        "head": git_in(&["rev-parse", "HEAD"]),
        "upstream": git_in(&["rev-parse", "@{upstream}"]),
        "index": git_in(&["write-tree"]),
        "working_directory": working_tree(path, Untracked::Included),
        "config": config_hash,
    })
}

/// The identity of the results of the source `tree` on the repository at `repository`.
fn identity(tree: &str, repository: &Path) -> Value {
    json!({
        "source": tree,
        "repository": repository_identity(repository),
        "script": git(&["hash-object", MEASUREMENT_SOURCE]),
    })
}

/// The file of the results of `identity`, named by the hash of its JSON.
fn result_file(performance: &Path, identity: &Value) -> PathBuf {
    let mut child = Command::new("git")
        .args(["hash-object", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    serde_json::to_writer(child.stdin.take().unwrap(), identity).unwrap();
    let output = child.wait_with_output().unwrap();
    let key = String::from_utf8(output.stdout).unwrap();
    performance.join(format!("{}.json", key.trim_end()))
}

/// The directory of the sources of `tree`: the working tree, or an export of `revision` (with the
/// `modalkit` submodule at its recorded commit), so that nothing is stashed.
fn sources(performance: &Path, tree: &str, revision: Option<&str>) -> PathBuf {
    let Some(revision) = revision else {
        return PathBuf::from(".").canonicalize().unwrap();
    };
    let directory = performance.join("src").join(tree);
    if !directory.exists() {
        fs::create_dir_all(&directory).unwrap();
        // The spaces ending file names are removed: cargo misreads such paths in its dep-info
        // files, and would build the sources again each time. The files get the current time
        // (`-m`) rather than the one of the commit: the revisions share their build artifacts,
        // which cargo would otherwise reuse for a revision older than the last build.
        let export = |repository: &str, commit: &str, destination: &Path| {
            let command = format!(
                "git -C {repository} archive {commit} | tar -x -m --transform='s/ $//' -C {}",
                destination.display()
            );
            output(Command::new("sh").args(["-c", &command]));
        };
        export(".", revision, &directory);
        let modalkit = Command::new("git")
            .args([
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{revision}:modalkit"),
            ])
            .output()
            .unwrap();
        if modalkit.status.success() {
            let commit = String::from_utf8(modalkit.stdout).unwrap();
            export("modalkit", commit.trim(), &directory.join("modalkit"));
        }
    }
    directory
}

/// Delete the `reedi` binary that cargo copies to `directory` when it builds it, so that the next
/// build copies it again: cargo doesn't copy it for a revision already built, whose binary would
/// otherwise be the one of the last revision built.
fn remove_copied_binary(directory: &Path) {
    match fs::remove_file(directory.join("reedi")) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => panic!("{error}"),
        _ => {}
    }
}

/// The `reedi` binary of `tree`, built from `sources` unless it is kept already.
fn binary(performance: &Path, tree: &str, sources: &Path) -> PathBuf {
    let binary = performance.join("bin").join(tree);
    if !binary.exists() {
        remove_copied_binary(&Path::new(PROFILING_TARGET_DIRECTORY).join("profiling"));
        output(
            Command::new("cargo")
                .args(["build", "--profile", "profiling", "--manifest-path"])
                .arg(sources.join("Cargo.toml"))
                .env("RUSTFLAGS", PROFILING_RUSTFLAGS)
                .env("CARGO_TARGET_DIR", PROFILING_TARGET_DIRECTORY)
                .stdout(Stdio::inherit()),
        );
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::copy(
            Path::new(PROFILING_TARGET_DIRECTORY).join("profiling/reedi"),
            &binary,
        )
        .unwrap();
    }
    binary.canonicalize().unwrap()
}

/// Whether `binary` has the hidden option `option`.
fn supports(binary: &Path, option: &str) -> bool {
    let help = output(Command::new(binary).arg("--help-hidden"));
    help.contains(option)
}

/// The user actions replayed as the first one on a terminal `height` rows tall: the keys, then the
/// mouse events on the first column of the middle row above the status bar, where no separator of
/// split rows is.
fn first_actions(height: u16) -> Vec<String> {
    let middle_row = (height - 1) / 2;
    FIRST_ACTION_KEYS
        .iter()
        .map(|key| key.to_string())
        .chain(
            FIRST_ACTION_MOUSE_EVENTS
                .iter()
                .map(|event| format!("<{event}:0,{middle_row}>")),
        )
        .collect()
}

/// The keys replayed in `scenario`, in `repository`, on a terminal of size `(width, height)`, and
/// whether they wait for the whole content to be parsed.
fn keys(scenario: Scenario, repository: &Path, (width, height): (u16, u16)) -> (String, bool) {
    let height = usize::from(height);
    match scenario {
        Scenario::Open => ("jq".to_string(), false),
        Scenario::Scroll => (
            format!(
                "{}q",
                "j".repeat(height + height * SCROLLED_HALF_SCREENS_COUNT / 2)
            ),
            true,
        ),
        Scenario::HalfPage => {
            let line_joiner = reedi::syntax::runtime()
                .map(|runtime| Arc::new(reedi::syntax::LineJoiner::new(runtime)));
            let revisions = reedi::log::revisions_shown_at_startup(
                &reedi::cli::Cli::parse_from(["reedi"]),
                repository,
                line_joiner,
            )
            .unwrap();
            let rows_count = reedi::test_support::rows_of_revisions(&revisions, width).len();
            // `d` moves half of the rows above the status bar; one more reaches the last row of
            // the revision measured, whose rows may differ a bit.
            let half_page = (height - 1) / 2;
            ("d".repeat(rows_count.div_ceil(half_page) + 1) + "q", true)
        }
        // The messages of the generated commits start with `Revision <number>:`.
        Scenario::Search => (
            format!("/rev<Space>1<CR>{}q", "n".repeat(SEARCH_NEXT_COUNT)),
            true,
        ),
    }
}

/// A run of `reedi`: its measures, and the durations of its refreshes in milliseconds.
struct Run {
    measures: BTreeMap<&'static str, Option<f64>>,
    refreshes: Vec<f64>,
}

/// The run of `binary` in `repository`, on a terminal of size `(width, height)`, replaying `keys`
/// (and whether they wait for the whole content to be parsed), with `--send-keys-after-parse` if
/// `binary` has it (`after_parse`), every key drawn.
fn run(
    binary: &Path,
    repository: &Path,
    config: &Path,
    (width, height): (u16, u16),
    (keys, waiting_for_parse): &(String, bool),
    after_parse: bool,
) -> Run {
    let [stat, memory, timing] = [(); 3].map(|()| tempfile::NamedTempFile::new().unwrap());
    let send_keys = if *waiting_for_parse && after_parse {
        SEND_KEYS_AFTER_PARSE
    } else {
        "--send-keys"
    };
    let command = format!(
        "stty cols {width} rows {height}; perf stat -x, -e instructions:u,task-clock -o {} -- \
         /usr/bin/time -f %M -o {} {} {send_keys} '{keys}' --draw-every-key --timing {}",
        stat.path().display(),
        memory.path().display(),
        binary.display(),
        timing.path().display()
    );
    let start = Instant::now();
    let status = Command::new("script")
        .args(["--quiet", "--return", "--command", &command, "/dev/null"])
        .current_dir(repository)
        // The index of the repository being committed to, set by git for its hooks, is ignored.
        .env_remove("GIT_INDEX_FILE")
        .env("XDG_CONFIG_HOME", config)
        // So that `perf` writes its numbers with a decimal point, not with a comma like the
        // separator of its fields.
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()
        .unwrap();
    let wall_time = start.elapsed();
    assert!(status.success(), "{command} failed");
    let stat = fs::read_to_string(stat.path()).unwrap();
    let counter = |event: &str| counter(&stat, event);
    let memory = fs::read_to_string(memory.path()).unwrap();
    let timing: Value = serde_json::from_str(&fs::read_to_string(timing.path()).unwrap()).unwrap();
    let refreshes: Vec<_> = timing["refresh_ms"]
        .as_array()
        .map(|refreshes| refreshes.iter().filter_map(Value::as_f64).collect())
        .unwrap_or_default();
    let longest_refresh = refreshes.iter().copied().reduce(f64::max);
    let measures = BTreeMap::from([
        ("instructions", counter("instructions")),
        (
            "cpu_time_s",
            counter("task-clock").map(|milliseconds| milliseconds / 1000.0),
        ),
        ("wall_time_s", Some(wall_time.as_secs_f64())),
        (
            "peak_memory_kb",
            memory
                .lines()
                .last()
                .and_then(|line| line.trim().parse().ok()),
        ),
        (
            "first_full_screen_ms",
            timing["first_full_screen_ms"].as_f64(),
        ),
        (
            "first_user_action_applied_ms",
            timing["first_user_action_applied_ms"].as_f64(),
        ),
        (
            "first_complete_screen_ms",
            timing["first_complete_screen_ms"].as_f64(),
        ),
        (
            "first_colored_screen_ms",
            timing["first_colored_screen_ms"].as_f64(),
        ),
        (
            "whole_content_parsed_ms",
            timing["whole_content_parsed_ms"].as_f64(),
        ),
        ("longest_refresh_ms", longest_refresh),
        (
            "longest_search_jump_ms",
            timing["longest_search_jump_ms"].as_f64(),
        ),
    ]);
    Run { measures, refreshes }
}

/// The longest, over the refreshes of `runs` (the same keys replayed), of the fastest of each
/// refresh, so that the slowest refresh is not one slowed down by chance.
fn longest_fastest_refresh(runs: &[Run]) -> Option<f64> {
    let refreshes_count = runs.iter().map(|run| run.refreshes.len()).min()?;
    (0..refreshes_count)
        .map(|index| {
            runs.iter()
                .map(|run| run.refreshes[index])
                .fold(f64::INFINITY, f64::min)
        })
        .reduce(f64::max)
}

/// The value of the counter of `event` in the `stat` written by `perf stat -x,`.
fn counter(stat: &str, event: &str) -> Option<f64> {
    stat.lines().find_map(|line| {
        let fields = line.split(',').collect::<Vec<_>>();
        let is_event = fields.get(2).is_some_and(|name| name.starts_with(event));
        if is_event {
            fields[0].parse::<f64>().ok()
        } else {
            None
        }
    })
}

/// The median of each measure of `runs`, ignoring the runs without it.
fn medians(runs: &[Run]) -> Value {
    let medians = runs[0]
        .measures
        .keys()
        .map(|measure| {
            let mut values = runs
                .iter()
                .filter_map(|run| run.measures[measure])
                .collect::<Vec<_>>();
            values.sort_by(f64::total_cmp);
            let median = values.get(values.len().saturating_sub(1) / 2).copied();
            (measure.to_string(), json!(median))
        })
        .collect::<Map<_, _>>();
    Value::Object(medians)
}

/// The groups of measures of the benches of `sources` on `repository`.
fn benches(sources: &Path, repository: &Path) -> Map<String, Value> {
    let table = output(
        Command::new("cargo")
            .args([
                "bench",
                "--quiet",
                "--bench",
                "performance",
                "--manifest-path",
            ])
            .arg(sources.join("Cargo.toml"))
            .env("REEDI_PERFORMANCE_REPOSITORY", repository)
            .env("RUSTFLAGS", PROFILING_RUSTFLAGS)
            .env("CARGO_TARGET_DIR", PROFILING_TARGET_DIRECTORY),
    );
    parse_benches(&table).unwrap_or_else(|error| panic!("{error}"))
}

/// The group of the tests of `sources`: the wall time and the instructions of the test suite. The
/// tests are built first, so that the build isn't timed, then their binaries run under a single
/// `perf stat`, without cargo, whose own work would be counted.
fn tests(sources: &Path) -> Map<String, Value> {
    remove_copied_binary(&Path::new(TESTS_TARGET_DIRECTORY).join("debug"));
    let build = output(
        Command::new("cargo")
            .args([
                "test",
                "--workspace",
                "--features",
                "reedi/test-support",
                "--no-run",
                "--message-format=json",
                "--manifest-path",
            ])
            .arg(sources.join("Cargo.toml"))
            .env("CARGO_TARGET_DIR", TESTS_TARGET_DIRECTORY),
    );
    let binaries = test_binaries(&build).unwrap_or_else(|error| panic!("{error}"));
    let stat = tempfile::NamedTempFile::new().unwrap();
    let mut command = Command::new("perf");
    command
        .args(["stat", "-x,", "-e", "instructions:u", "-o"])
        .arg(stat.path())
        .args([
            "--",
            "sh",
            "-c",
            // Each binary runs in the directory of its package, like cargo runs it.
            r#"
            while [ $# -gt 0 ]; do
                (cd "$1" && "$2") || exit 1
                shift 2
            done
            "#,
            "sh",
        ])
        .args(binaries.iter().flat_map(|(directory, binary)| [directory, binary]))
        // So that `perf` writes its numbers with a decimal point.
        .env("LC_ALL", "C")
        .stdout(Stdio::null());
    let start = Instant::now();
    let status = command.status().unwrap();
    let wall_time = start.elapsed();
    assert!(status.success(), "{command:?} failed");
    let stat = fs::read_to_string(stat.path()).unwrap();
    Map::from_iter([(
        "tests".to_string(),
        json!({
            "total_s": wall_time.as_secs_f64(),
            "instructions": counter(&stat, "instructions"),
        }),
    )])
}

/// The directory of the package and the path of each test binary of the `build` messages of
/// `cargo test --no-run --message-format=json`.
fn test_binaries(build: &str) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    let binaries = build
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|message| {
            message["reason"] == "compiler-artifact" && message["profile"]["test"] == true
        })
        .filter_map(|artifact| {
            let binary = artifact["executable"].as_str()?;
            let manifest = Path::new(artifact["manifest_path"].as_str()?);
            Some((manifest.parent()?.to_path_buf(), PathBuf::from(binary)))
        })
        .collect::<Vec<_>>();
    if binaries.is_empty() {
        return Err("no test binary built".to_string());
    }
    Ok(binaries)
}

/// The fastest time, median allocations count and median allocated bytes of each bench of the
/// `table` divan prints, and the instructions of the `bench <bench> instructions <count>` lines the
/// benches print after it. The fastest time varies less between runs than the median: the other
/// processes only make a sample slower. divan has no machine-readable output: fails if the columns
/// of the table are not the expected ones, rather than returning wrong numbers.
fn parse_benches(table: &str) -> Result<Map<String, Value>, String> {
    let mut lines = table.lines().skip_while(|line| !line.contains("fastest"));
    let header = lines.next().ok_or("no divan table")?;
    let columns = header.split('│').map(str::trim).collect::<Vec<_>>();
    if columns.get(1..) != Some(&["slowest", "median", "mean", "samples", "iters"][..])
        || !columns[0].ends_with("fastest")
    {
        return Err(format!("unexpected divan table: {header}"));
    }
    let mut benches = Map::new();
    let mut parent = "";
    let mut bench = String::new();
    let mut expected = Expected::Row;
    for line in lines {
        if let Some((bench, instructions)) = line.rsplit_once(" instructions ") {
            let instructions = instructions.parse::<f64>().map_err(|_| line)?;
            benches.get_mut(bench).ok_or(line)?["instructions"] = json!(instructions);
            continue;
        }
        let tree_drawn = line.trim_start_matches(['│', ' ']);
        let is_row = tree_drawn.starts_with(['├', '╰']);
        let is_nested = is_row && tree_drawn.len() != line.len();
        let columns = line
            .trim_start_matches(['│', '├', '╰', '─', ' '])
            .split('│')
            .map(str::trim)
            .collect::<Vec<_>>();
        let (first, median) = (columns[0], columns.get(2).copied().unwrap_or(""));
        match expected {
            _ if first == "alloc:" => expected = Expected::AllocationsCount,
            Expected::AllocationsCount => {
                benches[&bench]["allocations"] = json!(median.parse::<f64>().map_err(|_| line)?);
                expected = Expected::AllocatedBytes;
            }
            Expected::AllocatedBytes => {
                benches[&bench]["allocated_bytes"] = json!(quantity(median, BYTES).ok_or(line)?);
                expected = Expected::Row;
            }
            Expected::Row if is_row => {
                let (name, fastest) = first.split_once(' ').unwrap_or((first, ""));
                if median.is_empty() {
                    parent = name;
                    continue;
                }
                bench = if is_nested {
                    format!("bench {parent} {name}")
                } else {
                    format!("bench {name}")
                };
                let fastest_time = quantity(fastest.trim(), SECONDS).ok_or(line)?;
                benches.insert(bench.clone(), json!({"fastest_s": fastest_time}));
            }
            Expected::Row => {}
        }
    }
    if benches.is_empty() {
        return Err("no bench in the divan table".to_string());
    }
    Ok(benches)
}

/// The next line [`parse_benches()`] expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expected {
    /// A bench, or anything else to skip.
    Row,
    /// The line after `alloc:`.
    AllocationsCount,
    /// The line after the allocations count.
    AllocatedBytes,
}

/// The units of the durations divan prints, with their power of ten in seconds.
const SECONDS: &[(&str, i32)] = &[("s", 0), ("ms", -3), ("µs", -6), ("ns", -9)];
/// The units of the sizes divan prints, with their power of ten in bytes.
const BYTES: &[(&str, i32)] = &[("B", 0), ("KB", 3), ("MB", 6), ("GB", 9)];

/// The value of `text` (a number and one of `units`), in the base unit of `units`.
fn quantity(text: &str, units: &[(&str, i32)]) -> Option<f64> {
    let (number, unit) = text.split_once(' ')?;
    let (_, exponent) = units.iter().find(|(name, _)| *name == unit)?;
    let number = number.parse::<f64>().ok()?;
    // Divided rather than multiplied by a negative power, which isn't exact (85.28 ms would not
    // be 0.08528 s).
    if *exponent < 0 {
        Some(number / 10f64.powi(-exponent))
    } else {
        Some(number * 10f64.powi(*exponent))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A table of divan with a top-level bench, a group of benches, and a group of benches on
    /// the last branch of the tree.
    const TABLE: &str = "\
Timer precision: 32 ns
performance             fastest       │ slowest       │ median        │ mean          │ samples │ iters
├─ displayed_revisions  81.92 ms      │ 294.8 ms      │ 85.28 ms      │ 107.7 ms      │ 10      │ 10
│                       max alloc:    │               │               │               │         │
│                         14070       │ 14073         │ 14070         │ 14070         │         │
│                         1.758 MB    │ 1.759 MB      │ 1.758 MB      │ 1.758 MB      │         │
│                       alloc:        │               │               │               │         │
│                         21653       │ 21656         │ 21653         │ 21653         │         │
│                         31.05 MB    │ 31.05 MB      │ 31.05 MB      │ 31.05 MB      │         │
├─ frame                              │               │               │               │         │
│  ├─ 80x24             354.1 µs      │ 2.04 ms       │ 573.1 µs      │ 541.7 µs      │ 100     │ 100
│  │                    alloc:        │               │               │               │         │
│  │                      53          │ 53            │ 53            │ 54.53         │         │
│  │                      277.3 KB    │ 277.3 KB      │ 277.3 KB      │ 277.6 KB      │         │
╰─ startup                            │               │               │               │         │
   ╰─ 200x50            2.373 s       │ 2.697 s       │ 2.497 s       │ 2.5 s         │ 10      │ 10
                        alloc:        │               │               │               │         │
                          4952692     │ 4952692       │ 4952692       │ 4952692       │         │
                          847.4 MB    │ 847.4 MB      │ 847.4 MB      │ 847.4 MB      │         │
";

    #[test]
    fn longest_refresh_is_the_slowest_of_the_fastest_of_each_refresh() {
        let run = |refreshes: &[f64]| Run {
            measures: BTreeMap::new(),
            refreshes: refreshes.to_vec(),
        };
        // The second refresh is slowed down by chance in the first run only.
        let runs = [run(&[1.0, 9.0, 3.0]), run(&[2.0, 2.0, 4.0])];
        assert_eq!(longest_fastest_refresh(&runs), Some(3.0));
    }

    #[test]
    fn bench_times_are_the_fastest_and_allocations_the_median() {
        let benches = parse_benches(TABLE).unwrap();
        assert_eq!(
            Value::Object(benches),
            json!({
                "bench displayed_revisions":
                    {"fastest_s": 0.08192, "allocations": 21653.0, "allocated_bytes": 31.05e6},
                // Divided, like `quantity()` does.
                "bench frame 80x24":
                    {"fastest_s": 354.1 / 1e6, "allocations": 53.0, "allocated_bytes": 277.3e3},
                "bench startup 200x50":
                    {"fastest_s": 2.373, "allocations": 4952692.0, "allocated_bytes": 847.4e6},
            })
        );
    }

    /// The lines the benches print after `TABLE`, for 2 of its 3 benches.
    const INSTRUCTIONS: &str = "\
bench displayed_revisions instructions 1000
bench frame 80x24 instructions 20
";

    #[test]
    fn instructions_are_read_from_the_lines_after_the_table() {
        let benches = parse_benches(&format!("{TABLE}{INSTRUCTIONS}")).unwrap();
        assert_eq!(
            benches["bench displayed_revisions"]["instructions"],
            json!(1000.0)
        );
        assert_eq!(benches["bench frame 80x24"]["instructions"], json!(20.0));
        assert_eq!(benches["bench startup 200x50"].get("instructions"), None);
    }

    #[test]
    fn instructions_of_a_bench_missing_from_the_table_are_an_error() {
        assert!(parse_benches(&format!("{TABLE}bench rewrap 80 instructions 10\n")).is_err());
    }

    /// The messages of a build of a library, its test binary, and the end of the build.
    const BUILD: &str = r#"
{"reason":"compiler-artifact","manifest_path":"/reedi/reediif/Cargo.toml","profile":{"test":false},"executable":null}
{"reason":"compiler-artifact","manifest_path":"/reedi/reediif/Cargo.toml","profile":{"test":true},"executable":"/reedi/target/debug/deps/reediif-0123"}
{"reason":"build-finished","success":true}
"#;

    #[test]
    fn test_binaries_are_listed_with_the_directory_of_their_package() {
        assert_eq!(
            test_binaries(BUILD).unwrap(),
            [(
                PathBuf::from("/reedi/reediif"),
                PathBuf::from("/reedi/target/debug/deps/reediif-0123")
            )]
        );
    }

    #[test]
    fn unexpected_divan_table_is_an_error() {
        let table = TABLE.replace("│ median", "│ middle");
        assert!(
            parse_benches(&table)
                .unwrap_err()
                .starts_with("unexpected divan table")
        );
    }
}
