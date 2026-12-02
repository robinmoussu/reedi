use std::io;
use std::time::Instant;

impl Cache {
    /// Removes the expired entries, and those beyond the capacity.
    pub fn evict(&mut self, now: Instant) -> io::Result<()> {
        self.remove_expired_entries(now);
        self.flush_dirty_entries(&self.disk, Flush::Background)?;
        self.entries.shrink_to(self.capacity);
        self.statistics.record_eviction(self.entries.len());
        Ok(())
    }
}
