use serde::{Deserialize, Serialize};

use super::is_zero;

/// What replaying a stored result cost: only ever in the target dir, for this run's report.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ReplayStats {
    /// Unpacking the result over the target dir.
    #[serde(skip_serializing_if = "is_zero")]
    pub(crate) replaying_ms: u64,

    /// Result tarball read back (compressed).
    #[serde(skip_serializing_if = "is_zero")]
    pub(crate) read_bytes: u64,
}
