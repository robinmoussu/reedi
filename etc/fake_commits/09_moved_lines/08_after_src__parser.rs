/// Limits of a parsed message, to reject the oversized ones.
pub struct Limits {
    pub header_count: usize,
    pub header_length: usize,
    pub line_length: usize,
}
