//! A complete in-crate implementation of [`TimeMap`], following its reference rule exactly.

use crate::time::{Frame, Grid, PPQ, Ticks, TimeMap};

/// A tempo and meter map with constant tempo, tempo changes and meter changes at given ticks.
///
/// This implements [`TimeMap`]'s reference rule exactly. Use it in tests and examples; an
/// application uses `orrery_time::TempoMap`, which gives the same frames.
///
/// Tempo is given in thousandths of a beat per minute, so 120 bpm is `120_000`.
///
/// # Panics
///
/// The builder methods panic in any of these cases:
/// - a tempo or rate of zero;
/// - changes added out of order;
/// - a meter denominator that is not a power of two dividing 4 × [`PPQ`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TestMap {
    sample_rate: u32,
    tempos: Vec<TempoPiece>,
    meters: Vec<MeterPiece>,
}

/// A run of constant tempo: frames per tick are `num / den`.
///
/// Both terms fit in 48 bits: `num ≤ (2³² − 1) · 60 000` and `den ≤ (2³² − 1) · PPQ`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TempoPiece {
    tick: Ticks,
    frame: Frame,
    num: u64,
    den: u64,
}

/// A meter section: its first tick, its beat and its bar, in ticks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MeterPiece {
    tick: Ticks,
    beat: Ticks,
    bar: Ticks,
}

impl TestMap {
    /// A map at a constant tempo, in 4/4.
    ///
    /// `millibpm` is in thousandths of a beat per minute.
    pub fn new(sample_rate: u32, millibpm: u32) -> Self {
        assert!(sample_rate > 0, "sample rate must be positive");
        assert!(millibpm > 0, "tempo must be positive");
        let (num, den) = rate(sample_rate, millibpm);
        Self {
            sample_rate,
            tempos: vec![TempoPiece {
                tick: 0,
                frame: 0,
                num,
                den,
            }],
            meters: vec![MeterPiece {
                tick: 0,
                beat: PPQ,
                bar: 4 * PPQ,
            }],
        }
    }

    /// Adds a tempo change at tick `at`.
    ///
    /// Tempo changes must be added in increasing tick order, after tick 0.
    pub fn with_tempo(mut self, at: Ticks, millibpm: u32) -> Self {
        assert!(millibpm > 0, "tempo must be positive");
        let last = *self.tempos.last().expect("a map always has a first tempo");
        assert!(
            at > last.tick,
            "tempo changes must be added in increasing tick order"
        );
        let frame = last.frame + ceil_mul(at - last.tick, last.num, last.den);
        let (num, den) = rate(self.sample_rate, millibpm);
        self.tempos.push(TempoPiece {
            tick: at,
            frame,
            num,
            den,
        });
        self
    }

    /// Adds a meter change at tick `at`.
    ///
    /// At tick 0 it replaces the default 4/4. Other changes must be added in increasing tick
    /// order.
    pub fn with_meter(mut self, at: Ticks, numerator: u32, denominator: u32) -> Self {
        assert!(numerator > 0, "meter numerator must be positive");
        assert!(
            denominator.is_power_of_two() && (4 * PPQ) % Ticks::from(denominator) == 0,
            "meter denominator must be a power of two dividing 4 × PPQ"
        );
        let beat = 4 * PPQ / Ticks::from(denominator);
        let piece = MeterPiece {
            tick: at,
            beat,
            bar: beat * Ticks::from(numerator),
        };
        let last = *self.meters.last().expect("a map always has a first meter");
        if at == 0 && last.tick == 0 && self.meters.len() == 1 {
            self.meters[0] = piece;
        } else {
            assert!(
                at > last.tick,
                "meter changes must be added in increasing tick order"
            );
            self.meters.push(piece);
        }
        self
    }
}

/// Frames per tick as an exact fraction: `fs · 60 000 / (millibpm · PPQ)`.
fn rate(sample_rate: u32, millibpm: u32) -> (u64, u64) {
    (
        u64::from(sample_rate) * 60_000,
        u64::from(millibpm) * PPQ as u64,
    )
}

/// `⌈d · num / den⌉` for `d ≥ 0`.
///
/// It uses one 64-bit division when the product fits in 64 bits, as it does for any span
/// shorter than about 1.8 hours at 48 kHz. Otherwise it falls back to 128 bits. Both paths
/// are exact, so the result is the same.
fn ceil_mul(d: Ticks, num: u64, den: u64) -> Frame {
    let d = d.max(0) as u64;
    match d.checked_mul(num) {
        Some(p) => p.div_ceil(den),
        None => (u128::from(d) * u128::from(num)).div_ceil(u128::from(den)) as Frame,
    }
}

impl TimeMap for TestMap {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn frame_at(&self, tick: Ticks) -> Frame {
        let t = tick.max(0);
        let i = self.tempos.partition_point(|p| p.tick <= t) - 1;
        let p = self.tempos[i];
        p.frame + ceil_mul(t - p.tick, p.num, p.den)
    }

    fn tick_at_or_after(&self, frame: Frame) -> Ticks {
        if frame == 0 {
            return 0;
        }
        let i = self.tempos.partition_point(|p| p.frame < frame) - 1;
        let p = self.tempos[i];
        let g1 = frame - p.frame - 1;
        // Least d with ⌈d·num/den⌉ ≥ g is ⌊(g − 1)·den / num⌋ + 1. The 64-bit path and the
        // 128-bit path give the same low 64 bits.
        let q = match g1.checked_mul(p.den) {
            Some(x) => x / p.num,
            None => (u128::from(g1) * u128::from(p.den) / u128::from(p.num)) as u64,
        };
        p.tick + q as Ticks + 1
    }

    fn next_tempo_change(&self, after: Ticks) -> Option<Ticks> {
        let i = self.tempos.partition_point(|p| p.tick <= after);
        self.tempos.get(i).map(|p| p.tick)
    }

    fn next_grid(&self, after: Ticks, grid: Grid) -> Ticks {
        if after < 0 {
            return 0;
        }
        let i = self.meters.partition_point(|m| m.tick <= after) - 1;
        let m = self.meters[i];
        let step = match grid {
            Grid::Beat => m.beat,
            Grid::Bar => m.bar,
            Grid::Bars(n) => m.bar * Ticks::from(n.get()),
        };
        let candidate = m.tick + ((after - m.tick) / step + 1) * step;
        match self.meters.get(i + 1) {
            Some(next) if next.tick <= candidate => next.tick,
            _ => candidate,
        }
    }
}
