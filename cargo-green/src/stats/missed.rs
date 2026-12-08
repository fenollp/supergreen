use serde::{Deserialize, Serialize};

use crate::md::{Change, MdId};

/// A stored result that was of another recipe: that crate then got built again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Missed {
    pub(crate) this: MdId,
    /// What people call that crate (see `Md::name`)
    pub(crate) name: String,
    pub(crate) change: Change,
}
