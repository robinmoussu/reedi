/// Limits of a parsed message, to reject the oversized ones.
pub struct Limits {
    pub header_count: usize,
    pub header_length: usize,
    pub line_length: usize,
}

const MAXIMUM_HEADER_COUNT: usize = 100;
const MAXIMUM_HEADER_LENGTH: usize = 8 * 1024;
const MAXIMUM_LINE_LENGTH: usize = 8192;

impl Default for Limits {
    fn default() -> Self {
        Self {
            header_count: MAXIMUM_HEADER_COUNT,
            header_length: MAXIMUM_HEADER_LENGTH,
            line_length: MAXIMUM_LINE_LENGTH,
        }
    }
}
