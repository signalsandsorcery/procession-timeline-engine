//! The audio-side `Player` driven by a real sequencer: block sizes, on-time and late
//! splices, overflow.

use std::sync::Arc;

use procession::{
    Body, Caps, Cause, Config, Curve, Event, Frame, Lane, LaneId, LaneKind, Note, NoteId, PPQ,
    ParamId, Plan, Player, PlayerCaps, Point, Ramp, Region, RegionId, Sequencer, Source, TestMap,
    Ticks, Timeline, Window,
};

const RATE: u32 = 48_000;
const END: Frame = 220_000;

fn sequencer(tl: &Timeline) -> Sequencer<TestMap> {
    let config = Config::defaults(RATE, 256, Caps::fitting(tl));
    let mut seq =
        Sequencer::new(config, Arc::new(TestMap::new(RATE, 120_000))).expect("valid configuration");
    seq.set_timeline(tl, 0).expect("valid timeline");
    seq
}

fn player(held_notes: usize, lanes: usize) -> Player {
    Player::new(PlayerCaps {
        queued_events: 4_096,
        held_notes,
        lanes,
    })
}

/// Compiles up to `until` (or the frame already reached) and pushes every event.
fn pump(seq: &mut Sequencer<TestMap>, player: &mut Player, until: Frame, plan: &mut Plan) {
    let until = until.max(seq.compiled_until());
    loop {
        plan.clear();
        let c = seq.compile(until, plan).expect("compiles");
        for e in plan.events() {
            player.push(*e).expect("room in the queue");
        }
        if c.complete {
            return;
        }
    }
}

fn note_timeline(version: u32, notes: Vec<Note>) -> Timeline {
    let source = Source::Notes {
        notes,
        len: 4 * PPQ,
        window: Window::at(0),
    };
    let mut region = Region::new(RegionId(1), 0, 4 * PPQ, source);
    region.version = version;
    Timeline {
        lanes: vec![Lane::new(LaneId(1), LaneKind::Notes).with_region(region)],
        ..Timeline::default()
    }
}

fn note(id: u32, start: Ticks, length: Ticks) -> Note {
    Note::new(NoteId(id), start, length, 60, 100)
}

/// A looped note lane, with one note cut at each wrap, and a looped automation lane with
/// linear, exponential and held segments.
fn mixed() -> Timeline {
    let notes = vec![
        note(1, 0, PPQ / 2),
        note(2, PPQ / 2, PPQ),
        note(3, 3 * PPQ / 2, PPQ),
    ];
    let melody = Region::new(
        RegionId(1),
        0,
        8 * PPQ,
        Source::Notes {
            notes,
            len: 2 * PPQ,
            window: Window::looped(0, 0, 2 * PPQ),
        },
    );
    let points = vec![
        Point::new(0, 0.0, Curve::Linear),
        Point::new(2 * PPQ, 1.0, Curve::Exponential),
        Point::new(3 * PPQ, 2.0, Curve::Hold),
    ];
    let sweep = Region::new(
        RegionId(2),
        PPQ,
        7 * PPQ,
        Source::Automation {
            points,
            len: 4 * PPQ,
            window: Window::looped(0, 0, 4 * PPQ),
        },
    );
    let automation = LaneKind::Automation {
        param: ParamId(1),
        default: 0.25,
    };
    Timeline {
        lanes: vec![
            Lane::new(LaneId(1), LaneKind::Notes).with_region(melody),
            Lane::new(LaneId(2), automation).with_region(sweep),
        ],
        ..Timeline::default()
    }
}

/// Plays `mixed` from 0 to a stop at 200 000, compiling into plans of `plan_cap` and
/// rendering blocks cycling through `blocks`.
fn play_through(plan_cap: usize, blocks: &[u32]) -> (Vec<Event>, Player) {
    let tl = mixed();
    let mut seq = sequencer(&tl);
    seq.play(0).expect("plays");
    seq.stop(200_000).expect("stops");
    let mut p = player(64, 8);
    let mut plan = Plan::with_capacity(plan_cap);
    let mut out = Vec::new();
    let mut now: Frame = 0;
    let mut i = 0;
    while now < END {
        let len = blocks[i % blocks.len()];
        i += 1;
        let horizon = seq.horizon(now);
        pump(&mut seq, &mut p, horizon, &mut plan);
        p.render(now, len, &mut |offset, e| {
            assert_eq!(now + Frame::from(offset), e.frame, "delivered on time");
            out.push(*e);
        });
        now += Frame::from(len);
    }
    (out, p)
}

#[test]
fn block_sizes_and_plan_sizes_do_not_change_what_is_delivered() {
    let (reference, p) = play_through(64, &[256]);
    assert!(
        reference
            .iter()
            .any(|e| matches!(e.body, Body::LoopWrap { .. }))
    );
    assert!(reference.iter().any(|e| matches!(
        e.body,
        Body::Param {
            ramp: Ramp::Exponential { .. },
            ..
        }
    )));
    assert_eq!(p.held_notes(), 0);
    assert_eq!(p.stats().late_events, 0);
    for (cap, blocks) in [
        (1, &[1, 7, 256, 100][..]),
        (3, &[37][..]),
        (1_000, &[128, 255][..]),
    ] {
        let (got, p) = play_through(cap, blocks);
        assert_eq!(got, reference, "plan of {cap}, blocks {blocks:?}");
        assert_eq!(p.held_notes(), 0);
        assert_eq!(p.stats().late_splices, 0);
    }
}

#[test]
fn an_on_time_splice_delivers_the_resolved_stream() {
    let old = note_timeline(0, vec![note(1, 0, PPQ / 2), note(3, 2 * PPQ, PPQ / 2)]);
    let new = note_timeline(1, vec![note(1, 0, PPQ / 2), note(2, 3 * PPQ / 2, PPQ / 4)]);
    let mut seq = sequencer(&old);
    seq.play(0).expect("plays");
    let mut p = player(16, 4);
    let mut plan = Plan::with_capacity(16);
    let mut all = Vec::new();
    let mut compile_all = |seq: &mut Sequencer<TestMap>, p: &mut Player| {
        let until = 120_000.max(seq.compiled_until());
        loop {
            plan.clear();
            let c = seq.compile(until, &mut plan).expect("compiles");
            for e in plan.events() {
                all.push(*e);
                p.push(*e).expect("room");
            }
            if c.complete {
                break;
            }
        }
    };
    compile_all(&mut seq, &mut p);
    let report = seq.set_timeline(&new, 30_000).expect("valid");
    assert_eq!(report.retracted_from, Some(30_000));
    compile_all(&mut seq, &mut p);

    let mut got = Vec::new();
    let mut now = 0;
    while now < 130_000 {
        p.render(now, 256, &mut |_, e| got.push((e.frame, e.body)));
        now += 256;
    }
    let want: Vec<(Frame, Body)> = Event::resolve(&all)
        .iter()
        .map(|e| (e.frame, e.body))
        .collect();
    assert_eq!(got, want);
    assert_eq!(p.stats().late_splices, 0);
    assert_eq!(p.held_notes(), 0);
}

#[test]
fn a_late_splice_leaves_nothing_stuck() {
    // Note 1 starts at 1½ beats, frame 36 000. The edit at 30 000 removes it, but the
    // player has already rendered to 40 192.
    let old = note_timeline(0, vec![note(1, 3 * PPQ / 2, PPQ)]);
    let new = note_timeline(1, vec![note(2, 3 * PPQ, PPQ / 4)]);
    let mut seq = sequencer(&old);
    seq.play(0).expect("plays");
    let mut p = player(16, 4);
    let mut plan = Plan::with_capacity(16);
    pump(&mut seq, &mut p, 100_000, &mut plan);

    let mut delivered = Vec::new();
    let mut now: Frame = 0;
    while now < 40_000 {
        p.render(now, 256, &mut |_, e| delivered.push(*e));
        now += 256;
    }
    assert_eq!(now, 40_192);
    assert_eq!(p.held_notes(), 1);

    let report = seq.set_timeline(&new, 30_000).expect("valid");
    assert_eq!(report.retracted_from, Some(30_000));
    pump(&mut seq, &mut p, 100_000, &mut plan);
    let mut block = Vec::new();
    p.render(now, 256, &mut |offset, e| block.push((offset, *e)));
    now += 256;
    assert_eq!(
        block.first().map(|&(o, e)| (o, e.frame, e.body)),
        Some((
            0,
            40_192,
            Body::NoteOff {
                lane: LaneId(1),
                region: RegionId(1),
                note: NoteId(1),
                cause: Cause::Edit
            }
        ))
    );
    delivered.extend(block.iter().map(|&(_, e)| e));

    seq.stop(120_000).expect("stops");
    while now < 140_000 {
        let horizon = seq.horizon(now);
        pump(&mut seq, &mut p, horizon, &mut plan);
        p.render(now, 256, &mut |_, e| delivered.push(*e));
        now += 256;
    }
    assert_eq!(p.held_notes(), 0);
    let s = p.stats();
    assert_eq!(
        (s.late_splices, s.worst_lateness, s.late_events),
        (1, 10_192, 2)
    );
    // Note 1's own off, retracted by the splice, never arrives.
    let offs_of_1: Vec<Body> = delivered
        .iter()
        .filter(|e| {
            matches!(
                e.body,
                Body::NoteOff {
                    note: NoteId(1),
                    ..
                }
            )
        })
        .map(|e| e.body)
        .collect();
    assert_eq!(offs_of_1.len(), 1);
    // Note 2 of the new timeline plays on time: on at 72 000, off at 78 000.
    let n2: Vec<Frame> = delivered
        .iter()
        .filter(|e| {
            matches!(
                e.body,
                Body::NoteOn {
                    note: NoteId(2),
                    ..
                } | Body::NoteOff {
                    note: NoteId(2),
                    ..
                }
            )
        })
        .map(|e| e.frame)
        .collect();
    assert_eq!(n2, [72_000, 78_000]);
}

#[test]
fn an_overflowing_note_is_dropped_whole() {
    let tl = note_timeline(0, vec![note(1, 0, PPQ), note(2, 0, PPQ)]);
    let mut seq = sequencer(&tl);
    seq.play(0).expect("plays");
    let mut p = player(1, 1);
    let mut plan = Plan::with_capacity(16);
    let mut notes = Vec::new();
    let mut now: Frame = 0;
    while now < 60_000 {
        let horizon = seq.horizon(now);
        pump(&mut seq, &mut p, horizon, &mut plan);
        p.render(now, 256, &mut |_, e| match e.body {
            Body::NoteOn { note, .. } => notes.push(("on", note.0, e.frame)),
            Body::NoteOff { note, .. } => notes.push(("off", note.0, e.frame)),
            _ => {}
        });
        now += 256;
    }
    assert_eq!(notes, [("on", 1, 0), ("off", 1, 24_000)]);
    assert_eq!(p.stats().overflowed, 1);
    assert_eq!(p.held_notes(), 0);
}
