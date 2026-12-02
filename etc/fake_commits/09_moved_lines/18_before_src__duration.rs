use std::time::Duration;

/// Parses a duration written as a number followed by a unit (`ms`, `s` or `m`).
///
/// ```
/// use relay::duration::parse_duration;
/// use std::time::Duration;
///
/// assert_eq!(parse_duration("250ms"), Some(Duration::from_millis(250)));
/// assert_eq!(parse_duration("3s"), Some(Duration::from_secs(3)));
/// assert_eq!(parse_duration("2m"), Some(Duration::from_secs(120)));
/// assert_eq!(parse_duration("3h"), None);
/// assert_eq!(parse_duration("s"), None);
/// ```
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
