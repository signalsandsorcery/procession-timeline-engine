//! The crate's documented choices, one test each: overlapping regions are refused, notes
//! never start part-way through, chased notes are flagged and not sounded by default, launch
//! timing, unwarped audio, no negative positions, the byte queue and the player, the event
//! cap as a resumable buffer, identical resolved streams, and stable region ids.
//!
//! `non_exhaustive` event types are checked by the compiler: every match on [`Body`] outside
//! the crate needs a wildcard arm, as in `brief` below. Frame accuracy is covered by
//! `tests/exact.rs`, and the crate's own `exp2` and `log2` by the unit tests of `math.rs`.

use std::num::NonZeroU32;
use std::sync::Arc;

use procession::{
    AudioId, AudioSource, Body, Caps, Cause, Chase, ChasedNote, Clip, Config, Event, Frame, Grid,
    Lane, LaneId, LaneKind, LoopRange, Note, NoteId, PPQ, Plan, Player, PlayerCaps, Quantise,
    Region, RegionId, Request, Scheduled, Sequencer, Source, SourceFrame, SourcePos, TestMap,
    Ticks, Timeline, TimelineError, TransportError, TransportMark, Window,
};

const RATE: u32 = 48_000;

fn map120() -> TestMap {
    TestMap::new(RATE, 120_000)
}

/// A sequencer sized for `tl`, with nothing installed.
fn fresh(tl: &Timeline, map: TestMap) -> Sequencer<TestMap> {
    let config = Config::defaults(RATE, 256, Caps::fitting(tl));
    Sequencer::new(config, Arc::new(map)).expect("valid configuration")
}

fn sequencer(tl: &Timeline, map: TestMap) -> Sequencer<TestMap> {
    let mut seq = fresh(tl, map);
    seq.set_timeline(tl, 0).expect("valid timeline");
    seq
}

fn run_with(seq: &mut Sequencer<TestMap>, until: Frame, capacity: usize) -> Vec<Event> {
    let mut plan = Plan::with_capacity(capacity);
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

fn run(seq: &mut Sequencer<TestMap>, until: Frame) -> Vec<Event> {
    run_with(seq, until, 64)
}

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

fn note_region(
    id: u32,
    start: Ticks,
    length: Ticks,
    notes: Vec<Note>,
    window: Window<Ticks>,
    len: Ticks,
) -> Region {
    Region::new(
        RegionId(id),
        start,
        length,
        Source::Notes { notes, len, window },
    )
}

fn note_timeline(length: Ticks, notes: Vec<Note>) -> Timeline {
    let region = note_region(1, 0, length, notes, Window::at(0), length);
    Timeline {
        lanes: vec![Lane::new(LaneId(1), LaneKind::Notes).with_region(region)],
        ..Timeline::default()
    }
}

fn player() -> Player {
    Player::new(PlayerCaps {
        queued_events: 1024,
        held_notes: 16,
        lanes: 4,
    })
}

/// Compiles ahead and renders 256-frame blocks until `until`, returning what the sink got.
fn deliver(seq: &mut Sequencer<TestMap>, player: &mut Player, until: Frame) -> Vec<Event> {
    let mut plan = Plan::with_capacity(256);
    let mut out = Vec::new();
    let mut now = player.played_until();
    while now < until {
        let horizon = seq.horizon(now).max(seq.compiled_until());
        loop {
            plan.clear();
            let c = seq.compile(horizon, &mut plan).expect("compiles");
            for e in plan.events() {
                player.push(*e).expect("room in the queue");
            }
            if c.complete {
                break;
            }
        }
        player.render(now, 256, &mut |_, e| out.push(*e));
        now += 256;
    }
    out
}

fn clip_timeline() -> Timeline {
    let source = Source::Notes {
        notes: vec![note(1, 0, PPQ / 2)],
        len: PPQ,
        window: Window::looped(0, 0, PPQ),
    };
    let lane =
        Lane::new(LaneId(1), LaneKind::Notes).with_clip(Clip::new(RegionId(2), None, source));
    Timeline {
        lanes: vec![lane],
        ..Timeline::default()
    }
}

// ───────────────────────── Overlaps are refused ─────────────────────────

#[test]
fn overlapping_regions_are_refused_and_nothing_changes() {
    let good = note_timeline(2 * PPQ, vec![note(1, 0, PPQ)]);
    let mut bad = good.clone();
    let mut second = bad.lanes[0].regions[0].clone();
    second.id = RegionId(2);
    second.start = PPQ;
    bad.lanes[0].regions.push(second);

    let mut a = fresh(&bad, map120());
    let mut b = fresh(&bad, map120());
    for s in [&mut a, &mut b] {
        s.set_timeline(&good, 0).expect("valid");
        s.play(0).expect("plays");
    }
    assert_eq!(
        a.set_timeline(&bad, 10_000),
        Err(TimelineError::OverlappingRegions {
            lane: LaneId(1),
            first: RegionId(1),
            second: RegionId(2)
        })
    );
    assert_eq!(run(&mut a, 100_000), run(&mut b, 100_000));
}

#[test]
fn abutting_regions_are_accepted_stop_before_start() {
    let mut tl = note_timeline(PPQ, vec![note(1, 0, PPQ / 2)]);
    let mut second = tl.lanes[0].regions[0].clone();
    second.id = RegionId(2);
    second.start = PPQ;
    tl.lanes[0].regions.push(second);
    let mut seq = sequencer(&tl, map120());
    seq.play(0).expect("plays");
    assert_eq!(
        brief(&run(&mut seq, 100_000)),
        [
            (0, "started", 0),
            (0, "start", 1),
            (0, "on", 1),
            (12_000, "off", 1),
            (24_000, "stop", 1),
            (24_000, "start", 2),
            (24_000, "on", 1),
            (36_000, "off", 1),
            (48_000, "stop", 2),
        ]
    );
}

// ───────────────────────── Never part-way; seeks chase ─────────────────────────

#[test]
fn a_region_offset_into_a_note_does_not_sound_it() {
    // The content holds note 1 over [0, 2 beats) and note 2 at beat 1. The region starts
    // half a beat into it and lasts 1½ beats, so note 1 is never started.
    let notes = vec![note(1, 0, 2 * PPQ), note(2, PPQ, PPQ / 2)];
    let region = note_region(1, 0, 3 * PPQ / 2, notes, Window::at(PPQ / 2), 2 * PPQ);
    let tl = Timeline {
        lanes: vec![Lane::new(LaneId(1), LaneKind::Notes).with_region(region)],
        ..Timeline::default()
    };
    let mut seq = sequencer(&tl, map120());
    seq.play(0).expect("plays");
    let got = run(&mut seq, 100_000);
    assert_eq!(
        brief(&got),
        [
            (0, "started", 0),
            (0, "start", 1),
            (12_000, "on", 2),
            (24_000, "off", 2),
            (36_000, "stop", 1),
        ]
    );
    assert!(
        matches!(got[1].body, Body::RegionStart { source: SourcePos::Tick(t), .. } if t == PPQ / 2)
    );
}

#[test]
fn later_loop_passes_start_at_the_loop_start() {
    // The note at ½ beat lies before the loop start (beat 1). It plays in pass 0 only.
    let notes = vec![note(1, PPQ / 2, PPQ)];
    let region = note_region(
        1,
        0,
        4 * PPQ,
        notes,
        Window::looped(0, PPQ, 2 * PPQ),
        2 * PPQ,
    );
    let tl = Timeline {
        lanes: vec![Lane::new(LaneId(1), LaneKind::Notes).with_region(region)],
        ..Timeline::default()
    };
    let mut seq = sequencer(&tl, map120());
    seq.play(0).expect("plays");
    let got = run(&mut seq, 96_000);
    assert_eq!(
        brief(&got),
        [
            (0, "started", 0),
            (0, "start", 1),
            (12_000, "on", 1),
            (36_000, "off", 1),
            (48_000, "wrap", 1),
            (72_000, "wrap", 1),
        ]
    );
    for e in &got {
        if let Body::LoopWrap { source, .. } = e.body {
            assert_eq!(source, SourcePos::Tick(PPQ));
        }
    }
    let end = run(&mut seq, 100_000);
    assert!(
        end.iter()
            .any(|e| e.frame == 96_000 && matches!(e.body, Body::RegionStop { .. }))
    );
    assert!(!end.iter().any(|e| matches!(e.body, Body::NoteOn { .. })));
}

#[test]
fn a_seek_still_reports_held_notes_as_chased() {
    let tl = note_timeline(4 * PPQ, vec![note(1, 0, 2 * PPQ)]);
    let mut seq = sequencer(&tl, map120());
    seq.play(0).expect("plays");
    seq.seek(PPQ, 30_000).expect("seeks");
    let got = run(&mut seq, 40_000);
    let ons: Vec<(Frame, bool)> = got
        .iter()
        .filter_map(|e| match e.body {
            Body::NoteOn { chased, .. } => Some((e.frame, chased)),
            _ => None,
        })
        .collect();
    assert_eq!(ons, [(0, false), (30_000, true)]);

    let mut chase = Chase::with_caps(&Caps::fitting(&tl));
    seq.chase(PPQ, &mut chase);
    assert_eq!(
        chase.notes(),
        &[ChasedNote {
            lane: LaneId(1),
            region: RegionId(1),
            note: NoteId(1),
            key: 60,
            velocity: 100,
            ends_at: 2 * PPQ,
        }]
    );
}

// ───────────────────────── Chased notes are not sounded by default ─────────────────────────

#[test]
fn chased_notes_are_not_sounded_by_default() {
    for sound in [false, true] {
        let tl = note_timeline(4 * PPQ, vec![note(1, 0, 2 * PPQ)]);
        let mut seq = sequencer(&tl, map120());
        seq.play(0).expect("plays");
        seq.seek(PPQ, 30_000).expect("seeks");
        let mut p = player();
        assert!(!p.sounds_chased());
        p.set_sound_chased(sound);
        let got = deliver(&mut seq, &mut p, 100_000);
        let ons: Vec<(Frame, bool)> = got
            .iter()
            .filter_map(|e| match e.body {
                Body::NoteOn { chased, .. } => Some((e.frame, chased)),
                _ => None,
            })
            .collect();
        let offs: Vec<Frame> = got
            .iter()
            .filter(|e| matches!(e.body, Body::NoteOff { .. }))
            .map(|e| e.frame)
            .collect();
        // The chased note ends at 30 000 + F(2 beats) − F(1 beat) = 54 000.
        if sound {
            assert_eq!(ons, [(0, false), (30_000, true)]);
            assert_eq!(offs, [30_000, 54_000]);
        } else {
            assert_eq!(ons, [(0, false)]);
            assert_eq!(offs, [30_000]);
        }
        assert_eq!(p.held_notes(), 0);
    }
}

// ───────────────────────── Launch timing ─────────────────────────

#[test]
fn a_boundary_closer_than_the_margin_is_skipped_without_grace() {
    let tl = clip_timeline();
    let beat = Quantise::Grid(Grid::Beat);
    let mut seq = sequencer(&tl, map120());
    seq.play(0).expect("plays");
    let close = Request {
        requested: 23_500,
        earliest: 23_500 + seq.config().margin,
    };
    let launched = seq
        .launch_clip(LaneId(1), RegionId(2), beat, close)
        .expect("launches");
    assert_eq!(
        launched.at,
        Some(Scheduled {
            frame: 48_000,
            tick: 2 * PPQ
        })
    );
    let got = run(&mut seq, 60_000);
    let start = got
        .iter()
        .find(|e| matches!(e.body, Body::RegionStart { .. }));
    assert_eq!(start.map(|e| e.frame), Some(48_000));

    // With the boundary beyond the margin, it is taken.
    let mut seq = sequencer(&tl, map120());
    seq.play(0).expect("plays");
    let room = Request {
        requested: 23_000,
        earliest: 23_900,
    };
    let launched = seq
        .launch_clip(LaneId(1), RegionId(2), beat, room)
        .expect("launches");
    assert_eq!(launched.at.map(|s| s.frame), Some(24_000));
}

#[test]
fn a_launch_while_stopped_does_not_start_the_transport() {
    let tl = clip_timeline();
    let mut seq = sequencer(&tl, map120());
    let r = Request {
        requested: 0,
        earliest: 0,
    };
    let launched = seq
        .launch_clip(LaneId(1), RegionId(2), Quantise::Grid(Grid::Bar), r)
        .expect("launches");
    assert_eq!(launched.at, None);
    assert!(!seq.is_playing());
    assert!(run(&mut seq, 200_000).is_empty());
    assert_eq!(seq.pending(0).next().map(|p| p.at), Some(None));

    // Playing from tick 0 at frame 250 000 takes the bar line at the playhead itself.
    seq.play(250_000).expect("plays");
    let want = Scheduled {
        frame: 250_000,
        tick: 0,
    };
    assert_eq!(seq.pending(0).next().and_then(|p| p.at), Some(want));
    let got = run(&mut seq, 260_000);
    assert!(matches!(
        got.get(1).map(|e| (e.frame, e.body)),
        Some((
            250_000,
            Body::RegionStart {
                cause: Cause::Launch,
                ..
            }
        ))
    ));
}

#[test]
fn bars_count_from_the_last_meter_change() {
    let two = Quantise::Grid(Grid::Bars(NonZeroU32::new(2).expect("non-zero")));
    let tl = clip_timeline();
    let meter = || map120().with_meter(6 * PPQ, 3, 4);

    // From beat 7, two bars of 3/4 counted from the change at beat 6 end at beat 12.
    let mut seq = sequencer(&tl, meter());
    seq.play(0).expect("plays");
    let r = Request {
        requested: 168_000,
        earliest: 168_768,
    };
    let launched = seq
        .launch_clip(LaneId(1), RegionId(2), two, r)
        .expect("launches");
    assert_eq!(
        launched.at,
        Some(Scheduled {
            frame: 288_000,
            tick: 12 * PPQ
        })
    );

    // Before the change, the change itself is bar 0 and so a boundary, ahead of 4/4's beat 8.
    let mut seq = sequencer(&tl, meter());
    seq.play(0).expect("plays");
    let r = Request {
        requested: 10_000,
        earliest: 10_768,
    };
    let launched = seq
        .launch_clip(LaneId(1), RegionId(2), two, r)
        .expect("launches");
    assert_eq!(
        launched.at,
        Some(Scheduled {
            frame: 144_000,
            tick: 6 * PPQ
        })
    );
}

// ───────────────────────── Unwarped audio ─────────────────────────

fn audio_timeline(window: Window<u64>, frames: u64, sample_rate: u32) -> Timeline {
    let region = Region::new(
        RegionId(1),
        0,
        4 * PPQ,
        Source::Audio {
            id: AudioId(1),
            window,
        },
    );
    Timeline {
        lanes: vec![Lane::new(LaneId(1), LaneKind::Audio).with_region(region)],
        sources: vec![AudioSource {
            id: AudioId(1),
            frames,
            sample_rate,
        }],
        ..Timeline::default()
    }
}

#[test]
fn audio_wraps_on_its_own_frames_not_on_the_tempo() {
    // At 60 bpm the region lasts 192 000 frames. A 24 000-frame loop wraps every 24 000
    // output frames, whatever the tempo.
    let tl = audio_timeline(Window::looped(0, 0, 24_000), 48_000, RATE);
    let mut seq = sequencer(&tl, TestMap::new(RATE, 60_000));
    seq.play(0).expect("plays");
    let got = run(&mut seq, 200_000);
    let zero = SourcePos::Frame(SourceFrame::from_whole(0));
    let wraps: Vec<Frame> = got
        .iter()
        .filter(|e| e.frame < 192_000)
        .filter_map(|e| match e.body {
            Body::LoopWrap { source, .. } => {
                assert_eq!(source, zero);
                Some(e.frame)
            }
            _ => None,
        })
        .collect();
    assert_eq!(wraps, (1..8).map(|k| k * 24_000).collect::<Vec<Frame>>());
    assert!(matches!(got[1].body, Body::RegionStart { source, .. } if source == zero));
    assert!(
        got.iter()
            .any(|e| e.frame == 192_000 && matches!(e.body, Body::RegionStop { .. }))
    );
}

#[test]
fn a_chased_audio_position_follows_output_frames_at_the_source_rate() {
    // A 96 kHz sound plays two source frames per output frame. Starting at beat 1, it has
    // played 24 000 output frames, which is 48 000 source frames.
    let tl = audio_timeline(Window::at(0), 192_000, 96_000);
    let mut seq = sequencer(&tl, map120());
    seq.seek(PPQ, 0).expect("seeks");
    seq.play(0).expect("plays");
    let got = run(&mut seq, 1_000);
    let want = SourcePos::Frame(SourceFrame::from_whole(48_000));
    assert!(matches!(got[1].body, Body::RegionStart { source, .. } if source == want));
}

// ───────────────────────── No negative positions ─────────────────────────

#[test]
fn negative_positions_are_refused() {
    let mut bad = note_timeline(PPQ, vec![note(1, 0, PPQ / 2)]);
    bad.lanes[0].regions[0].start = -1;
    let mut seq = fresh(&bad, map120());
    assert_eq!(
        seq.set_timeline(&bad, 0),
        Err(TimelineError::NegativeStart {
            region: RegionId(1)
        })
    );
    assert_eq!(seq.seek(-1, 0), Err(TransportError::PositionOutOfRange(-1)));
    let range = LoopRange {
        start: -PPQ,
        end: PPQ,
    };
    assert_eq!(
        seq.set_loop(Some(range), 0),
        Err(TransportError::BadLoop {
            start: -PPQ,
            end: PPQ
        })
    );
}

// ───────────────────────── The app's queue plus the Player ─────────────────────────

#[test]
fn events_cross_a_byte_queue_into_the_player_unchanged() {
    let tl = note_timeline(4 * PPQ, vec![note(1, 0, PPQ), note(2, 2 * PPQ, PPQ)]);
    let mut direct = sequencer(&tl, map120());
    let mut bytes = sequencer(&tl, map120());
    for s in [&mut direct, &mut bytes] {
        s.play(0).expect("plays");
        s.seek(PPQ / 2, 10_000).expect("seeks");
    }
    let mut p1 = player();
    let want = deliver(&mut direct, &mut p1, 120_000);

    // The application's queue: plain bytes, as a postMessage or a byte ring would carry.
    let mut queue: Vec<u8> = Vec::new();
    for e in run(&mut bytes, 120_000 + 4_800) {
        queue.extend_from_slice(&e.encode());
    }
    let mut p2 = player();
    for chunk in queue.as_chunks::<{ Event::ENCODED_LEN }>().0 {
        let mut b = [0u8; Event::ENCODED_LEN];
        b.copy_from_slice(chunk);
        p2.push(Event::decode(&b).expect("decodes")).expect("room");
    }
    let mut got = Vec::new();
    let mut now = 0;
    while now < 120_000 {
        p2.render(now, 256, &mut |_, e| got.push(*e));
        now += 256;
    }
    assert_eq!(got, want);
}

// ───────────────────────── The event cap, resolved streams and stable ids ─────────────────────────

#[test]
fn the_event_cap_is_a_resumable_buffer_not_a_refusal() {
    // Sixteen notes at one tick: more simultaneous events than a one-event plan holds.
    let notes: Vec<Note> = (0..16u32)
        .map(|i| Note::new(NoteId(i), 0, PPQ, 40 + i as u8, 100))
        .collect();
    let tl = note_timeline(2 * PPQ, notes);
    let mut a = sequencer(&tl, map120());
    let mut b = sequencer(&tl, map120());
    a.play(0).expect("plays");
    b.play(0).expect("plays");
    let mut one = Plan::with_capacity(1);
    let first = a.compile(100_000, &mut one).expect("compiles");
    assert!(!first.complete);
    let mut rest = one.events().to_vec();
    rest.extend(run_with(&mut a, 100_000, 1));
    let whole = run_with(&mut b, 100_000, 1_024);
    assert_eq!(rest, whole);
    assert_eq!(whole.len(), 35);
}

#[test]
fn resolved_streams_depend_on_stamps_not_on_compile_timing() {
    let tl = note_timeline(
        4 * PPQ,
        vec![note(1, 0, 2 * PPQ), note(2, 5 * PPQ / 2, PPQ)],
    );

    let mut late = sequencer(&tl, map120());
    late.play(0).expect("plays");
    let mut a = run(&mut late, 100_000);
    let report = late.seek(3 * PPQ, 30_000).expect("seeks");
    assert_eq!(report.retracted_from, Some(30_000));
    a.extend(run(&mut late, 200_000));

    let mut early = sequencer(&tl, map120());
    early.play(0).expect("plays");
    let report = early.seek(3 * PPQ, 30_000).expect("seeks");
    assert_eq!(report.retracted_from, None);
    let b = run(&mut early, 200_000);

    assert!(a.iter().any(|e| matches!(e.body, Body::Splice)));
    assert_eq!(Event::resolve(&a), Event::resolve(&b));
}

#[test]
fn stable_ids_keep_regions_sounding_through_an_edit() {
    let tl = note_timeline(2 * PPQ, vec![note(1, 0, PPQ)]);
    let edit_at = |edited: &Timeline| {
        let mut seq = sequencer(&tl, map120());
        seq.play(0).expect("plays");
        let x = seq.set_timeline(edited, 30_000).expect("valid").effective;
        let events = run(&mut seq, 100_000);
        let at: Vec<Body> = events
            .iter()
            .filter(|e| e.frame == x)
            .map(|e| e.body)
            .collect();
        (x, at)
    };

    // Same id and version: nothing happens at the edit.
    let (x, at) = edit_at(&tl.clone());
    assert_eq!(x, 30_000);
    assert!(at.is_empty());

    // A regenerated id restarts the region.
    let mut renamed = tl.clone();
    renamed.lanes[0].regions[0].id = RegionId(2);
    let (_, at) = edit_at(&renamed);
    assert_eq!(
        at,
        [
            Body::RegionStop {
                lane: LaneId(1),
                region: RegionId(1),
                cause: Cause::Edit
            },
            Body::RegionStart {
                lane: LaneId(1),
                region: RegionId(2),
                source: SourcePos::Tick(33_599),
                cause: Cause::Edit
            },
        ]
    );

    // A bumped version restarts it too.
    let mut bumped = tl.clone();
    bumped.lanes[0].regions[0].version = 1;
    let (_, at) = edit_at(&bumped);
    assert_eq!(at.len(), 2);
    assert!(matches!(
        at[1],
        Body::RegionStart {
            region: RegionId(1),
            cause: Cause::Edit,
            ..
        }
    ));
}
