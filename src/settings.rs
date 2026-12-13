//! The settings of `reedi`, read once at startup.

use crate::date::DateDisplay;
use crate::search::SearchSettings;
use crate::syntax::SyntaxSettings;
use crate::theme::Theme;

/// Number of columns between two tab stops.
pub const TAB_WIDTH: usize = 4;

/// Number of unchanged lines displayed before and after the modified lines of a hunk, until `+`
/// or `-` changes it.
pub const DEFAULT_HUNK_CONTEXT: usize = 3;

/// Number of unchanged lines `+` on a hunk displays, and `-` hides at least, if `expand-context`
/// is unset.
pub const DEFAULT_EXPAND_CONTEXT: usize = 10;

/// Maximum distance (between 0 and 1, see [`reediif::pairing::pairs()`]) between a removed and an
/// added line for them to be displayed side by side.
pub const MAX_PAIRING_DISTANCE: f64 = 0.6;

/// Maximum distance between a removed and an added line that are not identical for them to be
/// matched as moved (see [`reediif::moves::moves()`]): smaller than [`MAX_PAIRING_DISTANCE`], since
/// lines far apart, sharing only a few words and their punctuation (like a link to a heading of a
/// table of contents and the heading), are rarely the same line.
pub const MAX_MOVE_DISTANCE: f64 = 0.4;

/// Minimal number of rows kept between the cursor and the top/bottom of the screen.
pub const SCROLLOFF: usize = 5;

/// All the settings, given to [`crate::run()`]. Each function only receives the settings it uses.
#[derive(Debug)]
pub struct Settings {
    pub theme: Theme,
    /// What the syntax colors are computed with, `None` without syntax colors.
    pub syntax: Option<SyntaxSettings>,
    pub dates: DateDisplay,
    /// Number of unchanged lines `+` on a hunk displays, and `-` hides at least.
    pub expand_context: usize,
    pub search: SearchSettings,
}
