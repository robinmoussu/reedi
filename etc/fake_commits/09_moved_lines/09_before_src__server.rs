use crate::parser::Limits;

/// Limits of the requests received by the server.
pub fn request_limits() -> Limits {
    Limits::default()
}
