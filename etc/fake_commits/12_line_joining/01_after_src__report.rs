//! Builds the weekly report.

use std::io;
use std::io::Write;

use crate::store::Entry;
use crate::store::Filter;
use crate::store::Order;
use crate::store::Store;

/// Collects the entries of the week from `store`, in order.
pub fn collect(store: &Store, week: u32) -> Vec<Entry> {
    // The entries are read from the oldest to the newest, so that the totals of the
    // report are computed in one pass, without sorting them again afterwards.
    let entries = store.entries_between(week_start(week), week_end(week),
        Order::Oldest, Filter::Visible);
    entries
        .into_iter()
        .filter(|entry| entry.is_billable())
        .map(|entry| entry.with_rate(store.rate()))
        .collect()
}

/// Writes the report of `entries` to `output`.
pub fn write(entries: &[Entry], output: &mut impl Write) -> io::Result<()> {
    // Each line is the name of the project, then its total in hours, then the
    // invoiced amount; the projects without entries, or without hours, are skipped.
    let totals = totals_by_project(
        entries,
        Rounding::HalfHour,
        Currency::Euro,
        Precision::Cents,
    );
    totals
        .iter()
        .filter(|total| total.hours > 0.0)
        .try_for_each(|total| writeln!(output, "{} {} {}", total.project, total.hours, total.invoiced))
}

/// The total of `entries`, in hours and in euros.
pub fn summary(entries: &[Entry]) -> String {
    if entries.is_empty() {
        return String::new();
    }
    let hours = total_hours(entries);
    let amount = total_amount(entries);
    format!("{hours} hours, {amount} euros, {} projects", projects_count(entries))
}
