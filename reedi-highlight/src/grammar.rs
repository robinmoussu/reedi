// Derived from helix helix-loader/src/grammar.rs (commit ffcec2ede), by the helix contributors,
// MPL-2.0.

//! The grammars: their sources are fetched with git and built into shared libraries.

use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::SystemTime;

use serde::Deserialize;
use tree_house::tree_sitter::Grammar;

use crate::config::LANGUAGES_TOML;
use crate::runtime::Runtime;

#[cfg(target_os = "macos")]
const DYLIB_EXTENSION: &str = "dylib";

#[cfg(all(unix, not(target_os = "macos")))]
const DYLIB_EXTENSION: &str = "so";

#[cfg(windows)]
const DYLIB_EXTENSION: &str = "dll";

const GRAMMARS_DIRECTORY: &str = "grammars";
/// The extension of a library being built.
const PARTIAL_LIBRARY_EXTENSION: &str = "partial";
const SOURCES_DIRECTORY: &str = "sources";

#[derive(Debug, Deserialize)]
struct Configuration {
    #[serde(rename = "use-grammars")]
    pub grammar_selection: Option<GrammarSelection>,
    pub grammar: Vec<GrammarConfiguration>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase", untagged)]
pub enum GrammarSelection {
    Only { only: HashSet<String> },
    Except { except: HashSet<String> },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrammarConfiguration {
    #[serde(rename = "name")]
    pub grammar_id: String,
    pub source: GrammarSource,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrammarSource {
    #[serde(rename = "git")]
    pub remote: String,
    #[serde(rename = "rev")]
    pub revision: String,
    pub subpath: Option<String>,
}

const BUILD_TARGET: &str = env!("BUILD_TARGET");

/// The grammar cannot be loaded.
#[derive(Debug)]
pub enum LoadError {
    /// The name has path components, so it would load a library outside the runtime directories.
    InvalidName(String),
    /// The library is not a grammar, or one of an incompatible version.
    Invalid(String),
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            LoadError::InvalidName(name) => write!(f, "invalid grammar name {name:?}"),
            LoadError::Invalid(error) => write!(f, "{error}"),
        }
    }
}

/// Loads the grammar `name` from its library in the runtime, `None` if it isn't built.
pub fn get_language(runtime: &Runtime, name: &str) -> Result<Option<Grammar>, LoadError> {
    if Path::new(name).file_name() != Some(name.as_ref()) {
        return Err(LoadError::InvalidName(name.to_string()));
    }

    let library_path = runtime.file(library_relative_path(name));
    if !library_path.exists() {
        return Ok(None);
    }

    let grammar = unsafe { Grammar::new(name, &library_path) }
        .map_err(|error| LoadError::Invalid(error.to_string()))?;
    Ok(Some(grammar))
}

/// Whether the library of the grammar `name` is in the runtime.
pub fn is_built(runtime: &Runtime, name: &str) -> bool {
    runtime.file(library_relative_path(name)).exists()
}

/// The path of the library of the grammar `name`, relative to a runtime directory.
fn library_relative_path(name: &str) -> PathBuf {
    let mut path = Path::new(GRAMMARS_DIRECTORY).join(name);
    path.set_extension(DYLIB_EXTENSION);
    path
}

/// The directory the sources of the grammar `name` are fetched in.
pub fn sources_directory(runtime: &Runtime, name: &str) -> PathBuf {
    runtime
        .data_directory
        .join(GRAMMARS_DIRECTORY)
        .join(SOURCES_DIRECTORY)
        .join(name)
}

/// The grammars of the built-in `languages.toml`, without those its `use-grammars` excludes.
pub fn grammar_configs() -> Vec<GrammarConfiguration> {
    let config: Configuration =
        toml::from_str(LANGUAGES_TOML).expect("the built-in languages.toml is valid");

    match config.grammar_selection {
        Some(GrammarSelection::Only { only: selections }) => config
            .grammar
            .into_iter()
            .filter(|grammar| selections.contains(&grammar.grammar_id))
            .collect(),
        Some(GrammarSelection::Except { except: rejections }) => config
            .grammar
            .into_iter()
            .filter(|grammar| !rejections.contains(&grammar.grammar_id))
            .collect(),
        None => config.grammar,
    }
}

/// Runs `job` on each grammar in parallel, and returns each grammar ID with its result, in the
/// order the jobs finished.
pub fn run_parallel<F, Res>(grammars: &[GrammarConfiguration], job: F) -> Vec<(String, Res)>
where
    F: Fn(&GrammarConfiguration) -> Res + Sync,
    Res: Send,
{
    let threads_count = thread::available_parallelism().map_or(1, usize::from);
    let next_index = AtomicUsize::new(0);
    let results = Mutex::new(Vec::with_capacity(grammars.len()));
    thread::scope(|scope| {
        for _ in 0..threads_count.min(grammars.len()) {
            scope.spawn(|| {
                while let Some(grammar) = grammars.get(next_index.fetch_add(1, Ordering::Relaxed)) {
                    let result = job(grammar);
                    results
                        .lock()
                        .expect("no job panics while holding the lock")
                        .push((grammar.grammar_id.clone(), result));
                }
            });
        }
    });
    results
        .into_inner()
        .expect("no job panics while holding the lock")
}

pub enum FetchStatus {
    GitUpToDate,
    GitUpdated { revision: String },
}

/// The sources of a grammar cannot be fetched.
#[derive(Debug)]
pub enum FetchError {
    /// The remote cannot be reached now (no network, connection failure, timeout, server error).
    Unreachable(String),
    /// The remote refused the fetch, or its answer cannot be used.
    Refused(String),
    /// The sources cannot be written.
    Unwritable(String),
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            FetchError::Unreachable(error) => write!(f, "remote unreachable: {error}"),
            FetchError::Refused(error) => write!(f, "fetch failed: {error}"),
            FetchError::Unwritable(error) => write!(f, "cannot write the sources: {error}"),
        }
    }
}

/// Fetches the sources of `grammar` at its revision, unless they are already there.
#[cfg(feature = "network")]
pub fn fetch_grammar(
    runtime: &Runtime,
    grammar: &GrammarConfiguration,
) -> Result<FetchStatus, FetchError> {
    let directory = sources_directory(runtime, &grammar.grammar_id);
    let revision = &grammar.source.revision;
    if git::is_checked_out(&directory, revision) {
        return Ok(FetchStatus::GitUpToDate);
    }

    git::fetch(&directory, &grammar.source.remote, revision)?;

    Ok(FetchStatus::GitUpdated { revision: revision.to_string() })
}

#[cfg(feature = "network")]
mod git {
    use std::fs;
    use std::io;
    use std::num::NonZeroU32;
    use std::path::Path;
    use std::sync::atomic::AtomicBool;

    use gix::ObjectId;
    use gix::progress::Discard;
    use gix::refs::Target;
    use gix::refs::transaction::Change;
    use gix::refs::transaction::LogChange;
    use gix::refs::transaction::PreviousValue;
    use gix::refs::transaction::RefEdit;
    use gix::remote::Direction;
    use gix::remote::fetch::Shallow;
    use gix::worktree::stack::state::attributes::Source;

    use super::FetchError;

    /// Whether `directory` is a git repository where the commit of `revision` (a commit, or a tag
    /// of a commit) is checked out: [`fetch()`] made HEAD designate this commit.
    pub(super) fn is_checked_out(directory: &Path, revision: &str) -> bool {
        let checked_out = || -> Option<bool> {
            let repository = gix::open(directory).ok()?;
            let id = ObjectId::from_hex(revision.as_bytes()).ok()?;
            let commit = repository.find_object(id).ok()?.peel_to_commit().ok()?;
            // The target of HEAD itself: a HEAD designating a tag of the commit isn't peeled.
            let head = repository.find_reference("HEAD").ok()?;
            Some(head.target().try_id()? == commit.id)
        };
        checked_out().unwrap_or(false)
    }

    /// Fetches the commit of `revision` (a commit, or a tag of a commit) of `remote` alone, and
    /// checks it out in `directory`, which is first emptied.
    pub(super) fn fetch(directory: &Path, remote: &str, revision: &str) -> Result<(), FetchError> {
        match fs::remove_dir_all(directory) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                return Err(FetchError::Unwritable(error.to_string()));
            }
            _ => {}
        }
        fs::create_dir_all(directory).map_err(|error| FetchError::Unwritable(error.to_string()))?;
        let repository = gix::init(directory).map_err(unwritable)?;

        let should_interrupt = AtomicBool::new(false);
        repository
            .remote_at(remote)
            .map_err(refused)?
            .with_refspecs([revision], Direction::Fetch)
            .map_err(refused)?
            .connect(Direction::Fetch)
            .map_err(network)?
            .prepare_fetch(Discard, Default::default())
            .map_err(network)?
            .with_shallow(Shallow::DepthAtRemote(NonZeroU32::MIN))
            .receive(Discard, &should_interrupt)
            .map_err(network)?;

        let revision_id = ObjectId::from_hex(revision.as_bytes()).map_err(refused)?;
        let commit = repository
            .find_object(revision_id)
            .map_err(refused)?
            .peel_to_commit()
            .map_err(refused)?;
        let tree_id = commit.tree_id().map_err(refused)?;
        let mut index = repository.index_from_tree(&tree_id).map_err(refused)?;
        let mut options = repository
            .checkout_options(Source::IdMapping)
            .map_err(unwritable)?;
        options.destination_is_initially_empty = true;
        let objects = repository.objects.clone().into_arc().map_err(unwritable)?;
        gix::worktree::state::checkout(
            &mut index,
            directory,
            objects,
            &Discard,
            &Discard,
            &should_interrupt,
            options,
        )
        .map_err(unwritable)?;
        index.write(Default::default()).map_err(unwritable)?;
        // Written last, so that HEAD designates the commit only once its files are checked out.
        repository
            .edit_reference(RefEdit {
                change: Change::Update {
                    log: LogChange::default(),
                    expected: PreviousValue::Any,
                    new: Target::Object(commit.id),
                },
                name: "HEAD".try_into().expect("HEAD is a valid reference name"),
                deref: false,
            })
            .map_err(unwritable)?;
        Ok(())
    }

    /// An error of the exchange with the remote: `Unreachable` if retrying later may succeed.
    fn network(error: impl std::error::Error + 'static) -> FetchError {
        if gix::error::classify(&error).is_retryable() {
            FetchError::Unreachable(error.to_string())
        } else {
            FetchError::Refused(error.to_string())
        }
    }

    fn refused(error: impl std::error::Error) -> FetchError {
        FetchError::Refused(error.to_string())
    }

    fn unwritable(error: impl std::error::Error) -> FetchError {
        FetchError::Unwritable(error.to_string())
    }
}

pub enum BuildStatus {
    AlreadyBuilt,
    Built,
}

/// A grammar cannot be built.
#[derive(Debug)]
pub enum BuildError {
    /// The directory of the sources (the one of `parser.c`) has no `parser.c`.
    NoSources(PathBuf),
    /// The C/C++ compiler cannot be run.
    NoCompiler(String),
    /// The compiler failed.
    Failed(String),
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            BuildError::NoSources(directory) => write!(f, "no sources in {}", directory.display()),
            BuildError::NoCompiler(error) => write!(f, "cannot run the C/C++ compiler: {error}"),
            BuildError::Failed(error) => write!(f, "{error}"),
        }
    }
}

/// Builds the library of `grammar` from its sources, unless it is newer than them.
pub fn build_grammar(
    runtime: &Runtime,
    grammar: &GrammarConfiguration,
) -> Result<BuildStatus, BuildError> {
    let grammar_dir = sources_directory(runtime, &grammar.grammar_id);
    let path = match &grammar.source.subpath {
        Some(subpath) => grammar_dir.join(subpath),
        None => grammar_dir,
    }
    .join("src");
    // A fetch that failed may leave a repository without files.
    if !path.join("parser.c").exists() {
        return Err(BuildError::NoSources(path));
    }

    build_tree_sitter_library(runtime, &path, grammar)
}

fn build_tree_sitter_library(
    runtime: &Runtime,
    src_path: &Path,
    grammar: &GrammarConfiguration,
) -> Result<BuildStatus, BuildError> {
    let header_path = src_path;
    let parser_path = src_path.join("parser.c");
    let mut scanner_path = src_path.join("scanner.c");

    let scanner_path = if scanner_path.exists() {
        Some(scanner_path)
    } else {
        scanner_path.set_extension("cc");
        if scanner_path.exists() {
            Some(scanner_path)
        } else {
            None
        }
    };
    let library_path = runtime
        .data_directory
        .join(library_relative_path(&grammar.grammar_id));

    let recompile =
        needs_recompile(&library_path, &parser_path, scanner_path.as_ref()).map_err(|error| {
            BuildError::Failed(format!(
                "Failed to compare source and binary timestamps: {error}"
            ))
        })?;

    if !recompile {
        return Ok(BuildStatus::AlreadyBuilt);
    }
    if let Some(parent) = library_path.parent() {
        fs::create_dir_all(parent).map_err(|error| BuildError::Failed(error.to_string()))?;
    }
    // The library is renamed once complete, so that an interrupted build leaves no library.
    let partial_library_path = library_path.with_extension(PARTIAL_LIBRARY_EXTENSION);

    let compiler = compiler()?;
    let mut command = Command::new(compiler.path());
    command.current_dir(src_path);
    command.envs(compiler.get_envs());

    command.args(compiler.args());
    // The object file of a C++ scanner, removed once linked.
    let mut object_file = None;

    if compiler.is_like_msvc() {
        command
            .args(["/nologo", "/LD", "/I"])
            .arg(header_path)
            .arg("/utf-8")
            .arg("/std:c11");
        if let Some(scanner_path) = scanner_path.as_ref() {
            if scanner_path.extension() == Some("c".as_ref()) {
                command.arg(scanner_path);
            } else {
                let mut cpp_command = Command::new(compiler.path());
                cpp_command.current_dir(src_path);
                cpp_command.envs(compiler.get_envs());
                cpp_command.args(compiler.args());
                let scanner_object =
                    library_path.with_file_name(format!("{}_scanner.obj", grammar.grammar_id));
                cpp_command
                    .args(["/nologo", "/LD", "/I"])
                    .arg(header_path)
                    .arg("/utf-8")
                    .arg("/std:c++14")
                    .arg(format!("/Fo{}", scanner_object.display()))
                    .arg("/c")
                    .arg(scanner_path);
                run_compiler(&mut cpp_command)?;
                command.arg(&scanner_object);
                object_file = Some(scanner_object);
            }
        }

        command
            .arg(parser_path)
            .arg("/link")
            .arg(format!("/out:{}", partial_library_path.display()));
    } else {
        #[cfg(not(windows))]
        command.arg("-fPIC");

        command
            .arg("-shared")
            .arg("-fno-exceptions")
            .arg("-I")
            .arg(header_path)
            .arg("-o")
            .arg(&partial_library_path);

        if let Some(scanner_path) = scanner_path.as_ref() {
            if scanner_path.extension() == Some("c".as_ref()) {
                command.arg("-xc").arg("-std=c11").arg(scanner_path);
            } else {
                let mut cpp_command = Command::new(compiler.path());
                cpp_command.current_dir(src_path);
                cpp_command.envs(compiler.get_envs());
                cpp_command.args(compiler.args());
                let scanner_object =
                    library_path.with_file_name(format!("{}_scanner.o", grammar.grammar_id));

                #[cfg(not(windows))]
                cpp_command.arg("-fPIC");

                cpp_command
                    .arg("-fno-exceptions")
                    .arg("-I")
                    .arg(header_path)
                    .arg("-o")
                    .arg(&scanner_object)
                    .arg("-std=c++14")
                    .arg("-c")
                    .arg(scanner_path);
                run_compiler(&mut cpp_command)?;
                command.arg(&scanner_object);
                object_file = Some(scanner_object);
            }
        }
        command.arg("-xc").arg("-std=c11").arg(parser_path);
        if cfg!(all(
            unix,
            not(any(target_os = "macos", target_os = "illumos"))
        )) {
            command.arg("-Wl,-z,relro,-z,now");
        }
    }

    let result = run_compiler(&mut command).and_then(|()| {
        fs::rename(&partial_library_path, &library_path)
            .map_err(|error| BuildError::Failed(error.to_string()))
    });
    if let Some(object_file) = object_file {
        let _ = fs::remove_file(object_file);
    }
    if result.is_err() {
        let _ = fs::remove_file(&partial_library_path);
    }
    result?;

    Ok(BuildStatus::Built)
}

/// Runs the compiler `command`.
/// The C/C++ compiler the grammars are built with.
fn compiler() -> Result<cc::Tool, BuildError> {
    cc::Build::new()
        .cpp(true)
        .opt_level(3)
        .cargo_metadata(false)
        .host(BUILD_TARGET)
        .target(BUILD_TARGET)
        .try_get_compiler()
        .map_err(|error| BuildError::NoCompiler(error.to_string()))
}

/// Fail with [`BuildError::NoCompiler`] if the C/C++ compiler the grammars are built with cannot
/// be run.
pub fn check_compiler() -> Result<(), BuildError> {
    check_compiler_at(compiler()?.path())
}

/// Fail with [`BuildError::NoCompiler`] if the C/C++ compiler at `path` cannot be run. Its exit
/// status doesn't matter: not all compilers accept `--version`.
fn check_compiler_at(path: &Path) -> Result<(), BuildError> {
    match Command::new(path).arg("--version").output() {
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) =>
        {
            Err(BuildError::NoCompiler(error.to_string()))
        }
        _ => Ok(()),
    }
}

fn run_compiler(command: &mut Command) -> Result<(), BuildError> {
    let output = command.output().map_err(|error| match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied => {
            BuildError::NoCompiler(error.to_string())
        }
        _ => BuildError::Failed(format!("Failed to execute C/C++ compiler: {error}")),
    })?;
    if !output.status.success() {
        return Err(BuildError::Failed(format!(
            "Parser compilation failed.\nStdout: {}\nStderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(())
}

fn needs_recompile(
    lib_path: &Path,
    parser_c_path: &Path,
    scanner_path: Option<&PathBuf>,
) -> io::Result<bool> {
    if !lib_path.exists() {
        return Ok(true);
    }
    let lib_mtime = mtime(lib_path)?;
    if mtime(parser_c_path)? > lib_mtime {
        return Ok(true);
    }
    if let Some(scanner_path) = scanner_path
        && mtime(scanner_path)? > lib_mtime
    {
        return Ok(true);
    }
    Ok(false)
}

fn mtime(path: &Path) -> io::Result<SystemTime> {
    fs::metadata(path)?.modified()
}

/// Gives the contents of a file from a language's `runtime/queries/<lang>`
/// directory
pub fn load_runtime_file(
    runtime: &Runtime,
    language: &str,
    filename: &str,
) -> Result<String, io::Error> {
    let path = runtime.file(Path::new("queries").join(language).join(filename));
    fs::read_to_string(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::runtime_in;

    /// The configuration of the grammar `id`.
    fn grammar(id: &str) -> GrammarConfiguration {
        grammar_configs()
            .into_iter()
            .find(|grammar| grammar.grammar_id == id)
            .unwrap()
    }

    #[test]
    fn a_compiler_that_does_not_exist_cannot_be_run() {
        assert!(matches!(
            check_compiler_at(Path::new("/nonexistent/c++")),
            Err(BuildError::NoCompiler(_))
        ));
    }

    #[test]
    fn grammar_not_built_is_not_loaded() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = runtime_in(directory.path());
        assert!(!is_built(&runtime, "rust"));
        assert!(matches!(get_language(&runtime, "rust"), Ok(None)));
    }

    #[test]
    fn grammar_name_with_a_directory_is_invalid() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = runtime_in(directory.path());
        assert!(matches!(
            get_language(&runtime, "../rust"),
            Err(LoadError::InvalidName(name)) if name == "../rust"
        ));
    }

    #[test]
    fn grammar_without_parser_has_no_sources() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = runtime_in(directory.path());
        // A fetch that failed before the checkout leaves the directory without `parser.c`.
        fs::create_dir_all(sources_directory(&runtime, "rust").join(".git")).unwrap();
        assert!(matches!(
            build_grammar(&runtime, &grammar("rust")),
            Err(BuildError::NoSources(_))
        ));
    }
}
