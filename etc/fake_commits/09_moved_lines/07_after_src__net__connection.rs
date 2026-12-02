use std::io::{self, Read};
use std::net::TcpStream;
use std::time::Duration;

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const READ_TIMEOUT: Duration = Duration::from_secs(60);
const MAXIMUM_RESPONSE_LENGTH: usize = 10 * 1024 * 1024;

/// Reads the response from `stream`, up to `MAXIMUM_RESPONSE_LENGTH` bytes.
pub fn read_response(stream: &mut TcpStream) -> io::Result<Vec<u8>> {
    let mut response = Vec::new();
    stream.by_ref().take(MAXIMUM_RESPONSE_LENGTH as u64).read_to_end(&mut response)?;
    Ok(response)
}
