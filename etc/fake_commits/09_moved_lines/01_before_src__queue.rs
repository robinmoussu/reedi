use std::collections::VecDeque;
use std::time::Instant;

use crate::request::Request;

const MAXIMUM_QUEUE_LENGTH: usize = 64;

/// Orders the pending requests, and drops those that can no longer be sent.
pub fn schedule(queue: &mut VecDeque<Request>) {
    let now = Instant::now();
    queue.make_contiguous().sort_by_key(|request| request.priority);
    queue.retain(|request| request.is_valid() && !request.is_expired(now));
    queue.truncate(MAXIMUM_QUEUE_LENGTH);
}
