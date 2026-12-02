use crate::transfer::Transfer;

/// Reports the progress of `transfer` to the user.
/// Called after each received chunk.
pub fn report_download(transfer: &Transfer) {
    println!("downloaded {}%", progress_percent(transfer.done, transfer.total));
}

fn progress_percent(done: u64, total: u64) -> u8 {
    if total == 0 {
        return 100;
    }
    ((done * 100) / total) as u8
}
