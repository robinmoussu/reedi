use std::collections::HashMap;
use std::time::Duration;

// Word-level diff: the settings removed below move to src/cache/disk.rs and src/cache/memory.rs.
// Their TIME_TO_LIVE changes a different word in each copy: here both are emphasized, in each copy
// only its own. The copies emphasize their added indentation, and the blank line that becomes
// spaces in src/cache/memory.rs.
/// The settings shared by the memory and the disk caches.
pub const CAPACITY: usize = 1024;
pub const TIME_TO_LIVE: Duration = Duration::from_secs(60);

/// How many of the oldest entries are evicted when the cache is full.
pub const EVICTION_BATCH: usize = 64;

// Word-level diff: the enabled field is removed alone, so all of it but its indentation is
// emphasized.
pub struct Cache {
    entries: HashMap<String, Vec<u8>>,
    enabled: bool,
    capacity: usize,
    time_to_live: Duration,
    hits: u64,
    lookups: u64,
}

impl Cache {
    // Word-level diff: several words of the signature of new() change.
    pub fn new(enabled: bool) -> Self {
        Self {
            entries: HashMap::new(),
            enabled,
            capacity: CAPACITY,
            time_to_live: TIME_TO_LIVE,
            hits: 0,
            lookups: 0,
        }
    }

    /// The entry of `key`, counted in the statistics.
    pub fn get(&mut self, key: &str) -> Option<&Vec<u8>> {
        // Word-level diff: the two lines below are only reindented, so only the indentation they
        // lose is emphasized.
        if self.enabled {
            self.lookups += 1;
            self.hits += u64::from(self.entries.contains_key(key));
        }
        self.entries.get(key)
    }

    /// The lookups counted by `get()`, and how many of them found their entry.
    pub fn statistics(&self) -> (u64, u64) {
        // Word-level diff: found_lookups moves below all_lookups inside this hunk, and only the
        // text it gains is emphasized.
        let found_lookups = self.hits;
        let all_lookups = self.lookups;
        (all_lookups, found_lookups)
    }
}
