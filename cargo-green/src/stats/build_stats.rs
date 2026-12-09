use serde::{Deserialize, Serialize};

use super::is_zero;

/// What building a crate cost: describes that one build, and is kept for as long as its result.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct BuildStats {
    /// Built on a remote daemon (`ssh://` or `tcp://`, reached through our connection pool).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) remote: bool,

    /// The runner, from handing it the recipe to having its artifacts on disk.
    #[serde(skip_serializing_if = "is_zero")]
    pub(crate) building_ms: u64,
}
