use crate::parser::Limits;

/// Limits of the responses received by the proxy.
pub fn response_limits() -> Limits {
    Limits::default()
}
