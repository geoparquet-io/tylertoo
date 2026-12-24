//! Which rows draw at which levels of a feature-once overview (#870, #840),
//! from the assignment's tables alone.

use super::accumulate::CarrierRows;
use super::assign::FeatureKind;
use super::convert::CoalesceTable;
use super::stream::UNASSIGNED_LEVEL;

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

/// A row's state at one level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LevelState {
    /// The level is coarser than the row's entry level.
    Outside,
    /// At or finer than the entry level, but the row draws nothing here.
    Empty,
    Draws(Draw),
}

/// The assignment's tables over the levels one run writes.
///
/// A row's state depends only on `emitted`, so a shard that lists the levels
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

    /// Row `g`'s state at emitted level `j`, given its entry level.
    pub(super) fn state(&self, g: usize, j: usize, entry: u8) -> LevelState {
        match self.draw(g, j) {
            Some(draw) => LevelState::Draws(draw),
            None if j < usize::from(entry) => LevelState::Outside,
            None => LevelState::Empty,
        }
    }

    /// Each row's entry level: the coarsest emitted level it draws at, or
    /// [`UNASSIGNED_LEVEL`].
    pub(super) fn entries(&self) -> Vec<u8> {
        let mut entries: Vec<u8> = (0..self.min_levels.len())
            .map(|g| {
                let line = self.kinds.is_some_and(|k| k[g] == FeatureKind::Line);
                let first = self.emitted.partition_point(|&l| l < self.min_levels[g]);
                (first..self.emitted.len())
                    .find(|&j| !line || self.chains[j].is_none())
                    .map_or(UNASSIGNED_LEVEL, |j| j as u8)
            })
            .collect();
        // Carriers and chain representatives draw above their own level.
        for (j, &planned) in self.emitted.iter().enumerate() {
            let chains = self.chains[j].iter().flat_map(|t| t.keys().copied());
            for g in self.carriers[planned as usize].iter().chain(chains) {
                if j < usize::from(entries[g]) && self.draw(g, j).is_some() {
                    entries[g] = j as u8;
                }
            }
        }
        entries
    }
}

/// Rows entering at each of `levels` emitted levels.
pub(super) fn band_counts(entries: &[u8], levels: usize) -> Vec<usize> {
    let mut counts = vec![0; levels];
    for &e in entries.iter().filter(|&&e| e != UNASSIGNED_LEVEL) {
        counts[usize::from(e)] += 1;
    }
    counts
}
