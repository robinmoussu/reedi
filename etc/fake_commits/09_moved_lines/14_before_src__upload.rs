use crate::transfer::Transfer;

/// Reports the progress of `transfer` to the user.
pub fn report_upload(transfer: &Transfer) {
    println!("uploaded {}%", progress_percent(transfer.done, transfer.total));
}

fn progress_percent(done: u64, total: u64) -> u8 {
    if total == 0 {
        return 100;
    }
    (done * 100 / total) as u8
}
