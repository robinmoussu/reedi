use std::time::Instant;

pub struct Request {
    pub priority: u8,
    pub deadline: Instant,
    pub body: Vec<u8>,
}

impl Request {
    pub fn is_valid(&self) -> bool {
        self.body.len() <= MAXIMUM_BODY_LENGTH
    }

    pub fn is_expired(&self, now: Instant) -> bool {
        now > self.deadline
    }
}

const MAXIMUM_BODY_LENGTH: usize = 1 << 20;
