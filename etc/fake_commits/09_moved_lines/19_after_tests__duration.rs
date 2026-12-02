use relay::duration::parse_duration;
use std::time::Duration;

#[test]
fn parses_each_unit() {
    assert_eq!(parse_duration("250ms"), Some(Duration::from_millis(250)));
    assert_eq!(parse_duration("3s"), Some(Duration::from_secs(3)));
    assert_eq!(parse_duration("2m"), Some(Duration::from_secs(120)));
}

#[test]
fn rejects_unknown_or_missing_parts() {
    assert_eq!(parse_duration("3h"), None, "unknown unit");
    assert_eq!(parse_duration("s"), None, "missing value");
}
