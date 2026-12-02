use crate::progress::progress_percent;
use crate::transfer::Transfer;

/// Reports the progress of `transfer` to the user.
/// Called after each received chunk.
pub fn report_download(transfer: &Transfer) {
    println!("downloaded {}%", progress_percent(transfer.done, transfer.total));
}
