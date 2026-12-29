//! Priority game shared by the viewer, the hosted Goals tools and the Goals
//! guest. The picker lives in [`super::read`], which a guest compiles by
//! path, so all three use one selector. The caller owns the session (seen
//! pairs and tie-break seed).

#[cfg(feature = "widgets")]
use std::collections::BTreeSet;
#[cfg(feature = "widgets")]
use triblespace::prelude::*;

pub use super::read::{choose_pair, pair_key, playable_goals, priority_pair, priority_pair_skips};

/// Whether a priority path joins `a` and `b` in either direction.
#[cfg(feature = "widgets")]
pub(crate) fn comparable(edges: &BTreeSet<(Id, Id)>, a: Id, b: Id) -> bool {
    let pair = BTreeSet::from([a, b]);
    let reach = super::read::reachable(edges, &pair);
    reach[&a].contains(&b) || reach[&b].contains(&a)
}
