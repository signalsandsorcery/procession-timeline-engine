//! `orrery-time`'s tempo and meter map as this crate's [`TimeMap`].
//!
//! [`orrery_time::TempoMap`] keeps exactly the contract of [`TimeMap`]: the same ticks per quarter note, the same
//! reference rule for `frame_at`, its exact inverse, every tempo-piece start as a change, and the same grid. So it
//! plugs in as it is: build the map with `orrery-time`, wrap it in an `Arc` and give it to the sequencer.

use crate::time::{Frame, Grid, MAX_TICKS, PPQ, Ticks, TimeMap};

// The two crates must count musical time alike.
const _: () = assert!(PPQ == orrery_time::PPQ);
const _: () = assert!(MAX_TICKS == orrery_time::MAX_TICKS);

impl TimeMap for orrery_time::TempoMap {
    #[inline]
    fn sample_rate(&self) -> u32 {
        orrery_time::TempoMap::sample_rate(self)
    }

    #[inline]
    fn frame_at(&self, tick: Ticks) -> Frame {
        orrery_time::TempoMap::frame_at(self, tick)
    }

    #[inline]
    fn tick_at_or_after(&self, frame: Frame) -> Ticks {
        orrery_time::TempoMap::tick_at_or_after(self, frame)
    }

    #[inline]
    fn next_tempo_change(&self, after: Ticks) -> Option<Ticks> {
        orrery_time::TempoMap::next_tempo_change(self, after)
    }

    #[inline]
    fn next_grid(&self, after: Ticks, grid: Grid) -> Ticks {
        let grid = match grid {
            Grid::Beat => orrery_time::Grid::Beat,
            Grid::Bar => orrery_time::Grid::Bar,
            Grid::Bars(n) => orrery_time::Grid::Bars(n),
        };
        orrery_time::TempoMap::next_grid(self, after, grid)
    }
}
