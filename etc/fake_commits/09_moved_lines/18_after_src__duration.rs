use std::time::Duration;

/// Parses a duration written as a number followed by a unit (`ms`, `s` or `m`).
pub fn parse_duration(text: &str) -> Option<Duration> {
    let unit_start = text.find(|c: char| !c.is_ascii_digit())?;
    let value: u64 = text[..unit_start].parse().ok()?;
    match &text[unit_start..] {
        "ms" => Some(Duration::from_millis(value)),
        "s" => Some(Duration::from_secs(value)),
        "m" => Some(Duration::from_secs(value * 60)),
        _ => None,
    }
}
