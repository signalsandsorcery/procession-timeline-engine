//! Exact frames, against values worked out by hand.
//!
//! At 48 kHz and 120 bpm a beat is 24 000 frames and a tick is 25/28 of a frame. At 100 bpm
//! a tick is 15/14 of a frame, and at 60 bpm a beat is 48 000 frames. Every expected frame
//! below follows from these and from the rounding rule: an event sounds at the first frame
//! at or after its exact time.

use std::sync::Arc;

use procession::{
    AudioId, AudioSource, Body, Caps, Config, Curve, Event, Frame, Lane, LaneId, LaneKind, Note,
    NoteId, PPQ, ParamId, Plan, Player, PlayerCaps, Point, Ramp, Region, RegionId, Sequencer,
    Source, SourcePos, TestMap, TimeMap, Timeline, TransportMark, Window,
};

const RATE: u32 = 48_000;

/// A sequencer playing `tl` on `map` from tick 0 at frame 0.
fn playing(tl: &Timeline, map: TestMap) -> Sequencer<TestMap> {
    let config = Config::defaults(RATE, 256, Caps::fitting(tl));
    let mut seq = Sequencer::new(config, Arc::new(map)).expect("valid config");
    seq.set_timeline(tl, 0).expect("valid timeline");
    seq.play(0).expect("plays");
    seq
}

/// Every event with a frame below `until`.
fn compile(seq: &mut Sequencer<TestMap>, until: Frame) -> Vec<Event> {
    let mut plan = Plan::with_capacity(256);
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

fn source(s: SourcePos) -> String {
    match s {
        SourcePos::Tick(t) => format!("t{t}"),
        SourcePos::Frame(f) => format!("f{}+{}", f.whole, f.frac),
        _ => "?".to_owned(),
    }
}

/// A compact description of an event's body.
fn describe(e: &Event) -> String {
    match e.body {
        Body::Splice => "splice".to_owned(),
        Body::Transport(TransportMark::Started { at }) => format!("started {at}"),
        Body::Transport(TransportMark::Stopped { at }) => format!("stopped {at}"),
        Body::Transport(TransportMark::Jumped { from, to }) => format!("jumped {from} {to}"),
        Body::RegionStart {
            lane,
            region,
            source: s,
            cause,
        } => format!("start L{} R{} {} {cause:?}", lane.0, region.0, source(s)),
        Body::RegionStop {
            lane,
            region,
            cause,
        } => format!("stop L{} R{} {cause:?}", lane.0, region.0),
        Body::LoopWrap {
            lane,
            region,
            source: s,
        } => format!("wrap L{} R{} {}", lane.0, region.0, source(s)),
        Body::NoteOn {
            note, key, chased, ..
        } => format!(
            "on N{} k{key}{}",
            note.0,
            if chased { " chased" } else { "" }
        ),
        Body::NoteOff { note, cause, .. } => format!("off N{} {cause:?}", note.0),
        Body::Param {
            lane, value, ramp, ..
        } => format!("param L{} {value} {ramp:?}", lane.0),
        _ => "other".to_owned(),
    }
}

fn assert_events(got: &[Event], want: &[(Frame, &str)]) {
    let got: Vec<(Frame, String)> = got.iter().map(|e| (e.frame, describe(e))).collect();
    let want: Vec<(Frame, String)> = want.iter().map(|&(f, s)| (f, s.to_owned())).collect();
    assert_eq!(got, want);
}

fn notes_lane(id: u32, regions: Vec<Region>) -> Timeline {
    let mut lane = Lane::new(LaneId(id), LaneKind::Notes);
    lane.regions = regions;
    Timeline {
        lanes: vec![lane],
        ..Timeline::default()
    }
}

#[test]
fn the_reference_rounding_rule() {
    let map = TestMap::new(RATE, 120_000);
    assert_eq!(map.frame_at(0), 0);
    assert_eq!(map.frame_at(1), 1); // ⌈25/28⌉
    assert_eq!(map.frame_at(27), 25); // ⌈24.107⌉
    assert_eq!(map.frame_at(28), 25); // exactly 25
    assert_eq!(map.frame_at(29), 26); // ⌈25.89⌉
    assert_eq!(map.frame_at(PPQ), 24_000);
    // The least t with ⌈t · 25/28⌉ ≥ 25 is 27 (24.107 rounds up to 25).
    assert_eq!(map.tick_at_or_after(25), 27);
    // The least t with ⌈t · 25/28⌉ ≥ 26 needs t · 25/28 > 25, so t > 28, so 29.
    assert_eq!(map.tick_at_or_after(26), 29);
}

#[test]
fn tick_and_frame_form_a_galois_connection() {
    let map = TestMap::new(RATE, 120_000)
        .with_tempo(5 * PPQ + 13, 97_500)
        .with_tempo(9 * PPQ, 140_000)
        .with_tempo(11 * PPQ, 33_333);
    let mut previous = 0;
    for f in (0..2_000_000)
        .step_by(997)
        .chain([1, 2, 3, 119_999, 120_000, 120_001])
    {
        let t = map.tick_at_or_after(f);
        assert!(map.frame_at(t) >= f, "frame {f}");
        assert!(t == 0 || map.frame_at(t - 1) < f, "frame {f}");
    }
    for t in (0..20 * PPQ).step_by(331) {
        let f = map.frame_at(t);
        assert!(f >= previous, "tick {t}");
        previous = f;
    }
}

/// One notes region at beat 2 for 6 beats. The content is 4 beats long, starts ½ beat in,
/// and loops over its first 2 beats.
///
/// - **Pass 0** plays source `[½, 2)` over beats `[2, 3½)`. Only note 3 starts in it; notes
///   1 and 2 start before the offset and are never started part-way through.
/// - **Passes 1 and 2** play source `[0, 2)` from beats 3½ and 5½. Note 2 lasts 3 beats and
///   is cut at each wrap.
/// - **Pass 3** plays `[0, ½)` from beat 7½ and is cut by the region's end at beat 8.
#[test]
fn notes_wraps_and_truncation() {
    let notes = vec![
        Note::new(NoteId(1), 0, PPQ / 2, 60, 100),
        Note::new(NoteId(2), PPQ / 4, 3 * PPQ, 62, 100),
        Note::new(NoteId(3), PPQ, PPQ / 2, 64, 100),
    ];
    let source = Source::Notes {
        notes,
        len: 4 * PPQ,
        window: Window::looped(PPQ / 2, 0, 2 * PPQ),
    };
    let tl = notes_lane(1, vec![Region::new(RegionId(10), 2 * PPQ, 6 * PPQ, source)]);
    let mut seq = playing(&tl, TestMap::new(RATE, 120_000));
    let got = compile(&mut seq, 200_000);
    assert_events(
        &got,
        &[
            (0, "started 0"),
            (48_000, "start L1 R10 t13440 Timeline"),
            (60_000, "on N3 k64"),
            (72_000, "off N3 Timeline"),
            (84_000, "wrap L1 R10 t0"),
            (84_000, "on N1 k60"),
            (90_000, "on N2 k62"),
            (96_000, "off N1 Timeline"),
            (108_000, "on N3 k64"),
            (120_000, "off N3 Timeline"),
            (132_000, "off N2 Timeline"),
            (132_000, "wrap L1 R10 t0"),
            (132_000, "on N1 k60"),
            (138_000, "on N2 k62"),
            (144_000, "off N1 Timeline"),
            (156_000, "on N3 k64"),
            (168_000, "off N3 Timeline"),
            (180_000, "off N2 Timeline"),
            (180_000, "wrap L1 R10 t0"),
            (180_000, "on N1 k60"),
            (186_000, "on N2 k62"),
            (192_000, "off N1 Timeline"),
            (192_000, "off N2 Timeline"),
            (192_000, "stop L1 R10 Timeline"),
        ],
    );
}

/// The tempo changes from 120 to 100 bpm at tick 28 000, which is frame 25 000, inside the
/// 512-frame block `[24 576, 25 088)`.
///
/// | Note | Tick | Working | Frame |
/// |---|---|---|---|
/// | 1 on | 27 | ⌈27 · 25/28⌉ | 25 |
/// | 1 off, 2 on | 28 | 28 · 25/28 | 25 |
/// | 2 off | 56 | 56 · 25/28 | 50 |
/// | 3 on | 28 056 | 25 000 + 56 · 15/14 | 25 060 (25 050 if the change were ignored) |
/// | 4 on | 30 800 | 25 000 + 2 800 · 15/14 | 28 000 |
/// | 4 off | 30 828 | 25 000 + 2 828 · 15/14 | 28 030 |
/// | 3 off | 30 856 | 25 000 + 2 856 · 15/14 | 28 060 |
/// | region stop | 107 520 | 25 000 + 79 520 · 15/14 | 110 200 |
///
/// Note 1's on and off share frame 25. They are ordered by tick, so the on comes first.
#[test]
fn a_tempo_change_inside_a_block_moves_what_follows() {
    let map = TestMap::new(RATE, 120_000).with_tempo(28_000, 100_000);
    assert_eq!(map.frame_at(28_000), 25_000);
    assert_eq!(TestMap::new(RATE, 120_000).frame_at(28_056), 25_050);

    let notes = vec![
        Note::new(NoteId(1), 27, 1, 61, 100),
        Note::new(NoteId(2), 28, 28, 62, 100),
        Note::new(NoteId(3), 28_056, 2_800, 63, 100),
        Note::new(NoteId(4), 30_800, 28, 64, 100),
    ];
    let source = Source::Notes {
        notes,
        len: 4 * PPQ,
        window: Window::at(0),
    };
    let tl = notes_lane(1, vec![Region::new(RegionId(1), 0, 4 * PPQ, source)]);
    let mut seq = playing(&tl, map);
    let got = compile(&mut seq, 120_000);
    assert_events(
        &got,
        &[
            (0, "started 0"),
            (0, "start L1 R1 t0 Timeline"),
            (25, "on N1 k61"),
            (25, "off N1 Timeline"),
            (25, "on N2 k62"),
            (50, "off N2 Timeline"),
            (25_060, "on N3 k63"),
            (28_000, "on N4 k64"),
            (28_030, "off N4 Timeline"),
            (28_060, "off N3 Timeline"),
            (110_200, "stop L1 R1 Timeline"),
        ],
    );

    // The same events through a player in 512-frame blocks: note 3 lands at offset 484 of
    // the block that holds the tempo change.
    let mut player = Player::new(PlayerCaps {
        queued_events: 64,
        held_notes: 8,
        lanes: 2,
    });
    for e in &got {
        player.push(*e).expect("room");
    }
    let mut ons = Vec::new();
    for block in 0..240u64 {
        let start = block * 512;
        player.render(start, 512, &mut |offset, e| {
            if let Body::NoteOn { note, .. } = e.body {
                ons.push((note.0, start, offset));
            }
        });
    }
    assert_eq!(
        ons,
        [(1, 0, 25), (2, 0, 25), (3, 24_576, 484), (4, 27_648, 352)]
    );
}

#[test]
fn abutting_regions_stop_before_they_start() {
    let region = |id, start| {
        let source = Source::Notes {
            notes: vec![Note::new(NoteId(1), 0, PPQ, 60, 100)],
            len: PPQ,
            window: Window::at(0),
        };
        Region::new(RegionId(id), start, PPQ, source)
    };
    let tl = notes_lane(1, vec![region(1, 0), region(2, PPQ)]);
    let mut seq = playing(&tl, TestMap::new(RATE, 120_000));
    let got = compile(&mut seq, 60_000);
    assert_events(
        &got,
        &[
            (0, "started 0"),
            (0, "start L1 R1 t0 Timeline"),
            (0, "on N1 k60"),
            (24_000, "off N1 Timeline"),
            (24_000, "stop L1 R1 Timeline"),
            (24_000, "start L1 R2 t0 Timeline"),
            (24_000, "on N1 k60"),
            (48_000, "off N1 Timeline"),
            (48_000, "stop L1 R2 Timeline"),
        ],
    );
}

/// Unwarped audio at 44.1 kHz on a 48 kHz engine.
///
/// The source advances 0.918 75 frames per output frame. The loop `[0, 22 050)` lasts
/// 24 000 output frames, and the offset 11 025 reaches its end after 12 000. The tempo
/// halves at beat 2.
///
/// - The wraps ignore the tempo: they fall at 12 000 + 24 000·k.
/// - The region's musical end moves with the tempo: 2 · 24 000 + 6 · 48 000 = 336 000.
#[test]
fn unwarped_audio_wraps_in_output_frames() {
    let map = TestMap::new(RATE, 120_000).with_tempo(2 * PPQ, 60_000);
    let region = Region::new(
        RegionId(5),
        0,
        8 * PPQ,
        Source::Audio {
            id: AudioId(1),
            window: Window::looped(11_025, 0, 22_050),
        },
    );
    let tl = Timeline {
        lanes: vec![Lane::new(LaneId(2), LaneKind::Audio).with_region(region)],
        sources: vec![AudioSource {
            id: AudioId(1),
            frames: 44_100,
            sample_rate: 44_100,
        }],
        ..Timeline::default()
    };
    let mut seq = playing(&tl, map);
    let got = compile(&mut seq, 400_000);
    let mut want = vec![
        (0, "started 0".to_owned()),
        (0, "start L2 R5 f11025+0 Timeline".to_owned()),
    ];
    for k in 0..14 {
        want.push((12_000 + 24_000 * k, "wrap L2 R5 f0+0".to_owned()));
    }
    want.push((336_000, "stop L2 R5 Timeline".to_owned()));
    let want: Vec<(Frame, &str)> = want.iter().map(|(f, s)| (*f, s.as_str())).collect();
    assert_events(&got, &want);
}

/// The parameter events of a lane, with consecutive repeats removed.
fn params(events: &[Event]) -> Vec<(Frame, f32, Ramp)> {
    let mut out: Vec<(Frame, f32, Ramp)> = Vec::new();
    for e in events {
        if let Body::Param { value, ramp, .. } = e.body {
            let item = (e.frame, value, ramp);
            if out.last() != Some(&item) {
                out.push(item);
            }
        }
    }
    out
}

/// A linear ramp from 0 to 1 over source beats `[0, 2)`, placed at beat 1. The tempo halves
/// at beat 2, so the ramp is split there.
///
/// | Frame | Value | Ramp |
/// |---|---|---|
/// | 0 | 0.5 (the lane default, until the region) | step |
/// | 24 000 | 0 | linear to 0.5 at 48 000 (beat 2) |
/// | 48 000 | 0.5 | linear to 1 at 96 000 (beat 3, at 60 bpm) |
/// | 96 000 | 1 | step |
#[test]
fn linear_automation_is_split_at_a_tempo_change() {
    let map = TestMap::new(RATE, 120_000).with_tempo(2 * PPQ, 60_000);
    let points = vec![
        Point::new(0, 0.0, Curve::Linear),
        Point::new(2 * PPQ, 1.0, Curve::Hold),
    ];
    let region = Region::new(
        RegionId(1),
        PPQ,
        4 * PPQ,
        Source::Automation {
            points,
            len: 4 * PPQ,
            window: Window::at(0),
        },
    );
    let kind = LaneKind::Automation {
        param: ParamId(5),
        default: 0.5,
    };
    let tl = Timeline {
        lanes: vec![Lane::new(LaneId(4), kind).with_region(region)],
        ..Timeline::default()
    };
    let mut seq = playing(&tl, map);
    let got = params(&compile(&mut seq, 250_000));
    assert!(got.len() >= 4, "{got:?}");
    assert_eq!(
        got[..4],
        [
            (0, 0.5, Ramp::Step),
            (
                24_000,
                0.0,
                Ramp::Linear {
                    until: 48_000,
                    to: 0.5
                }
            ),
            (
                48_000,
                0.5,
                Ramp::Linear {
                    until: 96_000,
                    to: 1.0
                }
            ),
            (96_000, 1.0, Ramp::Step),
        ]
    );
    for &(frame, value, ramp) in &got[4..] {
        assert!(
            frame > 96_000 && value == 1.0 && ramp == Ramp::Step,
            "{got:?}"
        );
    }
}

/// An exponential ramp from 100 to 400 over 2 beats. At constant tempo it is one event,
/// and its midpoint, by the crate's own `exp2` and `log2`, is exactly 200.
#[test]
fn exponential_automation_endpoints() {
    let points = vec![
        Point::new(0, 100.0, Curve::Exponential),
        Point::new(2 * PPQ, 400.0, Curve::Hold),
    ];
    let region = Region::new(
        RegionId(1),
        0,
        4 * PPQ,
        Source::Automation {
            points,
            len: 4 * PPQ,
            window: Window::at(0),
        },
    );
    let kind = LaneKind::Automation {
        param: ParamId(6),
        default: 1.0,
    };
    let tl = Timeline {
        lanes: vec![Lane::new(LaneId(1), kind).with_region(region)],
        ..Timeline::default()
    };
    let mut seq = playing(&tl, TestMap::new(RATE, 120_000));
    let got = params(&compile(&mut seq, 120_000));
    let ramp = Ramp::Exponential {
        until: 48_000,
        to: 400.0,
    };
    assert!(got.len() >= 2, "{got:?}");
    assert_eq!(got[..2], [(0, 100.0, ramp), (48_000, 400.0, Ramp::Step)]);
    assert_eq!(
        ramp.value_at(0, 100.0, 24_000).to_bits(),
        200.0f32.to_bits()
    );
    for &(_, value, ramp) in &got[2..] {
        assert!(value == 400.0 && ramp == Ramp::Step, "{got:?}");
    }
}

/// Events of several lanes at one frame come in tick order, then by lane: at 48 kHz and
/// 120 bpm ticks 26 879 and 26 880 both sound at frame 24 000, so the later lane's note on
/// the earlier tick comes first.
#[test]
fn lanes_sharing_a_frame_are_merged_by_tick() {
    let note_at = |lane: u32, start| {
        let notes = vec![Note::new(NoteId(1), start, PPQ, 60, 40_000)];
        let source = Source::Notes {
            notes,
            len: 4 * PPQ,
            window: Window::at(0),
        };
        Lane::new(LaneId(lane), LaneKind::Notes).with_region(Region::new(
            RegionId(lane),
            0,
            4 * PPQ,
            source,
        ))
    };
    let map = TestMap::new(RATE, 120_000);
    assert_eq!(
        map.frame_at(PPQ - 1),
        map.frame_at(PPQ),
        "both ticks sound at one frame"
    );
    let tl = Timeline {
        lanes: vec![note_at(0, PPQ), note_at(1, PPQ - 1)],
        ..Timeline::default()
    };
    let mut seq = playing(&tl, map);
    let ons: Vec<LaneId> = compile(&mut seq, 30_000)
        .iter()
        .filter(|e| e.frame == 24_000)
        .filter_map(|e| match e.body {
            Body::NoteOn { lane, .. } => Some(lane),
            _ => None,
        })
        .collect();
    assert_eq!(
        ons,
        [LaneId(1), LaneId(0)],
        "tick 26 879 before tick 26 880"
    );
}
