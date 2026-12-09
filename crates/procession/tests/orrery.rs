//! `orrery_time::TempoMap` and [`TestMap`] are the same map: every [`TimeMap`] function agrees over random maps, and a
//! sequencer compiles the same events with either.

use orrery_time as o;
use procession::{
    Caps, Config, Grid, Lane, LaneId, LaneKind, Note, NoteId, PPQ, Plan, Region, RegionId,
    Sequencer, Source, TestMap, TimeMap, Timeline, Window,
};
use std::num::NonZeroU32;
use std::sync::Arc;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// The same random map, twice. Tempo changes may repeat the tempo before them; meter changes fall anywhere.
fn maps(r: &mut Rng) -> (TestMap, o::TempoMap, i64) {
    let rates = [44_100u32, 48_000, 88_200, 96_000, 192_000, 22_050, 8_000, 1];
    let fs = rates[r.below(rates.len() as u64) as usize];
    let m0 = 1_000 + r.below(998_001) as u32;
    let mut t = TestMap::new(fs, m0);
    let mut tempos = vec![o::TempoChange::new(0, m0)];
    let mut meters = vec![o::MeterChange::new(0, 4, 4)];
    let mut at = 0i64;
    for _ in 0..r.below(6) {
        at += 1 + r.below(8 * PPQ as u64) as i64;
        let m = if r.below(4) == 0 {
            tempos.last().expect("one at least").milli_bpm
        } else {
            1_000 + r.below(998_001) as u32
        };
        t = t.with_tempo(at, m);
        tempos.push(o::TempoChange::new(at, m));
    }
    let mut mat = 0i64;
    for _ in 0..r.below(4) {
        mat += 1 + r.below(12 * PPQ as u64) as i64;
        let n = 1 + r.below(15) as u16;
        let d = 1u16 << r.below(11);
        t = t.with_meter(mat, u32::from(n), u32::from(d));
        meters.push(o::MeterChange::new(mat, n, d));
    }
    let m = o::TempoMap::new(fs, &tempos, &meters).expect("a valid map");
    (t, m, at.max(mat) + 16 * PPQ)
}

#[test]
fn every_function_agrees_on_random_maps() {
    let mut r = Rng(0x9E37_79B9_7F4A_7C15);
    for _ in 0..2_000 {
        let (t, m, span) = maps(&mut r);
        assert_eq!(t.sample_rate(), TimeMap::sample_rate(&m));
        for _ in 0..100 {
            let tick = r.below(span as u64) as i64;
            assert_eq!(
                t.frame_at(tick),
                TimeMap::frame_at(&m, tick),
                "frame_at({tick})"
            );
            let f = r.below(TimeMap::frame_at(&m, span) + 2);
            assert_eq!(
                t.tick_at_or_after(f),
                TimeMap::tick_at_or_after(&m, f),
                "tick_at_or_after({f})"
            );
            let after = tick - 1;
            assert_eq!(
                t.next_tempo_change(after),
                TimeMap::next_tempo_change(&m, after),
                "next_tempo_change({after})"
            );
            let n = NonZeroU32::new(1 + r.below(4) as u32).expect("not zero");
            for g in [Grid::Beat, Grid::Bar, Grid::Bars(n)] {
                assert_eq!(
                    t.next_grid(after, g),
                    TimeMap::next_grid(&m, after, g),
                    "next_grid({after}, {g:?})"
                );
            }
        }
    }
}

/// Ten lanes of notes over `beats` beats, every note half its gap long.
fn timeline(beats: i64) -> Timeline {
    let len = beats * PPQ;
    let notes_per_lane = 64u32;
    let gap = len / i64::from(notes_per_lane);
    let lanes = (0..10u32)
        .map(|l| {
            let notes = (0..notes_per_lane)
                .map(|i| {
                    let start = len * i64::from(i) / i64::from(notes_per_lane) + i64::from(l);
                    Note::new(NoteId(i), start, (gap / 2).max(1), (i % 128) as u8, 40_000)
                })
                .collect();
            let source = Source::Notes {
                notes,
                len,
                window: Window::at(0),
            };
            Lane::new(LaneId(l), LaneKind::Notes).with_region(Region::new(
                RegionId(l),
                0,
                len,
                source,
            ))
        })
        .collect();
    Timeline {
        lanes,
        ..Timeline::default()
    }
}

/// Every event's encoding, compiling `until` frames in spans of 1 000.
fn compile<M: TimeMap + 'static>(
    map: M,
    tl: &Timeline,
    until: u64,
) -> Vec<[u8; procession::Event::ENCODED_LEN]> {
    let rate = map.sample_rate();
    let mut seq = Sequencer::new(
        Config::defaults(rate, 256, Caps::fitting(tl)),
        Arc::new(map),
    )
    .expect("valid config");
    seq.set_timeline(tl, 0).expect("valid timeline");
    seq.play(0).expect("plays");
    let mut plan = Plan::with_capacity(4096);
    let mut out = Vec::new();
    let mut at = seq.compiled_until();
    while at < until {
        at = (at + 1_000).min(until);
        loop {
            plan.clear();
            let c = seq.compile(at, &mut plan).expect("compiles");
            out.extend(plan.events().iter().map(procession::Event::encode));
            if c.complete {
                break;
            }
        }
    }
    out
}

#[test]
fn a_sequencer_compiles_the_same_events_with_either_map() {
    let tl = timeline(32);
    let mut r = Rng(0xD1B5_4A32_D192_ED03);
    for _ in 0..20 {
        let (t, m, _) = maps(&mut r);
        if t.sample_rate() < 8_000 {
            continue; // too slow a rate to compile a few seconds of in a test
        }
        let until = 4 * u64::from(t.sample_rate());
        let a = compile(t, &tl, until);
        let b = compile(m, &tl, until);
        assert!(!a.is_empty());
        assert_eq!(a, b, "the two maps compile different events");
    }
}
