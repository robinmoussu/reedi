use std::thread;
use std::time::Duration;

const MAXIMUM_ATTEMPTS: u32 = 5;
const INITIAL_DELAY: Duration = Duration::from_millis(100);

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

/// Returns the delay before the attempt `attempt_index`, doubled after each attempt.
pub fn backoff_delay(attempt_index: u32) -> Duration {
    INITIAL_DELAY * 2u32.pow(attempt_index)
}
