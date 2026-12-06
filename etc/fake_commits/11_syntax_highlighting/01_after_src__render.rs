use std::fmt::Write;

/// `token`, painted with the 256-color palette entry `color`.
pub fn paint(token: &str, color: u8) -> String {
    let mut painted = String::new();
    write!(painted, "\x1b[38;5;{color}m{token}\x1b[39m").unwrap();
    painted
}

/// Whether `name` is a keyword of the language.
pub fn is_keyword(name: &str) -> bool {
    matches!(name, "fn" | "let" | "match" | "if" | "else")
}
