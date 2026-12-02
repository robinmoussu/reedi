use std::thread;

use super::backoff::backoff_delay;

const MAXIMUM_ATTEMPTS: u32 = 5;

/// Calls `operation` until it succeeds, waiting longer after each failure.
pub fn retry<T, E>(mut operation: impl FnMut() -> Result<T, E>) -> Result<T, E> {
    let mut attempt_index = 0;
    loop {
        match operation() {
            Err(_) if attempt_index + 1 < MAXIMUM_ATTEMPTS => {
                thread::sleep(backoff_delay(attempt_index));
                attempt_index += 1;
            }
            result => return result,
        }
    }
}
