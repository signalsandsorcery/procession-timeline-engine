//! Launch quantisation: grids, the margin, meter changes, the transport loop, tempo changes,
//! seeks, scenes, lane stops and errors.
//!
//! At 48 kHz and 120 bpm in 4/4 a beat is 24 000 frames and a bar 96 000. The default margin
//! at 256-frame blocks is 768 frames, so `request(seq, 10 000)` has an earliest frame of
//! 10 768, where tick 12 060 sounds.

use std::num::NonZeroU32;
use std::sync::Arc;

use procession::{
    Body, Caps, Cause, Clip, Config, Event, Frame, Grid, Lane, LaneId, LaneKind, LaunchAction,
    LaunchError, LoopRange, Note, NoteId, PPQ, PendingLaunch, Plan, Quantise, Region, RegionId,
    Request, Scene, SceneId, Scheduled, Sequencer, Slot, Source, SourcePos, TestMap, Ticks,
    Timeline, Window,
};

const RATE: u32 = 48_000;

fn map() -> TestMap {
    TestMap::new(RATE, 120_000)
}

/// A note lane with one launchable clip that loops a beat holding a half-beat note.
fn clip_lane(lane: u32, clip: u32) -> Lane {
    let source = Source::Notes {
        notes: vec![Note::new(NoteId(1), 0, PPQ / 2, 60, 100)],
        len: PPQ,
        window: Window::looped(0, 0, PPQ),
    };
    Lane::new(LaneId(lane), LaneKind::Notes).with_clip(Clip::new(RegionId(clip), None, source))
}

fn one_clip() -> Timeline {
    Timeline {
        lanes: vec![clip_lane(1, 2)],
        ..Timeline::default()
    }
}

/// A sequencer playing `tl` from frame 0, with an optional transport loop.
fn playing(tl: &Timeline, map: TestMap, looping: Option<LoopRange<Ticks>>) -> Sequencer<TestMap> {
    let config = Config::defaults(RATE, 256, Caps::fitting(tl));
    let mut seq = Sequencer::new(config, Arc::new(map)).expect("valid configuration");
    seq.set_timeline(tl, 0).expect("valid timeline");
    seq.set_loop(looping, 0).expect("valid loop");
    seq.play(0).expect("plays");
    seq
}

fn request(seq: &Sequencer<TestMap>, at: Frame) -> Request {
    Request {
        requested: at,
        earliest: seq.earliest(at),
    }
}

fn bars(n: u32) -> Grid {
    Grid::Bars(NonZeroU32::new(n).expect("non-zero"))
}

/// Where a clip launch quantised by `q` lands, on a fresh sequencer.
fn boundary(
    map: TestMap,
    looping: Option<LoopRange<Ticks>>,
    q: Quantise,
    requested: Frame,
    earliest: Frame,
) -> Result<Option<Scheduled>, LaunchError> {
    let mut seq = playing(&one_clip(), map, looping);
    let r = Request {
        requested,
        earliest,
    };
    seq.launch_clip(LaneId(1), RegionId(2), q, r).map(|l| l.at)
}

fn at(frame: Frame, tick: Ticks) -> Result<Option<Scheduled>, LaunchError> {
    Ok(Some(Scheduled { frame, tick }))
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

/// Lane events as frame, kind and region id; transport marks left out.
fn lane_events(events: &[Event]) -> Vec<(Frame, &'static str, u32)> {
    events
        .iter()
        .filter_map(|e| {
            let (tag, region) = match e.body {
                Body::RegionStart { region, .. } => ("start", region),
                Body::RegionStop { region, .. } => ("stop", region),
                Body::LoopWrap { region, .. } => ("wrap", region),
                Body::NoteOn { region, .. } => ("on", region),
                Body::NoteOff { region, .. } => ("off", region),
                _ => return None,
            };
            Some((e.frame, tag, region.0))
        })
        .collect()
}

#[test]
fn grids_and_the_margin() {
    let q = Quantise::Grid;
    assert_eq!(
        boundary(map(), None, Quantise::Immediate, 10_000, 10_768),
        at(10_768, 12_060)
    );
    assert_eq!(
        boundary(map(), None, q(Grid::Beat), 10_000, 10_768),
        at(24_000, PPQ)
    );
    assert_eq!(
        boundary(map(), None, q(Grid::Bar), 10_000, 10_768),
        at(96_000, 4 * PPQ)
    );
    assert_eq!(
        boundary(map(), None, q(bars(2)), 10_000, 10_768),
        at(192_000, 8 * PPQ)
    );
    // A boundary exactly at `earliest` is taken.
    assert_eq!(
        boundary(map(), None, q(Grid::Beat), 23_000, 24_000),
        at(24_000, PPQ)
    );
    // One closer than `earliest` is skipped to the next.
    assert_eq!(
        boundary(map(), None, q(Grid::Beat), 23_500, 24_268),
        at(48_000, 2 * PPQ)
    );
    // A request just after a boundary waits for the next.
    assert_eq!(
        boundary(map(), None, q(Grid::Beat), 24_001, 24_001),
        at(48_000, 2 * PPQ)
    );
}

#[test]
fn grids_follow_meter_changes() {
    // 4/4, then 3/4 from beat 6. The meter change is itself a bar line.
    let meter = || map().with_meter(6 * PPQ, 3, 4);
    let bar = Quantise::Grid(Grid::Bar);
    // Requested at beat 5: the 4/4 bar line would be beat 8; the change comes first.
    assert_eq!(
        boundary(meter(), None, bar, 120_000, 120_768),
        at(144_000, 6 * PPQ)
    );
    // Requested at beat 6¼: the next 3/4 bar line is beat 9.
    assert_eq!(
        boundary(meter(), None, bar, 150_000, 150_768),
        at(216_000, 9 * PPQ)
    );
}

#[test]
fn grids_follow_the_transport_loop() {
    let whole = Some(LoopRange {
        start: 0,
        end: 3 * PPQ,
    });
    let q = Quantise::Grid;
    // Requested at beat 2½: the next beat is the loop end, which is the loop start of
    // pass 1, at frame F(3 beats).
    assert_eq!(
        boundary(map(), whole, q(Grid::Beat), 60_000, 60_768),
        at(72_000, 0)
    );
    assert_eq!(
        boundary(map(), whole, q(Grid::Bar), 60_000, 60_768),
        at(72_000, 0)
    );
    // A loop over [1, 3 beats) holds no bar line, so a bar launch never happens.
    let inner = Some(LoopRange {
        start: PPQ,
        end: 3 * PPQ,
    });
    assert_eq!(
        boundary(map(), inner, q(Grid::Bar), 60_000, 60_768),
        Err(LaunchError::NoBoundary)
    );
}

#[test]
fn a_clip_plays_from_its_boundary_and_stops_on_the_next() {
    let mut seq = playing(&one_clip(), map(), None);
    let bar = Quantise::Grid(Grid::Bar);
    let launched = seq
        .launch_clip(LaneId(1), RegionId(2), bar, request(&seq, 10_000))
        .expect("launches");
    assert_eq!(
        launched.at,
        Some(Scheduled {
            frame: 96_000,
            tick: 4 * PPQ
        })
    );
    let stopped = seq
        .stop_lane(LaneId(1), bar, request(&seq, 130_000))
        .expect("stops");
    assert_eq!(
        stopped.at,
        Some(Scheduled {
            frame: 192_000,
            tick: 8 * PPQ
        })
    );

    let got = run(&mut seq, 250_000);
    assert_eq!(
        lane_events(&got),
        [
            (96_000, "start", 2),
            (96_000, "on", 2),
            (108_000, "off", 2),
            (120_000, "wrap", 2),
            (120_000, "on", 2),
            (132_000, "off", 2),
            (144_000, "wrap", 2),
            (144_000, "on", 2),
            (156_000, "off", 2),
            (168_000, "wrap", 2),
            (168_000, "on", 2),
            (180_000, "off", 2),
            (192_000, "stop", 2),
        ]
    );
    let start = got
        .iter()
        .find(|e| matches!(e.body, Body::RegionStart { .. }));
    assert!(matches!(
        start.map(|e| e.body),
        Some(Body::RegionStart {
            source: SourcePos::Tick(0),
            cause: Cause::Launch,
            ..
        })
    ));
    let stop = got
        .iter()
        .find(|e| matches!(e.body, Body::RegionStop { .. }));
    assert!(matches!(
        stop.map(|e| e.body),
        Some(Body::RegionStop {
            cause: Cause::Launch,
            ..
        })
    ));
}

#[test]
fn scenes_launch_and_stop_together() {
    let tl = Timeline {
        lanes: vec![clip_lane(1, 11), clip_lane(2, 21)],
        scenes: vec![Scene {
            id: SceneId(1),
            slots: vec![
                (LaneId(1), Slot::Play(RegionId(11))),
                (LaneId(2), Slot::Play(RegionId(21))),
            ],
            quantise: Quantise::Grid(Grid::Bar),
        }],
        ..Timeline::default()
    };
    let mut seq = playing(&tl, map(), None);
    let launched = seq
        .launch_scene(SceneId(1), request(&seq, 10_000))
        .expect("launches");
    assert_eq!(
        launched.at,
        Some(Scheduled {
            frame: 96_000,
            tick: 4 * PPQ
        })
    );
    let pending: Vec<PendingLaunch> = seq.pending(0).collect();
    assert_eq!(
        pending,
        [
            PendingLaunch {
                lane: LaneId(1),
                action: LaunchAction::Play(RegionId(11)),
                at: launched.at,
            },
            PendingLaunch {
                lane: LaneId(2),
                action: LaunchAction::Play(RegionId(21)),
                at: launched.at,
            },
        ]
    );
    let stopped = seq
        .stop_scene(SceneId(1), request(&seq, 130_000))
        .expect("stops");
    assert_eq!(stopped.at.map(|s| s.frame), Some(192_000));

    let got = lane_events(&run(&mut seq, 250_000));
    let at_frame = |f: Frame| -> Vec<(&str, u32)> {
        got.iter()
            .filter(|(frame, _, _)| *frame == f)
            .map(|&(_, tag, region)| (tag, region))
            .collect()
    };
    assert_eq!(
        at_frame(96_000),
        [("start", 11), ("start", 21), ("on", 11), ("on", 21)]
    );
    assert_eq!(at_frame(192_000), [("stop", 11), ("stop", 21)]);
    assert!(got.iter().all(|(frame, _, _)| *frame <= 192_000));
}

#[test]
fn stop_lane_and_return_to_arrangement() {
    let source = Source::Notes {
        notes: vec![Note::new(NoteId(1), 0, PPQ / 2, 60, 100)],
        len: 16 * PPQ,
        window: Window::at(0),
    };
    let region = Region::new(RegionId(1), 0, 16 * PPQ, source);
    let tl = Timeline {
        lanes: vec![Lane::new(LaneId(1), LaneKind::Notes).with_region(region)],
        ..Timeline::default()
    };
    let mut seq = playing(&tl, map(), None);
    seq.stop_lane(LaneId(1), Quantise::Grid(Grid::Bar), request(&seq, 10_000))
        .expect("stops");
    let back = seq
        .return_to_arrangement(LaneId(1), Quantise::Grid(bars(2)), request(&seq, 100_000))
        .expect("returns");
    assert_eq!(back.at.map(|s| s.frame), Some(192_000));

    let got = run(&mut seq, 200_000);
    assert_eq!(
        lane_events(&got),
        [
            (0, "start", 1),
            (0, "on", 1),
            (12_000, "off", 1),
            (96_000, "stop", 1),
            (192_000, "start", 1),
        ]
    );
    let lane = got
        .iter()
        .filter(|e| e.frame >= 96_000)
        .map(|e| e.body)
        .collect::<Vec<_>>();
    assert!(matches!(
        lane[0],
        Body::RegionStop {
            cause: Cause::Launch,
            ..
        }
    ));
    assert!(matches!(
        lane[1],
        Body::RegionStart {
            source: SourcePos::Tick(t),
            cause: Cause::Launch,
            ..
        } if t == 8 * PPQ
    ));
}

#[test]
fn a_pending_launch_keeps_its_musical_boundary_across_a_tempo_change() {
    let mut seq = playing(&one_clip(), map(), None);
    seq.launch_clip(
        LaneId(1),
        RegionId(2),
        Quantise::Grid(Grid::Bar),
        request(&seq, 10_000),
    )
    .expect("launches");
    let report = seq
        .set_time_map(Arc::new(TestMap::new(RATE, 60_000)), 20_000)
        .expect("same rate");
    assert_eq!(report.effective, 20_000);

    // Frame 20 000 is tick 22 399. At 60 bpm:
    // - F(22 399) = ⌈39 998.2⌉ = 39 999;
    // - F(4 beats) = 192 000.
    //
    // The bar line therefore moves to 20 000 + 192 000 − 39 999.
    let want = Scheduled {
        frame: 172_001,
        tick: 4 * PPQ,
    };
    assert_eq!(seq.pending(0).next().and_then(|p| p.at), Some(want));
    let got = run(&mut seq, 250_000);
    assert_eq!(lane_events(&got).first(), Some(&(172_001, "start", 2)));
}

#[test]
fn a_seek_requantises_pending_launches_from_the_new_position() {
    // Seeking onto a bar line takes it, at the seek's own frame.
    let mut seq = playing(&one_clip(), map(), None);
    seq.launch_clip(
        LaneId(1),
        RegionId(2),
        Quantise::Grid(Grid::Bar),
        request(&seq, 10_000),
    )
    .expect("launches");
    seq.seek(4 * PPQ, 20_000).expect("seeks");
    let want = Scheduled {
        frame: 20_000,
        tick: 4 * PPQ,
    };
    assert_eq!(seq.pending(0).next().and_then(|p| p.at), Some(want));
    let got = run(&mut seq, 30_000);
    assert_eq!(lane_events(&got).first(), Some(&(20_000, "start", 2)));

    // Seeking to beat 5 moves it to beat 8, at 20 000 + F(8 beats) − F(5 beats).
    let mut seq = playing(&one_clip(), map(), None);
    seq.launch_clip(
        LaneId(1),
        RegionId(2),
        Quantise::Grid(Grid::Bar),
        request(&seq, 10_000),
    )
    .expect("launches");
    seq.seek(5 * PPQ, 20_000).expect("seeks");
    let want = Scheduled {
        frame: 92_000,
        tick: 8 * PPQ,
    };
    assert_eq!(seq.pending(0).next().and_then(|p| p.at), Some(want));
}

#[test]
fn launch_errors_schedule_nothing() {
    let mut seq = playing(&one_clip(), map(), None);
    let q = Quantise::Grid(Grid::Beat);
    let r = request(&seq, 10_000);
    assert_eq!(
        seq.launch_clip(LaneId(9), RegionId(2), q, r),
        Err(LaunchError::UnknownLane(LaneId(9)))
    );
    assert_eq!(
        seq.launch_clip(LaneId(1), RegionId(99), q, r),
        Err(LaunchError::UnknownClip {
            lane: LaneId(1),
            clip: RegionId(99)
        })
    );
    assert_eq!(
        seq.launch_scene(SceneId(9), r),
        Err(LaunchError::UnknownScene(SceneId(9)))
    );
    assert_eq!(
        seq.stop_lane(LaneId(9), q, r),
        Err(LaunchError::UnknownLane(LaneId(9)))
    );
    assert_eq!(seq.pending(0).count(), 0);

    // One lane gives room for two pending launches. Later boundaries do not replace
    // earlier ones, so a third is refused.
    seq.launch_clip(LaneId(1), RegionId(2), Quantise::Grid(Grid::Beat), r)
        .expect("first");
    seq.launch_clip(LaneId(1), RegionId(2), Quantise::Grid(Grid::Bar), r)
        .expect("second");
    assert_eq!(
        seq.launch_clip(LaneId(1), RegionId(2), Quantise::Grid(bars(2)), r),
        Err(LaunchError::TooManyPending)
    );
    assert_eq!(seq.pending(0).count(), 2);
}
