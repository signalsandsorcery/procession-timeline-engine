//! Launches waiting for their quantised boundary, and how boundaries are found.
//!
//! # Boundaries
//!
//! A launch takes effect at the first boundary of its grid that:
//! - lies strictly after the request on the transport's path;
//! - sounds at or after the request's `earliest` frame.
//!
//! The search follows the path through transport loop jumps. A loop pass that holds no
//! boundary of the grid never will, so the search gives up with
//! [`LaunchError::NoBoundary`] after one pass from the loop start.
//!
//! When a seek, a loop change or a play re-quantises a waiting launch, the search starts
//! at the new position and includes it.
//!
//! # Bound
//!
//! A boundary is kept as its output frame, its timeline tick and its elapsed transport
//! ticks.
//! - The elapsed ticks pin it musically: a tempo-map change keeps them and recomputes the
//!   frame.
//! - A launched clip's origin is the elapsed tick of its boundary.

use crate::error::LaunchError;
use crate::model::LaneId;
use crate::sequencer::{LaunchAction, Scheduled};
use crate::time::{Frame, Grid, MAX_TICKS, Quantise, Ticks, TimeMap};
use crate::transport::{Position, Segment};

/// Where a launch takes effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Bound {
    /// The output frame of the boundary.
    pub frame: Frame,
    /// The boundary's timeline tick.
    pub tick: Ticks,
    /// Elapsed transport ticks at the boundary.
    pub elapsed: Ticks,
}

impl Bound {
    /// The bound of a position on the path.
    pub(crate) fn of(pos: &Position) -> Self {
        Self {
            frame: pos.frame,
            tick: pos.tick,
            elapsed: pos.elapsed(),
        }
    }

    /// What the application is shown.
    pub(crate) fn scheduled(&self) -> Scheduled {
        Scheduled {
            frame: self.frame,
            tick: self.tick,
        }
    }
}

/// A launch or stop of one lane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Launch {
    /// Request order; breaks ties between launches at one frame.
    pub seq: u64,
    /// The lane.
    pub lane: LaneId,
    /// What happens to it.
    pub action: LaunchAction,
    /// How it is quantised, for re-quantising after a seek, a loop change or a play.
    pub quantise: Quantise,
    /// Where it takes effect, or `None` while it waits for the transport to play.
    pub at: Option<Bound>,
    /// It takes effect at its elapsed ticks, whatever happens to the playhead. It is a
    /// follow, and `quantise` is not used.
    pub pinned: bool,
    /// A follower waits for it: it is kept until the follower has seen it take effect.
    pub watched: bool,
    /// Compilation has applied it.
    pub done: bool,
    /// It is part of the sequencer's base state and is kept only for reporting.
    pub folded: bool,
}

impl Launch {
    /// Its place in application order, if it is scheduled.
    fn order(&self) -> Option<(Frame, u64)> {
        self.at.map(|b| (b.frame, self.seq))
    }
}

/// The first boundary of `grid` on the path from `from`.
///
/// It includes `from` when `inclusive` is set, and is strictly after `from` otherwise.
/// A boundary at the loop end belongs to the next pass, where it is the loop start if that
/// is on the grid.
///
/// # Errors
///
/// [`LaunchError::NoBoundary`] if:
/// - a whole loop pass holds no boundary; or
/// - the next boundary lies beyond [`MAX_TICKS`].
pub(crate) fn grid_boundary<M: TimeMap + ?Sized>(
    seg: &Segment,
    map: &M,
    grid: Grid,
    from: Position,
    inclusive: bool,
) -> Result<Position, LaunchError> {
    let mut pass = from.pass;
    let mut after = if inclusive { from.tick - 1 } else { from.tick };
    let mut moved = false;
    loop {
        let g = map.next_grid(after, grid);
        if g > MAX_TICKS || g <= after {
            return Err(LaunchError::NoBoundary);
        }
        match pass.to {
            Some(end) if g >= end => {
                // Past the loop end: continue from the loop start of the next pass. Every
                // later pass is the same, so one empty pass means no boundary at all.
                let next = seg.next(&pass).filter(|_| !moved);
                let Some(next) = next else {
                    return Err(LaunchError::NoBoundary);
                };
                pass = next;
                after = next.from - 1;
                moved = true;
            }
            _ => {
                return Ok(Position {
                    pass,
                    tick: g,
                    frame: pass.frame_of(map, g),
                });
            }
        }
    }
}

/// Where a launch quantised by `quantise` takes effect, searching from `from`.
///
/// [`Quantise::Immediate`] takes effect at `from` itself.
///
/// # Errors
///
/// As for [`grid_boundary`].
pub(crate) fn quantise<M: TimeMap + ?Sized>(
    seg: &Segment,
    map: &M,
    quantise: Quantise,
    from: Position,
    inclusive: bool,
) -> Result<Position, LaunchError> {
    match quantise {
        Quantise::Immediate => Ok(from),
        Quantise::Grid(grid) => grid_boundary(seg, map, grid, from, inclusive),
    }
}

/// The launches the sequencer knows of, in a buffer allocated once.
#[derive(Clone, Debug)]
pub(crate) struct Schedule {
    /// The launches, in no particular order.
    pub list: Vec<Launch>,
    cap: usize,
}

impl Schedule {
    /// Room for `cap` launches.
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            list: Vec::with_capacity(cap),
            cap,
        }
    }

    /// The most launches it holds.
    pub(crate) fn cap(&self) -> usize {
        self.cap
    }

    /// The scheduled launch, not yet applied, that comes first.
    ///
    /// Order is by frame, then request order. With `before` set, only launches at frames
    /// before it are considered.
    pub(crate) fn next_undone(&self, before: Option<Frame>) -> Option<usize> {
        self.pick(|l| !l.done && !l.folded, before)
    }

    /// The applied, unfolded launch at a frame before `before` that comes first.
    pub(crate) fn next_done_unfolded(&self, before: Frame) -> Option<usize> {
        self.pick(|l| l.done && !l.folded, Some(before))
    }

    /// The frame of the next launch not yet applied.
    pub(crate) fn next_frame(&self) -> Option<Frame> {
        self.next_undone(None)
            .and_then(|i| self.list[i].at)
            .map(|b| b.frame)
    }

    fn pick(&self, want: impl Fn(&Launch) -> bool, before: Option<Frame>) -> Option<usize> {
        self.list
            .iter()
            .enumerate()
            .filter(|(_, l)| want(l))
            .filter_map(|(i, l)| l.order().map(|o| (o, i)))
            .filter(|((frame, _), _)| before.is_none_or(|b| *frame < b))
            .min()
            .map(|(_, i)| i)
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use super::*;
    use crate::model::LoopRange;
    use crate::testmap::TestMap;
    use crate::time::PPQ;

    /// 48 kHz at 120 bpm: a beat is 24 000 frames.
    fn map() -> TestMap {
        TestMap::new(48_000, 120_000)
    }

    #[test]
    fn plain_grids() {
        let map = map();
        let seg = Segment::new(&map, 0, 0, 0, None);
        let start = seg.start();
        let at = |grid, inclusive| {
            let p = grid_boundary(&seg, &map, grid, start, inclusive).expect("a boundary");
            (p.tick, p.frame)
        };
        assert_eq!(at(Grid::Bar, true), (0, 0));
        assert_eq!(at(Grid::Bar, false), (4 * PPQ, 96_000));
        assert_eq!(at(Grid::Beat, false), (PPQ, 24_000));
        let now = quantise(&seg, &map, Quantise::Immediate, start, false).expect("immediate");
        assert_eq!(now, start);
    }

    #[test]
    fn grids_follow_the_transport_loop() {
        let map = map();
        let range = LoopRange {
            start: PPQ,
            end: 3 * PPQ,
        };
        let seg = Segment::new(&map, 0, 0, 0, Some(range));
        let from = seg.at_elapsed(&map, 2 * PPQ + 1);
        let p = grid_boundary(&seg, &map, Grid::Beat, from, false).expect("a beat");
        assert_eq!((p.pass.index, p.tick, p.frame), (1, PPQ, 72_000));
        assert_eq!(p.elapsed(), 3 * PPQ);
        // No bar line lies in [1, 3 beats): the loop never reaches one.
        assert_eq!(
            grid_boundary(&seg, &map, Grid::Bar, from, false),
            Err(LaunchError::NoBoundary)
        );
    }

    #[test]
    fn grids_follow_meter_changes() {
        let map = map().with_meter(6 * PPQ, 3, 4);
        let seg = Segment::new(&map, 0, 0, 0, None);
        let two = Grid::Bars(NonZeroU32::new(2).expect("non-zero"));
        let from = seg.at_elapsed(&map, 5 * PPQ);
        // The meter change is always a boundary.
        let p = grid_boundary(&seg, &map, two, from, false).expect("a boundary");
        assert_eq!((p.tick, p.frame), (6 * PPQ, 144_000));
        // Two bars of 3/4, counted from the change.
        let p = grid_boundary(&seg, &map, two, p, false).expect("a boundary");
        assert_eq!(p.tick, 12 * PPQ);
        let p = grid_boundary(&seg, &map, Grid::Bar, p, false).expect("a boundary");
        assert_eq!(p.tick, 15 * PPQ);
    }

    #[test]
    fn schedule_orders_by_frame_then_request() {
        let mut s = Schedule::new(4);
        let bound = |frame| {
            Some(Bound {
                frame,
                tick: 0,
                elapsed: 0,
            })
        };
        let launch = |seq, at| Launch {
            seq,
            lane: LaneId(1),
            action: LaunchAction::Stop,
            quantise: Quantise::Immediate,
            at,
            pinned: false,
            watched: false,
            done: false,
            folded: false,
        };
        s.list.push(launch(0, bound(50)));
        s.list.push(launch(1, bound(20)));
        s.list.push(launch(2, None));
        s.list.push(launch(3, bound(20)));
        assert_eq!(s.next_undone(None), Some(1));
        assert_eq!(s.next_frame(), Some(20));
        s.list[1].done = true;
        assert_eq!(s.next_undone(None), Some(3));
        assert_eq!(s.next_undone(Some(20)), None);
        assert_eq!(s.next_done_unfolded(21), Some(1));
        assert_eq!(s.next_done_unfolded(20), None);
        assert_eq!(s.cap(), 4);
    }
}
