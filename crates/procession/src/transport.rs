//! The transport's path through the timeline: segments of continuous play, and the passes
//! of the transport loop.
//!
//! # Segments
//!
//! A segment begins whenever the transport's mapping from ticks to output frames starts
//! afresh: on play, on a seek, at a spliced change, or when the tempo map is replaced. It
//! starts at output frame `O₀` and tick `T₀`, which is always a whole tick. Within its
//! first pass, tick `t ≥ T₀` sounds at
//!
//! ```text
//! out(t) = O₀ + F(t) − F(T₀)
//! ```
//!
//! where `F` is [`TimeMap::frame_at`]. That is integer arithmetic on absolute positions, so
//! nothing drifts. A segment that starts at a whole tick on an existing path gives the same
//! frames as that path, so a splice that changes nothing moves nothing.
//!
//! # Passes
//!
//! With a transport loop `[Ls, Le)` and `T₀ < Le`, the path consists of passes:
//!
//! - **Pass 0** runs from `T₀` up to `Le` and ends at output frame `E₀ = O₀ + F(Le) − F(T₀)`.
//! - **Pass `k ≥ 1`** runs from `Ls` up to `Le` and begins at `E₀ + (k − 1)·Λ`, where
//!   `Λ = F(Le) − F(Ls)`.
//!
//! Every pass boundary is therefore an exact integer, however many passes have run.
//!
//! A segment that starts at or after `Le` ignores the loop and plays on. So does a loop
//! that spans no whole frame under the map (`Λ = 0`).
//!
//! # Elapsed time
//!
//! Launched clips run on *elapsed* transport ticks, not on timeline ticks. Elapsed time is
//! the musical time played since the transport started. It keeps counting through loop
//! jumps and across segments: each new segment is given the elapsed time at its start.
//!
//! # Limits
//!
//! Frames and elapsed ticks saturate at their type's maximum instead of overflowing. With
//! positions bounded by [`MAX_TICKS`], that is reached only after centuries of play.

use crate::error::TransportError;
use crate::model::LoopRange;
use crate::time::{Frame, MAX_TICKS, MIN_LOOP_TICKS, Ticks, TimeMap};

/// Refuses a transport position that is negative or beyond [`MAX_TICKS`].
pub(crate) fn check_position(tick: Ticks) -> Result<(), TransportError> {
    if (0..=MAX_TICKS).contains(&tick) {
        Ok(())
    } else {
        Err(TransportError::PositionOutOfRange(tick))
    }
}

/// Refuses a loop range with a negative start, an end beyond [`MAX_TICKS`], or a length
/// under [`MIN_LOOP_TICKS`].
pub(crate) fn check_loop(range: LoopRange<Ticks>) -> Result<(), TransportError> {
    let LoopRange { start, end } = range;
    let too_short = end
        .checked_sub(start)
        .is_none_or(|len| len < MIN_LOOP_TICKS);
    if start < 0 || end > MAX_TICKS || too_short {
        Err(TransportError::BadLoop { start, end })
    } else {
        Ok(())
    }
}

/// `x` as a frame, saturating.
fn sat_frame(x: u128) -> Frame {
    Frame::try_from(x).unwrap_or(Frame::MAX)
}

/// `x` as ticks, saturating.
fn sat_ticks(x: i128) -> Ticks {
    Ticks::try_from(x).unwrap_or(Ticks::MAX)
}

/// The transport loop as it applies to one segment, with its frames cached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PassLoop {
    /// `Ls`.
    start: Ticks,
    /// `Le`.
    end: Ticks,
    /// `F(Ls)`.
    start_base: Frame,
    /// The output frame at which pass 0 ends and pass 1 begins.
    first_end: Frame,
    /// `Λ = F(Le) − F(Ls)`. Never zero.
    pass_frames: Frame,
}

/// A run of continuous play, from a whole tick at an output frame, with an optional
/// transport loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Segment {
    /// `O₀`.
    frame: Frame,
    /// `T₀`.
    tick: Ticks,
    /// Elapsed transport ticks at `O₀`.
    elapsed: Ticks,
    /// `F(T₀)`.
    base: Frame,
    /// The loop, if it applies to this segment.
    looping: Option<PassLoop>,
}

/// One pass of a segment: a tick range played without a jump.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Pass {
    /// 0 for the segment's first pass, then 1, 2, … for each loop pass.
    pub index: u64,
    /// The first tick played in this pass.
    pub from: Ticks,
    /// The tick at which the pass jumps back (the loop end), or `None` if it never ends.
    pub to: Option<Ticks>,
    /// The output frame of `from`.
    pub frame: Frame,
    /// Elapsed transport ticks at `from`.
    pub elapsed: Ticks,
    /// `F(from)`.
    base: Frame,
    /// The output frame at which the pass ends, if it does.
    end_frame: Option<Frame>,
}

/// A whole tick on the transport's path, in a given pass, with its output frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Position {
    /// The pass it lies in.
    pub pass: Pass,
    /// The timeline tick.
    pub tick: Ticks,
    /// Its output frame.
    pub frame: Frame,
}

impl Position {
    /// Elapsed transport ticks at this position.
    pub(crate) fn elapsed(&self) -> Ticks {
        self.pass.elapsed_of(self.tick)
    }
}

impl Pass {
    /// The output frame of `tick`, which must lie in this pass.
    pub(crate) fn frame_of<M: TimeMap + ?Sized>(&self, map: &M, tick: Ticks) -> Frame {
        debug_assert!(tick >= self.from, "tick before its pass");
        self.frame
            .saturating_add(map.frame_at(tick).saturating_sub(self.base))
    }

    /// The output frame at which this pass ends by a loop jump, if it does.
    pub(crate) fn end_frame(&self) -> Option<Frame> {
        self.end_frame
    }

    /// Elapsed transport ticks at `tick`, which must lie in this pass.
    pub(crate) fn elapsed_of(&self, tick: Ticks) -> Ticks {
        self.elapsed.saturating_add(tick - self.from)
    }

    /// The timeline-map frame (`F` scale) of an output frame in this pass.
    fn timeline_frame(&self, frame: Frame) -> Frame {
        self.base.saturating_add(frame.saturating_sub(self.frame))
    }
}

impl Segment {
    /// A segment starting at output frame `frame` from whole tick `tick ≥ 0`, with
    /// `elapsed` transport ticks already played.
    ///
    /// The loop applies only if `tick` is before its end and it spans at least one frame
    /// under `map`.
    pub(crate) fn new<M: TimeMap + ?Sized>(
        map: &M,
        frame: Frame,
        tick: Ticks,
        elapsed: Ticks,
        looping: Option<LoopRange<Ticks>>,
    ) -> Self {
        debug_assert!(tick >= 0, "negative transport position");
        let base = map.frame_at(tick);
        let looping = looping.and_then(|l| {
            if tick >= l.end {
                return None;
            }
            let start_base = map.frame_at(l.start);
            let end_base = map.frame_at(l.end);
            let pass_frames = end_base.saturating_sub(start_base);
            (pass_frames > 0).then(|| PassLoop {
                start: l.start,
                end: l.end,
                start_base,
                first_end: frame.saturating_add(end_base.saturating_sub(base)),
                pass_frames,
            })
        });
        Self {
            frame,
            tick,
            elapsed,
            base,
            looping,
        }
    }

    /// The transport loop, if it applies to this segment.
    pub(crate) fn looping(&self) -> Option<LoopRange<Ticks>> {
        self.looping.map(|l| LoopRange {
            start: l.start,
            end: l.end,
        })
    }

    /// The segment's first position: `T₀` at `O₀`.
    pub(crate) fn start(&self) -> Position {
        Position {
            pass: self.first_pass(),
            tick: self.tick,
            frame: self.frame,
        }
    }

    /// The pass after `pass`, if the loop applies.
    pub(crate) fn next(&self, pass: &Pass) -> Option<Pass> {
        self.pass(pass.index.saturating_add(1))
    }

    /// The pass that is playing at output frame `frame`.
    ///
    /// A frame before the segment's start gives pass 0. A pass boundary frame belongs to
    /// the pass that begins there.
    pub(crate) fn pass_at(&self, frame: Frame) -> Pass {
        match self.looping {
            Some(l) if frame >= l.first_end => {
                let k = 1 + (frame - l.first_end) / l.pass_frames;
                self.pass(k).unwrap_or_else(|| self.first_pass())
            }
            _ => self.first_pass(),
        }
    }

    /// The first whole tick on the path whose output frame is at or after `frame`.
    ///
    /// The rules:
    /// - A frame before the segment's start is moved up to it.
    /// - If the first such tick is the loop end, the position is the loop start in the next
    ///   pass, at the jump frame.
    ///
    /// The result's frame is never before `frame`, and no whole tick lies on the path
    /// between the two.
    ///
    /// When several ticks sound at one frame, this is the **first** of them. At 48 kHz and
    /// 120 bpm, ticks 26 879 and 26 880 both sound at frame 24 000, so a snap there gives
    /// 26 879, not the beat.
    pub(crate) fn snap<M: TimeMap + ?Sized>(&self, map: &M, frame: Frame) -> Position {
        let frame = frame.max(self.frame);
        let pass = self.pass_at(frame);
        let tick = map
            .tick_at_or_after(pass.timeline_frame(frame))
            .max(pass.from);
        if pass.to.is_some_and(|to| tick >= to)
            && let Some(next) = self.next(&pass)
        {
            return Position {
                pass: next,
                tick: next.from,
                frame: next.frame,
            };
        }
        Position {
            pass,
            tick,
            frame: pass.frame_of(map, tick),
        }
    }

    /// The position at which `elapsed` transport ticks have been played.
    ///
    /// An elapsed time before the segment's start is moved up to it. An elapsed time that
    /// lands exactly on the loop end gives the loop start in the next pass.
    pub(crate) fn at_elapsed<M: TimeMap + ?Sized>(&self, map: &M, elapsed: Ticks) -> Position {
        let d = elapsed.saturating_sub(self.elapsed).max(0);
        let (pass, tick) = match self.looping {
            Some(l) if d >= l.end - self.tick => {
                let len = l.end - l.start;
                let past = d - (l.end - self.tick);
                let k = 1 + (past / len) as u64;
                let pass = self.pass(k).unwrap_or_else(|| self.first_pass());
                (pass, l.start + past % len)
            }
            _ => (self.first_pass(), self.tick.saturating_add(d)),
        };
        Position {
            pass,
            tick,
            frame: pass.frame_of(map, tick),
        }
    }

    /// Pass 0.
    fn first_pass(&self) -> Pass {
        Pass {
            index: 0,
            from: self.tick,
            to: self.looping.map(|l| l.end),
            frame: self.frame,
            elapsed: self.elapsed,
            base: self.base,
            end_frame: self.looping.map(|l| l.first_end),
        }
    }

    /// Pass `k`, or `None` for `k ≥ 1` when the loop does not apply.
    fn pass(&self, k: u64) -> Option<Pass> {
        if k == 0 {
            return Some(self.first_pass());
        }
        let l = self.looping?;
        let before = u128::from(k - 1);
        let frame = before
            .checked_mul(u128::from(l.pass_frames))
            .and_then(|x| x.checked_add(u128::from(l.first_end)))
            .map_or(Frame::MAX, sat_frame);
        let elapsed = sat_ticks(
            i128::from(self.elapsed)
                + i128::from(l.end - self.tick)
                + i128::from(k - 1) * i128::from(l.end - l.start),
        );
        Some(Pass {
            index: k,
            from: l.start,
            to: Some(l.end),
            frame,
            elapsed,
            base: l.start_base,
            end_frame: Some(frame.saturating_add(l.pass_frames)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testmap::TestMap;
    use crate::time::PPQ;

    /// 48 kHz at 120 bpm: a beat is 24 000 frames, a tick 25/28 of a frame.
    fn map() -> TestMap {
        TestMap::new(48_000, 120_000)
    }

    fn looped(from: Ticks) -> Segment {
        let range = LoopRange {
            start: PPQ,
            end: 3 * PPQ,
        };
        Segment::new(&map(), 1_000, from, 0, Some(range))
    }

    #[test]
    fn checks() {
        assert!(check_position(0).is_ok());
        assert!(check_position(MAX_TICKS).is_ok());
        assert_eq!(
            check_position(-1),
            Err(TransportError::PositionOutOfRange(-1))
        );
        let bad = |start, end| check_loop(LoopRange { start, end });
        assert!(bad(0, MIN_LOOP_TICKS).is_ok());
        assert!(bad(0, MIN_LOOP_TICKS - 1).is_err());
        assert!(bad(-1, PPQ).is_err());
        assert!(bad(0, MAX_TICKS + 1).is_err());
        assert!(bad(1, i64::MIN).is_err());
    }

    #[test]
    fn pass_frames_are_exact() {
        let s = looped(0);
        let p0 = s.start().pass;
        assert_eq!((p0.frame, p0.end_frame()), (1_000, Some(73_000)));
        let p1 = s.next(&p0).expect("loops");
        assert_eq!((p1.index, p1.from, p1.frame), (1, PPQ, 73_000));
        assert_eq!(p1.end_frame(), Some(121_000));
        assert_eq!(s.pass_at(120_999).index, 1);
        assert_eq!(s.pass_at(121_000).index, 2);
        let p1000 = s.pass_at(73_000 + 999 * 48_000);
        assert_eq!((p1000.index, p1000.frame), (1_000, 73_000 + 999 * 48_000));
        assert_eq!(p1000.elapsed, 3 * PPQ + 999 * 2 * PPQ);
        assert_eq!(p1.frame_of(&map(), 2 * PPQ), 73_000 + 24_000);
    }

    #[test]
    fn snap_finds_the_first_whole_tick() {
        let m = map();
        let s = looped(0);
        // 71 999 frames into pass 0: tick 80 638 sounds at frame ⌈80 638·25/28⌉ = 71 999.
        let p = s.snap(&m, 72_999);
        assert_eq!((p.pass.index, p.tick, p.frame), (0, 80_638, 72_999));
        // The jump frame belongs to pass 1.
        let p = s.snap(&m, 73_000);
        assert_eq!((p.pass.index, p.tick, p.frame), (1, PPQ, 73_000));
        // Before the start moves up to it.
        let p = s.snap(&m, 0);
        assert_eq!((p.tick, p.frame), (0, 1_000));
        // Between two ticks: tick 1 sounds at frame 1, tick 2 at frame 2, tick 3 at frame 3.
        let p = s.snap(&m, 1_002);
        assert_eq!((p.tick, p.frame), (2, 1_002));
    }

    #[test]
    fn snap_follows_a_tempo_change() {
        let m = TestMap::new(48_000, 120_000).with_tempo(PPQ, 60_000);
        let s = Segment::new(&m, 500, 0, 0, None);
        assert_eq!(s.start().pass.frame_of(&m, 2 * PPQ), 500 + 72_000);
        // The beat sounds at 500 + 24 000. So does the tick before it,
        // ⌈26 879 · 25/28⌉ = ⌈23 999.1⌉ = 24 000, and a snap gives the first of the two.
        assert_eq!(s.start().pass.frame_of(&m, PPQ), 24_500);
        assert_eq!(s.start().pass.frame_of(&m, PPQ - 1), 24_500);
        let p = s.snap(&m, 500 + 24_000);
        assert_eq!((p.tick, p.frame), (PPQ - 1, 24_500));
        // One frame later, the first tick is under the new tempo: ⌈d · 25/14⌉ ≥ 1 at d = 1.
        let p = s.snap(&m, 500 + 24_001);
        assert_eq!((p.tick, p.frame), (PPQ + 1, 24_502));
    }

    #[test]
    fn elapsed_maps_across_passes() {
        let m = map();
        let s = looped(0);
        let p = s.at_elapsed(&m, 3 * PPQ);
        assert_eq!((p.pass.index, p.tick, p.frame), (1, PPQ, 73_000));
        let p = s.at_elapsed(&m, 5 * PPQ + 5);
        assert_eq!((p.pass.index, p.tick), (2, PPQ + 5));
        assert_eq!(p.elapsed(), 5 * PPQ + 5);
        let p = s.at_elapsed(&m, PPQ / 2);
        assert_eq!((p.pass.index, p.tick, p.frame), (0, PPQ / 2, 13_000));
    }

    #[test]
    fn a_loop_behind_the_start_is_ignored() {
        let s = looped(3 * PPQ);
        assert_eq!(s.looping(), None);
        assert_eq!(s.start().pass.end_frame(), None);
        assert!(s.next(&s.start().pass).is_none());
        let s = looped(2 * PPQ);
        assert!(s.looping().is_some());
        assert_eq!(s.start().pass.end_frame(), Some(1_000 + 24_000));
    }

    #[test]
    fn a_new_segment_on_the_path_keeps_its_frames() {
        let m = map();
        let s = looped(0);
        let at = s.snap(&m, 90_001);
        let t = Segment::new(&m, at.frame, at.tick, at.elapsed(), s.looping());
        for f in [90_001, 100_000, 121_000, 500_000] {
            let (a, b) = (s.snap(&m, f), t.snap(&m, f));
            assert_eq!(
                (a.tick, a.frame, a.elapsed()),
                (b.tick, b.frame, b.elapsed())
            );
        }
    }
}
