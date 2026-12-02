/// Returns the percentage of `total` that `done` represents, 100 if `total` is 0.
pub fn progress_percent(done: u64, total: u64) -> u8 {
    if total == 0 {
        return 100;
    }
    (done * 100 / total) as u8
}
