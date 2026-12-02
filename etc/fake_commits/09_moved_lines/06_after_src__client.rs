use std::io::{self, Write};
use std::net::{SocketAddr, TcpStream};

use crate::net::connection::{read_response, CONNECT_TIMEOUT, READ_TIMEOUT};

/// Sends `request` to `address` and returns the response.
pub fn send(address: &SocketAddr, request: &[u8]) -> io::Result<Vec<u8>> {
    let mut stream = TcpStream::connect_timeout(address, CONNECT_TIMEOUT)?;
    stream.set_read_timeout(Some(READ_TIMEOUT))?;
    stream.write_all(request)?;
    read_response(&mut stream)
}
