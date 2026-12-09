//! The transport: play, stop, seek, the transport loop and tempo changes, against frames
//! worked out by hand.
//!
//! At 48 kHz and 120 bpm a beat is 24 000 frames, and tick `t` sounds at frame `⌈25t/28⌉`.
//! Frame 30 000 snaps to tick 33 599, the least tick sounding at or after it:
//! `⌈25 · 33 599 / 28⌉ = 30 000`.

use std::sync::Arc;

use procession::{
    Body, Caps, Cause, Config, Event, Frame, Lane, LaneId, LaneKind, LoopRange, MAX_TICKS,
    MIN_LOOP_TICKS, Note, NoteId, PPQ, Plan, Region, RegionId, Sequencer, Source, SourcePos,
    TestMap, Ticks, Timeline, TransportError, TransportMark, Window,
};

const RATE: u32 = 48_000;

/// The tick that frame 30 000 snaps to at 120 bpm.
const T30K: Ticks = 33_599;

fn sequencer(tl: &Timeline, map: TestMap) -> Sequencer<TestMap> {
    let config = Config::defaults(RATE, 256, Caps::fitting(tl));
    let mut seq = Sequencer::new(config, Arc::new(map)).expect("valid configuration");
    seq.set_timeline(tl, 0).expect("valid timeline");
    seq
}

fn run(seq: &mut Sequencer<TestMap>, until: Frame) -> Vec<Event> {
    let mut plan = Plan::with_capacity(64);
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

/// Each event as its frame, its kind, and the id it concerns (note id for notes, region id
/// for regions).
fn brief(events: &[Event]) -> Vec<(Frame, &'static str, u32)> {
    events
        .iter()
        .map(|e| {
            let (tag, id) = match e.body {
                Body::Splice => ("splice", 0),
                Body::Transport(TransportMark::Started { .. }) => ("started", 0),
                Body::Transport(TransportMark::Stopped { .. }) => ("stopped", 0),
                Body::Transport(TransportMark::Jumped { .. }) => ("jumped", 0),
                Body::RegionStart { region, .. } => ("start", region.0),
                Body::RegionStop { region, .. } => ("stop", region.0),
                Body::LoopWrap { region, .. } => ("wrap", region.0),
                Body::NoteOn { note, .. } => ("on", note.0),
                Body::NoteOff { note, .. } => ("off", note.0),
                Body::Param { param, .. } => ("param", param.0),
                _ => ("other", 0),
            };
            (e.frame, tag, id)
        })
        .collect()
}

fn note(id: u32, start: Ticks, length: Ticks) -> Note {
    Note::new(NoteId(id), start, length, 60, 100)
}

/// One note lane with region 1 at tick 0, of `length` ticks, over content of the same length.
fn note_timeline(length: Ticks, notes: Vec<Note>) -> Timeline {
    let source = Source::Notes {
        notes,
        len: length,
        window: Window::at(0),
    };
    let region = Region::new(RegionId(1), 0, length, source);
    Timeline {
        lanes: vec![Lane::new(LaneId(1), LaneKind::Notes).with_region(region)],
        ..Timeline::default()
    }
}

#[test]
fn stop_ends_everything_and_play_resumes_with_a_chase() {
    let tl = note_timeline(4 * PPQ, vec![note(1, 0, 2 * PPQ)]);
    let mut seq = sequencer(&tl, TestMap::new(RATE, 120_000));
    seq.play(0).expect("plays");
    let report = seq.stop(30_000).expect("stops");
    assert_eq!(report.effective, 30_000);
    assert!(!seq.is_playing());

    let got = run(&mut seq, 40_000);
    assert_eq!(
        brief(&got),
        [
            (0, "started", 0),
            (0, "start", 1),
            (0, "on", 1),
            (30_000, "stopped", 0),
            (30_000, "off", 1),
            (30_000, "stop", 1),
        ]
    );
    assert_eq!(
        got[3].body,
        Body::Transport(TransportMark::Stopped { at: T30K })
    );
    assert!(matches!(
        got[4].body,
        Body::NoteOff {
            cause: Cause::Transport,
            ..
        }
    ));
    assert!(matches!(
        got[5].body,
        Body::RegionStop {
            cause: Cause::Transport,
            ..
        }
    ));

    // Resume at frame 50 000 from tick 33 599 (frame 30 000 on the map).
    // The note ends at 50 000 + 48 000 − 30 000; the region at 50 000 + 96 000 − 30 000.
    seq.play(50_000).expect("plays");
    let got = run(&mut seq, 200_000);
    assert_eq!(
        brief(&got),
        [
            (50_000, "started", 0),
            (50_000, "start", 1),
            (50_000, "on", 1),
            (68_000, "off", 1),
            (116_000, "stop", 1),
        ]
    );
    assert_eq!(
        got[0].body,
        Body::Transport(TransportMark::Started { at: T30K })
    );
    assert!(matches!(
        got[1].body,
        Body::RegionStart {
            source: SourcePos::Tick(T30K),
            cause: Cause::Transport,
            ..
        }
    ));
    assert!(matches!(got[2].body, Body::NoteOn { chased: true, .. }));
}

#[test]
fn seek_while_playing_ends_then_restarts_from_the_new_position() {
    let tl = note_timeline(
        4 * PPQ,
        vec![note(1, 0, 2 * PPQ), note(2, 5 * PPQ / 2, PPQ)],
    );
    let mut seq = sequencer(&tl, TestMap::new(RATE, 120_000));
    seq.play(0).expect("plays");
    let report = seq.seek(3 * PPQ, 30_000).expect("seeks");
    assert_eq!(report.effective, 30_000);

    // From tick 3 beats at frame 30 000:
    // - note 2 ends at 3½ beats, 30 000 + 84 000 − 72 000;
    // - the region ends at 4 beats, 30 000 + 96 000 − 72 000.
    let got = run(&mut seq, 100_000);
    assert_eq!(
        brief(&got),
        [
            (0, "started", 0),
            (0, "start", 1),
            (0, "on", 1),
            (30_000, "jumped", 0),
            (30_000, "off", 1),
            (30_000, "stop", 1),
            (30_000, "start", 1),
            (30_000, "on", 2),
            (42_000, "off", 2),
            (54_000, "stop", 1),
        ]
    );
    assert_eq!(
        got[3].body,
        Body::Transport(TransportMark::Jumped {
            from: T30K,
            to: 3 * PPQ
        })
    );
    assert!(matches!(
        got[6].body,
        Body::RegionStart {
            source: SourcePos::Tick(t),
            cause: Cause::Transport,
            ..
        } if t == 3 * PPQ
    ));
    assert!(matches!(got[7].body, Body::NoteOn { chased: true, .. }));
}

#[test]
fn seek_while_stopped_moves_the_playhead_silently() {
    let tl = note_timeline(4 * PPQ, vec![note(1, 0, 2 * PPQ)]);
    let mut seq = sequencer(&tl, TestMap::new(RATE, 120_000));
    seq.seek(PPQ, 0).expect("seeks");
    assert!(run(&mut seq, 5_000).is_empty());

    // From tick 1 beat at frame 10 000: the note ends at 10 000 + 24 000, the region at
    // 10 000 + 72 000.
    seq.play(10_000).expect("plays");
    let got = run(&mut seq, 100_000);
    assert_eq!(
        brief(&got),
        [
            (10_000, "started", 0),
            (10_000, "start", 1),
            (10_000, "on", 1),
            (34_000, "off", 1),
            (82_000, "stop", 1),
        ]
    );
    assert_eq!(
        got[0].body,
        Body::Transport(TransportMark::Started { at: PPQ })
    );
}

#[test]
fn the_transport_loop_jumps_exactly() {
    // Note 1 starts at the loop start; note 2 is held across the loop end.
    let tl = note_timeline(
        4 * PPQ,
        vec![note(1, PPQ, PPQ / 2), note(2, 5 * PPQ / 2, PPQ)],
    );
    let mut seq = sequencer(&tl, TestMap::new(RATE, 120_000));
    let range = LoopRange {
        start: PPQ,
        end: 3 * PPQ,
    };
    seq.set_loop(Some(range), 0).expect("valid loop");
    seq.play(0).expect("plays");

    // Pass 0 runs over frames [0, 72 000). Each later pass lasts 48 000 frames, and tick t
    // in pass 1 sounds at 72 000 + F(t) − 24 000.
    let got = run(&mut seq, 121_000);
    assert_eq!(
        brief(&got),
        [
            (0, "started", 0),
            (0, "start", 1),
            (24_000, "on", 1),
            (36_000, "off", 1),
            (60_000, "on", 2),
            (72_000, "jumped", 0),
            (72_000, "off", 2),
            (72_000, "stop", 1),
            (72_000, "start", 1),
            (72_000, "on", 1),
            (84_000, "off", 1),
            (108_000, "on", 2),
            (120_000, "jumped", 0),
            (120_000, "off", 2),
            (120_000, "stop", 1),
            (120_000, "start", 1),
            (120_000, "on", 1),
        ]
    );
    let jumped = Body::Transport(TransportMark::Jumped {
        from: 3 * PPQ,
        to: PPQ,
    });
    for i in [5, 12] {
        assert_eq!(got[i].body, jumped);
        assert!(matches!(
            got[i + 1].body,
            Body::NoteOff {
                cause: Cause::Transport,
                ..
            }
        ));
        assert!(matches!(
            got[i + 3].body,
            Body::RegionStart {
                source: SourcePos::Tick(t),
                cause: Cause::Transport,
                ..
            } if t == PPQ
        ));
        // The note at the loop start is played, not chased.
        assert!(matches!(
            got[i + 4].body,
            Body::NoteOn { chased: false, .. }
        ));
    }
    assert_eq!(seq.playhead_at(72_000), Some(PPQ));
}

#[test]
fn a_thousand_loop_passes_stay_exact() {
    // At 140 bpm tick t sounds at ⌈75t/98⌉.
    // - F(1 beat) = ⌈20 571.43⌉ = 20 572.
    // - F(2 beats) = ⌈41 142.86⌉ = 41 143.
    // - One pass lasts 41 143 − 20 572 = 20 571 frames, a whole number, so passes never
    //   drift.
    const PASSES: Frame = 1_000;
    const FIRST: Frame = 41_143;
    const STEP: Frame = 20_571;
    let tl = Timeline::default();
    let mut seq = sequencer(&tl, TestMap::new(RATE, 140_000));
    let range = LoopRange {
        start: PPQ,
        end: 2 * PPQ,
    };
    seq.set_loop(Some(range), 0).expect("valid loop");
    seq.play(0).expect("plays");
    let last = FIRST + (PASSES - 1) * STEP;
    let got = run(&mut seq, last + 1);
    let jumps: Vec<Frame> = got
        .iter()
        .filter(|e| matches!(e.body, Body::Transport(TransportMark::Jumped { .. })))
        .map(|e| e.frame)
        .collect();
    let want: Vec<Frame> = (0..PASSES).map(|k| FIRST + k * STEP).collect();
    assert_eq!(jumps, want);
    for e in &got {
        if let Body::Transport(TransportMark::Jumped { from, to }) = e.body {
            assert_eq!((from, to), (2 * PPQ, PPQ));
        }
    }
    assert_eq!(seq.playhead_at(last), Some(PPQ));
}

#[test]
fn a_tempo_change_keeps_the_playhead_and_moves_later_events() {
    let tl = note_timeline(4 * PPQ, vec![note(1, 2 * PPQ, PPQ / 2)]);
    let mut seq = sequencer(&tl, TestMap::new(RATE, 120_000));
    seq.play(0).expect("plays");
    let report = seq
        .set_time_map(Arc::new(TestMap::new(RATE, 60_000)), 30_000)
        .expect("same rate");
    assert_eq!(report.effective, 30_000);

    // From tick 33 599 at frame 30 000, at 60 bpm, tick t sounds at ⌈25t/14⌉:
    // - F(33 599) = ⌈59 998.2⌉ = 59 999;
    // - F(2 beats) = 96 000, F(2½ beats) = 120 000 and F(4 beats) = 192 000.
    //
    // Each later event sounds at 30 000 + F(t) − 59 999. Under the old map the note would
    // start at 48 000.
    let got = run(&mut seq, 200_000);
    assert_eq!(
        brief(&got),
        [
            (0, "started", 0),
            (0, "start", 1),
            (66_001, "on", 1),
            (90_001, "off", 1),
            (162_001, "stop", 1),
        ]
    );
    assert_eq!(seq.playhead_at(66_001), Some(2 * PPQ));
}

#[test]
fn transport_errors_change_nothing() {
    let tl = note_timeline(4 * PPQ, vec![note(1, 0, PPQ)]);
    let mut seq = sequencer(&tl, TestMap::new(RATE, 120_000));
    assert_eq!(seq.seek(-1, 0), Err(TransportError::PositionOutOfRange(-1)));
    assert_eq!(
        seq.seek(MAX_TICKS + 1, 0),
        Err(TransportError::PositionOutOfRange(MAX_TICKS + 1))
    );
    let short = LoopRange {
        start: 0,
        end: MIN_LOOP_TICKS - 1,
    };
    assert_eq!(
        seq.set_loop(Some(short), 0),
        Err(TransportError::BadLoop {
            start: 0,
            end: MIN_LOOP_TICKS - 1
        })
    );
    let negative = LoopRange {
        start: -PPQ,
        end: PPQ,
    };
    assert_eq!(
        seq.set_loop(Some(negative), 0),
        Err(TransportError::BadLoop {
            start: -PPQ,
            end: PPQ
        })
    );
    assert_eq!(
        seq.set_time_map(Arc::new(TestMap::new(44_100, 120_000)), 0),
        Err(TransportError::SampleRateMismatch {
            expected: RATE,
            got: 44_100
        })
    );
    // Stopping while stopped does nothing.
    let report = seq.stop(0).expect("no-op");
    assert_eq!(report.retracted_from, None);
    assert!(run(&mut seq, 50_000).is_empty());

    // After all of that, playing is unchanged.
    seq.play(50_000).expect("plays");
    let got = run(&mut seq, 100_000);
    assert_eq!(
        brief(&got),
        [
            (50_000, "started", 0),
            (50_000, "start", 1),
            (50_000, "on", 1),
            (74_000, "off", 1),
        ]
    );
}
