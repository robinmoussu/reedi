use std::collections::HashMap;
use std::time::Duration;

// Word-level diff: the settings removed below move to src/cache/disk.rs and src/cache/memory.rs.
// Their TIME_TO_LIVE changes a different word in each copy: here both are emphasized, in each copy
// only its own. The copies emphasize their added indentation, and the blank line that becomes
// spaces in src/cache/memory.rs.

// Word-level diff: the enabled field is removed alone, so all of it but its indentation is
// emphasized.
pub struct Cache {
    entries: HashMap<String, Vec<u8>>,
    capacity: usize,
    time_to_live: Duration,
    hits: u64,
    lookups: u64,
}

impl Cache {
    // Word-level diff: several words of the signature of new() change.
    /// A cache of at most `capacity` entries, disabled by a `capacity` of 0.
    pub fn new(capacity: usize, time_to_live: Duration) -> Self {
        Self {
            entries: HashMap::new(),
            capacity,
            time_to_live,
            hits: 0,
            lookups: 0,
        }
    }

    /// The entry of `key`, counted in the statistics.
    pub fn get(&mut self, key: &str) -> Option<&Vec<u8>> {
        // Word-level diff: the two lines below are only reindented, so only the indentation they
        // lose is emphasized.
        self.lookups += 1;
        self.hits += u64::from(self.entries.contains_key(key));
        self.entries.get(key)
    }

    /// The lookups counted by `get()`, and how many of them found their entry.
    pub fn statistics(&self) -> (u64, u64) {
        // Word-level diff: found_lookups moves below all_lookups inside this hunk, and only the
        // text it gains is emphasized.
        let all_lookups = self.lookups;
        let found_lookups = self.hits.min(all_lookups);
        (all_lookups, found_lookups)
    }
}
