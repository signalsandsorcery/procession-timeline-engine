//! Where a region is in its source at each moment, and automation values.
//!
//! # Region-relative time
//!
//! **Tick content** (notes and automation) is positioned by `r`, the ticks since the region
//! began:
//! - for a placed region, `r = t − start` on the timeline;
//! - for a launched clip, `r` is the elapsed transport ticks since its launch.
//!
//! **Unwarped audio** is positioned by `d`, the output frames since the region began on the
//! timeline map's frame scale:
//! - for a placed region, `d = F(t) − F(start)`;
//! - for a launched clip, `d` is the output frames since its launch.
//!
//! This is what playing continuously from the region's start gives. Chase and every
//! restart use it, so they always agree with playback.
//!
//! # Inner loop passes
//!
//! For a window with offset `o` and loop `[a, b)`:
//! - **Pass 0** plays source `[o, b)` over `r ∈ [0, b − o)`.
//! - **Pass `j ≥ 1`** plays `[a, b)` from `r = (b − o) + (j − 1)(b − a)`.
//!
//! Without a loop there is one pass, playing `[o, ∞)`. The region's length cuts every pass
//! short.
//!
//! # The note rule
//!
//! A note sounds in a pass only if its start lies in the pass's source range, and before
//! the region's end. It ends at the earliest of its own end, the pass's end and the
//! region's end. So a note is never started part-way through. A note held across a wrap is
//! ended at the wrap and is not carried into the next pass.

use crate::event::SourceFrame;
use crate::math;
use crate::model::{Curve, LoopRange, Point, Window};
use crate::time::{Frame, Ticks};

/// One inner pass of a tick-content window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct InnerPass {
    /// 0 for the pass from the offset, then 1, 2, … for each loop pass.
    pub index: u64,
    /// The region-relative tick at which the pass begins.
    pub rel_start: Ticks,
    /// The source tick at which the pass begins.
    pub src_start: Ticks,
    /// The source tick at which the pass wraps (the loop end), or `None` without a loop.
    pub src_end: Option<Ticks>,
}

impl InnerPass {
    /// The region-relative tick of source tick `s` in this pass.
    pub(crate) fn rel_of(&self, s: Ticks) -> Ticks {
        self.rel_start + (s - self.src_start)
    }

    /// The source tick of region-relative tick `r` in this pass.
    pub(crate) fn src_of(&self, r: Ticks) -> Ticks {
        self.src_start + (r - self.rel_start)
    }

    /// The region-relative tick at which this pass wraps, if it does.
    pub(crate) fn rel_end(&self) -> Option<Ticks> {
        self.src_end.map(|e| self.rel_of(e))
    }

    /// Where a note sounds in this pass, as region-relative `(on, off)`, or `None` if it
    /// does not sound here.
    ///
    /// The arguments:
    /// - `start` and `end` are the note's own source span;
    /// - `len` is the region's length, or `None` for a clip that runs until stopped.
    ///
    /// The result always has `on < off`.
    pub(crate) fn note_span(
        &self,
        start: Ticks,
        end: Ticks,
        len: Option<Ticks>,
    ) -> Option<(Ticks, Ticks)> {
        if start < self.src_start || self.src_end.is_some_and(|e| start >= e) {
            return None;
        }
        let on = self.rel_of(start);
        if len.is_some_and(|l| on >= l) {
            return None;
        }
        let mut off = self.rel_of(end);
        if let Some(e) = self.rel_end() {
            off = off.min(e);
        }
        if let Some(l) = len {
            off = off.min(l);
        }
        debug_assert!(on < off);
        Some((on, off))
    }
}

/// The geometry of a tick-content window (notes or automation).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TickGeom {
    offset: Ticks,
    looping: Option<LoopRange<Ticks>>,
}

impl TickGeom {
    /// The geometry of a validated window.
    pub(crate) fn new(window: Window<Ticks>) -> Self {
        Self {
            offset: window.offset,
            looping: window.looping,
        }
    }

    /// Inner pass `j`, or `None` for `j ≥ 1` without a loop.
    fn pass(&self, j: u64) -> Option<InnerPass> {
        match self.looping {
            None if j == 0 => Some(InnerPass {
                index: 0,
                rel_start: 0,
                src_start: self.offset,
                src_end: None,
            }),
            None => None,
            Some(l) if j == 0 => Some(InnerPass {
                index: 0,
                rel_start: 0,
                src_start: self.offset,
                src_end: Some(l.end),
            }),
            Some(l) => {
                let len = i128::from(l.end - l.start);
                let rel = i128::from(l.end - self.offset) + i128::from(j - 1) * len;
                Some(InnerPass {
                    index: j,
                    rel_start: Ticks::try_from(rel).unwrap_or(Ticks::MAX),
                    src_start: l.start,
                    src_end: Some(l.end),
                })
            }
        }
    }

    /// The inner pass containing region-relative tick `r ≥ 0`.
    pub(crate) fn pass_at(&self, r: Ticks) -> InnerPass {
        debug_assert!(r >= 0, "negative region-relative position");
        let j = match self.looping {
            Some(l) if r >= l.end - self.offset => {
                1 + ((r - (l.end - self.offset)) / (l.end - l.start)) as u64
            }
            _ => 0,
        };
        self.pass(j).unwrap_or(InnerPass {
            index: 0,
            rel_start: 0,
            src_start: self.offset,
            src_end: None,
        })
    }

    /// The inner pass after `pass`, if the window loops.
    pub(crate) fn next(&self, pass: &InnerPass) -> Option<InnerPass> {
        self.pass(pass.index.saturating_add(1))
    }

    /// The source tick at region-relative tick `r ≥ 0`.
    #[cfg(test)]
    pub(crate) fn source_at(&self, r: Ticks) -> Ticks {
        self.pass_at(r).src_of(r)
    }

    /// The source tick approached from just before region-relative tick `r ≥ 1`.
    ///
    /// At a wrap this is the loop end, not the loop start. It gives the value an automation
    /// region leaves behind at its end.
    pub(crate) fn source_before(&self, r: Ticks) -> Ticks {
        debug_assert!(r >= 1, "nothing lies before the region's start");
        self.pass_at(r - 1).src_of(r)
    }
}

/// The geometry of an unwarped audio window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AudioGeom {
    offset: u64,
    looping: Option<LoopRange<u64>>,
    /// The sound's native rate.
    src_rate: u128,
    /// The output rate.
    out_rate: u128,
}

impl AudioGeom {
    /// The geometry of a validated window, for a sound at `src_rate` played at `out_rate`.
    pub(crate) fn new(window: Window<u64>, src_rate: u32, out_rate: u32) -> Self {
        debug_assert!(src_rate > 0 && out_rate > 0);
        Self {
            offset: window.offset,
            looping: window.looping,
            src_rate: u128::from(src_rate),
            out_rate: u128::from(out_rate),
        }
    }

    /// The exact source position `d` output frames after the region began, rounded down
    /// to 32.32.
    ///
    /// Unwrapped, it is `o + d · src_rate / out_rate`. Past the loop end it is folded back
    /// into `[a, b)`.
    pub(crate) fn source_at(&self, d: Frame) -> SourceFrame {
        let out = self.out_rate;
        // Position · out_rate, exactly.
        let mut n = u128::from(self.offset) * out + u128::from(d) * self.src_rate;
        if let Some(l) = self.looping {
            let (a, b) = (u128::from(l.start) * out, u128::from(l.end) * out);
            if n >= b {
                n = a + (n - a) % (b - a);
            }
        }
        SourceFrame::from_fraction(n, out)
    }

    /// The output frame offset `d` of wrap `k`.
    ///
    /// This is the first whole frame at or after the moment the unwrapped source position
    /// reaches `b + k(b − a)`. It is `None` without a loop.
    fn wrap(&self, k: u64) -> Option<Frame> {
        let l = self.looping?;
        let reach = u128::from(k)
            .checked_mul(u128::from(l.end - l.start))
            .and_then(|x| x.checked_add(u128::from(l.end - self.offset)))
            .and_then(|x| x.checked_mul(self.out_rate));
        Some(reach.map_or(Frame::MAX, |x| {
            Frame::try_from(x.div_ceil(self.src_rate)).unwrap_or(Frame::MAX)
        }))
    }

    /// The first wrap strictly after `d`, as `(k, d_k)`, or `None` without a loop.
    ///
    /// A region entered exactly at a wrap reports the wrapped position in its start, so
    /// that wrap is not repeated.
    pub(crate) fn next_wrap_after(&self, d: Frame) -> Option<(u64, Frame)> {
        let l = self.looping?;
        // d_k > d  ⇔  ((b − o) + k(b − a))·out > d·src.
        let played = u128::from(d) * self.src_rate;
        let first = u128::from(l.end - self.offset) * self.out_rate;
        let k = if played < first {
            0
        } else {
            let per = u128::from(l.end - l.start) * self.out_rate;
            u64::try_from((played - first) / per + 1).unwrap_or(u64::MAX)
        };
        self.wrap(k).map(|f| (k, f))
    }
}

/// A stretch of automation along which the value moves on one curve.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Run {
    /// The value at the run's start.
    pub value: f32,
    /// The source tick at which the run ends: the next point or the given limit.
    pub until: Ticks,
    /// The value approached at `until` from before it.
    pub to: f32,
    /// How the value moves. [`Curve::Hold`] means it does not.
    pub shape: Curve,
}

/// The value on the segment from point `i` towards point `i + 1`, at `s`.
///
/// `s` lies in `[points[i].at, points[i + 1].at]`. At the far end it gives the value
/// approached from before, which for [`Curve::Hold`] is still `points[i]`'s value.
fn on_segment(points: &[Point], i: usize, s: Ticks) -> f32 {
    let p = points[i];
    let Some(n) = points.get(i + 1) else {
        return p.value;
    };
    match p.curve {
        Curve::Hold => p.value,
        Curve::Linear | Curve::Exponential => math::interpolate(
            p.curve == Curve::Exponential,
            p.value,
            n.value,
            (s - p.at).max(0) as u64,
            (n.at - p.at) as u64,
        ),
    }
}

/// The automation value at source tick `s`.
///
/// It holds at the first point's value before the first point, and at the last point's
/// value after the last. `points` is validated and never empty.
#[cfg(test)]
pub(crate) fn value_at(points: &[Point], s: Ticks) -> f32 {
    match points.partition_point(|p| p.at <= s) {
        0 => points[0].value,
        c => on_segment(points, c - 1, s),
    }
}

/// The automation value approached at source tick `s` from just before it.
///
/// It differs from [`value_at`] only at a point that ends a held segment.
pub(crate) fn value_before(points: &[Point], s: Ticks) -> f32 {
    match points.partition_point(|p| p.at < s) {
        0 => points[0].value,
        c => on_segment(points, c - 1, s),
    }
}

/// The run of automation starting at source tick `s`, ending at the next point or at
/// `limit`, whichever comes first. `limit` must be after `s`.
pub(crate) fn run(points: &[Point], s: Ticks, limit: Ticks) -> Run {
    debug_assert!(limit > s, "empty automation run");
    let c = points.partition_point(|p| p.at <= s);
    if c == 0 {
        let v = points[0].value;
        return Run {
            value: v,
            until: limit.min(points[0].at),
            to: v,
            shape: Curve::Hold,
        };
    }
    let i = c - 1;
    let p = points[i];
    match points.get(i + 1) {
        None => Run {
            value: p.value,
            until: limit,
            to: p.value,
            shape: Curve::Hold,
        },
        Some(n) => {
            let until = limit.min(n.at);
            Run {
                value: on_segment(points, i, s),
                until,
                to: on_segment(points, i, until),
                shape: p.curve,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Offset 10, loop [20, 50).
    fn geom() -> TickGeom {
        TickGeom::new(Window::looped(10, 20, 50))
    }

    #[test]
    fn inner_passes() {
        let g = geom();
        let p0 = g.pass_at(39);
        assert_eq!(
            (p0.index, p0.rel_start, p0.src_start, p0.src_end),
            (0, 0, 10, Some(50))
        );
        assert_eq!(p0.rel_end(), Some(40));
        let p1 = g.pass_at(40);
        assert_eq!((p1.index, p1.rel_start, p1.src_start), (1, 40, 20));
        assert_eq!(g.next(&p0), Some(p1));
        assert_eq!(g.pass_at(70).index, 2);
        assert_eq!(g.source_at(45), 25);
        assert_eq!(g.source_at(40), 20);
        assert_eq!(g.source_before(40), 50);
        let plain = TickGeom::new(Window::at(7));
        assert_eq!(plain.source_at(1_000), 1_007);
        assert_eq!(plain.next(&plain.pass_at(0)), None);
    }

    #[test]
    fn notes_follow_the_rule() {
        let g = geom();
        let p0 = g.pass_at(0);
        let p1 = g.pass_at(40);
        // Held across the wrap: ended at the wrap.
        assert_eq!(p0.note_span(45, 60, Some(100)), Some((35, 40)));
        // Before the loop start in a later pass: never started.
        assert_eq!(p1.note_span(15, 30, Some(100)), None);
        // Before the offset in pass 0: never started.
        assert_eq!(p0.note_span(5, 30, Some(100)), None);
        assert_eq!(p1.note_span(25, 30, Some(100)), Some((45, 50)));
        // Cut by the region's end, or past it.
        assert_eq!(p1.note_span(25, 30, Some(47)), Some((45, 47)));
        assert_eq!(p1.note_span(25, 30, Some(45)), None);
        // A clip without a length.
        assert_eq!(p1.note_span(25, 30, None), Some((45, 50)));
    }

    #[test]
    fn audio_at_the_output_rate_is_exact() {
        let g = AudioGeom::new(Window::looped(5, 10, 20), 48_000, 48_000);
        assert_eq!(g.source_at(0), SourceFrame::from_whole(5));
        assert_eq!(g.next_wrap_after(0), Some((0, 15)));
        assert_eq!(g.next_wrap_after(14), Some((0, 15)));
        assert_eq!(g.source_at(15), SourceFrame::from_whole(10));
        assert_eq!(g.next_wrap_after(15), Some((1, 25)));
        assert_eq!(g.source_at(24), SourceFrame::from_whole(19));
        assert_eq!(g.source_at(25), SourceFrame::from_whole(10));
        let plain = AudioGeom::new(Window::at(3), 48_000, 48_000);
        assert_eq!(plain.next_wrap_after(0), None);
        assert_eq!(
            plain.source_at(1_000_000),
            SourceFrame::from_whole(1_000_003)
        );
    }

    #[test]
    fn audio_at_another_rate_wraps_on_the_next_frame() {
        // A 44.1 kHz sound at 48 kHz, loop [100, 200) from 0.
        let g = AudioGeom::new(Window::looped(0, 100, 200), 44_100, 48_000);
        // ⌈200 · 48 000 / 44 100⌉ = ⌈217.69⌉ = 218.
        assert_eq!(g.next_wrap_after(0), Some((0, 218)));
        assert_eq!(g.next_wrap_after(217), Some((0, 218)));
        // 218 · 44 100 / 48 000 = 200.2875, folded to 100.2875 = 100 + 23/80.
        assert_eq!(
            g.source_at(218),
            SourceFrame {
                whole: 100,
                frac: 1_234_803_097
            }
        );
        // ⌈300 · 48 000 / 44 100⌉ = ⌈326.53⌉ = 327.
        assert_eq!(g.next_wrap_after(218), Some((1, 327)));
        assert_eq!(g.source_at(217).whole, 199);
    }

    #[test]
    fn automation_values_and_runs() {
        let pts = [
            Point::new(10, 1.0, Curve::Exponential),
            Point::new(110, 4.0, Curve::Hold),
            Point::new(200, 0.5, Curve::Linear),
            Point::new(300, 1.5, Curve::Hold),
        ];
        assert_eq!(value_at(&pts, 0), 1.0);
        assert_eq!(value_at(&pts, 60), 2.0);
        assert_eq!(value_before(&pts, 110), 4.0);
        assert_eq!(value_before(&pts, 200), 4.0);
        assert_eq!(value_at(&pts, 200), 0.5);
        assert_eq!(value_at(&pts, 250), 1.0);
        assert_eq!(value_at(&pts, 1_000), 1.5);

        let r = run(&pts, 0, 1_000);
        assert_eq!(
            (r.value, r.until, r.to, r.shape),
            (1.0, 10, 1.0, Curve::Hold)
        );
        let r = run(&pts, 10, 60);
        assert_eq!(
            (r.value, r.until, r.to, r.shape),
            (1.0, 60, 2.0, Curve::Exponential)
        );
        let r = run(&pts, 60, 1_000);
        assert_eq!((r.value, r.until, r.to), (2.0, 110, 4.0));
        let r = run(&pts, 110, 1_000);
        assert_eq!(
            (r.value, r.until, r.to, r.shape),
            (4.0, 200, 4.0, Curve::Hold)
        );
        let r = run(&pts, 250, 1_000);
        assert_eq!(
            (r.value, r.until, r.to, r.shape),
            (1.0, 300, 1.5, Curve::Linear)
        );
        let r = run(&pts, 300, 1_000);
        assert_eq!(
            (r.value, r.until, r.to, r.shape),
            (1.5, 1_000, 1.5, Curve::Hold)
        );
    }
}
