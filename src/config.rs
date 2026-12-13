//! The config file: `$XDG_CONFIG_HOME/reedi/config.toml` (`~/.config/reedi/config.toml` if
//! unset).

use std::env;
use std::fmt;
use std::fs;
use std::io;
use std::num::NonZeroUsize;
use std::path::Path;
use std::path::PathBuf;

use serde::Deserialize;
use serde::Deserializer;
use serde::de::DeserializeSeed;
use serde::de::IgnoredAny;
use serde::de::MapAccess;
use serde::de::Visitor;
use toml::Spanned;

use crate::search;

/// The colorscheme set in the config file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Colorscheme {
    Light,
    Dark,
    Monochrome,
}

/// The helix theme of the syntax colors set in the config file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum SyntaxTheme {
    /// Whatever the background of the terminal.
    Single(String),
    /// One for each background of the terminal.
    Pair { dark: String, light: String },
}

/// The settings of the config file. Unset settings are `None`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Config {
    pub colorscheme: Option<Colorscheme>,
    pub syntax_theme: Option<SyntaxTheme>,
    /// Whether the missing grammars are fetched and built in the background.
    pub build_grammars: Option<bool>,
    /// Number of unchanged lines `+` on a hunk displays, and `-` hides at least.
    pub expand_context: Option<NonZeroUsize>,
    /// Whether the matches are searched while the pattern is typed.
    pub incremental_search: Option<bool>,
    pub search_case: Option<search::Case>,
    pub search_pattern: Option<search::Syntax>,
    pub search_result_direction: Option<search::ResultDirection>,
}

/// A setting of the config file that reedi does not know, with its value.
#[derive(Debug, Clone, PartialEq)]
pub struct UnknownSetting {
    pub key: String,
    pub value: toml::Value,
    /// The line of the key in the file, starting at 1.
    pub line_number: usize,
}

impl fmt::Display for UnknownSetting {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "`{} = {}`", self.key, self.value)
    }
}

/// The content of a config file.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ConfigFile {
    pub config: Config,
    /// In the order of the file.
    pub unknown_settings: Vec<UnknownSetting>,
}

/// The content of a config file, as deserialized.
#[derive(Deserialize)]
struct RawConfigFile {
    #[serde(flatten)]
    config: Config,
    /// The settings not deserialized in `config`.
    #[serde(flatten)]
    unknown_settings: toml::Table,
}

/// The deserializer of the line of each key of `keys`, the keys not used by [`Config`] in the
/// config file whose text is `text`.
///
/// It is needed because the position of the keys is lost by `#[serde(flatten)]`.
struct UnknownSettings<'a> {
    keys: toml::Table,
    text: &'a str,
}

impl<'de> DeserializeSeed<'de> for UnknownSettings<'_> {
    type Value = Vec<UnknownSetting>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for UnknownSettings<'_> {
    type Value = Vec<UnknownSetting>;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a table of settings")
    }

    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut unknown_settings = Vec::new();
        while let Some(key) = map.next_key::<Spanned<String>>()? {
            map.next_value::<IgnoredAny>()?;
            if let Some(value) = self.keys.remove(key.get_ref()) {
                unknown_settings.push(UnknownSetting {
                    // The span of the key is in bytes.
                    line_number: self.text[..key.span().start].matches('\n').count() + 1,
                    key: key.into_inner(),
                    value,
                });
            }
        }
        Ok(unknown_settings)
    }
}

/// Why a config file cannot be used.
#[derive(Debug)]
pub enum Problem {
    Unreadable(io::Error),
    /// The file is not valid TOML, or a setting has an invalid value.
    Invalid(String),
}

/// Why the config file at `path` cannot be used.
#[derive(Debug)]
pub struct ConfigError {
    pub path: PathBuf,
    pub problem: Problem,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let path = self.path.display();
        match &self.problem {
            Problem::Unreadable(error) => write!(f, "cannot read the config file {path}: {error}"),
            Problem::Invalid(reason) => write!(f, "invalid config file {path}: {reason}"),
        }
    }
}

impl std::error::Error for ConfigError {}

/// The name of the directory of reedi in the XDG base directories.
pub const APPLICATION_DIRECTORY: &str = "reedi";

/// The XDG base directory set by the environment variable `variable`, or if it is unset,
/// `fallback` relative to the home directory, if it can be located.
///
/// Like the XDG base directory specification, an empty variable is unset.
pub fn base_directory(variable: &str, fallback: &str) -> Option<PathBuf> {
    match env::var_os(variable) {
        Some(directory) if !directory.is_empty() => Some(PathBuf::from(directory)),
        _ => Some(env::home_dir()?.join(fallback)),
    }
}

/// The directory of the configuration files, `$XDG_CONFIG_HOME`, if it can be located.
pub fn config_home() -> Option<PathBuf> {
    base_directory("XDG_CONFIG_HOME", ".config")
}

/// The path of the config file, from `$XDG_CONFIG_HOME` and the home directory, if it can be
/// located.
pub fn file_path() -> Option<PathBuf> {
    Some(
        config_home()?
            .join(APPLICATION_DIRECTORY)
            .join("config.toml"),
    )
}

/// The content of a config file whose text is `text`, or why it is invalid.
pub fn parse(text: &str) -> Result<ConfigFile, String> {
    let to_string = |error: toml::de::Error| error.to_string();
    let raw: RawConfigFile = toml::from_str(text).map_err(to_string)?;
    let unknown_settings = if raw.unknown_settings.is_empty() {
        Vec::new()
    } else {
        // The text is deserialized again like `toml::from_str()` does, since it cannot be given the
        // keys to look for.
        UnknownSettings { keys: raw.unknown_settings, text }
            .deserialize(toml::Deserializer::parse(text).map_err(to_string)?)
            .map_err(to_string)?
    };
    Ok(ConfigFile { config: raw.config, unknown_settings })
}

/// The content of the config file at `path`. A missing file has no settings set.
pub fn read(path: &Path) -> Result<ConfigFile, ConfigError> {
    let error = |problem| ConfigError { path: path.to_path_buf(), problem };
    match fs::read_to_string(path) {
        Ok(text) => parse(&text).map_err(|reason| error(Problem::Invalid(reason))),
        Err(io_error) if io_error.kind() == io::ErrorKind::NotFound => Ok(ConfigFile::default()),
        Err(io_error) => Err(error(Problem::Unreadable(io_error))),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::process;

    use super::*;

    #[test]
    fn colorscheme_is_read() {
        let colorscheme = |text| parse(text).unwrap().config.colorscheme;
        assert_eq!(
            colorscheme("colorscheme = \"light\""),
            Some(Colorscheme::Light)
        );
        assert_eq!(
            colorscheme("colorscheme = \"dark\""),
            Some(Colorscheme::Dark)
        );
        assert_eq!(
            colorscheme("colorscheme = \"monochrome\""),
            Some(Colorscheme::Monochrome)
        );
    }

    #[test]
    fn colorscheme_is_unset_if_absent() {
        assert_eq!(parse(""), Ok(ConfigFile::default()));
    }

    #[test]
    fn invalid_colorscheme_is_an_error() {
        assert!(parse("colorscheme = \"blue\"").is_err());
        assert!(parse("colorscheme = 1").is_err());
    }

    #[test]
    fn syntax_theme_is_a_name_or_a_pair() {
        let syntax_theme = |text| parse(text).unwrap().config.syntax_theme;
        assert_eq!(
            syntax_theme("syntax-theme = \"nord\""),
            Some(SyntaxTheme::Single("nord".to_string()))
        );
        assert_eq!(
            syntax_theme("syntax-theme = { dark = \"nord\", light = \"github_light\" }"),
            Some(SyntaxTheme::Pair {
                dark: "nord".to_string(),
                light: "github_light".to_string()
            })
        );
    }

    #[test]
    fn invalid_syntax_theme_is_an_error() {
        assert!(parse("syntax-theme = 1").is_err());
        assert!(parse("syntax-theme = { dark = \"nord\" }").is_err());
        assert!(parse("syntax-theme = { dark = \"a\", light = \"b\", other = \"c\" }").is_err());
    }

    #[test]
    fn build_grammars_is_read() {
        let build_grammars = |text| parse(text).unwrap().config.build_grammars;
        assert_eq!(build_grammars("build-grammars = false"), Some(false));
        assert_eq!(build_grammars(""), None);
        assert!(parse("build-grammars = \"no\"").is_err());
    }

    #[test]
    fn expand_context_is_a_positive_integer() {
        let expand_context = |text| parse(text).unwrap().config.expand_context;
        assert_eq!(expand_context("expand-context = 20"), NonZeroUsize::new(20));
        assert_eq!(expand_context(""), None);
        assert!(parse("expand-context = 0").is_err());
        assert!(parse("expand-context = -1").is_err());
        assert!(parse("expand-context = \"10\"").is_err());
    }

    #[test]
    fn invalid_toml_is_an_error() {
        assert!(parse("colorscheme =").is_err());
    }

    #[test]
    fn unknown_settings_are_reported() {
        let file = parse("scrolloff = 3\ncolorscheme = \"dark\"\n[keys]\nquit = \"q\"\n").unwrap();
        assert_eq!(file.config.colorscheme, Some(Colorscheme::Dark));
        let keys: Vec<_> = file
            .unknown_settings
            .iter()
            .map(|unknown_setting| (unknown_setting.line_number, unknown_setting.to_string()))
            .collect();
        assert_eq!(
            keys,
            [
                (1, "`scrolloff = 3`".to_string()),
                (3, "`keys = { quit = \"q\" }`".to_string())
            ]
        );
    }

    /// A path in the temporary directory, unique to this process and to `name`.
    fn temporary_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("reedi-{}-{name}", process::id()))
    }

    #[test]
    fn missing_file_has_no_settings_set() {
        assert_eq!(
            read(&temporary_path("missing")).unwrap(),
            ConfigFile::default()
        );
    }

    #[test]
    fn file_is_read() {
        let path = temporary_path("config.toml");
        fs::write(&path, "colorscheme = \"light\"\n").unwrap();
        let file = read(&path);
        fs::remove_file(&path).unwrap();
        assert_eq!(file.unwrap().config.colorscheme, Some(Colorscheme::Light));
    }

    #[test]
    fn unreadable_file_is_an_error_naming_the_file() {
        // A directory cannot be read as a file.
        let path = std::env::temp_dir();
        let error = read(&path).unwrap_err();
        assert_eq!(error.path, path);
        assert!(error.to_string().contains(&path.display().to_string()));
    }

    #[test]
    fn invalid_file_is_an_error_naming_the_file() {
        let path = temporary_path("invalid.toml");
        fs::write(&path, "colorscheme = \"blue\"\n").unwrap();
        let error = read(&path);
        fs::remove_file(&path).unwrap();
        let error = error.unwrap_err();
        assert_eq!(error.path, path);
        assert!(error.to_string().contains(&path.display().to_string()));
    }
}
