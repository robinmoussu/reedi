use std::time::Duration;

use crate::cache::Cache;

pub struct MemoryCache(Cache);

impl MemoryCache {
    /// The settings of the memory cache.
    pub const CAPACITY: usize = 1024;
    pub const TIME_TO_LIVE: Duration = Duration::from_secs(30);
    
    /// How many of the oldest entries are evicted when the cache is full.
    pub const EVICTION_BATCH: usize = 64;

    pub fn new() -> Self {
        Self(Cache::new(Self::CAPACITY, Self::TIME_TO_LIVE))
    }
}
