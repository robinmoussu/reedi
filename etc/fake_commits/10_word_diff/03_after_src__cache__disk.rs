use std::time::Duration;

use crate::cache::Cache;

pub struct DiskCache(Cache);

impl DiskCache {
    /// The settings of the disk cache.
    pub const CAPACITY: usize = 1024;
    pub const TIME_TO_LIVE: Duration = Duration::from_mins(60);

    /// How many of the oldest entries are evicted when the cache is full.
    pub const EVICTION_BATCH: usize = 64;

    pub fn new() -> Self {
        Self(Cache::new(Self::CAPACITY, Self::TIME_TO_LIVE))
    }
}
