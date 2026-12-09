//! Chase equals playback.
//!
//! For random timelines and random positions, [`Sequencer::chase`] must report what playing
//! from tick 0 up to the position would have left sounding. The reference is a model that
//! sees nothing but the event stream of that playback.
//!
//! Every tempo here is at most 100 bpm at 48 kHz, which is more than one frame per tick.
//! Distinct ticks then sound at distinct frames, so "every event at a tick before `t`" is
//! exactly "every event at a frame before `frame_at(t)`".

use std::collections::BTreeMap;
use std::sync::Arc;

use procession::{
    AudioId, AudioSource, Body, Caps, Cause, Chase, ChasedNote, ChasedRegion, Config, Curve, Event,
    Frame, Lane, LaneId, LaneKind, Note, NoteId, PPQ, ParamId, Plan, Point, Ramp, Region, RegionId,
    Sequencer, Source, SourceFrame, SourcePos, TestMap, Ticks, TimeMap, Timeline, TransportMark,
    Window,
};

const RATE: u32 = 48_000;
/// The coarse grid of the generated timelines: a 32nd note.
const Q: Ticks = PPQ / 8;
/// The shortest generated loop and the closest automation points: a 128th note.
const MIN_GAP: Ticks = PPQ / 32;
const AUDIO_FRAMES: u64 = 100_000;

/// A small deterministic generator.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn step(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.step() % n
    }

    fn ticks(&mut self, n: Ticks) -> Ticks {
        self.below(n as u64) as Ticks
    }

    fn chance(&mut self, one_in: u64) -> bool {
        self.below(one_in) == 0
    }
}

struct World {
    timeline: Timeline,
    map: TestMap,
    /// The end of the last region.
    end: Ticks,
}

fn random_map(rng: &mut Rng) -> TestMap {
    let tempo = |rng: &mut Rng| 40_000 + rng.below(60_001) as u32;
    let mut map = TestMap::new(RATE, tempo(rng));
    let mut t = 0;
    for _ in 0..rng.below(4) {
        t += (1 + rng.ticks(16)) * Q + rng.ticks(100);
        map = map.with_tempo(t, tempo(rng));
    }
    map
}

fn tick_window(rng: &mut Rng, len: Ticks) -> Window<Ticks> {
    let offset = rng.ticks(len);
    if rng.chance(2) {
        let a = rng.ticks(len);
        let lo = a.max(offset) + MIN_GAP;
        if lo <= len {
            return Window::looped(offset, a, lo + rng.ticks(len - lo + 1));
        }
    }
    Window::at(offset)
}

fn notes_source(rng: &mut Rng) -> Source {
    let len = (1 + rng.ticks(16)) * Q;
    let count = rng.below(7) as u32;
    let notes = (0..count)
        .map(|i| {
            let start = rng.ticks(len);
            let length = 1 + rng.ticks(2 * len);
            Note::new(
                NoteId(i),
                start,
                length,
                40 + i as u8,
                1_000 * (i as u16 + 1),
            )
        })
        .collect();
    let window = tick_window(rng, len);
    Source::Notes { notes, len, window }
}

fn automation_source(rng: &mut Rng) -> Source {
    let len = (1 + rng.ticks(16)) * Q;
    let count = 1 + rng.ticks(4);
    let step = len / count;
    let points = (0..count)
        .map(|k| {
            let at = k * step + rng.ticks(step - MIN_GAP + 1);
            let value = 0.25 + rng.below(32) as f32 * 0.25;
            let curve = match rng.below(3) {
                0 => Curve::Hold,
                1 => Curve::Linear,
                _ => Curve::Exponential,
            };
            Point::new(at, value, curve)
        })
        .collect();
    let window = tick_window(rng, len);
    Source::Automation {
        points,
        len,
        window,
    }
}

fn audio_source(rng: &mut Rng) -> Source {
    let offset = rng.below(AUDIO_FRAMES);
    let mut window = Window::at(offset);
    if rng.chance(2) {
        let a = rng.below(AUDIO_FRAMES);
        let lo = a.max(offset) + 1_000;
        if lo <= AUDIO_FRAMES {
            window = Window::looped(offset, a, lo + rng.below(AUDIO_FRAMES - lo + 1));
        }
    }
    Source::Audio {
        id: AudioId(1),
        window,
    }
}

/// Up to four regions in order, some abutting, and the end of the last.
fn random_regions(
    rng: &mut Rng,
    next: &mut u32,
    make: fn(&mut Rng) -> Source,
) -> (Vec<Region>, Ticks) {
    let mut regions = Vec::new();
    let mut t = rng.ticks(4) * Q;
    for _ in 0..rng.below(5) {
        t += rng.ticks(3) * Q;
        let length = (1 + rng.ticks(24)) * Q + rng.ticks(5);
        regions.push(Region::new(RegionId(*next), t, length, make(rng)));
        *next += 1;
        t += length;
    }
    (regions, t)
}

/// Lane ids run downwards, so that ordering by id differs from lane order.
fn random_world(rng: &mut Rng) -> World {
    let mut kinds = Vec::new();
    for _ in 0..1 + rng.below(3) {
        kinds.push(LaneKind::Notes);
    }
    for k in 0..1 + rng.below(2) {
        kinds.push(LaneKind::Automation {
            param: ParamId(k as u32),
            default: 0.75,
        });
    }
    for _ in 0..rng.below(2) {
        kinds.push(LaneKind::Audio);
    }
    let mut lanes = Vec::new();
    let mut next = 1;
    let mut end = 0;
    for (i, kind) in kinds.into_iter().enumerate() {
        let make: fn(&mut Rng) -> Source = match kind {
            LaneKind::Notes => notes_source,
            LaneKind::Automation { .. } => automation_source,
            LaneKind::Audio => audio_source,
        };
        let (regions, last) = random_regions(rng, &mut next, make);
        end = end.max(last);
        lanes.push(Lane {
            id: LaneId(100 - i as u32),
            kind,
            regions,
            clips: Vec::new(),
        });
    }
    let timeline = Timeline {
        lanes,
        scenes: Vec::new(),
        sources: vec![AudioSource {
            id: AudioId(1),
            frames: AUDIO_FRAMES,
            sample_rate: RATE,
        }],
    };
    World {
        timeline,
        map: random_map(rng),
        end,
    }
}

fn ready(world: &World) -> Sequencer<TestMap> {
    let config = Config::defaults(RATE, 256, Caps::fitting(&world.timeline));
    let mut seq = Sequencer::new(config, Arc::new(world.map.clone())).expect("valid config");
    seq.set_timeline(&world.timeline, 0)
        .expect("valid timeline");
    seq.play(0).expect("plays");
    seq
}

fn compile(seq: &mut Sequencer<TestMap>, until: Frame) -> Vec<Event> {
    let mut plan = Plan::with_capacity(4096);
    let mut out = Vec::new();
    loop {
        plan.clear();
        let c = seq.compile(until, &mut plan).expect("compiles");
        out.extend_from_slice(plan.events());
        if c.complete {
            return out;
        }
    }
}

/// A source position carried forward from frame `at` to frame `to`, without wrapping.
fn advance(map: &TestMap, source: SourcePos, at: Frame, to: Frame) -> SourcePos {
    match source {
        SourcePos::Tick(s) => {
            SourcePos::Tick(s + map.tick_at_or_after(to) - map.tick_at_or_after(at))
        }
        SourcePos::Frame(f) => SourcePos::Frame(SourceFrame {
            whole: f.whole + (to - at),
            frac: f.frac,
        }),
        other => other,
    }
}

/// What the model expects a chase at `t` to report.
struct Expected {
    regions: Vec<ChasedRegion>,
    notes: Vec<ChasedNote>,
    /// Lane, parameter, value and tolerance.
    params: Vec<(LaneId, ParamId, f32, f32)>,
}

/// The state that `events`, the stream of playing from tick 0, leaves at tick `t`.
///
/// - Events at frames before `frame_at(t)` are applied.
/// - Events at `frame_at(t)` itself are used for three things only:
///   - a wrap there moves the source;
///   - an off or a stop there means the note or region ends at `t`, and the chase leaves
///     it out;
///   - a parameter value there is the value at `t`.
fn expected(events: &[Event], map: &TestMap, t: Ticks) -> Expected {
    let f = map.frame_at(t);
    let mut regions: BTreeMap<LaneId, (RegionId, SourcePos, Frame)> = BTreeMap::new();
    let mut notes: BTreeMap<(LaneId, RegionId, NoteId), (u8, u16)> = BTreeMap::new();
    let mut params: BTreeMap<LaneId, (ParamId, Frame, f32, Ramp)> = BTreeMap::new();
    let mut ending_regions = Vec::new();
    let mut ending_notes = Vec::new();
    for e in events {
        if e.frame > f {
            break;
        }
        let before = e.frame < f;
        match e.body {
            Body::RegionStart {
                lane,
                region,
                source,
                ..
            } if before => {
                regions.insert(lane, (region, source, e.frame));
            }
            Body::LoopWrap {
                lane,
                region,
                source,
            } => {
                if let Some(r) = regions.get_mut(&lane)
                    && r.0 == region
                {
                    *r = (region, source, e.frame);
                }
            }
            Body::RegionStop { lane, region, .. } => {
                if regions.get(&lane).is_some_and(|r| r.0 == region) {
                    if before {
                        regions.remove(&lane);
                    } else {
                        ending_regions.push(lane);
                    }
                }
            }
            Body::NoteOn {
                lane,
                region,
                note,
                key,
                velocity,
                chased,
            } if before => {
                assert!(!chased, "playing from the start chases nothing");
                notes.insert((lane, region, note), (key, velocity));
            }
            Body::NoteOff {
                lane, region, note, ..
            } => {
                let id = (lane, region, note);
                if notes.contains_key(&id) {
                    if before {
                        notes.remove(&id);
                    } else {
                        ending_notes.push(id);
                    }
                }
            }
            Body::Param {
                lane,
                param,
                value,
                ramp,
            } => {
                params.insert(lane, (param, e.frame, value, ramp));
            }
            _ => {}
        }
    }
    let regions = regions
        .iter()
        .filter(|(lane, _)| !ending_regions.contains(*lane))
        .map(|(&lane, &(region, source, at))| ChasedRegion {
            lane,
            region,
            source: advance(map, source, at, f),
        })
        .collect();
    let notes = notes
        .iter()
        .filter(|(id, _)| !ending_notes.contains(*id))
        .map(|(&(lane, region, note), &(key, velocity))| {
            let off = events
                .iter()
                .find(|e| {
                    e.frame > f
                        && matches!(e.body, Body::NoteOff { lane: l, region: r, note: n, .. }
                            if l == lane && r == region && n == note)
                })
                .expect("every held note ends");
            ChasedNote {
                lane,
                region,
                note,
                key,
                velocity,
                ends_at: map.tick_at_or_after(off.frame),
            }
        })
        .collect();
    let params = params
        .iter()
        .map(|(&lane, &(param, at, value, ramp))| {
            let want = ramp.value_at(at, value, f);
            // A ramp is linear in frames, the chase in ticks; each end of the ramp is
            // rounded to a frame. The difference is a few frames' worth of the ramp's slope.
            let tolerance = match ramp {
                Ramp::Linear { until, to } | Ramp::Exponential { until, to } if until > at => {
                    8.0 * (to - value).abs() / (until - at) as f32 + 1e-4 * want.abs().max(1.0)
                }
                _ => 1e-6 * want.abs().max(1.0),
            };
            (lane, param, want, tolerance)
        })
        .collect();
    Expected {
        regions,
        notes,
        params,
    }
}

fn check(chase: &Chase, want: &Expected, seed: u64, t: Ticks) {
    assert_eq!(chase.tick(), t);
    assert_eq!(
        chase.regions(),
        want.regions.as_slice(),
        "regions, seed {seed}, tick {t}"
    );
    assert_eq!(
        chase.notes(),
        want.notes.as_slice(),
        "notes, seed {seed}, tick {t}"
    );
    assert_eq!(
        chase.params().len(),
        want.params.len(),
        "params, seed {seed}, tick {t}"
    );
    for (got, &(lane, param, value, tolerance)) in chase.params().iter().zip(&want.params) {
        assert_eq!(
            (got.lane, got.param),
            (lane, param),
            "seed {seed}, tick {t}"
        );
        assert!(
            (got.value - value).abs() <= tolerance,
            "{lane:?} at tick {t}, seed {seed}: chase {} but playback {value}",
            got.value
        );
    }
}

#[test]
fn chase_at_random_positions_equals_playback() {
    let mut checked = 0;
    let mut held = 0;
    for seed in 0..60u64 {
        let mut rng = Rng::new(seed);
        let world = random_world(&mut rng);
        let mut seq = ready(&world);
        let events = compile(&mut seq, world.map.frame_at(world.end + PPQ));
        let mut chase = Chase::with_caps(&Caps::fitting(&world.timeline));

        let mut positions = vec![0, world.end, world.end + 1];
        for _ in 0..25 {
            positions.push(rng.ticks(world.end + PPQ));
        }
        // Positions on and beside event ticks: region edges, wraps, note ends.
        if !events.is_empty() {
            for _ in 0..25 {
                let e = events[rng.below(events.len() as u64) as usize];
                let t = world.map.tick_at_or_after(e.frame);
                positions.extend([t, t + 1]);
                if t > 0 {
                    positions.push(t - 1);
                }
            }
        }
        for t in positions {
            seq.chase(t, &mut chase);
            check(&chase, &expected(&events, &world.map, t), seed, t);
            checked += 1;
            held += chase.notes().len();
        }
    }
    assert!(checked > 3_000);
    assert!(
        held > 0,
        "the generated timelines must hold notes somewhere"
    );
}

#[test]
fn a_seek_reports_exactly_the_chase() {
    for seed in 0..40u64 {
        let mut rng = Rng::new(1_000 + seed);
        let world = random_world(&mut rng);
        let end_frame = world.map.frame_at(world.end + PPQ);
        let mut chase = Chase::with_caps(&Caps::fitting(&world.timeline));
        for _ in 0..5 {
            let mut seq = ready(&world);
            let a = 1_000 + rng.below(end_frame + 1);
            let to = rng.ticks(world.end + PPQ);
            let mut stream = compile(&mut seq, a);
            let x = seq.seek(to, a).expect("seeks").effective;
            stream.extend(compile(&mut seq, x + 1));
            let at_x: Vec<Event> = Event::resolve(&stream)
                .into_iter()
                .filter(|e| e.frame == x)
                .collect();
            let mark = at_x
                .iter()
                .position(|e| {
                    matches!(e.body, Body::Transport(TransportMark::Jumped { to: t, .. }) if t == to)
                })
                .expect("the seek's jump mark");
            let burst = &at_x[mark + 1..];

            let starts: Vec<ChasedRegion> = burst
                .iter()
                .filter_map(|e| match e.body {
                    Body::RegionStart {
                        lane,
                        region,
                        source,
                        cause: Cause::Transport,
                    } => Some(ChasedRegion {
                        lane,
                        region,
                        source,
                    }),
                    _ => None,
                })
                .collect();
            let ons: Vec<(LaneId, RegionId, NoteId, u8, u16)> = burst
                .iter()
                .filter_map(|e| match e.body {
                    Body::NoteOn {
                        lane,
                        region,
                        note,
                        key,
                        velocity,
                        chased: true,
                    } => Some((lane, region, note, key, velocity)),
                    _ => None,
                })
                .collect();
            let mut params: Vec<(LaneId, ParamId, u32)> = Vec::new();
            for e in burst {
                if let Body::Param {
                    lane, param, value, ..
                } = e.body
                    && !params.iter().any(|p| p.0 == lane)
                {
                    params.push((lane, param, value.to_bits()));
                }
            }

            seq.chase(to, &mut chase);
            let want_ons: Vec<(LaneId, RegionId, NoteId, u8, u16)> = chase
                .notes()
                .iter()
                .map(|n| (n.lane, n.region, n.note, n.key, n.velocity))
                .collect();
            let want_params: Vec<(LaneId, ParamId, u32)> = chase
                .params()
                .iter()
                .map(|p| (p.lane, p.param, p.value.to_bits()))
                .collect();
            assert_eq!(starts, chase.regions(), "seed {seed}, seek to {to}");
            assert_eq!(ons, want_ons, "seed {seed}, seek to {to}");
            assert_eq!(params, want_params, "seed {seed}, seek to {to}");
        }
    }
}
