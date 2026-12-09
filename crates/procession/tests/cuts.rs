//! The same events whatever the span lengths, plan capacities, command timing and render
//! blocks.
//!
//! One scenario of stamped commands is compiled many ways:
//! - all commands first, then one call (the reference);
//! - random spans and plan capacities down to 1, with each command issued at a random
//!   point, often after its frame has been compiled, which forces a splice;
//! - a live run driven by `horizon` and `earliest`, rendered through a `Player` in random
//!   block sizes.
//!
//! Every resolved stream must be identical, and so must what the player hands the graph.

use std::sync::Arc;

use procession::{
    AudioId, AudioSource, Body, Caps, Cause, Clip, Config, Curve, Event, Frame, Generation, Grid,
    Lane, LaneId, LaneKind, LoopRange, Note, NoteId, PPQ, ParamId, Plan, Player, PlayerCaps,
    PlayerStats, Point, Quantise, Region, RegionId, Request, Scene, SceneId, Sequencer, Slot,
    Source, TestMap, Ticks, Timeline, TransportMark, Window,
};

const RATE: u32 = 48_000;
const MAX_BLOCK: u32 = 256;
const END: Frame = 900_000;

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

fn note(id: u32, start: Ticks, length: Ticks, key: u8) -> Note {
    Note::new(NoteId(id), start, length, key, 90)
}

/// Four lanes: looped notes, abutting notes with a launchable clip, looped automation, and
/// looped unwarped audio at 44.1 kHz. `edited` bumps region 2 (a new note) and region 4 (a
/// new value) and leaves the rest as they are.
fn build(edited: bool) -> Timeline {
    let lane1 = Lane::new(LaneId(1), LaneKind::Notes).with_region(Region::new(
        RegionId(1),
        0,
        16 * PPQ,
        Source::Notes {
            notes: vec![
                note(1, 0, PPQ / 2, 60),
                note(2, PPQ / 3, PPQ, 62),
                note(3, 5 * PPQ / 4 + 7, 3 * PPQ, 64),
                note(4, 3 * PPQ - 1, PPQ / 5, 65),
            ],
            len: 4 * PPQ,
            window: Window::looped(0, PPQ, 4 * PPQ),
        },
    ));

    let mut notes2 = vec![note(1, 0, PPQ / 4, 70), note(2, PPQ, PPQ, 72)];
    if edited {
        notes2.push(note(3, PPQ / 2 + 5, PPQ / 8, 71));
    }
    let mut region2 = Region::new(
        RegionId(2),
        2 * PPQ,
        4 * PPQ,
        Source::Notes {
            notes: notes2,
            len: 2 * PPQ,
            window: Window::looped(PPQ / 2, 0, 2 * PPQ),
        },
    );
    region2.version = u32::from(edited);
    let region3 = Region::new(
        RegionId(3),
        6 * PPQ,
        4 * PPQ,
        Source::Notes {
            notes: vec![note(1, PPQ / 7, PPQ, 74), note(2, 2 * PPQ, 3 * PPQ, 76)],
            len: 4 * PPQ,
            window: Window::at(0),
        },
    );
    let clip = Clip::new(
        RegionId(20),
        None,
        Source::Notes {
            notes: vec![note(1, 0, PPQ / 2, 80), note(2, PPQ, PPQ / 2, 82)],
            len: 2 * PPQ,
            window: Window::looped(0, 0, 2 * PPQ),
        },
    );
    let lane2 = Lane::new(LaneId(2), LaneKind::Notes)
        .with_region(region2)
        .with_region(region3)
        .with_clip(clip);

    let mut region4 = Region::new(
        RegionId(4),
        0,
        12 * PPQ,
        Source::Automation {
            points: vec![
                Point::new(0, 0.5, Curve::Linear),
                Point::new(PPQ, if edited { 3.0 } else { 2.0 }, Curve::Exponential),
                Point::new(2 * PPQ, 0.125, Curve::Hold),
                Point::new(5 * PPQ / 2, 1.0, Curve::Linear),
                Point::new(3 * PPQ, 0.5, Curve::Hold),
            ],
            len: 3 * PPQ,
            window: Window::looped(PPQ / 2, 0, 3 * PPQ),
        },
    );
    region4.version = u32::from(edited);
    let lane3 = Lane::new(
        LaneId(3),
        LaneKind::Automation {
            param: ParamId(1),
            default: 0.25,
        },
    )
    .with_region(region4);

    let lane4 = Lane::new(LaneId(4), LaneKind::Audio).with_region(Region::new(
        RegionId(5),
        PPQ,
        12 * PPQ,
        Source::Audio {
            id: AudioId(7),
            window: Window::looped(1_000, 500, 30_000),
        },
    ));

    Timeline {
        lanes: vec![lane1, lane2, lane3, lane4],
        scenes: vec![Scene {
            id: SceneId(1),
            slots: vec![
                (LaneId(2), Slot::Play(RegionId(20))),
                (LaneId(4), Slot::Stop),
            ],
            quantise: Quantise::Grid(Grid::Beat),
        }],
        sources: vec![AudioSource {
            id: AudioId(7),
            frames: 60_000,
            sample_rate: 44_100,
        }],
    }
}

fn map1() -> TestMap {
    TestMap::new(RATE, 120_000)
        .with_tempo(5 * PPQ, 97_500)
        .with_tempo(9 * PPQ, 140_000)
        .with_meter(8 * PPQ, 3, 4)
}

fn map2() -> TestMap {
    TestMap::new(RATE, 120_000)
        .with_tempo(3 * PPQ, 110_000)
        .with_tempo(7 * PPQ + 11, 75_000)
        .with_meter(8 * PPQ, 3, 4)
}

enum Cmd {
    Timeline(Timeline),
    Map(Arc<TestMap>),
    Play,
    Stop,
    Seek(Ticks),
    Loop(Option<LoopRange<Ticks>>),
    Scene(SceneId),
    StopLane(LaneId),
    ToArrangement(LaneId),
}

/// The scenario, in stamp order.
///
/// | Frame | Command |
/// |---|---|
/// | 30 000 | loop over beats 4 to 8 |
/// | 100 000 | edit regions 2 and 4 |
/// | 152 000 | launch a scene on the next beat |
/// | 260 000 | seek to beat 2 |
/// | 330 000 | new tempo map |
/// | 400 000 | stop lane 2 on the next bar (in the next loop pass) |
/// | 470 000 | return lane 4 to its arrangement at once |
/// | 520 000 | stop |
/// | 560 000 | play |
fn commands() -> Vec<(Frame, Cmd)> {
    vec![
        (0, Cmd::Timeline(build(false))),
        (0, Cmd::Play),
        (
            30_000,
            Cmd::Loop(Some(LoopRange {
                start: 4 * PPQ,
                end: 8 * PPQ,
            })),
        ),
        (100_000, Cmd::Timeline(build(true))),
        (152_000, Cmd::Scene(SceneId(1))),
        (260_000, Cmd::Seek(2 * PPQ)),
        (330_000, Cmd::Map(Arc::new(map2()))),
        (400_000, Cmd::StopLane(LaneId(2))),
        (470_000, Cmd::ToArrangement(LaneId(4))),
        (520_000, Cmd::Stop),
        (560_000, Cmd::Play),
    ]
}

fn apply(seq: &mut Sequencer<TestMap>, stamp: Frame, cmd: &Cmd) {
    let request = Request {
        requested: stamp.saturating_sub(2_000),
        earliest: stamp,
    };
    match cmd {
        Cmd::Timeline(tl) => {
            seq.set_timeline(tl, stamp).expect("valid timeline");
        }
        Cmd::Map(map) => {
            seq.set_time_map(Arc::clone(map), stamp).expect("same rate");
        }
        Cmd::Play => {
            seq.play(stamp).expect("plays");
        }
        Cmd::Stop => {
            seq.stop(stamp).expect("stops");
        }
        Cmd::Seek(to) => {
            seq.seek(*to, stamp).expect("seeks");
        }
        Cmd::Loop(range) => {
            seq.set_loop(*range, stamp).expect("valid loop");
        }
        Cmd::Scene(id) => {
            seq.launch_scene(*id, request).expect("launches");
        }
        Cmd::StopLane(lane) => {
            seq.stop_lane(*lane, Quantise::Grid(Grid::Bar), request)
                .expect("schedules");
        }
        Cmd::ToArrangement(lane) => {
            seq.return_to_arrangement(*lane, Quantise::Immediate, request)
                .expect("schedules");
        }
    }
}

fn sequencer() -> Sequencer<TestMap> {
    let config = Config::defaults(RATE, MAX_BLOCK, Caps::fitting(&build(true)));
    Sequencer::new(config, Arc::new(map1())).expect("valid config")
}

/// Compiles up to `target` in random spans of at most `span_max` frames.
fn compile_spans(
    seq: &mut Sequencer<TestMap>,
    target: Frame,
    span_max: u64,
    plan: &mut Plan,
    rng: &mut Rng,
    out: &mut Vec<Event>,
) {
    while seq.compiled_until() < target {
        let span = 1 + rng.below(span_max);
        let until = (seq.compiled_until() + span).min(target);
        loop {
            plan.clear();
            let c = seq.compile(until, plan).expect("compiles");
            out.extend_from_slice(plan.events());
            if c.complete {
                break;
            }
        }
    }
}

fn is_splice(e: &Event) -> bool {
    matches!(e.body, Body::Splice)
}

/// All commands first, then one long compile; resolved.
fn reference(until: Frame) -> Vec<Event> {
    let mut seq = sequencer();
    for (stamp, cmd) in &commands() {
        apply(&mut seq, *stamp, cmd);
    }
    let mut plan = Plan::with_capacity(1 << 14);
    let mut stream = Vec::new();
    compile_spans(
        &mut seq,
        until,
        u64::MAX,
        &mut plan,
        &mut Rng::new(0),
        &mut stream,
    );
    assert!(
        !stream.iter().any(is_splice),
        "nothing compiled before the commands"
    );
    Event::resolve(&stream)
}

fn assert_same(got: &[Event], want: &[Event], what: &str) {
    if let Some(i) = (0..got.len().min(want.len())).find(|&i| got[i] != want[i]) {
        panic!(
            "{what}: first difference at event {i}:\n got  {:?}\n want {:?}",
            got[i], want[i]
        );
    }
    assert_eq!(got.len(), want.len(), "{what}: lengths differ");
}

#[test]
fn the_scenario_exercises_what_it_should() {
    let want = reference(END);
    assert!(
        want.windows(2).all(|w| w[0].frame <= w[1].frame),
        "frame order"
    );
    let has = |f: &dyn Fn(&Body) -> bool| want.iter().any(|e| f(&e.body));
    assert!(has(&|b| matches!(b, Body::LoopWrap { .. })));
    assert!(has(&|b| matches!(
        b,
        Body::RegionStart {
            cause: Cause::Launch,
            ..
        }
    )));
    assert!(has(&|b| matches!(
        b,
        Body::Transport(TransportMark::Jumped { .. })
    )));
    assert!(has(&|b| matches!(
        b,
        Body::Transport(TransportMark::Stopped { .. })
    )));
    assert!(has(&|b| matches!(b, Body::NoteOn { chased: true, .. })));
    assert!(has(&|b| matches!(b, Body::Param { .. })));
}

#[test]
fn spans_and_capacities_alone_change_nothing() {
    let setup = || {
        let mut seq = sequencer();
        seq.set_timeline(&build(true), 0).expect("valid timeline");
        let range = LoopRange {
            start: 4 * PPQ,
            end: 8 * PPQ,
        };
        seq.set_loop(Some(range), 0).expect("valid loop");
        seq.play(0).expect("plays");
        seq
    };
    let mut want = Vec::new();
    let mut big = Plan::with_capacity(1 << 14);
    compile_spans(
        &mut setup(),
        END,
        u64::MAX,
        &mut big,
        &mut Rng::new(0),
        &mut want,
    );
    for (seed, cap) in [1usize, 2, 3, 5, 17, 64, 1_000].into_iter().enumerate() {
        let mut rng = Rng::new(seed as u64 + 7);
        let mut plan = Plan::with_capacity(cap);
        let mut got = Vec::new();
        compile_spans(&mut setup(), END, 20_000, &mut plan, &mut rng, &mut got);
        assert_same(&got, &want, &format!("capacity {cap}"));
    }
}

#[test]
fn any_cut_and_any_interleaving_resolve_alike() {
    let want = reference(END);
    let cmds = commands();
    let capacities = [1usize, 2, 3, 7, 64, 4096];
    let mut spliced = 0;
    for seed in 0..24u64 {
        let mut rng = Rng::new(seed);
        let mut seq = sequencer();
        let mut plan = Plan::with_capacity(capacities[seed as usize % capacities.len()]);
        let mut stream = Vec::new();
        for (stamp, cmd) in &cmds {
            // Compile up to some point around the command's frame, often past it.
            let reach = stamp + 6_000;
            let from = seq.compiled_until();
            if reach > from {
                let target = from + rng.below(reach - from + 1);
                compile_spans(&mut seq, target, 30_000, &mut plan, &mut rng, &mut stream);
            }
            apply(&mut seq, *stamp, cmd);
        }
        compile_spans(&mut seq, END, 30_000, &mut plan, &mut rng, &mut stream);
        spliced += stream.iter().filter(|e| is_splice(e)).count();
        assert_same(&Event::resolve(&stream), &want, &format!("seed {seed}"));
    }
    assert!(
        spliced > 0,
        "some commands must have retracted compiled events"
    );
}

fn zeroed(e: &Event) -> Event {
    Event {
        generation: Generation(0),
        ..*e
    }
}

/// Pushes the whole stream into a player, then renders `[0, end)` in blocks of the lengths
/// `next` gives. Returns what the sink saw, with generations set to 0.
fn render(stream: &[Event], end: Frame, mut next: impl FnMut() -> u32) -> Vec<Event> {
    let mut player = Player::new(PlayerCaps {
        queued_events: stream.len() + 1,
        held_notes: 512,
        lanes: 16,
    });
    for e in stream {
        player.push(*e).expect("room");
    }
    let mut out = Vec::new();
    let mut start = 0;
    while start < end {
        let len = next().min(u32::try_from(end - start).unwrap_or(u32::MAX));
        player.render(start, len, &mut |offset, e| {
            assert!(offset < len);
            assert_eq!(start + Frame::from(offset), e.frame);
            out.push(zeroed(e));
        });
        start += Frame::from(len);
    }
    assert_eq!(player.stats(), PlayerStats::default());
    out
}

#[test]
fn render_blocks_change_nothing() {
    let stream = reference(END);
    let want = render(&stream, END, || u32::MAX);
    assert!(!want.is_empty());
    for seed in 0..8u64 {
        let mut rng = Rng::new(seed);
        let got = render(&stream, END, || 1 + rng.below(2_048) as u32);
        assert_same(&got, &want, &format!("seed {seed}"));
    }
}

/// The documented flow:
/// - commands are issued as late as their stamps allow (at least one margin ahead of the
///   block being rendered);
/// - compiling runs to `horizon(now)` before every block;
/// - events go straight into a player, rendered in random blocks.
///
/// Splices then always arrive before their frame is rendered.
#[test]
fn a_live_run_sounds_like_the_reference() {
    let want = reference(END + 10_000);
    let cmds = commands();
    for seed in 0..6u64 {
        let mut rng = Rng::new(100 + seed);
        let mut seq = sequencer();
        let margin = seq.config().margin;
        let mut player = Player::new(PlayerCaps {
            queued_events: 1 << 16,
            held_notes: 512,
            lanes: 16,
        });
        let mut plan = Plan::with_capacity(1 + rng.below(300) as usize);
        let mut delivered = Vec::new();
        let mut heard = Vec::new();
        let mut next = 0;
        let mut now: Frame = 0;
        while now < END {
            while next < cmds.len() && cmds[next].0 < now + margin + Frame::from(MAX_BLOCK) {
                let (stamp, cmd) = &cmds[next];
                assert!(now == 0 || *stamp >= seq.earliest(now), "issued in time");
                apply(&mut seq, *stamp, cmd);
                next += 1;
            }
            let horizon = seq.horizon(now);
            loop {
                plan.clear();
                let c = seq.compile(horizon, &mut plan).expect("compiles");
                for e in plan.events() {
                    player.push(*e).expect("room");
                }
                delivered.extend_from_slice(plan.events());
                if c.complete {
                    break;
                }
            }
            let len = 1 + rng.below(u64::from(MAX_BLOCK)) as u32;
            player.render(now, len, &mut |offset, e| {
                assert_eq!(now + Frame::from(offset), e.frame);
                heard.push(zeroed(e));
            });
            now += Frame::from(len);
        }
        let stats = player.stats();
        assert_eq!(
            (stats.late_splices, stats.late_events),
            (0, 0),
            "seed {seed}"
        );
        assert!(
            delivered.iter().any(is_splice),
            "seed {seed}: edits were spliced"
        );

        let reached = seq.compiled_until();
        let prefix: Vec<Event> = want.iter().copied().filter(|e| e.frame < reached).collect();
        assert_same(
            &Event::resolve(&delivered),
            &prefix,
            &format!("seed {seed}, stream"),
        );
        let reference_heard = render(&want, now, || u32::MAX);
        assert_same(&heard, &reference_heard, &format!("seed {seed}, heard"));
    }
}
