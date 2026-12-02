use crate::parser::Limits;

const MAXIMUM_HEADER_COUNT: usize = 100;
const MAXIMUM_HEADER_LENGTH: usize = 8192;
const MAXIMUM_LINE_LENGTH: usize = 16384;

/// Limits of the responses received by the proxy.
pub fn response_limits() -> Limits {
    Limits {
        header_count: MAXIMUM_HEADER_COUNT,
        header_length: MAXIMUM_HEADER_LENGTH,
        line_length: MAXIMUM_LINE_LENGTH,
    }
}
