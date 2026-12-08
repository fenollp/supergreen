//! What each wrapped call cost, and what it saved.
//!
//! A build is many processes. Wrappers tell the plugin, over [`crate::chitchat`],
//! what their crate cost: its [`BuildStats`] when built, its [`ReplayStats`]
//! (and the `BuildStats` kept next to the results cache, from when it was built) when replayed.
//! The plugin — the one process that outlives the build — sums it all up into the report
//! at [`Report::report`]. None of it is in `Md`s nor in results: those stay deterministic.

use std::time::Instant;

pub(crate) use self::{
    build_stats::BuildStats, missed::Missed, replay_stats::ReplayStats, report::Report,
};

mod build_stats;
mod missed;
mod replay_stats;
mod report;

#[expect(clippy::trivially_copy_pass_by_ref)] // serde's skip_serializing_if hands a ref
fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Times a section of work in whole milliseconds.
#[must_use]
pub(crate) fn ms_since(start: Instant) -> u64 {
    start.elapsed().as_millis().try_into().unwrap_or(u64::MAX)
}

/// Like `du -h`, with binary prefixes: `12.0KiB`, `2.0MiB`. Takes KiB, as `du` reports them.
#[must_use]
pub(crate) fn human_size(kib: u64) -> String {
    if kib == 0 {
        return "0".to_owned();
    }
    let units = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    let (mut whole, mut rest, mut idx) = (kib, 0, 0);
    while whole >= 1_024 && idx + 1 < units.len() {
        (whole, rest, idx) = (whole / 1_024, whole % 1_024, idx + 1);
    }
    // One decimal, rounded
    let mut tenths = (rest * 10 + 512) / 1_024;
    if tenths == 10 {
        (whole, tenths) = (whole + 1, 0);
    }
    format!("{whole}.{tenths}{}", units[idx])
}

#[cfg(test)]
mod sizes {
    use super::human_size;

    #[test]
    fn human_sizes() {
        assert_eq!(human_size(0), "0");
        assert_eq!(human_size(12), "12.0KiB");
        assert_eq!(human_size(2048), "2.0MiB");
        assert_eq!(human_size(5 * 1024 * 1024 * 1024), "5.0TiB");
    }
}
