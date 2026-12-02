use crate::parser::Limits;

const MAXIMUM_HEADER_COUNT: usize = 100;
const MAXIMUM_HEADER_LENGTH: usize = 8192;
const MAXIMUM_LINE_LENGTH: usize = 8192;

/// Limits of the requests forwarded by the gateway.
/// The upstream servers check them again.
pub fn forwarded_limits() -> Limits {
    Limits {
        header_count: MAXIMUM_HEADER_COUNT,
        header_length: MAXIMUM_HEADER_LENGTH,
        line_length: MAXIMUM_LINE_LENGTH,
    }
}
