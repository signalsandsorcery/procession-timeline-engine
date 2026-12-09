//! Musical time, output time, and the tempo-map trait this crate is written against.
//!
//! # Choices
//!
//! **Ticks are `i64` at [`PPQ`] = 26 880 per quarter note.**
//! - 26 880 = 960 × 28 = 2⁸ · 3 · 5 · 7.
//!   - Binary divisions down to a 1/1024 note are whole ticks.
//!   - So are triplets, quintuplets and septuplets.
//!   - Every common MIDI file resolution that divides 26 880 (96, 192, 240, 384, 480,
//!     960) converts exactly.
//! - At 120 bpm and 48 kHz a tick is 25/28 of a frame. A change snapped to the next whole
//!   tick is therefore delayed by less than one frame at usual tempi and rates, and by a
//!   few frames at the extremes (192 kHz, 30 bpm).
//! - Ticks are signed so that differences need no casts. Negative positions are refused in
//!   this version.
//!
//! **Frames are `u64`.** Output time only goes forward.
//!
//! **Rounding.** An event at a tick sounds at the first frame at or after its exact time:
//! - an event never sounds early;
//! - tick 0 is frame 0;
//! - the map is monotone.
//!
//! The reference rule is given on [`TimeMap::frame_at`]. An implementation that follows it
//! produces exactly the frames this crate's tests expect.

use std::num::NonZeroU32;

/// A position or length in musical time, in whole ticks at [`PPQ`] ticks per quarter note.
pub type Ticks = i64;

/// An output frame: the audio engine's monotonic sample counter.
pub type Frame = u64;

/// Ticks per quarter note: 26 880 = 960 × 28 = 2⁸ · 3 · 5 · 7.
pub const PPQ: Ticks = 26_880;

/// The shortest transport loop accepted: a 64th note.
pub const MIN_LOOP_TICKS: Ticks = PPQ / 16;

/// The largest position, length or source offset accepted: 2⁵⁰ ticks or source frames.
pub const MAX_TICKS: Ticks = 1 << 50;

/// A musical grid on which launches and stops are quantised.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Grid {
    /// Every beat of the meter in effect. A beat is one note of the meter's denominator.
    Beat,
    /// Every bar of the meter in effect.
    Bar,
    /// Every `n`th bar, counted from the last meter change at or before the position.
    /// A meter change is always bar 0, and so always a boundary.
    Bars(NonZeroU32),
}

/// When a launch or a stop takes effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Quantise {
    /// At the request's `earliest` frame, moved up to the next whole tick.
    Immediate,
    /// At the next boundary of a grid.
    Grid(Grid),
}

/// The tempo and meter map: everything this crate needs from musical time.
///
/// It is implemented for `orrery_time::TempoMap`, and by [`crate::TestMap`] for tests.
/// The crate calls it from the control thread only.
///
/// # Contract
///
/// Every method must be deterministic: the same input always gives the same output. The
/// crate calls [`TimeMap::frame_at`] only with ticks `≥ 0`.
///
/// # Reference rule
///
/// This is the rule the crate's tests and [`crate::TestMap`] follow. Tempo is held as a
/// whole number of thousandths of a beat per minute, so every conversion is an exact
/// rational. For tempo pieces starting at ticks `t₀ = 0 < t₁ < …`, with tempo `mᵢ`
/// (thousandths of a bpm) and sample rate `fs`:
///
/// ```text
/// frame_at(t) = Fᵢ + ⌈(t − tᵢ) · fs · 60 000 / (mᵢ · PPQ)⌉     for tᵢ ≤ t < tᵢ₊₁
/// F₀ = 0,  Fᵢ₊₁ = frame_at(tᵢ₊₁) evaluated with piece i
/// ```
///
/// Each piece is anchored at the rounded frame of its first tick, so rounding never
/// accumulates within a piece. An implementation holding tempo as a float must round it to
/// thousandths of a bpm to meet this rule exactly.
pub trait TimeMap: Send + Sync {
    /// The output sample rate, in frames per second. Never zero.
    fn sample_rate(&self) -> u32;

    /// The frame at which tick `tick` sounds, for `tick ≥ 0`.
    ///
    /// Requirements:
    /// - tick 0 is frame 0;
    /// - the result never decreases as `tick` grows;
    /// - between consecutive tempo changes it is the rounded-up linear function given in
    ///   the trait's reference rule.
    fn frame_at(&self, tick: Ticks) -> Frame;

    /// The least tick `t ≥ 0` with `frame_at(t) ≥ frame`.
    ///
    /// With [`TimeMap::frame_at`] this forms a Galois connection: `frame_at(t) ≥ f` exactly
    /// when `t ≥ tick_at_or_after(f)`.
    fn tick_at_or_after(&self, frame: Frame) -> Ticks;

    /// The least tick strictly after `after` at which the tempo changes, if any.
    fn next_tempo_change(&self, after: Ticks) -> Option<Ticks>;

    /// The least grid boundary strictly after `after`.
    ///
    /// **Defining the boundaries.**
    /// - The meter in effect at a tick is the last meter change at or before it. There is
    ///   always one at tick 0.
    /// - For a change at tick `c` with step `s` (a beat, a bar, or `n` bars of that meter),
    ///   the boundaries are `c + k·s`, for `k ≥ 0`, up to the next meter change.
    /// - Every meter change is itself a boundary.
    ///
    /// `after` may be `-1`, which asks for the first boundary at or after tick 0 (that is,
    /// 0).
    fn next_grid(&self, after: Ticks, grid: Grid) -> Ticks;
}
