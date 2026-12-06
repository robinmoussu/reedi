// Derived from helix helix-loader/src/lib.rs (commit ffcec2ede), by the helix contributors,
// MPL-2.0.

//! The runtime directories: the grammars, queries and themes.

use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use include_dir::Dir;
use include_dir::include_dir;

/// The built-in queries and themes.
static BUILT_IN_FILES: Dir = include_dir!("$CARGO_MANIFEST_DIR/runtime");

/// The file of the data directory that names the version of the built-in files written there.
const VERSION_FILE: &str = "version";

const QUERIES_DIRECTORY: &str = "queries";
const THEMES_DIRECTORY: &str = "themes";

/// The directories the grammars, queries and themes are read from.
#[derive(Debug, Clone)]
pub struct Runtime {
    /// The directory the grammars are fetched and built in, and the built-in queries and themes
    /// written to.
    pub data_directory: PathBuf,
    /// The user's directory, whose files replace those of `data_directory` with the same relative
    /// path.
    pub user_directory: PathBuf,
}

impl Runtime {
    /// The path of `relative_path` in the user directory if it exists there, otherwise in the
    /// data directory.
    pub fn file(&self, relative_path: impl AsRef<Path>) -> PathBuf {
        let relative_path = relative_path.as_ref();
        let user_path = self.user_directory.join(relative_path);
        if user_path.exists() {
            user_path
        } else {
            self.data_directory.join(relative_path)
        }
    }

    /// Writes the built-in queries and themes to the data directory, replacing those written by
    /// another version, unless this version already wrote them.
    pub fn write_built_in_files(&self) -> io::Result<()> {
        let version_path = self.data_directory.join(VERSION_FILE);
        let version = env!("CARGO_PKG_VERSION");
        if fs::read_to_string(&version_path).is_ok_and(|written| written == version) {
            return Ok(());
        }
        for directory in [QUERIES_DIRECTORY, THEMES_DIRECTORY] {
            match fs::remove_dir_all(self.data_directory.join(directory)) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        fs::create_dir_all(&self.data_directory)?;
        BUILT_IN_FILES.extract(&self.data_directory)?;
        fs::write(version_path, version)
    }
}

/// Merges `right` into `left`: the tables and the arrays of tables with a `name` are merged down
/// to `merge_depth` levels, below which the values of `right` replace those of `left`.
pub(crate) fn merge_toml_values(
    left: toml::Value,
    right: toml::Value,
    merge_depth: usize,
) -> toml::Value {
    use toml::Value;

    fn get_name(v: &Value) -> Option<&str> {
        v.get("name").and_then(Value::as_str)
    }

    match (left, right) {
        (Value::Array(mut left_items), Value::Array(right_items)) => {
            if merge_depth > 0 {
                left_items.reserve(right_items.len());
                for rvalue in right_items {
                    let lvalue = get_name(&rvalue)
                        .and_then(|rname| {
                            left_items.iter().position(|v| get_name(v) == Some(rname))
                        })
                        .map(|lpos| left_items.remove(lpos));
                    let mvalue = match lvalue {
                        Some(lvalue) => merge_toml_values(lvalue, rvalue, merge_depth - 1),
                        None => rvalue,
                    };
                    left_items.push(mvalue);
                }
                Value::Array(left_items)
            } else {
                Value::Array(right_items)
            }
        }
        (Value::Table(mut left_map), Value::Table(right_map)) => {
            if merge_depth > 0 {
                for (rname, rvalue) in right_map {
                    match left_map.remove(&rname) {
                        Some(lvalue) => {
                            let merged_value = merge_toml_values(lvalue, rvalue, merge_depth - 1);
                            left_map.insert(rname, merged_value);
                        }
                        None => {
                            left_map.insert(rname, rvalue);
                        }
                    }
                }
                Value::Table(left_map)
            } else {
                Value::Table(right_map)
            }
        }
        // Catch everything else we didn't handle, and use the right value
        (_, value) => value,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::runtime_in;

    /// A built-in query, which any version writes.
    const RUST_HIGHLIGHTS: &str = "queries/rust/highlights.scm";

    #[test]
    fn built_in_files_are_written_to_the_data_directory() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = runtime_in(directory.path());
        runtime.write_built_in_files().unwrap();
        assert!(runtime.data_directory.join(RUST_HIGHLIGHTS).exists());
        assert!(runtime.data_directory.join("themes/monokai.toml").exists());
    }

    #[test]
    fn built_in_files_of_another_version_are_replaced() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = runtime_in(directory.path());
        let stale_query = runtime
            .data_directory
            .join("queries/removed/highlights.scm");
        fs::create_dir_all(stale_query.parent().unwrap()).unwrap();
        fs::write(&stale_query, "").unwrap();
        fs::write(runtime.data_directory.join(VERSION_FILE), "0.0.0").unwrap();
        runtime.write_built_in_files().unwrap();
        assert!(!stale_query.exists());
        assert!(runtime.data_directory.join(RUST_HIGHLIGHTS).exists());
    }

    #[test]
    fn user_files_replace_those_of_the_data_directory() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = runtime_in(directory.path());
        runtime.write_built_in_files().unwrap();
        assert_eq!(
            runtime.file(RUST_HIGHLIGHTS),
            runtime.data_directory.join(RUST_HIGHLIGHTS)
        );
        let user_query = runtime.user_directory.join(RUST_HIGHLIGHTS);
        fs::create_dir_all(user_query.parent().unwrap()).unwrap();
        fs::write(&user_query, "").unwrap();
        assert_eq!(runtime.file(RUST_HIGHLIGHTS), user_query);
    }
}
