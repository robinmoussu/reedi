use crate::parser::Limits;

/// Limits of the requests forwarded by the gateway.
/// The upstream servers check them again.
pub fn forwarded_limits() -> Limits {
    Limits::default()
}
