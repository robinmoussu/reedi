use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const READ_TIMEOUT: Duration = Duration::from_secs(30);
const MAXIMUM_RESPONSE_LENGTH: usize = 10 * 1024 * 1024;

/// Sends `request` to `address` and returns the response.
pub fn send(address: &SocketAddr, request: &[u8]) -> io::Result<Vec<u8>> {
    let mut stream = TcpStream::connect_timeout(address, CONNECT_TIMEOUT)?;
    stream.set_read_timeout(Some(READ_TIMEOUT))?;
    stream.write_all(request)?;
    let mut response = Vec::new();
    stream.by_ref().take(MAXIMUM_RESPONSE_LENGTH as u64).read_to_end(&mut response)?;
    Ok(response)
}
