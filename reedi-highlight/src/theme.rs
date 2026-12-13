// Derived from helix helix-view/src/theme.rs (commit ffcec2ede), by the helix contributors,
// MPL-2.0.

//! The themes: the foreground color of each highlight.

use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::LazyLock;

use toml::Value;
use toml::map::Map;
use tree_house::highlighter::Highlight;

use crate::runtime::merge_toml_values;

static DEFAULT_THEME_DATA: LazyLock<Value> = LazyLock::new(|| {
    toml::from_str(include_str!("../theme.toml")).expect("Failed to parse base default theme")
});

static BASE16_DEFAULT_THEME_DATA: LazyLock<Value> = LazyLock::new(|| {
    toml::from_str(include_str!("../base16_theme.toml"))
        .expect("Failed to parse base 16 default theme")
});

const DEFAULT_THEME_NAME: &str = "default";
const BASE16_DEFAULT_THEME_NAME: &str = "base16_default";

/// The key whose background is the background of the theme.
const BACKGROUND_KEY: &str = "ui.background";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Color {
    Reset,
    Black,
    Red,
    Green,
    Yellow,
    Blue,
    Magenta,
    Cyan,
    Gray,
    LightRed,
    LightGreen,
    LightYellow,
    LightBlue,
    LightMagenta,
    LightCyan,
    LightGray,
    White,
    Rgb(u8, u8, u8),
    Indexed(u8),
}

impl Color {
    /// Parses `#rrggbb` or `#rgb`.
    fn from_hex(text: &str) -> Option<Self> {
        let digits = text.strip_prefix('#')?;
        if !digits.is_ascii() {
            return None;
        }
        let component = |digits: &str| u8::from_str_radix(digits, 16).ok();
        match digits.len() {
            6 => Some(Self::Rgb(
                component(&digits[0..2])?,
                component(&digits[2..4])?,
                component(&digits[4..6])?,
            )),
            3 => {
                let nibble = |index: usize| Some(component(&digits[index..=index])? * 0x11);
                Some(Self::Rgb(nibble(0)?, nibble(1)?, nibble(2)?))
            }
            _ => None,
        }
    }
}

/// A theme cannot be loaded.
#[derive(Debug)]
pub enum ThemeError {
    /// No theme directory has a theme of this name.
    NotFound(String),
    /// The theme inherits from itself.
    Cycle(String),
    /// The file of the theme cannot be read or parsed.
    Invalid(String),
}

impl fmt::Display for ThemeError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            ThemeError::NotFound(name) => write!(f, "no theme named {name}"),
            ThemeError::Cycle(name) => write!(f, "cycle found in inheriting: {name}"),
            ThemeError::Invalid(error) => write!(f, "{error}"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Loader {
    /// Theme directories to search from highest to lowest priority
    theme_dirs: Vec<PathBuf>,
}

impl Loader {
    /// Creates a new loader that can load themes from multiple directories.
    ///
    /// The provided directories should be ordered from highest to lowest priority.
    /// The directories will have their "themes" subdirectory searched.
    pub fn new(dirs: &[PathBuf]) -> Self {
        Self {
            theme_dirs: dirs.iter().map(|p| p.join("themes")).collect(),
        }
    }

    /// Loads a theme searching directories in priority order.
    pub fn load(&self, name: &str) -> Result<Theme, ThemeError> {
        let theme = match name {
            DEFAULT_THEME_NAME => DEFAULT_THEME_DATA.clone(),
            BASE16_DEFAULT_THEME_NAME => BASE16_DEFAULT_THEME_DATA.clone(),
            _ => self.load_theme(name, &mut HashSet::new())?,
        };
        Ok(Theme::from_toml(theme))
    }

    /// Recursively load a theme, merging with any inherited parent themes.
    ///
    /// The paths that have been visited in the inheritance hierarchy are tracked
    /// to detect and avoid cycling.
    ///
    /// It is possible for one file to inherit from another file with the same name
    /// so long as the second file is in a themes directory with lower priority.
    /// However, it is not recommended that users do this as it will make tracing
    /// errors more difficult.
    fn load_theme(
        &self,
        name: &str,
        visited_paths: &mut HashSet<PathBuf>,
    ) -> Result<Value, ThemeError> {
        let path = self.path(name, visited_paths)?;

        let theme_toml = Self::load_toml(&path)?;

        let inherits = theme_toml.get("inherits");

        let theme_toml = if let Some(parent_theme_name) = inherits {
            let parent_theme_name = parent_theme_name.as_str().ok_or_else(|| {
                ThemeError::Invalid(format!(
                    "Expected 'inherits' to be a string: {}",
                    parent_theme_name
                ))
            })?;

            let parent_theme_toml = match parent_theme_name {
                // load default themes's toml from const.
                DEFAULT_THEME_NAME => DEFAULT_THEME_DATA.clone(),
                BASE16_DEFAULT_THEME_NAME => BASE16_DEFAULT_THEME_DATA.clone(),
                _ => self.load_theme(parent_theme_name, visited_paths)?,
            };

            Self::merge_themes(parent_theme_toml, theme_toml)
        } else {
            theme_toml
        };

        Ok(theme_toml)
    }

    // merge one theme into the parent theme
    fn merge_themes(parent_theme_toml: Value, theme_toml: Value) -> Value {
        let parent_palette = parent_theme_toml.get("palette");
        let palette = theme_toml.get("palette");

        // handle the table separately since it needs a `merge_depth` of 2
        // this would conflict with the rest of the theme merge strategy
        let palette_values = match (parent_palette, palette) {
            (Some(parent_palette), Some(palette)) => {
                merge_toml_values(parent_palette.clone(), palette.clone(), 2)
            }
            (Some(parent_palette), None) => parent_palette.clone(),
            (None, Some(palette)) => palette.clone(),
            (None, None) => Map::new().into(),
        };

        // add the palette correctly as nested table
        let mut palette = Map::new();
        palette.insert(String::from("palette"), palette_values);

        // merge the theme into the parent theme
        let theme = merge_toml_values(parent_theme_toml, theme_toml, 1);
        // merge the before specially handled palette into the theme
        merge_toml_values(theme, palette.into(), 1)
    }

    // Loads the theme data as `toml::Value`
    fn load_toml(path: &Path) -> Result<Value, ThemeError> {
        let data = std::fs::read_to_string(path)
            .map_err(|error| ThemeError::Invalid(format!("{}: {error}", path.display())))?;
        toml::from_str(&data)
            .map_err(|error| ThemeError::Invalid(format!("{}: {error}", path.display())))
    }

    /// Returns the path to the theme with the given name
    ///
    /// Ignores paths already visited and follows directory priority order.
    fn path(
        &self,
        name: &str,
        visited_paths: &mut HashSet<PathBuf>,
    ) -> Result<PathBuf, ThemeError> {
        let filename = format!("{}.toml", name);

        let mut cycle_found = false; // track if there was a path, but it was in a cycle
        self.theme_dirs
            .iter()
            .find_map(|dir| {
                let path = dir.join(&filename);
                if !path.exists() {
                    None
                } else if visited_paths.contains(&path) {
                    // Avoiding cycle, continuing to look in lower priority directories
                    cycle_found = true;
                    None
                } else {
                    visited_paths.insert(path.clone());
                    Some(path)
                }
            })
            .ok_or_else(|| {
                if cycle_found {
                    ThemeError::Cycle(name.to_string())
                } else {
                    ThemeError::NotFound(name.to_string())
                }
            })
    }
}

#[derive(Clone, Debug, Default)]
pub struct Theme {
    // tree-sitter highlight styles are stored in a Vec to optimize lookups
    scopes: Vec<String>,
    /// The foreground color of each scope, `None` if it has none or it cannot be parsed.
    foregrounds: Vec<Option<Color>>,
    /// The background color of each scope, like [`Self::foregrounds`].
    backgrounds: Vec<Option<Color>>,
    /// The background color of the theme.
    background: Option<Color>,
}

impl Theme {
    /// The foreground color of `highlight`.
    #[inline]
    pub fn foreground(&self, highlight: Highlight) -> Option<Color> {
        self.foregrounds[highlight.idx()]
    }

    /// The background color of the theme, if it has one.
    pub fn background(&self) -> Option<Color> {
        self.background
    }

    #[inline]
    pub fn scopes(&self) -> &[String] {
        &self.scopes
    }

    /// The foreground color of the scope `scope` (like `keyword`), if it has one.
    pub fn scope_foreground(&self, scope: &str) -> Option<Color> {
        let index = self.scopes.iter().position(|name| name == scope)?;
        self.foregrounds[index]
    }

    /// The background color of the scope `scope` (like `ui.selection`), if it has one.
    pub fn scope_background(&self, scope: &str) -> Option<Color> {
        let index = self.scopes.iter().position(|name| name == scope)?;
        self.backgrounds[index]
    }

    fn from_toml(value: Value) -> Self {
        let Value::Table(mut values) = value else {
            return Self::default();
        };
        // An invalid palette is ignored.
        let palette = values
            .remove("palette")
            .and_then(|value| ThemePalette::try_from(value).ok())
            .unwrap_or_default();
        values.remove("inherits");
        let background = values
            .get(BACKGROUND_KEY)
            .and_then(|value| palette.parse_color_attribute(value, "bg"));
        let (scopes, colors): (Vec<_>, Vec<_>) = values
            .into_iter()
            .map(|(name, value)| {
                let foreground = palette.parse_foreground(&value);
                let background = palette.parse_color_attribute(&value, "bg");
                (name, (foreground, background))
            })
            .unzip();
        let (foregrounds, backgrounds) = colors.into_iter().unzip();
        Self {
            scopes,
            foregrounds,
            backgrounds,
            background,
        }
    }
}

struct ThemePalette {
    palette: HashMap<String, Color>,
}

impl Default for ThemePalette {
    fn default() -> Self {
        Self {
            palette: HashMap::from(
                [
                    ("default", Color::Reset),
                    ("black", Color::Black),
                    ("red", Color::Red),
                    ("green", Color::Green),
                    ("yellow", Color::Yellow),
                    ("blue", Color::Blue),
                    ("magenta", Color::Magenta),
                    ("cyan", Color::Cyan),
                    ("gray", Color::Gray),
                    ("light-red", Color::LightRed),
                    ("light-green", Color::LightGreen),
                    ("light-yellow", Color::LightYellow),
                    ("light-blue", Color::LightBlue),
                    ("light-magenta", Color::LightMagenta),
                    ("light-cyan", Color::LightCyan),
                    ("light-gray", Color::LightGray),
                    ("white", Color::White),
                ]
                .map(|(name, color)| (name.to_string(), color)),
            ),
        }
    }
}

impl ThemePalette {
    pub fn new(palette: HashMap<String, Color>) -> Self {
        let ThemePalette { palette: mut default } = ThemePalette::default();

        default.extend(palette);
        Self { palette: default }
    }

    pub fn string_to_rgb(s: &str) -> Option<Color> {
        if s.starts_with('#') {
            Color::from_hex(s)
        } else {
            s.parse::<u8>().ok().map(Color::Indexed)
        }
    }

    pub fn parse_color(&self, value: &Value) -> Option<Color> {
        let value = value.as_str()?;
        self.palette
            .get(value)
            .copied()
            .or_else(|| Self::string_to_rgb(value))
    }

    /// The foreground color of a style: `fg` of a table, or the color a string names.
    fn parse_foreground(&self, value: &Value) -> Option<Color> {
        match value {
            Value::Table(_) => self.parse_color_attribute(value, "fg"),
            _ => self.parse_color(value),
        }
    }

    /// The color of `attribute` (`fg`, `bg`) in a style table.
    fn parse_color_attribute(&self, value: &Value, attribute: &str) -> Option<Color> {
        self.parse_color(value.as_table()?.get(attribute)?)
    }
}

impl TryFrom<Value> for ThemePalette {
    type Error = String;

    fn try_from(value: Value) -> Result<Self, Self::Error> {
        let map = match value {
            Value::Table(entries) => entries,
            _ => return Ok(Self::default()),
        };

        let mut palette = HashMap::with_capacity(map.len());
        for (name, value) in map {
            let color = value
                .as_str()
                .and_then(Self::string_to_rgb)
                .ok_or(format!("Unrecognized value: {}", value))?;
            palette.insert(name, color);
        }

        Ok(Self::new(palette))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tree_house::highlighter::Highlight;

    use super::*;

    const THEME: &str = "test";
    const PARENT: &str = "parent";
    const KEYWORD: &str = "keyword";
    const COMMENT: &str = "comment";
    /// A theme whose keywords are blue and comments gray.
    const BLUE_KEYWORDS_GRAY_COMMENTS: &str = "keyword = \"blue\"\ncomment = \"gray\"";

    /// The foreground color of `scope` in `theme`, if it has one.
    fn foreground(theme: &Theme, scope: &str) -> Option<Color> {
        let index = theme.scopes().iter().position(|name| name == scope)?;
        theme.foreground(Highlight::new(index as u32))
    }

    /// Write the theme `name`, made of `toml`, in the themes of `directory`.
    fn write_theme(directory: &Path, name: &str, toml: &str) {
        let themes = directory.join("themes");
        fs::create_dir_all(&themes).unwrap();
        fs::write(themes.join(format!("{name}.toml")), toml).unwrap();
    }

    #[test]
    fn themes_of_a_directory_replace_those_of_the_next_ones() {
        let directory = tempfile::tempdir().unwrap();
        let [user, data] = ["user", "data"].map(|name| directory.path().join(name));
        write_theme(&user, THEME, "keyword = \"red\"");
        write_theme(&data, THEME, BLUE_KEYWORDS_GRAY_COMMENTS);
        let theme = Loader::new(&[user, data]).load(THEME).unwrap();
        assert_eq!(foreground(&theme, KEYWORD), Some(Color::Red));
        // The whole file is replaced.
        assert_eq!(foreground(&theme, COMMENT), None);
    }

    #[test]
    fn inherited_theme_is_merged_below_the_inheriting_one() {
        let directory = tempfile::tempdir().unwrap();
        write_theme(directory.path(), PARENT, BLUE_KEYWORDS_GRAY_COMMENTS);
        write_theme(
            directory.path(),
            THEME,
            &format!("inherits = \"{PARENT}\"\nkeyword = \"red\""),
        );
        let theme = Loader::new(&[directory.path().to_path_buf()])
            .load(THEME)
            .unwrap();
        assert_eq!(foreground(&theme, KEYWORD), Some(Color::Red));
        assert_eq!(foreground(&theme, COMMENT), Some(Color::Gray));
    }

    #[test]
    fn theme_inheriting_from_itself_fails() {
        let directory = tempfile::tempdir().unwrap();
        write_theme(directory.path(), THEME, &format!("inherits = \"{THEME}\""));
        let result = Loader::new(&[directory.path().to_path_buf()]).load(THEME);
        assert!(matches!(result, Err(ThemeError::Cycle(name)) if name == THEME));
    }

    #[test]
    fn unknown_theme_is_not_found() {
        let directory = tempfile::tempdir().unwrap();
        let result = Loader::new(&[directory.path().to_path_buf()]).load(THEME);
        assert!(matches!(result, Err(ThemeError::NotFound(name)) if name == THEME));
    }

    #[test]
    fn background_is_the_one_of_the_ui() {
        let directory = tempfile::tempdir().unwrap();
        write_theme(
            directory.path(),
            THEME,
            "\"ui.background\" = { bg = \"#102030\" }",
        );
        let theme = Loader::new(&[directory.path().to_path_buf()])
            .load(THEME)
            .unwrap();
        assert_eq!(theme.background(), Some(Color::Rgb(0x10, 0x20, 0x30)));
    }
}
