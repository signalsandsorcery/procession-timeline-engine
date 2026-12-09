//! The ignored speed tests.
//!
//! Run with `cargo test --release --test speed -- --ignored --nocapture`.
//!
//! The reference machine is an Intel Core i7-7700, using one core. The targets, accepted in
//! review:
//!
//! | Case | Target |
//! |---|---|
//! | Dense: 100 lanes × 1 000 notes, all in one second (about 200 000 events) | ≤ 20 ms |
//! | Sparse: the same notes over 5 minutes, compiling one minute | ≤ 0.5 ms per second |
//! | Seek, then compile through the burst | ≤ 0.2 ms on average |
//! | Chase at a random position | ≤ 0.2 ms on average |
//! | The dense second compiled in 10 ms spans | within 1.2× of a single call |
//!
//! Each figure is the best of several runs. In a debug build the figures are printed but not
//! checked.

use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};

use procession::{
    Caps, Chase, Config, Frame, Lane, LaneId, LaneKind, Note, NoteId, PPQ, Plan, Region, RegionId,
    Sequencer, Source, TestMap, Ticks, Timeline, Window,
};

const RATE: u32 = 48_000;
const SECOND: Frame = 48_000;
const LANES: u32 = 100;
const NOTES: u32 = 1_000;
const RUNS: usize = 5;

/// 100 lanes, each with one region of `beats` beats holding 1 000 evenly spaced notes.
fn timeline(beats: Ticks) -> Timeline {
    let len = beats * PPQ;
    let gap = len / Ticks::from(NOTES);
    let lanes = (0..LANES)
        .map(|l| {
            let notes = (0..NOTES)
                .map(|i| {
                    let start = len * Ticks::from(i) / Ticks::from(NOTES);
                    Note::new(NoteId(i), start, (gap / 2).max(1), (i % 128) as u8, 40_000)
                })
                .collect();
            let source = Source::Notes {
                notes,
                len,
                window: Window::at(0),
            };
            let region = Region::new(RegionId(l), 0, len, source);
            Lane::new(LaneId(l), LaneKind::Notes).with_region(region)
        })
        .collect();
    Timeline {
        lanes,
        ..Timeline::default()
    }
}

/// A sequencer at 120 bpm playing `tl` from frame 0.
fn ready(tl: &Timeline) -> Sequencer<TestMap> {
    let config = Config::defaults(RATE, 256, Caps::fitting(tl));
    let map = Arc::new(TestMap::new(RATE, 120_000));
    let mut seq = Sequencer::new(config, map).expect("valid config");
    seq.set_timeline(tl, 0).expect("valid timeline");
    seq.play(0).expect("plays");
    seq
}

/// Compiles up to `until` in spans of `span` frames, and returns the number of events.
fn compile_to(seq: &mut Sequencer<TestMap>, until: Frame, span: Frame, plan: &mut Plan) -> usize {
    let mut count = 0;
    let mut at = seq.compiled_until();
    while at < until {
        at = at.saturating_add(span).min(until);
        loop {
            plan.clear();
            let c = seq.compile(at, plan).expect("compiles");
            count += plan.len();
            if c.complete {
                break;
            }
        }
    }
    black_box(count)
}

fn best(mut run: impl FnMut() -> Duration) -> Duration {
    (0..RUNS).map(|_| run()).min().expect("at least one run")
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn check(name: &str, got_ms: f64, target_ms: f64) {
    eprintln!("{name}: {got_ms:.3} ms (target ≤ {target_ms} ms)");
    if cfg!(debug_assertions) {
        eprintln!("  (debug build: not checked)");
    } else {
        assert!(
            got_ms <= target_ms,
            "{name}: {got_ms:.3} ms is over {target_ms} ms"
        );
    }
}

/// A small deterministic generator, so that positions are the same on every run.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

#[test]
#[ignore = "speed test; run in release with --ignored"]
fn dense_second() {
    let tl = timeline(2);
    let mut plan = Plan::with_capacity(4096);
    let mut events = 0;
    let single = best(|| {
        let mut seq = ready(&tl);
        let t = Instant::now();
        events = compile_to(&mut seq, SECOND, SECOND, &mut plan);
        t.elapsed()
    });
    assert!(
        events >= 200_000,
        "expected about 200 000 events, got {events}"
    );
    eprintln!("dense second: {events} events");
    check("dense second, one call", ms(single), 20.0);

    let spans = best(|| {
        let mut seq = ready(&tl);
        let t = Instant::now();
        compile_to(&mut seq, SECOND, SECOND / 100, &mut plan);
        t.elapsed()
    });
    let ratio = spans.as_secs_f64() / single.as_secs_f64();
    eprintln!(
        "dense second, 10 ms spans: {:.3} ms, {ratio:.2}× one call",
        ms(spans)
    );
    if !cfg!(debug_assertions) {
        assert!(ratio <= 1.2, "10 ms spans cost {ratio:.2}× one call");
    }
}

#[test]
#[ignore = "speed test; run in release with --ignored"]
fn sparse_minute() {
    let tl = timeline(600);
    let mut plan = Plan::with_capacity(4096);
    let minute = best(|| {
        let mut seq = ready(&tl);
        let t = Instant::now();
        compile_to(&mut seq, 60 * SECOND, SECOND / 40, &mut plan);
        t.elapsed()
    });
    check("sparse, per second compiled", ms(minute) / 60.0, 0.5);
}

#[test]
#[ignore = "speed test; run in release with --ignored"]
fn seek_and_chase() {
    const POSITIONS: u32 = 200;
    let tl = timeline(600);
    let len = (600 * PPQ) as u64;
    let mut plan = Plan::with_capacity(4096);

    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut seq = ready(&tl);
    let mut now: Frame = 0;
    let mut total = Duration::ZERO;
    for _ in 0..POSITIONS {
        now += SECOND;
        compile_to(&mut seq, now, SECOND, &mut plan);
        let to = rng.below(len) as Ticks;
        let t = Instant::now();
        seq.seek(to, now).expect("seeks");
        compile_to(&mut seq, now + 256, 256, &mut plan);
        total += t.elapsed();
    }
    check(
        "seek and compile the burst, average",
        ms(total) / f64::from(POSITIONS),
        0.2,
    );

    let mut chase = Chase::with_caps(&Caps::fitting(&tl));
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    let chases = best(|| {
        let t = Instant::now();
        for _ in 0..POSITIONS {
            seq.chase(rng.below(len) as Ticks, &mut chase);
            black_box(chase.notes().len());
        }
        t.elapsed()
    });
    check("chase, average", ms(chases) / f64::from(POSITIONS), 0.2);
}
