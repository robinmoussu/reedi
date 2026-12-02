use crate::progress::progress_percent;
use crate::transfer::Transfer;

/// Reports the progress of `transfer` to the user.
pub fn report_upload(transfer: &Transfer) {
    println!("uploaded {}%", progress_percent(transfer.done, transfer.total));
}
