//! Which rows draw at which levels of a feature-once overview (#870, #840),
//! from the assignment's tables alone.

use super::accumulate::CarrierRows;
use super::assign::FeatureKind;
use super::convert::CoalesceTable;

/// What a row draws at one level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Draw {
    /// Its own geometry, folded to the level.
    Fold,
    /// The coalesced chain it represents.
    Chain,
    /// The placeholder square of the tiny polygons around it.
    Square,
}

/// The assignment's tables over the levels one run writes.
///
/// What a row draws depends only on `emitted`, so a shard that lists the levels
/// it writes (zoom >= pivot) answers as the monolith does over those levels:
/// its chains and carriers are trimmed only below the pivot and outside the
/// rows it reads.
pub(super) struct RowLevels<'a> {
    pub(super) min_levels: &'a [u8],
    /// `Some` when lines were coalesced.
    pub(super) kinds: Option<&'a [FeatureKind]>,
    /// Per PLANNED level.
    pub(super) carriers: &'a [CarrierRows],
    /// Per EMITTED level; `None` where lines draw as themselves.
    pub(super) chains: &'a [Option<CoalesceTable>],
    /// The planned index of each emitted level, ascending.
    pub(super) emitted: &'a [u8],
}

impl RowLevels<'_> {
    /// What row `g` draws at emitted level `j`, before any fold drops it.
    pub(super) fn draw(&self, g: usize, j: usize) -> Option<Draw> {
        let planned = self.emitted[j];
        if let Some(chains) = &self.chains[j] {
            if self.kinds.expect("kinds present when coalescing")[g] == FeatureKind::Line {
                return chains.contains_key(&g).then_some(Draw::Chain);
            }
        }
        if self.min_levels[g] <= planned {
            Some(Draw::Fold)
        } else {
            self.carriers[planned as usize]
                .contains(g)
                .then_some(Draw::Square)
        }
    }
}
