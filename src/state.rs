//! The state file: `$XDG_STATE_HOME/reedi/state.toml` (`~/.local/state/reedi/state.toml` if
//! unset), where reedi remembers the answers to its warnings and the grammars that failed.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;

use crate::config;
use crate::config::APPLICATION_DIRECTORY;

/// A warning that can be silenced (with `n`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Warning {
    /// The grammars cannot be built without a C/C++ compiler.
    MissingCompiler,
    /// Grammars cannot be fetched or built.
    GrammarFailures,
}

/// What reedi remembers from one run to the next.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct State {
    /// The warnings never displayed again.
    #[serde(default)]
    pub silenced_warnings: Vec<Warning>,
    /// The grammars whose fetch or build failed, with the version of reedi that tried: they are
    /// not retried in the background by this version.
    #[serde(default)]
    pub failed_grammars: BTreeMap<String, String>,
}

/// The version of reedi, which a failed grammar is remembered with.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

impl State {
    /// Whether the background fetch and build of `grammar_id` failed with this version of reedi.
    pub fn has_failed(&self, grammar_id: &str) -> bool {
        self.failed_grammars
            .get(grammar_id)
            .is_some_and(|version| version == VERSION)
    }

    pub fn is_silenced(&self, warning: Warning) -> bool {
        self.silenced_warnings.contains(&warning)
    }
}

/// The path of the state file, if `$XDG_STATE_HOME` or the home directory can be located.
pub fn file_path() -> Option<PathBuf> {
    Some(
        config::base_directory("XDG_STATE_HOME", ".local/state")?
            .join(APPLICATION_DIRECTORY)
            .join("state.toml"),
    )
}

/// The state read from the state file. A missing or invalid file remembers nothing.
pub fn read() -> State {
    file_path()
        .and_then(|path| fs::read_to_string(path).ok())
        .and_then(|text| toml::from_str(&text).ok())
        .unwrap_or_default()
}

/// Writes `state` to the state file. A failure is ignored: the state is then forgotten.
pub fn write(state: &State) {
    let Some(path) = file_path() else {
        return;
    };
    let Ok(text) = toml::to_string(state) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(path, text);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grammar_failed_with_another_version_is_retried() {
        let state = State {
            failed_grammars: BTreeMap::from([
                ("rust".to_string(), VERSION.to_string()),
                ("python".to_string(), "0.0.1".to_string()),
            ]),
            ..State::default()
        };
        assert!(state.has_failed("rust"));
        assert!(!state.has_failed("python"));
        assert!(!state.has_failed("cpp"));
    }

    #[test]
    fn state_file_is_written_in_toml() {
        let state = State {
            silenced_warnings: vec![Warning::MissingCompiler],
            failed_grammars: BTreeMap::from([("rust".to_string(), "0.0.14".to_string())]),
        };
        let text = toml::to_string(&state).unwrap();
        assert_eq!(
            text,
            "silenced-warnings = [\"missing-compiler\"]\n\n[failed-grammars]\nrust = \"0.0.14\"\n"
        );
        assert_eq!(toml::from_str::<State>(&text).unwrap(), state);
    }

    #[test]
    fn missing_entries_of_the_state_file_remember_nothing() {
        assert_eq!(toml::from_str::<State>("").unwrap(), State::default());
    }
}
